package backend

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"
)

type nodeHost struct {
	mu              sync.Mutex
	processes       map[string]NodeLaunch
	starts          int
	nextPort        int
	probes          int
	lastProbe       NodeProbe
	goodStrategy    string
	network         bool
	graph           RoutingGraph
	proxyProbeOK    map[string]bool
	proxyProbeCalls []GroupProbe
	refreshedGroups [][]string
	pinnedGroups    map[string]string
	chains          [][]string
	caches          map[string]StrategyCache
	clock           time.Time
	blockWake       bool
	wakeEntered     chan struct{}
}

func newNodeHost() *nodeHost {
	return &nodeHost{
		processes:    map[string]NodeLaunch{},
		nextPort:     40000,
		network:      true,
		proxyProbeOK: map[string]bool{},
		pinnedGroups: map[string]string{},
		graph: RoutingGraph{
			Mode:  "rule",
			Roots: []string{"Reserve"},
			Groups: map[string]RoutingGroup{
				"Reserve": {
					Type:    "fallback",
					Members: []string{"DIRECT", "Storm"},
					Now:     "DIRECT",
					TestURL: "https://example.com/check",
					Alive:   map[string]bool{"DIRECT": true, "Storm": false},
				},
			},
			DialerProxies: map[string]string{},
		},
		caches: map[string]StrategyCache{},
		clock:  time.Date(2026, 10, 18, 12, 0, 0, 0, time.UTC),
	}
}

func (h *nodeHost) Prepare(ctx context.Context, _ NodePlan) error { return ctx.Err() }
func (h *nodeHost) Start(ctx context.Context, launch NodeLaunch) error {
	h.mu.Lock()
	block := h.blockWake && (launch.Node.Type == "stormdns" || launch.Node.Type == "naiveproxy")
	entered := h.wakeEntered
	if block {
		h.blockWake = false
	}
	h.mu.Unlock()
	if block {
		close(entered)
		<-ctx.Done()
		return ctx.Err()
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	h.processes[launch.Node.ID] = launch
	h.starts++
	return nil
}
func (h *nodeHost) Stop(ctx context.Context, id string) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	delete(h.processes, id)
	return nil
}
func (h *nodeHost) StopAll(ctx context.Context) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.processes = map[string]NodeLaunch{}
	return nil
}
func (h *nodeHost) Observe(ctx context.Context, id string) (Observation, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	state := "stopped"
	if _, ok := h.processes[id]; ok {
		state = "running"
	}
	return Observation{State: state}, ctx.Err()
}
func (h *nodeHost) Listening(ctx context.Context, node NodePlan) (bool, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	_, ok := h.processes[node.ID]
	return ok, ctx.Err()
}
func (h *nodeHost) AllocatePort(ctx context.Context) (int, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.nextPort++
	return h.nextPort, ctx.Err()
}
func (h *nodeHost) Probe(ctx context.Context, probe NodeProbe) (bool, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.probes++
	h.lastProbe = probe
	for _, launch := range h.processes {
		if launch.Node.Port == probe.Port {
			return launch.Strategy == h.goodStrategy, ctx.Err()
		}
	}
	return false, nil
}
func (h *nodeHost) HasNetwork(ctx context.Context) (bool, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.network, ctx.Err()
}
func (h *nodeHost) RoutingGraph(ctx context.Context) (RoutingGraph, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	out := RoutingGraph{
		Mode:          h.graph.Mode,
		Roots:         append([]string(nil), h.graph.Roots...),
		Groups:        make(map[string]RoutingGroup, len(h.graph.Groups)),
		DialerProxies: make(map[string]string, len(h.graph.DialerProxies)),
	}
	for k, v := range h.graph.DialerProxies {
		out.DialerProxies[k] = v
	}
	for name, g := range h.graph.Groups {
		copyG := g
		copyG.Members = append([]string(nil), g.Members...)
		if g.Alive != nil {
			copyG.Alive = make(map[string]bool, len(g.Alive))
			for k, v := range g.Alive {
				copyG.Alive[k] = v
			}
		}
		out.Groups[name] = copyG
	}
	return out, ctx.Err()
}
func (h *nodeHost) ProbeProxy(ctx context.Context, name string, probe GroupProbe) (bool, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.proxyProbeCalls = append(h.proxyProbeCalls, probe)
	ok, explicit := h.proxyProbeOK[name]
	if !explicit {
		// Default: alive iff process is currently running.
		for _, launch := range h.processes {
			if launch.Node.Name == name {
				ok = true
				break
			}
		}
	}
	for gName, g := range h.graph.Groups {
		if g.Alive != nil {
			if _, exists := g.Alive[name]; exists {
				g.Alive[name] = ok
				h.graph.Groups[gName] = g
			}
		}
	}
	return ok, ctx.Err()
}
func (h *nodeHost) RefreshFallbackGroups(ctx context.Context, groups []string) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.refreshedGroups = append(h.refreshedGroups, append([]string(nil), groups...))
	return ctx.Err()
}
func (h *nodeHost) PinGroup(ctx context.Context, group, target string) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.pinnedGroups[group] = target
	if g, ok := h.graph.Groups[group]; ok {
		g.Fixed = target
		h.graph.Groups[group] = g
	}
	return ctx.Err()
}
func (h *nodeHost) Connections(ctx context.Context) ([][]string, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.chains, ctx.Err()
}
func (h *nodeHost) NetworkScope(ctx context.Context) (string, error) { return "network-a", ctx.Err() }
func (h *nodeHost) Read(ctx context.Context, id, scope string) (StrategyCache, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.caches[id+scope], ctx.Err()
}
func (h *nodeHost) Write(ctx context.Context, id, scope string, value StrategyCache) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	h.caches[id+scope] = value
	return nil
}
func (h *nodeHost) now() time.Time          { h.mu.Lock(); defer h.mu.Unlock(); return h.clock }
func (h *nodeHost) advance(d time.Duration) { h.mu.Lock(); h.clock = h.clock.Add(d); h.mu.Unlock() }

func openNodeHost(t *testing.T, store Store, mechanism *nodeHost) *Backend {
	t.Helper()
	engine := newHost()
	b, err := Open(store, engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", Now: mechanism.now, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = b.Close() })
	return b
}

func lightPlan() NodePlan {
	return NodePlan{ID: "naiveproxy-" + strings.Repeat("a", 32), Name: "Naive", Type: "naiveproxy", Host: "127.0.0.1", Port: 35000}
}

func heavyPlan() NodePlan {
	return NodePlan{ID: "stormdns-" + strings.Repeat("a", 32), Name: "Storm", Type: "stormdns", Host: "127.0.0.1", Port: 36200}
}

func nodeInput(nodes ...NodePlan) string {
	raw, _ := json.Marshal(struct {
		Nodes []NodePlan `json:"nodes"`
	}{nodes})
	return string(raw)
}

func TestUIWarmNodesWithoutVPNAndConnectReusesProcesses(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	b := openNodeHost(t, store, mechanism)
	light := lightPlan()
	heavy := heavyPlan()
	input := nodeInput(light, heavy)
	run(t, b, "configure", "apply", input)
	run(t, b, "ui-warm", "warm", input)
	s := b.Snapshot()
	if s.DesiredRunning || s.AppliedRunning || s.Observed.State != "stopped" {
		t.Fatal("UI preparation changed VPN intent", s)
	}
	// Light node warms up for UI latency checks; heavy node stays sleeping while VPN is off.
	if s.Nodes[0].State != "starting" || !s.Nodes[0].Awake || s.Nodes[1].State != "sleeping" || s.Nodes[1].Awake {
		t.Fatalf("unexpected warm states: %+v", s.Nodes)
	}
	run(t, b, "connect", "connect", input)
	mechanism.mu.Lock()
	starts := mechanism.starts
	mechanism.mu.Unlock()
	if starts != 1 || b.Snapshot().Observed.State != "running" {
		t.Fatal("connect restarted prepared light node", starts, b.Snapshot())
	}
	run(t, b, "stop", "stop", "")
	mechanism.mu.Lock()
	left := len(mechanism.processes)
	mechanism.mu.Unlock()
	if left != 1 || b.Snapshot().DesiredRunning || b.Snapshot().AppliedRunning {
		t.Fatal("Stop lost latency preparation or retained VPN intent")
	}
	run(t, b, "recover-stopped", "recover", "")
	mechanism.mu.Lock()
	left = len(mechanism.processes)
	mechanism.mu.Unlock()
	if left != 0 || b.Snapshot().DesiredRunning {
		t.Fatal("headless recovery replayed UI preparation")
	}
}

func TestUISettingsCompleteMissingNodePreparation(t *testing.T) {
	h := newHost()
	mechanism := newNodeHost()
	b, err := Open(newStore(t), h, liveHostEngine{hostEngine{h}}, nil, hostPlatform{h}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	node := lightPlan()
	payload := map[string]any{"nodes": []NodePlan{node}, "config": map[string]string{"mode": "rule"}, "patch": map[string]string{"mode": "rule"}}
	input, _ := json.Marshal(payload)
	run(t, b, "configure", "apply", string(input))
	if err = b.PrepareForUI(); err != nil {
		t.Fatal(err)
	}
	payload["config"] = map[string]string{"mode": "global"}
	payload["patch"] = map[string]string{"mode": "global"}
	input, _ = json.Marshal(payload)
	run(t, b, "mode", "apply", string(input))
	if s := b.Snapshot(); s.DesiredRunning || s.AppliedRunning || s.Nodes[0].State != "starting" {
		t.Fatal("settings shortcut skipped UI node preparation", s)
	}
}

func TestWarmProcessDeathAndStopFence(t *testing.T) {
	for _, interrupted := range []bool{false, true} {
		t.Run(map[bool]string{false: "dead-process", true: "stop-during-warm"}[interrupted], func(t *testing.T) {
			mechanism := newNodeHost()
			b := openNodeHost(t, newStore(t), mechanism)
			node := lightPlan()
			input := nodeInput(node)
			if interrupted {
				mechanism.blockWake = true
				mechanism.wakeEntered = make(chan struct{})
				if _, err := b.Submit(Request{APIVersion: 1, OperationID: "warm", Method: "warm", Input: Input(input)}); err != nil {
					t.Fatal(err)
				}
				select {
				case <-mechanism.wakeEntered:
				case <-time.After(time.Second):
					t.Fatal("warm did not start external preparation")
				}
				run(t, b, "stop", "stop", "")
				if s := b.Snapshot(); s.DesiredRunning || s.AppliedRunning {
					t.Fatal("late warm enabled runtime", s)
				}
			} else {
				run(t, b, "warm", "warm", input)
				mechanism.mu.Lock()
				delete(mechanism.processes, node.ID)
				mechanism.mu.Unlock()
				run(t, b, "start", "connect", input)
				mechanism.mu.Lock()
				starts := mechanism.starts
				mechanism.mu.Unlock()
				if starts != 2 || b.Snapshot().Observed.State != "running" {
					t.Fatal("dead prepared process was reused", starts)
				}
			}
		})
	}
}

func TestStoppedUICommandsRestoreDeadPreparedNode(t *testing.T) {
	for _, command := range []string{"warm", "selection", "settings"} {
		t.Run(command, func(t *testing.T) {
			h := newHost()
			mechanism := newNodeHost()
			var engine EngineAdapter = selectionHostEngine{hostEngine{h}}
			if command == "settings" {
				engine = liveHostEngine{hostEngine{h}}
			}
			b, err := Open(newStore(t), h, engine, nil, hostPlatform{h}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ManualTicks: true})
			if err != nil {
				t.Fatal(err)
			}
			defer b.Close()
			node := lightPlan()
			payload := map[string]any{"nodes": []NodePlan{node}, "selected-map": map[string]string{"Pick": "DIRECT"}, "config": map[string]string{"mode": "rule"}, "patch": map[string]string{"mode": "rule"}}
			input, _ := json.Marshal(payload)
			run(t, b, "prepare", "warm", string(input))
			mechanism.mu.Lock()
			delete(mechanism.processes, node.ID)
			mechanism.mu.Unlock()
			method := "warm"
			if command == "selection" {
				method = "apply"
				payload["selected-map"] = map[string]string{"Pick": "REJECT"}
			} else if command == "settings" {
				method = "apply"
				payload["config"] = map[string]string{"mode": "global"}
				payload["patch"] = map[string]string{"mode": "global"}
			}
			input, _ = json.Marshal(payload)
			run(t, b, "refresh-ui", method, string(input))
			mechanism.mu.Lock()
			alive, starts := len(mechanism.processes), mechanism.starts
			mechanism.mu.Unlock()
			if alive != 1 || starts != 2 {
				t.Fatalf("command did not restore dead preparation: processes=%d starts=%d", alive, starts)
			}
			if s := b.Snapshot(); s.DesiredRunning || s.AppliedRunning || s.Observed.State != "stopped" || s.Nodes[0].State != "starting" {
				t.Fatal("restoring preparation changed VPN intent or node state", s)
			}
		})
	}
}

func TestDemandDrivenWakeProbeSleepAndRecovery(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	b := openNodeHost(t, store, mechanism)
	node := heavyPlan()
	run(t, b, "configure", "apply", nodeInput(node))
	mechanism.mu.Lock()
	count := len(mechanism.processes)
	mechanism.mu.Unlock()
	if count != 0 {
		t.Fatal("stopped plan preparation executed heavy process")
	}
	run(t, b, "start", "start", "")
	events, detach := b.Subscribe(1)
	defer detach()
	initial := (<-events).Snapshot
	if len(initial.Nodes) != 1 || initial.Nodes[0].Name != node.Name || initial.Nodes[0].ID != node.ID || initial.Nodes[0].State != "sleeping" || initial.Nodes[0].Awake || initial.NodesGeneration != initial.AppliedGeneration {
		t.Fatal("sleeping snapshot lost proxy identity or plan generation", initial)
	}

	// While DIRECT is alive in fallback, Storm stays asleep.
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
		t.Fatal("heavy node woke while primary fallback member was alive", s.Nodes[0])
	}

	// Primary fails -> Storm wakes asynchronously into starting state.
	mechanism.mu.Lock()
	g := mechanism.graph.Groups["Reserve"]
	g.Alive["DIRECT"] = false
	mechanism.graph.Groups["Reserve"] = g
	mechanism.mu.Unlock()
	mechanism.advance(heavyDemandCheckInterval)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "starting" {
		t.Fatalf("expected starting state on wake, got %+v", s.Nodes[0])
	}

	// After poll interval, listener is ready and ProbeProxy passes -> running.
	mechanism.advance(heavyStartPollInterval)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "running" {
		t.Fatalf("expected running after listener+probe, got %+v", s.Nodes[0])
	}
	mechanism.mu.Lock()
	if len(mechanism.proxyProbeCalls) != 1 || mechanism.proxyProbeCalls[0].TestURL != "https://example.com/check" || mechanism.proxyProbeCalls[0].Proxy != "Storm" {
		t.Fatalf("ProbeProxy did not receive group TestURL: %+v", mechanism.proxyProbeCalls)
	}
	mechanism.mu.Unlock()

	doc, err := store.Load()
	if err != nil || !doc.Applied.Nodes[node.ID].Awake {
		t.Fatal("awake state not committed", err)
	}
	last := doc.Receipts[len(doc.Receipts)-1]
	if !strings.HasPrefix(last.OperationID, "node-") || last.Status != "succeeded" {
		t.Fatal("node state and receipt were not committed together", last)
	}

	// Primary recovers, but an active connection holds Storm awake past 10m.
	mechanism.mu.Lock()
	g = mechanism.graph.Groups["Reserve"]
	g.Alive["DIRECT"] = true
	mechanism.graph.Groups["Reserve"] = g
	mechanism.chains = [][]string{{"Reserve", "Storm"}}
	mechanism.mu.Unlock()
	mechanism.advance(heavyIdleTimeout + time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if !b.Snapshot().Nodes[0].Awake {
		t.Fatal("heavy node with active connection was put to sleep")
	}

	// Active connection closes -> idle timer starts, then sleeps after 10m.
	mechanism.mu.Lock()
	mechanism.chains = nil
	mechanism.mu.Unlock()
	mechanism.advance(heavyDemandCheckInterval)
	_ = b.ReconcileNodes(context.Background())
	if !b.Snapshot().Nodes[0].Awake {
		t.Fatal("heavy node slept immediately before idle timeout")
	}
	mechanism.advance(heavyIdleTimeout)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
		t.Fatal("idle heavy node did not sleep after 10m", s.Nodes[0])
	}
}

func TestWakeCommitFailureStopsProcessAndBackoffs(t *testing.T) {
	backing := newStore(t)
	failOn := &failingCommitStore{Store: backing}
	mechanism := newNodeHost()
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Main"},
		Groups: map[string]RoutingGroup{
			"Main": {Type: "selector", Members: []string{"DIRECT", "Storm"}, Now: "Storm"},
		},
	}
	b := openNodeHost(t, failOn, mechanism)
	node := heavyPlan()
	run(t, b, "configure", "apply", nodeInput(node))
	run(t, b, "start", "start", "")
	// First Save writes pending in nodeOperation, second Save is commitNodeState.
	failOn.failSaveAt = 2
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
		t.Fatalf("failed commit left inconsistent state: %+v", s.Nodes[0])
	}
	mechanism.mu.Lock()
	running := len(mechanism.processes)
	mechanism.mu.Unlock()
	if running != 0 {
		t.Fatalf("failed commit leaked %d running processes", running)
	}
}

type failingCommitStore struct {
	Store
	mu         sync.Mutex
	saves      int
	failSaveAt int
}

func (s *failingCommitStore) Save(doc Document) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.failSaveAt > 0 {
		s.saves++
		if s.saves == s.failSaveAt {
			return errors.New("injected save failure")
		}
	}
	return s.Store.Save(doc)
}

func TestNodeWakeCancelledByStop(t *testing.T) {
	mechanism := newNodeHost()
	g := mechanism.graph.Groups["Reserve"]
	g.Alive["DIRECT"] = false
	mechanism.graph.Groups["Reserve"] = g
	b := openNodeHost(t, newStore(t), mechanism)
	node := heavyPlan()
	run(t, b, "configure", "apply", nodeInput(node))
	run(t, b, "start", "start", "")
	mechanism.mu.Lock()
	mechanism.blockWake = true
	mechanism.wakeEntered = make(chan struct{})
	entered := mechanism.wakeEntered
	mechanism.mu.Unlock()
	done := make(chan error, 1)
	go func() { done <- b.ReconcileNodes(context.Background()) }()
	select {
	case <-entered:
	case <-time.After(5 * time.Second):
		t.Fatal("wake not started")
	}
	run(t, b, "stop", "stop", "")
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatal("wake did not observe cancellation", err)
		}
	case <-time.After(time.Second):
		t.Fatal("Stop blocked on wake")
	}
	mechanism.mu.Lock()
	count := len(mechanism.processes)
	mechanism.mu.Unlock()
	if count != 0 || b.Snapshot().DesiredRunning {
		t.Fatal("late wake resurrected stopped runtime")
	}
}

func TestAutoStrategyUsesVerifiedCacheAndFencesProbes(t *testing.T) {
	mechanism := newNodeHost()
	mechanism.goodStrategy = "-d1 -s2"
	b := openNodeHost(t, newStore(t), mechanism)
	options := autoOptions{Mode: "auto", Strategies: []string{"-d1 -s1", "-d1 -s2"}, Fallback: "-d1 -s3"}
	options.Test.URLs = []string{"https://example.com/check"}
	options.Test.SNI = "example.com"
	options.Test.Resolver = "system"
	options.Test.Timeout = 1
	options.Test.Requests = 1
	options.Test.Concurrency = 1
	options.Test.Ratio = 1
	options.Selection.Concurrency = 2
	options.Selection.Foreground = 2
	options.Selection.Background = true
	options.Cache.TTL = 86400
	options.Cache.Recheck = 3600
	options.Cache.Failures = 2
	options.Cache.Retry = 300
	node := NodePlan{ID: "byedpi-" + strings.Repeat("b", 32), Name: "Bye", Type: "byedpi", Host: "127.0.0.1", Port: 35600, Files: map[string]string{}, Metadata: map[string]string{"service-auth-user": "service-user", "service-auth-password": "service-password"}}
	raw, _ := json.Marshal(options)
	node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"] = string(raw)
	run(t, b, "configure", "apply", nodeInput(node))
	run(t, b, "start", "start", "")
	mechanism.mu.Lock()
	launch := mechanism.processes[node.ID]
	cached := mechanism.caches[node.ID+"network-a"]
	probes := mechanism.probes
	lastProbe := mechanism.lastProbe
	count := len(mechanism.processes)
	mechanism.mu.Unlock()
	if launch.Strategy != mechanism.goodStrategy || !cached.Verified || probes == 0 || count != 1 {
		t.Fatal("selection/probe fence", launch.Strategy, cached, probes, count)
	}
	if lastProbe.Username != "service-user" || lastProbe.Password != "service-password" {
		t.Fatal("runtime probe lost service credentials", lastProbe)
	}
	run(t, b, "stop", "stop", "")
	run(t, b, "restart", "start", "")
	mechanism.mu.Lock()
	newProbes := mechanism.probes
	mechanism.mu.Unlock()
	if newProbes != probes {
		t.Fatal("verified fresh cache was ignored")
	}
	if !b.Snapshot().Nodes[0].Verified {
		t.Fatal("verified strategy not projected")
	}
}

func TestInterruptedAutonomousWakeRecoversCommittedSleepingNode(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	g := mechanism.graph.Groups["Reserve"]
	g.Alive["DIRECT"] = false
	mechanism.graph.Groups["Reserve"] = g
	b := openNodeHost(t, store, mechanism)
	node := heavyPlan()
	run(t, b, "configure", "apply", nodeInput(node))
	run(t, b, "start", "start", "")
	mechanism.mu.Lock()
	mechanism.blockWake = true
	mechanism.wakeEntered = make(chan struct{})
	entered := mechanism.wakeEntered
	mechanism.mu.Unlock()
	done := make(chan error, 1)
	go func() { done <- b.ReconcileNodes(context.Background()) }()
	select {
	case <-entered:
	case <-time.After(5 * time.Second):
		t.Fatal("wake not entered")
	}
	doc, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if doc.Pending == nil || doc.Pending.Method != "node.wake" || doc.Pending.NodeID != node.ID {
		t.Fatal("autonomous operation was not journaled", doc.Pending)
	}
	operationID := doc.Pending.OperationID
	copyStore := newStore(t)
	if err = copyStore.Save(doc); err != nil {
		t.Fatal(err)
	}
	run(t, b, "stop", "stop", "")
	<-done
	restored := openNodeHost(t, copyStore, newNodeHost())
	receipt, err := restored.Operation(operationID)
	if err != nil || receipt.Status != "interrupted" {
		t.Fatal("interrupted node receipt", receipt, err)
	}
	run(t, restored, "recover", "recover", "")
	if restored.Snapshot().Nodes[0].Awake {
		t.Fatal("uncommitted wake replayed")
	}
}

func TestSupersededWarmInstallDoesNotLeaveForeignNodes(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	h := newHost()
	b, err := Open(store, h, hostEngine{h}, nil, hostPlatform{h}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", Now: mechanism.now, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = b.Close() })
	nodeA := lightPlan()
	nodeB := lightPlan()
	nodeB.ID = "naiveproxy-" + strings.Repeat("c", 32)
	nodeB.Name = "NaiveB"
	nodeB.Port = 35001
	inputA, inputB := nodeInput(nodeA), nodeInput(nodeB)
	run(t, b, "configure", "apply", inputA)
	run(t, b, "ui-warm", "warm", inputA)
	h.mu.Lock()
	h.block, h.entered, h.release = "engine.apply", make(chan struct{}), make(chan struct{})
	h.mu.Unlock()
	if _, err = b.Submit(Request{APIVersion: 1, OperationID: "switch", Method: "apply", Input: Input(inputB)}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-h.entered:
	case <-time.After(5 * time.Second):
		t.Fatal("install did not reach the engine")
	}
	if _, err = b.Submit(Request{APIVersion: 1, OperationID: "back", Method: "apply", Input: Input(inputA)}); err != nil {
		t.Fatal(err)
	}
	close(h.release)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if receipt, err := b.Await(ctx, "back"); err != nil || receipt.Status != "succeeded" {
		t.Fatalf("return to committed plan: %+v %v", receipt, err)
	}
	mechanism.mu.Lock()
	_, foreign := mechanism.processes[nodeB.ID]
	_, own := mechanism.processes[nodeA.ID]
	mechanism.mu.Unlock()
	if foreign || !own {
		t.Fatalf("prepared processes do not match plan A: foreign=%v own=%v", foreign, own)
	}
	doc, err := store.Load()
	if err != nil || doc.Applied == nil {
		t.Fatal(err)
	}
	if _, ok := doc.Applied.Nodes[nodeA.ID]; !ok || len(doc.Applied.Nodes) != 1 {
		t.Fatalf("committed node states do not derive from plan A: %+v", doc.Applied.Nodes)
	}
	h.mu.Lock()
	resident := string(h.applied)
	h.mu.Unlock()
	if !strings.Contains(resident, nodeA.ID) || strings.Contains(resident, nodeB.ID) {
		t.Fatalf("engine kept the superseded configuration: %s", resident)
	}
	if s := b.Snapshot(); len(s.Nodes) != 1 || s.Nodes[0].ID != nodeA.ID || s.Nodes[0].State != "starting" {
		t.Fatal("node projection does not match plan A", s.Nodes)
	}
}

func TestUIDetachStopsPreparedNodesAndFencesLateWarm(t *testing.T) {
	mechanism := newNodeHost()
	b := openNodeHost(t, newStore(t), mechanism)
	node := lightPlan()
	input := nodeInput(node)
	processes := func() int {
		mechanism.mu.Lock()
		defer mechanism.mu.Unlock()
		return len(mechanism.processes)
	}
	if err := b.PrepareForUI(); err != nil {
		t.Fatal(err)
	}
	run(t, b, "warm", "warm", input)
	if processes() != 1 {
		t.Fatal("UI preparation did not launch node")
	}
	for range 2 {
		if err := b.ReleaseUI(); err != nil {
			t.Fatal(err)
		}
	}
	if s := b.Snapshot(); processes() != 0 || s.DesiredRunning || s.AppliedRunning || s.Nodes[0].State != "stopped" {
		t.Fatal("detach kept latency preparation or changed VPN intent", processes(), s)
	}
	run(t, b, "late-warm", "warm", input)
	if processes() != 0 {
		t.Fatal("late warm recreated UI preparation after detach")
	}
	if err := b.SetUISession(false, 2); err != nil {
		t.Fatal(err)
	}
	if err := b.SetUISession(true, 1); err != nil {
		t.Fatal(err)
	}
	run(t, b, "stale-warm", "warm", input)
	if processes() != 0 {
		t.Fatal("stale attach recreated UI preparation")
	}
	if err := b.SetUISession(true, 3); err != nil {
		t.Fatal(err)
	}
	run(t, b, "connect", "connect", input)
	if err := b.SetUISession(false, 4); err != nil {
		t.Fatal(err)
	}
	if processes() != 1 || b.Snapshot().Observed.State != "running" {
		t.Fatal("detach interrupted a running VPN")
	}
	run(t, b, "stop", "stop", "")
	if processes() != 0 {
		t.Fatal("Stop after detach kept UI-only node processes")
	}
}

type parallelNodeHost struct {
	*nodeHost
	entered chan string
	release chan struct{}
}

func (h *parallelNodeHost) Start(ctx context.Context, launch NodeLaunch) error {
	h.entered <- launch.Node.ID
	select {
	case <-h.release:
		return h.nodeHost.Start(ctx, launch)
	case <-ctx.Done():
		return ctx.Err()
	}
}

func TestIndependentNodesStartConcurrently(t *testing.T) {
	mechanism := &parallelNodeHost{nodeHost: newNodeHost(), entered: make(chan string, 4), release: make(chan struct{})}
	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	first := lightPlan()
	second := first.Clone()
	second.ID = "naiveproxy-" + strings.Repeat("b", 32)
	second.Port++
	second.Name = "Second"
	_, err = b.Submit(Request{APIVersion: 1, OperationID: "connect", Method: "connect", Input: Input(nodeInput(first, second))})
	if err != nil {
		t.Fatal(err)
	}
	for range 2 {
		select {
		case <-mechanism.entered:
		case <-time.After(time.Second):
			close(mechanism.release)
			t.Fatal("one node blocked the other's startup")
		}
	}
	close(mechanism.release)
	if _, err = b.Await(context.Background(), "connect"); err != nil {
		t.Fatal(err)
	}
}

type readinessNodeHost struct {
	*nodeHost
	listenerChecks int
}

func (h *readinessNodeHost) Listening(ctx context.Context, node NodePlan) (bool, error) {
	h.listenerChecks++
	return h.listenerChecks >= 3, ctx.Err()
}

func TestAutonomousWakeWaitsForListenerBeforeProbingProxy(t *testing.T) {
	mechanism := &readinessNodeHost{nodeHost: newNodeHost()}
	g := mechanism.graph.Groups["Reserve"]
	g.Alive["DIRECT"] = false
	mechanism.graph.Groups["Reserve"] = g
	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", Now: mechanism.now, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	node := heavyPlan()
	run(t, b, "connect", "connect", nodeInput(node))
	if err = b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if b.Snapshot().Nodes[0].State != "starting" {
		t.Fatalf("expected starting, got %+v", b.Snapshot().Nodes[0])
	}
	for range 2 {
		mechanism.advance(heavyStartPollInterval)
		if err = b.ReconcileNodes(context.Background()); err != nil {
			t.Fatal(err)
		}
		if len(mechanism.proxyProbeCalls) != 0 || b.Snapshot().Nodes[0].State != "starting" {
			t.Fatalf("probed before listener ready: checks=%d probes=%d state=%s", mechanism.listenerChecks, len(mechanism.proxyProbeCalls), b.Snapshot().Nodes[0].State)
		}
	}
	mechanism.advance(heavyStartPollInterval)
	if err = b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "running" || len(mechanism.proxyProbeCalls) != 1 {
		t.Fatalf("node did not transition to running after listener became ready: %+v probes=%d", s.Nodes[0], len(mechanism.proxyProbeCalls))
	}
}

type recoveringNodeHost struct {
	*nodeHost
	attempts int
}

func (h *recoveringNodeHost) Start(ctx context.Context, launch NodeLaunch) error {
	h.attempts++
	if h.attempts < 3 {
		return errors.New("temporary provider failure")
	}
	return h.nodeHost.Start(ctx, launch)
}

func TestLightNodeFailureDoesNotRollbackAndRetriesPromptly(t *testing.T) {
	mechanism := &recoveringNodeHost{nodeHost: newNodeHost()}
	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", Now: mechanism.now, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	node := lightPlan()
	run(t, b, "connect", "connect", nodeInput(node))
	if s := b.Snapshot(); s.Observed.State != "running" || s.Nodes[0].State != "degraded" {
		t.Fatal("light node rolled back runtime", s)
	}
	mechanism.advance(5 * time.Second)
	if err = b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if mechanism.attempts != 2 {
		t.Fatal("first retry did not run", mechanism.attempts)
	}
	mechanism.advance(time.Second)
	if err = b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); mechanism.attempts != 3 || s.Nodes[0].State != "running" {
		t.Fatal("node waited too long after a temporary failure", s, mechanism.attempts)
	}
}

type failingStrategyCache struct{ *nodeHost }

func (h *failingStrategyCache) Write(context.Context, string, string, StrategyCache) error {
	return errors.New("cache filesystem is read-only")
}

type strategyDiagnosticEngine struct {
	hostEngine
	mu       sync.Mutex
	failures []string
}

func (e *strategyDiagnosticEngine) RuntimeFailure(operation string, _ error) {
	e.mu.Lock()
	defer e.mu.Unlock()
	e.failures = append(e.failures, operation)
}

func TestStrategyCacheFailureDoesNotCancelNodeOrSibling(t *testing.T) {
	mechanism := &failingStrategyCache{newNodeHost()}
	host := newHost()
	engine := &strategyDiagnosticEngine{hostEngine: hostEngine{host}}
	b, err := Open(newStore(t), host, engine, nil, hostPlatform{host}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	options := autoOptions{Mode: "auto", Strategies: []string{"-d1"}, Fallback: "-d2"}
	options.Test.Timeout = 1
	options.Selection.Concurrency = 1
	options.Selection.Background = true
	raw, _ := json.Marshal(options)
	node := NodePlan{ID: "byedpi-" + strings.Repeat("b", 32), Name: "Bye", Type: "byedpi", Host: "127.0.0.1", Port: 35600, Files: map[string]string{}}
	node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"] = string(raw)
	sibling := lightPlan()
	_, err = b.Submit(Request{APIVersion: 1, OperationID: "connect", Method: "connect", Input: Input(nodeInput(node, sibling))})
	if err != nil {
		t.Fatal(err)
	}
	_, err = b.Await(context.Background(), "connect")
	if err != nil || b.Snapshot().Observed.State != "running" {
		t.Fatal("cache failure interrupted runtime", err, b.Snapshot())
	}
	mechanism.mu.Lock()
	launch := mechanism.processes[node.ID]
	count := len(mechanism.processes)
	mechanism.mu.Unlock()
	if launch.Strategy != "-d2" || count != 2 {
		t.Fatal("fallback or sibling was not started", launch.Strategy, count)
	}
	engine.mu.Lock()
	defer engine.mu.Unlock()
	if len(engine.failures) != 1 || engine.failures[0] != "node.strategy.cache" {
		t.Fatal("cache failure lost diagnostics", engine.failures)
	}
}

type delayedListenerHost struct {
	*nodeHost
	ready bool
}

func (h *delayedListenerHost) Listening(ctx context.Context, _ NodePlan) (bool, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.ready, ctx.Err()
}

func TestAsyncNodeReadinessAndEarlyExitAreObservedAfterOneSecond(t *testing.T) {
	for _, exits := range []bool{false, true} {
		t.Run(map[bool]string{false: "listener", true: "exit"}[exits], func(t *testing.T) {
			mechanism := &delayedListenerHost{nodeHost: newNodeHost()}
			host := newHost()
			b, err := Open(newStore(t), host, hostEngine{host}, nil, hostPlatform{host}, NodeOptions{Adapter: mechanism, Inspection: mechanism, Cache: mechanism, Now: mechanism.now, ManualTicks: true})
			if err != nil {
				t.Fatal(err)
			}
			defer b.Close()
			node := lightPlan()
			run(t, b, "connect", "connect", nodeInput(node))
			if b.Snapshot().Nodes[0].State != "starting" {
				t.Fatal("listener readiness was reported before observation", b.Snapshot())
			}
			if exits {
				mechanism.mu.Lock()
				delete(mechanism.processes, node.ID)
				mechanism.ready = true
				mechanism.mu.Unlock()
			}
			mechanism.advance(time.Second)
			if err = b.ReconcileNodes(context.Background()); err != nil {
				t.Fatal(err)
			}
			if exits {
				if mechanism.starts != 2 || b.Snapshot().Nodes[0].State != "running" {
					t.Fatal("exited child was not promptly restarted", mechanism.starts, b.Snapshot())
				}
				return
			}
			if b.Snapshot().Nodes[0].State != "starting" {
				t.Fatal("non-listening child was reported ready", b.Snapshot())
			}
			mechanism.mu.Lock()
			mechanism.ready = true
			mechanism.mu.Unlock()
			mechanism.advance(time.Second)
			if err = b.ReconcileNodes(context.Background()); err != nil {
				t.Fatal(err)
			}
			if b.Snapshot().Nodes[0].State != "running" {
				t.Fatal("ready listener was not observed", b.Snapshot())
			}
		})
	}
}

func TestInspectAndRestartBuiltInNode(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	b := openNodeHost(t, store, mechanism)
	node := NodePlan{
		ID:       "soar-1",
		Type:     "soar",
		Name:     "Soar-RU",
		Host:     "127.0.0.1",
		Port:     18080,
		UDP:      true,
		AlwaysOn: true,
		Metadata: map[string]string{
			"service-auth-user":     "secret-user",
			"service-auth-password": "secret-password",
			"soar-discover":         "true",
			"display-tcp":           "auto",
		},
	}
	run(t, b, "connect", "connect", nodeInput(node))

	details, ok := b.InspectNode("Soar-RU")
	if !ok {
		t.Fatal("InspectNode did not find Soar-RU")
	}
	if details.DisplayType != "Soar" || details.CanReselect || details.Metadata["display-tcp"] != "auto" {
		t.Fatalf("unexpected node details: %+v", details)
	}
	if _, leaked := details.Metadata["service-auth-password"]; leaked {
		t.Fatalf("InspectNode leaked credentials in metadata: %+v", details.Metadata)
	}
	if err := b.ReselectNode(context.Background(), "Soar-RU"); err == nil {
		t.Fatal("node without strategy selection was reselected")
	}

	mechanism.mu.Lock()
	startsBefore := mechanism.starts
	mechanism.mu.Unlock()
	if err := b.RestartNode(context.Background(), "Soar-RU"); err != nil {
		t.Fatalf("RestartNode failed: %v", err)
	}
	mechanism.mu.Lock()
	starts := mechanism.starts
	mechanism.mu.Unlock()
	if starts != startsBefore+1 {
		t.Fatalf("expected restart to start the node once, got %d -> %d", startsBefore, starts)
	}
	doc, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	last := doc.Receipts[len(doc.Receipts)-1]
	if doc.Pending != nil || last.Method != "node.restart" || last.Status != "succeeded" {
		t.Fatalf("restart was not journaled: pending %+v, last receipt %+v", doc.Pending, last)
	}

	run(t, b, "stop", "stop", "")
	if err := b.RestartNode(context.Background(), "Soar-RU"); err == nil {
		t.Fatal("node of a stopped VPN was restarted")
	}
}

func TestReselectNodeSearchesPastVerifiedCache(t *testing.T) {
	mechanism := newNodeHost()
	mechanism.goodStrategy = "-d1 -s2"
	b := openNodeHost(t, newStore(t), mechanism)
	options := autoOptions{Mode: "auto", Strategies: []string{"-d1 -s1", "-d1 -s2"}, Fallback: "-d1 -s3"}
	options.Test.URLs = []string{"https://example.com/check"}
	options.Test.SNI = "example.com"
	options.Test.Resolver = "system"
	options.Test.Timeout = 1
	options.Test.Requests = 1
	options.Test.Concurrency = 1
	options.Test.Ratio = 1
	options.Selection.Concurrency = 2
	options.Selection.Foreground = 2
	options.Selection.Background = true
	options.Cache.TTL = 86400
	options.Cache.Recheck = 3600
	options.Cache.Failures = 2
	options.Cache.Retry = 300
	node := NodePlan{ID: "byedpi-" + strings.Repeat("b", 32), Name: "Bye", Type: "byedpi", Host: "127.0.0.1", Port: 35600, Files: map[string]string{}, Metadata: map[string]string{"service-auth-user": "service-user", "service-auth-password": "service-password"}}
	raw, _ := json.Marshal(options)
	node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"] = string(raw)
	run(t, b, "configure", "apply", nodeInput(node))
	run(t, b, "start", "start", "")
	if details, _ := b.InspectNode("Bye"); details.Strategy != "-d1 -s2" || !details.CanReselect {
		t.Fatalf("unexpected node details before reselection: %+v", details)
	}

	mechanism.mu.Lock()
	mechanism.goodStrategy = "-d1 -s1"
	mechanism.mu.Unlock()
	if err := b.ReselectNode(context.Background(), "Bye"); err != nil {
		t.Fatalf("ReselectNode failed: %v", err)
	}
	if !b.Snapshot().Nodes[0].Pending {
		t.Fatal("reselection was not scheduled for the node loop")
	}
	// The loop probes one batch per pass: the fallback first, then the list.
	for pass := 0; pass < 3 && b.Snapshot().Nodes[0].Pending; pass++ {
		if err := b.ReconcileNodes(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	mechanism.mu.Lock()
	launch := mechanism.processes[node.ID]
	cached := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if launch.Strategy != "-d1 -s1" || cached.Strategy != "-d1 -s1" || !cached.Verified {
		t.Fatal("reselection kept the cached strategy", launch.Strategy, cached)
	}
}
