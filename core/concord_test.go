package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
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
	if len(snap.Connections) != 1 || snap.Connections[0].ID != "7" || snap.Connections[0].Metadata.DestinationPort != "443" {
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

	stats, err := engine.Stats(ctx)
	if err != nil || stats == nil || stats.RSS == 0 {
		t.Fatalf("expected non-zero core.stats RSS, got %+v err=%v", stats, err)
	}

	if err := engine.StopEngine(ctx); err != nil {
		t.Fatalf("engine.StopEngine failed: %v", err)
	}
}
