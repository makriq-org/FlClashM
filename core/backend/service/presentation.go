package service

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"net/url"
	"strings"
	"time"
	"unicode/utf8"

	"core/backend"
	"core/backend/authoring"
	"core/backend/profiles"
)

// Presentation is a read-only projection for native notifications, tiles and
// widgets. Reading it never starts, repairs or changes a runtime.
type Presentation struct {
	RequiresVPN       bool              `json:"requiresVpn"`
	HasActiveProfile  bool              `json:"hasActiveProfile"`
	Mode              string            `json:"mode"`
	GlobalModeEnabled bool              `json:"globalModeEnabled"`
	NotificationTitle string            `json:"notificationTitle"`
	AppliedGeneration uint64            `json:"appliedGeneration"`
	ThemeMode         string            `json:"themeMode,omitempty"`
	PureBlack         bool              `json:"pureBlack,omitempty"`
	Runtime           *backend.Snapshot `json:"runtime,omitempty"`
}

func (a *App) Presentation() Presentation {
	var selected string
	_ = json.Unmarshal(a.profiles.Setting("currentProfileId"), &selected)
	rt := a.runtime.Snapshot()
	var theme struct {
		ThemeMode string `json:"themeMode"`
		PureBlack bool   `json:"pureBlack"`
	}
	_ = json.Unmarshal(a.profiles.Setting("themeProps"), &theme)
	value := Presentation{
		RequiresVPN:       a.requiresVPN(),
		Mode:              "rule",
		GlobalModeEnabled: true,
		NotificationTitle: "FlClashM",
		AppliedGeneration: rt.AppliedGeneration,
		ThemeMode:         theme.ThemeMode,
		PureBlack:         theme.PureBlack,
		Runtime:           &rt,
	}
	var metadata profiles.Object
	if selected != "" {
		if record, err := a.profiles.Metadata(selected); err == nil {
			value.HasActiveProfile = true
			metadata = record.Metadata
		}
	}
	var patch struct {
		Mode string `json:"mode"`
	}
	_ = json.Unmarshal(a.profiles.Setting("patchClashConfig"), &patch)
	if patch.Mode != "" {
		value.Mode = patch.Mode
	}
	var headers map[string]string
	_ = json.Unmarshal(metadata["providerHeaders"], &headers)
	value.GlobalModeEnabled = !profiles.ProviderSpecial(headers, "noglobal")
	if !value.GlobalModeEnabled && strings.EqualFold(value.Mode, "global") {
		value.Mode = "rule"
	}
	a.presentationMu.Lock()
	if a.presentationGeneration != value.AppliedGeneration {
		plan, input, err := a.runtime.Applied()
		if err == nil && plan != nil {
			var captured struct {
				Profile *struct {
					ID       string          `json:"id"`
					Metadata profiles.Object `json:"metadata"`
				} `json:"profile"`
			}
			var prepared struct {
				Config struct {
					Mode   string `json:"mode"`
					Groups []struct {
						Name string `json:"name"`
					} `json:"proxy-groups"`
					Rules    []string            `json:"rules"`
					SubRules map[string][]string `json:"sub-rules"`
				} `json:"config"`
				Selected map[string]string `json:"selected-map"`
			}
			if json.Unmarshal(input, &captured) == nil && json.Unmarshal(plan.Payload(), &prepared) == nil {
				title := "FlClashM"
				group := ""
				if captured.Profile != nil {
					title = captured.Profile.ID
					var label string
					_ = json.Unmarshal(captured.Profile.Metadata["label"], &label)
					if label != "" {
						title = label
					}
					var appliedHeaders map[string]string
					_ = json.Unmarshal(captured.Profile.Metadata["providerHeaders"], &appliedHeaders)
					decode := func(key string) string { return decodeProviderHeader(profiles.ProviderHeader(appliedHeaders, key)) }
					if service := decode("servicename"); service != "" {
						title = service
					}
					group = decode("serverinfo")
				}
				a.presentationTitle = title
				a.presentationMode = prepared.Config.Mode
				a.presentationSelected = prepared.Selected
				a.presentationGlobalRule = presentationUsesGlobal(prepared.Config.Rules, prepared.Config.SubRules)
				a.presentationGroups = nil
				if group != "" {
					a.presentationGroups = append(a.presentationGroups, group)
				}
				a.presentationGroups = append(a.presentationGroups, "GLOBAL")
				for _, g := range prepared.Config.Groups {
					a.presentationGroups = append(a.presentationGroups, g.Name)
				}
				a.presentationGeneration = value.AppliedGeneration
			}
		}
	}
	hasPresentation := a.presentationGeneration != 0
	title := a.presentationTitle
	mode := a.presentationMode
	groups := append([]string(nil), a.presentationGroups...)
	savedSelected := a.presentationSelected
	globalRule := a.presentationGlobalRule
	a.presentationMu.Unlock()

	if hasPresentation {
		value.NotificationTitle = title
		if mode != "" {
			value.Mode = mode
		}
		actual := map[string]string{}
		if a.inspection != nil && !strings.EqualFold(value.Mode, "direct") {
			ctx, cancel := context.WithTimeout(a.ctx, time.Second)
			if fast, ok := a.inspection.(backend.GroupSelectionsInspector); ok {
				if live, err := fast.GroupSelections(ctx, groups); err == nil {
					actual = live
				}
			} else if graph, err := a.inspection.RoutingGraph(ctx); err == nil {
				for _, group := range groups {
					if g, ok := graph.Groups[group]; ok && g.Now != "" {
						actual[group] = g.Now
					}
				}
			}
			cancel()
		}
		for _, group := range groups {
			// A retained GLOBAL selection is relevant only in global mode or
			// when applied rules route to it. Direct mode has no proxy node.
			switch strings.ToLower(value.Mode) {
			case "direct":
				continue
			case "global":
				if group != "GLOBAL" {
					continue
				}
			default:
				if group == "GLOBAL" && !globalRule {
					continue
				}
			}
			name := actual[group]
			if name == "" {
				name = savedSelected[group]
			}
			seen := map[string]bool{}
			for name != "" && !seen[name] {
				seen[name] = true
				next := actual[name]
				if next == "" {
					next = savedSelected[name]
				}
				if next == "" {
					break
				}
				name = next
			}
			if name != "" && name != "DIRECT" && name != "REJECT" {
				value.NotificationTitle += " / " + name
				break
			}
		}
	}
	return value
}

// presentationUsesGlobal follows rule targets and reachable sub-rules, keeping
// unused sections and payloads containing the word GLOBAL out of the projection.
func presentationUsesGlobal(rules []string, subRules map[string][]string) bool {
	pending := append([]string(nil), rules...)
	seen := map[string]bool{}
	for len(pending) > 0 {
		line := pending[len(pending)-1]
		pending = pending[:len(pending)-1]
		rule, err := authoring.ParseRule(line)
		if err != nil {
			continue
		}
		if authoring.Action(rule) == "SUB-RULE" {
			name := authoring.String(rule, "subRule")
			if !seen[name] {
				seen[name] = true
				pending = append(pending, subRules[name]...)
			}
		} else if authoring.String(rule, "ruleTarget") == "GLOBAL" {
			return true
		}
	}
	return false
}

func (a *App) requiresVPN() bool {
	var props struct {
		Enable *bool `json:"enable"`
	}
	_ = json.Unmarshal(a.profiles.Setting("vpnProps"), &props)
	return props.Enable == nil || *props.Enable
}

// Headers historically accepted base64 (including URL-safe/padding-less forms)
// and fell back to the literal text when it was not valid UTF-8 base64.
func decodeProviderHeader(raw string) string {
	raw = strings.TrimSpace(raw)
	normalized, err := url.PathUnescape(raw)
	if err != nil {
		normalized = raw
	}
	for _, encoding := range []*base64.Encoding{base64.StdEncoding, base64.RawStdEncoding, base64.URLEncoding, base64.RawURLEncoding} {
		decoded, err := encoding.DecodeString(normalized)
		if err == nil && utf8.Valid(decoded) {
			return strings.TrimSpace(string(decoded))
		}
	}
	return raw
}
