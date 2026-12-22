package main

import (
	b "bytes"
	"context"
	"encoding/json"
	"errors"
	"maps"
	"os"
	"runtime"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/metacubex/mihomo/adapter"
	"github.com/metacubex/mihomo/adapter/inbound"
	"github.com/metacubex/mihomo/adapter/outboundgroup"
	"github.com/metacubex/mihomo/adapter/provider"
	"github.com/metacubex/mihomo/component/dialer"
	"github.com/metacubex/mihomo/component/resolver"
	"github.com/metacubex/mihomo/config"
	"github.com/metacubex/mihomo/constant"
	cp "github.com/metacubex/mihomo/constant/provider"
	"github.com/metacubex/mihomo/hub/executor"
	"github.com/metacubex/mihomo/hub/route"
	"github.com/metacubex/mihomo/listener"
	LC "github.com/metacubex/mihomo/listener/config"
	"github.com/metacubex/mihomo/log"
	rp "github.com/metacubex/mihomo/rules/provider"
	"github.com/metacubex/mihomo/tunnel"
	"golang.org/x/sync/semaphore"
)

var (
	currentConfig           *config.Config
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

// proxiesWithProviders merges proxies from tunnel and all proxy providers
func proxiesWithProviders() map[string]constant.Proxy {
	allProxies := make(map[string]constant.Proxy)
	for name, proxy := range tunnel.Proxies() {
		allProxies[name] = proxy
	}
	providers := tunnel.Providers()
	for _, name := range proxyProviderOrder(providers) {
		for _, proxy := range providers[name].Proxies() {
			allProxies[proxy.Name()] = proxy
		}
	}
	return allProxies
}

// The reserved provider mirrors declared proxies. Walk it first, then actual
// providers in stable order so a duplicate name never resolves by map order.
func proxyProviderOrder(providers map[string]cp.ProxyProvider) []string {
	names := slices.Sorted(maps.Keys(providers))
	if i := slices.Index(names, provider.ReservedName); i > 0 {
		copy(names[1:i+1], names[:i])
		names[0] = provider.ReservedName
	}
	return names
}

func computeMinHealthCheckInterval(rawConfig *config.RawConfig) {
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
	for _, group := range rawConfig.ProxyGroup {
		include(group["interval"])
	}
	for _, p := range rawConfig.ProxyProvider {
		if check, ok := p["health-check"].(map[string]any); ok {
			url, _ := check["url"].(string)
			if check["enable"] == true && strings.TrimSpace(url) != "" {
				include(check["interval"])
			}
		}
	}
	// Touching providers only marks usage; mihomo owns the actual probe cadence.
	minHealthCheckInterval = time.Duration(seconds) * time.Second
	log.Infoln("[HealthCheck] computed min probe interval: %s", minHealthCheckInterval)
}

// extractProxyDescriptionsFromRaw caches custom server descriptions by proxy name.
func extractProxyDescriptionsFromRaw(rawConfig *config.RawConfig) {
	descriptions := make(map[string]string, len(rawConfig.Proxy))
	for _, proxy := range rawConfig.Proxy {
		nameValue, ok := proxy["name"]
		if !ok {
			continue
		}
		name, ok := nameValue.(string)
		if !ok || name == "" {
			continue
		}
		description := ""
		if value, ok := proxy["serverDescription"]; ok {
			if text, ok := value.(string); ok {
				description = text
			}
		}
		if description == "" {
			if value, ok := proxy["server-description"]; ok {
				if text, ok := value.(string); ok {
					description = text
				}
			}
		}
		if description == "" {
			continue
		}
		descriptions[name] = description
	}
	proxyDescMu.Lock()
	proxyDescriptions = descriptions
	proxyDescMu.Unlock()
}

// proxiesWithDescriptions injects serverDescription for each proxy in API response.
func proxiesWithDescriptions() map[string]interface{} {
	result := make(map[string]interface{})
	for name, proxy := range proxiesWithProviders() {
		data, err := json.Marshal(proxy)
		if err != nil {
			continue
		}
		item := make(map[string]interface{})
		if err := json.Unmarshal(data, &item); err != nil {
			continue
		}
		if providerName := proxy.ProxyInfo().ProviderName; providerName != "" {
			item["provider-name"] = providerName
		}
		proxyDescMu.RLock()
		desc, hasDesc := proxyDescriptions[name]
		proxyDescMu.RUnlock()
		if hasDesc && desc != "" {
			item["serverDescription"] = desc
		}
		// mihomo's synthetic GLOBAL has no explicit hidden field. Upstream
		// hides that selector in rule mode, while a configured GLOBAL remains
		// a regular group. Only the synthetic selector uses the reserved provider.
		if name == "GLOBAL" {
			if group, ok := proxy.Adapter().(outboundgroup.ProxyGroup); ok {
				for _, pd := range group.Providers() {
					if pd.Name() == provider.ReservedName {
						item["hidden"] = true
						break
					}
				}
			}
		}
		result[name] = item
	}
	return result
}

func getExternalProvidersRaw() map[string]cp.Provider {
	eps := make(map[string]cp.Provider)
	for n, p := range tunnel.Providers() {
		if p.VehicleType() != cp.Compatible {
			eps[n] = p
		}
	}
	for n, p := range tunnel.RuleProviders() {
		if p.VehicleType() != cp.Compatible {
			eps[n] = p
		}
	}
	return eps
}

func toExternalProvider(p cp.Provider) (*ExternalProvider, error) {
	switch pp := p.(type) {
	case *provider.ProxySetProvider:
		// Get SubscriptionInfo via JSON marshal (field is unexported in original mihomo)
		var subInfo *provider.SubscriptionInfo
		data, err := json.Marshal(pp)
		if err == nil {
			var apiData struct {
				SubscriptionInfo *provider.SubscriptionInfo `json:"subscriptionInfo"`
			}
			_ = json.Unmarshal(data, &apiData)
			subInfo = apiData.SubscriptionInfo
		}
		return &ExternalProvider{
			Name:             pp.Name(),
			Type:             pp.Type().String(),
			VehicleType:      pp.VehicleType().String(),
			Count:            pp.Count(),
			UpdateAt:         pp.UpdatedAt(),
			Path:             pp.Vehicle().Path(),
			SubscriptionInfo: subInfo,
		}, nil
	case *rp.RuleSetProvider:
		return &ExternalProvider{
			Name:        pp.Name(),
			Type:        pp.Type().String(),
			VehicleType: pp.VehicleType().String(),
			Count:       pp.Count(),
			UpdateAt:    pp.UpdatedAt(),
			Path:        pp.Vehicle().Path(),
		}, nil
	default:
		return nil, errors.New("not external provider")
	}
}

func sideUpdateExternalProvider(p cp.Provider, bytes []byte) error {
	switch pp := p.(type) {
	case *provider.ProxySetProvider:
		_, _, err := pp.SideUpdate(bytes)
		if err != nil {
			return err
		}
		return nil
	case *rp.RuleSetProvider:
		_, _, err := pp.SideUpdate(bytes)
		if err != nil {
			return err
		}
		return nil
	default:
		return errors.New("not external provider")
	}
}

// updateListeners recreates all listeners from current config
func updateListeners() {
	if !isRunning {
		if backendManaged.Load() {
			// Close any mixed listener left by an earlier preparation.
			listener.ReCreateMixed(0, trafficTunnel)
		}
		return
	}
	if currentConfig == nil {
		return
	}
	listeners := currentConfig.Listeners
	general := currentConfig.General
	listener.PatchInboundListeners(listeners, trafficTunnel, true)
	listener.SetAllowLan(general.AllowLan)
	inbound.SetSkipAuthPrefixes(general.SkipAuthPrefixes)
	inbound.SetAllowedIPs(general.LanAllowedIPs)
	inbound.SetDisAllowedIPs(general.LanDisAllowedIPs)
	listener.SetBindAddress(general.BindAddress)
	listener.ReCreateHTTP(general.Port, trafficTunnel)
	listener.ReCreateSocks(general.SocksPort, trafficTunnel)
	listener.ReCreateRedir(general.RedirPort, trafficTunnel)
	listener.ReCreateTProxy(general.TProxyPort, trafficTunnel)
	listener.ReCreateMixed(general.MixedPort, trafficTunnel)
	listener.ReCreateShadowSocks(general.ShadowSocksConfig, trafficTunnel)
	listener.ReCreateVmess(general.VmessConfig, trafficTunnel)
	listener.ReCreateTuic(general.TuicServer, trafficTunnel)
	// Desktop builds may include the `cmfa` tag, so gate TUN only on Android.
	if runtime.GOOS != "android" {
		listener.ReCreateTun(general.Tun, trafficTunnel)
	}
}

// stopListeners stops all active listeners
func stopListeners() {
	listener.ReCreateHTTP(0, trafficTunnel)
	listener.ReCreateSocks(0, trafficTunnel)
	listener.ReCreateRedir(0, trafficTunnel)
	listener.ReCreateTProxy(0, trafficTunnel)
	listener.ReCreateMixed(0, trafficTunnel)
	listener.ReCreateShadowSocks("", trafficTunnel)
	listener.ReCreateVmess("", trafficTunnel)
	listener.ReCreateTuic(LC.TuicServer{}, trafficTunnel)
	if runtime.GOOS != "android" {
		listener.ReCreateTun(LC.Tun{}, trafficTunnel)
	}
	listener.Cleanup()
}

func patchSelectGroup(mapping map[string]string) {
	for name, proxy := range proxiesWithProviders() {
		outbound, ok := proxy.(*adapter.Proxy)
		if !ok {
			continue
		}

		selector, ok := outbound.ProxyAdapter.(outboundgroup.SelectAble)
		if !ok {
			continue
		}

		selected, exist := mapping[name]
		if !exist {
			continue
		}

		selector.ForceSet(selected)
	}
}

func defaultSetupParams() *SetupParams {
	return &SetupParams{
		Config:      config.DefaultRawConfig(),
		TestURL:     "https://www.gstatic.com/generate_204",
		SelectedMap: map[string]string{},
	}
}

func readFile(path string) ([]byte, error) {
	if _, err := os.Stat(path); os.IsNotExist(err) {
		return nil, err
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}

	return data, err
}

func updateConfig(params *UpdateParams) {
	runLock.Lock()
	defer runLock.Unlock()
	if currentConfig == nil {
		return
	}
	general := currentConfig.General
	if params.AllowLan != nil {
		general.AllowLan = *params.AllowLan
	}
	if params.MixedPort != nil {
		general.MixedPort = *params.MixedPort
	}
	if params.Sniffing != nil {
		general.Sniffing = *params.Sniffing
		tunnel.SetSniffing(general.Sniffing)
	}
	if params.FindProcessMode != nil {
		general.FindProcessMode = *params.FindProcessMode
		tunnel.SetFindProcessMode(general.FindProcessMode)
	}
	if params.TCPConcurrent != nil {
		general.TCPConcurrent = *params.TCPConcurrent
		dialer.SetTcpConcurrent(general.TCPConcurrent)
	}
	if params.Interface != nil {
		general.Interface = *params.Interface
		dialer.DefaultInterface.Store(general.Interface)
	}
	if params.UnifiedDelay != nil {
		general.UnifiedDelay = *params.UnifiedDelay
		adapter.UnifiedDelay.Store(general.UnifiedDelay)
	}
	if params.Mode != nil {
		general.Mode = *params.Mode
		tunnel.SetMode(general.Mode)
	}
	if params.LogLevel != nil {
		general.LogLevel = *params.LogLevel
		log.SetLevel(general.LogLevel)
	}
	if params.IPv6 != nil {
		general.IPv6 = *params.IPv6
		resolver.DisableIPv6 = !general.IPv6
	}
	if params.ExternalController != nil {
		currentConfig.Controller.ExternalController = *params.ExternalController
		if currentConfig.Controller.ExternalUI != "" {
			route.SetUIPath(currentConfig.Controller.ExternalUI)
		}
		route.ReCreateServer(&route.Config{
			Addr: currentConfig.Controller.ExternalController,
		})
	}

	if params.Tun != nil {
		general.Tun.Enable = params.Tun.Enable
		pendingTunEnable = params.Tun.Enable
		if params.Tun.AutoRoute != nil {
			general.Tun.AutoRoute = *params.Tun.AutoRoute
		}
		if params.Tun.Device != nil {
			general.Tun.Device = *params.Tun.Device
		}
		if params.Tun.RouteAddress != nil {
			general.Tun.RouteAddress = *params.Tun.RouteAddress
		}
		if params.Tun.DNSHijack != nil {
			general.Tun.DNSHijack = *params.Tun.DNSHijack
		}
		if params.Tun.Stack != nil {
			general.Tun.Stack = *params.Tun.Stack
		}
	}

	updateListeners()
	applyRuntimeUpdateToSnapshot(params)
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
	var err error

	extractProxyDescriptionsFromRaw(params.Config)
	computeMinHealthCheckInterval(params.Config)
	resetHealthCheckForwarderState()
	if params.TestURL != "" || !fallback {
		currentTestURL = params.TestURL
	}

	parseStart := time.Now()
	parsedConfig, err := config.ParseRawConfig(params.Config)
	effectiveRawConfig := params.Config
	if err != nil {
		if !fallback {
			return err
		}
		log.Errorln("[Config] ParseRawConfig failed, falling back to default: %v", err)
		effectiveRawConfig = config.DefaultRawConfig()
		parsedConfig, _ = config.ParseRawConfig(effectiveRawConfig)
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	currentConfig = parsedConfig
	log.Infoln("[Setup] ParseRawConfig took %s", time.Since(parseStart))
	currentRuntimeRawConfig = rawConfigMap(effectiveRawConfig)
	pendingTunEnable = currentConfig.General.Tun.Enable
	if runtime.GOOS == "android" || !isRunning {
		currentConfig.General.Tun.Enable = false
	}
	applyStart := time.Now()
	// Closing incoming providers cancels their HTTP fetchers, including the
	// Initial calls awaited inside ApplyConfig. Wait for the whole application
	// before returning so an obsolete apply cannot outlive coordinator fencing.
	applyFinished := make(chan struct{})
	cancelFinished := make(chan struct{})
	go func() {
		defer close(cancelFinished)
		select {
		case <-applyFinished:
		case <-ctx.Done():
			for _, p := range parsedConfig.Providers {
				if closer, ok := p.(interface{ Close() error }); ok {
					_ = closer.Close()
				}
			}
			for _, p := range parsedConfig.RuleProviders {
				if closer, ok := p.(interface{ Close() error }); ok {
					_ = closer.Close()
				}
			}
		}
	}()
	applyConfig := currentConfig
	if backendManaged.Load() {
		applyConfig = embeddedExecutorConfig(currentConfig, isRunning)
	}
	executor.ApplyConfig(applyConfig, true)
	publishTrafficProxies(parsedConfig.Proxies, parsedConfig.Providers)
	watchResolvers()
	close(applyFinished)
	<-cancelFinished
	if err := ctx.Err(); err != nil {
		return err
	}
	log.Infoln("[Setup] executor.ApplyConfig took %s", time.Since(applyStart))
	go runtime.GC()
	currentConfig.General.Tun.Enable = pendingTunEnable
	// External-controller lifecycle is independent from TUN start/stop.
	// Recreate API server during setup so it survives app restarts without
	// requiring a manual UI toggle.
	if currentConfig.Controller.ExternalUI != "" {
		route.SetUIPath(currentConfig.Controller.ExternalUI)
	}
	if backendManaged.Load() {
		if err := applyBackendController(ctx, currentConfig.Controller); err != nil {
			return err
		}
	} else {
		route.ReCreateServer(&route.Config{Addr: currentConfig.Controller.ExternalController})
	}
	patchSelectGroup(params.SelectedMap)
	updateListeners()

	// Kick off pings immediately so the UI shows latencies as soon as the
	// profile loads, without waiting for the user to start TUN or for each
	// provider's own healthcheck-interval to elapse. The forwarder is started
	// here (not only on Start) and keeps running until shutdown.
	runInitialProviderHealthChecks()
	startHealthCheckForwarder()

	// Notify Flutter that all providers are loaded
	sendMessage(Message{
		Type: LoadedMessage,
		Data: "all",
	})

	return err
}

func rawConfigMap(raw *config.RawConfig) map[string]any {
	if raw == nil {
		return map[string]any{}
	}
	data, err := json.Marshal(raw)
	if err != nil {
		return map[string]any{}
	}
	result := map[string]any{}
	if err := json.Unmarshal(data, &result); err != nil {
		return map[string]any{}
	}
	return result
}

// applyRuntimeUpdateToSnapshot keeps the core-owned, effective config in sync
// with successful live updates. This is intentionally adjacent to updateConfig:
// Flutter's compiled plan is not authoritative after a live mutation.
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
		currentRuntimeRawConfig["find-process-mode"] = params.FindProcessMode.String()
	}
	if params.Mode != nil {
		currentRuntimeRawConfig["mode"] = params.Mode.String()
	}
	if params.LogLevel != nil {
		currentRuntimeRawConfig["log-level"] = params.LogLevel.String()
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
			tun["stack"] = params.Tun.Stack.String()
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

func handleRuntimeSnapshot() *RuntimeSnapshot {
	runLock.RLock()
	defer runLock.RUnlock()
	return &RuntimeSnapshot{
		Config:    cloneRuntimeRawConfig(currentRuntimeRawConfig),
		Listeners: listener.GetPorts(),
		Running:   isRunning,
		TunUp:     tunUp.Load(),
	}
}

func cloneRuntimeRawConfig(source map[string]any) map[string]any {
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
	err := decoder.Decode(v)
	return err
}
