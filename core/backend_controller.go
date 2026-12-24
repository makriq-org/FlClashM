package main

import (
	"bytes"
	"context"
	"core/backend"
	application "core/backend/service"
	"crypto/rand"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
)

var backendController struct {
	mu            sync.Mutex
	server        *http.Server
	baseCancel    context.CancelFunc
	configuration string
}

type controllerWork struct {
	handler  http.Handler
	request  *http.Request
	response *controllerResponse
}

var controllerCommands sync.Map

type controllerResponse struct {
	headers http.Header
	status  int
	body    bytes.Buffer
}

func (r *controllerResponse) Header() http.Header { return r.headers }
func (r *controllerResponse) WriteHeader(code int) {
	if r.status == 0 {
		r.status = code
	}
}
func (r *controllerResponse) Write(data []byte) (int, error) {
	if r.status == 0 {
		r.status = 200
	}
	if r.body.Len()+len(data) > 1<<20 {
		return 0, errors.New("controller response too large")
	}
	return r.body.Write(data)
}

func closeBackendControllerLocked() {
	if backendController.server != nil {
		_ = backendController.server.Close()
		backendController.server = nil
		backendController.configuration = ""
	}
	if backendController.baseCancel != nil {
		backendController.baseCancel()
		backendController.baseCancel = nil
	}
	closeControllerWebSockets()
}

func closeBackendController() {
	backendController.mu.Lock()
	defer backendController.mu.Unlock()
	closeBackendControllerLocked()
}

// Called under the engine adapter's serialized application.
func applyBackendController(ctx context.Context, controller *ControllerConfig) error {
	backendController.mu.Lock()
	defer backendController.mu.Unlock()
	if controller == nil {
		controller = &ControllerConfig{}
	}
	raw, _ := json.Marshal(controller)
	key := string(raw)
	if backendController.configuration == key {
		return nil
	}
	closeBackendControllerLocked()
	if err := ctx.Err(); err != nil {
		return err
	}
	if controller.ExternalController == "" {
		backendController.configuration = key
		return nil
	}
	ln, err := (&net.ListenConfig{}).Listen(ctx, "tcp", controller.ExternalController)
	if err != nil {
		return err
	}
	baseCtx, baseCancel := context.WithCancel(context.Background())
	router := newEmbeddedControllerRouter(controller, backendControllerGate)
	server := &http.Server{
		Handler:           router,
		ReadHeaderTimeout: 15 * time.Second,
		BaseContext: func(net.Listener) context.Context {
			return baseCtx
		},
	}
	backendController.server = server
	backendController.baseCancel = baseCancel
	backendController.configuration = key
	go func() { _ = server.Serve(ln) }()
	return nil
}

// newEmbeddedControllerRouter builds a Clash-compatible HTTP controller where
// CORS and secret authentication always run before the command gate.
func newEmbeddedControllerRouter(cfg *ControllerConfig, gate func(http.Handler) http.Handler) http.Handler {
	if cfg == nil {
		cfg = &ControllerConfig{}
	}
	coreHandler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		serveControllerEndpoint(w, r, cfg)
	})
	handler := http.Handler(coreHandler)
	if gate != nil {
		handler = gate(handler)
	}
	return withControllerCORS(cfg.Cors, withControllerAuth(cfg.Secret, handler))
}

func withControllerCORS(cors ControllerCorsConfig, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		origin := r.Header.Get("Origin")
		if origin != "" {
			allowed := false
			allowAll := len(cors.AllowOrigins) == 0
			for _, candidate := range cors.AllowOrigins {
				if candidate == "*" {
					allowAll = true
					allowed = true
					break
				}
				if candidate == origin {
					allowed = true
					break
				}
			}
			if allowAll {
				w.Header().Set("Access-Control-Allow-Origin", "*")
			} else if allowed {
				w.Header().Set("Access-Control-Allow-Origin", origin)
				w.Header().Add("Vary", "Origin")
			}
			w.Header().Set("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS")
			w.Header().Set("Access-Control-Allow-Headers", "Authorization, Content-Type")
			if cors.AllowPrivateNetwork && r.Header.Get("Access-Control-Request-Private-Network") == "true" {
				w.Header().Set("Access-Control-Allow-Private-Network", "true")
			}
		}
		if r.Method == http.MethodOptions {
			w.WriteHeader(http.StatusNoContent)
			return
		}
		next.ServeHTTP(w, r)
	})
}

func withControllerAuth(secret string, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if secret == "" {
			next.ServeHTTP(w, r)
			return
		}
		// Allow static UI files under /ui without Authorization header.
		if (r.Method == http.MethodGet || r.Method == http.MethodHead) &&
			(r.URL.Path == "/" || r.URL.Path == "/ui" || strings.HasPrefix(r.URL.Path, "/ui/")) {
			next.ServeHTTP(w, r)
			return
		}
		token := ""
		if auth := r.Header.Get("Authorization"); auth != "" {
			if rest, ok := strings.CutPrefix(auth, "Bearer "); ok {
				token = rest
			}
		}
		if token == "" {
			token = r.URL.Query().Get("token")
		}
		if subtle.ConstantTimeCompare([]byte(token), []byte(secret)) != 1 {
			writeControllerJSON(w, http.StatusUnauthorized, map[string]string{"message": "Unauthorized"})
			return
		}
		next.ServeHTTP(w, r)
	})
}

func writeControllerJSON(w http.ResponseWriter, status int, value any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(value)
}

func serveControllerEndpoint(w http.ResponseWriter, r *http.Request, cfg *ControllerConfig) {
	path := strings.TrimSuffix(r.URL.Path, "/")
	if path == "" {
		path = "/"
	}

	switch {
	case r.Method == http.MethodGet && path == "/":
		if cfg.ExternalUI != "" {
			http.Redirect(w, r, "/ui/", http.StatusFound)
			return
		}
		writeControllerJSON(w, http.StatusOK, map[string]string{"hello": "concord"})
		return

	case (r.Method == http.MethodGet || r.Method == http.MethodHead) && (path == "/ui" || strings.HasPrefix(r.URL.Path, "/ui/")):
		if cfg.ExternalUI == "" {
			http.NotFound(w, r)
			return
		}
		uiDir := cfg.ExternalUI
		if !filepath.IsAbs(uiDir) && engine.HomeDir() != "" {
			uiDir = filepath.Join(engine.HomeDir(), uiDir)
		}
		if _, err := os.Stat(uiDir); err != nil {
			http.NotFound(w, r)
			return
		}
		http.StripPrefix("/ui", http.FileServer(http.Dir(uiDir))).ServeHTTP(w, r)
		return

	case r.Method == http.MethodGet && path == "/version":
		writeControllerJSON(w, http.StatusOK, map[string]any{
			"meta":    true,
			"version": currentCoreVersion(),
		})
		return

	case r.Method == http.MethodGet && path == "/configs":
		runLock.RLock()
		hasCfg := currentConfig != nil
		var general GeneralConfig
		if hasCfg {
			general = currentConfig.General
		}
		runLock.RUnlock()
		if !hasCfg {
			writeControllerJSON(w, http.StatusOK, map[string]any{"mode": "rule"})
			return
		}
		writeControllerJSON(w, http.StatusOK, map[string]any{
			"port":              general.Port,
			"socks-port":        general.SocksPort,
			"redir-port":        general.RedirPort,
			"tproxy-port":       general.TProxyPort,
			"mixed-port":        general.MixedPort,
			"allow-lan":         general.AllowLan,
			"bind-address":      general.BindAddress,
			"mode":              general.Mode,
			"log-level":         general.LogLevel,
			"ipv6":              general.IPv6,
			"find-process-mode": general.FindProcessMode,
			"tcp-concurrent":    general.TCPConcurrent,
			"unified-delay":     general.UnifiedDelay,
			"interface-name":    general.Interface,
		})
		return

	case r.Method == http.MethodGet && path == "/proxies":
		writeControllerJSON(w, http.StatusOK, map[string]any{
			"proxies": handleGetProxies(),
		})
		return

	case r.Method == http.MethodGet && strings.HasPrefix(path, "/proxies/") && strings.HasSuffix(path, "/delay"):
		escaped := strings.TrimSuffix(r.URL.EscapedPath(), "/")
		encoded := strings.TrimSuffix(strings.TrimPrefix(escaped, "/proxies/"), "/delay")
		name, err := url.PathUnescape(encoded)
		if err != nil || name == "" {
			writeControllerJSON(w, http.StatusBadRequest, map[string]string{"message": "invalid proxy name"})
			return
		}
		testURL := r.URL.Query().Get("url")
		if testURL == "" {
			runLock.RLock()
			testURL = currentTestURL
			runLock.RUnlock()
		}
		timeoutMs, _ := strconv.ParseInt(r.URL.Query().Get("timeout"), 10, 64)
		timeout := timeoutFromMillis(timeoutMs, 5*time.Second)
		delay, tested := measureProxyDelay(r.Context(), name, testURL, timeout)
		if !tested || delay <= 0 {
			writeControllerJSON(w, http.StatusGatewayTimeout, map[string]string{"message": "delay test failed"})
			return
		}
		writeControllerJSON(w, http.StatusOK, map[string]int32{"delay": delay})
		return

	case r.Method == http.MethodGet && strings.HasPrefix(path, "/proxies/"):
		escaped := strings.TrimSuffix(r.URL.EscapedPath(), "/")
		name, err := url.PathUnescape(strings.TrimPrefix(escaped, "/proxies/"))
		if err != nil {
			writeControllerJSON(w, http.StatusBadRequest, map[string]string{"message": "invalid proxy name"})
			return
		}
		proxies := proxiesWithDescriptions()
		item, ok := proxies[name]
		if !ok {
			writeControllerJSON(w, http.StatusNotFound, map[string]string{"message": "proxy not found"})
			return
		}
		writeControllerJSON(w, http.StatusOK, item)
		return

	case r.Method == http.MethodGet && path == "/rules":
		rules := []concordRuleEntry{}
		if engine.Connected() {
			if fetched, err := engine.Rules(r.Context()); err == nil {
				rules = fetched
			}
		}
		out := make([]map[string]any, 0, len(rules))
		for _, rule := range rules {
			out = append(out, map[string]any{
				"type":    rule.Type,
				"payload": rule.Payload,
				"proxy":   rule.Target,
			})
		}
		writeControllerJSON(w, http.StatusOK, map[string]any{"rules": out})
		return

	case r.Method == http.MethodGet && path == "/connections":
		if isWebSocketRequest(r) {
			serveControllerPeriodicWS(w, r, controllerStreamInterval(r), func() any {
				return engine.ConnectionsSnapshot()
			})
			return
		}
		writeControllerJSON(w, http.StatusOK, engine.ConnectionsSnapshot())
		return

	case r.Method == http.MethodDelete && path == "/connections":
		handleCloseConnections()
		w.WriteHeader(http.StatusNoContent)
		return

	case r.Method == http.MethodDelete && strings.HasPrefix(path, "/connections/"):
		id := strings.TrimPrefix(path, "/connections/")
		handleCloseConnection(id)
		w.WriteHeader(http.StatusNoContent)
		return

	case r.Method == http.MethodGet && path == "/providers/proxies":
		providers := map[string]any{}
		if engine.Connected() {
			if list, err := engine.Providers(r.Context()); err == nil {
				for _, p := range list {
					if strings.EqualFold(p.Type, "proxy") {
						providers[p.Name] = concordProviderToExternal(p)
					}
				}
			}
		}
		writeControllerJSON(w, http.StatusOK, map[string]any{"providers": providers})
		return

	case r.Method == http.MethodGet && path == "/providers/rules":
		providers := map[string]any{}
		if engine.Connected() {
			if list, err := engine.Providers(r.Context()); err == nil {
				for _, p := range list {
					if strings.EqualFold(p.Type, "rule") {
						providers[p.Name] = concordProviderToExternal(p)
					}
				}
			}
		}
		writeControllerJSON(w, http.StatusOK, map[string]any{"providers": providers})
		return

	case r.Method == http.MethodPut && (strings.HasPrefix(path, "/providers/proxies/") || strings.HasPrefix(path, "/providers/rules/")):
		var encoded string
		if strings.HasPrefix(r.URL.EscapedPath(), "/providers/proxies/") {
			encoded = strings.TrimPrefix(r.URL.EscapedPath(), "/providers/proxies/")
		} else {
			encoded = strings.TrimPrefix(r.URL.EscapedPath(), "/providers/rules/")
		}
		name, err := url.PathUnescape(strings.TrimSuffix(encoded, "/"))
		if err != nil || name == "" {
			writeControllerJSON(w, http.StatusBadRequest, map[string]string{"message": "invalid provider name"})
			return
		}
		if err := engine.UpdateProvider(r.Context(), name); err != nil {
			writeControllerJSON(w, http.StatusBadGateway, map[string]string{"message": err.Error()})
			return
		}
		w.WriteHeader(http.StatusNoContent)
		return

	case r.Method == http.MethodPost && path == "/cache/fakeip/flush":
		if engine.Connected() {
			_ = engine.FlushFakeIP(r.Context())
		}
		w.WriteHeader(http.StatusNoContent)
		return

	case r.Method == http.MethodPost && path == "/dns/flush":
		if engine.Connected() {
			_ = engine.ClearDNSCache(r.Context())
		}
		w.WriteHeader(http.StatusNoContent)
		return

	case r.Method == http.MethodGet && path == "/memory":
		if isWebSocketRequest(r) {
			serveControllerPeriodicWS(w, r, time.Second, func() any {
				return map[string]uint64{
					"inuse":   currentCoreMemory(),
					"oslimit": 0,
				}
			})
			return
		}
		writeControllerJSON(w, http.StatusOK, map[string]uint64{
			"inuse":   currentCoreMemory(),
			"oslimit": 0,
		})
		return

	case r.Method == http.MethodGet && path == "/traffic":
		if isWebSocketRequest(r) {
			serveControllerPeriodicWS(w, r, time.Second, func() any {
				t := engine.Traffic(false)
				return map[string]int64{
					"up":   t.Up,
					"down": t.Down,
				}
			})
			return
		}
		t := engine.Traffic(false)
		writeControllerJSON(w, http.StatusOK, map[string]int64{
			"up":   t.Up,
			"down": t.Down,
		})
		return

	case r.Method == http.MethodGet && path == "/logs":
		serveControllerLogs(w, r)
		return

	default:
		writeControllerJSON(w, http.StatusNotFound, map[string]string{"message": "not found"})
	}
}

func backendControllerGate(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == "GET" || r.Method == "HEAD" || r.Method == "OPTIONS" {
			next.ServeHTTP(w, r)
			return
		}
		applicationMu.Lock()
		app := applicationBackend
		applicationMu.Unlock()
		if app == nil {
			http.Error(w, "backend is not ready", 503)
			return
		}
		body, err := io.ReadAll(io.LimitReader(r.Body, backend.MaxRequestBytes+1))
		if err != nil || len(body) > backend.MaxRequestBytes {
			http.Error(w, "invalid controller request", 400)
			return
		}
		path := strings.TrimSuffix(r.URL.Path, "/")
		if r.Method == "PATCH" && path == "/configs" {
			var patch map[string]json.RawMessage
			if json.Unmarshal(body, &patch) != nil {
				http.Error(w, "invalid settings", 400)
				return
			}
			if err = runApplicationCommand(r.Context(), app, "settings.patch", map[string]any{"patch": map[string]any{"patchClashConfig": patch}}); err != nil {
				http.Error(w, err.Error(), 400)
				return
			}
			w.WriteHeader(204)
			return
		}
		if r.Method == "PUT" && path == "/configs" {
			var request struct {
				Payload string `json:"payload"`
				Path    string `json:"path"`
			}
			if len(body) > 0 && json.Unmarshal(body, &request) != nil {
				http.Error(w, "invalid configuration request", 400)
				return
			}
			if request.Path != "" {
				http.Error(w, "use a profile payload to replace the active profile", 400)
				return
			}
			if request.Payload == "" {
				err = runApplicationCommand(r.Context(), app, "runtime.restart", nil)
			} else {
				var settings struct {
					ID string `json:"currentProfileId"`
				}
				raw, _ := app.ExportSettings()
				_ = json.Unmarshal(raw, &settings)
				if settings.ID == "" {
					http.Error(w, "no active profile", 400)
					return
				}
				var revision uint64
				for _, record := range app.Snapshot().Catalog.Profiles {
					var id string
					_ = json.Unmarshal(record.Metadata["id"], &id)
					if id == settings.ID {
						revision = record.Revision
						break
					}
				}
				err = runApplicationCommand(r.Context(), app, "profile.put", map[string]any{"metadata": map[string]string{"id": settings.ID}, "source": request.Payload, "expectedRevision": revision})
			}
			if err != nil {
				http.Error(w, err.Error(), 400)
				return
			}
			w.WriteHeader(204)
			return
		}
		if strings.HasPrefix(path, "/proxies/") && (r.Method == "PUT" || r.Method == "DELETE") {
			escaped := strings.TrimSuffix(r.URL.EscapedPath(), "/")
			group, decodeErr := url.PathUnescape(strings.TrimPrefix(escaped, "/proxies/"))
			if decodeErr != nil {
				http.Error(w, "invalid group", 400)
				return
			}
			var request struct {
				Name string `json:"name"`
			}
			if r.Method == "PUT" && (json.Unmarshal(body, &request) != nil || request.Name == "") {
				http.Error(w, "proxy name is required", 400)
				return
			}
			params := map[string]any{"group": group, "proxy": request.Name, "reset": r.Method == "DELETE"}
			if err = runApplicationCommand(r.Context(), app, "proxy.select", params); err != nil {
				http.Error(w, err.Error(), 400)
				return
			}
			w.WriteHeader(204)
			return
		}
		allowed := strings.HasPrefix(path, "/connections") || strings.HasPrefix(path, "/providers/") || strings.HasPrefix(path, "/cache/") || path == "/dns/flush"
		if !allowed {
			http.Error(w, "unsupported embedded controller command", 400)
			return
		}
		id := "controller-" + rand.Text()
		copyRequest := r.Clone(context.Background())
		copyRequest.Body = io.NopCloser(bytes.NewReader(body))
		response := &controllerResponse{headers: http.Header{}}
		controllerCommands.Store(id, controllerWork{next, copyRequest, response})
		params, _ := json.Marshal(map[string]string{"token": id})
		result := make(chan error, 1)
		go func() {
			defer controllerCommands.Delete(id)
			result <- runApplicationCommandWithID(context.Background(), app, id, "engine.command", backend.EngineCommand{Method: "controller.dispatch", Params: params})
		}()
		select {
		case <-r.Context().Done():
			return
		case err = <-result:
		}
		if err != nil {
			http.Error(w, err.Error(), 400)
			return
		}
		for name, values := range response.headers {
			w.Header()[name] = values
		}
		if response.status == 0 {
			response.status = 204
		}
		w.WriteHeader(response.status)
		_, _ = w.Write(response.body.Bytes())
	})
}

func runApplicationCommand(ctx context.Context, app *application.App, method string, params any) error {
	return runApplicationCommandWithID(ctx, app, "control-"+rand.Text(), method, params)
}

func runApplicationCommandWithID(ctx context.Context, app *application.App, id, method string, params any) error {
	request, _ := json.Marshal(map[string]any{"apiVersion": 1, "operationId": id, "method": method, "params": params})
	var response struct {
		Error *backend.APIError `json:"error"`
	}
	if err := json.Unmarshal(app.Handle(request), &response); err != nil {
		return err
	}
	if response.Error != nil {
		return errors.New(response.Error.Message)
	}
	if strings.HasPrefix(method, "runtime.") || method == "engine.command" {
		_, err := app.AwaitRuntime(ctx, id)
		return err
	}
	receipt, err := app.Await(ctx, id)
	if err != nil {
		return err
	}
	if receipt.Status != "succeeded" {
		return errors.New(receipt.Error)
	}
	if receipt.RuntimeOperationID != "" {
		_, err = app.AwaitRuntime(ctx, receipt.RuntimeOperationID)
	}
	return err
}

func (backendEngine) Command(ctx context.Context, command backend.EngineCommand) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	var params struct {
		Token   string `json:"token"`
		ID      string `json:"id"`
		Name    string `json:"name"`
		Data    string `json:"data"`
		GeoType string `json:"geo-type"`
		GeoName string `json:"geo-name"`
	}
	if len(command.Params) > 0 && json.Unmarshal(command.Params, &params) != nil {
		return errors.New("invalid engine command parameters")
	}
	switch command.Method {
	case "cache.clear":
		return clearBackendCache(ctx, command.Params)
	case "cache.collect":
		return collectBackendCache(ctx, command.Params)
	case "controller.dispatch":
		value, ok := controllerCommands.LoadAndDelete(params.Token)
		if !ok {
			return errors.New("controller request expired")
		}
		work := value.(controllerWork)
		work.handler.ServeHTTP(work.response, work.request.WithContext(ctx))
		return ctx.Err()
	case "provider.refresh", "provider.sideload", "geo.update":
		completed := make(chan string, 1)
		done := func(value string) { completed <- value }
		switch command.Method {
		case "provider.refresh":
			handleUpdateExternalProvider(params.Name, done)
		case "provider.sideload":
			handleSideLoadExternalProvider(params.Name, []byte(params.Data), done)
		case "geo.update":
			switch params.GeoType {
			case "MMDB", "ASN", "GeoIp", "GeoSite":
			default:
				return errors.New("unsupported geo type")
			}
			handleUpdateGeoData(params.GeoType, params.GeoName, done)
		}
		if message := <-completed; message != "" {
			return errors.New(message)
		}
	case "connections.close":
		handleCloseConnections()
	case "connection.close":
		handleCloseConnection(params.ID)
	case "connections.reset":
		handleResetConnections()
	case "dns.clear":
		if !engine.Connected() {
			return errConcordUnavailable
		}
		if err := engine.ClearDNSCache(ctx); err != nil {
			return err
		}
		if err := engine.ResetNetwork(ctx); err != nil {
			return err
		}
		bumpRouteEpoch()
	case "traffic.reset":
		handleResetTraffic()
	default:
		return errors.New("unsupported engine command")
	}
	return ctx.Err()
}
