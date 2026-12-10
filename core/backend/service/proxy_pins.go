package service

import (
	"context"
	"encoding/json"
	"time"

	"core/backend/compile"
	"core/backend/profiles"
)

// A pin may disappear inside mihomo after health checks. Persist that decision
// only for the exact applied input; an overlapping user choice wins by CAS.
func (a *App) reconcileProxyPins(ctx context.Context, read func(context.Context) (map[string]string, error)) {
	snapshot := a.runtime.Snapshot()
	if !snapshot.AppliedRunning || snapshot.Generation != snapshot.AppliedGeneration {
		return
	}
	plan, input, err := a.runtime.Applied()
	if err != nil || plan == nil || plan.Generation() != snapshot.AppliedGeneration {
		return
	}
	var captured compile.Input
	var prepared compile.Prepared
	if json.Unmarshal(input, &captured) != nil || captured.Profile == nil || json.Unmarshal(plan.Payload(), &prepared) != nil {
		return
	}
	catalog := a.profiles.Snapshot()
	var current string
	_ = json.Unmarshal(catalog.Settings["currentProfileId"], &current)
	if current != captured.Profile.ID {
		return
	}
	record, err := a.profiles.Get(current)
	if err != nil {
		return
	}
	selected := map[string]string{}
	_ = json.Unmarshal(record.Metadata["selectedMap"], &selected)
	fixed, err := read(ctx)
	if err != nil {
		return
	}
	unready := map[string]bool{}
	for _, node := range snapshot.Nodes {
		if !node.Awake || node.State == "sleeping" || node.State == "starting" {
			unready[node.Name] = true
		}
	}
	dialers := map[string]string{}
	if proxies, ok := prepared.Config["proxies"].([]any); ok {
		for _, entry := range proxies {
			item, ok := entry.(map[string]any)
			if !ok {
				continue
			}
			name, _ := item["name"].(string)
			dialer, _ := item["dialer-proxy"].(string)
			if name != "" && dialer != "" {
				dialers[name] = dialer
			}
		}
	}
	dependsOnUnready := func(target string) bool {
		seen := map[string]bool{}
		for name := target; name != "" && !seen[name]; name = dialers[name] {
			seen[name] = true
			if unready[name] {
				return true
			}
		}
		return false
	}
	changed := false
	for group, pin := range selected {
		if pin == "" || prepared.Selected[group] != pin {
			continue
		}
		// Keep pins targeting sleeping/starting external nodes (directly or
		// through dialer-proxy) until the node finishes waking up; once the
		// node is running, let mihomo's fallback failover clear the pin.
		if dependsOnUnready(pin) {
			continue
		}
		if value, ok := fixed[group]; ok && value == "" {
			delete(selected, group)
			changed = true
		}
	}
	if !changed || a.runtime.Snapshot().Generation != snapshot.Generation || a.profiles.Snapshot().Revision != catalog.Revision {
		return
	}
	if _, err = a.profiles.UpdateMetadata(ctx, current, profiles.Object{"selectedMap": jsonValue(selected)}, record.Revision); err != nil {
		return
	}
	_, _ = a.applyCurrent(newID("reconcile-pins"), false)
	a.publish()
}

func (a *App) watchProxyPins(read func(context.Context) (map[string]string, error)) {
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-a.ctx.Done():
			return
		case <-ticker.C:
			a.reconcileProxyPins(a.ctx, read)
		}
	}
}
