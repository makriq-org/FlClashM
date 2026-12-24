package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"sync/atomic"

	"core/isolation"
	"core/state"
)

// activeIsolationGuard is the policy installed for the running TUN. It is nil
// while the VPN is down so stale hooks cannot keep enforcing a previous mode.
var activeIsolationGuard atomic.Pointer[isolation.Guard]

// isolationPolicy reads the mode and app access policy from CurrentState.
// The caller holds runLock.
func isolationPolicy() isolation.Policy {
	mode, ok := isolation.ParseMode(state.CurrentState.AppIsolation.Mode)
	if !ok {
		mode = isolation.Default
	}
	policy := isolation.Policy{Mode: mode}
	if access := state.CurrentState.VpnProps.AccessControl; access != nil && access.Enable {
		// Clone slices so later in-place JSON unmarshals into CurrentState
		// cannot mutate slices read concurrently by the TUN packet path.
		policy.Access = isolation.Access{
			Enabled:     true,
			HasAppRules: state.CurrentState.AppIsolation.HasAppRules,
			AcceptMode:  access.Mode == "acceptSelected",
			Accept:      slices.Clone(access.AcceptList),
			Reject:      slices.Clone(access.RejectList),
		}
	}
	return policy
}

// refreshIsolationPolicy applies a newly committed CoreState to the live guard.
func refreshIsolationPolicy() {
	if guard := activeIsolationGuard.Load(); guard != nil {
		guard.Update(isolationPolicy())
	}
}

// isolationOptions reports the compiled policy and how the running guard is
// applying it. Caller holds runLock.
func isolationOptions(capability string) *state.AppIsolationOptions {
	mode := state.CurrentState.AppIsolation.Mode
	if parsed, ok := isolation.ParseMode(mode); ok {
		mode = string(parsed)
	} else {
		mode = string(isolation.Default)
	}
	source := state.CurrentState.AppIsolation.Source
	if source == "" {
		source = "default"
	}
	options := &state.AppIsolationOptions{
		ProfileID:   state.CurrentState.AppIsolation.ProfileID,
		Mode:        mode,
		Source:      source,
		HasAppRules: state.CurrentState.AppIsolation.HasAppRules,
		Capability:  capability,
	}
	guard := activeIsolationGuard.Load()
	if guard == nil {
		switch {
		case mode == string(isolation.Off):
			options.Status = "off"
		case capability == "none":
			options.Status = "unavailable"
			options.Detail = "connection owner lookup is unavailable"
		default:
			options.Status = "inactive"
		}
		return options
	}
	stats := guard.Stats()
	options.Capability = stats.Capability
	switch {
	case stats.Mode == isolation.Off:
		options.Status = "off"
	case stats.Capability == "none":
		options.Status = "unavailable"
		options.Detail = "connection owner lookup is unavailable"
	case stats.Failures > 0:
		options.Status = "degraded"
		options.Detail = stats.LastError
	case stats.Capability == "procfs":
		options.Status = "limited"
		options.Detail = "owner lookup uses /proc/net on this Android version"
	default:
		// Concord currently exposes process-owner lookup callbacks for routing
		// rules, while per-flow Android app-isolation enforcement hooks are
		// pending in the Concord host policy API. Report unavailable (which
		// displays Detail in the UI warning) rather than claiming applied or
		// reusing procfs's limited message.
		options.Status = "unavailable"
		options.Detail = "app isolation enforcement is pending Concord host policy hook"
	}
	return options
}

// ownerAnswer is the JSON contract of the Android connection-owner callback.
type ownerAnswer struct {
	UID      *int     `json:"uid"`
	Packages []string `json:"packages"`
	Unknown  bool     `json:"unknown"`
	Error    string   `json:"error"`
}

// parseOwnerAnswer converts one callback answer into an Owner. Malformed
// answers fail as errors rather than looking like UID 0 (root).
func parseOwnerAnswer(raw string) (isolation.Owner, error) {
	var answer ownerAnswer
	if err := json.Unmarshal([]byte(raw), &answer); err != nil {
		return isolation.Owner{}, fmt.Errorf("connection owner answer: %w", err)
	}
	if answer.Error != "" {
		return isolation.Owner{}, errors.New(answer.Error)
	}
	if answer.Unknown {
		return isolation.Owner{Known: false}, nil
	}
	if answer.UID == nil {
		return isolation.Owner{}, errors.New("connection owner answer has no uid")
	}
	if *answer.UID < 0 {
		return isolation.Owner{Known: false}, nil
	}
	if answer.Packages == nil {
		return isolation.Owner{}, errors.New("connection owner answer has no package list")
	}
	return isolation.Owner{Known: true, UID: *answer.UID, Packages: answer.Packages}, nil
}
