package compile

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
)

func isolationCompiler() Compiler {
	return Compiler{
		Capabilities: Capabilities{Platform: "android"},
		Validate:     func(context.Context, Object) error { return nil },
	}
}

func appIsolationState(t *testing.T, result Prepared) Object {
	t.Helper()
	raw, ok := result.CoreState["app-isolation"]
	if !ok {
		t.Fatal("core state has no app-isolation")
	}
	return object(raw)
}

func TestAppIsolationDefaultsToBalancedWithoutAppRules(t *testing.T) {
	result := prepared(t, isolationCompiler(), Input{Version: 1, Settings: Object{}})
	st := appIsolationState(t, result)
	if st["mode"] != AppIsolationBalanced || st["source"] != "default" || st["hasAppRules"] != false {
		t.Fatalf("unexpected default isolation state: %+v", st)
	}
	if _, present := object(result.Config["tun"])["app-isolation"]; present {
		t.Fatal("engine config must not contain tun.app-isolation")
	}
	if _, present := object(result.Patch["tun"])["app-isolation"]; present {
		t.Fatal("resolved patch must not contain tun.app-isolation")
	}
}

func TestAppIsolationProfilePrecedenceAndOwnership(t *testing.T) {
	profile := &RawProfile{ID: "p", Text: "tun: {enable: true, app-isolation: ' Strict '}\n"}

	// Profile wins by default.
	result := prepared(t, isolationCompiler(), Input{
		Version:  1,
		Profile:  profile,
		Settings: Object{"patchClashConfig": Object{"tun": Object{"app-isolation": "off"}}},
	})
	st := appIsolationState(t, result)
	if st["mode"] != AppIsolationStrict || st["source"] != "profile" || st["profileId"] != "p" {
		t.Fatalf("profile state = %+v", st)
	}

	// User ownership lets local setting win.
	result = prepared(t, isolationCompiler(), Input{
		Version: 1,
		Profile: profile,
		Settings: Object{
			"appSetting":       Object{"ownedSettings": []any{AppIsolationSettingKey}},
			"patchClashConfig": Object{"tun": Object{"app-isolation": "off"}},
		},
	})
	st = appIsolationState(t, result)
	if st["mode"] != AppIsolationOff || st["source"] != "user" {
		t.Fatalf("owned state = %+v", st)
	}

	// overrideNetworkSettings lets local setting win.
	result = prepared(t, isolationCompiler(), Input{
		Version: 1,
		Profile: profile,
		Settings: Object{
			"appSetting":       Object{"overrideNetworkSettings": true},
			"patchClashConfig": Object{"tun": Object{"app-isolation": "balanced"}},
		},
	})
	st = appIsolationState(t, result)
	if st["mode"] != AppIsolationBalanced || st["source"] != "user" {
		t.Fatalf("override state = %+v", st)
	}
}

func TestAppIsolationHasAppRulesDetection(t *testing.T) {
	// User reject list marks hasAppRules=true.
	result := prepared(t, isolationCompiler(), Input{
		Version: 1,
		Settings: Object{
			"vpnProps": Object{
				"accessControl": Object{
					"enable":     true,
					"mode":       "rejectSelected",
					"rejectList": []any{"com.bank.app"},
				},
			},
		},
	})
	if got := appIsolationState(t, result)["hasAppRules"]; got != true {
		t.Fatalf("hasAppRules with rejectList = %v, want true", got)
	}

	// Empty rejectList with enable=true has no user app rules.
	result = prepared(t, isolationCompiler(), Input{
		Version: 1,
		Settings: Object{
			"vpnProps": Object{
				"accessControl": Object{
					"enable":     true,
					"mode":       "rejectSelected",
					"rejectList": []any{},
				},
			},
		},
	})
	if got := appIsolationState(t, result)["hasAppRules"]; got != false {
		t.Fatalf("hasAppRules with empty rejectList = %v, want false", got)
	}

	// Profile exclude-package marks hasAppRules=true.
	c := isolationCompiler()
	c.Capabilities.InstalledPackages = func(context.Context) ([]string, error) {
		return []string{"com.bank.app", "com.browser"}, nil
	}
	result = prepared(t, c, Input{
		Version:  1,
		Profile:  &RawProfile{ID: "p", Text: "tun: {exclude-package: [com.bank.app]}\n"},
		Settings: Object{},
	})
	if got := appIsolationState(t, result)["hasAppRules"]; got != true {
		t.Fatalf("hasAppRules with profile exclude-package = %v, want true", got)
	}
}

func TestAppIsolationValidationAndDesktopIgnore(t *testing.T) {
	c := isolationCompiler()
	raw, _ := json.Marshal(Input{
		Version:  1,
		Profile:  &RawProfile{ID: "p", Text: "tun: {app-isolation: invalid}\n"},
		Settings: Object{},
	})
	if _, err := c.Compile(context.Background(), raw, 1); err == nil || !strings.Contains(err.Error(), "tun.app-isolation") {
		t.Fatalf("expected error for invalid profile value, got %v", err)
	}

	raw, _ = json.Marshal(Input{
		Version:  1,
		Settings: Object{"patchClashConfig": Object{"tun": Object{"app-isolation": "invalid"}}},
	})
	if _, err := c.Compile(context.Background(), raw, 1); err == nil || !strings.Contains(err.Error(), "tun.app-isolation") {
		t.Fatalf("expected error for invalid local value, got %v", err)
	}

	// Desktop ignores the Android-only key even if invalid.
	desktop := Compiler{
		Capabilities: Capabilities{Platform: "linux"},
		Validate:     func(context.Context, Object) error { return nil },
	}
	result := prepared(t, desktop, Input{
		Version:  1,
		Profile:  &RawProfile{ID: "p", Text: "tun: {app-isolation: invalid}\n"},
		Settings: Object{},
	})
	if _, present := result.CoreState["app-isolation"]; present {
		t.Fatal("desktop core state must omit app-isolation")
	}
	if _, present := object(result.Config["tun"])["app-isolation"]; present {
		t.Fatal("desktop engine config must strip tun.app-isolation")
	}
}
