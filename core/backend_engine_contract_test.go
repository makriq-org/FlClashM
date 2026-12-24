package main

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"testing"

	"core/backend"
	"core/backend/compile"
	"core/state"
)

func TestCompiledRulesPreserveRulesKey(t *testing.T) {
	compiler := compile.Compiler{Validate: func(_ context.Context, value compile.Object) error {
		payload, err := json.Marshal(value)
		if err != nil {
			return err
		}
		raw, err := unmarshalBackendEngineConfig(payload)
		if err != nil {
			return err
		}
		rules, _ := raw["rules"].([]any)
		if len(rules) != 1 || rules[0] != "MATCH,REJECT" {
			t.Fatalf("engine silently lost compiled rules: %v", raw["rules"])
		}
		return nil
	}}
	input, _ := json.Marshal(compile.Input{
		Version:  1,
		Profile:  &compile.RawProfile{ID: "fixture", Text: "dns: {enable: true, nameserver: ['127.0.0.1']}\nrules: ['MATCH,REJECT']"},
		Settings: compile.Object{},
	})
	if _, err := compiler.Compile(context.Background(), input, 1); err != nil {
		t.Fatalf("compile failed: %v", err)
	}
}

func TestRollbackOfLegacyPlanPreservesRoutingRules(t *testing.T) {
	for _, payload := range []string{
		`{"rule":["MATCH,REJECT"]}`,
		`{"rules":["MATCH,REJECT"],"rule":["MATCH,DIRECT"]}`,
	} {
		raw, err := unmarshalBackendEngineConfig(json.RawMessage(payload))
		rules, _ := raw["rules"].([]any)
		if err != nil || len(rules) != 1 || rules[0] != "MATCH,REJECT" {
			t.Fatal("rollback lost or replaced routing rules", raw, err)
		}
	}
}

func TestEmbeddedUIWithoutDownloadURLPreservesServingPath(t *testing.T) {
	controller := &ControllerConfig{ExternalUI: "/private/zashboard", ExternalUIName: "local", ExternalController: "127.0.0.1:9090", Secret: "private"}
	original := &EngineConfig{Controller: controller}
	prepared := embeddedExecutorConfig(original, true)
	if prepared.Controller.ExternalUI != "" || prepared.Controller.ExternalUIName != "" {
		t.Fatal("empty URL still triggers automatic UI download")
	}
	if controller.ExternalUI != "/private/zashboard" || controller.ExternalUIName != "local" || prepared.Controller.ExternalController != controller.ExternalController || prepared.Controller.Secret != controller.Secret {
		t.Fatal("serving path or controller settings changed")
	}
	controller.ExternalUIURL = "https://example.com/ui.zip"
	if embeddedExecutorConfig(original, true) != original {
		t.Fatal("explicit UI download was disabled")
	}
}

func TestStoppedBackendStagesEngineStartUntilStartCalled(t *testing.T) {
	driver, _ := withMockConcord(t, nil)
	wasManaged := backendManaged.Swap(true)
	t.Cleanup(func() {
		handleShutdown()
		backendManaged.Store(wasManaged)
	})

	eng := backendEngine{}
	ctx := context.Background()
	if err := eng.Stop(ctx); err != nil {
		t.Fatal(err)
	}

	plan, err := backend.NewRuntimePlan(1, map[string]any{
		"config": map[string]any{
			"mixed-port": 7890,
			"tun":        map[string]bool{"enable": false},
			"dns":        map[string]bool{"enable": false},
		},
		"coreState": map[string]any{},
	})
	if err != nil {
		t.Fatal(err)
	}

	if err := eng.Apply(ctx, plan); err != nil {
		t.Fatal(err)
	}
	if slices.Contains(driver.recordedCalls(), "engine.start") {
		t.Fatalf("stopped backend started engine during Apply: %v", driver.recordedCalls())
	}

	if err := eng.Start(ctx); err != nil {
		t.Fatal(err)
	}
	if !slices.Contains(driver.recordedCalls(), "engine.start") {
		t.Fatalf("Start did not call engine.start: %v", driver.recordedCalls())
	}

	beforeStop := len(driver.recordedCalls())
	if err := eng.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	stopCalls := driver.recordedCalls()[beforeStop:]
	if !slices.Contains(stopCalls, "engine.stop") || !slices.Contains(stopCalls, "connection.close") {
		t.Fatalf("Stop did not stop engine and close connections: %v", stopCalls)
	}
}

func TestCheckBackendIngressRejectsProxyOnlyWithoutPortsEvenWhenConfigTunTrue(t *testing.T) {
	savedState := *state.CurrentState
	runLock.Lock()
	savedCfg := currentConfig
	runLock.Unlock()
	t.Cleanup(func() {
		*state.CurrentState = savedState
		runLock.Lock()
		currentConfig = savedCfg
		runLock.Unlock()
	})

	*state.CurrentState = state.State{}
	state.CurrentState.VpnProps.Enable = false
	runLock.Lock()
	currentConfig = parseEngineConfig(map[string]any{
		"mixed-port": 0,
		"tun":        map[string]any{"enable": true},
	})
	err := checkBackendIngress()
	runLock.Unlock()
	if !errors.Is(err, backend.ErrNoIngress) {
		t.Fatalf("checkBackendIngress() = %v, want %v", err, backend.ErrNoIngress)
	}

	// Enabling a user mixed-port satisfies proxy-only ingress.
	runLock.Lock()
	currentConfig.General.MixedPort = 17890
	err = checkBackendIngress()
	runLock.Unlock()
	if err != nil {
		t.Fatalf("checkBackendIngress() with mixed-port = %v, want nil", err)
	}
}
