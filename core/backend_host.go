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
				return engine.DialTunnelTCP(ctx, address)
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

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	if !engine.Connected() {
		if err := engine.Init(ctx, home, int(version.Load())); err != nil {
			return err.Error()
		}
	}
	if !engine.Connected() {
		return errConcordUnavailable.Error()
	}
	issues, err := engine.ValidateConfigFile(ctx, name)
	if err != nil {
		return err.Error()
	}
	if len(issues) > 0 {
		return strings.Join(issues, "; ")
	}
	return ""
}

type backendEngine struct{ probe *transport.SOCKSProbe }

// Keep the configured mixed port for Start. When the app serves local UI
// assets, keep their path out of automatic download setup.
func embeddedExecutorConfig(current *EngineConfig, running bool) *EngineConfig {
	if current == nil {
		return nil
	}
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
		copyConfig.General.MixedPort = 0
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
	if err := updateConfigWithContext(ctx, &params); err != nil {
		return err
	}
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
	if err = setupConfigWithContext(ctx, &SetupParams{Config: raw, SelectedMap: payload.Selected, TestURL: payload.TestURL}, false); err != nil {
		return err
	}
	handleSetState(string(payload.State))
	bumpRouteEpoch()
	return ctx.Err()
}

// Older committed plans used RawConfig's JSON spelling ("rule" instead of "rules").
// Recovery normally recompiles original input, but rollback must also preserve their routing.
func unmarshalBackendEngineConfig(payload json.RawMessage) (map[string]any, error) {
	var fields map[string]any
	if err := UnmarshalJson(payload, &fields); err != nil {
		return nil, err
	}
	if fields == nil {
		fields = map[string]any{}
	}
	if _, present := fields["rules"]; !present {
		if legacy, ok := fields["rule"]; ok {
			fields["rules"] = legacy
		}
	}
	delete(fields, "rule")
	return fields, nil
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
	if engine.Connected() {
		for group, selected := range payload.Selected {
			if before.Selected[group] == selected {
				continue
			}
			if err := engine.SelectProxy(ctx, group, selected); err != nil {
				return err
			}
		}
		for group := range before.Selected {
			if _, exists := payload.Selected[group]; exists {
				continue
			}
			if err := engine.SelectProxy(ctx, group, ""); err != nil {
				return err
			}
		}
	}
	handleSetState(string(payload.State))
	refreshRoute()
	return ctx.Err()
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

func (backendEngine) Stop(ctx context.Context) error {
	return handleStopListenerWithContext(ctx)
}

func (backendEngine) Observe(context.Context) (backend.Observation, error) {
	runLock.RLock()
	defer runLock.RUnlock()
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
func checkBackendIngress() error {
	if currentConfig == nil {
		return errors.New("no applied engine configuration")
	}
	if engine.Connected() {
		status := engine.EngineStatus()
		for _, fault := range status.Faults {
			if fault.Service == "mixed" && currentConfig.General.MixedPort != 0 {
				return errors.New("mixed listener did not bind")
			}
		}
	}
	if state.CurrentState.VpnProps.Enable {
		return nil
	}
	g := currentConfig.General
	// Android TUN is always owned by VpnService (state.CurrentState.VpnProps.Enable);
	// desktop-style config tun.enable is stripped before applying to Concord and does
	// not constitute an active proxy-only ingress.
	if g.Port != 0 || g.MixedPort != 0 || g.SocksPort != 0 ||
		g.RedirPort != 0 || g.TProxyPort != 0 ||
		g.ShadowSocksConfig != "" || g.VmessConfig != "" ||
		g.TuicServerEnable ||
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
	runLock.RLock()
	target := currentTestURL
	runLock.RUnlock()
	if target == "" {
		return true, nil
	}
	if !engine.Connected() {
		return false, errors.New("no active outbound")
	}
	res, err := engine.DelayTest(ctx, "GLOBAL", target, 5000, "")
	if err != nil {
		return false, err
	}
	return res != nil && res.Value > 0, nil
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
	runLock.RLock()
	cfg := currentConfig
	rawCfg := currentRuntimeRawConfig
	runLock.RUnlock()

	mode := "rule"
	if cfg != nil && cfg.General.Mode != "" {
		mode = strings.ToLower(cfg.General.Mode)
	}
	if engine.Connected() {
		if gen, err := engine.General(ctx); err == nil && gen != nil && gen.Mode != "" {
			mode = strings.ToLower(gen.Mode)
		}
	}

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
		seenRoots := map[string]bool{}
		if engine.Connected() {
			if rules, err := engine.Rules(ctx); err == nil {
				for _, rule := range rules {
					if rule.Target != "" && !seenRoots[rule.Target] {
						seenRoots[rule.Target] = true
						graph.Roots = append(graph.Roots, rule.Target)
					}
				}
			}
		}
	}

	// Extract dialer-proxy links from the compiled config's proxies.
	if proxies, ok := rawCfg["proxies"].([]any); ok {
		for _, item := range proxies {
			p, ok := item.(map[string]any)
			if !ok {
				continue
			}
			name, _ := p["name"].(string)
			dialer, _ := p["dialer-proxy"].(string)
			if name != "" && dialer != "" {
				graph.DialerProxies[name] = dialer
			}
		}
	}

	if engine.Connected() {
		groups, err := engine.ProxyGroups(ctx)
		if err != nil {
			return graph, err
		}
		states, _ := engine.ProxyStates(ctx, nil)
		stateByName := map[string]concordProxyState{}
		if states != nil {
			for _, st := range states.Proxies {
				stateByName[st.Name] = st
			}
		}
		aliveForURL := func(name, testURL string) bool {
			st, ok := stateByName[name]
			if !ok {
				return true
			}
			if testURL != "" {
				for _, u := range st.Extra {
					if u.URL == testURL {
						return u.Alive
					}
				}
			}
			return st.Alive
		}
		for _, g := range groups.Groups {
			kind := normalizeRoutingGroupType(g.Type)
			if kind == "" {
				continue
			}
			rg := backend.RoutingGroup{
				Type:           kind,
				Members:        append([]string(nil), g.All...),
				Now:            g.Now,
				Fixed:          g.Fixed,
				TestURL:        g.TestURL,
				ExpectedStatus: g.ExpectedStatus,
			}
			if kind != "selector" {
				alive := make(map[string]bool, len(g.All))
				for _, member := range g.All {
					alive[member] = aliveForURL(member, g.TestURL)
				}
				rg.Alive = alive
			}
			graph.Groups[g.Name] = rg
		}
	}
	return graph, nil
}

func normalizeRoutingGroupType(kind string) string {
	switch strings.ToLower(strings.TrimSpace(kind)) {
	case "selector":
		return "selector"
	case "fallback":
		return "fallback"
	case "urltest", "url-test":
		return "url-test"
	case "loadbalance", "load-balance":
		return "load-balance"
	default:
		return ""
	}
}

func (backendInspection) GroupSelections(ctx context.Context, names []string) (map[string]string, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	out := make(map[string]string, len(names))
	if !engine.Connected() {
		return out, nil
	}
	groups, err := engine.ProxyGroups(ctx)
	if err != nil {
		return nil, err
	}
	wanted := make(map[string]bool, len(names))
	for _, name := range names {
		wanted[name] = true
	}
	for _, g := range groups.Groups {
		if wanted[g.Name] && g.Now != "" {
			out[g.Name] = g.Now
		}
	}
	return out, nil
}

func (backendInspection) Connections(ctx context.Context) ([][]string, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return engine.ActiveChains(), nil
}

func (backendInspection) ProbeProxy(ctx context.Context, name string, probe backend.GroupProbe) (bool, error) {
	if !engine.Connected() {
		return false, errors.New("unknown proxy")
	}
	targetURL := probe.TestURL
	if targetURL == "" {
		targetURL = "https://www.gstatic.com/generate_204"
	}
	res, err := engine.DelayTest(ctx, name, targetURL, 5000, probe.ExpectedStatus)
	if err != nil {
		return false, err
	}
	return res != nil && res.Value > 0, nil
}

func (backendInspection) RefreshFallbackGroups(ctx context.Context, names []string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !engine.Connected() {
		return nil
	}
	providers, err := engine.Providers(ctx)
	if err != nil {
		return nil
	}
	for _, p := range providers {
		if strings.EqualFold(p.Type, "proxy") {
			name := p.Name
			go func() {
				pctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
				defer cancel()
				_ = engine.ProviderHealthCheck(pctx, name)
			}()
		}
	}
	return nil
}

func (backendInspection) PinGroup(ctx context.Context, group, target string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !engine.Connected() {
		return nil
	}
	return engine.SelectProxy(ctx, group, target)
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

func (backendEngine) Forget(ctx context.Context) error {
	empty := defaultRawConfigMap()
	empty["port"] = 0
	empty["socks-port"] = 0
	empty["mixed-port"] = 0
	empty["redir-port"] = 0
	empty["tproxy-port"] = 0
	empty["external-controller"] = ""
	empty["secret"] = ""
	if err := setupConfigWithContext(ctx, &SetupParams{Config: empty}, false); err != nil {
		return err
	}
	if home := engine.HomeDir(); home != "" {
		stagedPath := filepath.Join(home, "backend", "concord-runtime.yaml")
		_ = os.Remove(stagedPath)
		_ = os.Remove(stagedPath + ".tmp")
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
	*state.CurrentState = state.State{}
	return ctx.Err()
}

func readBackendProxyPins(ctx context.Context) (map[string]string, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	result := map[string]string{}
	if !engine.Connected() {
		return result, nil
	}
	groups, err := engine.ProxyGroups(ctx)
	if err != nil {
		return nil, err
	}
	for _, g := range groups.Groups {
		if strings.EqualFold(g.Type, "fallback") {
			result[g.Name] = g.Fixed
		}
	}
	return result, nil
}
