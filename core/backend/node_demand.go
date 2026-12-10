package backend

import (
	"slices"
	"strings"
	"time"
)

const (
	heavyIdleTimeout         = 10 * time.Minute
	heavyDemandCheckInterval = 2 * time.Second
	heavyStartPollInterval   = 500 * time.Millisecond
	heavyProbeRetryInterval  = 2 * time.Second
)

// isHeavyNode reports whether a transport is a heavy external transport
// (olcrtc, stormdns, qwdtt, soar) with demand-managed sleep/wake by default.
func isHeavyNode(kind string) bool {
	switch kind {
	case "olcrtc", "stormdns", "qwdtt", "soar":
		return true
	default:
		return false
	}
}

// isDemandManaged reports whether a compiled node uses the automatic
// demand-driven sleep/wake lifecycle rather than staying always-on.
func isDemandManaged(plan NodePlan) bool {
	return isHeavyNode(plan.Type) && !plan.AlwaysOn
}

func heavyStartupTimeout(plan NodePlan) time.Duration {
	if plan.Type == "stormdns" || plan.Type == "qwdtt" {
		return 2 * time.Minute
	}
	if plan.Type == "soar" && plan.Metadata["soar-discover"] == "true" {
		return 2 * time.Minute
	}
	return 30 * time.Second
}

// wakeBackoff returns an exponential retry delay after consecutive wake
// failures: 15s -> 30s -> 1m -> 2m -> 5m.
func wakeBackoff(failures int) time.Duration {
	if failures <= 1 {
		return 15 * time.Second
	}
	delay := 15 * time.Second
	for i := 1; i < failures && delay < 5*time.Minute; i++ {
		delay *= 2
	}
	return min(delay, 5*time.Minute)
}

// HeavyNodeState summarizes one heavy node's live coordinator state for
// pure demand evaluation.
type HeavyNodeState struct {
	Awake     bool
	Running   bool
	Starting  bool
	InBackoff bool
}

// NodeDemand describes why a heavy node is currently demanded by mihomo's
// routing graph.
type NodeDemand struct {
	Needed   bool
	Explicit bool
	Probes   []GroupProbe
	Pins     map[string]string
}

func isBuiltinTarget(name string) bool {
	switch name {
	case "", "DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE":
		return true
	default:
		return false
	}
}

func graphRoots(graph RoutingGraph) []string {
	switch strings.ToLower(strings.TrimSpace(graph.Mode)) {
	case "direct":
		return nil
	case "global":
		if _, ok := graph.Groups["GLOBAL"]; ok {
			return []string{"GLOBAL"}
		}
		return graph.Roots
	default:
		return graph.Roots
	}
}

// ComputeNodeDemand walks mihomo's active routing graph from the roots active
// in graph.Mode and returns the set of heavy nodes needed right now.
func ComputeNodeDemand(
	graph RoutingGraph,
	selected map[string]string,
	heavy map[string]HeavyNodeState,
	hasNetwork bool,
) map[string]NodeDemand {
	demand := map[string]NodeDemand{}
	if len(heavy) == 0 {
		return demand
	}
	roots := graphRoots(graph)
	if len(roots) == 0 {
		return demand
	}

	addDemand := func(name string, explicit bool, probes []GroupProbe, pins map[string]string) {
		entry := demand[name]
		entry.Needed = true
		entry.Explicit = entry.Explicit || explicit
		for _, p := range probes {
			if !slices.Contains(entry.Probes, p) {
				entry.Probes = append(entry.Probes, p)
			}
		}
		if len(pins) > 0 {
			if entry.Pins == nil {
				entry.Pins = map[string]string{}
			}
			for g, target := range pins {
				entry.Pins[g] = target
			}
		}
		demand[name] = entry
	}

	var memberAliveOrWakeable func(name string, parentAlive map[string]bool, stack map[string]bool) (alive, wakeable bool)
	memberAliveOrWakeable = func(name string, parentAlive map[string]bool, stack map[string]bool) (bool, bool) {
		if isBuiltinTarget(name) {
			if parentAlive == nil {
				return true, false
			}
			v, ok := parentAlive[name]
			return !ok || v, false
		}
		if stack[name] {
			return false, false
		}
		stack[name] = true
		defer delete(stack, name)

		if st, isHeavy := heavy[name]; isHeavy {
			if st.Running {
				// Running heavy node: trust mihomo's AliveForTestUrl when known.
				if parentAlive != nil {
					if v, ok := parentAlive[name]; ok && !v {
						return false, false
					}
				}
				return true, false
			}
			if st.Starting {
				return false, true
			}
			return false, !st.Awake && !st.InBackoff && hasNetwork
		}

		// If this proxy depends on a dialer-proxy that is a sleeping/starting heavy node,
		// propagate its wakeability even when mihomo marked this leaf dead.
		if dialer := graph.DialerProxies[name]; dialer != "" {
			dAlive, dWakeable := memberAliveOrWakeable(dialer, nil, stack)
			if !dAlive {
				return false, dWakeable
			}
		}

		if g, isGroup := graph.Groups[name]; isGroup {
			// If mihomo already considers this group alive for the parent's testURL,
			// verify its active path isn't a sleeping/backoff heavy node with stale alive=true.
			groupReportedAlive := true
			if parentAlive != nil {
				if v, ok := parentAlive[name]; ok {
					groupReportedAlive = v
				}
			}
			switch strings.ToLower(g.Type) {
			case "selector":
				chosen := g.Now
				if chosen == "" {
					chosen = selected[name]
				}
				if chosen == "" {
					return false, false
				}
				cAlive, cWake := memberAliveOrWakeable(chosen, nil, stack)
				if !cAlive {
					return false, cWake
				}
				return groupReportedAlive, false
			case "fallback":
				pinned := g.Fixed
				if pinned == "" && slices.Contains(g.Members, selected[name]) {
					pinned = selected[name]
				}
				if pinned != "" {
					pAlive, pWake := memberAliveOrWakeable(pinned, g.Alive, stack)
					if pAlive {
						return groupReportedAlive, false
					}
					if pWake {
						return false, true
					}
				}
				for _, m := range g.Members {
					mAlive, mWake := memberAliveOrWakeable(m, g.Alive, stack)
					if mAlive {
						return groupReportedAlive, false
					}
					if mWake {
						return false, true
					}
				}
				return false, false
			case "url-test", "load-balance":
				anyAlive, anyWake := false, false
				for _, m := range g.Members {
					mAlive, mWake := memberAliveOrWakeable(m, g.Alive, stack)
					anyAlive = anyAlive || mAlive
					anyWake = anyWake || mWake
				}
				if anyAlive && groupReportedAlive {
					return true, false
				}
				return false, anyWake
			}
		}

		if parentAlive != nil {
			if v, ok := parentAlive[name]; ok {
				return v, false
			}
		}
		return true, false
	}

	var visit func(target string, explicit bool, probes []GroupProbe, pins map[string]string, stack map[string]bool)
	visit = func(target string, explicit bool, probes []GroupProbe, pins map[string]string, stack map[string]bool) {
		if isBuiltinTarget(target) || stack[target] {
			return
		}
		stack[target] = true
		defer delete(stack, target)

		if dialer := graph.DialerProxies[target]; dialer != "" {
			visit(dialer, explicit, probes, pins, stack)
		}

		if _, isHeavy := heavy[target]; isHeavy {
			addDemand(target, explicit, probes, pins)
			return
		}

		g, isGroup := graph.Groups[target]
		if !isGroup {
			return
		}

		switch strings.ToLower(g.Type) {
		case "selector":
			chosen := g.Now
			if chosen == "" {
				chosen = selected[target]
			}
			if chosen != "" {
				visit(chosen, true, probes, pins, stack)
			}
		case "url-test":
			pinned := g.Fixed
			if pinned == "" && slices.Contains(g.Members, selected[target]) {
				pinned = selected[target]
			}
			for _, member := range g.Members {
				memberProbes := appendGroupProbe(probes, GroupProbe{
					Proxy:          member,
					TestURL:        g.TestURL,
					ExpectedStatus: g.ExpectedStatus,
				})
				visit(member, explicit || (pinned != "" && member == pinned), memberProbes, pins, stack)
			}
		case "load-balance":
			for _, member := range g.Members {
				memberProbes := appendGroupProbe(probes, GroupProbe{
					Proxy:          member,
					TestURL:        g.TestURL,
					ExpectedStatus: g.ExpectedStatus,
				})
				visit(member, explicit, memberProbes, pins, stack)
			}
		case "fallback":
			pinned := g.Fixed
			if pinned == "" && slices.Contains(g.Members, selected[target]) {
				pinned = selected[target]
			}
			if pinned != "" {
				pAlive, pWake := memberAliveOrWakeable(pinned, g.Alive, map[string]bool{})
				// Explicit pin: wake even without HasNetwork if not in backoff
				// (directly or through a dialer-proxy chain).
				if !pAlive && !pWake && hasWakeableHeavyWithoutNetwork(graph, heavy, pinned) {
					pWake = true
				}
				if pAlive || pWake {
					memberProbes := appendGroupProbe(probes, GroupProbe{
						Proxy:          pinned,
						TestURL:        g.TestURL,
						ExpectedStatus: g.ExpectedStatus,
					})
					memberPins := clonePinsWith(pins, target, pinned)
					visit(pinned, true, memberProbes, memberPins, stack)
					return
				}
			}
			for _, member := range g.Members {
				mAlive, mWake := memberAliveOrWakeable(member, g.Alive, map[string]bool{})
				if mAlive || mWake {
					memberProbes := appendGroupProbe(probes, GroupProbe{
						Proxy:          member,
						TestURL:        g.TestURL,
						ExpectedStatus: g.ExpectedStatus,
					})
					visit(member, explicit, memberProbes, pins, stack)
					return
				}
			}
		}
	}

	for _, root := range roots {
		visit(root, false, nil, nil, map[string]bool{})
	}
	return demand
}

// ReachableFallbackGroups returns all fallback group names reachable from the
// active roots of graph (following only Now() on select groups).
func ReachableFallbackGroups(graph RoutingGraph, selected map[string]string) []string {
	roots := graphRoots(graph)
	if len(roots) == 0 {
		return nil
	}
	seen := map[string]bool{}
	var result []string
	var walk func(target string)
	walk = func(target string) {
		if isBuiltinTarget(target) || seen[target] {
			return
		}
		seen[target] = true
		g, ok := graph.Groups[target]
		if !ok {
			return
		}
		switch strings.ToLower(g.Type) {
		case "selector":
			chosen := g.Now
			if chosen == "" {
				chosen = selected[target]
			}
			walk(chosen)
		case "fallback":
			result = append(result, target)
			for _, m := range g.Members {
				walk(m)
			}
		case "url-test", "load-balance":
			for _, m := range g.Members {
				walk(m)
			}
		}
	}
	for _, root := range roots {
		walk(root)
	}
	return result
}

func appendGroupProbe(base []GroupProbe, probe GroupProbe) []GroupProbe {
	if probe.Proxy == "" {
		return base
	}
	if slices.Contains(base, probe) {
		return base
	}
	out := make([]GroupProbe, len(base)+1)
	copy(out, base)
	out[len(base)] = probe
	return out
}

func hasWakeableHeavyWithoutNetwork(graph RoutingGraph, heavy map[string]HeavyNodeState, target string) bool {
	seen := map[string]bool{}
	for name := target; name != "" && !seen[name]; name = graph.DialerProxies[name] {
		seen[name] = true
		if st, isHeavy := heavy[name]; isHeavy && !st.Awake && !st.InBackoff {
			return true
		}
	}
	return false
}

func clonePinsWith(base map[string]string, group, proxy string) map[string]string {
	out := make(map[string]string, len(base)+1)
	for k, v := range base {
		out[k] = v
	}
	out[group] = proxy
	return out
}
