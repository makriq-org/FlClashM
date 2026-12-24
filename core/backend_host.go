package main

import (
	"context"
	"core/backend"
	prepare "core/backend/compile"
	"core/backend/host"
	application "core/backend/service"
	"core/backend/transport"
	"core/state"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"errors"
	cp "github.com/metacubex/mihomo/constant/provider"
	"io"
	"net"
	"net/http"
	"net/netip"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/metacubex/mihomo/adapter/outboundgroup"
	"github.com/metacubex/mihomo/common/utils"
	"github.com/metacubex/mihomo/config"
	"github.com/metacubex/mihomo/constant"
	"github.com/metacubex/mihomo/listener"
	"github.com/metacubex/mihomo/listener/inner"
	"github.com/metacubex/mihomo/tunnel"
	"github.com/metacubex/mihomo/tunnel/statistic"
)

func backendTLSConfig(roots *x509.CertPool) *tls.Config {
	return &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}
}

func addHostCertificates(roots *x509.CertPool, certificates []string) error {
	for _, encoded := range certificates {
		der, err := base64.StdEncoding.DecodeString(encoded)
		if err != nil {
			return errors.New("invalid host certificate")
		}
		cert, err := x509.ParseCertificate(der)
		if err != nil {
			// Android may trust older certificates that Go cannot parse. Do not
			// let one incompatible certificate prevent the backend from starting.
			continue
		}
		roots.AddCert(cert)
	}
	return nil
}

// Android's service process is the only composition root. The UI cannot supply
// executable paths, capabilities or compiled plans to the application API.
var applicationMu sync.Mutex
var applicationBackend *application.App
var backendManaged atomic.Bool

// The backend's own node compiler, so that validating a built-in node resolves
// remote lists exactly like profile preparation does.
var backendNodeCompiler atomic.Pointer[prepare.ExternalCompiler]
var platformBroker = &host.Broker{Send: func(request host.Request) {
	sendMessage(Message{Type: "backendPlatform", Data: request})
}}

func legacyRuntimeMutation(method Method) bool {
	switch method {
	case initClashMethod, shutdownMethod, setupConfigMethod, updateConfigMethod,
		changeProxyMethod, startListenerMethod, stopListenerMethod, setStateMethod,
		updateDnsMethod, resetConnectionsMethod, closeConnectionsMethod, closeConnectionMethod,
		resetTrafficMethod, updateExternalProviderMethod, sideLoadExternalProviderMethod, updateGeoDataMethod,
		setScreenActiveMethod:
		return true
	}
	return false
}

type backendHostOptions struct {
	Home          string            `json:"home"`
	SDK           int               `json:"sdk"`
	ABI           string            `json:"abi"`
	Package       string            `json:"package"`
	Executables   map[string]string `json:"executables"`
	Legacy        json.RawMessage   `json:"legacy"`
	LegacyRunning bool              `json:"legacyRunning"`
	TimeZone      string            `json:"timeZone"`
	UTCOffset     int               `json:"utcOffset"`
	UserAgent     string            `json:"userAgent"`
	Certificates  []string          `json:"certificates"`
}

func handleBackendAction(action *Action, result ActionResult) bool {
	switch action.Method {
	case "backend.platform.complete":
		var response host.Result
		raw, _ := json.Marshal(action.Data)
		if err := json.Unmarshal(raw, &response); err != nil {
			result.error(err.Error())
		} else {
			result.success(platformBroker.Complete(response))
		}
		return true
	case "backend.open":
		var options backendHostOptions
		raw, _ := json.Marshal(action.Data)
		if err := json.Unmarshal(raw, &options); err != nil {
			result.error(err.Error())
			return true
		}
		if err := openApplicationBackend(options); err != nil {
			result.error(err.Error())
		} else {
			result.success(true)
		}
		return true
	case "backend.validate":
		// Only the isolated :validator host dispatches this privileged action.
		var request struct {
			Home string `json:"home"`
			Path string `json:"path"`
		}
		raw, _ := json.Marshal(action.Data)
		if err := json.Unmarshal(raw, &request); err != nil {
			result.error(err.Error())
			return true
		}
		result.success(validateIsolatedFile(request.Home, request.Path))
		return true
	case "backend":
		applicationMu.Lock()
		app := applicationBackend
		applicationMu.Unlock()
		if app == nil {
			result.error("backend is not ready")
			return true
		}
		var raw []byte
		if text, ok := action.Data.(string); ok {
			raw = []byte(text)
		} else {
			raw, _ = json.Marshal(action.Data)
		}
		result.success(json.RawMessage(app.Handle(raw)))
		return true
	case "backend.host.event":
		var event backend.PlatformEvent
		raw, _ := json.Marshal(action.Data)
		if err := json.Unmarshal(raw, &event); err != nil {
			result.error(err.Error())
			return true
		}
		applicationMu.Lock()
		app := applicationBackend
		applicationMu.Unlock()
		if app == nil {
			result.error("backend is not ready")
			return true
		}
		if err := app.NotifyPlatform(event); err != nil {
			result.error(err.Error())
		} else {
			result.success(true)
		}
		return true
	}
	return false
}

var allowedBackendPackages = []string{
	"com.makriq.flclash",
	"com.makriq.flclash.dev",
	"com.makriq.flclash.backendtest",
	"com.makriq.flclash.backendcheck",
	"com.makriq.flclash.rust",
	"com.makriq.flclash.rust.dev",
	"com.makriq.flclash.rust.backendtest",
	"com.makriq.flclash.rust.backendcheck",
}

func validBackendHost(home, packageName string) bool {
	if !filepath.IsAbs(home) {
		return false
	}
	for _, allowed := range allowedBackendPackages {
		if packageName == allowed {
			return true
		}
	}
	return false
}

func openApplicationBackend(options backendHostOptions) error {
	applicationMu.Lock()
	defer applicationMu.Unlock()
	if applicationBackend != nil {
		return nil
	}
	if !validBackendHost(options.Home, options.Package) {
		return errors.New("invalid backend host")
	}
	initParams, _ := json.Marshal(InitParams{HomeDir: options.Home, Version: options.SDK})
	if !handleInitClash(string(initParams)) {
		return errors.New("core initialization failed")
	}
	uiActive.Store(false)
	roots, _ := x509.SystemCertPool()
	if roots == nil {
		roots = x509.NewCertPool()
	}
	if err := addHostCertificates(roots, options.Certificates); err != nil {
		return err
	}
	client := &http.Client{Timeout: 2 * time.Minute, Transport: &http.Transport{
		DialContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			if tunUp.Load() {
				return inner.HandleTcp(tunnel.Tunnel, address, "")
			}
			return (&net.Dialer{}).DialContext(ctx, network, address)
		},
		TLSClientConfig: backendTLSConfig(roots),
	}}
	zone := legacyTimeZone(filepath.Join(options.Home, "backend"), options.TimeZone, options.UTCOffset)
	lists := &prepare.ListStore{Home: options.Home, RootCAs: roots, LegacyTimeZone: zone}
	nodeCompiler := &prepare.ExternalCompiler{RemoteLists: lists, PortOffset: backendNodePortOffset(options.Package)}
	compiler := &prepare.Compiler{
		Capabilities: prepare.Capabilities{Platform: "android", HomeDir: options.Home, ProfilesDir: filepath.Join(options.Home, "profiles"), SelfPackages: backendSelfPackages(options.Package), InstalledPackages: func(ctx context.Context) ([]string, error) {
			var packages []string
			err := platformBroker.Call(ctx, "packages.list", nil, &packages)
			return packages, err
		}},
		Scripts: prepare.JavaScript{}, Nodes: nodeCompiler, Lists: &prepare.PackageListCache{ProfilesDir: filepath.Join(options.Home, "profiles"), Client: client},
		Validate: func(ctx context.Context, value prepare.Object) error {
			return validateThroughHost(ctx, options.Home, value)
		},
	}
	probe := &transport.SOCKSProbe{RootCAs: roots}
	nodes := &transport.ProcessAdapter{Home: options.Home, ABI: options.ABI, Executables: options.Executables, Prober: probe, Log: func(kind, line string) {
		// The trusted Android host redacts and persists this event without
		// forwarding raw transport output to Flutter or runtime subscribers.
		sendMessage(Message{Type: "runtimeLog", Data: map[string]string{"type": kind, "line": line}})
	}, PhysicalDNS: func(ctx context.Context) ([]netip.Addr, error) {
		var values []string
		if err := platformBroker.Call(ctx, "network.dns", nil, &values); err != nil {
			return nil, err
		}
		addresses := make([]netip.Addr, 0, len(values))
		for _, v := range values {
			if ip, e := netip.ParseAddr(v); e == nil {
				addresses = append(addresses, ip)
			}
		}
		return addresses, nil
	}}
	backendManaged.Store(true)
	app, err := application.Open(application.Options{
		ReadProviderResource: readBackendProviderResource,
		ReadProxyDefinition:  readBackendProxyDefinition,
		InspectProxy:         inspectBackendProxy,
		ReadProxyPins:        readBackendProxyPins,
		RefreshNetwork: func(ctx context.Context) error {
			var ok bool
			return platformBroker.Call(ctx, "network.refresh", nil, &ok)
		},
		Directory: filepath.Join(options.Home, "backend"), LegacySettings: options.Legacy, LegacyRunning: options.LegacyRunning, LegacyTimeZone: options.TimeZone, LegacyUTCOffset: options.UTCOffset,
		Compiler: compiler, ValidateSource: func(ctx context.Context, source string) error {
			// Validation uses exactly the normal preparation pipeline, without
			// installing a plan or starting a process.
			input, _ := json.Marshal(prepare.Input{Version: 1, Profile: &prepare.RawProfile{ID: "validation", Text: source}, Settings: prepare.Object{}})
			_, err := compiler.Compile(ctx, input, 1)
			return err
		},
		Engine: backendEngine{probe: probe}, Platform: backendPlatform{}, Nodes: backend.NodeOptions{Adapter: nodes, Inspection: backendInspection{}, Cache: &transport.CacheStore{Home: options.Home, ABI: options.ABI, LegacyTimeZone: zone}, ABI: options.ABI},
		HTTPClient: client, UserAgent: options.UserAgent, DeviceHeaders: func(ctx context.Context) (map[string]string, error) {
			var values map[string]string
			err := platformBroker.Call(ctx, "device.headers", nil, &values)
			return values, err
		},
	})
	if err != nil {
		backendManaged.Store(false)
		return err
	}
	applicationBackend = app
	backendNodeCompiler.Store(nodeCompiler)
	_, events, _ := app.Subscribe(32)
	go func() {
		for event := range events {
			sendMessage(Message{Type: "backend", Data: event})
		}
	}()
	return nil
}

// legacyTimeZone resolves the zone that the application journal saved when the
// backend first opened. Legacy timestamps without an offset were written in
// that zone; subscriptions use it, so remote-list and strategy caches must too,
// even after the device time zone changes. Before the first open the journal
// does not exist yet and will save the current device zone. Fields missing
// from an existing journal keep the device values, as the journal decoder does.
func legacyTimeZone(directory, zone string, offset int) *time.Location {
	if file, err := os.Open(filepath.Join(directory, "application-v1.json")); err == nil {
		raw, readErr := io.ReadAll(io.LimitReader(file, 32<<20))
		_ = file.Close()
		var saved struct {
			Zone   *string `json:"legacyTimeZone"`
			Offset *int    `json:"legacyUtcOffset"`
		}
		if readErr == nil && json.Unmarshal(raw, &saved) == nil {
			if saved.Zone != nil {
				zone = *saved.Zone
			}
			if saved.Offset != nil {
				offset = *saved.Offset
			}
		}
	}
	location, err := time.LoadLocation(zone)
	if err != nil {
		location = time.FixedZone("legacy", offset)
	}
	return location
}

func validateThroughHost(ctx context.Context, home string, config prepare.Object) error {
	root := filepath.Join(home, "backend", "validation")
	if err := os.MkdirAll(root, 0700); err != nil {
		return err
	}
	file, err := os.CreateTemp(root, "config-*.json")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	raw, err := json.Marshal(config)
	if err == nil {
		_, err = file.Write(raw)
	}
	closeErr := file.Close()
	if err != nil {
		return err
	}
	if closeErr != nil {
		return closeErr
	}
	return platformBroker.Call(ctx, "engine.validate", map[string]string{"path": file.Name()}, nil)
}

func validateIsolatedFile(home, path string) string {
	root, err := filepath.EvalSymlinks(filepath.Join(home, "backend", "validation"))
	if err != nil {
		return err.Error()
	}
	name, err := filepath.EvalSymlinks(path)
	if err != nil {
		return err.Error()
	}
	if filepath.Dir(name) != root || !strings.HasPrefix(filepath.Base(name), "config-") {
		return "invalid validation path"
	}
	file, err := os.Open(name)
	if err != nil {
		return err.Error()
	}
	defer file.Close()
	raw, err := io.ReadAll(io.LimitReader(file, 32<<20+1))
	if err != nil {
		return err.Error()
	}
	if len(raw) > 32<<20 {
		return "configuration too large"
	}
	constant.SetHomeDir(home)
	parsed, err := config.UnmarshalRawConfig(raw)
	if err != nil {
		return err.Error()
	}
	_, err = config.ParseRawConfig(parsed)
	if err != nil {
		return err.Error()
	}
	return ""
}

type backendEngine struct{ probe *transport.SOCKSProbe }

// Keep the configured mixed port for Start. When the app serves local UI
// assets, keep their path out of mihomo's download setup.
func embeddedExecutorConfig(current *config.Config, running bool) *config.Config {
	localUI := current.Controller != nil && current.Controller.ExternalUIURL == ""
	stagedMixedPort := !running && current.General.MixedPort != 0
	if !localUI && !stagedMixedPort {
		return current
	}
	copyConfig := *current
	if localUI {
		controller := *current.Controller
		controller.ExternalUI = ""
		controller.ExternalUIName = ""
		copyConfig.Controller = &controller
	}
	if stagedMixedPort {
		general := *current.General
		general.MixedPort = 0
		copyConfig.General = &general
	}
	return &copyConfig
}

func (backendEngine) RuntimeFailure(method string, err error) {
	sendMessage(Message{Type: "runtimeLog", Data: map[string]string{"type": "backend", "line": method + ": " + err.Error()}})
}

func (backendEngine) ApplyLiveSettings(ctx context.Context, _, next *backend.RuntimePlan) error {
	var payload struct {
		Config json.RawMessage `json:"config"`
	}
	if err := json.Unmarshal(next.Payload(), &payload); err != nil {
		return err
	}
	var params UpdateParams
	if err := json.Unmarshal(payload.Config, &params); err != nil {
		return err
	}
	params.Tun = nil
	controller := params.ExternalController
	params.ExternalController = nil
	if err := ctx.Err(); err != nil {
		return err
	}
	updateConfig(&params)
	runLock.Lock()
	defer runLock.Unlock()
	if currentConfig == nil {
		return errors.New("no applied engine configuration")
	}
	if controller != nil {
		currentConfig.Controller.ExternalController = *controller
		if err := applyBackendController(ctx, currentConfig.Controller); err != nil {
			return err
		}
		currentRuntimeRawConfig["external-controller"] = *controller
	}
	if isRunning {
		if err := checkBackendIngress(); err != nil {
			return err
		}
	}
	return ctx.Err()
}

func (backendEngine) Apply(ctx context.Context, plan *backend.RuntimePlan) error {
	var payload struct {
		Config   json.RawMessage   `json:"config"`
		Selected map[string]string `json:"selected-map"`
		TestURL  string            `json:"test-url"`
		State    json.RawMessage   `json:"coreState"`
	}
	if err := json.Unmarshal(plan.Payload(), &payload); err != nil {
		return err
	}
	raw, err := unmarshalBackendEngineConfig(payload.Config)
	if err != nil {
		return err
	}
	if err = ctx.Err(); err != nil {
		return err
	}
	if err = closeBackendProviders(ctx); err != nil {
		return err
	}
	if err = setupConfigWithContext(ctx, &SetupParams{Config: raw, SelectedMap: payload.Selected, TestURL: payload.TestURL}, false); err != nil {
		return err
	}
	handleSetState(string(payload.State))
	bumpRouteEpoch()
	return ctx.Err()
}

// Older committed plans used RawConfig's JSON spelling. Recovery normally
// recompiles original input, but rollback must also preserve their routing.
func unmarshalBackendEngineConfig(payload json.RawMessage) (*config.RawConfig, error) {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(payload, &fields); err != nil {
		return nil, err
	}
	if _, present := fields["rules"]; !present {
		if legacy, ok := fields["rule"]; ok {
			fields["rules"] = legacy
			var err error
			payload, err = json.Marshal(fields)
			if err != nil {
				return nil, err
			}
		}
	}
	return config.UnmarshalRawConfig(payload)
}
func (backendEngine) ApplySelection(ctx context.Context, old, next *backend.RuntimePlan) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	var payload struct {
		Selected map[string]string `json:"selected-map"`
		State    json.RawMessage   `json:"coreState"`
	}
	if err := json.Unmarshal(next.Payload(), &payload); err != nil {
		return err
	}
	var before struct {
		Selected map[string]string `json:"selected-map"`
	}
	if err := json.Unmarshal(old.Payload(), &before); err != nil {
		return err
	}
	runLock.Lock()
	proxies := proxiesWithProviders()
	for group, selected := range payload.Selected {
		if before.Selected[group] == selected {
			continue
		}
		proxy := proxies[group]
		if proxy == nil {
			runLock.Unlock()
			return errors.New("unknown proxy group")
		}
		selector, ok := proxy.Adapter().(outboundgroup.SelectAble)
		if !ok {
			runLock.Unlock()
			return errors.New("proxy group cannot be selected")
		}
		if fb, isFB := proxy.Adapter().(*outboundgroup.Fallback); isFB && proxyNotReady(proxies, selected) {
			found := false
			for _, member := range fb.Proxies() {
				if member.Name() == selected {
					found = true
					break
				}
			}
			if !found {
				runLock.Unlock()
				return errors.New("proxy not exist")
			}
			fb.ForceSet(selected)
			continue
		}
		if err := selector.Set(selected); err != nil {
			runLock.Unlock()
			return err
		}
	}
	for group := range before.Selected {
		if _, exists := payload.Selected[group]; exists {
			continue
		}
		if proxy := proxies[group]; proxy != nil {
			if selector, ok := proxy.Adapter().(outboundgroup.SelectAble); ok {
				selector.ForceSet("")
			}
		}
	}
	runLock.Unlock()
	handleSetState(string(payload.State))
	refreshRoute()
	return ctx.Err()
}
func proxyNotReady(proxies map[string]constant.Proxy, name string) bool {
	seen := map[string]bool{}
	for current := name; current != "" && !seen[current]; {
		seen[current] = true
		if nodeNotReady(current) {
			return true
		}
		p := proxies[current]
		if p == nil {
			return false
		}
		current = p.ProxyInfo().DialerProxy
	}
	return false
}

func (backendEngine) Start(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !handleStartListener() {
		return errors.New("listener start failed")
	}
	return nil
}
func (backendEngine) Stop(context.Context) error { handleStopListener(); return nil }
func (backendEngine) Observe(context.Context) (backend.Observation, error) {
	runLock.Lock()
	defer runLock.Unlock()
	if isRunning {
		return backend.Observation{State: "running"}, nil
	}
	return backend.Observation{State: "stopped"}, nil
}

type backendPlatform struct{}

func (backendPlatform) VPNPermission(ctx context.Context) (bool, error) {
	var allowed bool
	err := platformBroker.Call(ctx, "permission.vpn", nil, &allowed)
	return allowed, err
}

func (backendPlatform) BeginOperation(ctx context.Context, id string) error {
	return platformBroker.Call(ctx, "service.hold", map[string]string{"operationId": id}, nil)
}
func (backendPlatform) EndOperation(ctx context.Context, id string) error {
	return platformBroker.Call(ctx, "service.release", map[string]string{"operationId": id}, nil)
}

func (backendPlatform) Start(ctx context.Context, plan *backend.RuntimePlan) error {
	runLock.Lock()
	err := checkBackendIngress()
	runLock.Unlock()
	if err != nil {
		return err
	}
	return platformBroker.Call(ctx, "vpn.start", map[string]uint64{"generation": plan.Generation()}, nil)
}

// Called under runLock after binding the listeners. Keep explicit inbounds and
// tunnels eligible in proxy-only mode even when all standard ports are off.
// The DNS and controller listeners are managed separately from runtime start.
func checkBackendIngress() error {
	if currentConfig == nil {
		return errors.New("no applied engine configuration")
	}
	ports := listener.GetPorts()
	if ports.MixedPort != currentConfig.General.MixedPort {
		return errors.New("mixed listener did not bind")
	}
	if state.CurrentState.VpnProps.Enable {
		return nil
	}
	if ports.Port != 0 || ports.MixedPort != 0 || ports.SocksPort != 0 ||
		ports.RedirPort != 0 || ports.TProxyPort != 0 ||
		ports.ShadowSocksConfig != "" || ports.VmessConfig != "" ||
		currentConfig.General.Tun.Enable || currentConfig.General.TuicServer.Enable ||
		len(currentConfig.Listeners) != 0 || len(currentConfig.Tunnels) != 0 {
		return nil
	}
	return backend.ErrNoIngress
}

func (backendPlatform) Stop(ctx context.Context) error {
	return platformBroker.Call(ctx, "vpn.stop", nil, nil)
}
func (backendPlatform) Observe(ctx context.Context) (backend.Observation, error) {
	var value backend.Observation
	err := platformBroker.Call(ctx, "vpn.observe", nil, &value)
	return value, err
}

type backendInspection struct{}

func normalizeSystemDNSServersPortable(addresses []string) []string {
	result := []string{}
	for _, address := range addresses {
		if ip, err := netip.ParseAddr(address); err == nil && ip.Zone() == "" {
			result = append(result, net.JoinHostPort(ip.String(), "53"))
		}
	}
	return result
}
func (e backendEngine) ResetNetwork(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if e.probe != nil {
		e.probe.ClearDNSCache()
	}
	handleResetConnections()
	handleCloseConnections()
	return ctx.Err()
}
func (backendEngine) ScreenActive(ctx context.Context, active bool) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	handleSetScreenActive(active)
	return ctx.Err()
}
func (backendEngine) Awake(ctx context.Context, active bool) error {
	return platformBroker.Call(ctx, "vpn.awake", map[string]bool{"active": active}, nil)
}
func (backendEngine) ProbeHealth(ctx context.Context) (bool, error) {
	runLock.Lock()
	target := currentTestURL
	proxy := proxiesWithProviders()["GLOBAL"]
	runLock.Unlock()
	if target == "" {
		return true, nil
	}
	if proxy == nil {
		return false, errors.New("no active outbound")
	}
	expected, _ := utils.NewUnsignedRanges[uint16]("")
	delay, err := proxy.URLTest(ctx, target, expected)
	return delay > 0 && err == nil, err
}

func (backendInspection) HasNetwork(ctx context.Context) (bool, error) {
	var value bool
	err := platformBroker.Call(ctx, "network.available", nil, &value)
	return value, err
}
func (backendInspection) NetworkScope(ctx context.Context) (string, error) {
	var value string
	err := platformBroker.Call(ctx, "network.scope", nil, &value)
	return value, err
}
func (backendInspection) RoutingGraph(ctx context.Context) (backend.RoutingGraph, error) {
	if err := ctx.Err(); err != nil {
		return backend.RoutingGraph{}, err
	}
	// Exclusive lock required: mihomo Fallback.Now() clears selected without internal sync.
	for !runLock.TryLock() {
		select {
		case <-ctx.Done():
			return backend.RoutingGraph{}, ctx.Err()
		case <-time.After(10 * time.Millisecond):
		}
	}
	defer runLock.Unlock()

	mode := strings.ToLower(tunnel.Mode().String())
	graph := backend.RoutingGraph{
		Mode:          mode,
		Groups:        map[string]backend.RoutingGroup{},
		DialerProxies: map[string]string{},
	}

	switch mode {
	case "global":
		graph.Roots = []string{"GLOBAL"}
	case "direct":
		graph.Roots = nil
	default:
		var subRules map[string][]constant.Rule
		if currentConfig != nil {
			subRules = currentConfig.SubRules
		}
		seenRoots := map[string]bool{}
		seenSubs := map[string]bool{}
		var walkRules func(rules []constant.Rule)
		walkRules = func(rules []constant.Rule) {
			for _, rule := range rules {
				if w, ok := rule.(constant.RuleWrapper); ok && w.IsDisabled() {
					continue
				}
				target := rule.Adapter()
				if rule.RuleType() == constant.SubRules {
					if target != "" && !seenSubs[target] {
						seenSubs[target] = true
						walkRules(subRules[target])
					}
					continue
				}
				if target != "" && !seenRoots[target] {
					seenRoots[target] = true
					graph.Roots = append(graph.Roots, target)
				}
			}
		}
		walkRules(tunnel.Rules())
	}

	proxies := proxiesWithProviders()
	for name, p := range proxies {
		if dialer := p.ProxyInfo().DialerProxy; dialer != "" {
			graph.DialerProxies[name] = dialer
		}
		switch adapter := p.Adapter().(type) {
		case *outboundgroup.Selector:
			members := make([]string, 0, len(adapter.Proxies()))
			for _, m := range adapter.Proxies() {
				members = append(members, m.Name())
			}
			graph.Groups[name] = backend.RoutingGroup{
				Type:    "selector",
				Members: members,
				Now:     adapter.Now(),
			}
		case *outboundgroup.Fallback:
			var meta struct {
				Now            string `json:"now"`
				Fixed          string `json:"fixed"`
				TestURL        string `json:"testUrl"`
				ExpectedStatus string `json:"expectedStatus"`
			}
			if data, err := adapter.MarshalJSON(); err == nil {
				_ = json.Unmarshal(data, &meta)
			}
			groupProxies := adapter.Proxies()
			members := make([]string, 0, len(groupProxies))
			alive := make(map[string]bool, len(groupProxies))
			for _, m := range groupProxies {
				mName := m.Name()
				members = append(members, mName)
				alive[mName] = m.AliveForTestUrl(meta.TestURL)
			}
			graph.Groups[name] = backend.RoutingGroup{
				Type:           "fallback",
				Members:        members,
				Now:            meta.Now,
				Fixed:          meta.Fixed,
				TestURL:        meta.TestURL,
				ExpectedStatus: meta.ExpectedStatus,
				Alive:          alive,
			}
		case *outboundgroup.URLTest:
			var meta struct {
				Now            string `json:"now"`
				Fixed          string `json:"fixed"`
				TestURL        string `json:"testUrl"`
				ExpectedStatus string `json:"expectedStatus"`
			}
			if data, err := adapter.MarshalJSON(); err == nil {
				_ = json.Unmarshal(data, &meta)
			}
			groupProxies := adapter.Proxies()
			members := make([]string, 0, len(groupProxies))
			alive := make(map[string]bool, len(groupProxies))
			for _, m := range groupProxies {
				mName := m.Name()
				members = append(members, mName)
				alive[mName] = m.AliveForTestUrl(meta.TestURL)
			}
			graph.Groups[name] = backend.RoutingGroup{
				Type:           "url-test",
				Members:        members,
				Now:            meta.Now,
				Fixed:          meta.Fixed,
				TestURL:        meta.TestURL,
				ExpectedStatus: meta.ExpectedStatus,
				Alive:          alive,
			}
		case *outboundgroup.LoadBalance:
			var meta struct {
				TestURL        string `json:"testUrl"`
				ExpectedStatus string `json:"expectedStatus"`
			}
			if data, err := adapter.MarshalJSON(); err == nil {
				_ = json.Unmarshal(data, &meta)
			}
			groupProxies := adapter.Proxies()
			members := make([]string, 0, len(groupProxies))
			alive := make(map[string]bool, len(groupProxies))
			for _, m := range groupProxies {
				mName := m.Name()
				members = append(members, mName)
				alive[mName] = m.AliveForTestUrl(meta.TestURL)
			}
			graph.Groups[name] = backend.RoutingGroup{
				Type:           "load-balance",
				Members:        members,
				TestURL:        meta.TestURL,
				ExpectedStatus: meta.ExpectedStatus,
				Alive:          alive,
			}
		}
	}
	return graph, nil
}

func (backendInspection) GroupSelections(ctx context.Context, names []string) (map[string]string, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	// Exclusive lock required: mihomo Fallback.Now() clears selected without internal sync.
	for !runLock.TryLock() {
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(10 * time.Millisecond):
		}
	}
	defer runLock.Unlock()
	proxies := tunnel.Proxies()
	out := make(map[string]string, len(names))
	for _, name := range names {
		p, ok := proxies[name]
		if !ok {
			continue
		}
		if group, ok := p.Adapter().(outboundgroup.ProxyGroup); ok {
			if now := group.Now(); now != "" {
				out[name] = now
			}
		}
	}
	return out, nil
}

func (backendInspection) Connections(ctx context.Context) ([][]string, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	result := [][]string{}
	statistic.DefaultManager.Range(func(c statistic.Tracker) bool {
		result = append(result, append([]string(nil), c.Chains()...))
		return true
	})
	return result, nil
}

func (backendInspection) ProbeProxy(ctx context.Context, name string, probe backend.GroupProbe) (bool, error) {
	runLock.RLock()
	p := proxiesWithProviders()[name]
	runLock.RUnlock()
	if p == nil {
		return false, errors.New("unknown proxy")
	}
	targetURL := probe.TestURL
	if targetURL == "" {
		targetURL = constant.DefaultTestURL
	}
	expected, _ := utils.NewUnsignedRanges[uint16](probe.ExpectedStatus)
	delay, err := p.URLTest(ctx, targetURL, expected)
	return err == nil && delay > 0, err
}

func (backendInspection) RefreshFallbackGroups(ctx context.Context, names []string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	for !runLock.TryRLock() {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(10 * time.Millisecond):
		}
	}
	proxies := proxiesWithProviders()
	seen := map[cp.ProxyProvider]bool{}
	providers := make([]cp.ProxyProvider, 0, len(names))
	for _, name := range names {
		p := proxies[name]
		if p == nil {
			continue
		}
		fb, ok := p.Adapter().(*outboundgroup.Fallback)
		if !ok {
			continue
		}
		for _, provider := range fb.Providers() {
			if provider != nil && !seen[provider] {
				seen[provider] = true
				providers = append(providers, provider)
			}
		}
	}
	runLock.RUnlock()
	for _, provider := range providers {
		go func(pd cp.ProxyProvider) {
			pd.HealthCheck()
		}(provider)
	}
	return nil
}

func (backendInspection) PinGroup(ctx context.Context, group, target string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	for !runLock.TryLock() {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(10 * time.Millisecond):
		}
	}
	defer runLock.Unlock()
	p := proxiesWithProviders()[group]
	if p == nil {
		return nil
	}
	if fb, ok := p.Adapter().(*outboundgroup.Fallback); ok {
		for _, member := range fb.Proxies() {
			if member.Name() == target {
				fb.ForceSet(target)
				return nil
			}
		}
	}
	return nil
}

func (backendPlatform) NotifySubscription(ctx context.Context, notice application.SubscriptionNotice) (bool, error) {
	var shown bool
	err := platformBroker.Call(ctx, "notification.subscription", notice, &shown)
	return shown, err
}

func backendSelfPackages(packageName string) []string {
	packages := make([]string, len(allowedBackendPackages))
	copy(packages, allowedBackendPackages)
	return packages
}

func backendNodePortOffset(packageName string) int {
	switch packageName {
	case "com.makriq.flclash.dev":
		return 4096
	case "com.makriq.flclash.backendtest":
		return 8192
	case "com.makriq.flclash.backendcheck":
		return 12288
	case "com.makriq.flclash.rust":
		return 16384
	case "com.makriq.flclash.rust.dev":
		return 19456
	case "com.makriq.flclash.rust.backendtest":
		return 22528
	case "com.makriq.flclash.rust.backendcheck":
		return 25600
	default:
		return 0
	}
}

// Provider timers belong to the installed engine configuration. Release every
// old reference before replacement, including the read-only API's cached map.
func closeBackendProviders(ctx context.Context) error {
	runLock.Lock()
	providers := map[io.Closer]bool{}
	add := func(value any) {
		if closer, ok := value.(io.Closer); ok {
			providers[closer] = true
		}
	}
	for _, p := range tunnel.Providers() {
		add(p)
	}
	for _, p := range tunnel.RuleProviders() {
		add(p)
	}
	for _, p := range externalProviders {
		add(p)
	}
	runLock.Unlock()
	for provider := range providers {
		if err := ctx.Err(); err != nil {
			return err
		}
		if err := provider.Close(); err != nil {
			return err
		}
	}
	return ctx.Err()
}
func (backendEngine) Forget(ctx context.Context) error {
	if err := closeBackendProviders(ctx); err != nil {
		return err
	}
	empty := config.DefaultRawConfig()
	empty.Port = 0
	empty.SocksPort = 0
	empty.MixedPort = 0
	empty.RedirPort = 0
	empty.TProxyPort = 0
	empty.ExternalController = ""
	empty.Secret = ""
	empty.Tun.Enable = false
	if err := setupConfigWithContext(ctx, &SetupParams{Config: empty}, false); err != nil {
		return err
	}
	handleResetConnections()
	handleResetTraffic()
	runLock.Lock()
	defer runLock.Unlock()
	stopHealthCheckForwarder()
	stopRequestForwarder()
	currentConfig = nil
	currentRuntimeRawConfig = map[string]any{}
	currentTestURL = ""
	externalProviders = map[string]cp.Provider{}
	*state.CurrentState = state.State{}
	return ctx.Err()
}

// Read-only engine adapter: selection persistence and apply stay in Go service.
func readBackendProxyPins(ctx context.Context) (map[string]string, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	// Exclusive lock required: Fallback.MarshalJSON() calls Now(), which may clear selected.
	runLock.Lock()
	defer runLock.Unlock()
	result := map[string]string{}
	for name, proxy := range tunnel.Proxies() {
		if proxy.Type() != constant.Fallback {
			continue
		}
		data, err := proxy.MarshalJSON()
		if err != nil {
			return nil, err
		}
		var value struct {
			Fixed string `json:"fixed"`
		}
		if err = json.Unmarshal(data, &value); err != nil {
			return nil, err
		}
		result[name] = value.Fixed
	}
	return result, nil
}
