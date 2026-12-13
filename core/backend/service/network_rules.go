package service

import (
	"encoding/json"
	"strings"

	"core/backend"
)

type networkScenarioRule struct {
	ID        string `json:"id"`
	Enabled   bool   `json:"enabled"`
	Transport string `json:"transport"`
	SSID      string `json:"ssid,omitempty"`
	Action    string `json:"action"`
	ProfileID string `json:"profileId,omitempty"`
	Group     string `json:"group,omitempty"`
	Proxy     string `json:"proxy,omitempty"`
}

func (a *App) evaluateNetworkRules(event backend.PlatformEvent) {
	if event.Kind != "network" || !event.Available {
		return
	}
	transport := strings.ToLower(strings.TrimSpace(event.Transport))
	ssid := strings.TrimSpace(event.SSID)
	if transport == "" || transport == "none" {
		return
	}
	key := transport + "|" + ssid + "|" + event.Scope
	a.networkRuleMu.Lock()
	if a.lastNetworkRuleKey == key {
		a.networkRuleMu.Unlock()
		return
	}
	a.lastNetworkRuleKey = key
	a.networkRuleMu.Unlock()

	catalog := a.profiles.Snapshot()
	raw := catalog.Settings["networkRules"]
	if len(raw) == 0 {
		return
	}
	var rules []networkScenarioRule
	if json.Unmarshal(raw, &rules) != nil || len(rules) == 0 {
		return
	}
	var currentProfileID string
	_ = json.Unmarshal(catalog.Settings["currentProfileId"], &currentProfileID)

	for _, rule := range rules {
		if !rule.Enabled {
			continue
		}
		ruleTransport := strings.ToLower(strings.TrimSpace(rule.Transport))
		if ruleTransport != "" && ruleTransport != "any" && ruleTransport != transport {
			continue
		}
		ruleSSID := strings.TrimSpace(rule.SSID)
		if ruleSSID != "" && ruleSSID != ssid {
			continue
		}
		switch strings.ToLower(strings.TrimSpace(rule.Action)) {
		case "profile":
			target := strings.TrimSpace(rule.ProfileID)
			if target == "" || target == currentProfileID {
				return
			}
			a.workers.Go(func() {
				_, _ = a.submitInternal("profile.select", map[string]any{"profileId": target})
			})
			return
		case "proxy":
			// Group names belong to the profile the rule was created for.
			if rule.ProfileID != currentProfileID {
				continue
			}
			group := strings.TrimSpace(rule.Group)
			proxy := strings.TrimSpace(rule.Proxy)
			if group == "" || proxy == "" {
				return
			}
			a.workers.Go(func() {
				_, _ = a.submitInternal("proxy.select", map[string]any{"group": group, "proxy": proxy})
			})
			return
		}
	}
}
