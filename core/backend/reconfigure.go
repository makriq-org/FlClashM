package backend

import (
	"bytes"
	"context"
	"encoding/json"
	"maps"
	"reflect"
)

// A stopped engine can already have the exact plan and live loopback nodes.
// Promote only the engine/platform; never destroy that preparation on Start.
func (c *runtimeCoordinator) tryPreparedTransition(e *execution, previous Document, plan *RuntimePlan, running bool) (bool, error) {
	if c.nodeOptions == nil || previous.Applied == nil || previous.Applied.Running || e.request.Method == "restart" || (!running && !c.keepNodesWarm) {
		return false, nil
	}
	// Prepared nodes and the stopped engine are reusable only if they were
	// installed for exactly this plan; otherwise prepare it from scratch.
	if c.residentDigest != plan.Digest() {
		return false, nil
	}
	c.mu.Lock()
	stopped := c.observed.State == "stopped"
	c.mu.Unlock()
	if !stopped || c.observe(e.ctx, false) != nil {
		return false, nil
	}
	if err := c.current(e); err != nil {
		return true, err
	}
	if !c.nodesExecuting {
		if err := c.transports.Start(e.ctx, plan); err != nil {
			return true, err
		}
		if !running {
			// Refresh providers' initial health checks after loopback listeners exist.
			c.residentDigest = ""
			if err := c.engine.Apply(e.ctx, plan); err != nil {
				return true, err
			}
			c.residentDigest = plan.Digest()
		}
	}
	observed, err := c.transports.Observe(e.ctx)
	if err != nil || observed.State != "running" {
		return false, nil
	}
	if running {
		if err := c.startRuntime(e, plan); err != nil {
			return true, err
		}
	}
	return true, c.observe(e.ctx, running)
}

// SelectionCompiler may reuse a validated committed plan when only proxy
// selections changed. A nil plan requests ordinary preparation instead.
type SelectionCompiler interface {
	CompileSelection(context.Context, Input, Input, *RuntimePlan, uint64) (*RuntimePlan, error)
}

func selectionOnly(previous, next *RuntimePlan) bool {
	strip := func(plan *RuntimePlan) ([]byte, error) {
		var data map[string]json.RawMessage
		if err := json.Unmarshal(plan.Payload(), &data); err != nil {
			return nil, err
		}
		delete(data, "selected-map")
		delete(data, "closeConnectionsOnSelect")
		delete(data, "excludeSSIDs")
		delete(data, "suspendRules")
		if raw, ok := data["coreState"]; ok {
			var state map[string]json.RawMessage
			if err := json.Unmarshal(raw, &state); err != nil {
				return nil, err
			}
			delete(state, "current-profile-name")
			encoded, _ := json.Marshal(state)
			data["coreState"] = encoded
		}
		raw, _ := json.Marshal(data)
		return canonicalJSON(raw)
	}
	left, err := strip(previous)
	if err != nil {
		return false
	}
	right, err := strip(next)
	return err == nil && bytes.Equal(left, right)
}
func (c *runtimeCoordinator) trySelection(e *execution, previous Document, next *RuntimePlan, running bool) (bool, error) {
	updater, ok := c.engine.(SelectionAdapter)
	if !ok || previous.Applied == nil || previous.Applied.Running != running || next == nil || e.request.Method == "restart" {
		return false, nil
	}
	old, err := RestorePlan(previous.Applied.Plan)
	if err != nil {
		return false, err
	}
	if !selectionOnly(old, next) || c.residentDigest != old.Digest() {
		return false, nil
	}
	if err = c.current(e); err != nil {
		return true, err
	}
	c.residentDigest = ""
	if err = updater.ApplySelection(e.ctx, old, next); err != nil {
		return true, err
	}
	// Selection-only plans share node definitions, so prepared nodes match.
	c.adoptResidentPlan(old, next)
	var before, after struct {
		Selected map[string]string `json:"selected-map"`
		Close    bool              `json:"closeConnectionsOnSelect"`
	}
	_ = json.Unmarshal(old.Payload(), &before)
	_ = json.Unmarshal(next.Payload(), &after)
	if c.nodeOptions != nil {
		c.nodeSelected = maps.Clone(after.Selected)
		if running && !reflect.DeepEqual(before.Selected, after.Selected) {
			c.resetHeavyBackoff()
		}
	}
	c.publishNodes()
	if !reflect.DeepEqual(before.Selected, after.Selected) {
		if commands, ok := c.engine.(EngineCommandAdapter); ok {
			method := "connections.reset"
			if after.Close {
				method = "connections.close"
			}
			if err = commands.Command(e.ctx, EngineCommand{Method: method}); err != nil {
				return true, err
			}
		}
	}
	if err = c.current(e); err != nil {
		return true, err
	}
	return true, c.observe(e.ctx, running)
}

func liveSettingsOnly(previous, next *RuntimePlan) bool {
	keys := []string{"mode", "log-level", "tcp-concurrent", "unified-delay", "find-process-mode", "allow-lan", "mixed-port", "external-controller"}
	strip := func(plan *RuntimePlan) ([]byte, bool) {
		var payload map[string]json.RawMessage
		if json.Unmarshal(plan.Payload(), &payload) != nil {
			return nil, false
		}
		delete(payload, "excludeSSIDs")
		delete(payload, "suspendRules")
		var state struct {
			VPN struct {
				SystemProxy bool `json:"systemProxy"`
			} `json:"vpn-props"`
		}
		_ = json.Unmarshal(payload["coreState"], &state)
		for _, section := range []string{"config", "patch"} {
			var fields map[string]json.RawMessage
			if json.Unmarshal(payload[section], &fields) != nil {
				return nil, false
			}
			for _, key := range keys {
				// A system proxy endpoint is baked into VpnService.Builder.
				if key == "mixed-port" && state.VPN.SystemProxy {
					continue
				}
				delete(fields, key)
			}
			payload[section], _ = json.Marshal(fields)
		}
		raw, err := json.Marshal(payload)
		if err != nil {
			return nil, false
		}
		return raw, true
	}
	left, ok := strip(previous)
	if !ok {
		return false
	}
	right, ok := strip(next)
	return ok && bytes.Equal(left, right)
}
func (c *runtimeCoordinator) tryLiveSettings(e *execution, previous Document, next *RuntimePlan, running bool) (bool, error) {
	adapter, ok := c.engine.(LiveSettingsAdapter)
	if !ok || previous.Applied == nil || previous.Applied.Running != running || next == nil || e.request.Method == "restart" {
		return false, nil
	}
	old, err := RestorePlan(previous.Applied.Plan)
	if err != nil {
		return false, err
	}
	if !liveSettingsOnly(old, next) || c.residentDigest != old.Digest() {
		return false, nil
	}
	if err = c.current(e); err != nil {
		return true, err
	}
	c.residentDigest = ""
	if err = adapter.ApplyLiveSettings(e.ctx, old, next); err != nil {
		return true, err
	}
	// Live settings never touch node definitions.
	c.adoptResidentPlan(old, next)
	if running && c.nodeOptions != nil && planMode(old) != planMode(next) {
		c.resetHeavyBackoff()
	}
	if err = c.current(e); err != nil {
		return true, err
	}
	return true, c.observe(e.ctx, running)
}

func planMode(plan *RuntimePlan) string {
	if plan == nil {
		return ""
	}
	var payload struct {
		Config struct {
			Mode string `json:"mode"`
		} `json:"config"`
	}
	_ = json.Unmarshal(plan.Payload(), &payload)
	return payload.Config.Mode
}

// adoptResidentPlan records an in-place engine update whose plan keeps the
// node definitions of the resident plan.
func (c *runtimeCoordinator) adoptResidentPlan(old, next *RuntimePlan) {
	c.residentDigest = next.Digest()
	if c.nodesDigest == old.Digest() {
		c.nodesDigest = next.Digest()
	}
}
