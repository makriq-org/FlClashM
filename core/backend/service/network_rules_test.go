package service

import (
	"context"
	"strings"
	"testing"
	"time"

	"core/backend"
)

type networkRuleTestEngine struct {
	testEngine
}

func (*networkRuleTestEngine) SystemDNS(context.Context, []string) error { return nil }
func (*networkRuleTestEngine) ResetNetwork(context.Context) error        { return nil }
func (*networkRuleTestEngine) ScreenActive(context.Context, bool) error  { return nil }
func (*networkRuleTestEngine) Awake(context.Context, bool) error         { return nil }
func (*networkRuleTestEngine) ProbeHealth(context.Context) (bool, error) { return true, nil }

func TestNetworkScenarioRulesSwitchProfileAndProxy(t *testing.T) {
	opts := options(t, t.TempDir(), &testEngine{}, make(chan time.Time))
	opts.Engine = &networkRuleTestEngine{}
	app := openTestApp(t, opts)
	request(t, app, "put-wifi", "profile.put", map[string]any{
		"metadata": map[string]any{"id": "p-wifi", "label": "WiFi"},
		"source":   "proxies:\n  - {name: DirectProxy, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [DirectProxy, DIRECT]}\nrules: ['MATCH,PROXY']\n",
		"select":   true,
	})
	waitDomain(t, app, "put-wifi")
	request(t, app, "put-cell", "profile.put", map[string]any{
		"metadata": map[string]any{"id": "p-cell", "label": "Cellular"},
		"source":   "rules: ['MATCH,DIRECT']\n",
	})
	waitDomain(t, app, "put-cell")

	request(t, app, "patch-rules", "settings.patch", map[string]any{
		"patch": map[string]any{
			"networkRules": []map[string]any{
				{
					"id":        "r-cell",
					"enabled":   true,
					"transport": "cellular",
					"action":    "profile",
					"profileId": "p-cell",
				},
				{
					"id":        "r-home",
					"enabled":   true,
					"transport": "wifi",
					"ssid":      "HomeWiFi",
					"action":    "proxy",
					"profileId": "p-wifi",
					"group":     "PROXY",
					"proxy":     "DIRECT",
				},
			},
		},
	})
	waitDomain(t, app, "patch-rules")

	if err := app.NotifyPlatform(backend.PlatformEvent{
		Sequence:  1,
		Kind:      "network",
		Available: true,
		Validated: true,
		Scope:     "cell-1",
		Transport: "cellular",
	}); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if string(app.Snapshot().Catalog.Settings["currentProfileId"]) == `"p-cell"` {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}
	if got := string(app.Snapshot().Catalog.Settings["currentProfileId"]); got != `"p-cell"` {
		t.Fatalf("expected cellular rule to switch profile to p-cell, got %s", got)
	}

	// The HomeWiFi proxy rule belongs to p-wifi and must not touch p-cell.
	if err := app.NotifyPlatform(backend.PlatformEvent{
		Sequence:  2,
		Kind:      "network",
		Available: true,
		Validated: true,
		Scope:     "wifi-0",
		Transport: "wifi",
		SSID:      "HomeWiFi",
	}); err != nil {
		t.Fatal(err)
	}
	for range 10 {
		time.Sleep(20 * time.Millisecond)
		for _, p := range app.Snapshot().Catalog.Profiles {
			if string(p.Metadata["id"]) == `"p-cell"` && strings.Contains(string(p.Metadata["selectedMap"]), "PROXY") {
				t.Fatal("proxy rule of p-wifi changed the selection of p-cell")
			}
		}
	}

	// Switch back to p-wifi and trigger HomeWiFi proxy rule.
	request(t, app, "select-wifi", "profile.select", map[string]any{"profileId": "p-wifi"})
	waitDomain(t, app, "select-wifi")
	if err := app.NotifyPlatform(backend.PlatformEvent{
		Sequence:  3,
		Kind:      "network",
		Available: true,
		Validated: true,
		Scope:     "wifi-1",
		Transport: "wifi",
		SSID:      "HomeWiFi",
	}); err != nil {
		t.Fatal(err)
	}
	deadline = time.Now().Add(3 * time.Second)
	matched := false
	for time.Now().Before(deadline) {
		for _, p := range app.Snapshot().Catalog.Profiles {
			if string(p.Metadata["id"]) == `"p-wifi"` && string(p.Metadata["selectedMap"]) == `{"PROXY":"DIRECT"}` {
				matched = true
				break
			}
		}
		if matched {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}
	if !matched {
		t.Fatalf("expected HomeWiFi rule to select DIRECT in PROXY group")
	}
}
