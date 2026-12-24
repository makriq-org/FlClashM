package main

import (
	"context"
	"encoding/json"
	"math"
	"net/http"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestLegacyDelayPayloadMeasuresTheRequestedNode(t *testing.T) {
	server := probeServer(t, func(w http.ResponseWriter, _ *http.Request) {
		time.Sleep(5 * time.Millisecond)
		w.WriteHeader(http.StatusNoContent)
	})
	withProbeProxies(t, "node-a")
	params, err := json.Marshal(TestDelayParams{ProxyName: "node-a", TestUrl: server.URL, Timeout: 2000})
	if err != nil {
		t.Fatal(err)
	}
	result := make(chan string, 1)
	handleAsyncTestDelay(string(params), func(value string) { result <- value })
	select {
	case raw := <-result:
		var delay Delay
		if err := json.Unmarshal([]byte(raw), &delay); err != nil {
			t.Fatal(err)
		}
		if delay.Name != "node-a" || delay.Url != server.URL || delay.Value <= 0 {
			t.Fatalf("incorrect delay result: %+v", delay)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("delay callback did not complete")
	}
}

func TestProxyDiagnosticsKeepProfileOrderAndGlobalHidden(t *testing.T) {
	for _, hidden := range []bool{true, false} {
		name := "visible-global"
		if hidden {
			name = "hidden-global"
		}
		t.Run(name, func(t *testing.T) {
			withMockConcord(t, func(method string, _ json.RawMessage, _ *mockConcordSession) (any, error) {
				if method == "proxy.groups" {
					return concordProxyGroups{
						Order: []string{"GLOBAL", "z-group", "a-group"},
						Groups: []concordGroupInfo{
							{Name: "GLOBAL", Type: "Selector", All: []string{"DIRECT"}, Now: "DIRECT", Hidden: hidden},
							{Name: "z-group", Type: "Selector", All: []string{"DIRECT"}, Now: "DIRECT"},
							{Name: "a-group", Type: "Selector", All: []string{"DIRECT"}, Now: "DIRECT"},
						},
						Nodes: []concordNodeInfo{
							{Name: "DIRECT", Type: "Direct"},
						},
					}, nil
				}
				return nil, nil
			})
			previousConfig := currentRuntimeRawConfig
			t.Cleanup(func() { currentRuntimeRawConfig = previousConfig })
			currentRuntimeRawConfig = map[string]any{
				"proxy-groups": []any{
					map[string]any{"name": "z-group"},
					map[string]any{"name": "a-group"},
				},
			}
			value, err, handled := diagnosticAction(&Action{Method: "getProxiesData"})
			if !handled || err != nil {
				t.Fatalf("diagnostic request rejected: %v", err)
			}
			view := value.(ProxiesData)
			if strings.Join(view.All, ",") != "z-group,a-group,GLOBAL" {
				t.Fatalf("profile group order lost: %v", view.All)
			}
			global := view.Proxies["GLOBAL"].(map[string]any)
			if got := global["hidden"] == true; got != hidden {
				t.Fatalf("GLOBAL hidden=%v, want %v", global["hidden"], hidden)
			}
		})
	}
}

func TestDiagnosticBridgeAcceptsBothNativeArgumentEnvelopes(t *testing.T) {
	for _, data := range []any{[]string{"vless://id@example.com:443#test"}, `["vless://id@example.com:443#test"]`} {
		value, err, handled := diagnosticAction(&Action{Method: "decodeShareLinks", Data: data})
		if !handled || err != nil {
			t.Fatalf("request rejected: %v %v", handled, err)
		}
		rows, ok := value.([][]map[string]any)
		if !ok || len(rows) != 1 || len(rows[0]) != 1 || rows[0][0]["server"] != "example.com" {
			t.Fatalf("decoded links: %#v", value)
		}
	}
}

func TestDiagnosticBridgeRejectsBadShapesAndOversizedInput(t *testing.T) {
	for _, request := range []Action{
		{Method: "probe", Data: map[string]any{"url": "https://example.com", "unexpected": true}},
		{Method: "decodeShareLinks", Data: `{}`},
		{Method: "validateFilters", Data: strings.Repeat("x", maxDiagnosticBytes+1)},
		{Method: "watchRoute", Data: "true false"},
	} {
		if _, err, handled := diagnosticAction(&request); !handled || err == nil {
			t.Fatalf("accepted invalid request: %s", request.Method)
		}
	}
	if _, _, handled := diagnosticAction(&Action{Method: "runtime.stop"}); handled {
		t.Fatal("diagnostic path captured runtime mutation")
	}
}

func TestNativeArrivalOrderPreventsLateWatchReactivation(t *testing.T) {
	var older, newer Action
	if err := json.Unmarshal([]byte(`{"id":"a","method":"watchRoute","data":true}`), &older); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal([]byte(`{"id":"b","method":"watchRoute","data":false}`), &newer); err != nil {
		t.Fatal(err)
	}
	if older.callSeq >= newer.callSeq {
		t.Fatal("arrival order was lost")
	}
	defer stopRouteWatch()
	diagnosticAction(&newer)
	diagnosticAction(&older)
	currentRoute.mu.Lock()
	watching := currentRoute.watched
	currentRoute.mu.Unlock()
	if watching {
		t.Fatal("older delayed UI request reactivated route polling")
	}
}

func TestProbeTimeoutCannotOverflowOrExceedItsBudget(t *testing.T) {
	if got := timeoutFromMillis(math.MaxInt64, time.Second); got != 2*time.Minute {
		t.Fatalf("unbounded timeout: %v", got)
	}
	if got := timeoutFromMillis(0, time.Second); got != time.Second {
		t.Fatalf("fallback timeout: %v", got)
	}
}

func TestDelayQueueWaitHonorsTimeout(t *testing.T) {
	withProbeProxies(t, "node-a")
	if err := testDelaySem.Acquire(context.Background(), 50); err != nil {
		t.Fatal(err)
	}
	defer testDelaySem.Release(50)
	done := make(chan string, 1)
	handleAsyncTestDelay(`{"proxy-name":"node-a","test-url":"https://example.org","timeout":20}`, func(value string) { done <- value })
	select {
	case value := <-done:
		if value != "" {
			t.Fatal("queued test returned a synthetic proxy failure", value)
		}
	case <-time.After(time.Second):
		t.Fatal("queue wait ignored timeout")
	}
}

func TestMissingDelayProxyKeepsRequestedURL(t *testing.T) {
	done := make(chan string, 1)
	handleAsyncTestDelay(`{"proxy-name":"missing","test-url":"https://example.org/check","timeout":20}`, func(value string) { done <- value })
	select {
	case value := <-done:
		var result Delay
		if err := json.Unmarshal([]byte(value), &result); err != nil || result.Url != "https://example.org/check" {
			t.Fatal("missing node lost URL identity", value, err)
		}
	case <-time.After(time.Second):
		t.Fatal("missing proxy did not complete")
	}
}

func TestExternalProviderActionsForwardToConcord(t *testing.T) {
	var updated atomic.Bool
	var sideloaded atomic.Bool
	withMockConcord(t, func(method string, params json.RawMessage, _ *mockConcordSession) (any, error) {
		switch method {
		case "provider.update":
			var p struct{ Name string }
			if json.Unmarshal(params, &p) == nil && p.Name == "sub" {
				updated.Store(true)
			}
			return map[string]any{}, nil
		case "provider.sideLoad":
			var p struct{ Name, Data string }
			if json.Unmarshal(params, &p) == nil && p.Name == "sub" && strings.Contains(p.Data, "node-b") {
				sideloaded.Store(true)
			}
			return map[string]any{}, nil
		}
		return nil, nil
	})

	updateDone := make(chan string, 1)
	handleUpdateExternalProvider("sub", func(value string) { updateDone <- value })
	select {
	case msg := <-updateDone:
		if msg != "" {
			t.Fatalf("handleUpdateExternalProvider failed: %q", msg)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("handleUpdateExternalProvider timed out")
	}
	if !updated.Load() {
		t.Fatal("provider.update was not forwarded to Concord")
	}

	sideloadDone := make(chan string, 1)
	handleSideLoadExternalProvider("sub", []byte("proxies:\n  - {name: node-b, type: socks5, server: 127.0.0.1, port: 1081}\n"), func(value string) { sideloadDone <- value })
	select {
	case msg := <-sideloadDone:
		if msg != "" {
			t.Fatalf("handleSideLoadExternalProvider failed: %q", msg)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("handleSideLoadExternalProvider timed out")
	}
	if !sideloaded.Load() {
		t.Fatal("provider.sideLoad was not forwarded to Concord")
	}
}
