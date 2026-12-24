package main

import (
	"bytes"
	"context"
	prepare "core/backend/compile"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"runtime/metrics"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const (
	DnsMessage          MessageType = "dns"
	RouteChangedMessage MessageType = "routeChanged"
	maxDiagnosticBytes              = 1 << 20
)

// Route tracking is a projection of the coordinator-owned engine.
var selectMu = &runLock
var methodCallSeq atomic.Uint64

// Optional test proxy registry for unit tests without libconcord.so.
var (
	testProxiesMu sync.RWMutex
	testProxies   map[string]engineProxy
)

func setTestProxies(proxies map[string]engineProxy) func() {
	testProxiesMu.Lock()
	prev := testProxies
	testProxies = proxies
	testProxiesMu.Unlock()
	return func() {
		testProxiesMu.Lock()
		testProxies = prev
		testProxiesMu.Unlock()
	}
}

func lookupTestProxy(name string) engineProxy {
	testProxiesMu.RLock()
	defer testProxiesMu.RUnlock()
	if testProxies == nil {
		return nil
	}
	return testProxies[name]
}

func fallbackProxiesMap() map[string]any {
	testProxiesMu.RLock()
	defer testProxiesMu.RUnlock()
	out := make(map[string]any, len(testProxies))
	for name, p := range testProxies {
		item := map[string]any{
			"name": name,
			"type": p.Type(),
		}
		if pick := p.Pick(); pick != nil {
			item["now"] = pick.Name()
		}
		if members := p.Members(); len(members) > 0 {
			all := make([]string, 0, len(members))
			for _, m := range members {
				all = append(all, m.Name())
			}
			item["all"] = all
		}
		proxyDescMu.RLock()
		if desc := proxyDescriptions[name]; desc != "" {
			item["serverDescription"] = desc
		}
		proxyDescMu.RUnlock()
		out[name] = item
	}
	return out
}

func diagnosticRunning() bool {
	runLock.RLock()
	defer runLock.RUnlock()
	return isRunning || tunUp.Load()
}

func hostWantsEvents() bool { return uiActive.Load() }

var dnsDelivery struct {
	once  sync.Once
	queue chan DnsQuery
}

// DNS is an optional observation. Slow UI delivery must never block a lookup.
func publishDNSQuery(query DnsQuery) {
	if !hostWantsEvents() {
		return
	}
	if len(query.Answers) > 64 {
		query.Answers = query.Answers[:64]
	}
	for i, answer := range query.Answers {
		if len(answer) > 1024 {
			query.Answers[i] = answer[:1024]
		}
	}
	if len(query.Error) > 512 {
		query.Error = query.Error[:512]
	}
	dnsDelivery.once.Do(func() {
		dnsDelivery.queue = make(chan DnsQuery, 64)
		go func() {
			for q := range dnsDelivery.queue {
				if hostWantsEvents() {
					sendMessage(Message{Type: DnsMessage, Data: q})
				}
			}
		}()
	})
	select {
	case dnsDelivery.queue <- query:
	default:
	}
}

func decodeDiagnosticParams(data any, result any) error {
	raw, err := json.Marshal(data)
	if text, ok := data.(string); ok {
		raw = []byte(text)
	}
	if err != nil || len(raw) > maxDiagnosticBytes {
		return errors.New("invalid diagnostic parameters")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if !json.Valid(raw) {
		return errors.New("invalid diagnostic JSON")
	}
	return decoder.Decode(result)
}

// Diagnostic calls are read-only and deliberately bypass the runtime effect
// queue. Runtime writes remain in the authenticated Go application API.
func diagnosticAction(action *Action) (any, error, bool) {
	switch action.Method {
	case "probe":
		var params ProbeParams
		if err := decodeDiagnosticParams(action.Data, &params); err != nil {
			return nil, err, true
		}
		params.MaxBody = min(max(params.MaxBody, 0), 8<<20)
		return handleProbe(&params), nil, true
	case "outboundIp":
		var params OutboundIpParams
		if err := decodeDiagnosticParams(action.Data, &params); err != nil {
			return nil, err, true
		}
		if len(params.Urls) > 16 {
			return nil, errors.New("too many IP sources"), true
		}
		return handleOutboundIp(&params), nil, true
	case "serviceCheck":
		var params ServiceCheckParams
		if err := decodeDiagnosticParams(action.Data, &params); err != nil {
			return nil, err, true
		}
		return handleServiceCheck(&params), nil, true
	case "watchRoute":
		var watch bool
		if err := decodeDiagnosticParams(action.Data, &watch); err != nil {
			return nil, err, true
		}
		seq := action.callSeq
		if seq == 0 {
			seq = methodCallSeq.Add(1)
		}
		return handleWatchRoute(watch, seq), nil, true
	case "setHostActive":
		var active bool
		if err := decodeDiagnosticParams(action.Data, &active); err != nil {
			return nil, err, true
		}
		handleSetUiActive(active)
		if !active {
			stopRouteWatch()
		}
		return true, nil, true
	case "encodeShareLinks":
		var values []map[string]any
		if err := decodeDiagnosticParams(action.Data, &values); err != nil {
			return nil, err, true
		}
		return handleEncodeShareLinks(values), nil, true
	case "decodeShareLinks":
		var values []string
		if err := decodeDiagnosticParams(action.Data, &values); err != nil {
			return nil, err, true
		}
		return handleDecodeShareLinks(values), nil, true
	case "validateFilters":
		var values []string
		if err := decodeDiagnosticParams(action.Data, &values); err != nil {
			return nil, err, true
		}
		return handleValidateFilters(values), nil, true
	case "validateProxies":
		var values []map[string]any
		if err := decodeDiagnosticParams(action.Data, &values); err != nil {
			return nil, err, true
		}
		results := make([]string, len(values))
		ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
		defer cancel()
		ext := backendNodeCompiler.Load()
		if ext == nil {
			ext = &prepare.ExternalCompiler{}
		}
		var concordIndices []int
		var concordInputs []map[string]any
		for i, mapping := range values {
			if handled, err := ext.ValidateExternalProxy(ctx, mapping); handled {
				if err != nil {
					results[i] = err.Error()
				}
				continue
			}
			if backendManaged.Load() {
				err := validateThroughHost(ctx, engine.HomeDir(), prepare.Object{
					"proxies": []any{mapping}, "rules": []string{"MATCH,DIRECT"},
				})
				if err != nil {
					results[i] = err.Error()
				}
				continue
			}
			concordIndices = append(concordIndices, i)
			concordInputs = append(concordInputs, mapping)
		}
		if len(concordInputs) > 0 && engine.Connected() {
			if issues, err := engine.ValidateProxies(ctx, concordInputs); err == nil {
				for idx, msg := range issues {
					if idx < len(concordIndices) {
						results[concordIndices[idx]] = msg
					}
				}
			}
		} else if len(concordInputs) > 0 {
			for idx, mapping := range concordInputs {
				if err := validateProxyBasic(mapping); err != nil {
					results[concordIndices[idx]] = err.Error()
				}
			}
		}
		return results, nil, true
	case "getConnectionCount":
		return engine.ConnectionCount(), nil, true
	case "getMemoryStats":
		return diagnosticMemory(), nil, true
	case "getProxiesData":
		runLock.RLock()
		rawCopy := currentRuntimeRawConfig
		runLock.RUnlock()
		proxies := proxiesWithDescriptions()
		names := []string{}
		seen := map[string]bool{}
		if groups, ok := rawCopy["proxy-groups"].([]any); ok {
			for _, value := range groups {
				if group, ok := value.(map[string]any); ok {
					if name, ok := group["name"].(string); ok {
						names = append(names, name)
						seen[name] = true
					}
				}
			}
		}
		remaining := []string{}
		for name, rawItem := range proxies {
			item, ok := rawItem.(map[string]any)
			if !ok {
				continue
			}
			if _, hasAll := item["all"]; hasAll && !seen[name] {
				remaining = append(remaining, name)
			}
		}
		sort.Strings(remaining)
		names = append(names, remaining...)
		return ProxiesData{Proxies: proxies, All: names}, nil, true
	}
	return nil, nil, false
}

func validateProxyBasic(mapping map[string]any) error {
	name, _ := mapping["name"].(string)
	kind, _ := mapping["type"].(string)
	if strings.TrimSpace(name) == "" {
		return errors.New("proxy name is required")
	}
	if strings.TrimSpace(kind) == "" {
		return errors.New("proxy type is required")
	}
	return nil
}

func diagnosticMemory() MemoryStats {
	samples := []metrics.Sample{
		{Name: "/memory/classes/heap/objects:bytes"},
		{Name: "/memory/classes/heap/unused:bytes"},
		{Name: "/memory/classes/heap/free:bytes"},
		{Name: "/memory/classes/heap/released:bytes"},
		{Name: "/memory/classes/heap/stacks:bytes"},
		{Name: "/memory/classes/total:bytes"},
	}
	metrics.Read(samples)
	uintVal := func(sample metrics.Sample) uint64 {
		if sample.Value.Kind() == metrics.KindUint64 {
			return sample.Value.Uint64()
		}
		return 0
	}
	heapInuse := uintVal(samples[0]) + uintVal(samples[1])
	heapIdle := uintVal(samples[2]) + uintVal(samples[3])
	stackInuse := uintVal(samples[4])
	total := uintVal(samples[5])
	accounted := heapInuse + heapIdle + stackInuse
	var runtimeOther uint64
	if total > accounted {
		runtimeOther = total - accounted
	}
	value := MemoryStats{
		HeapInuse:    heapInuse,
		HeapIdle:     heapIdle,
		StackInuse:   stackInuse,
		RuntimeOther: runtimeOther,
	}
	if raw, err := os.ReadFile("/proc/self/statm"); err == nil {
		fields := strings.Fields(string(raw))
		if len(fields) > 1 {
			pages, _ := strconv.ParseUint(fields[1], 10, 64)
			value.Rss = pages * uint64(os.Getpagesize())
		}
	}
	return value
}

func handleDiagnosticAction(action *Action, result ActionResult) bool {
	value, err, handled := diagnosticAction(action)
	if !handled {
		return false
	}
	if err != nil {
		result.error(fmt.Sprint(err))
	} else {
		result.success(value)
	}
	return true
}
