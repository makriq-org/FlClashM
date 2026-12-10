package backend

import (
	"context"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
	"time"
)

func TestComputeNodeDemandSelectAndHiddenGroups(t *testing.T) {
	graph := RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Main"},
		Groups: map[string]RoutingGroup{
			"Main": {
				Type:    "selector",
				Members: []string{"VLESS", "Whitelist"},
				Now:     "VLESS",
			},
			"Whitelist": {
				Type:    "url-test",
				Members: []string{"Qwdtt", "Olc"},
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"Qwdtt": false, "Olc": false},
			},
		},
	}
	heavy := map[string]HeavyNodeState{
		"Qwdtt": {},
		"Olc":   {},
	}

	// Whitelist url-test is hidden inside an unselected branch of select -> both sleep.
	got := ComputeNodeDemand(graph, nil, heavy, true)
	if len(got) != 0 {
		t.Fatalf("unselected url-test woke heavy nodes: %+v", got)
	}

	// Selecting Whitelist makes all members of url-test demanded with its TestURL.
	g := graph.Groups["Main"]
	g.Now = "Whitelist"
	graph.Groups["Main"] = g
	got = ComputeNodeDemand(graph, nil, heavy, true)
	if !got["Qwdtt"].Needed || !got["Olc"].Needed {
		t.Fatalf("selected url-test did not demand all members: %+v", got)
	}
	wantQwdttProbe := []GroupProbe{{Proxy: "Qwdtt", TestURL: "https://example.com/204"}}
	if !reflect.DeepEqual(got["Qwdtt"].Probes, wantQwdttProbe) {
		t.Fatalf("wrong probe for Qwdtt: %+v", got["Qwdtt"].Probes)
	}
}

func TestComputeNodeDemandFallbackCascadeAndFixed(t *testing.T) {
	makeGraph := func(vlessAlive, qwdttAlive, olcAlive bool, fixed string) RoutingGraph {
		return RoutingGraph{
			Mode:  "rule",
			Roots: []string{"Auto"},
			Groups: map[string]RoutingGroup{
				"Auto": {
					Type:           "fallback",
					Members:        []string{"VLESS", "Qwdtt", "Olc"},
					Fixed:          fixed,
					TestURL:        "https://cp.cloudflare.com/generate_204",
					ExpectedStatus: "204",
					Alive:          map[string]bool{"VLESS": vlessAlive, "Qwdtt": qwdttAlive, "Olc": olcAlive},
				},
			},
		}
	}

	// 1. Primary VLESS alive -> both heavy backups sleep.
	heavy := map[string]HeavyNodeState{"Qwdtt": {}, "Olc": {}}
	if got := ComputeNodeDemand(makeGraph(true, false, false, ""), nil, heavy, true); len(got) != 0 {
		t.Fatalf("backups demanded while VLESS alive: %+v", got)
	}

	// 2. VLESS dies -> ONLY Qwdtt wakes (sequential cascade, Olc stays asleep).
	got := ComputeNodeDemand(makeGraph(false, false, false, ""), nil, heavy, true)
	if !got["Qwdtt"].Needed || got["Olc"].Needed {
		t.Fatalf("expected only Qwdtt in cascade, got %+v", got)
	}
	if len(got["Qwdtt"].Probes) != 1 || got["Qwdtt"].Probes[0].TestURL != "https://cp.cloudflare.com/generate_204" || got["Qwdtt"].Probes[0].ExpectedStatus != "204" {
		t.Fatalf("unexpected fallback probe: %+v", got["Qwdtt"].Probes)
	}

	// 3. While Qwdtt is starting, Olc still sleeps.
	heavy["Qwdtt"] = HeavyNodeState{Awake: true, Starting: true}
	got = ComputeNodeDemand(makeGraph(false, false, false, ""), nil, heavy, true)
	if !got["Qwdtt"].Needed || got["Olc"].Needed {
		t.Fatalf("Olc woke while Qwdtt was still starting: %+v", got)
	}

	// 4. Qwdtt failed and entered backoff -> cascade moves to Olc.
	heavy["Qwdtt"] = HeavyNodeState{InBackoff: true}
	got = ComputeNodeDemand(makeGraph(false, false, false, ""), nil, heavy, true)
	if got["Qwdtt"].Needed || !got["Olc"].Needed {
		t.Fatalf("cascade did not move to Olc when Qwdtt in backoff: %+v", got)
	}

	// 5. Qwdtt running and alive -> stays demanded, Olc sleeps.
	heavy["Qwdtt"] = HeavyNodeState{Awake: true, Running: true}
	got = ComputeNodeDemand(makeGraph(false, true, false, ""), nil, heavy, true)
	if !got["Qwdtt"].Needed || got["Olc"].Needed {
		t.Fatalf("running Qwdtt was not kept demanded: %+v", got)
	}

	// 6. User pins Olc via selected-map even while VLESS is alive -> Olc wakes with pin.
	heavy = map[string]HeavyNodeState{"Qwdtt": {}, "Olc": {}}
	got = ComputeNodeDemand(makeGraph(true, false, false, ""), map[string]string{"Auto": "Olc"}, heavy, false)
	if !got["Olc"].Needed || !got["Olc"].Explicit || got["Olc"].Pins["Auto"] != "Olc" || got["Qwdtt"].Needed {
		t.Fatalf("user-pinned fallback member did not demand Olc: %+v", got)
	}
}

func TestComputeNodeDemandNestedGroupsDialerAndModes(t *testing.T) {
	t.Run("nested url-test inside fallback", func(t *testing.T) {
		graph := RoutingGraph{
			Mode:  "rule",
			Roots: []string{"Outer"},
			Groups: map[string]RoutingGroup{
				"Outer": {
					Type:    "fallback",
					Members: []string{"VLESS-Pool", "Qwdtt"},
					TestURL: "https://outer.example/204",
					Alive:   map[string]bool{"VLESS-Pool": false, "Qwdtt": false},
				},
				"VLESS-Pool": {
					Type:    "url-test",
					Members: []string{"VLESS-1", "VLESS-2"},
					TestURL: "https://inner.example/204",
					Alive:   map[string]bool{"VLESS-1": false, "VLESS-2": false},
				},
			},
		}
		heavy := map[string]HeavyNodeState{"Qwdtt": {}}
		// All members of VLESS-Pool are dead -> Outer falls through to Qwdtt.
		got := ComputeNodeDemand(graph, nil, heavy, true)
		if !got["Qwdtt"].Needed {
			t.Fatalf("Outer did not fall back to Qwdtt when VLESS-Pool died: %+v", got)
		}
		// When VLESS-Pool is alive -> Qwdtt sleeps.
		g := graph.Groups["Outer"]
		g.Alive["VLESS-Pool"] = true
		graph.Groups["Outer"] = g
		inner := graph.Groups["VLESS-Pool"]
		inner.Alive["VLESS-1"] = true
		graph.Groups["VLESS-Pool"] = inner
		if got := ComputeNodeDemand(graph, nil, heavy, true); len(got) != 0 {
			t.Fatalf("Qwdtt woke while nested VLESS-Pool was alive: %+v", got)
		}
	})

	t.Run("dialer-proxy chain", func(t *testing.T) {
		graph := RoutingGraph{
			Mode:  "rule",
			Roots: []string{"Main"},
			Groups: map[string]RoutingGroup{
				"Main": {Type: "selector", Members: []string{"DirectVLESS", "ChainedVLESS"}, Now: "ChainedVLESS"},
			},
			DialerProxies: map[string]string{"ChainedVLESS": "Qwdtt"},
		}
		heavy := map[string]HeavyNodeState{"Qwdtt": {}}
		got := ComputeNodeDemand(graph, nil, heavy, true)
		if !got["Qwdtt"].Needed || !got["Qwdtt"].Explicit {
			t.Fatalf("dialer-proxy heavy node was not demanded: %+v", got)
		}
	})

	t.Run("global direct and standalone rule", func(t *testing.T) {
		graph := RoutingGraph{
			Mode:  "direct",
			Roots: []string{"Qwdtt"},
			Groups: map[string]RoutingGroup{
				"GLOBAL": {Type: "selector", Members: []string{"DIRECT", "Qwdtt"}, Now: "Qwdtt"},
			},
		}
		heavy := map[string]HeavyNodeState{"Qwdtt": {}}
		if got := ComputeNodeDemand(graph, nil, heavy, true); len(got) != 0 {
			t.Fatalf("direct mode demanded heavy nodes: %+v", got)
		}
		graph.Mode = "global"
		if got := ComputeNodeDemand(graph, nil, heavy, true); !got["Qwdtt"].Needed {
			t.Fatalf("global mode did not follow GLOBAL selector: %+v", got)
		}
		graph.Mode = "rule"
		if got := ComputeNodeDemand(graph, nil, heavy, true); !got["Qwdtt"].Needed {
			t.Fatalf("standalone MATCH rule did not demand Qwdtt: %+v", got)
		}
	})

	t.Run("load-balance demands all members when reachable", func(t *testing.T) {
		graph := RoutingGraph{
			Mode:  "rule",
			Roots: []string{"LB"},
			Groups: map[string]RoutingGroup{
				"LB": {
					Type:    "load-balance",
					Members: []string{"Qwdtt", "Olc"},
					TestURL: "https://lb.example/204",
					Alive:   map[string]bool{"Qwdtt": false, "Olc": false},
				},
			},
		}
		heavy := map[string]HeavyNodeState{"Qwdtt": {}, "Olc": {}}
		got := ComputeNodeDemand(graph, nil, heavy, true)
		if !got["Qwdtt"].Needed || !got["Olc"].Needed {
			t.Fatalf("load-balance did not demand all members: %+v", got)
		}
	})
}

func TestFallbackCascadeBackoffAndNetworkRefresh(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	qwdtt := NodePlan{ID: "qwdtt-" + strings.Repeat("1", 32), Name: "Qwdtt", Type: "qwdtt", Host: "127.0.0.1", Port: 36500}
	olcrtc := NodePlan{ID: "olcrtc-" + strings.Repeat("2", 32), Name: "Olc", Type: "olcrtc", Host: "127.0.0.1", Port: 35900}
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Auto"},
		Groups: map[string]RoutingGroup{
			"Auto": {
				Type:    "fallback",
				Members: []string{"VLESS", "Qwdtt", "Olc"},
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"VLESS": false, "Qwdtt": false, "Olc": false},
			},
		},
	}
	// Make Qwdtt probe fail so it times out and cascades to Olc.
	mechanism.proxyProbeOK["Qwdtt"] = false
	mechanism.proxyProbeOK["Olc"] = true

	engine := newHost()
	platformEffects := &testDemandPlatformEngine{hostEngine: hostEngine{engine}}
	b, err := Open(store, engine, platformEffects, nil, hostPlatform{engine}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	run(t, b, "connect", "connect", nodeInput(qwdtt, olcrtc))

	// Tick 1: only Qwdtt starts; Olc stays asleep.
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	s := b.Snapshot()
	if s.Nodes[0].State != "starting" || s.Nodes[1].State != "sleeping" {
		t.Fatalf("expected Qwdtt starting and Olc sleeping, got %+v", s.Nodes)
	}

	// Advance past Qwdtt startup timeout (2m) with failing probe -> Qwdtt sleeps+backoffs and Olc wakes!
	mechanism.advance(2*time.Minute + time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	s = b.Snapshot()
	if s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" || s.Nodes[1].State != "starting" {
		t.Fatalf("expected cascade from failed Qwdtt to Olc, got %+v", s.Nodes)
	}

	// Olc listener ready + probe OK -> Olc running.
	mechanism.advance(heavyStartPollInterval)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); s.Nodes[1].State != "running" {
		t.Fatalf("expected Olc running, got %+v", s.Nodes)
	}

	// Network change event resets heavy backoff and triggers RefreshFallbackGroups.
	if err := b.coordinator.platformCommand(context.Background(), EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 1, Kind: "network", Scope: "wifi", Available: true, Validated: true}),
	}); err != nil {
		t.Fatal(err)
	}
	if err := b.coordinator.platformCommand(context.Background(), EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 2, Kind: "network", Scope: "lte", Available: true, Validated: true}),
	}); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	refreshed := mechanism.refreshedGroups
	mechanism.mu.Unlock()
	if len(refreshed) != 1 || !reflect.DeepEqual(refreshed[0], []string{"Auto"}) {
		t.Fatalf("expected RefreshFallbackGroups([Auto]) on network change, got %+v", refreshed)
	}
	if !b.coordinator.nodes[qwdtt.ID].retryUntil.IsZero() {
		t.Fatal("network change did not reset Qwdtt wake backoff")
	}

	// Stopping VPN while UI is warm stops heavy nodes immediately.
	if err := b.PrepareForUI(); err != nil {
		t.Fatal(err)
	}
	run(t, b, "stop", "stop", "")
	if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[1].Awake || s.Nodes[1].State != "sleeping" {
		t.Fatalf("stop did not put heavy nodes to sleep: %+v", s.Nodes)
	}
}

func TestPinnedFallbackHeavyNodeRestoresPinOnWake(t *testing.T) {
	store := newStore(t)
	mechanism := newNodeHost()
	olcrtc := NodePlan{ID: "olcrtc-" + strings.Repeat("3", 32), Name: "Olc", Type: "olcrtc", Host: "127.0.0.1", Port: 35900}
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Auto"},
		Groups: map[string]RoutingGroup{
			"Auto": {
				Type:    "fallback",
				Members: []string{"VLESS", "Olc"},
				Fixed:   "", // Simulates mihomo clearing Fixed while sleeping.
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"VLESS": true, "Olc": false},
			},
		},
	}
	engine := newHost()
	b, err := Open(store, engine, selectionHostEngine{hostEngine{engine}}, nil, hostPlatform{engine}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	payload := map[string]any{"nodes": []NodePlan{olcrtc}, "selected-map": map[string]string{}}
	raw, _ := json.Marshal(payload)
	run(t, b, "connect", "connect", string(raw))
	_ = b.ReconcileNodes(context.Background())
	if b.Snapshot().Nodes[0].Awake {
		t.Fatal("Olc woke while VLESS alive and not pinned")
	}

	// User pins Olc via selected-map -> wakes and restores PinGroup("Auto", "Olc").
	payload["selected-map"] = map[string]string{"Auto": "Olc"}
	raw, _ = json.Marshal(payload)
	run(t, b, "pin", "apply", string(raw))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.advance(heavyStartPollInterval)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	if s := b.Snapshot(); s.Nodes[0].State != "running" {
		t.Fatalf("pinned Olc did not reach running: %+v", s.Nodes[0])
	}
	mechanism.mu.Lock()
	pinned := mechanism.pinnedGroups["Auto"]
	mechanism.mu.Unlock()
	if pinned != "Olc" {
		t.Fatalf("expected PinGroup(Auto, Olc), got %q", pinned)
	}
}

func TestStartingHeavyNodeStopsImmediatelyWhenNoLongerDemanded(t *testing.T) {
	mechanism := newNodeHost()
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Main"},
		Groups: map[string]RoutingGroup{
			"Main": {Type: "selector", Members: []string{"VLESS", "Storm"}, Now: "Storm"},
		},
	}
	delayed := &delayedListenerHost{nodeHost: mechanism, ready: false}
	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{
		Adapter: delayed, Inspection: delayed, Cache: delayed, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	run(t, b, "connect", "connect", nodeInput(heavyPlan()))
	_ = b.ReconcileNodes(context.Background())
	if b.Snapshot().Nodes[0].State != "starting" {
		t.Fatalf("expected starting, got %+v", b.Snapshot().Nodes[0])
	}

	// User switches back to VLESS before Storm even finished starting -> stops right away.
	mechanism.mu.Lock()
	g := mechanism.graph.Groups["Main"]
	g.Now = "VLESS"
	mechanism.graph.Groups["Main"] = g
	mechanism.mu.Unlock()
	mechanism.advance(heavyDemandCheckInterval)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
		t.Fatalf("starting node did not cancel immediately when unselected: %+v", s.Nodes[0])
	}
}

func TestAlwaysOnHeavyNodeStaysActiveAndBypassesDemandLifecycle(t *testing.T) {
	qwdttAlways := NodePlan{ID: "qwdtt-1", Type: "qwdtt", Name: "QwdttAlways", Host: "127.0.0.1", Port: 36500, AlwaysOn: true}
	olcDemand := NodePlan{ID: "olcrtc-1", Type: "olcrtc", Name: "OlcDemand", Host: "127.0.0.1", Port: 35900}

	mechanism := newNodeHost()
	mechanism.proxyProbeOK["OlcDemand"] = true
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"FB"},
		Groups: map[string]RoutingGroup{
			"FB": {
				Type:    "fallback",
				Members: []string{"QwdttAlways", "OlcDemand"},
				Now:     "QwdttAlways",
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"QwdttAlways": true, "OlcDemand": false},
			},
		},
	}

	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	// Connect: QwdttAlways starts immediately even before demand reconciliation; OlcDemand stays sleeping.
	run(t, b, "connect", "connect", nodeInput(qwdttAlways, olcDemand))
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "starting" || s.Nodes[1].Awake || s.Nodes[1].State != "sleeping" {
		t.Fatalf("unexpected initial states: %+v", s.Nodes)
	}
	mechanism.advance(time.Second)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "running" || s.Nodes[1].Awake || s.Nodes[1].State != "sleeping" {
		t.Fatalf("expected QwdttAlways running and OlcDemand sleeping, got %+v", s.Nodes)
	}

	// Switch mode to direct (nothing demanded) and idle past heavyIdleTimeout:
	// QwdttAlways must remain awake and running, never sleeping.
	mechanism.mu.Lock()
	mechanism.graph.Mode = "direct"
	mechanism.mu.Unlock()
	mechanism.advance(heavyIdleTimeout + time.Minute)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "running" {
		t.Fatalf("always-on heavy node slept when idle/unselected: %+v", s.Nodes[0])
	}

	// Back to rule mode and QwdttAlways fails mihomo's health check -> OlcDemand wakes up as fallback,
	// while QwdttAlways stays awake (managed like an ordinary always-on node).
	mechanism.mu.Lock()
	mechanism.graph.Mode = "rule"
	fb := mechanism.graph.Groups["FB"]
	fb.Alive["QwdttAlways"] = false
	mechanism.graph.Groups["FB"] = fb
	mechanism.mu.Unlock()
	mechanism.advance(heavyDemandCheckInterval)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); !s.Nodes[0].Awake || !s.Nodes[1].Awake || s.Nodes[1].State != "starting" {
		t.Fatalf("expected QwdttAlways awake and OlcDemand waking, got %+v", s.Nodes)
	}

	// If QwdttAlways's process crashes, observeNode restarts it asynchronously (state -> starting, not sleeping).
	mechanism.mu.Lock()
	delete(mechanism.processes, qwdttAlways.ID)
	mechanism.mu.Unlock()
	mechanism.advance(30 * time.Second)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); !s.Nodes[0].Awake || s.Nodes[0].State != "starting" {
		t.Fatalf("expected crashed always-on heavy node to restart asynchronously, got %+v", s.Nodes[0])
	}
}

func TestPinnedFallbackHeavyNodeDoesNotLoopAfterFailover(t *testing.T) {
	t.Run("running pinned node fails over and stays asleep after idle", func(t *testing.T) {
		mechanism := newNodeHost()
		olcrtc := NodePlan{ID: "olcrtc-" + strings.Repeat("4", 32), Name: "Olc", Type: "olcrtc", Host: "127.0.0.1", Port: 35900}
		mechanism.graph = RoutingGraph{
			Mode:  "rule",
			Roots: []string{"Auto"},
			Groups: map[string]RoutingGroup{
				"Auto": {
					Type:    "fallback",
					Members: []string{"VLESS", "Olc"},
					Fixed:   "",
					TestURL: "https://example.com/204",
					Alive:   map[string]bool{"VLESS": true, "Olc": false},
				},
			},
		}
		engine := newHost()
		b, err := Open(newStore(t), engine, selectionHostEngine{hostEngine{engine}}, nil, hostPlatform{engine}, NodeOptions{
			Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
			Now: mechanism.now, ManualTicks: true,
		})
		if err != nil {
			t.Fatal(err)
		}
		defer b.Close()

		payload := map[string]any{"nodes": []NodePlan{olcrtc}, "selected-map": map[string]string{"Auto": "Olc"}}
		raw, _ := json.Marshal(payload)
		run(t, b, "connect", "connect", string(raw))
		_ = b.ReconcileNodes(context.Background())
		mechanism.advance(heavyStartPollInterval)
		_ = b.ReconcileNodes(context.Background())
		if s := b.Snapshot(); s.Nodes[0].State != "running" {
			t.Fatalf("expected Olc running, got %+v", s.Nodes[0])
		}

		// Simulate mihomo marking running Olc dead and clearing Fixed to fail over to VLESS.
		mechanism.mu.Lock()
		g := mechanism.graph.Groups["Auto"]
		g.Fixed = ""
		g.Alive["Olc"] = false
		mechanism.graph.Groups["Auto"] = g
		delete(mechanism.pinnedGroups, "Auto")
		mechanism.mu.Unlock()

		// First demand check prunes stale pin and starts idle timer; after idle timeout Olc sleeps.
		mechanism.advance(heavyDemandCheckInterval)
		_ = b.ReconcileNodes(context.Background())
		mechanism.advance(heavyIdleTimeout + heavyDemandCheckInterval)
		_ = b.ReconcileNodes(context.Background())
		if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
			t.Fatalf("expected failed-over Olc to sleep, got %+v", s.Nodes[0])
		}
		// Next tick must NOT re-wake Olc or re-pin it.
		mechanism.advance(heavyDemandCheckInterval)
		_ = b.ReconcileNodes(context.Background())
		if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
			t.Fatalf("failed-over pinned Olc entered wake loop: %+v", s.Nodes[0])
		}
		mechanism.mu.Lock()
		repinned := mechanism.pinnedGroups["Auto"]
		mechanism.mu.Unlock()
		if repinned != "" {
			t.Fatalf("failed-over Olc was re-pinned: %q", repinned)
		}
	})

	t.Run("pinned node whose wake probe fails does not force pin dead node", func(t *testing.T) {
		mechanism := newNodeHost()
		olcrtc := NodePlan{ID: "olcrtc-" + strings.Repeat("5", 32), Name: "Olc", Type: "olcrtc", Host: "127.0.0.1", Port: 35900}
		mechanism.proxyProbeOK["Olc"] = false
		mechanism.graph = RoutingGraph{
			Mode:  "rule",
			Roots: []string{"Auto"},
			Groups: map[string]RoutingGroup{
				"Auto": {
					Type:    "fallback",
					Members: []string{"VLESS", "Olc"},
					TestURL: "https://example.com/204",
					Alive:   map[string]bool{"VLESS": true, "Olc": false},
				},
			},
		}
		engine := newHost()
		b, err := Open(newStore(t), engine, selectionHostEngine{hostEngine{engine}}, nil, hostPlatform{engine}, NodeOptions{
			Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
			Now: mechanism.now, ManualTicks: true,
		})
		if err != nil {
			t.Fatal(err)
		}
		defer b.Close()

		payload := map[string]any{"nodes": []NodePlan{olcrtc}, "selected-map": map[string]string{"Auto": "Olc"}}
		raw, _ := json.Marshal(payload)
		run(t, b, "connect", "connect", string(raw))
		_ = b.ReconcileNodes(context.Background())
		mechanism.advance(31 * time.Second)
		_ = b.ReconcileNodes(context.Background())
		if s := b.Snapshot(); s.Nodes[0].Awake || s.Nodes[0].State != "sleeping" {
			t.Fatalf("failed pinned wake stayed awake: %+v", s.Nodes[0])
		}
		mechanism.mu.Lock()
		pinned := mechanism.pinnedGroups["Auto"]
		mechanism.mu.Unlock()
		if pinned != "" {
			t.Fatalf("dead pinned node was pinned into mihomo: %q", pinned)
		}
	})
}

func TestAlwaysOnHeavyNodeBackoffAndProbeOnReady(t *testing.T) {
	olcAlways := NodePlan{ID: "olcrtc-" + strings.Repeat("6", 32), Name: "OlcAlways", Type: "olcrtc", Host: "127.0.0.1", Port: 35900, AlwaysOn: true}
	mechanism := newNodeHost()
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"FB"},
		Groups: map[string]RoutingGroup{
			"FB": {
				Type:    "fallback",
				Members: []string{"OlcAlways", "VLESS"},
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"OlcAlways": false, "VLESS": true},
			},
		},
	}
	delayed := &delayedListenerHost{nodeHost: mechanism, ready: false}
	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{
		Adapter: delayed, Inspection: delayed, Cache: delayed, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	run(t, b, "connect", "connect", nodeInput(olcAlways))
	// Ready listener transitions to running and probes FB's TestURL so mihomo marks it alive.
	delayed.mu.Lock()
	delayed.ready = true
	delayed.mu.Unlock()
	mechanism.advance(time.Second)
	_ = b.ReconcileNodes(context.Background())
	if s := b.Snapshot(); s.Nodes[0].State != "running" {
		t.Fatalf("expected running, got %+v", s.Nodes[0])
	}
	mechanism.mu.Lock()
	alive := mechanism.graph.Groups["FB"].Alive["OlcAlways"]
	mechanism.mu.Unlock()
	if !alive {
		t.Fatal("always-on heavy node readiness did not probe fallback group")
	}

	// Repeated crashes while starting must back off instead of restarting every second.
	delayed.mu.Lock()
	delayed.ready = false
	delete(mechanism.processes, olcAlways.ID)
	mechanism.mu.Unlock()
	mechanism.advance(30 * time.Second)
	_ = b.ReconcileNodes(context.Background()) // First crash from running -> immediate async restart (starts=2)
	if mechanism.starts != 2 || b.Snapshot().Nodes[0].State != "starting" {
		t.Fatalf("expected immediate first restart, starts=%d state=%+v", mechanism.starts, b.Snapshot().Nodes[0])
	}
	// Crash again before opening listener -> must enter degraded + 15s backoff (NOT restart immediately).
	mechanism.mu.Lock()
	delete(mechanism.processes, olcAlways.ID)
	mechanism.mu.Unlock()
	mechanism.advance(time.Second)
	_ = b.ReconcileNodes(context.Background())
	if mechanism.starts != 2 || b.Snapshot().Nodes[0].State != "degraded" {
		t.Fatalf("crashing always-on heavy node spun without backoff: starts=%d state=%+v", mechanism.starts, b.Snapshot().Nodes[0])
	}
	// 5s later still in 15s backoff -> no restart yet.
	mechanism.advance(5 * time.Second)
	_ = b.ReconcileNodes(context.Background())
	if mechanism.starts != 2 {
		t.Fatalf("restarted during backoff: starts=%d", mechanism.starts)
	}
	// After 15s backoff expires -> retries once.
	mechanism.advance(10 * time.Second)
	_ = b.ReconcileNodes(context.Background())
	if mechanism.starts != 3 || b.Snapshot().Nodes[0].State != "starting" {
		t.Fatalf("did not retry after backoff: starts=%d state=%+v", mechanism.starts, b.Snapshot().Nodes[0])
	}
}

func TestNestedFallbackProbesRunBottomUp(t *testing.T) {
	olc := NodePlan{ID: "olcrtc-" + strings.Repeat("7", 32), Name: "Olc", Type: "olcrtc", Host: "127.0.0.1", Port: 35900}
	mechanism := newNodeHost()
	mechanism.proxyProbeOK["Olc"] = true
	mechanism.proxyProbeOK["Inner"] = true
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Outer"},
		Groups: map[string]RoutingGroup{
			"Outer": {
				Type:    "fallback",
				Members: []string{"Inner", "Backup"},
				TestURL: "https://outer.example/204",
				Alive:   map[string]bool{"Inner": false, "Backup": true},
			},
			"Inner": {
				Type:    "fallback",
				Members: []string{"Olc"},
				TestURL: "https://inner.example/204",
				Alive:   map[string]bool{"Olc": false},
			},
		},
	}
	engine := newHost()
	b, err := Open(newStore(t), engine, hostEngine{engine}, nil, hostPlatform{engine}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	run(t, b, "connect", "connect", nodeInput(olc))
	_ = b.ReconcileNodes(context.Background())
	mechanism.advance(heavyStartPollInterval)
	_ = b.ReconcileNodes(context.Background())

	mechanism.mu.Lock()
	calls := append([]GroupProbe(nil), mechanism.proxyProbeCalls...)
	mechanism.mu.Unlock()
	if len(calls) != 2 || calls[0].Proxy != "Olc" || calls[1].Proxy != "Inner" {
		t.Fatalf("nested probes did not run leaf-first: %+v", calls)
	}
}

func TestNetworkAvailabilityRecoveryResetsBackoffAndRefreshesFallback(t *testing.T) {
	qwdtt := NodePlan{ID: "qwdtt-" + strings.Repeat("8", 32), Name: "Qwdtt", Type: "qwdtt", Host: "127.0.0.1", Port: 36500}
	mechanism := newNodeHost()
	mechanism.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Auto"},
		Groups: map[string]RoutingGroup{
			"Auto": {
				Type:    "fallback",
				Members: []string{"VLESS", "Qwdtt"},
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"VLESS": true, "Qwdtt": false},
			},
		},
	}
	engine := newHost()
	platformEffects := &testDemandPlatformEngine{hostEngine: hostEngine{engine}}
	b, err := Open(newStore(t), engine, platformEffects, nil, hostPlatform{engine}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	run(t, b, "connect", "connect", nodeInput(qwdtt))
	// Initial offline event, then same scope/handle becomes available.
	_ = b.coordinator.platformCommand(context.Background(), EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 1, Kind: "network", Scope: "wifi", NetworkHandle: 42, Available: false, Validated: false}),
	})
	b.coordinator.nodes[qwdtt.ID].retryUntil = mechanism.now().Add(5 * time.Minute)
	_ = b.coordinator.platformCommand(context.Background(), EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 2, Kind: "network", Scope: "wifi", NetworkHandle: 42, Available: true, Validated: true}),
	})
	if !b.coordinator.nodes[qwdtt.ID].retryUntil.IsZero() {
		t.Fatal("network availability recovery did not reset heavy backoff")
	}
	mechanism.mu.Lock()
	refreshed := mechanism.refreshedGroups
	mechanism.mu.Unlock()
	if len(refreshed) != 1 || !reflect.DeepEqual(refreshed[0], []string{"Auto"}) {
		t.Fatalf("network availability recovery did not refresh fallback groups: %+v", refreshed)
	}
}

func TestSoarDemandManagedAndStartupTimeout(t *testing.T) {
	if !isHeavyNode("soar") {
		t.Fatal("soar must be treated as a heavy demand-managed transport")
	}
	if !isDemandManaged(NodePlan{Type: "soar"}) {
		t.Fatal("soar must be demand-managed by default")
	}
	if isDemandManaged(NodePlan{Type: "soar", AlwaysOn: true}) {
		t.Fatal("always-on soar must bypass demand lifecycle")
	}
	if got := heavyStartupTimeout(NodePlan{Type: "soar"}); got != 30*time.Second {
		t.Fatalf("expected 30s startup timeout for direct soar, got %v", got)
	}
	if got := heavyStartupTimeout(NodePlan{Type: "soar", Metadata: map[string]string{"soar-discover": "true"}}); got != 2*time.Minute {
		t.Fatalf("expected 2m startup timeout for discovery soar, got %v", got)
	}
}

func TestSoarDiscoveryRestartsOnNetworkChangeWithoutSystemDNS(t *testing.T) {
	soarDiscover := NodePlan{
		ID:       "soar-" + strings.Repeat("a", 32),
		Name:     "SoarDiscover",
		Type:     "soar",
		Host:     "127.0.0.1",
		Port:     36800,
		AlwaysOn: true,
		Metadata: map[string]string{
			"depends-on-system-dns": "false",
			"soar-discover":         "true",
		},
	}
	soarDirect := NodePlan{
		ID:       "soar-" + strings.Repeat("b", 32),
		Name:     "SoarDirect",
		Type:     "soar",
		Host:     "127.0.0.1",
		Port:     36801,
		AlwaysOn: true,
		Metadata: map[string]string{
			"depends-on-system-dns": "false",
			"soar-discover":         "false",
		},
	}
	mechanism := newNodeHost()
	engine := newHost()
	platformEffects := &testDemandPlatformEngine{hostEngine: hostEngine{engine}}
	b, err := Open(newStore(t), engine, platformEffects, nil, hostPlatform{engine}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host",
		Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	run(t, b, "connect", "connect", nodeInput(soarDiscover, soarDirect))
	mechanism.advance(time.Second)
	_ = b.ReconcileNodes(context.Background())

	mechanism.mu.Lock()
	initialStarts := mechanism.starts
	mechanism.mu.Unlock()

	if err := b.coordinator.platformCommand(context.Background(), EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 1, Kind: "network", Scope: "wifi", Available: true, Validated: true}),
	}); err != nil {
		t.Fatal(err)
	}
	if err := b.coordinator.platformCommand(context.Background(), EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 2, Kind: "network", Scope: "lte", Available: true, Validated: true}),
	}); err != nil {
		t.Fatal(err)
	}

	mechanism.mu.Lock()
	afterStarts := mechanism.starts
	mechanism.mu.Unlock()
	if afterStarts != initialStarts+1 {
		t.Fatalf("expected only discovery soar node to restart on network change: initial=%d after=%d", initialStarts, afterStarts)
	}
}

type testDemandPlatformEngine struct{ hostEngine }

func (testDemandPlatformEngine) SystemDNS(context.Context, []string) error { return nil }
func (testDemandPlatformEngine) ResetNetwork(context.Context) error        { return nil }
func (testDemandPlatformEngine) ScreenActive(context.Context, bool) error  { return nil }
func (testDemandPlatformEngine) Awake(context.Context, bool) error         { return nil }
func (testDemandPlatformEngine) ProbeHealth(context.Context) (bool, error) { return true, nil }

func mustMarshalEvent(e PlatformEvent) json.RawMessage {
	raw, _ := json.Marshal(e)
	return raw
}
