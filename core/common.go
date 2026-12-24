package main

import (
	b "bytes"
	"context"
	"encoding/json"
	"errors"
	"net/netip"
	"os"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"go.yaml.in/yaml/v3"
	"golang.org/x/sync/semaphore"
)

type ControllerCorsConfig struct {
	AllowOrigins        []string `json:"allow-origins"`
	AllowPrivateNetwork bool     `json:"allow-private-network"`
}

type ControllerConfig struct {
	ExternalController string               `json:"external-controller"`
	ExternalUI         string               `json:"external-ui"`
	ExternalUIURL      string               `json:"external-ui-url"`
	ExternalUIName     string               `json:"external-ui-name"`
	Secret             string               `json:"secret"`
	Cors               ControllerCorsConfig `json:"external-controller-cors"`
}

type TunConfig struct {
	Enable                 bool           `json:"enable"`
	Device                 string         `json:"device"`
	Stack                  string         `json:"stack"`
	DNSHijack              []string       `json:"dns-hijack"`
	AutoRoute              bool           `json:"auto-route"`
	RouteAddress           []netip.Prefix `json:"route-address"`
	IncludePackage         []string       `json:"include-package"`
	ExcludePackage         []string       `json:"exclude-package"`
	MTU                    uint32         `json:"mtu"`
	EndpointIndependentNat bool           `json:"endpoint-independent-nat"`
	UDPTimeout             int64          `json:"udp-timeout"`
	DisableICMPForwarding  bool           `json:"disable-icmp-forwarding"`
}

type GeneralConfig struct {
	Port              int       `json:"port"`
	SocksPort         int       `json:"socks-port"`
	RedirPort         int       `json:"redir-port"`
	TProxyPort        int       `json:"tproxy-port"`
	MixedPort         int       `json:"mixed-port"`
	AllowLan          bool      `json:"allow-lan"`
	BindAddress       string    `json:"bind-address"`
	Mode              string    `json:"mode"`
	LogLevel          string    `json:"log-level"`
	IPv6              bool      `json:"ipv6"`
	Sniffing          bool      `json:"sniffing"`
	TCPConcurrent     bool      `json:"tcp-concurrent"`
	UnifiedDelay      bool      `json:"unified-delay"`
	FindProcessMode   string    `json:"find-process-mode"`
	Interface         string    `json:"interface-name"`
	ShadowSocksConfig string    `json:"ss-config"`
	VmessConfig       string    `json:"vmess-config"`
	TuicServerEnable  bool      `json:"tuic-server-enable"`
	Tun               TunConfig `json:"tun"`
}

type EngineConfig struct {
	General    GeneralConfig
	Controller *ControllerConfig
	Listeners  []any
	Tunnels    []any
	SubRules   map[string][]string
}

type EnginePorts struct {
	Port              int    `json:"port"`
	SocksPort         int    `json:"socks-port"`
	RedirPort         int    `json:"redir-port"`
	TProxyPort        int    `json:"tproxy-port"`
	MixedPort         int    `json:"mixed-port"`
	ShadowSocksConfig string `json:"ss-config"`
	VmessConfig       string `json:"vmess-config"`
}

var (
	currentConfig           *EngineConfig
	version                 atomic.Int32
	isRunning               = false
	runLock                 sync.RWMutex
	testDelaySem            = semaphore.NewWeighted(50)
	proxyDescMu             sync.RWMutex
	proxyDescriptions       = map[string]string{}
	pendingTunEnable        = false
	currentTestURL          = "https://www.gstatic.com/generate_204"
	minHealthCheckInterval  = 5 * time.Second
	currentRuntimeRawConfig = map[string]any{}
)

type ExternalProviders []ExternalProvider

func (a ExternalProviders) Len() int           { return len(a) }
func (a ExternalProviders) Less(i, j int) bool { return a[i].Name < a[j].Name }
func (a ExternalProviders) Swap(i, j int)      { a[i], a[j] = a[j], a[i] }

func defaultRawConfigMap() map[string]any {
	return map[string]any{
		"mode":      "rule",
		"log-level": "info",
		"allow-lan": false,
		"ipv6":      false,
		"tun": map[string]any{
			"enable": false,
		},
	}
}

func defaultSetupParams() *SetupParams {
	return &SetupParams{
		Config:      defaultRawConfigMap(),
		TestURL:     "https://www.gstatic.com/generate_204",
		SelectedMap: map[string]string{},
	}
}

func parseEngineConfig(raw map[string]any) *EngineConfig {
	cfg := &EngineConfig{
		General: GeneralConfig{
			Mode:            "rule",
			LogLevel:        "info",
			BindAddress:     "*",
			FindProcessMode: "strict",
		},
		Controller: &ControllerConfig{
			Cors: ControllerCorsConfig{
				AllowOrigins:        []string{"*"},
				AllowPrivateNetwork: true,
			},
		},
		SubRules: map[string][]string{},
	}
	if raw == nil {
		return cfg
	}

	intField := func(m map[string]any, key string) (int, bool) {
		v, ok := m[key]
		if !ok || v == nil {
			return 0, false
		}
		switch n := v.(type) {
		case int:
			return n, true
		case int64:
			return int(n), true
		case float64:
			return int(n), true
		case json.Number:
			i, err := n.Int64()
			return int(i), err == nil
		}
		return 0, false
	}
	boolField := func(m map[string]any, key string) (bool, bool) {
		v, ok := m[key].(bool)
		return v, ok
	}
	strField := func(m map[string]any, key string) (string, bool) {
		v, ok := m[key].(string)
		return v, ok
	}
	strSlice := func(m map[string]any, key string) []string {
		rawList, ok := m[key].([]any)
		if !ok {
			if s, ok := m[key].([]string); ok {
				return append([]string(nil), s...)
			}
			return nil
		}
		out := make([]string, 0, len(rawList))
		for _, item := range rawList {
			if s, ok := item.(string); ok {
				out = append(out, s)
			}
		}
		return out
	}

	if v, ok := intField(raw, "port"); ok {
		cfg.General.Port = v
	}
	if v, ok := intField(raw, "socks-port"); ok {
		cfg.General.SocksPort = v
	}
	if v, ok := intField(raw, "redir-port"); ok {
		cfg.General.RedirPort = v
	}
	if v, ok := intField(raw, "tproxy-port"); ok {
		cfg.General.TProxyPort = v
	}
	if v, ok := intField(raw, "mixed-port"); ok {
		cfg.General.MixedPort = v
	}
	if v, ok := boolField(raw, "allow-lan"); ok {
		cfg.General.AllowLan = v
	}
	if v, ok := strField(raw, "bind-address"); ok && v != "" {
		cfg.General.BindAddress = v
	}
	if v, ok := strField(raw, "mode"); ok && v != "" {
		cfg.General.Mode = strings.ToLower(v)
	}
	if v, ok := strField(raw, "log-level"); ok && v != "" {
		cfg.General.LogLevel = strings.ToLower(v)
	}
	if v, ok := boolField(raw, "ipv6"); ok {
		cfg.General.IPv6 = v
	}
	if v, ok := boolField(raw, "tcp-concurrent"); ok {
		cfg.General.TCPConcurrent = v
	}
	if v, ok := boolField(raw, "unified-delay"); ok {
		cfg.General.UnifiedDelay = v
	}
	if v, ok := strField(raw, "find-process-mode"); ok && v != "" {
		cfg.General.FindProcessMode = strings.ToLower(v)
	}
	if v, ok := strField(raw, "interface-name"); ok {
		cfg.General.Interface = v
	}
	if v, ok := strField(raw, "ss-config"); ok {
		cfg.General.ShadowSocksConfig = v
	}
	if v, ok := strField(raw, "vmess-config"); ok {
		cfg.General.VmessConfig = v
	}
	if sniffer, ok := raw["sniffer"].(map[string]any); ok {
		if v, ok := boolField(sniffer, "enable"); ok {
			cfg.General.Sniffing = v
		}
	}
	if tuic, ok := raw["tuic-server"].(map[string]any); ok {
		if v, ok := boolField(tuic, "enable"); ok {
			cfg.General.TuicServerEnable = v
		}
	}

	if v, ok := strField(raw, "external-controller"); ok {
		cfg.Controller.ExternalController = v
	}
	if v, ok := strField(raw, "external-ui"); ok {
		cfg.Controller.ExternalUI = v
	}
	if v, ok := strField(raw, "external-ui-url"); ok {
		cfg.Controller.ExternalUIURL = v
	}
	if v, ok := strField(raw, "external-ui-name"); ok {
		cfg.Controller.ExternalUIName = v
	}
	if v, ok := strField(raw, "secret"); ok {
		cfg.Controller.Secret = v
	}
	if cors, ok := raw["external-controller-cors"].(map[string]any); ok {
		if origins := strSlice(cors, "allow-origins"); origins != nil {
			cfg.Controller.Cors.AllowOrigins = origins
		}
		if v, ok := boolField(cors, "allow-private-network"); ok {
			cfg.Controller.Cors.AllowPrivateNetwork = v
		}
	}

	if tunMap, ok := raw["tun"].(map[string]any); ok {
		if v, ok := boolField(tunMap, "enable"); ok {
			cfg.General.Tun.Enable = v
		}
		if v, ok := strField(tunMap, "device"); ok {
			cfg.General.Tun.Device = v
		}
		if v, ok := strField(tunMap, "stack"); ok {
			cfg.General.Tun.Stack = strings.ToLower(v)
		}
		cfg.General.Tun.DNSHijack = strSlice(tunMap, "dns-hijack")
		if v, ok := boolField(tunMap, "auto-route"); ok {
			cfg.General.Tun.AutoRoute = v
		}
		for _, item := range strSlice(tunMap, "route-address") {
			if prefix, err := netip.ParsePrefix(item); err == nil {
				cfg.General.Tun.RouteAddress = append(cfg.General.Tun.RouteAddress, prefix)
			}
		}
		cfg.General.Tun.IncludePackage = strSlice(tunMap, "include-package")
		cfg.General.Tun.ExcludePackage = strSlice(tunMap, "exclude-package")
		if v, ok := intField(tunMap, "mtu"); ok && v > 0 {
			cfg.General.Tun.MTU = uint32(v)
		}
	}

	if list, ok := raw["listeners"].([]any); ok {
		cfg.Listeners = list
	}
	if list, ok := raw["tunnels"].([]any); ok {
		cfg.Tunnels = list
	}
	if subRules, ok := raw["sub-rules"].(map[string]any); ok {
		for name, val := range subRules {
			if rules := strSlice(map[string]any{"v": val}, "v"); len(rules) > 0 {
				cfg.SubRules[name] = rules
			}
		}
	}

	return cfg
}

func computeMinHealthCheckInterval(rawConfig map[string]any) {
	seconds := 300
	include := func(value any) {
		var interval int
		switch v := value.(type) {
		case int:
			interval = v
		case float64:
			interval = int(v)
		case json.Number:
			n, _ := v.Int64()
			interval = int(n)
		}
		if interval > 0 && interval < seconds {
			seconds = interval
		}
	}
	if groups, ok := rawConfig["proxy-groups"].([]any); ok {
		for _, item := range groups {
			if group, ok := item.(map[string]any); ok {
				include(group["interval"])
			}
		}
	}
	if providers, ok := rawConfig["proxy-providers"].(map[string]any); ok {
		for _, item := range providers {
			p, ok := item.(map[string]any)
			if !ok {
				continue
			}
			if check, ok := p["health-check"].(map[string]any); ok {
				url, _ := check["url"].(string)
				if check["enable"] == true && strings.TrimSpace(url) != "" {
					include(check["interval"])
				}
			}
		}
	}
	minHealthCheckInterval = time.Duration(seconds) * time.Second
	coreLogInfof("[HealthCheck] computed min probe interval: %s", minHealthCheckInterval)
}

// extractProxyDescriptionsFromRaw caches custom server descriptions by proxy name.
func extractProxyDescriptionsFromRaw(rawConfig map[string]any) {
	descriptions := make(map[string]string)
	if proxies, ok := rawConfig["proxies"].([]any); ok {
		for _, item := range proxies {
			proxy, ok := item.(map[string]any)
			if !ok {
				continue
			}
			name, ok := proxy["name"].(string)
			if !ok || name == "" {
				continue
			}
			description := ""
			if value, ok := proxy["serverDescription"].(string); ok {
				description = value
			}
			if description == "" {
				if value, ok := proxy["server-description"].(string); ok {
					description = value
				}
			}
			if description != "" {
				descriptions[name] = description
			}
		}
	}
	proxyDescMu.Lock()
	proxyDescriptions = descriptions
	proxyDescMu.Unlock()
}

// proxiesWithDescriptions returns the Clash /proxies map enriched with serverDescription.
func proxiesWithDescriptions() map[string]any {
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		groups, err := engine.ProxyGroups(ctx)
		if err != nil {
			coreLogWarnf("[Proxies] proxy.groups failed: %v", err)
			return map[string]any{}
		}
		states, _ := engine.ProxyStates(ctx, nil)
		return buildClashProxiesMap(groups, states)
	}
	// Fallback for host unit tests without libconcord.so.
	return fallbackProxiesMap()
}

func currentListenerPorts() EnginePorts {
	if !isRunning || currentConfig == nil {
		return EnginePorts{}
	}
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		general, err := engine.General(ctx)
		cancel()
		if err == nil && general != nil {
			return EnginePorts{
				Port:              int(general.Port),
				SocksPort:         int(general.SocksPort),
				RedirPort:         int(general.RedirPort),
				TProxyPort:        int(general.TProxyPort),
				MixedPort:         int(general.MixedPort),
				ShadowSocksConfig: currentConfig.General.ShadowSocksConfig,
				VmessConfig:       currentConfig.General.VmessConfig,
			}
		}
	}
	return EnginePorts{
		Port:              currentConfig.General.Port,
		SocksPort:         currentConfig.General.SocksPort,
		RedirPort:         currentConfig.General.RedirPort,
		TProxyPort:        currentConfig.General.TProxyPort,
		MixedPort:         currentConfig.General.MixedPort,
		ShadowSocksConfig: currentConfig.General.ShadowSocksConfig,
		VmessConfig:       currentConfig.General.VmessConfig,
	}
}

func localInboundSocksPort() int {
	runLock.RLock()
	defer runLock.RUnlock()
	if !isRunning || currentConfig == nil {
		return 0
	}
	if currentConfig.General.MixedPort > 0 {
		return currentConfig.General.MixedPort
	}
	if currentConfig.General.SocksPort > 0 {
		return currentConfig.General.SocksPort
	}
	return 0
}

func readFile(path string) ([]byte, error) {
	if _, err := os.Stat(path); os.IsNotExist(err) {
		return nil, err
	}
	return os.ReadFile(path)
}

func updateConfig(params *UpdateParams) error {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	return updateConfigWithContext(ctx, params)
}

func updateConfigWithContext(ctx context.Context, params *UpdateParams) error {
	if params == nil {
		return nil
	}
	runLock.Lock()
	defer runLock.Unlock()
	if currentConfig == nil {
		return errors.New("no applied engine configuration")
	}
	if err := ctx.Err(); err != nil {
		return err
	}

	nextGeneral := currentConfig.General
	patch := map[string]any{}
	if params.AllowLan != nil {
		nextGeneral.AllowLan = *params.AllowLan
		patch["allowLan"] = *params.AllowLan
	}
	if params.MixedPort != nil {
		nextGeneral.MixedPort = *params.MixedPort
		patch["mixedPort"] = *params.MixedPort
	}
	if params.Sniffing != nil {
		nextGeneral.Sniffing = *params.Sniffing
	}
	if params.FindProcessMode != nil {
		nextGeneral.FindProcessMode = strings.ToLower(*params.FindProcessMode)
		patch["findProcessMode"] = nextGeneral.FindProcessMode
	}
	if params.TCPConcurrent != nil {
		nextGeneral.TCPConcurrent = *params.TCPConcurrent
		patch["tcpConcurrent"] = *params.TCPConcurrent
	}
	if params.Interface != nil {
		nextGeneral.Interface = *params.Interface
	}
	if params.UnifiedDelay != nil {
		nextGeneral.UnifiedDelay = *params.UnifiedDelay
		patch["unifiedDelay"] = *params.UnifiedDelay
	}
	if params.Mode != nil {
		nextGeneral.Mode = strings.ToLower(*params.Mode)
		patch["mode"] = nextGeneral.Mode
	}
	if params.LogLevel != nil {
		nextGeneral.LogLevel = strings.ToLower(*params.LogLevel)
		patch["logLevel"] = nextGeneral.LogLevel
	}
	if params.IPv6 != nil {
		nextGeneral.IPv6 = *params.IPv6
		patch["ipv6"] = *params.IPv6
	}
	if params.Tun != nil {
		nextGeneral.Tun.Enable = params.Tun.Enable
		if params.Tun.AutoRoute != nil {
			nextGeneral.Tun.AutoRoute = *params.Tun.AutoRoute
		}
		if params.Tun.Device != nil {
			nextGeneral.Tun.Device = *params.Tun.Device
		}
		if params.Tun.RouteAddress != nil {
			nextGeneral.Tun.RouteAddress = *params.Tun.RouteAddress
		}
		if params.Tun.DNSHijack != nil {
			nextGeneral.Tun.DNSHijack = *params.Tun.DNSHijack
		}
		if params.Tun.Stack != nil {
			nextGeneral.Tun.Stack = strings.ToLower(*params.Tun.Stack)
		}
	}

	if len(patch) > 0 && engine.Connected() {
		if err := engine.PatchConfig(ctx, patch); err != nil {
			coreLogWarnf("[Config] concord config.patch failed: %v", err)
			return err
		}
	}

	// Commit local general state immediately after Concord accepts the patch so
	// a subsequent external-controller failure cannot leave MixedPort/Mode stale.
	currentConfig.General = nextGeneral
	if params.LogLevel != nil {
		setCoreLogLevel(parseCoreLogLevel(currentConfig.General.LogLevel))
	}
	if params.Tun != nil {
		pendingTunEnable = params.Tun.Enable
	}
	applyRuntimeUpdateToSnapshot(params)

	if params.ExternalController != nil {
		nextController := &ControllerConfig{}
		if currentConfig.Controller != nil {
			*nextController = *currentConfig.Controller
		}
		nextController.ExternalController = *params.ExternalController
		if err := applyBackendController(ctx, nextController); err != nil {
			return err
		}
		currentConfig.Controller = nextController
	}
	return nil
}

func setupConfig(params *SetupParams) error {
	return setupConfigWithContext(context.Background(), params, true)
}

func setupConfigWithContext(ctx context.Context, params *SetupParams, fallback bool) error {
	runLock.Lock()
	defer runLock.Unlock()
	if err := ctx.Err(); err != nil {
		return err
	}
	if params == nil {
		params = defaultSetupParams()
	}
	raw := params.Config
	if raw == nil {
		raw = defaultRawConfigMap()
	}

	extractProxyDescriptionsFromRaw(raw)
	computeMinHealthCheckInterval(raw)
	resetHealthCheckForwarderState()
	if params.TestURL != "" || !fallback {
		currentTestURL = params.TestURL
	}

	parsedConfig := parseEngineConfig(raw)
	setCoreLogLevel(parseCoreLogLevel(parsedConfig.General.LogLevel))

	applyStart := time.Now()
	requireEngine := runtime.GOOS == "android" || hasConcordDriverOverride()
	if !engine.Connected() {
		var initErr error
		if home := engine.HomeDir(); home != "" {
			initErr = engine.Init(ctx, home, int(version.Load()))
		}
		if !engine.Connected() {
			if requireEngine {
				if initErr != nil {
					return initErr
				}
				return errConcordUnavailable
			}
			if initErr != nil && !errors.Is(initErr, errConcordUnavailable) {
				return initErr
			}
		}
	}
	if requireEngine || engine.Connected() {
		if err := engine.ApplyConfig(ctx, raw, params.SelectedMap, currentTestURL); err != nil {
			if !fallback {
				return err
			}
			coreLogErrorf("[Config] concord config.apply failed, falling back to default: %v", err)
			raw = defaultRawConfigMap()
			parsedConfig = parseEngineConfig(raw)
			if fbErr := engine.ApplyConfig(ctx, raw, nil, currentTestURL); fbErr != nil {
				return fbErr
			}
		}
		if isRunning {
			if err := engine.StartEngine(ctx); err != nil {
				coreLogWarnf("[Setup] concord engine.start after apply failed: %v", err)
			}
		}
	}
	if err := ctx.Err(); err != nil {
		return err
	}

	currentConfig = parsedConfig
	currentRuntimeRawConfig = cloneRuntimeRawConfig(raw)
	pendingTunEnable = currentConfig.General.Tun.Enable
	coreLogInfof("[Setup] concord config.apply took %s", time.Since(applyStart))
	go runtime.GC()

	// External-controller lifecycle is independent from TUN start/stop.
	if err := applyBackendController(ctx, currentConfig.Controller); err != nil {
		return err
	}

	// Kick off provider health checks so latencies populate immediately.
	runInitialProviderHealthChecks()
	startHealthCheckForwarder()

	sendMessage(Message{
		Type: LoadedMessage,
		Data: "all",
	})

	return nil
}

func applyRuntimeUpdateToSnapshot(params *UpdateParams) {
	if params == nil {
		return
	}
	if params.MixedPort != nil {
		currentRuntimeRawConfig["mixed-port"] = *params.MixedPort
	}
	if params.AllowLan != nil {
		currentRuntimeRawConfig["allow-lan"] = *params.AllowLan
	}
	if params.Sniffing != nil {
		currentRuntimeRawConfig["sniffing"] = *params.Sniffing
	}
	if params.FindProcessMode != nil {
		currentRuntimeRawConfig["find-process-mode"] = *params.FindProcessMode
	}
	if params.Mode != nil {
		currentRuntimeRawConfig["mode"] = *params.Mode
	}
	if params.LogLevel != nil {
		currentRuntimeRawConfig["log-level"] = *params.LogLevel
	}
	if params.IPv6 != nil {
		currentRuntimeRawConfig["ipv6"] = *params.IPv6
	}
	if params.TCPConcurrent != nil {
		currentRuntimeRawConfig["tcp-concurrent"] = *params.TCPConcurrent
	}
	if params.Interface != nil {
		currentRuntimeRawConfig["interface-name"] = *params.Interface
	}
	if params.ExternalController != nil {
		currentRuntimeRawConfig["external-controller"] = *params.ExternalController
	}
	if params.UnifiedDelay != nil {
		currentRuntimeRawConfig["unified-delay"] = *params.UnifiedDelay
	}
	if params.Tun != nil {
		tun, _ := currentRuntimeRawConfig["tun"].(map[string]any)
		if tun == nil {
			tun = map[string]any{}
			currentRuntimeRawConfig["tun"] = tun
		}
		tun["enable"] = params.Tun.Enable
		if params.Tun.Device != nil {
			tun["device"] = *params.Tun.Device
		}
		if params.Tun.Stack != nil {
			tun["stack"] = *params.Tun.Stack
		}
		if params.Tun.DNSHijack != nil {
			tun["dns-hijack"] = *params.Tun.DNSHijack
		}
		if params.Tun.AutoRoute != nil {
			tun["auto-route"] = *params.Tun.AutoRoute
		}
		if params.Tun.RouteAddress != nil {
			tun["route-address"] = *params.Tun.RouteAddress
		}
	}
}

var concordRuleKindToClash = map[string]string{
	"Domain":              "DOMAIN",
	"DomainSuffix":        "DOMAIN-SUFFIX",
	"DomainKeyword":       "DOMAIN-KEYWORD",
	"DomainRegex":         "DOMAIN-REGEX",
	"DomainWildcard":      "DOMAIN-WILDCARD",
	"GeoSite":             "GEOSITE",
	"GeoIP":               "GEOIP",
	"SrcGeoIP":            "SRC-GEOIP",
	"IPASN":               "IP-ASN",
	"SrcIPASN":            "SRC-IP-ASN",
	"IPCIDR":              "IP-CIDR",
	"SrcIPCIDR":           "SRC-IP-CIDR",
	"IPSuffix":            "IP-SUFFIX",
	"SrcIPSuffix":         "SRC-IP-SUFFIX",
	"SrcPort":             "SRC-PORT",
	"DstPort":             "DST-PORT",
	"InPort":              "IN-PORT",
	"DSCP":                "DSCP",
	"InUser":              "IN-USER",
	"InName":              "IN-NAME",
	"RematchName":         "REMATCH-NAME",
	"InType":              "IN-TYPE",
	"ProcessName":         "PROCESS-NAME",
	"ProcessPath":         "PROCESS-PATH",
	"ProcessNameRegex":    "PROCESS-NAME-REGEX",
	"ProcessPathRegex":    "PROCESS-PATH-REGEX",
	"ProcessNameWildcard": "PROCESS-NAME-WILDCARD",
	"ProcessPathWildcard": "PROCESS-PATH-WILDCARD",
	"RuleSet":             "RULE-SET",
	"Network":             "NETWORK",
	"Uid":                 "UID",
	"SubRules":            "SUB-RULES",
	"URLRegex":            "URL-REGEX",
	"UserAgent":           "USER-AGENT",
	"Script":              "SCRIPT",
	"Match":               "MATCH",
	"AND":                 "AND",
	"OR":                  "OR",
	"NOT":                 "NOT",
}

func formatConcordRuleForSnapshot(r concordRuleEntry) string {
	kind := r.Type
	if mapped, ok := concordRuleKindToClash[kind]; ok {
		kind = mapped
	} else {
		kind = strings.ToUpper(kind)
	}
	if r.Payload != "" {
		return kind + "," + r.Payload + "," + r.Target
	}
	return kind + "," + r.Target
}

func handleRuntimeSnapshot() *RuntimeSnapshot {
	runLock.RLock()
	cfg := cloneRuntimeRawConfig(currentRuntimeRawConfig)
	listeners := currentListenerPorts()
	running := isRunning

	var liveRules []string
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		rules, err := engine.Rules(ctx)
		cancel()
		if err == nil && len(rules) > 0 {
			liveRules = make([]string, 0, len(rules))
			for _, r := range rules {
				liveRules = append(liveRules, formatConcordRuleForSnapshot(r))
			}
		}
	}
	runLock.RUnlock()
	if len(liveRules) > 0 {
		cfg["rule"] = liveRules
	} else if _, hasRule := cfg["rule"]; !hasRule {
		if rawRules, hasRules := cfg["rules"]; hasRules {
			cfg["rule"] = rawRules
		} else {
			cfg["rule"] = []string{}
		}
	}

	return &RuntimeSnapshot{
		Config:    cfg,
		Listeners: listeners,
		Running:   running,
		TunUp:     tunUp.Load(),
	}
}

func cloneRuntimeRawConfig(source map[string]any) map[string]any {
	if source == nil {
		return map[string]any{}
	}
	data, err := json.Marshal(source)
	if err != nil {
		return map[string]any{}
	}
	result := map[string]any{}
	if err := json.Unmarshal(data, &result); err != nil {
		return map[string]any{}
	}
	return result
}

func UnmarshalJson(data []byte, v any) error {
	decoder := json.NewDecoder(b.NewReader(data))
	decoder.UseNumber()
	return decoder.Decode(v)
}

func parseYAMLConfigBytes(raw []byte) (map[string]any, error) {
	var parsed map[string]any
	if err := yaml.Unmarshal(raw, &parsed); err != nil {
		return nil, err
	}
	if parsed == nil {
		parsed = map[string]any{}
	}
	return parsed, nil
}
