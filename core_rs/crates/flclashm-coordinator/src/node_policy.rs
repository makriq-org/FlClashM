//! Node lifecycle policy, ByeDPI strategy selection cache, and demand reconciliation.
//!
//! Mirrors `core/backend/node_policy.go`, `node_reconcile.go`, and `node_strategy.go`.

use std::collections::BTreeMap;
use std::time::Duration;

use flclashm_api::{NodeSnapshot, RuntimeState};
use flclashm_compiler::{TransportKind, TransportSpec};
use serde::{Deserialize, Serialize};

use crate::node_demand::{
    GroupProbe, HEAVY_IDLE_TIMEOUT, HeavyNodeState, RoutingGraph, compute_node_demand,
    is_demand_managed, wake_backoff,
};
use crate::store::PersistedNodeState;

/// Cached automatic strategy selection outcome for a ByeDPI node in one network scope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyCache {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default)]
    pub checked_at_ms: i64,
    #[serde(default)]
    pub last_failure_at_ms: i64,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub selection_revision: u32,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub next_index: usize,
}

/// Read-only runtime diagnostics for a single built-in external transport node.
/// Never exposes credentials, tokens, or file contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDetails {
    pub node_id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub display_type: String,
    pub state: RuntimeState,
    pub awake: bool,
    pub always_on: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub strategy: String,
    #[serde(default)]
    pub strategy_verified: bool,
    #[serde(default)]
    pub strategy_partial: bool,
    #[serde(default)]
    pub selection_pending: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub network_scope: String,
    #[serde(default)]
    pub can_reselect: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Filters node metadata so only safe display/diagnostic keys are exposed.
pub fn safe_node_metadata(meta: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in meta {
        if v.is_empty() {
            continue;
        }
        if k == "soar-discover" || k == "depends-on-system-dns" || k.starts_with("display-") {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Exponential backoff for ByeDPI strategy selection retries.
pub fn strategy_retry_backoff(failures: u32, base: Duration) -> Duration {
    const CAP: Duration = Duration::from_secs(30 * 60);
    if failures <= 1 {
        return base.min(CAP);
    }
    let mut delay = base;
    for _ in 1..failures {
        if delay >= CAP {
            break;
        }
        delay = delay.saturating_mul(2);
    }
    delay.min(CAP)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoStrategy {
    mode: String,
    fallback_args: String,
    pub strategies: Vec<String>,
    pub strategy_test: StrategyTest,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct StrategyTest {
    pub urls: Vec<String>,
}

/// Live coordinator tracking entry for one compiled external transport node.
#[derive(Clone, Debug)]
pub struct NodeRuntime {
    pub spec: TransportSpec,
    pub awake: bool,
    pub observed: RuntimeState,
    pub starting: bool,
    pub ready_deadline_ms: i64,
    pub wake_failures: u32,
    pub restart_failures: u32,
    pub retry_until_ms: Option<i64>,
    pub idle_since_ms: Option<i64>,
    pub pending_explicit: bool,
    pub pending_probes: Vec<GroupProbe>,
    pub(crate) health_check: Option<tokio::sync::watch::Receiver<bool>>,
    pub pending_pins: BTreeMap<String, String>,
    pub strategy: String,
    pub(crate) selection: Option<AutoStrategy>,
    // Isolated probes leave the serving process up. Switching reuses its port,
    // so we stop and relaunch it, retaining the old strategy for rollback
    // until the replacement listener is ready.
    pub(crate) pending_strategy: Option<String>,
    pub(crate) probe_attempts: usize,
    previous_networks: Vec<(String, StrategyCache)>,
    pub cache: StrategyCache,
    pub scope: String,
    pub selection_pending: bool,
}

impl NodeRuntime {
    pub fn from_spec(spec: TransportSpec) -> Self {
        let demand_managed = is_demand_managed(&spec);
        let selection = (spec.kind == TransportKind::Byedpi)
            .then(|| {
                spec.files
                    .values()
                    .find_map(|body| serde_json::from_str::<AutoStrategy>(body).ok())
            })
            .flatten()
            .filter(|s| {
                s.mode == "auto" && !s.strategies.is_empty() && !s.strategy_test.urls.is_empty()
            });
        Self {
            spec,
            awake: !demand_managed,
            observed: if demand_managed {
                RuntimeState::Sleeping
            } else {
                RuntimeState::Stopped
            },
            starting: false,
            ready_deadline_ms: 0,
            wake_failures: 0,
            restart_failures: 0,
            retry_until_ms: None,
            idle_since_ms: None,
            pending_explicit: false,
            pending_probes: Vec::new(),
            health_check: None,
            pending_pins: BTreeMap::new(),
            strategy: selection
                .as_ref()
                .map(|s| s.fallback_args.clone())
                .unwrap_or_default(),
            selection,
            pending_strategy: None,
            probe_attempts: 0,
            previous_networks: Vec::new(),
            cache: StrategyCache::default(),
            scope: String::new(),
            selection_pending: false,
        }
    }

    /// Keep the last successful candidate per physical network for this plan.
    /// On return, retry it first before changing the serving process.
    pub(crate) fn select_network(&mut self, scope: String, now_ms: i64) {
        if scope == self.scope {
            return;
        }
        let cached = self
            .previous_networks
            .iter()
            .position(|(key, _)| *key == scope)
            .map(|idx| self.previous_networks.remove(idx).1)
            .filter(|c| now_ms.saturating_sub(c.checked_at_ms) < 7 * 86_400_000);
        if !self.scope.is_empty() && self.cache.verified {
            self.previous_networks.push((
                std::mem::take(&mut self.scope),
                std::mem::take(&mut self.cache),
            ));
            if self.previous_networks.len() > 15 {
                self.previous_networks.remove(0);
            }
        }
        self.scope = scope;
        self.probe_attempts = 0;
        self.cache = StrategyCache {
            next_index: cached.map_or(0, |c| c.next_index),
            ..Default::default()
        };
    }

    pub(crate) fn can_reselect(&self) -> bool {
        self.selection.is_some()
            && self.awake
            && !self.starting
            && !self.selection_pending
            && self.pending_strategy.is_none()
    }

    pub fn to_snapshot(&self) -> NodeSnapshot {
        NodeSnapshot {
            node_id: self.spec.node_id.clone(),
            name: self.spec.name.clone(),
            kind: Some(self.spec.kind.as_str().to_owned()),
            state: if self.starting {
                RuntimeState::Starting
            } else {
                self.observed
            },
            awake: self.awake,
            strategy_verified: self.cache.verified,
            selection_pending: self.selection_pending,
            can_reselect: self.can_reselect(),
        }
    }

    pub fn to_details(&self) -> NodeDetails {
        NodeDetails {
            node_id: self.spec.node_id.clone(),
            name: self.spec.name.clone(),
            kind: self.spec.kind.as_str().to_owned(),
            display_type: self.spec.kind.display_name().to_owned(),
            state: if self.starting {
                RuntimeState::Starting
            } else {
                self.observed
            },
            awake: self.awake,
            always_on: self.spec.always_on,
            strategy: self.strategy.clone(),
            strategy_verified: self.cache.verified,
            strategy_partial: self.cache.partial,
            selection_pending: self.selection_pending,
            network_scope: self.scope.clone(),
            can_reselect: self.can_reselect(),
            metadata: safe_node_metadata(&self.spec.metadata),
        }
    }
}

/// Reconciliation actions computed from live routing graph demand and node states.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcilePlan {
    pub wake: Vec<String>,
    pub sleep: Vec<String>,
}

/// Pure node reconciler tracking all compiled nodes for the active plan.
#[derive(Clone, Debug, Default)]
pub struct NodePolicyTable {
    pub(crate) nodes: BTreeMap<String, NodeRuntime>,
    order: Vec<String>,
    strategy_cursor: usize,
    selected: BTreeMap<String, String>,
}

impl NodePolicyTable {
    /// Installs a newly prepared set of transport specs and initial proxy selections.
    pub fn prepare(&mut self, specs: &[TransportSpec], selected: BTreeMap<String, String>) {
        self.nodes.clear();
        self.order.clear();
        self.strategy_cursor = 0;
        self.selected = selected;
        for spec in specs {
            if !self.nodes.contains_key(&spec.node_id) {
                self.order.push(spec.node_id.clone());
                self.nodes
                    .insert(spec.node_id.clone(), NodeRuntime::from_spec(spec.clone()));
            }
        }
    }

    /// Give each eligible node one probe per turn, even during long failed scans.
    pub(crate) fn next_strategy_node(&mut self, scope: &str, now: i64) -> Option<&mut NodeRuntime> {
        let count = self.order.len();
        let index = (self.strategy_cursor..count)
            .chain(0..self.strategy_cursor)
            .find(|&index| {
                let n = &self.nodes[&self.order[index]];
                if n.selection.is_none() || n.starting || n.observed != RuntimeState::Running {
                    return false;
                }
                let cache = &n.cache;
                n.scope != scope
                    || n.selection_pending
                    || if cache.verified {
                        now.saturating_sub(cache.checked_at_ms) >= 86_400_000
                    } else {
                        cache.failures == 0
                            || now.saturating_sub(cache.last_failure_at_ms)
                                >= strategy_retry_backoff(cache.failures, Duration::from_secs(300))
                                    .as_millis() as i64
                    }
            })?;
        self.strategy_cursor = (index + 1) % count;
        self.nodes.get_mut(&self.order[index])
    }

    /// Updates user proxy selections (`selected-map`).
    pub fn set_selected(&mut self, selected: BTreeMap<String, String>) {
        self.selected = selected;
    }

    /// Resets wake failure backoff on all demand-managed heavy nodes (e.g. after network change).
    pub fn reset_heavy_backoff(&mut self) {
        for node in self.nodes.values_mut() {
            if is_demand_managed(&node.spec) {
                node.wake_failures = 0;
                node.retry_until_ms = None;
            }
        }
    }

    /// Marks all nodes stopped and clears pending demand metadata.
    pub fn mark_all_stopped(&mut self) {
        for node in self.nodes.values_mut() {
            node.awake = false;
            node.starting = false;
            node.observed = RuntimeState::Stopped;
            node.pending_strategy = None;
            node.selection_pending = false;
            node.retry_until_ms = None;
            node.idle_since_ms = None;
            node.health_check = None;
            node.pending_probes.clear();
            node.pending_pins.clear();
            node.pending_explicit = false;
        }
    }

    /// Records a wake failure on `node_id` and schedules exponential backoff.
    pub fn record_wake_failure(&mut self, node_id: &str, now_ms: i64) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.awake = false;
            node.starting = false;
            node.observed = RuntimeState::Degraded;
            node.selection_pending = false;
            node.wake_failures = node.wake_failures.saturating_add(1);
            let backoff_ms =
                i64::try_from(wake_backoff(node.wake_failures).as_millis()).unwrap_or(i64::MAX);
            if node.pending_strategy.take().is_some() {
                // Retry the last serving strategy immediately. A failure of that
                // launch uses normal process backoff, preventing a restart loop.
                node.cache = StrategyCache {
                    failures: 1,
                    last_failure_at_ms: now_ms,
                    ..Default::default()
                };
                node.wake_failures = 0;
                node.retry_until_ms = None;
            } else {
                node.retry_until_ms = Some(now_ms.saturating_add(backoff_ms));
            }
            node.health_check = None;
            node.pending_probes.clear();
            node.pending_pins.clear();
            node.pending_explicit = false;
        }
    }

    /// Marks `node_id` as running and resets its failure counters.
    pub fn mark_running(&mut self, node_id: &str) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.awake = true;
            node.starting = false;
            node.observed = RuntimeState::Running;
            if let Some(strategy) = node.pending_strategy.take() {
                node.strategy = strategy;
                node.cache.verified = true;
                node.selection_pending = false;
            }
            node.health_check = None;
            node.pending_probes.clear();
            node.pending_pins.clear();
            node.pending_explicit = false;
            node.wake_failures = 0;
            node.restart_failures = 0;
            node.retry_until_ms = None;
            node.idle_since_ms = None;
        }
    }

    /// Marks `node_id` as degraded (process exited unexpectedly).
    pub fn mark_degraded(&mut self, node_id: &str) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.starting = false;
            node.observed = RuntimeState::Degraded;
        }
    }

    /// Evaluates [`compute_node_demand`] against current heavy node states and
    /// active connection chains, returning which heavy node IDs to wake or sleep.
    pub fn evaluate_reconcile(
        &mut self,
        graph: &RoutingGraph,
        active_chains: &[Vec<String>],
        has_network: bool,
        now_ms: i64,
    ) -> ReconcilePlan {
        let mut heavy = BTreeMap::new();
        for id in &self.order {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            if !is_demand_managed(&node.spec) {
                continue;
            }
            let in_backoff = node.retry_until_ms.is_some_and(|until| now_ms < until);
            heavy.insert(
                node.spec.name.clone(),
                HeavyNodeState {
                    awake: node.awake,
                    running: node.awake && node.observed == RuntimeState::Running,
                    starting: node.awake && node.starting,
                    in_backoff,
                },
            );
        }

        let demands = compute_node_demand(graph, &self.selected, &heavy, has_network);
        let idle_timeout_ms = i64::try_from(HEAVY_IDLE_TIMEOUT.as_millis()).unwrap_or(600_000);
        let mut plan = ReconcilePlan::default();

        for id in &self.order {
            let Some(node) = self.nodes.get_mut(id) else {
                continue;
            };
            if !is_demand_managed(&node.spec) {
                continue;
            }
            let demand = demands.get(&node.spec.name);
            if let Some(d) = demand.filter(|d| d.needed) {
                node.idle_since_ms = None;
                if node.awake {
                    if node.starting {
                        node.pending_explicit = node.pending_explicit || d.explicit;
                        for probe in &d.probes {
                            if !node.pending_probes.contains(probe) {
                                node.pending_probes.push(probe.clone());
                            }
                        }
                        for (g, t) in &d.pins {
                            node.pending_pins.insert(g.clone(), t.clone());
                        }
                    }
                    continue;
                }
                if node.retry_until_ms.is_some_and(|until| now_ms < until) {
                    continue;
                }
                if !d.explicit && !has_network {
                    continue;
                }
                node.awake = true;
                node.starting = true;
                node.pending_explicit = d.explicit;
                node.pending_probes = d.probes.clone();
                node.pending_pins = d.pins.clone();
                plan.wake.push(id.clone());
            } else {
                if !node.awake {
                    continue;
                }
                if node.starting {
                    node.awake = false;
                    node.starting = false;
                    node.health_check = None;
                    node.observed = RuntimeState::Sleeping;
                    plan.sleep.push(id.clone());
                    continue;
                }
                let in_use = active_chains
                    .iter()
                    .any(|chain| chain.iter().any(|hop| hop == &node.spec.name));
                if in_use {
                    node.idle_since_ms = None;
                    continue;
                }
                match node.idle_since_ms {
                    None => node.idle_since_ms = Some(now_ms),
                    Some(since) if now_ms.saturating_sub(since) >= idle_timeout_ms => {
                        node.awake = false;
                        node.starting = false;
                        node.observed = RuntimeState::Sleeping;
                        node.idle_since_ms = None;
                        plan.sleep.push(id.clone());
                    }
                    Some(_) => {}
                }
            }
        }
        plan
    }

    /// Returns snapshots for all tracked nodes in deterministic order.
    pub fn snapshots(&self) -> Vec<NodeSnapshot> {
        self.order
            .iter()
            .filter_map(|id| self.nodes.get(id).map(NodeRuntime::to_snapshot))
            .collect()
    }

    /// Looks up read-only diagnostics for a node by proxy name.
    pub fn inspect_by_name(&self, name: &str) -> Option<NodeDetails> {
        self.nodes
            .values()
            .find(|n| n.spec.name == name)
            .map(NodeRuntime::to_details)
    }

    /// Exports persisted node wake flags for storage commit.
    pub fn persisted(&self) -> BTreeMap<String, PersistedNodeState> {
        self.nodes
            .iter()
            .map(|(id, node)| (id.clone(), PersistedNodeState { awake: node.awake }))
            .collect()
    }
}
