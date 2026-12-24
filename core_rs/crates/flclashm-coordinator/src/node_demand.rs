//! Pure routing-graph demand evaluation for demand-managed heavy external transports
//! (`olcrtc`, `stormdns`, `qwdtt`, `soar`).
//!
//! 1:1 behavioral port of `core/backend/node_demand.go`, validated against all 10
//! vectors in `spec/golden/coordinator/node_demand_and_reconcile.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use flclashm_compiler::{TransportKind, TransportSpec};
use serde::{Deserialize, Serialize};

/// Idle duration after which an undemanded heavy node with no active connections sleeps.
pub const HEAVY_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Interval between routing-graph demand checks while heavy nodes exist.
pub const HEAVY_DEMAND_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Poll interval while waiting for a heavy transport's local listener to open.
pub const HEAVY_START_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Retry interval for post-start proxy group probes on heavy transports.
pub const HEAVY_PROBE_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Returns `true` if `kind` is a heavy external transport managed on demand by default.
pub const fn is_heavy_node(kind: TransportKind) -> bool {
    matches!(
        kind,
        TransportKind::Olcrtc
            | TransportKind::Stormdns
            | TransportKind::Qwdtt
            | TransportKind::Soar
    )
}

/// Returns `true` if a compiled transport node uses automatic demand-driven sleep/wake.
pub const fn is_demand_managed(spec: &TransportSpec) -> bool {
    is_heavy_node(spec.kind) && !spec.always_on
}

/// Returns the startup timeout budget for a transport node.
pub fn heavy_startup_timeout(spec: &TransportSpec) -> Duration {
    if matches!(spec.kind, TransportKind::Stormdns | TransportKind::Qwdtt) {
        return Duration::from_secs(120);
    }
    if spec.kind == TransportKind::Soar
        && spec
            .metadata
            .get("soar-discover")
            .is_some_and(|v| v == "true")
    {
        return Duration::from_secs(120);
    }
    Duration::from_secs(30)
}

/// Exponential retry backoff after consecutive wake failures:
/// `15s -> 30s -> 1m -> 2m -> 5m`.
pub fn wake_backoff(failures: u32) -> Duration {
    const CAP: Duration = Duration::from_secs(5 * 60);
    if failures <= 1 {
        return Duration::from_secs(15);
    }
    let mut delay = Duration::from_secs(15);
    for _ in 1..failures {
        if delay >= CAP {
            break;
        }
        delay = delay.saturating_mul(2);
    }
    delay.min(CAP)
}

/// Snapshot of a single proxy group in the engine's live routing graph.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingGroup {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub now: String,
    #[serde(default)]
    pub fixed: String,
    #[serde(default)]
    pub test_url: String,
    #[serde(default)]
    pub expected_status: String,
    #[serde(default)]
    pub alive: BTreeMap<String, bool>,
}

/// Snapshot of the engine's live routing graph used for pure demand evaluation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingGraph {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub groups: BTreeMap<String, RoutingGroup>,
    #[serde(default)]
    pub dialer_proxies: BTreeMap<String, String>,
}

/// Live coordinator state of one heavy node supplied to [`compute_node_demand`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeavyNodeState {
    #[serde(default)]
    pub awake: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub starting: bool,
    #[serde(default)]
    pub in_backoff: bool,
}

/// Health probe inherited from an enclosing non-select proxy group.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupProbe {
    pub proxy: String,
    #[serde(default)]
    pub test_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub expected_status: String,
}

/// Demand evaluation result for one heavy transport node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDemand {
    pub needed: bool,
    pub explicit: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<GroupProbe>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pins: BTreeMap<String, String>,
}

fn is_builtin_target(name: &str) -> bool {
    matches!(
        name,
        "" | "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
    )
}

fn graph_roots(graph: &RoutingGraph) -> Vec<String> {
    match graph.mode.trim().to_ascii_lowercase().as_str() {
        "direct" => Vec::new(),
        "global" => {
            if graph.groups.contains_key("GLOBAL") {
                vec!["GLOBAL".to_owned()]
            } else {
                graph.roots.clone()
            }
        }
        _ => graph.roots.clone(),
    }
}

/// Pure demand computation over the engine's active routing graph.
///
/// Walks from the active roots for `graph.mode` and returns the exact set of
/// heavy external transport nodes needed right now, together with explicitness,
/// group probes, and fallback pins.
pub fn compute_node_demand(
    graph: &RoutingGraph,
    selected: &BTreeMap<String, String>,
    heavy: &BTreeMap<String, HeavyNodeState>,
    has_network: bool,
) -> BTreeMap<String, NodeDemand> {
    let mut demand: BTreeMap<String, NodeDemand> = BTreeMap::new();
    if heavy.is_empty() {
        return demand;
    }
    let roots = graph_roots(graph);
    if roots.is_empty() {
        return demand;
    }

    for root in &roots {
        let mut stack = BTreeSet::new();
        visit(
            graph,
            selected,
            heavy,
            has_network,
            root,
            false,
            &[],
            &BTreeMap::new(),
            &mut stack,
            &mut demand,
        );
    }
    demand
}

/// Returns all fallback group names reachable from the active roots of `graph`
/// (following only the active choice of `selector` groups).
pub fn reachable_fallback_groups(
    graph: &RoutingGraph,
    selected: &BTreeMap<String, String>,
) -> Vec<String> {
    let roots = graph_roots(graph);
    if roots.is_empty() {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for root in &roots {
        walk_fallback_groups(graph, selected, root, &mut seen, &mut result);
    }
    result
}

fn walk_fallback_groups(
    graph: &RoutingGraph,
    selected: &BTreeMap<String, String>,
    target: &str,
    seen: &mut BTreeSet<String>,
    result: &mut Vec<String>,
) {
    if is_builtin_target(target) || !seen.insert(target.to_owned()) {
        return;
    }
    let Some(group) = graph.groups.get(target) else {
        return;
    };
    match group.kind.to_ascii_lowercase().as_str() {
        "selector" => {
            let chosen = if !group.now.is_empty() {
                group.now.as_str()
            } else {
                selected.get(target).map(String::as_str).unwrap_or("")
            };
            walk_fallback_groups(graph, selected, chosen, seen, result);
        }
        "fallback" => {
            result.push(target.to_owned());
            for member in &group.members {
                walk_fallback_groups(graph, selected, member, seen, result);
            }
        }
        "url-test" | "load-balance" => {
            for member in &group.members {
                walk_fallback_groups(graph, selected, member, seen, result);
            }
        }
        _ => {}
    }
}

fn add_demand(
    demand: &mut BTreeMap<String, NodeDemand>,
    name: &str,
    explicit: bool,
    probes: &[GroupProbe],
    pins: &BTreeMap<String, String>,
) {
    let entry = demand.entry(name.to_owned()).or_default();
    entry.needed = true;
    entry.explicit = entry.explicit || explicit;
    for probe in probes {
        if !entry.probes.contains(probe) {
            entry.probes.push(probe.clone());
        }
    }
    for (group, target) in pins {
        entry.pins.insert(group.clone(), target.clone());
    }
}

fn member_alive_or_wakeable(
    graph: &RoutingGraph,
    selected: &BTreeMap<String, String>,
    heavy: &BTreeMap<String, HeavyNodeState>,
    has_network: bool,
    name: &str,
    parent_alive: Option<&BTreeMap<String, bool>>,
    stack: &mut BTreeSet<String>,
) -> (bool, bool) {
    if is_builtin_target(name) {
        let Some(alive_map) = parent_alive else {
            return (true, false);
        };
        let alive = alive_map.get(name).copied().unwrap_or(true);
        return (alive, false);
    }
    if !stack.insert(name.to_owned()) {
        return (false, false);
    }

    let result = (|| {
        if let Some(st) = heavy.get(name) {
            if st.running {
                if let Some(alive_map) = parent_alive
                    && let Some(&v) = alive_map.get(name)
                    && !v
                {
                    return (false, false);
                }
                return (true, false);
            }
            if st.starting {
                return (false, true);
            }
            return (false, !st.awake && !st.in_backoff && has_network);
        }

        if let Some(dialer) = graph.dialer_proxies.get(name)
            && !dialer.is_empty()
        {
            let (d_alive, d_wakeable) =
                member_alive_or_wakeable(graph, selected, heavy, has_network, dialer, None, stack);
            if !d_alive {
                return (false, d_wakeable);
            }
        }

        if let Some(group) = graph.groups.get(name) {
            let group_reported_alive = parent_alive
                .and_then(|map| map.get(name).copied())
                .unwrap_or(true);

            match group.kind.to_ascii_lowercase().as_str() {
                "selector" => {
                    let chosen = if !group.now.is_empty() {
                        group.now.as_str()
                    } else {
                        selected.get(name).map(String::as_str).unwrap_or("")
                    };
                    if chosen.is_empty() {
                        return (false, false);
                    }
                    let (c_alive, c_wake) = member_alive_or_wakeable(
                        graph,
                        selected,
                        heavy,
                        has_network,
                        chosen,
                        None,
                        stack,
                    );
                    if !c_alive {
                        return (false, c_wake);
                    }
                    return (group_reported_alive, false);
                }
                "fallback" => {
                    let pinned = resolve_pinned(group, selected.get(name));
                    if !pinned.is_empty() {
                        let (p_alive, p_wake) = member_alive_or_wakeable(
                            graph,
                            selected,
                            heavy,
                            has_network,
                            pinned,
                            Some(&group.alive),
                            stack,
                        );
                        if p_alive {
                            return (group_reported_alive, false);
                        }
                        if p_wake {
                            return (false, true);
                        }
                    }
                    for member in &group.members {
                        let (m_alive, m_wake) = member_alive_or_wakeable(
                            graph,
                            selected,
                            heavy,
                            has_network,
                            member,
                            Some(&group.alive),
                            stack,
                        );
                        if m_alive {
                            return (group_reported_alive, false);
                        }
                        if m_wake {
                            return (false, true);
                        }
                    }
                    return (false, false);
                }
                "url-test" | "load-balance" => {
                    let mut any_alive = false;
                    let mut any_wake = false;
                    for member in &group.members {
                        let (m_alive, m_wake) = member_alive_or_wakeable(
                            graph,
                            selected,
                            heavy,
                            has_network,
                            member,
                            Some(&group.alive),
                            stack,
                        );
                        any_alive = any_alive || m_alive;
                        any_wake = any_wake || m_wake;
                    }
                    if any_alive && group_reported_alive {
                        return (true, false);
                    }
                    return (false, any_wake);
                }
                _ => {}
            }
        }

        if let Some(alive_map) = parent_alive
            && let Some(&v) = alive_map.get(name)
        {
            return (v, false);
        }
        (true, false)
    })();

    stack.remove(name);
    result
}

#[allow(
    clippy::too_many_arguments,
    reason = "mirrors Go ComputeNodeDemand recursive visitor state"
)]
fn visit(
    graph: &RoutingGraph,
    selected: &BTreeMap<String, String>,
    heavy: &BTreeMap<String, HeavyNodeState>,
    has_network: bool,
    target: &str,
    explicit: bool,
    probes: &[GroupProbe],
    pins: &BTreeMap<String, String>,
    stack: &mut BTreeSet<String>,
    demand: &mut BTreeMap<String, NodeDemand>,
) {
    if is_builtin_target(target) || !stack.insert(target.to_owned()) {
        return;
    }

    if let Some(dialer) = graph.dialer_proxies.get(target)
        && !dialer.is_empty()
    {
        visit(
            graph,
            selected,
            heavy,
            has_network,
            dialer,
            explicit,
            probes,
            pins,
            stack,
            demand,
        );
    }

    if heavy.contains_key(target) {
        add_demand(demand, target, explicit, probes, pins);
        stack.remove(target);
        return;
    }

    let Some(group) = graph.groups.get(target) else {
        stack.remove(target);
        return;
    };

    match group.kind.to_ascii_lowercase().as_str() {
        "selector" => {
            let chosen = if !group.now.is_empty() {
                group.now.as_str()
            } else {
                selected.get(target).map(String::as_str).unwrap_or("")
            };
            if !chosen.is_empty() {
                visit(
                    graph,
                    selected,
                    heavy,
                    has_network,
                    chosen,
                    true,
                    probes,
                    pins,
                    stack,
                    demand,
                );
            }
        }
        "url-test" => {
            let pinned = resolve_pinned(group, selected.get(target));
            for member in &group.members {
                let member_probes = append_group_probe(
                    probes,
                    GroupProbe {
                        proxy: member.clone(),
                        test_url: group.test_url.clone(),
                        expected_status: group.expected_status.clone(),
                    },
                );
                let member_explicit = explicit || (!pinned.is_empty() && member == pinned);
                visit(
                    graph,
                    selected,
                    heavy,
                    has_network,
                    member,
                    member_explicit,
                    &member_probes,
                    pins,
                    stack,
                    demand,
                );
            }
        }
        "load-balance" => {
            for member in &group.members {
                let member_probes = append_group_probe(
                    probes,
                    GroupProbe {
                        proxy: member.clone(),
                        test_url: group.test_url.clone(),
                        expected_status: group.expected_status.clone(),
                    },
                );
                visit(
                    graph,
                    selected,
                    heavy,
                    has_network,
                    member,
                    explicit,
                    &member_probes,
                    pins,
                    stack,
                    demand,
                );
            }
        }
        "fallback" => {
            let pinned = resolve_pinned(group, selected.get(target));
            if !pinned.is_empty() {
                let (p_alive, mut p_wake) = member_alive_or_wakeable(
                    graph,
                    selected,
                    heavy,
                    has_network,
                    pinned,
                    Some(&group.alive),
                    &mut BTreeSet::new(),
                );
                if !p_alive && !p_wake && has_wakeable_heavy_without_network(graph, heavy, pinned) {
                    p_wake = true;
                }
                if p_alive || p_wake {
                    let member_probes = append_group_probe(
                        probes,
                        GroupProbe {
                            proxy: pinned.to_owned(),
                            test_url: group.test_url.clone(),
                            expected_status: group.expected_status.clone(),
                        },
                    );
                    let mut member_pins = pins.clone();
                    member_pins.insert(target.to_owned(), pinned.to_owned());
                    visit(
                        graph,
                        selected,
                        heavy,
                        has_network,
                        pinned,
                        true,
                        &member_probes,
                        &member_pins,
                        stack,
                        demand,
                    );
                    stack.remove(target);
                    return;
                }
            }
            for member in &group.members {
                let (m_alive, m_wake) = member_alive_or_wakeable(
                    graph,
                    selected,
                    heavy,
                    has_network,
                    member,
                    Some(&group.alive),
                    &mut BTreeSet::new(),
                );
                if m_alive || m_wake {
                    let member_probes = append_group_probe(
                        probes,
                        GroupProbe {
                            proxy: member.clone(),
                            test_url: group.test_url.clone(),
                            expected_status: group.expected_status.clone(),
                        },
                    );
                    visit(
                        graph,
                        selected,
                        heavy,
                        has_network,
                        member,
                        explicit,
                        &member_probes,
                        pins,
                        stack,
                        demand,
                    );
                    stack.remove(target);
                    return;
                }
            }
        }
        _ => {}
    }

    stack.remove(target);
}

fn resolve_pinned<'a>(group: &'a RoutingGroup, selected: Option<&'a String>) -> &'a str {
    if !group.fixed.is_empty() {
        return group.fixed.as_str();
    }
    if let Some(sel) = selected
        && group.members.iter().any(|m| m == sel)
    {
        return sel.as_str();
    }
    ""
}

fn append_group_probe(base: &[GroupProbe], probe: GroupProbe) -> Vec<GroupProbe> {
    if probe.proxy.is_empty() || base.contains(&probe) {
        return base.to_vec();
    }
    let mut out = Vec::with_capacity(base.len() + 1);
    out.extend_from_slice(base);
    out.push(probe);
    out
}

fn has_wakeable_heavy_without_network(
    graph: &RoutingGraph,
    heavy: &BTreeMap<String, HeavyNodeState>,
    target: &str,
) -> bool {
    let mut seen = BTreeSet::new();
    let mut current = target;
    while !current.is_empty() && seen.insert(current) {
        if let Some(st) = heavy.get(current)
            && !st.awake
            && !st.in_backoff
        {
            return true;
        }
        current = graph
            .dialer_proxies
            .get(current)
            .map(String::as_str)
            .unwrap_or("");
    }
    false
}
