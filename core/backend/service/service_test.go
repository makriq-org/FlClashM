package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"core/backend"
	"core/backend/compile"
	"core/backend/profiles"
)

type testEngine struct {
	mu      sync.Mutex
	running bool
	payload json.RawMessage
	starts  int
	fail    bool
}

func (e *testEngine) Apply(ctx context.Context, plan *backend.RuntimePlan) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.fail {
		e.fail = false
		return errors.New("injected engine failure")
	}
	e.payload = plan.Payload()
	return nil
}
func (e *testEngine) Start(ctx context.Context) error {
	e.mu.Lock()
	defer e.mu.Unlock()
	e.running = true
	e.starts++
	return ctx.Err()
}
func (e *testEngine) Stop(ctx context.Context) error {
	e.mu.Lock()
	defer e.mu.Unlock()
	e.running = false
	return ctx.Err()
}
func (e *testEngine) Observe(ctx context.Context) (backend.Observation, error) {
	e.mu.Lock()
	defer e.mu.Unlock()
	state := "stopped"
	if e.running {
		state = "running"
	}
	return backend.Observation{State: state}, ctx.Err()
}

type testPlatform struct {
	mu      sync.Mutex
	running bool
	starts  int
}

func (p *testPlatform) Start(ctx context.Context, _ *backend.RuntimePlan) error {
	p.mu.Lock()
	p.running = true
	p.starts++
	p.mu.Unlock()
	return ctx.Err()
}
func (p *testPlatform) Stop(ctx context.Context) error {
	p.mu.Lock()
	p.running = false
	p.mu.Unlock()
	return ctx.Err()
}
func (p *testPlatform) Observe(ctx context.Context) (backend.Observation, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	state := "stopped"
	if p.running {
		state = "running"
	}
	return backend.Observation{State: state}, ctx.Err()
}

type testNodeMechanism struct{}

func (testNodeMechanism) Prepare(context.Context, backend.NodePlan) error { return nil }
func (testNodeMechanism) Start(context.Context, backend.NodeLaunch) error {
	return errors.New("unexpected external process")
}
func (testNodeMechanism) Stop(context.Context, string) error { return nil }
func (testNodeMechanism) StopAll(context.Context) error      { return nil }
func (testNodeMechanism) Observe(context.Context, string) (backend.Observation, error) {
	return backend.Observation{State: "stopped"}, nil
}
func (testNodeMechanism) Listening(context.Context, backend.NodePlan) (bool, error) {
	return false, nil
}
func (testNodeMechanism) AllocatePort(context.Context) (int, error) {
	return 0, errors.New("unexpected external process")
}
func (testNodeMechanism) Probe(context.Context, backend.NodeProbe) (bool, error) { return false, nil }
func (testNodeMechanism) HasNetwork(context.Context) (bool, error)               { return true, nil }
func (testNodeMechanism) RoutingGraph(context.Context) (backend.RoutingGraph, error) {
	return backend.RoutingGraph{Mode: "rule", Groups: map[string]backend.RoutingGroup{}}, nil
}
func (testNodeMechanism) ProbeProxy(context.Context, string, backend.GroupProbe) (bool, error) {
	return true, nil
}
func (testNodeMechanism) RefreshFallbackGroups(context.Context, []string) error { return nil }
func (testNodeMechanism) Connections(context.Context) ([][]string, error)       { return nil, nil }
func (testNodeMechanism) NetworkScope(context.Context) (string, error)          { return "host", nil }
func (testNodeMechanism) Read(context.Context, string, string) (backend.StrategyCache, error) {
	return backend.StrategyCache{}, nil
}
func (testNodeMechanism) Write(context.Context, string, string, backend.StrategyCache) error {
	return nil
}
func options(t *testing.T, directory string, engine *testEngine, ticks <-chan time.Time) Options {
	t.Helper()
	host := testNodeMechanism{}
	compiler := &compile.Compiler{Capabilities: compile.Capabilities{Platform: "android", HomeDir: directory, ProfilesDir: directory + "/profiles"}, Validate: func(ctx context.Context, config compile.Object) error { return ctx.Err() }}
	return Options{Directory: directory + "/backend", Compiler: compiler, ValidateSource: func(ctx context.Context, source string) error { _, err := compile.ParseProfile(source); return err }, Engine: engine, Platform: &testPlatform{}, Nodes: backend.NodeOptions{Adapter: host, Inspection: host, Cache: host, ABI: "host", ManualTicks: true}, Ticks: ticks, UserAgent: "Fixture/1"}
}
func openTestApp(t *testing.T, options Options) *App {
	t.Helper()
	app, err := Open(options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = app.Close() })
	return app
}

func TestPresentationSettingsDoNotSupersedeRuntime(t *testing.T) {
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))
	request(t, app, "add", "profile.put", map[string]any{"metadata": map[string]any{"id": "p"}, "source": "rules: ['MATCH,DIRECT']", "select": true})
	waitDomain(t, app, "add")
	request(t, app, "start", "runtime.start", nil)
	if _, err := app.AwaitRuntime(context.Background(), "start"); err != nil {
		t.Fatal(err)
	}
	before := app.Snapshot().Runtime
	for _, field := range []string{"openLogs", "autoCheckUpdate", "autoRun"} {
		request(t, app, field, "settings.patch", map[string]any{"patch": map[string]any{"appSetting": map[string]any{field: true}}})
		receipt := waitDomain(t, app, field)
		if receipt.RuntimeOperationID != "" {
			t.Fatalf("UI setting %s reapplied runtime", field)
		}
	}
	after := app.Snapshot().Runtime
	if after.Generation != before.Generation || after.StartedAt != before.StartedAt || after.Observed.State != "running" {
		t.Fatal("UI settings changed runtime", before, after)
	}
}

func TestAccessOwnershipPatchReappliesRuntimeWithoutUI(t *testing.T) {
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))
	request(t, app, "manual", "settings.patch", map[string]any{"patch": map[string]any{"vpnProps": map[string]any{"accessControl": map[string]any{"enable": true, "mode": "rejectSelected", "rejectList": []string{"com.manual"}}}}})
	waitDomain(t, app, "manual")
	request(t, app, "add", "profile.put", map[string]any{"metadata": map[string]any{"id": "p"}, "source": "tun: {include-package: [com.profile]}", "select": true})
	waitDomain(t, app, "add")
	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")
	assertMode := func(mode string) {
		t.Helper()
		engine.mu.Lock()
		defer engine.mu.Unlock()
		var plan struct {
			CoreState struct {
				VPN struct {
					Access struct {
						Mode string `json:"mode"`
					} `json:"accessControl"`
				} `json:"vpn-props"`
			} `json:"coreState"`
		}
		if err := json.Unmarshal(engine.payload, &plan); err != nil || plan.CoreState.VPN.Access.Mode != mode {
			t.Fatalf("expected %s access, got %s (%v): %s", mode, plan.CoreState.VPN.Access.Mode, err, engine.payload)
		}
	}
	assertMode("acceptSelected")
	for _, step := range []struct {
		id    string
		patch any
		mode  string
	}{
		{"take", map[string]any{"ownedSettings": []string{"vpn.access-control"}}, "rejectSelected"},
		{"release", map[string]any{"ownedSettings": []string{}}, "acceptSelected"},
		{"take-again", map[string]any{"ownedSettings": []string{"vpn.access-control"}}, "rejectSelected"},
		{"reset", nil, "acceptSelected"},
	} {
		request(t, app, step.id, "settings.patch", map[string]any{"patch": map[string]any{"appSetting": step.patch}})
		receipt := waitDomain(t, app, step.id)
		if receipt.RuntimeOperationID == "" {
			t.Fatalf("%s did not schedule a runtime update", step.id)
		}
		waitRuntime(t, app, receipt.RuntimeOperationID)
		assertMode(step.mode)
	}
	request(t, app, "other", "settings.patch", map[string]any{"patch": map[string]any{"appSetting": map[string]any{"ownedSettings": []string{"app.openLogs"}}}})
	if receipt := waitDomain(t, app, "other"); receipt.RuntimeOperationID != "" {
		t.Fatal("unrelated ownership unnecessarily reapplied runtime")
	}
}

func TestConcurrentSubscriberDoesNotBlockApplicationPublication(t *testing.T) {
	opts := options(t, t.TempDir(), &testEngine{}, make(chan time.Time))
	store, err := backend.NewFileStore(opts.Directory)
	if err != nil {
		t.Fatal(err)
	}
	runtime, err := backend.Open(store, opts.Compiler, opts.Engine, nil, opts.Platform, opts.Nodes)
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close()
	repository, err := profiles.Open(opts.Directory, opts.ValidateSource)
	if err != nil {
		t.Fatal(err)
	}
	// No application workers: exercise publication independently of disk writes
	// and operation scheduling, with a real runtime/catalog snapshot boundary.
	app := &App{runtime: runtime, profiles: repository, subscribers: map[uint64]chan Event{}}
	_, events, detach := app.Subscribe(64)
	stop := make(chan struct{})
	received := make(chan struct{})
	go func() {
		defer close(received)
		for {
			select {
			case <-stop:
				return
			case <-events:
			}
		}
	}()
	done := make(chan struct{})
	go func() {
		defer close(done)
		for range 100000 {
			app.publish()
		}
	}()
	select {
	case <-done:
		close(stop)
		<-received
		detach()
	case <-time.After(15 * time.Second):
		close(stop)
		<-received
		t.Fatal("subscriber blocked application publication")
	}
}

func TestSubscriptionRefreshReportsRuntimeFailureAfterRollback(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte("rules: ['MATCH,REJECT']"))
	}))
	defer server.Close()
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))
	request(t, app, "add", "profile.put", map[string]any{"metadata": map[string]any{"id": "p", "url": server.URL}, "source": "rules: ['MATCH,DIRECT']", "select": true})
	waitDomain(t, app, "add")
	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")
	engine.mu.Lock()
	engine.fail = true
	engine.mu.Unlock()
	request(t, app, "refresh", "subscription.refresh", map[string]any{"profileId": "p"})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	receipt, err := app.Await(ctx, "refresh")
	if err != nil || receipt.Status != "failed" {
		t.Fatalf("failed runtime reported as successful download: %#v %v", receipt, err)
	}
	if snapshot := app.Snapshot().Runtime; snapshot.Observed.State != "running" {
		t.Fatal("rollback lost the running VPN", snapshot)
	}
}
func request(t *testing.T, app *App, id, method string, params any) json.RawMessage {
	t.Helper()
	raw, _ := json.Marshal(params)
	if params == nil {
		raw = nil
	}
	// Match Kotlin/Flutter's literal wire request, independently of Go DTO encoding.
	wire := map[string]any{"apiVersion": 1, "operationId": id, "method": method}
	if params != nil {
		wire["params"] = json.RawMessage(raw)
	}
	encoded, err := json.Marshal(wire)
	if err != nil {
		t.Fatal(err)
	}
	var response struct {
		Result json.RawMessage   `json:"result"`
		Error  *backend.APIError `json:"error"`
	}
	if err := json.Unmarshal(app.Handle(encoded), &response); err != nil {
		t.Fatal(err)
	}
	if response.Error != nil {
		t.Fatalf("%s: %s", method, response.Error.Message)
	}
	return response.Result
}
func waitDomain(t *testing.T, app *App, id string) Receipt {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	receipt, err := app.Await(ctx, id)
	if err != nil || receipt.Status != "succeeded" {
		t.Fatalf("application operation: %#v %v", receipt, err)
	}
	if receipt.RuntimeOperationID != "" {
		if _, err = app.runtime.Await(ctx, receipt.RuntimeOperationID); err != nil {
			t.Fatal(err)
		}
	}
	return receipt
}
func waitRuntime(t *testing.T, app *App, id string) backend.Receipt {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	receipt, err := app.runtime.Await(ctx, id)
	if err != nil || receipt.Status != "succeeded" {
		t.Fatalf("runtime operation: %#v %v", receipt, err)
	}
	return receipt
}
func waitCondition(t *testing.T, condition func() bool) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if condition() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("condition did not become true")
}

func TestDeletingActiveProfileSelectsFirstAndLastDeletionStopsVPN(t *testing.T) {
	app := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
	for _, id := range []string{"one", "two"} {
		request(t, app, "add-"+id, "profile.put", map[string]any{"metadata": map[string]any{"id": id}, "source": "rules: ['MATCH,DIRECT']\n", "select": id == "two"})
		waitDomain(t, app, "add-"+id)
	}
	request(t, app, "connect-deletion", "runtime.start", nil)
	waitRuntime(t, app, "connect-deletion")
	two, _ := app.profiles.Get("two")
	request(t, app, "delete-two", "profile.delete", map[string]any{"profileId": "two", "expectedRevision": two.Revision})
	waitDomain(t, app, "delete-two")
	if !app.isCurrent("one") || !app.Snapshot().Runtime.AppliedRunning {
		t.Fatal("remaining profile was not selected while preserving VPN")
	}
	one, _ := app.profiles.Get("one")
	request(t, app, "delete-last", "profile.delete", map[string]any{"profileId": "one", "expectedRevision": one.Revision})
	waitDomain(t, app, "delete-last")
	if app.Snapshot().Runtime.DesiredRunning || app.Snapshot().Runtime.Observed.State != "stopped" {
		t.Fatal("deleting the last profile left VPN running")
	}
}

func TestResolvedProviderSettingsRemainFallbackWithoutFlutter(t *testing.T) {
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))
	request(t, app, "hinted", "profile.put", map[string]any{"metadata": map[string]any{"id": "hinted", "providerHeaders": map[string]string{"flclashm-globalmode": "false"}}, "source": "mixed-port: 9091\nrules: ['MATCH,DIRECT']\n", "select": true})
	waitDomain(t, app, "hinted")
	waitCondition(t, func() bool {
		var patch map[string]any
		_ = json.Unmarshal(app.Snapshot().Catalog.Settings["patchClashConfig"], &patch)
		return patch["mixed-port"] == float64(9091)
	})
	request(t, app, "global-disabled", "settings.patch", map[string]any{"patch": map[string]any{"patchClashConfig": map[string]any{"mode": "global"}}})
	waitRuntime(t, app, waitDomain(t, app, "global-disabled").RuntimeOperationID)
	app.retainAppliedSettings(context.Background())
	var personal map[string]any
	_ = json.Unmarshal(app.Snapshot().Catalog.Settings["patchClashConfig"], &personal)
	if got := app.Presentation(); personal["mode"] != "global" || got.Mode != "rule" || got.GlobalModeEnabled {
		t.Fatalf("profile restriction must be temporary: personal=%v presentation=%+v", personal, got)
	}
	request(t, app, "plain", "profile.put", map[string]any{"metadata": map[string]any{"id": "plain"}, "source": "rules: ['MATCH,DIRECT']\n", "select": true})
	waitDomain(t, app, "plain")
	view, err := app.RuntimeView()
	if err != nil {
		t.Fatal(err)
	}
	var payload struct {
		Config map[string]any `json:"config"`
	}
	_ = json.Unmarshal(view, &payload)
	if payload.Config["mixed-port"] != float64(0) {
		t.Fatal("unhinted Android profile restored an unauthenticated listener", payload.Config)
	}
	var retained map[string]any
	_ = json.Unmarshal(app.Snapshot().Catalog.Settings["patchClashConfig"], &retained)
	if retained["mixed-port"] != float64(9091) {
		t.Fatal("switching profiles lost the retained port fallback", retained)
	}
	request(t, app, "own-port", "settings.patch", map[string]any{
		"patch": map[string]any{"appSetting": map[string]any{
			"ownedSettings": []string{"clash.mixed-port"},
		}},
	})
	waitDomain(t, app, "own-port")
	view, err = app.RuntimeView()
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(view, &payload); err != nil {
		t.Fatal(err)
	}
	if payload.Config["mixed-port"] != float64(9091) {
		t.Fatal("taking ownership alone did not enable the saved port", payload.Config)
	}
	engine.mu.Lock()
	engine.fail = true
	engine.mu.Unlock()
	release := map[string]any{"patch": map[string]any{"appSetting": map[string]any{"ownedSettings": []string{}}}}
	request(t, app, "release-port", "settings.patch", release)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	receipt, err := app.Await(ctx, "release-port")
	if err != nil || receipt.Status != "succeeded" {
		t.Fatalf("ownership was not stored: %+v, %v", receipt, err)
	}
	if result, err := app.runtime.Await(ctx, receipt.RuntimeOperationID); err == nil || result.Status != "failed" {
		t.Fatalf("expected a runtime apply failure: %+v, %v", result, err)
	}
	request(t, app, "release-port-retry", "settings.patch", release)
	waitDomain(t, app, "release-port-retry")
	view, err = app.RuntimeView()
	if err != nil || json.Unmarshal(view, &payload) != nil || payload.Config["mixed-port"] != float64(0) {
		t.Fatalf("retry did not close the mixed port: %v, %v", payload.Config, err)
	}
}

func TestOwnershipRetrySupersedesPendingPortChange(t *testing.T) {
	entered := make(chan struct{})
	opts := options(t, t.TempDir(), &testEngine{}, make(chan time.Time))
	opts.Compiler.Validate = func(ctx context.Context, config compile.Object) error {
		if fmt.Sprint(config["mixed-port"]) == "17890" {
			close(entered)
			<-ctx.Done()
		}
		return ctx.Err()
	}
	app := openTestApp(t, opts)
	request(t, app, "add", "profile.put", map[string]any{"metadata": map[string]any{"id": "p"}, "source": "rules: ['MATCH,DIRECT']", "select": true})
	waitDomain(t, app, "add")
	request(t, app, "take", "settings.patch", map[string]any{"patch": map[string]any{
		"patchClashConfig": map[string]any{"mixed-port": 17890},
		"appSetting":       map[string]any{"ownedSettings": []string{"clash.mixed-port"}},
	}})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	take, err := app.Await(ctx, "take")
	if err != nil || take.RuntimeOperationID == "" {
		t.Fatalf("taking ownership did not submit a runtime operation: %+v, %v", take, err)
	}
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("pending port compilation never started")
	}

	release := profiles.Object{"appSetting": jsonValue(map[string]any{"ownedSettings": []string{}})}
	// Simulate an operation that persisted the setting before it was interrupted.
	if err := app.patchSettings(ctx, release, 0); err != nil {
		t.Fatal(err)
	}
	request(t, app, "release-retry", "settings.patch", map[string]any{"patch": release})
	retry, err := app.Await(ctx, "release-retry")
	if err != nil || retry.RuntimeOperationID == "" {
		t.Fatalf("retry did not replace pending ownership: %+v, %v", retry, err)
	}
	if _, err = app.AwaitRuntime(ctx, retry.RuntimeOperationID); err != nil {
		t.Fatal(err)
	}
	if obsolete, err := app.AwaitRuntime(ctx, take.RuntimeOperationID); err == nil || obsolete.ErrorCode != backend.ErrorCodeSuperseded {
		t.Fatalf("obsolete operation was not superseded: %+v, %v", obsolete, err)
	}
	view, err := app.RuntimeView()
	var applied struct {
		Config map[string]any `json:"config"`
	}
	if err != nil || json.Unmarshal(view, &applied) != nil || applied.Config["mixed-port"] != float64(0) {
		t.Fatalf("retry did not leave the port closed: %v, %v", applied.Config, err)
	}
}

func TestApplicationProfilesRuntimeAndDetachedUI(t *testing.T) {
	directory := t.TempDir()
	opts := options(t, directory, &testEngine{}, make(chan time.Time))
	app := openTestApp(t, opts)
	request(t, app, "import", "profile.put", map[string]any{"metadata": map[string]any{"id": "one", "label": "First"}, "source": "proxies: []\nrules: ['MATCH,DIRECT']\n", "select": true})
	receipt := waitDomain(t, app, "import")
	if receipt.ProfileID != "one" {
		t.Fatal(receipt)
	}
	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")
	snapshot, events, detach := app.Subscribe(1)
	if !snapshot.Runtime.AppliedRunning {
		t.Fatal(snapshot)
	}
	// A closed subscription may still contain events published before detachment.
	app.publish()
	detach()
	detach() // Detachment is idempotent.
drain:
	for {
		select {
		case _, ok := <-events:
			if !ok {
				break drain
			}
		default:
			t.Fatal("UI event subscription not detached")
		}
	}
	request(t, app, "rename", "profile.put", map[string]any{"metadata": map[string]any{"id": "one", "label": "Renamed"}, "expectedRevision": receipt.Revision})
	waitDomain(t, app, "rename")
	if app.Snapshot().Runtime.Observed.State != "running" {
		t.Fatal("UI detachment interrupted VPN")
	}
	if err := app.Close(); err != nil {
		t.Fatal(err)
	}
	// Supplying different legacy data cannot overwrite a completed migration.
	opts = options(t, directory, &testEngine{}, make(chan time.Time))
	opts.LegacySettings = []byte(`{"profiles":[],"currentProfileId":null}`)
	reopened := openTestApp(t, opts)
	waitCondition(t, func() bool { return reopened.Snapshot().Runtime.Observed.State == "running" })
	record, err := reopened.ProfileSource("one")
	if err != nil || string(record.Metadata["label"]) != `"Renamed"` || !strings.Contains(record.Source, "MATCH,DIRECT") {
		t.Fatal("profile migration/reopen", record, err)
	}
	if result := request(t, reopened, "retry-import", "operation.get", map[string]any{"operationId": "import"}); !strings.Contains(string(result), `"status":"succeeded"`) {
		t.Fatal(string(result))
	}
	request(t, reopened, "stop", "runtime.stop", nil)
	waitRuntime(t, reopened, "stop")
}
func TestHeadlessSubscriptionAndStopDuringResponse(t *testing.T) {
	entered, release := make(chan struct{}), make(chan struct{})
	var requestMu sync.Mutex
	requests := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requestMu.Lock()
		requests++
		number := requests
		requestMu.Unlock()
		if number == 2 {
			close(entered)
			<-release
		}
		_, _ = w.Write([]byte("proxies: []\nrules: ['MATCH,DIRECT']\n# response"))
	}))
	defer server.Close()
	now := time.Date(2026, 10, 18, 12, 0, 0, 0, time.UTC)
	ticks := make(chan time.Time, 1)
	opts := options(t, t.TempDir(), &testEngine{}, ticks)
	opts.HTTPClient = server.Client()
	opts.Now = func() time.Time { return now }
	app := openTestApp(t, opts)
	request(t, app, "download", "profile.import.url", map[string]any{"metadata": map[string]any{"id": "one", "url": server.URL, "autoUpdateDuration": int64(time.Second / time.Microsecond)}, "select": true})
	waitDomain(t, app, "download")
	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")
	_, _, detach := app.Subscribe(1)
	detach()
	priorRevision := app.Snapshot().Catalog.Revision
	ticks <- now.Add(2 * time.Second)
	select {
	case <-entered:
	case <-time.After(5 * time.Second):
		t.Fatal("headless refresh did not run")
	}
	request(t, app, "stop", "runtime.stop", nil)
	waitRuntime(t, app, "stop")
	close(release)
	waitCondition(t, func() bool {
		requestMu.Lock()
		count := requests
		requestMu.Unlock()
		return count == 2 && app.Snapshot().Catalog.Revision > priorRevision && app.Snapshot().Runtime.OperationID == ""
	})
	if snapshot := app.Snapshot(); snapshot.Runtime.DesiredRunning || snapshot.Runtime.AppliedRunning {
		t.Fatal("late subscription response restarted VPN", snapshot.Runtime)
	}
	record, err := app.ProfileSource("one")
	if err != nil || string(record.Metadata["url"]) != `"`+server.URL+`"` {
		t.Fatal("metadata update lost URL", record, err)
	}
}

func TestIdenticalRuntimePlanKeepsStartTimeAndService(t *testing.T) {
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))
	request(t, app, "fixture", "profile.put", map[string]any{"metadata": map[string]any{"id": "one"}, "source": "rules: ['MATCH,DIRECT']", "select": true})
	waitDomain(t, app, "fixture")
	request(t, app, "start-1", "runtime.start", nil)
	waitRuntime(t, app, "start-1")
	first := app.Snapshot().Runtime
	engine.mu.Lock()
	starts := engine.starts
	engine.mu.Unlock()
	request(t, app, "start-2", "runtime.start", nil)
	waitRuntime(t, app, "start-2")
	second := app.Snapshot().Runtime
	engine.mu.Lock()
	after := engine.starts
	engine.mu.Unlock()
	if starts != after || first.StartedAt != second.StartedAt || second.AppliedGeneration <= first.AppliedGeneration {
		t.Fatal("identical plan restarted service", first, second, starts, after)
	}
	encoded, _ := json.Marshal(backend.Request{APIVersion: 1, OperationID: "start-1", Method: "runtime.stop"})
	var response backend.Response
	_ = json.Unmarshal(app.Handle(encoded), &response)
	if response.Error == nil || !app.Snapshot().Runtime.DesiredRunning {
		t.Fatal("operationId reused for a different command", response)
	}
	request(t, app, "restart", "runtime.restart", nil)
	waitRuntime(t, app, "restart")
	engine.mu.Lock()
	after = engine.starts
	engine.mu.Unlock()
	if after != starts+1 {
		t.Fatal("explicit restart optimized away")
	}
}

func TestLegacyActiveMigrationAndExplicitStopUseOneExecutor(t *testing.T) {
	directory := t.TempDir()
	opts := options(t, directory, &testEngine{}, make(chan time.Time))
	opts.LegacyRunning = true
	opts.LegacySettings = []byte(`{"profiles":[{"id":"legacy","url":"","autoUpdateDuration":86400000000}],"currentProfileId":"legacy"}`)
	opts.ReadLegacySource = func(id string) (string, error) { return "proxies: []\nrules: ['MATCH,DIRECT']\n", nil }
	app := openTestApp(t, opts)
	waitCondition(t, func() bool { return app.Snapshot().Runtime.Observed.State == "running" })
	_, input, err := app.runtime.Applied()
	if err != nil || !strings.Contains(string(input), "legacy") {
		t.Fatal("legacy source not compiled", err)
	}
	request(t, app, "user-stop", "runtime.stop", nil)
	waitRuntime(t, app, "user-stop")
	if err = app.Close(); err != nil {
		t.Fatal(err)
	}
	opts.Engine = &testEngine{}
	opts.Platform = &testPlatform{}
	restored := openTestApp(t, opts)
	waitCondition(t, func() bool { return restored.Snapshot().Runtime.Observed.State == "stopped" })
	if restored.Snapshot().Runtime.DesiredRunning {
		t.Fatal("old Kotlin active marker overrode an explicit Go Stop")
	}
}

func TestLegacyResumeWithoutSelectedProfileStaysStopped(t *testing.T) {
	for name, settings := range map[string]string{
		"damaged settings":  `{"profiles":`,
		"no selection":      `{"profiles":[{"id":"one"}]}`,
		"missing selection": `{"profiles":[{"id":"one"}],"currentProfileId":"absent"}`,
		"skipped selection": `{"profiles":[{"id":"../bad"}],"currentProfileId":"../bad"}`,
	} {
		t.Run(name, func(t *testing.T) {
			engine := &testEngine{}
			opts := options(t, t.TempDir(), engine, make(chan time.Time))
			opts.LegacyRunning = true
			opts.LegacySettings = []byte(settings)
			opts.ReadLegacySource = func(string) (string, error) { return "proxies: []\n", nil }
			platform := opts.Platform.(*testPlatform)
			app := openTestApp(t, opts)
			waitCondition(t, func() bool { return app.Snapshot().Runtime.AppliedGeneration > 0 })
			engine.mu.Lock()
			engineStarts := engine.starts
			engine.mu.Unlock()
			platform.mu.Lock()
			platformStarts := platform.starts
			platform.mu.Unlock()
			app.operations.mu.Lock()
			resume := app.operations.document.LegacyResume
			complete := app.operations.document.BootstrapComplete
			app.operations.mu.Unlock()
			if snapshot := app.Snapshot().Runtime; snapshot.DesiredRunning || snapshot.AppliedRunning || engineStarts != 0 || platformStarts != 0 || resume || !complete {
				t.Fatal("legacy resume started a default plan without the selected profile", snapshot, engineStarts, platformStarts, resume, complete)
			}
		})
	}
}

// A first connect durably accepts its running intent before any plan commits.
// After process death, headless boot prepares the profile but never connects.
func TestColdStartWithoutCommittedPlanDoesNotReplayUnconfirmedConnect(t *testing.T) {
	engine := &testEngine{}
	opts := options(t, t.TempDir(), engine, make(chan time.Time))
	opts.LegacySettings = []byte(`{"appSetting":{"testUrl":""},"profiles":[{"id":"one"}],"currentProfileId":"one"}`)
	opts.ReadLegacySource = func(string) (string, error) { return "rules: ['MATCH,DIRECT']", nil }
	store, err := backend.NewFileStore(opts.Directory)
	if err != nil {
		t.Fatal(err)
	}
	if err = store.Save(backend.Document{Version: backend.StorageVersion, Generation: 1, Desired: backend.Desired{Running: true, Input: backend.Input(`{"version":1}`)}}); err != nil {
		t.Fatal(err)
	}
	app := openTestApp(t, opts)
	waitCondition(t, func() bool { return app.Snapshot().Runtime.AppliedGeneration > 0 })
	if s := app.Snapshot().Runtime; s.DesiredRunning || s.AppliedRunning || s.Observed.State != "stopped" {
		t.Fatal("cold start replayed an unconfirmed first connect", s)
	}
	engine.mu.Lock()
	starts := engine.starts
	engine.mu.Unlock()
	if starts != 0 {
		t.Fatal("cold start started the engine", starts)
	}
}

func TestUIDetachIsAnIdempotentApplicationCommand(t *testing.T) {
	app := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
	request(t, app, "fixture", "profile.put", map[string]any{"metadata": map[string]any{"id": "one"}, "source": "rules: ['MATCH,DIRECT']", "select": true})
	waitDomain(t, app, "fixture")
	request(t, app, "attach", "ui.attach", nil)
	waitDomain(t, app, "attach")
	// BackendHost.command sends an empty params object.
	request(t, app, "detach-1", "ui.detach", map[string]any{})
	waitDomain(t, app, "detach-1")
	request(t, app, "detach-2", "ui.detach", nil)
	waitDomain(t, app, "detach-2")
	if s := app.Snapshot().Runtime; s.DesiredRunning || s.AppliedRunning {
		t.Fatal("UI detach changed VPN intent", s)
	}
	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")
	request(t, app, "detach-3", "ui.detach", nil)
	waitDomain(t, app, "detach-3")
	if s := app.Snapshot().Runtime; !s.DesiredRunning || s.Observed.State != "running" {
		t.Fatal("UI detach interrupted a running VPN", s)
	}
}

func TestLongRunningOperationKeepsIdempotencyAfterHistoryEviction(t *testing.T) {
	store, err := openOperations(t.TempDir(), false, "UTC", 0)
	if err != nil {
		t.Fatal(err)
	}
	params := []byte(`{"profileId":"slow"}`)
	long, accepted, err := store.accept(context.Background(), "long", "subscription.refresh", params)
	if err != nil || long == nil {
		t.Fatal(accepted, err)
	}
	for i := range 130 {
		op, _, err := store.accept(context.Background(), fmt.Sprintf("quick-%d", i), "profile.reorder", []byte(`{}`))
		if err != nil || op == nil {
			t.Fatal(err)
		}
		store.finish(op, Receipt{}, nil)
	}
	for _, receipt := range store.document.Receipts {
		if receipt.OperationID == "long" {
			t.Fatal("fixture did not evict the running receipt from history")
		}
	}
	again, retried, err := store.accept(context.Background(), "long", "subscription.refresh", params)
	if err != nil || again != nil || retried.Status != "accepted" || retried.OperationID != accepted.OperationID {
		t.Fatalf("running operation accepted twice: %+v %v", retried, err)
	}
	if _, _, err = store.accept(context.Background(), "long", "subscription.refresh", []byte(`{"profileId":"other"}`)); err == nil {
		t.Fatal("running operationId reused for a different command")
	}
	long.cancel()
	store.finish(long, Receipt{}, context.Canceled)
	final, err := store.get("long")
	if err != nil || final.Status != "cancelled" || final.ErrorCode != backend.ErrorCodeCancelled {
		t.Fatalf("cancelled application receipt: %+v %v", final, err)
	}
}

func TestReconcileProxyPinsKeepsSleepingHeavyAndClearsRunningFailover(t *testing.T) {
	opts := options(t, t.TempDir(), &testEngine{}, make(chan time.Time))
	opts.Compiler.Nodes = &compile.ExternalCompiler{}
	app := openTestApp(t, opts)

	source := "proxies:\n" +
		"  - {name: Olc, type: olcrtc, provider: jitsi, room: room, encryption-key: '" + strings.Repeat("a", 64) + "'}\n" +
		"  - {name: VlessViaOlc, type: socks5, server: 198.51.100.1, port: 443, dialer-proxy: Olc}\n" +
		"proxy-groups:\n" +
		"  - {name: Auto, type: fallback, proxies: [DIRECT, Olc, VlessViaOlc]}\n" +
		"rules: ['MATCH,Auto']\n"
	request(t, app, "add", "profile.put", map[string]any{
		"metadata": map[string]any{
			"id":          "p",
			"selectedMap": map[string]string{"Auto": "VlessViaOlc"},
		},
		"source": source,
		"select": true,
	})
	waitDomain(t, app, "add")
	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")

	// While Olc is sleeping, pin on VlessViaOlc (dialer-proxy: Olc) must be preserved.
	app.reconcileProxyPins(context.Background(), func(context.Context) (map[string]string, error) {
		return map[string]string{"Auto": ""}, nil
	})
	rec, err := app.profiles.Get("p")
	if err != nil {
		t.Fatal(err)
	}
	var sel map[string]string
	_ = json.Unmarshal(rec.Metadata["selectedMap"], &sel)
	if sel["Auto"] != "VlessViaOlc" {
		t.Fatalf("reconcileProxyPins dropped pin while dialer-proxy heavy node was sleeping: %+v", sel)
	}

	// Switch pin to DIRECT (no sleeping external node) -> mihomo clearing fixed removes pin.
	request(t, app, "pin-direct", "profile.put", map[string]any{
		"metadata":         map[string]any{"id": "p", "selectedMap": map[string]string{"Auto": "DIRECT"}},
		"expectedRevision": rec.Revision,
	})
	waitDomain(t, app, "pin-direct")
	app.reconcileProxyPins(context.Background(), func(context.Context) (map[string]string, error) {
		return map[string]string{"Auto": ""}, nil
	})
	rec, _ = app.profiles.Get("p")
	sel = map[string]string{}
	_ = json.Unmarshal(rec.Metadata["selectedMap"], &sel)
	if sel["Auto"] != "" {
		t.Fatalf("reconcileProxyPins did not clear failed-over pin: %+v", sel)
	}
}
