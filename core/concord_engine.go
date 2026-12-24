package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"go.yaml.in/yaml/v3"
)

// Concord JSON-RPC 2.0 DTOs (camelCase matching concord-proto).

type concordHelloResult struct {
	Protocol uint32 `json:"protocol"`
	Server   struct {
		Implementation string `json:"implementation"`
		Version        string `json:"version"`
		Build          string `json:"build"`
	} `json:"server"`
}

type concordTraffic struct {
	Up        int64 `json:"up"`
	Down      int64 `json:"down"`
	TotalUp   int64 `json:"totalUp"`
	TotalDown int64 `json:"totalDown"`
}

type concordNodeInfo struct {
	Name     string `json:"name"`
	Type     string `json:"type"`
	Provider string `json:"provider,omitempty"`
}

type concordGroupInfo struct {
	Name           string   `json:"name"`
	Type           string   `json:"type"`
	Now            string   `json:"now,omitempty"`
	All            []string `json:"all,omitempty"`
	TestURL        string   `json:"testUrl"`
	ExpectedStatus string   `json:"expectedStatus,omitempty"`
	Fixed          string   `json:"fixed,omitempty"`
	Hidden         bool     `json:"hidden"`
	Icon           string   `json:"icon"`
	EmptyFallback  string   `json:"emptyFallback"`
}

type concordProxyGroups struct {
	Order  []string           `json:"order"`
	Groups []concordGroupInfo `json:"groups"`
	Nodes  []concordNodeInfo  `json:"nodes"`
}

type concordDelayRecord struct {
	Time  int64  `json:"time"`
	Delay uint16 `json:"delay"`
}

type concordURLHealth struct {
	URL     string               `json:"url"`
	Alive   bool                 `json:"alive"`
	History []concordDelayRecord `json:"history"`
}

type concordProxyState struct {
	Name    string               `json:"name"`
	UDP     bool                 `json:"udp"`
	Alive   bool                 `json:"alive"`
	History []concordDelayRecord `json:"history"`
	Extra   []concordURLHealth   `json:"extra"`
}

type concordProxyStates struct {
	Proxies []concordProxyState `json:"proxies"`
}

type concordDelayResult struct {
	Name  string `json:"name"`
	URL   string `json:"url"`
	Value int32  `json:"value"`
}

type concordSubscriptionInfo struct {
	Upload   int64 `json:"upload"`
	Download int64 `json:"download"`
	Total    int64 `json:"total"`
	Expire   int64 `json:"expire"`
}

type concordProviderInfo struct {
	Name             string                   `json:"name"`
	Type             string                   `json:"type"`
	VehicleType      string                   `json:"vehicleType"`
	Count            uint64                   `json:"count"`
	Path             string                   `json:"path"`
	UpdatedAt        *int64                   `json:"updatedAt,omitempty"`
	SubscriptionInfo *concordSubscriptionInfo `json:"subscriptionInfo,omitempty"`
	TestURL          string                   `json:"testUrl,omitempty"`
	ExpectedStatus   string                   `json:"expectedStatus,omitempty"`
	Behavior         string                   `json:"behavior,omitempty"`
	Format           string                   `json:"format,omitempty"`
}

type concordProviderList struct {
	Providers []concordProviderInfo `json:"providers"`
}

type concordRuleEntry struct {
	Type    string `json:"type"`
	Payload string `json:"payload"`
	Target  string `json:"target"`
}

type concordRuleList struct {
	Rules []concordRuleEntry `json:"rules"`
}

type concordTunState struct {
	Enable              bool     `json:"enable"`
	Device              string   `json:"device"`
	AutoRoute           bool     `json:"autoRoute"`
	AutoDetectInterface bool     `json:"autoDetectInterface"`
	DNSHijack           []string `json:"dnsHijack"`
	MTU                 uint32   `json:"mtu"`
}

type concordGeneralState struct {
	Seq               uint64            `json:"seq"`
	Port              uint16            `json:"port"`
	SocksPort         uint16            `json:"socksPort"`
	RedirPort         uint16            `json:"redirPort"`
	TProxyPort        uint16            `json:"tproxyPort"`
	MixedPort         uint16            `json:"mixedPort"`
	AllowLan          bool              `json:"allowLan"`
	BindAddress       string            `json:"bindAddress"`
	LanAllowedIPs     []string          `json:"lanAllowedIps"`
	LanDisallowedIPs  []string          `json:"lanDisallowedIps"`
	Authentication    []string          `json:"authentication"`
	SkipAuthPrefixes  []string          `json:"skipAuthPrefixes"`
	Mode              string            `json:"mode"`
	LogLevel          string            `json:"logLevel"`
	IPv6              bool              `json:"ipv6"`
	TCPConcurrent     bool              `json:"tcpConcurrent"`
	UnifiedDelay      bool              `json:"unifiedDelay"`
	FindProcessMode   string            `json:"findProcessMode"`
	InterfaceName     string            `json:"interfaceName"`
	RoutingMark       uint32            `json:"routingMark"`
	Sniffing          bool              `json:"sniffing"`
	GlobalUA          string            `json:"globalUa"`
	GeoAutoUpdate     bool              `json:"geoAutoUpdate"`
	GeoUpdateInterval uint32            `json:"geoUpdateInterval"`
	GeoXURL           map[string]string `json:"geoxUrl"`
	Tun               concordTunState   `json:"tun"`
	Selections        map[string]string `json:"selections"`
	FellBack          bool              `json:"fellBack"`
}

type concordEngineStatus struct {
	State  string                `json:"state"`
	Kind   string                `json:"kind,omitempty"`
	Faults []concordServiceFault `json:"faults,omitempty"`
}

type concordServiceFault struct {
	Service string `json:"service"`
	Name    string `json:"name,omitempty"`
	Address string `json:"address,omitempty"`
	Reason  string `json:"reason"`
	Message string `json:"message"`
}

type concordConnectionInfo struct {
	ID                uint64   `json:"id"`
	Start             int64    `json:"start"`
	Network           string   `json:"network"`
	SourceIP          string   `json:"sourceIp"`
	SourcePort        uint16   `json:"sourcePort"`
	DestinationIP     string   `json:"destinationIp,omitempty"`
	DestinationPort   uint16   `json:"destinationPort"`
	Host              string   `json:"host,omitempty"`
	SniffHost         string   `json:"sniffHost,omitempty"`
	InboundType       string   `json:"inboundType"`
	InboundIP         string   `json:"inboundIp,omitempty"`
	InboundPort       uint16   `json:"inboundPort,omitempty"`
	InboundName       string   `json:"inboundName,omitempty"`
	InboundUser       string   `json:"inboundUser,omitempty"`
	DNSMode           string   `json:"dnsMode,omitempty"`
	UID               *uint32  `json:"uid,omitempty"`
	Process           string   `json:"process,omitempty"`
	ProcessPath       string   `json:"processPath,omitempty"`
	RemoteDestination string   `json:"remoteDestination,omitempty"`
	SourceGeoIP       []string `json:"sourceGeoIp,omitempty"`
	DestinationGeoIP  []string `json:"destinationGeoIp,omitempty"`
	SourceASN         string   `json:"sourceAsn,omitempty"`
	DestinationASN    string   `json:"destinationAsn,omitempty"`
	RematchName       string   `json:"rematchName,omitempty"`
	SpecialRules      string   `json:"specialRules,omitempty"`
	SpecialProxy      string   `json:"specialProxy,omitempty"`
	Chains            []string `json:"chains"`
	Rule              string   `json:"rule"`
	RulePayload       string   `json:"rulePayload,omitempty"`
	Upload            uint64   `json:"upload"`
	Download          uint64   `json:"download"`
}

type concordConnectionSnapshot struct {
	Connections []concordConnectionInfo `json:"connections"`
}

type concordConnectionCounter struct {
	ID       uint64 `json:"id"`
	Upload   uint64 `json:"upload"`
	Download uint64 `json:"download"`
}

type concordConnectionDelta struct {
	Opened   []concordConnectionInfo    `json:"opened"`
	Closed   []uint64                   `json:"closed"`
	Counters []concordConnectionCounter `json:"counters"`
}

type concordLogEntry struct {
	Level string `json:"level"`
	Time  int64  `json:"time"`
	Text  string `json:"text"`
}

type concordDNSEntry struct {
	ID        uint64   `json:"id"`
	Domain    string   `json:"domain"`
	Type      string   `json:"type"`
	Initiator string   `json:"initiator"`
	Upstream  string   `json:"upstream,omitempty"`
	Cached    bool     `json:"cached"`
	Answers   []string `json:"answers"`
	Rcode     string   `json:"rcode,omitempty"`
	Error     string   `json:"error,omitempty"`
	Delay     int64    `json:"delay"`
	Time      int64    `json:"time"`
}

type concordCoreEvent struct {
	Type  string `json:"type"`
	Name  string `json:"name,omitempty"`
	URL   string `json:"url,omitempty"`
	Value int32  `json:"value,omitempty"`
}

type concordCoreStats struct {
	RSS uint64 `json:"rss"`
}

type concordOutboundIPReply struct {
	URL     string   `json:"url"`
	Body    string   `json:"body"`
	Delay   int64    `json:"delay"`
	Chains  []string `json:"chains"`
	Error   string   `json:"error,omitempty"`
	Epoch   uint64   `json:"epoch"`
	Version uint64   `json:"version"`
}

type concordServiceItem struct {
	Name      string   `json:"name"`
	Status    string   `json:"status"`
	Region    string   `json:"region,omitempty"`
	IP        string   `json:"ip,omitempty"`
	Delay     int64    `json:"delay,omitempty"`
	Chains    []string `json:"chains,omitempty"`
	CheckedAt int64    `json:"checkedAt"`
	Epoch     uint64   `json:"epoch"`
	Version   uint64   `json:"version"`
}

type concordServiceList struct {
	Items []concordServiceItem `json:"items"`
}

type concordConfigValidateResult struct {
	Issues []struct {
		Path    string `json:"path,omitempty"`
		Message string `json:"message"`
	} `json:"issues"`
}

type concordIssueList struct {
	Issues []struct {
		Index   uint32 `json:"index"`
		Message string `json:"message"`
	} `json:"issues"`
}

// Clash-API connection shape expected by Flutter (lib/models/common.dart TrackerInfo).
type clashMetadata struct {
	UID               uint32   `json:"uid"`
	Network           string   `json:"network"`
	Type              string   `json:"type"`
	SourceIP          string   `json:"sourceIP"`
	DestinationIP     string   `json:"destinationIP"`
	SourcePort        string   `json:"sourcePort"`
	DestinationPort   string   `json:"destinationPort"`
	InboundIP         string   `json:"inboundIP"`
	InboundPort       string   `json:"inboundPort"`
	InboundName       string   `json:"inboundName"`
	InboundUser       string   `json:"inboundUser"`
	Host              string   `json:"host"`
	DNSMode           string   `json:"dnsMode"`
	Process           string   `json:"process"`
	ProcessPath       string   `json:"processPath"`
	RemoteDestination string   `json:"remoteDestination"`
	SourceGeoIP       []string `json:"sourceGeoIP"`
	DestinationGeoIP  []string `json:"destinationGeoIP"`
	DestinationIPASN  string   `json:"destinationIPASN"`
	SourceIPASN       string   `json:"sourceIPASN"`
	SpecialRules      string   `json:"specialRules"`
	SpecialProxy      string   `json:"specialProxy"`
}

type clashTrackerInfo struct {
	ID          string        `json:"id"`
	Metadata    clashMetadata `json:"metadata"`
	Upload      int64         `json:"upload"`
	Download    int64         `json:"download"`
	Start       time.Time     `json:"start"`
	Chains      []string      `json:"chains"`
	Rule        string        `json:"rule"`
	RulePayload string        `json:"rulePayload"`
}

type clashConnectionSnapshot struct {
	DownloadTotal int64              `json:"downloadTotal"`
	UploadTotal   int64              `json:"uploadTotal"`
	Connections   []clashTrackerInfo `json:"connections"`
	Memory        uint64             `json:"memory"`
}

func toClashTrackerInfo(c concordConnectionInfo) clashTrackerInfo {
	var uid uint32
	if c.UID != nil {
		uid = *c.UID
	}
	host := c.Host
	if host == "" {
		host = c.SniffHost
	}
	chains := c.Chains
	if chains == nil {
		chains = []string{}
	}
	srcGeo := c.SourceGeoIP
	if srcGeo == nil {
		srcGeo = []string{}
	}
	dstGeo := c.DestinationGeoIP
	if dstGeo == nil {
		dstGeo = []string{}
	}
	inboundPort := ""
	if c.InboundPort != 0 {
		inboundPort = strconv.Itoa(int(c.InboundPort))
	}
	return clashTrackerInfo{
		ID: strconv.FormatUint(c.ID, 10),
		Metadata: clashMetadata{
			UID:               uid,
			Network:           c.Network,
			Type:              c.InboundType,
			SourceIP:          c.SourceIP,
			DestinationIP:     c.DestinationIP,
			SourcePort:        strconv.Itoa(int(c.SourcePort)),
			DestinationPort:   strconv.Itoa(int(c.DestinationPort)),
			InboundIP:         c.InboundIP,
			InboundPort:       inboundPort,
			InboundName:       c.InboundName,
			InboundUser:       c.InboundUser,
			Host:              host,
			DNSMode:           c.DNSMode,
			Process:           c.Process,
			ProcessPath:       c.ProcessPath,
			RemoteDestination: c.RemoteDestination,
			SourceGeoIP:       srcGeo,
			DestinationGeoIP:  dstGeo,
			DestinationIPASN:  c.DestinationASN,
			SourceIPASN:       c.SourceASN,
			SpecialRules:      c.SpecialRules,
			SpecialProxy:      c.SpecialProxy,
		},
		Upload:      int64(c.Upload),
		Download:    int64(c.Download),
		Start:       time.UnixMilli(c.Start).UTC(),
		Chains:      chains,
		Rule:        c.Rule,
		RulePayload: c.RulePayload,
	}
}

// concordEngine owns the active Concord RPC session and live stream projections.
type concordEngine struct {
	initMu         sync.Mutex
	mu             sync.RWMutex
	rpc            *concordRPC
	driver         concordDriver
	homeDir        string
	sdkInt         int
	hostCredUser   string
	hostCredPass   string
	serverVersion  string
	configFilePath string

	subs       []*concordSubscription
	connSub    *concordSubscription
	udpBridges []*udpTokenBridge

	internalSocksPort atomic.Int32

	trafficMu    sync.RWMutex
	totalTraffic concordTraffic
	proxyTraffic concordTraffic

	connMu      sync.RWMutex
	connections map[uint64]concordConnectionInfo

	engineStatusMu sync.RWMutex
	engineStatus   concordEngineStatus

	// Forwarded to UI RequestMessage when uiActive is true.
	forwardRequests atomic.Bool
}

var engine = newConcordEngine()

func newConcordEngine() *concordEngine {
	var raw [16]byte
	_, _ = rand.Read(raw[:])
	return &concordEngine{
		hostCredUser: "flclashm-host",
		hostCredPass: hex.EncodeToString(raw[:]),
		connections:  make(map[uint64]concordConnectionInfo),
	}
}

func (e *concordEngine) hostCredential() string {
	e.mu.RLock()
	defer e.mu.RUnlock()
	return e.hostCredUser + ":" + e.hostCredPass
}

func (e *concordEngine) HomeDir() string {
	e.mu.RLock()
	defer e.mu.RUnlock()
	return e.homeDir
}

func (e *concordEngine) SetHomeDir(dir string) {
	e.mu.Lock()
	e.homeDir = dir
	e.mu.Unlock()
}

func (e *concordEngine) Connected() bool {
	e.mu.RLock()
	defer e.mu.RUnlock()
	return e.rpc != nil && !e.rpc.closed.Load()
}

func (e *concordEngine) ServerVersion() string {
	e.mu.RLock()
	defer e.mu.RUnlock()
	return e.serverVersion
}

func (e *concordEngine) client() (*concordRPC, error) {
	e.mu.RLock()
	rpc := e.rpc
	e.mu.RUnlock()
	if rpc == nil || rpc.closed.Load() {
		return nil, errConcordUnavailable
	}
	return rpc, nil
}

func (e *concordEngine) Init(ctx context.Context, homeDir string, sdkInt int) error {
	e.initMu.Lock()
	defer e.initMu.Unlock()

	driver := activeConcordDriver()
	e.mu.Lock()
	e.homeDir = homeDir
	e.sdkInt = sdkInt
	if e.rpc != nil && !e.rpc.closed.Load() && e.driver == driver {
		rpc := e.rpc
		e.mu.Unlock()
		return e.initCore(ctx, rpc, homeDir, sdkInt)
	}
	e.closeLocked()
	e.mu.Unlock()

	rpc, err := openConcordRPC(driver)
	if err != nil {
		return err
	}

	var hello concordHelloResult
	if err := rpc.Call(ctx, "core.hello", map[string]any{
		"protocol": map[string]uint32{"min": 1, "max": 1},
		"client":   map[string]string{"name": "flclashm", "version": "1"},
	}, &hello); err != nil {
		rpc.Close()
		return fmt.Errorf("concord core.hello: %w", err)
	}

	if err := e.initCore(ctx, rpc, homeDir, sdkInt); err != nil {
		rpc.Close()
		return err
	}

	e.mu.Lock()
	if e.rpc != nil && !e.rpc.closed.Load() && e.driver == driver {
		existing := e.rpc
		e.mu.Unlock()
		rpc.Close()
		return e.initCore(ctx, existing, homeDir, sdkInt)
	}
	e.closeLocked()
	e.rpc = rpc
	e.driver = driver
	e.serverVersion = hello.Server.Version
	e.mu.Unlock()

	e.startStreams(ctx, rpc)
	return nil
}

func (e *concordEngine) initCore(ctx context.Context, rpc *concordRPC, homeDir string, sdkInt int) error {
	params := map[string]any{
		"home": homeDir,
	}
	if sdkInt > 0 {
		params["sdkInt"] = sdkInt
	}
	if err := rpc.Call(ctx, "core.init", params, nil); err != nil {
		return fmt.Errorf("concord core.init: %w", err)
	}
	return nil
}

func (e *concordEngine) closeLocked() {
	for _, sub := range e.subs {
		sub.Close()
	}
	e.subs = nil
	if e.connSub != nil {
		e.connSub.Close()
		e.connSub = nil
	}
	for _, bridge := range e.udpBridges {
		bridge.Close()
	}
	e.udpBridges = nil
	e.internalSocksPort.Store(0)
	if e.rpc != nil {
		e.rpc.Close()
		e.rpc = nil
	}
	e.driver = nil
	e.connMu.Lock()
	e.connections = make(map[uint64]concordConnectionInfo)
	e.connMu.Unlock()
	e.trafficMu.Lock()
	e.totalTraffic = concordTraffic{}
	e.proxyTraffic = concordTraffic{}
	e.trafficMu.Unlock()
}

func (e *concordEngine) Close() {
	e.mu.Lock()
	e.closeLocked()
	e.mu.Unlock()
}

func (e *concordEngine) applyConnectionsSnapshot(snap json.RawMessage) {
	var snapshot concordConnectionSnapshot
	if len(snap) > 0 && json.Unmarshal(snap, &snapshot) == nil {
		e.connMu.Lock()
		e.connections = make(map[uint64]concordConnectionInfo, len(snapshot.Connections))
		for _, conn := range snapshot.Connections {
			e.connections[conn.ID] = conn
		}
		e.connMu.Unlock()
	}
}

func (e *concordEngine) handleConnectionsEvents(rpc *concordRPC, events []json.RawMessage, _ uint64, resync bool) {
	if resync {
		go e.resyncConnections(rpc)
		return
	}
	for _, raw := range events {
		var delta concordConnectionDelta
		if json.Unmarshal(raw, &delta) != nil {
			continue
		}
		var newlyOpened []clashTrackerInfo
		e.connMu.Lock()
		for _, conn := range delta.Opened {
			_, existed := e.connections[conn.ID]
			e.connections[conn.ID] = conn
			if !existed && e.forwardRequests.Load() && uiActive.Load() {
				newlyOpened = append(newlyOpened, toClashTrackerInfo(conn))
			}
		}
		for _, counter := range delta.Counters {
			if conn, ok := e.connections[counter.ID]; ok {
				conn.Upload = counter.Upload
				conn.Download = counter.Download
				e.connections[counter.ID] = conn
			}
		}
		for _, id := range delta.Closed {
			delete(e.connections, id)
		}
		e.connMu.Unlock()
		for _, tracker := range newlyOpened {
			sendMessage(Message{
				Type: RequestMessage,
				Data: tracker,
			})
		}
	}
}

func (e *concordEngine) startStreams(ctx context.Context, rpc *concordRPC) {
	var subs []*concordSubscription

	// 1. Total traffic stream
	applyTotalTraffic := func(raw json.RawMessage) {
		var sample concordTraffic
		if len(raw) > 0 && json.Unmarshal(raw, &sample) == nil {
			e.trafficMu.Lock()
			e.totalTraffic = sample
			e.trafficMu.Unlock()
		}
	}
	if sub, _, err := rpc.SubscribeWithSnapshot(ctx, "traffic.watch", map[string]any{
		"intervalMs": 1000,
		"onlyProxy":  false,
	}, applyTotalTraffic, func(events []json.RawMessage, _ uint64, _ bool) {
		for _, raw := range events {
			applyTotalTraffic(raw)
		}
	}); err == nil {
		subs = append(subs, sub)
	}

	// 2. Proxied-only traffic stream
	applyProxyTraffic := func(raw json.RawMessage) {
		var sample concordTraffic
		if len(raw) > 0 && json.Unmarshal(raw, &sample) == nil {
			e.trafficMu.Lock()
			e.proxyTraffic = sample
			e.trafficMu.Unlock()
		}
	}
	if sub, _, err := rpc.SubscribeWithSnapshot(ctx, "traffic.watch", map[string]any{
		"intervalMs": 1000,
		"onlyProxy":  true,
	}, applyProxyTraffic, func(events []json.RawMessage, _ uint64, _ bool) {
		for _, raw := range events {
			applyProxyTraffic(raw)
		}
	}); err == nil {
		subs = append(subs, sub)
	}

	// 3. Connections stream
	var connSub *concordSubscription
	if sub, _, err := rpc.SubscribeWithSnapshot(ctx, "connection.watch", map[string]any{
		"counters": true,
	}, e.applyConnectionsSnapshot, func(events []json.RawMessage, dropped uint64, resync bool) {
		e.handleConnectionsEvents(rpc, events, dropped, resync)
	}); err == nil {
		connSub = sub
	}

	// 4. Core events stream (delays + state changes)
	if sub, _, err := rpc.Subscribe(ctx, "events.watch", map[string]any{
		"delays": true,
		"state":  true,
	}, func(events []json.RawMessage, _ uint64, _ bool) {
		for _, raw := range events {
			var ev concordCoreEvent
			if json.Unmarshal(raw, &ev) != nil {
				continue
			}
			switch ev.Type {
			case "delay":
				if uiActive.Load() {
					sendMessage(Message{
						Type: DelayMessage,
						Data: &Delay{
							Url:   ev.URL,
							Name:  ev.Name,
							Value: ev.Value,
						},
					})
				}
			case "stateChanged":
				go refreshRoute()
			}
		}
	}); err == nil {
		subs = append(subs, sub)
	}

	// 5. Log stream
	if sub, _, err := rpc.Subscribe(ctx, "log.watch", map[string]any{
		"ignoreLogLevel": false,
	}, func(events []json.RawMessage, _ uint64, _ bool) {
		for _, raw := range events {
			var entry concordLogEntry
			if json.Unmarshal(raw, &entry) == nil {
				emitCoreLog(parseCoreLogLevel(entry.Level), entry.Text)
			}
		}
	}); err == nil {
		subs = append(subs, sub)
	}

	// 6. DNS stream
	if sub, _, err := rpc.Subscribe(ctx, "dns.watch", map[string]any{}, func(events []json.RawMessage, _ uint64, _ bool) {
		if !hostWantsEvents() {
			return
		}
		for _, raw := range events {
			var entry concordDNSEntry
			if json.Unmarshal(raw, &entry) != nil {
				continue
			}
			answers := entry.Answers
			if answers == nil {
				answers = []string{}
			}
			publishDNSQuery(DnsQuery{
				Domain:    entry.Domain,
				Type:      entry.Type,
				Initiator: entry.Initiator,
				Upstream:  entry.Upstream,
				Cached:    entry.Cached,
				Answers:   answers,
				Rcode:     entry.Rcode,
				Error:     entry.Error,
				Delay:     entry.Delay,
				Time:      time.UnixMilli(entry.Time).UTC(),
			})
		}
	}); err == nil {
		subs = append(subs, sub)
	}

	// 7. Engine state stream (tracks faults & running state)
	applyEngineStatus := func(raw json.RawMessage) {
		var status concordEngineStatus
		if len(raw) > 0 && json.Unmarshal(raw, &status) == nil {
			e.engineStatusMu.Lock()
			e.engineStatus = status
			e.engineStatusMu.Unlock()
		}
	}
	if sub, _, err := rpc.SubscribeWithSnapshot(ctx, "engine.state", map[string]any{}, applyEngineStatus, func(events []json.RawMessage, _ uint64, _ bool) {
		for _, raw := range events {
			applyEngineStatus(raw)
		}
	}); err == nil {
		subs = append(subs, sub)
	}

	e.mu.Lock()
	if e.rpc != rpc {
		e.mu.Unlock()
		for _, sub := range subs {
			sub.Close()
		}
		if connSub != nil {
			connSub.Close()
		}
		return
	}
	e.subs = append(e.subs, subs...)
	oldConnSub := e.connSub
	e.connSub = connSub
	e.mu.Unlock()
	if oldConnSub != nil {
		oldConnSub.Close()
	}
}

func (e *concordEngine) resyncConnections(rpc *concordRPC) {
	e.mu.RLock()
	active := e.rpc == rpc
	e.mu.RUnlock()
	if !active || rpc == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	sub, _, err := rpc.SubscribeWithSnapshot(ctx, "connection.watch", map[string]any{
		"counters": true,
	}, e.applyConnectionsSnapshot, func(events []json.RawMessage, dropped uint64, resync bool) {
		e.handleConnectionsEvents(rpc, events, dropped, resync)
	})
	if err != nil {
		return
	}
	e.mu.Lock()
	if e.rpc != rpc {
		e.mu.Unlock()
		sub.Close()
		return
	}
	oldSub := e.connSub
	e.connSub = sub
	e.mu.Unlock()
	if oldSub != nil {
		oldSub.Close()
	}
}

func (e *concordEngine) SetPlatformHost(host *concordPlatformCallbacks) error {
	e.mu.RLock()
	driver := e.driver
	e.mu.RUnlock()
	if driver == nil {
		driver = activeConcordDriver()
	}
	return driver.SetPlatformHost(host)
}

func (e *concordEngine) AdoptFD(fd int) (uint64, error) {
	e.mu.RLock()
	driver := e.driver
	e.mu.RUnlock()
	if driver == nil {
		driver = activeConcordDriver()
	}
	return driver.AdoptFD(fd)
}

func (e *concordEngine) ApplyConfig(
	ctx context.Context,
	rawConfig map[string]any,
	selected map[string]string,
	testURL string,
) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	home := e.HomeDir()
	if home == "" {
		return errors.New("concord home directory is not initialized")
	}

	// Clone config and strip external-controller fields (owned by Go backend_controller.go)
	// and disable desktop auto-TUN (Android TUN is explicitly started via tun.start).
	staged := cloneRuntimeRawConfig(rawConfig)
	delete(staged, "external-controller")
	delete(staged, "external-controller-tls")
	delete(staged, "external-controller-unix")
	delete(staged, "external-controller-pipe")
	delete(staged, "external-ui")
	delete(staged, "external-ui-url")
	delete(staged, "external-ui-name")
	delete(staged, "secret")
	if tunMap, ok := staged["tun"].(map[string]any); ok {
		tunMap["enable"] = false
	}

	// Adapt local external-transport SOCKS5 proxies that require FlClashM's
	// authenticated UDP token (`flclashm-udp-token`) via an in-process loopback
	// bridge so Concord's standard RFC 1928/1929 SOCKS5 outbound works end-to-end.
	var newBridges []*udpTokenBridge
	closeNewBridges := func() {
		for _, b := range newBridges {
			b.Close()
		}
	}
	if rawProxies, ok := staged["proxies"].([]any); ok {
		for _, item := range rawProxies {
			m, ok := item.(map[string]any)
			if !ok {
				continue
			}
			useToken, _ := m["flclashm-udp-token"].(bool)
			if !useToken {
				continue
			}
			host, _ := m["server"].(string)
			user, _ := m["username"].(string)
			pass, _ := m["password"].(string)
			port := 0
			switch v := m["port"].(type) {
			case int:
				port = v
			case int32:
				port = int(v)
			case int64:
				port = int(v)
			case uint16:
				port = int(v)
			case uint64:
				port = int(v)
			case float64:
				port = int(v)
			case json.Number:
				n, _ := v.Int64()
				port = int(n)
			case string:
				n, _ := strconv.Atoi(strings.TrimSpace(v))
				port = n
			}
			bridge, bridgeErr := startUDPTokenBridge(host, port, user, pass)
			if bridgeErr != nil {
				closeNewBridges()
				return fmt.Errorf("start udp token bridge: %w", bridgeErr)
			}
			newBridges = append(newBridges, bridge)
			m["port"] = bridge.Port()
			delete(m, "flclashm-udp-token")
		}
	}

	// Stage a private authenticated loopback SOCKS5 listener inside Concord so
	// internal tunnel HTTP requests and probes still traverse Concord rules even
	// in VPN-only mode when user mixed-port and socks-port are both 0.
	internalPort := allocateLoopbackPort()
	if internalPort > 0 {
		e.mu.RLock()
		credUser, credPass := e.hostCredUser, e.hostCredPass
		e.mu.RUnlock()
		var listeners []any
		if existing, ok := staged["listeners"].([]any); ok {
			for _, item := range existing {
				if m, ok := item.(map[string]any); ok && m["name"] == "__flclashm_internal_socks" {
					continue
				}
				listeners = append(listeners, item)
			}
		}
		listeners = append(listeners, map[string]any{
			"name":   "__flclashm_internal_socks",
			"type":   "socks",
			"listen": "127.0.0.1",
			"port":   internalPort,
			"udp":    false,
			"users": []map[string]any{
				{
					"username": credUser,
					"password": credPass,
				},
			},
		})
		staged["listeners"] = listeners
	}

	yamlBytes, err := yaml.Marshal(staged)
	if err != nil {
		closeNewBridges()
		return fmt.Errorf("marshal concord config: %w", err)
	}
	cfgDir := filepath.Join(home, "backend")
	if err := os.MkdirAll(cfgDir, 0o700); err != nil {
		closeNewBridges()
		return err
	}
	cfgPath := filepath.Join(cfgDir, "concord-runtime.yaml")
	tmpPath := cfgPath + ".tmp"
	if err := os.WriteFile(tmpPath, yamlBytes, 0o600); err != nil {
		closeNewBridges()
		return err
	}
	if err := os.Rename(tmpPath, cfgPath); err != nil {
		_ = os.Remove(tmpPath)
		closeNewBridges()
		return err
	}

	if selected == nil {
		selected = map[string]string{}
	}
	params := map[string]any{
		"source": map[string]any{
			"whole": map[string]any{
				"path":      cfgPath,
				"selection": selected,
				"options": map[string]any{
					"testUrl": testURL,
				},
				"host": map[string]any{
					"externalController": "",
					"hostCredential":     e.hostCredential(),
				},
			},
		},
	}
	if err := rpc.Call(ctx, "config.apply", params, nil); err != nil {
		closeNewBridges()
		return err
	}
	e.mu.Lock()
	if e.rpc != rpc {
		e.mu.Unlock()
		closeNewBridges()
		return errors.New("concord session changed during config.apply")
	}
	oldBridges := e.udpBridges
	e.udpBridges = newBridges
	e.internalSocksPort.Store(int32(internalPort))
	e.mu.Unlock()
	for _, b := range oldBridges {
		b.Close()
	}
	return nil
}

func allocateLoopbackPort() int {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0
	}
	defer ln.Close()
	addr, ok := ln.Addr().(*net.TCPAddr)
	if !ok {
		return 0
	}
	return addr.Port
}

func (e *concordEngine) PatchConfig(ctx context.Context, patch map[string]any) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "config.patch", patch, nil)
}

func (e *concordEngine) StartEngine(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "engine.start", nil, nil)
}

func (e *concordEngine) StopEngine(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "engine.stop", nil, nil)
}

func (e *concordEngine) StartInheritedTun(
	ctx context.Context,
	handle uint64,
	mtu uint32,
	addresses []string,
	dns []string,
) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	params := map[string]any{
		"source": map[string]any{
			"kind":   "inherited",
			"handle": handle,
		},
		"address": addresses,
		"dns":     dns,
	}
	if mtu > 0 {
		params["mtu"] = mtu
	}
	return rpc.Call(ctx, "tun.start", params, nil)
}

func (e *concordEngine) StopTun(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "tun.stop", nil, nil)
}

func (e *concordEngine) General(ctx context.Context) (*concordGeneralState, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordGeneralState
	if err := rpc.Call(ctx, "config.general", nil, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) ProxyGroups(ctx context.Context) (*concordProxyGroups, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordProxyGroups
	if err := rpc.Call(ctx, "proxy.groups", nil, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) ProxyStates(ctx context.Context, names []string) (*concordProxyStates, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	params := map[string]any{}
	if names != nil {
		params["names"] = names
	}
	var out concordProxyStates
	if err := rpc.Call(ctx, "proxy.states", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) SelectProxy(ctx context.Context, group, proxy string) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "proxy.select", map[string]string{
		"group": group,
		"proxy": proxy,
	}, nil)
}

func (e *concordEngine) ProxyDefinition(ctx context.Context, name string) (map[string]any, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out struct {
		Proxy map[string]any `json:"proxy"`
	}
	if err := rpc.Call(ctx, "proxy.definition", map[string]string{"name": name}, &out); err != nil {
		return nil, err
	}
	return out.Proxy, nil
}

func (e *concordEngine) DelayTest(ctx context.Context, proxy, url string, timeoutMs uint64, expected string) (*concordDelayResult, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	params := map[string]any{"proxy": proxy}
	if url != "" {
		params["url"] = url
	}
	if timeoutMs > 0 {
		params["timeout"] = timeoutMs
	}
	if expected != "" {
		params["expected"] = expected
	}
	var out concordDelayResult
	if err := rpc.Call(ctx, "delay.test", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) Providers(ctx context.Context) ([]concordProviderInfo, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordProviderList
	if err := rpc.Call(ctx, "provider.list", nil, &out); err != nil {
		return nil, err
	}
	return out.Providers, nil
}

func (e *concordEngine) Provider(ctx context.Context, name string) (*concordProviderInfo, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordProviderInfo
	if err := rpc.Call(ctx, "provider.get", map[string]string{"name": name}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) UpdateProvider(ctx context.Context, name string) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "provider.update", map[string]string{"name": name}, nil)
}

func (e *concordEngine) SideLoadProvider(ctx context.Context, name, data string) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "provider.sideLoad", map[string]string{
		"name": name,
		"data": data,
	}, nil)
}

func (e *concordEngine) ProviderHealthCheck(ctx context.Context, name string) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "provider.healthCheck", map[string]string{"name": name}, nil)
}

func (e *concordEngine) Rules(ctx context.Context) ([]concordRuleEntry, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordRuleList
	if err := rpc.Call(ctx, "rule.list", nil, &out); err != nil {
		return nil, err
	}
	return out.Rules, nil
}

func (e *concordEngine) UpdateGeo(ctx context.Context, kind string) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "geo.update", map[string]string{"type": kind}, nil)
}

func (e *concordEngine) CloseConnections(ctx context.Context, ids []uint64, all bool) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	params := map[string]any{"all": all}
	if len(ids) > 0 {
		params["ids"] = ids
	}
	return rpc.Call(ctx, "connection.close", params, nil)
}

func (e *concordEngine) ResetNetwork(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "network.reset", nil, nil)
}

func (e *concordEngine) UpdateNetwork(ctx context.Context, dnsServers []string, interfaceChanged bool) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	params := map[string]any{
		"interfaceChanged": interfaceChanged,
	}
	if dnsServers != nil {
		params["dnsServers"] = dnsServers
	}
	return rpc.Call(ctx, "network.update", params, nil)
}

func (e *concordEngine) ClearDNSCache(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "dns.clearCache", nil, nil)
}

func (e *concordEngine) FlushFakeIP(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "dns.flushFakeIp", nil, nil)
}

func (e *concordEngine) ResetTraffic(ctx context.Context) error {
	e.trafficMu.Lock()
	e.totalTraffic = concordTraffic{}
	e.proxyTraffic = concordTraffic{}
	e.trafficMu.Unlock()
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "traffic.reset", nil, nil)
}

func (e *concordEngine) Stats(ctx context.Context) (*concordCoreStats, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordCoreStats
	if err := rpc.Call(ctx, "core.stats", map[string]string{"view": "summary"}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) ReleaseMemory(ctx context.Context) error {
	rpc, err := e.client()
	if err != nil {
		return err
	}
	return rpc.Call(ctx, "core.releaseMemory", nil, nil)
}

func (e *concordEngine) ValidateConfigFile(ctx context.Context, path string) ([]string, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordConfigValidateResult
	if err := rpc.Call(ctx, "config.validate", map[string]any{
		"profile": map[string]string{"path": path},
	}, &out); err != nil {
		return nil, err
	}
	issues := make([]string, 0, len(out.Issues))
	for _, issue := range out.Issues {
		if issue.Path != "" {
			issues = append(issues, issue.Path+": "+issue.Message)
		} else {
			issues = append(issues, issue.Message)
		}
	}
	return issues, nil
}

func (e *concordEngine) ValidateProxies(ctx context.Context, proxies []map[string]any) ([]string, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	var out concordIssueList
	if err := rpc.Call(ctx, "validate.proxies", map[string]any{
		"proxies": proxies,
	}, &out); err != nil {
		return nil, err
	}
	results := make([]string, len(proxies))
	for _, issue := range out.Issues {
		if int(issue.Index) < len(results) {
			results[issue.Index] = issue.Message
		}
	}
	return results, nil
}

func (e *concordEngine) ProbeOutboundIP(ctx context.Context, proxy string, urls []string, timeoutMs uint64) (*concordOutboundIPReply, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	params := map[string]any{
		"proxy": proxy,
		"urls":  urls,
	}
	if timeoutMs > 0 {
		params["timeout"] = timeoutMs
	}
	var out concordOutboundIPReply
	if err := rpc.Call(ctx, "probe.outboundIp", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (e *concordEngine) ProbeServices(ctx context.Context, proxy string, names []string, timeoutMs uint64) ([]concordServiceItem, error) {
	rpc, err := e.client()
	if err != nil {
		return nil, err
	}
	params := map[string]any{
		"proxy": proxy,
		"names": names,
	}
	if timeoutMs > 0 {
		params["timeout"] = timeoutMs
	}
	var out concordServiceList
	if err := rpc.Call(ctx, "probe.services", params, &out); err != nil {
		return nil, err
	}
	return out.Items, nil
}

func (e *concordEngine) Traffic(onlyProxy bool) concordTraffic {
	e.trafficMu.RLock()
	defer e.trafficMu.RUnlock()
	if onlyProxy {
		return e.proxyTraffic
	}
	return e.totalTraffic
}

func (e *concordEngine) EngineStatus() concordEngineStatus {
	e.engineStatusMu.RLock()
	defer e.engineStatusMu.RUnlock()
	return e.engineStatus
}

func (e *concordEngine) ConnectionsSnapshot() clashConnectionSnapshot {
	e.connMu.RLock()
	list := make([]clashTrackerInfo, 0, len(e.connections))
	for _, conn := range e.connections {
		list = append(list, toClashTrackerInfo(conn))
	}
	e.connMu.RUnlock()
	slices.SortFunc(list, func(a, b clashTrackerInfo) int {
		if a.Start.Before(b.Start) {
			return -1
		}
		if a.Start.After(b.Start) {
			return 1
		}
		return strings.Compare(a.ID, b.ID)
	})
	traffic := e.Traffic(false)
	return clashConnectionSnapshot{
		DownloadTotal: traffic.TotalDown,
		UploadTotal:   traffic.TotalUp,
		Connections:   list,
		Memory:        currentCoreMemory(),
	}
}

func (e *concordEngine) ConnectionCount() int {
	e.connMu.RLock()
	defer e.connMu.RUnlock()
	return len(e.connections)
}

func (e *concordEngine) ActiveChains() [][]string {
	e.connMu.RLock()
	defer e.connMu.RUnlock()
	out := make([][]string, 0, len(e.connections))
	for _, conn := range e.connections {
		out = append(out, append([]string(nil), conn.Chains...))
	}
	return out
}

func (e *concordEngine) ActiveConnectionsForProxy(name string) int {
	e.connMu.RLock()
	defer e.connMu.RUnlock()
	count := 0
	for _, conn := range e.connections {
		if slices.Contains(conn.Chains, name) {
			count++
		}
	}
	return count
}

// DialTunnelTCP opens a TCP connection through Concord's loopback SOCKS5/mixed
// listener (or private internal loopback SOCKS5 listener in VPN-only mode) using
// the engine's private hostCredential. When Concord is connected, it refuses to
// silently fall back to a direct host dial if no loopback listener is active.
func (e *concordEngine) DialTunnelTCP(ctx context.Context, address string) (net.Conn, error) {
	if e.Connected() {
		port := localInboundSocksPort()
		if port == 0 {
			runLock.RLock()
			running := isRunning
			runLock.RUnlock()
			if running {
				port = int(e.internalSocksPort.Load())
			}
		}
		if port <= 0 {
			return nil, errors.New("concord loopback tunnel listener is not available")
		}
		e.mu.RLock()
		user, pass := e.hostCredUser, e.hostCredPass
		e.mu.RUnlock()
		return dialSOCKS5TCP(ctx, net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), user, pass, address)
	}
	return (&net.Dialer{}).DialContext(ctx, "tcp", address)
}

// LookupConnectionRoute returns the live Concord route (chains, rule, payload)
// for a loopback inbound connection identified by its local TCP source port.
func (e *concordEngine) LookupConnectionRoute(ctx context.Context, localPort uint16) *probeRoute {
	if localPort == 0 || !e.Connected() {
		return nil
	}
	find := func() *probeRoute {
		e.connMu.RLock()
		defer e.connMu.RUnlock()
		for _, conn := range e.connections {
			if conn.SourcePort != localPort {
				continue
			}
			if conn.SourceIP != "127.0.0.1" && conn.SourceIP != "::1" && conn.SourceIP != "" {
				continue
			}
			return &probeRoute{
				chains:      slices.Clone(conn.Chains),
				rule:        conn.Rule,
				rulePayload: conn.RulePayload,
			}
		}
		return nil
	}
	if route := find(); route != nil {
		return route
	}
	deadline := time.Now().Add(150 * time.Millisecond)
	for time.Now().Before(deadline) {
		select {
		case <-ctx.Done():
			return nil
		case <-time.After(10 * time.Millisecond):
		}
		if route := find(); route != nil {
			return route
		}
	}
	return nil
}

// buildClashProxiesMap converts Concord's proxy.groups + proxy.states replies into
// the Clash REST API /proxies map expected by Flutter and external controllers.
func buildClashProxiesMap(groups *concordProxyGroups, states *concordProxyStates) map[string]any {
	result := make(map[string]any)
	if groups == nil {
		return result
	}
	stateByName := make(map[string]concordProxyState)
	if states != nil {
		for _, st := range states.Proxies {
			stateByName[st.Name] = st
		}
	}

	formatHistory := func(records []concordDelayRecord) []map[string]any {
		out := make([]map[string]any, 0, len(records))
		for _, r := range records {
			out = append(out, map[string]any{
				"time":  time.UnixMilli(r.Time).UTC().Format(time.RFC3339),
				"delay": r.Delay,
			})
		}
		return out
	}

	baseItem := func(name, kind, provider string, st *concordProxyState) map[string]any {
		alive := true
		udp := false
		history := []map[string]any{}
		extra := map[string]any{}
		if st != nil {
			alive = st.Alive
			udp = st.UDP
			history = formatHistory(st.History)
			for _, u := range st.Extra {
				extra[u.URL] = map[string]any{
					"alive":   u.Alive,
					"history": formatHistory(u.History),
				}
			}
		}
		item := map[string]any{
			"name":          name,
			"type":          kind,
			"udp":           udp,
			"alive":         alive,
			"history":       history,
			"extra":         extra,
			"provider-name": provider,
		}
		proxyDescMu.RLock()
		desc := proxyDescriptions[name]
		proxyDescMu.RUnlock()
		if desc != "" {
			item["serverDescription"] = desc
		}
		return item
	}

	for _, node := range groups.Nodes {
		var st *concordProxyState
		if s, ok := stateByName[node.Name]; ok {
			st = &s
		}
		item := baseItem(node.Name, node.Type, node.Provider, st)
		item["id"] = ""
		result[node.Name] = item
	}
	for _, grp := range groups.Groups {
		var st *concordProxyState
		if s, ok := stateByName[grp.Name]; ok {
			st = &s
		}
		item := baseItem(grp.Name, grp.Type, "", st)
		item["now"] = grp.Now
		all := grp.All
		if all == nil {
			all = []string{}
		}
		item["all"] = all
		item["testUrl"] = grp.TestURL
		item["hidden"] = grp.Hidden
		item["icon"] = grp.Icon
		item["emptyFallback"] = grp.EmptyFallback
		if grp.ExpectedStatus != "" {
			item["expectedStatus"] = grp.ExpectedStatus
		}
		if grp.Fixed != "" {
			item["fixed"] = grp.Fixed
		}
		result[grp.Name] = item
	}
	return result
}

func concordProviderToExternal(p concordProviderInfo) ExternalProvider {
	kind := "Proxy"
	if strings.EqualFold(p.Type, "rule") {
		kind = "Rule"
	}
	var updated time.Time
	if p.UpdatedAt != nil && *p.UpdatedAt > 0 {
		updated = time.UnixMilli(*p.UpdatedAt).UTC()
	}
	var subInfo *SubscriptionInfo
	if p.SubscriptionInfo != nil {
		subInfo = &SubscriptionInfo{
			Upload:   p.SubscriptionInfo.Upload,
			Download: p.SubscriptionInfo.Download,
			Total:    p.SubscriptionInfo.Total,
			Expire:   p.SubscriptionInfo.Expire,
		}
	}
	return ExternalProvider{
		Name:             p.Name,
		Type:             kind,
		VehicleType:      p.VehicleType,
		Count:            int(p.Count),
		Path:             p.Path,
		UpdateAt:         updated,
		SubscriptionInfo: subInfo,
	}
}
