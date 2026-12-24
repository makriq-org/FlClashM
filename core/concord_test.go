package main

import (
	"context"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strconv"
	"sync"
	"testing"
	"time"
)

func TestConcordRPCCancelSendsCancelNotification(t *testing.T) {
	unblock := make(chan struct{})
	t.Cleanup(func() { close(unblock) })

	_, sess := withMockConcord(t, func(method string, _ json.RawMessage, _ *mockConcordSession) (any, error) {
		if method == "delay.test" {
			<-unblock
			return map[string]any{"name": "n", "url": "u", "value": 10}, nil
		}
		return nil, nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 40*time.Millisecond)
	defer cancel()
	_, err := engine.DelayTest(ctx, "n", "https://example.test", 5000, "")
	if err != context.DeadlineExceeded {
		t.Fatalf("expected context.DeadlineExceeded, got %v", err)
	}

	deadline := time.Now().Add(time.Second)
	for time.Now().Before(deadline) {
		sess.mu.Lock()
		n := len(sess.cancelled)
		sess.mu.Unlock()
		if n > 0 {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("expected $/cancel notification to be sent on context cancellation")
}

func TestConcordConnectionWatchTracksOpenCountersAndClose(t *testing.T) {
	_, sess := withMockConcord(t, nil)
	sub := sess.subFor("connection.watch")
	if sub == 0 {
		t.Fatal("connection.watch was not subscribed")
	}

	sess.emitEvent(sub, 1, []any{
		map[string]any{
			"opened": []any{
				map[string]any{
					"id":              7,
					"start":           1700000000000,
					"network":         "tcp",
					"sourceIp":        "10.0.0.2",
					"sourcePort":      51234,
					"destinationIp":   "93.184.216.34",
					"destinationPort": 443,
					"host":            "example.com",
					"inboundType":     "tun",
					"chains":          []string{"ProxyA", "Group1"},
					"rule":            "DOMAIN-SUFFIX",
					"rulePayload":     "example.com",
					"upload":          10,
					"download":        20,
				},
			},
		},
	}, false)

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) && engine.ConnectionCount() == 0 {
		time.Sleep(5 * time.Millisecond)
	}
	if got := engine.ConnectionCount(); got != 1 {
		t.Fatalf("ConnectionCount() = %d, want 1", got)
	}
	if got := engine.ActiveConnectionsForProxy("ProxyA"); got != 1 {
		t.Fatalf("ActiveConnectionsForProxy(ProxyA) = %d, want 1", got)
	}

	// Update counters and verify credit was replenished.
	sess.emitEvent(sub, 2, []any{
		map[string]any{
			"counters": []any{
				map[string]any{"id": 7, "upload": 150, "download": 350},
			},
		},
	}, false)
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		snap := engine.ConnectionsSnapshot()
		if len(snap.Connections) == 1 && snap.Connections[0].Download == 350 {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	snap := engine.ConnectionsSnapshot()
	if len(snap.Connections) != 1 ||
		snap.Connections[0].ID != "7" ||
		snap.Connections[0].Metadata.DestinationPort != "443" ||
		snap.Connections[0].Upload != 150 ||
		snap.Connections[0].Download != 350 {
		t.Fatalf("unexpected connection snapshot: %+v", snap.Connections)
	}

	// Verify $/credit was returned for the received batches.
	sess.mu.Lock()
	credits := sess.credits[sub]
	sess.mu.Unlock()
	if credits < 2 {
		t.Fatalf("expected at least 2 credits replenished, got %d", credits)
	}

	// Close the connection.
	sess.emitEvent(sub, 3, []any{
		map[string]any{"closed": []uint64{7}},
	}, false)
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) && engine.ConnectionCount() != 0 {
		time.Sleep(5 * time.Millisecond)
	}
	if got := engine.ConnectionCount(); got != 0 {
		t.Fatalf("ConnectionCount() after close = %d, want 0", got)
	}
}

// TestConcordRealEngineIntegration exercises the real native libconcord.so FFI
// and JSON-RPC 2.0 protocol end-to-end when CONCORD_LIB_PATH is set.
func TestConcordRealEngineIntegration(t *testing.T) {
	libPath := os.Getenv("CONCORD_LIB_PATH")
	if libPath == "" {
		t.Skip("set CONCORD_LIB_PATH to run integration test against real libconcord.so")
	}
	if _, err := os.Stat(libPath); err != nil {
		t.Fatalf("CONCORD_LIB_PATH %q not accessible: %v", libPath, err)
	}

	t.Cleanup(func() {
		handleShutdown()
	})

	home := t.TempDir()
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	if err := engine.Init(ctx, home, 34); err != nil {
		t.Fatalf("engine.Init against real libconcord.so failed: %v", err)
	}
	if !engine.Connected() {
		t.Fatal("engine is not connected after Init")
	}
	if v := engine.ServerVersion(); v == "" {
		t.Fatal("expected non-empty Concord server version")
	}

	raw := map[string]any{
		"mode":       "rule",
		"log-level":  "info",
		"mixed-port": 0,
		"allow-lan":  false,
		"ipv6":       false,
		"dns": map[string]any{
			"enable":     false,
			"nameserver": []string{"127.0.0.1"},
		},
		"proxies": []any{
			map[string]any{
				"name":   "local-socks",
				"type":   "socks5",
				"server": "127.0.0.1",
				"port":   1080,
			},
		},
		"proxy-groups": []any{
			map[string]any{
				"name":    "Proxy",
				"type":    "select",
				"proxies": []string{"DIRECT", "local-socks"},
			},
		},
		"rules": []string{
			"MATCH,Proxy",
		},
	}

	if err := engine.ApplyConfig(ctx, raw, map[string]string{"Proxy": "DIRECT"}, "https://www.gstatic.com/generate_204"); err != nil {
		t.Fatalf("engine.ApplyConfig failed: %v", err)
	}
	if err := engine.StartEngine(ctx); err != nil {
		t.Fatalf("engine.StartEngine failed: %v", err)
	}

	groups, err := engine.ProxyGroups(ctx)
	if err != nil {
		t.Fatalf("engine.ProxyGroups failed: %v", err)
	}
	foundProxy := false
	for _, g := range groups.Groups {
		if g.Name == "Proxy" && g.Now == "DIRECT" {
			foundProxy = true
		}
	}
	if !foundProxy {
		t.Fatalf("expected group Proxy selected to DIRECT, got %+v", groups.Groups)
	}

	if err := engine.SelectProxy(ctx, "Proxy", "local-socks"); err != nil {
		t.Fatalf("engine.SelectProxy failed: %v", err)
	}
	groups, err = engine.ProxyGroups(ctx)
	if err != nil {
		t.Fatalf("engine.ProxyGroups after select failed: %v", err)
	}
	foundUpdated := false
	for _, g := range groups.Groups {
		if g.Name == "Proxy" && g.Now == "local-socks" {
			foundUpdated = true
		}
	}
	if !foundUpdated {
		t.Fatalf("expected group Proxy updated to local-socks, got %+v", groups.Groups)
	}

	// Delay test against a local httptest server via DIRECT.
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		time.Sleep(2 * time.Millisecond)
		w.WriteHeader(http.StatusNoContent)
	}))
	defer srv.Close()

	delayRes, err := engine.DelayTest(ctx, "DIRECT", srv.URL, 5000, "204")
	if err != nil {
		t.Fatalf("engine.DelayTest failed: %v", err)
	}
	if delayRes == nil || delayRes.Value <= 0 {
		t.Fatalf("expected positive delay from real Concord engine, got %+v", delayRes)
	}

	// Verify handleRuntimeSnapshot exposes compiled rules under config.rule.
	if err := setupConfigWithContext(ctx, &SetupParams{
		Config:      raw,
		SelectedMap: map[string]string{"Proxy": "DIRECT"},
		TestURL:     "https://www.gstatic.com/generate_204",
	}, false); err != nil {
		t.Fatalf("setupConfigWithContext failed: %v", err)
	}
	if !handleStartListener() {
		t.Fatal("handleStartListener failed")
	}
	runtimeSnap := handleRuntimeSnapshot()
	ruleList, _ := runtimeSnap.Config["rule"].([]string)
	if len(ruleList) == 0 || ruleList[len(ruleList)-1] != "MATCH,Proxy" {
		t.Fatalf("expected compiled rule MATCH,Proxy in runtime snapshot, got %#v", runtimeSnap.Config["rule"])
	}

	// Verify DialTunnelTCP routes through Concord's private internal loopback
	// SOCKS5 listener even when mixed-port and socks-port are both 0, and that
	// handleProbe with empty proxyName records the real Concord route chains.
	tunnelConn, err := engine.DialTunnelTCP(ctx, srv.Listener.Addr().String())
	if err != nil {
		t.Fatalf("engine.DialTunnelTCP with mixed-port=0 failed: %v", err)
	}
	_ = tunnelConn.Close()

	probeRes := handleProbe(&ProbeParams{Url: srv.URL, ProxyName: "", Timeout: 3000})
	if probeRes == nil || probeRes.Error != "" || probeRes.StatusCode != http.StatusNoContent {
		t.Fatalf("handleProbe through Concord failed: %+v", probeRes)
	}
	if len(probeRes.Chains) == 0 {
		t.Fatalf("handleProbe did not record real Concord chains: %+v", probeRes)
	}

	stats, err := engine.Stats(ctx)
	if err != nil || stats == nil || stats.RSS == 0 {
		t.Fatalf("expected non-zero core.stats RSS, got %+v err=%v", stats, err)
	}

	if err := engine.StopEngine(ctx); err != nil {
		t.Fatalf("engine.StopEngine failed: %v", err)
	}

	// Verify setting mixedPort while stopped does not open the listener.
	inactivePort := allocateLoopbackPort()
	if err := engine.PatchConfig(ctx, map[string]any{"mixedPort": inactivePort}); err != nil {
		t.Fatalf("engine.PatchConfig while stopped failed: %v", err)
	}
	if conn, dialErr := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(inactivePort)), 150*time.Millisecond); dialErr == nil {
		_ = conn.Close()
		t.Fatalf("PatchConfig(mixedPort=%d) opened port while Concord engine was stopped", inactivePort)
	}
}

func TestHandleRuntimeSnapshotExposesCompiledRuleKey(t *testing.T) {
	withMockConcord(t, func(method string, _ json.RawMessage, _ *mockConcordSession) (any, error) {
		if method == "rule.list" {
			return concordRuleList{
				Rules: []concordRuleEntry{
					{Type: "DOMAIN-SUFFIX", Payload: "example.com", Target: "DIRECT"},
					{Type: "MATCH", Payload: "", Target: "REJECT"},
				},
			}, nil
		}
		return nil, nil
	})
	t.Cleanup(func() { handleShutdown() })

	snap := handleRuntimeSnapshot()
	rules, ok := snap.Config["rule"].([]string)
	if !ok || len(rules) != 2 || rules[0] != "DOMAIN-SUFFIX,example.com,DIRECT" || rules[1] != "MATCH,REJECT" {
		t.Fatalf("snapshot config.rule = %#v, want [DOMAIN-SUFFIX,example.com,DIRECT MATCH,REJECT]", snap.Config["rule"])
	}
}

func TestConcordConnectionWatchResyncStaysSubscribed(t *testing.T) {
	_, sess := withMockConcord(t, nil)
	firstSub := sess.subFor("connection.watch")
	if firstSub == 0 {
		t.Fatal("initial connection.watch was not subscribed")
	}

	// Trigger resync on the first subscription.
	sess.emitEvent(firstSub, 1, nil, true)

	// Wait for resyncConnections to establish a new subscription.
	var secondSub uint64
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if s := sess.subFor("connection.watch"); s != 0 && s != firstSub {
			secondSub = s
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if secondSub == 0 {
		t.Fatal("resync did not establish a replacement connection.watch subscription")
	}

	// Verify deltas delivered on the replacement subscription are still processed.
	sess.emitEvent(secondSub, 1, []any{
		map[string]any{
			"opened": []any{
				map[string]any{
					"id":              99,
					"start":           1700000000000,
					"network":         "tcp",
					"sourceIp":        "10.0.0.2",
					"sourcePort":      12345,
					"destinationIp":   "1.1.1.1",
					"destinationPort": 443,
					"inboundType":     "tun",
					"chains":          []string{"DIRECT"},
					"rule":            "MATCH",
					"upload":          10,
					"download":        20,
				},
			},
		},
	}, false)

	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) && engine.ConnectionCount() == 0 {
		time.Sleep(5 * time.Millisecond)
	}
	if got := engine.ConnectionCount(); got != 1 {
		t.Fatalf("ConnectionCount() after resync delta = %d, want 1", got)
	}
}

func TestConcordRPCSubscribeCancelDoesNotLeakSubscription(t *testing.T) {
	driver := newMockConcordDriver(func(method string, _ json.RawMessage, _ *mockConcordSession) (any, error) {
		if method == "log.watch" {
			// Delay reply slightly so caller's context cancels right around delivery.
			time.Sleep(25 * time.Millisecond)
			return map[string]any{"sub": 77}, nil
		}
		return nil, nil
	})
	rpc, err := openConcordRPC(driver)
	if err != nil {
		t.Fatal(err)
	}
	defer rpc.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Millisecond)
	defer cancel()
	_, _, err = rpc.Subscribe(ctx, "log.watch", map[string]any{}, func([]json.RawMessage, uint64, bool) {})
	if err == nil {
		t.Fatal("expected context deadline error")
	}
	time.Sleep(50 * time.Millisecond)
	rpc.subsMu.RLock()
	leaked := len(rpc.subs)
	rpc.subsMu.RUnlock()
	if leaked != 0 {
		t.Fatalf("concordRPC leaked %d subscription(s) after cancelled Subscribe", leaked)
	}
}

func TestRoutingGraphConcurrentWithLiveUpdateHasNoDataRace(t *testing.T) {
	_, _ = withMockConcord(t, nil)
	t.Cleanup(func() { handleShutdown() })

	runLock.Lock()
	previousRaw := currentRuntimeRawConfig
	currentRuntimeRawConfig = map[string]any{
		"mode": "rule",
		"proxies": []any{
			map[string]any{"name": "Exit", "dialer-proxy": "Entry"},
		},
	}
	runLock.Unlock()
	t.Cleanup(func() {
		runLock.Lock()
		currentRuntimeRawConfig = previousRaw
		runLock.Unlock()
	})

	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		mode := "rule"
		for range 50 {
			runLock.Lock()
			applyRuntimeUpdateToSnapshot(&UpdateParams{Mode: &mode})
			runLock.Unlock()
		}
	}()
	go func() {
		defer wg.Done()
		for range 50 {
			graph, err := (backendInspection{}).RoutingGraph(context.Background())
			if err != nil {
				t.Errorf("RoutingGraph failed: %v", err)
				return
			}
			if graph.DialerProxies["Exit"] != "Entry" {
				t.Errorf("unexpected dialer proxy map: %+v", graph.DialerProxies)
				return
			}
		}
	}()
	wg.Wait()
}

func TestConcordEngineConcurrentInitDoesNotDestroyAppliedResources(t *testing.T) {
	driver := newMockConcordDriver(func(method string, _ json.RawMessage, _ *mockConcordSession) (any, error) {
		if method == "core.hello" {
			time.Sleep(15 * time.Millisecond)
		}
		return nil, nil
	})
	restore := setConcordDriverForTest(driver)
	t.Cleanup(func() {
		engine.Close()
		restore()
	})
	engine.Close()

	homeDir := t.TempDir()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	var wg sync.WaitGroup
	errs := make(chan error, 2)
	for range 2 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			errs <- engine.Init(ctx, homeDir, 35)
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		if err != nil {
			t.Fatalf("concurrent engine.Init failed: %v", err)
		}
	}

	driver.mu.Lock()
	openedSessions := len(driver.sessions)
	driver.mu.Unlock()
	if openedSessions != 1 {
		t.Fatalf("concurrent Init opened %d sessions, want 1", openedSessions)
	}

	if err := engine.ApplyConfig(ctx, defaultRawConfigMap(), nil, ""); err != nil {
		t.Fatalf("ApplyConfig failed: %v", err)
	}
	portBefore := engine.internalSocksPort.Load()
	if portBefore <= 0 {
		t.Fatalf("expected positive internalSocksPort after ApplyConfig, got %d", portBefore)
	}

	// A follow-up Init on the same live driver must reuse the session and keep applied resources intact.
	if err := engine.Init(ctx, homeDir, 35); err != nil {
		t.Fatalf("second Init failed: %v", err)
	}
	if portAfter := engine.internalSocksPort.Load(); portAfter != portBefore {
		t.Fatalf("internalSocksPort changed after re-Init: got %d, want %d", portAfter, portBefore)
	}
}
