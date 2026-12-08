package service

import (
	"encoding/json"
	"testing"
	"time"
)

func TestAppIsolationOwnershipAndLocalValueReapplyRuntime(t *testing.T) {
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))

	request(t, app, "local", "settings.patch", map[string]any{
		"patch": map[string]any{
			"patchClashConfig": map[string]any{"tun": map[string]any{"app-isolation": "off"}},
		},
	})
	waitDomain(t, app, "local")

	request(t, app, "add", "profile.put", map[string]any{
		"metadata": map[string]any{"id": "p1"},
		"source":   "tun: {app-isolation: strict}",
		"select":   true,
	})
	waitDomain(t, app, "add")

	request(t, app, "start", "runtime.start", nil)
	waitRuntime(t, app, "start")

	assertIsolation := func(wantMode, wantSource string) {
		t.Helper()
		engine.mu.Lock()
		defer engine.mu.Unlock()
		var plan struct {
			CoreState struct {
				AppIsolation struct {
					Mode   string `json:"mode"`
					Source string `json:"source"`
				} `json:"app-isolation"`
			} `json:"coreState"`
		}
		if err := json.Unmarshal(engine.payload, &plan); err != nil {
			t.Fatal(err)
		}
		got := plan.CoreState.AppIsolation
		if got.Mode != wantMode || got.Source != wantSource {
			t.Fatalf("app-isolation = (%q, %q), want (%q, %q)", got.Mode, got.Source, wantMode, wantSource)
		}
	}

	assertIsolation("strict", "profile")

	// Taking over ownership reapplies runtime with the local setting.
	request(t, app, "take", "settings.patch", map[string]any{
		"patch": map[string]any{
			"appSetting":       map[string]any{"ownedSettings": []string{"clash.tun.app-isolation"}},
			"patchClashConfig": map[string]any{"tun": map[string]any{"app-isolation": "balanced"}},
		},
	})
	receipt := waitDomain(t, app, "take")
	if receipt.RuntimeOperationID == "" {
		t.Fatal("takeover did not schedule a runtime update")
	}
	waitRuntime(t, app, receipt.RuntimeOperationID)
	assertIsolation("balanced", "user")

	// Returning ownership to the subscription reapplies the profile mode.
	request(t, app, "release", "settings.patch", map[string]any{
		"patch": map[string]any{
			"appSetting": map[string]any{"ownedSettings": []string{}},
		},
	})
	receipt = waitDomain(t, app, "release")
	if receipt.RuntimeOperationID == "" {
		t.Fatal("release did not schedule a runtime update")
	}
	waitRuntime(t, app, receipt.RuntimeOperationID)
	assertIsolation("strict", "profile")
}
