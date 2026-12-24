package main

import (
	"context"
	"core/state"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"runtime/debug"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

var (
	isInit            atomic.Bool
	healthCheckStopCh chan struct{}
	healthCheckChMu   sync.Mutex
	healthCheckMu     sync.Mutex
	healthCheckSeen   = map[string]string{}
	uiActive          atomic.Bool
	tunUp             atomic.Bool
	screenActive      atomic.Bool
	lastProviderTouch atomic.Int64
)

const (
	backgroundHealthCheckInterval = 5 * time.Minute
	healthCheckPollInterval       = time.Second
)

func handleInitClash(paramsString string) bool {
	var params InitParams
	if err := json.Unmarshal([]byte(paramsString), &params); err != nil {
		return false
	}
	debug.SetGCPercent(50)
	debug.SetMemoryLimit(128 * 1024 * 1024)
	version.Store(int32(params.Version))
	engine.SetHomeDir(params.HomeDir)

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	err := engine.Init(ctx, params.HomeDir, params.Version)
	cancel()
	if err != nil {
		if runtime.GOOS == "android" || !errors.Is(err, errConcordUnavailable) {
			coreLogErrorf("[Init] concord init failed: %v", err)
			return false
		}
		coreLogWarnf("[Init] concord unavailable on non-Android host; running without native engine: %v", err)
	}

	uiActive.Store(true)
	screenActive.Store(true)
	isInit.Store(true)
	return true
}

func handleStartListener() bool {
	runLock.Lock()
	if isRunning {
		runLock.Unlock()
		return true
	}
	isRunning = true
	if currentConfig != nil && runtime.GOOS == "android" {
		// On Android TUN is driven by VpnService in handleStartTun, not by
		// desktop-style config tun.enable.
		currentConfig.General.Tun.Enable = false
	}
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		err := engine.StartEngine(ctx)
		cancel()
		if err != nil {
			coreLogErrorf("[Listener] concord engine.start failed: %v", err)
			isRunning = false
			runLock.Unlock()
			return false
		}
	}
	runLock.Unlock()

	go func() {
		runLock.Lock()
		if !isRunning || currentConfig == nil {
			runLock.Unlock()
			return
		}
		startHealthCheckForwarder()
		runLock.Unlock()
		if uiActive.Load() {
			startRequestForwarder()
		}
	}()
	return true
}

func handleStopListener() bool {
	return handleStopListenerWithContext(context.Background()) == nil
}

func handleStopListenerWithContext(ctx context.Context) error {
	runLock.Lock()
	defer runLock.Unlock()
	isRunning = false
	stopRequestForwarder()
	if !engine.Connected() {
		return nil
	}
	stopCtx, stopCancel := context.WithTimeout(ctx, 10*time.Second)
	stopErr := engine.StopEngine(stopCtx)
	stopCancel()

	// Always attempt connection cleanup with a fresh bounded context so a
	// failed or timed-out engine.stop cannot leave stale connections open.
	closeCtx, closeCancel := context.WithTimeout(context.Background(), 5*time.Second)
	closeErr := engine.CloseConnections(closeCtx, nil, true)
	closeCancel()
	return errors.Join(stopErr, closeErr)
}

func handleGetIsInit() bool {
	return isInit.Load()
}

func handleForceGc() {
	go func() {
		coreLogInfof("[APP] request force GC")
		if engine.Connected() {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			_ = engine.ReleaseMemory(ctx)
			cancel()
		}
		runtime.GC()
	}()
}

func handleShutdown() bool {
	stopRouteWatch()
	runLock.Lock()
	defer runLock.Unlock()
	stopHealthCheckForwarder()
	stopRequestForwarder()
	handleStopLog()
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = engine.StopTun(ctx)
		_ = engine.StopEngine(ctx)
		_ = engine.CloseConnections(ctx, nil, true)
		cancel()
		engine.Close()
	}
	closeBackendController()
	runtime.GC()
	isInit.Store(false)
	isRunning = false
	tunUp.Store(false)
	currentConfig = nil
	currentRuntimeRawConfig = map[string]any{}
	return true
}

func startHealthCheckForwarder() {
	resetHealthCheckForwarderState()
	healthCheckChMu.Lock()
	if healthCheckStopCh != nil {
		close(healthCheckStopCh)
	}
	healthCheckStopCh = make(chan struct{})
	stopCh := healthCheckStopCh
	healthCheckChMu.Unlock()
	minInterval := minHealthCheckInterval
	go func(stopCh chan struct{}, minInterval time.Duration) {
		coreLogInfof("[HealthCheck] result polling: %s, min probe interval: %s", healthCheckPollInterval, minInterval)
		for _, d := range []time.Duration{0, 700 * time.Millisecond, 800 * time.Millisecond, 1500 * time.Millisecond} {
			select {
			case <-time.After(d):
				if uiActive.Load() {
					forwardHealthCheckDelays()
				}
			case <-stopCh:
				return
			}
		}
		for {
			interval := healthCheckForwardInterval(minInterval, uiActive.Load(), touchGateOpen())
			select {
			case <-time.After(interval):
				if uiActive.Load() {
					forwardHealthCheckDelays()
				} else if touchGateOpen() {
					lastProviderTouch.Store(time.Now().UnixNano())
				}
			case <-stopCh:
				return
			}
		}
	}(stopCh, minInterval)
}

func healthCheckForwardInterval(probeInterval time.Duration, visible, keepWarm bool) time.Duration {
	if visible {
		return min(healthCheckPollInterval, probeInterval/2)
	}
	if keepWarm {
		return probeInterval / 2
	}
	return backgroundHealthCheckInterval
}

func stopHealthCheckForwarder() {
	healthCheckChMu.Lock()
	defer healthCheckChMu.Unlock()
	if healthCheckStopCh == nil {
		return
	}
	close(healthCheckStopCh)
	healthCheckStopCh = nil
}

func resetHealthCheckForwarderState() {
	healthCheckMu.Lock()
	healthCheckSeen = map[string]string{}
	healthCheckMu.Unlock()
}

func forwardHealthCheckDelays() {
	runLock.RLock()
	hasConfig := currentConfig != nil
	runLock.RUnlock()
	if !hasConfig || !engine.Connected() {
		return
	}
	lastProviderTouch.Store(time.Now().UnixNano())
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	states, err := engine.ProxyStates(ctx, nil)
	cancel()
	if err != nil || states == nil {
		return
	}
	for _, st := range states.Proxies {
		emitLatestConcordDelay(st.Name, "", st.History, nil)
		for _, extra := range st.Extra {
			emitLatestConcordDelay(st.Name, extra.URL, extra.History, st.History)
		}
	}
}

func healthCheckDelayValue(latest concordDelayRecord, measurements []concordDelayRecord) int32 {
	if latest.Delay != 0 {
		return int32(latest.Delay)
	}
	for _, m := range measurements {
		if m.Time == latest.Time && m.Delay > 0 {
			return -2
		}
	}
	return -1
}

func emitLatestConcordDelay(proxyName, testURL string, history, measurements []concordDelayRecord) {
	if len(history) == 0 {
		return
	}
	latest := history[len(history)-1]
	key := proxyName + "|" + testURL
	signature := fmt.Sprintf("%d:%d", latest.Time, latest.Delay)
	healthCheckMu.Lock()
	if healthCheckSeen[key] == signature {
		healthCheckMu.Unlock()
		return
	}
	healthCheckSeen[key] = signature
	healthCheckMu.Unlock()

	sendMessage(Message{
		Type: DelayMessage,
		Data: &Delay{
			Url:   testURL,
			Name:  proxyName,
			Value: healthCheckDelayValue(latest, measurements),
		},
	})
}

func runInitialProviderHealthChecks() {
	if !engine.Connected() {
		return
	}
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		providers, err := engine.Providers(ctx)
		if err != nil {
			return
		}
		for _, p := range providers {
			if strings.EqualFold(p.Type, "proxy") {
				name := p.Name
				go func() {
					pctx, pcancel := context.WithTimeout(context.Background(), 20*time.Second)
					defer pcancel()
					_ = engine.ProviderHealthCheck(pctx, name)
				}()
			}
		}
	}()
}

func touchGateOpen() bool {
	return screenActive.Load() && tunUp.Load()
}

func handleSetUiActive(active bool) {
	uiActive.Store(active)
	if active {
		runLock.RLock()
		running := isRunning
		hasConfig := currentConfig != nil
		runLock.RUnlock()
		if running || tunUp.Load() {
			startRequestForwarder()
		}
		if hasConfig {
			runLock.Lock()
			if currentConfig != nil {
				startHealthCheckForwarder()
			}
			runLock.Unlock()
		}
	} else {
		stopRequestForwarder()
		stopRouteWatch()
	}
}

func handleSetScreenActive(active bool) {
	wasActive := screenActive.Swap(active)
	if !active || wasActive {
		return
	}
	if !tunUp.Load() && !uiActive.Load() {
		return
	}
	runLock.RLock()
	hasConfig := currentConfig != nil
	minInterval := minHealthCheckInterval
	runLock.RUnlock()
	if !hasConfig {
		return
	}
	if time.Since(time.Unix(0, lastProviderTouch.Load())) < minInterval {
		return
	}
	coreLogInfof("[HealthCheck] screen-on catch-up: forcing provider health checks")
	lastProviderTouch.Store(time.Now().UnixNano())
	runInitialProviderHealthChecks()
}

func startRequestForwarder() {
	runLock.RLock()
	active := isRunning || tunUp.Load()
	runLock.RUnlock()
	if !active {
		return
	}
	engine.forwardRequests.Store(true)
}

func stopRequestForwarder() {
	engine.forwardRequests.Store(false)
}

func handleValidateConfig(bytes []byte) string {
	if engine.Connected() && engine.HomeDir() != "" {
		dir := filepath.Join(engine.HomeDir(), "backend", "validation")
		if err := os.MkdirAll(dir, 0o700); err == nil {
			if file, err := os.CreateTemp(dir, "validate-*.yaml"); err == nil {
				path := file.Name()
				_, wErr := file.Write(bytes)
				cErr := file.Close()
				defer os.Remove(path)
				if wErr == nil && cErr == nil {
					ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
					issues, err := engine.ValidateConfigFile(ctx, path)
					cancel()
					if err != nil {
						return err.Error()
					}
					if len(issues) > 0 {
						return strings.Join(issues, "; ")
					}
					return ""
				}
			}
		}
	}
	if _, err := parseYAMLConfigBytes(bytes); err != nil {
		return err.Error()
	}
	return ""
}

func handleGetProxies() interface{} {
	runLock.RLock()
	defer runLock.RUnlock()
	return proxiesWithDescriptions()
}

func handleChangeProxy(data string, fn func(string string)) {
	go func() {
		var params ChangeProxyParams
		if err := json.Unmarshal([]byte(data), &params); err != nil {
			fn(err.Error())
			return
		}
		if params.GroupName == nil || params.ProxyName == nil {
			fn("missing group-name or proxy-name")
			return
		}
		if !engine.Connected() {
			fn("engine is not connected")
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		err := engine.SelectProxy(ctx, *params.GroupName, *params.ProxyName)
		cancel()
		if err != nil {
			fn(err.Error())
			return
		}
		fn("")
	}()
}

func handleGetTraffic() string {
	t := engine.Traffic(false)
	data, err := json.Marshal(map[string]int64{
		"up":   t.Up,
		"down": t.Down,
	})
	if err != nil {
		coreLogErrorf("Error: %v", err)
		return ""
	}
	return string(data)
}

func handleGetTotalTraffic() string {
	t := engine.Traffic(false)
	data, err := json.Marshal(map[string]int64{
		"up":   t.TotalUp,
		"down": t.TotalDown,
	})
	if err != nil {
		coreLogErrorf("Error: %v", err)
		return ""
	}
	return string(data)
}

func handleResetTraffic() {
	resetProxiedTraffic()
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = engine.ResetTraffic(ctx)
		cancel()
	}
}

func handleAsyncTestDelay(paramsString string, fn func(string)) {
	go func() {
		var params TestDelayParams
		if err := json.Unmarshal([]byte(paramsString), &params); err != nil {
			fn("")
			return
		}
		timeout := timeoutFromMillis(params.Timeout, 8*time.Second)
		if timeout > time.Minute {
			timeout = time.Minute
		}
		runLock.RLock()
		testURL := params.TestUrl
		if testURL == "" {
			testURL = currentTestURL
		}
		runLock.RUnlock()
		if testURL == "" {
			testURL = "https://www.gstatic.com/generate_204"
		}
		delayData := &Delay{Name: params.ProxyName, Url: testURL, Value: delayFailed}
		value, tested := measureProxyDelay(context.Background(), params.ProxyName, testURL, timeout)
		if !tested {
			fn("")
			return
		}
		delayData.Value = value
		data, _ := json.Marshal(delayData)
		fn(string(data))
	}()
}

func handleGetConnections() string {
	snapshot := engine.ConnectionsSnapshot()
	data, err := json.Marshal(snapshot)
	if err != nil {
		coreLogErrorf("Error: %v", err)
		return ""
	}
	return string(data)
}

func handleCloseConnections() bool {
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = engine.CloseConnections(ctx, nil, true)
		cancel()
	}
	return true
}

func handleResetConnections() bool {
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = engine.ResetNetwork(ctx)
		cancel()
	}
	runLock.Lock()
	refreshRouteLocked(true)
	runLock.Unlock()
	return true
}

func handleCloseConnection(connectionId string) bool {
	id, err := strconv.ParseUint(strings.TrimSpace(connectionId), 10, 64)
	if err != nil {
		return false
	}
	if !engine.Connected() {
		return false
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	err = engine.CloseConnections(ctx, []uint64{id}, false)
	cancel()
	return err == nil
}

func handleGetExternalProviders() string {
	if !engine.Connected() {
		return "[]"
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	providers, err := engine.Providers(ctx)
	cancel()
	if err != nil {
		return "[]"
	}
	eps := make([]ExternalProvider, 0, len(providers))
	for _, p := range providers {
		if strings.EqualFold(p.VehicleType, "compatible") {
			continue
		}
		eps = append(eps, concordProviderToExternal(p))
	}
	sort.Sort(ExternalProviders(eps))
	data, err := json.Marshal(eps)
	if err != nil {
		return ""
	}
	return string(data)
}

func handleGetExternalProvider(externalProviderName string) string {
	if !engine.Connected() {
		return "null"
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	p, err := engine.Provider(ctx, externalProviderName)
	cancel()
	if err != nil || p == nil || strings.EqualFold(p.VehicleType, "compatible") {
		return "null"
	}
	data, err := json.Marshal(concordProviderToExternal(*p))
	if err != nil {
		return ""
	}
	return string(data)
}

func handleUpdateGeoData(geoType string, _ string, fn func(value string)) {
	go func() {
		if !engine.Connected() {
			fn(errConcordUnavailable.Error())
			return
		}
		kind := geoType
		switch geoType {
		case "MMDB", "ASN":
			kind = geoType
		case "GeoIp":
			kind = "MMDB"
		case "GeoSite":
			kind = "GEOSITE"
		}
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
		err := engine.UpdateGeo(ctx, kind)
		cancel()
		if err != nil {
			fn(err.Error())
			return
		}
		fn("")
	}()
}

func handleUpdateExternalProvider(providerName string, fn func(value string)) {
	go func() {
		if !engine.Connected() {
			fn("external provider is not exist")
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
		err := engine.UpdateProvider(ctx, providerName)
		cancel()
		if err != nil {
			fn(err.Error())
			return
		}
		fn("")
	}()
}

func handleSideLoadExternalProvider(providerName string, data []byte, fn func(value string)) {
	go func() {
		if !engine.Connected() {
			fn("external provider is not exist")
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		err := engine.SideLoadProvider(ctx, providerName, string(data))
		cancel()
		if err != nil {
			fn(err.Error())
			return
		}
		fn("")
	}()
}

func handleStartLog() {
	logEmitToUI.Store(true)
}

func handleStopLog() {
	logEmitToUI.Store(false)
}

func handleGetCountryCode(_ string, fn func(value string)) {
	go func() {
		fn("")
	}()
}

func currentCoreMemory() uint64 {
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		stats, err := engine.Stats(ctx)
		cancel()
		if err == nil && stats != nil && stats.RSS > 0 {
			return stats.RSS
		}
	}
	return diagnosticMemory().Rss
}

func handleGetMemory(fn func(value string)) {
	go func() {
		fn(strconv.FormatUint(currentCoreMemory(), 10))
	}()
}

func handleSetState(params string) {
	runLock.Lock()
	defer runLock.Unlock()
	previousVpnProps := state.CurrentState.VpnProps
	if access := previousVpnProps.AccessControl; access != nil {
		restore := *access
		restore.AcceptList = slices.Clone(access.AcceptList)
		restore.RejectList = slices.Clone(access.RejectList)
		previousVpnProps.AccessControl = &restore
	}
	previousIsolation := state.CurrentState.AppIsolation
	state.CurrentState.AppIsolation = state.AppIsolationOptions{}
	if err := json.Unmarshal([]byte(params), state.CurrentState); err != nil {
		coreLogWarnf("[State] unmarshal failed: %v", err)
		state.CurrentState.VpnProps = previousVpnProps
		state.CurrentState.AppIsolation = previousIsolation
	}
	refreshIsolationPolicy()
}

func handleGetConfig(path string) (map[string]any, error) {
	bytes, err := readFile(path)
	if err != nil {
		return nil, err
	}
	return parseYAMLConfigBytes(bytes)
}

func handleHealthCheck(groupName string, fn func(value string)) {
	runLock.RLock()
	defaultURL := currentTestURL
	runLock.RUnlock()
	go func() {
		if !engine.Connected() {
			fn("")
			return
		}
		lookupCtx, lookupCancel := context.WithTimeout(context.Background(), 10*time.Second)
		groups, err := engine.ProxyGroups(lookupCtx)
		lookupCancel()
		if err != nil || groups == nil {
			fn("")
			return
		}
		const maxConcurrentChecks = 8
		sem := make(chan struct{}, maxConcurrentChecks)
		for _, grp := range groups.Groups {
			if groupName != "" && grp.Name != groupName {
				continue
			}
			testURL := grp.TestURL
			if testURL == "" {
				testURL = defaultURL
			}
			if testURL == "" {
				testURL = "https://www.gstatic.com/generate_204"
			}
			for _, member := range grp.All {
				sendMessage(Message{
					Type: DelayMessage,
					Data: &Delay{Url: testURL, Name: member, Value: 0},
				})
			}
			var wg sync.WaitGroup
			for _, member := range grp.All {
				sem <- struct{}{}
				wg.Add(1)
				go func(member, url, expected string) {
					defer wg.Done()
					defer func() { <-sem }()
					memberCtx, memberCancel := context.WithTimeout(context.Background(), 10*time.Second)
					defer memberCancel()
					res, err := engine.DelayTest(memberCtx, member, url, 10000, expected)
					if err == nil && res != nil {
						sendMessage(Message{
							Type: DelayMessage,
							Data: &Delay{Url: res.URL, Name: res.Name, Value: res.Value},
						})
						return
					}
					sendMessage(Message{
						Type: DelayMessage,
						Data: &Delay{Url: url, Name: member, Value: -1},
					})
				}(member, testURL, grp.ExpectedStatus)
			}
			wg.Wait()
		}
		fn("")
	}()
}

func handleHealthProbe(fn func(value string)) {
	runLock.RLock()
	testURL := currentTestURL
	hasConfig := currentConfig != nil
	runLock.RUnlock()
	if !hasConfig || !engine.Connected() {
		fn("")
		return
	}
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		res, err := engine.DelayTest(ctx, "GLOBAL", testURL, 5000, "")
		if err != nil || res == nil || res.Value <= 0 {
			fn("")
			return
		}
		fn("ok")
	}()
}

func handleCrash() {
	panic("handle invoke crash")
}

func handleUpdateConfig(bytes []byte) string {
	var params UpdateParams
	if err := json.Unmarshal(bytes, &params); err != nil {
		return err.Error()
	}
	if err := updateConfig(&params); err != nil {
		return err.Error()
	}
	return ""
}

func handleSetupConfig(bytes []byte) string {
	params := defaultSetupParams()
	if err := UnmarshalJson(bytes, params); err != nil {
		coreLogErrorf("unmarshalRawConfig error %v", err)
		_ = setupConfig(defaultSetupParams())
		return err.Error()
	}
	if err := setupConfig(params); err != nil {
		return err.Error()
	}
	return ""
}

func handleGetTrafficFiltered(only bool) string {
	if !only {
		return handleGetTraffic()
	}
	if engine.Connected() {
		t := engine.Traffic(true)
		raw, _ := json.Marshal(map[string]int64{"up": t.Up, "down": t.Down})
		return string(raw)
	}
	up, down := proxiedTrafficNow()
	raw, _ := json.Marshal(map[string]int64{"up": up, "down": down})
	return string(raw)
}

func handleGetTotalTrafficFiltered(only bool) string {
	if !only {
		return handleGetTotalTraffic()
	}
	if engine.Connected() {
		t := engine.Traffic(true)
		raw, _ := json.Marshal(map[string]int64{"up": t.TotalUp, "down": t.TotalDown})
		return string(raw)
	}
	raw, _ := json.Marshal(map[string]int64{"up": proxiedTraffic.up.Load(), "down": proxiedTraffic.down.Load()})
	return string(raw)
}
