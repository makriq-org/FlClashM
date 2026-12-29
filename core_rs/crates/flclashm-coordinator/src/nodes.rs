//! Live node ownership. Only mutate processes while holding the command mutex.
//! Listener readiness is polled on later passes so a slow node cannot stall Stop.
use super::*;

impl RuntimeCoordinatorHandle {
    pub async fn set_ui_session(
        &self,
        attached: bool,
        sequence: u64,
    ) -> Result<(), CoordinatorError> {
        let _guard = self.env.command_lock.lock().await;
        {
            let mut st = self.env.lock();
            if st.closed {
                return Err(CoordinatorError::Closed);
            }
            if sequence <= st.ui_session.0 {
                return Ok(());
            }
            st.ui_session = (sequence, attached);
            self.env.wake.notify_one();
            if attached || st.document.desired.running || st.observed.state == RuntimeState::Running
            {
                return Ok(());
            }
        }
        self.env.transports.stop_all().await.map_err(node_error)?;
        let mut st = self.env.lock();
        st.nodes.mark_all_stopped();
        st.publish_snapshot();
        Ok(())
    }

    pub async fn restart_node(&self, name: &str) -> Result<(), CoordinatorError> {
        let _guard = self.env.command_lock.lock().await;
        let (id, token) = {
            let mut st = self.env.lock();
            let id = active_node(&st, name)?.spec.node_id.clone();
            st.node_cancel.cancel();
            st.node_cancel = CancellationToken::new();
            (id, st.node_cancel.clone())
        };
        self.env.transports.stop(&id).await.map_err(node_error)?;
        launch(&self.env, &id, &token).await?;
        self.env.wake.notify_one();
        Ok(())
    }

    pub async fn reselect_node(&self, name: &str) -> Result<(), CoordinatorError> {
        let _guard = self.env.command_lock.lock().await;
        let mut st = self.env.lock();
        let node = active_node(&st, name)?;
        if !node.can_reselect() || !st.policy.network.available {
            return Err(CoordinatorError::InvalidRequest(
                "automatic selection unavailable".into(),
            ));
        }
        let id = node.spec.node_id.clone();
        st.node_cancel.cancel();
        st.node_cancel = CancellationToken::new();
        let node = st.nodes.nodes.get_mut(&id).unwrap();
        node.cache = StrategyCache::default();
        node.probe_attempts = 0;
        node.selection_pending = true;
        st.publish_snapshot();
        self.env.wake.notify_one();
        Ok(())
    }
}

fn active_node<'a>(st: &'a SharedState, name: &str) -> Result<&'a NodeRuntime, CoordinatorError> {
    if st.closed {
        return Err(CoordinatorError::Closed);
    }
    if !st.node_commands_available() {
        return Err(CoordinatorError::InvalidRequest(
            "runtime is not running".into(),
        ));
    }
    st.nodes
        .nodes
        .values()
        .find(|n| n.spec.name == name)
        .ok_or_else(|| CoordinatorError::InvalidRequest(format!("unknown node: {name}")))
}

fn node_error(err: SupervisorError) -> CoordinatorError {
    CoordinatorError::InvalidRequest(err.to_string())
}

async fn launch(
    env: &RuntimeEnv,
    id: &str,
    token: &CancellationToken,
) -> Result<(), CoordinatorError> {
    let (spec, strategy) = {
        let mut st = env.lock();
        let node = st.nodes.nodes.get_mut(id).unwrap();
        node.health_check = None;
        node.starting = true;
        node.awake = true;
        node.ready_deadline_ms = env
            .clock
            .now_ms()
            .saturating_add(heavy_startup_timeout(&node.spec).as_millis() as i64);
        let strategy = node.pending_strategy.as_ref().unwrap_or(&node.strategy);
        let args = (node.spec.clone(), strategy.clone());
        st.publish_snapshot();
        args
    };
    let result = tokio::select! {
        biased;
        () = token.cancelled() => Err(CoordinatorError::Superseded),
        result = env.transports.launch_node(&spec, (!strategy.is_empty()).then_some(strategy.as_str())) => result.map_err(node_error),
    };
    if result.is_err() {
        let _ = env.transports.stop(id).await;
        let mut st = env.lock();
        st.nodes.record_wake_failure(id, env.clock.now_ms());
        st.publish_snapshot();
    }
    result
}

pub(super) async fn probe_groups(engine: &dyn EngineAdapter, probes: &[GroupProbe]) -> bool {
    for probe in probes.iter().rev() {
        if engine
            .probe_member(&probe.proxy, &probe.test_url, &probe.expected_status)
            .await
        {
            return true;
        }
    }
    false
}

// Probe from the leaf to the outer group. Dropping the receiver on sleep,
// restart or timeout also aborts the in-flight network request.
fn check_groups(env: &RuntimeEnv, node: &mut NodeRuntime, token: &CancellationToken) -> bool {
    if node.pending_probes.is_empty() {
        return true;
    }
    if let Some(result) = &node.health_check {
        if *result.borrow() {
            return true;
        }
        if result.has_changed().is_ok() {
            return false;
        }
    }
    let engine = env.engine.clone();
    let cancel = token.clone();
    let probes = node.pending_probes.clone();
    let explicit = node.pending_explicit && node.pending_pins.is_empty();
    let (tx, rx) = watch::channel(false);
    node.health_check = Some(rx);
    tokio::spawn(async move {
        tokio::select! {
            () = cancel.cancelled() => {},
            () = tx.closed() => {},
            () = async {
                loop {
                    let passed = probe_groups(engine.as_ref(), &probes).await;
                    if explicit || passed {
                        let _ = tx.send(true);
                        return;
                    }
                    tokio::time::sleep(HEAVY_PROBE_RETRY_INTERVAL).await;
                }
            } => {}
        }
    });
    false
}

async fn poll_node(env: &RuntimeEnv, id: &str, token: &CancellationToken) {
    let starting = {
        let st = env.lock();
        let node = &st.nodes.nodes[id];
        node.starting
            .then(|| (node.spec.clone(), node.ready_deadline_ms))
    };
    if env
        .transports
        .observe(id)
        .await
        .is_ok_and(|obs| obs.state == RuntimeState::Running)
    {
        let Some((spec, deadline)) = starting else {
            return;
        };
        if env.transports.ready(&spec).await {
            let mut st = env.lock();
            if check_groups(env, st.nodes.nodes.get_mut(id).unwrap(), token) {
                st.nodes.mark_running(id);
                st.publish_snapshot();
                return;
            }
        }
        if env.clock.now_ms() < deadline {
            return;
        }
    }
    let _ = env.transports.stop(id).await;
    let mut st = env.lock();
    st.nodes.record_wake_failure(id, env.clock.now_ms());
    st.publish_snapshot();
}

pub(super) async fn reconcile(env: &Arc<RuntimeEnv>, running: bool) -> Option<Duration> {
    let (token, poll, heavy) = {
        let st = env.lock();
        let warm = st.ui_session.1 && !st.document.desired.running && st.resident_digest.is_some();
        if (!running && !warm) || st.nodes.nodes.is_empty() || st.active_op_id.is_some() {
            return None;
        }
        let nodes = &st.nodes.nodes;
        let poll: Vec<_> = nodes
            .iter()
            .filter(|(_, n)| n.awake)
            .map(|(id, _)| id.clone())
            .collect();
        (
            st.node_cancel.clone(),
            poll,
            running && nodes.values().any(|n| is_demand_managed(&n.spec)),
        )
    };
    for id in poll {
        if token.is_cancelled() {
            return None;
        }
        poll_node(env, &id, &token).await;
    }
    let routing = heavy.then(|| env.engine.routing_snapshot());
    let actions = {
        let mut st = env.lock();
        let now = env.clock.now_ms();
        let online = st.policy.network.available;
        let mut actions = routing.map_or_else(ReconcilePlan::default, |(graph, chains)| {
            st.nodes.evaluate_reconcile(&graph, &chains, online, now)
        });
        for (id, node) in &mut st.nodes.nodes {
            let wanted = if running {
                !is_demand_managed(&node.spec)
            } else {
                !is_heavy_node(node.spec.kind)
            };
            if wanted && !node.awake && node.retry_until_ms.is_none_or(|t| t <= now) {
                actions.wake.push(id.clone());
            } else if !running
                && is_heavy_node(node.spec.kind)
                && node.observed != RuntimeState::Sleeping
            {
                node.observed = RuntimeState::Sleeping;
            }
        }
        if !actions.sleep.is_empty() || st.node_snapshots() != st.snapshot_tx.borrow().nodes {
            st.publish_snapshot();
        }
        actions
    };
    for id in actions.sleep {
        if let Err(err) = env.transports.stop(&id).await {
            warn!(%err, "node stop failed");
            env.lock().nodes.mark_degraded(&id);
        }
    }
    for id in actions.wake {
        if let Err(err) = launch(env, &id, &token).await {
            warn!(%err, "node launch failed");
        }
    }
    if running {
        schedule_strategy(env, &token);
    }
    let st = env.lock();
    if !running && st.nodes.nodes.values().all(|n| is_heavy_node(n.spec.kind)) {
        return None;
    }
    let starting = st.nodes.nodes.values().any(|n| n.starting);
    Some(if starting {
        HEAVY_START_POLL_INTERVAL
    } else {
        HEAVY_DEMAND_CHECK_INTERVAL
    })
}

// Only one isolated probe at a time across all nodes. No network I/O on the
// command lane. An intervening command or handover invalidates its result.
fn schedule_strategy(env: &Arc<RuntimeEnv>, token: &CancellationToken) {
    let Ok(slot) = env.probe_slot.clone().try_acquire_owned() else {
        return;
    };
    let (spec, candidate, urls, count) = {
        let mut st = env.lock();
        if !st.policy.network.available || token.is_cancelled() {
            return;
        }
        let scope = st.policy.network.scope.clone().unwrap_or_default();
        let now = env.clock.now_ms();
        let Some(node) = st.nodes.nodes.values_mut().find(|n| {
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
        }) else {
            return;
        };
        node.select_network(scope, now);
        let Some(config) = &node.selection else {
            return;
        };
        let Some(candidate) = config.strategies.get(node.cache.next_index) else {
            return;
        };
        let selection = (
            node.spec.clone(),
            candidate.clone(),
            config.strategy_test.urls.clone(),
            config.strategies.len(),
        );
        if !node.selection_pending {
            node.selection_pending = true;
            st.publish_snapshot();
        }
        selection
    };
    let env = env.clone();
    let token = token.clone();
    tokio::spawn(async move {
        let permit = slot;
        let passed = env
            .transports
            .probe_strategy(&spec, &candidate, &urls, &token)
            .await;
        if token.is_cancelled() {
            return;
        }
        let _guard = env.command_lock.lock().await;
        if token.is_cancelled() {
            return;
        }
        let id = &spec.node_id;
        let restart = {
            let mut st = env.lock();
            let Some(node) = st.nodes.nodes.get_mut(id) else {
                return;
            };
            if !node.awake || node.starting || node.observed != RuntimeState::Running {
                return;
            }
            let now = env.clock.now_ms();
            let restart = passed && node.strategy != candidate;
            if passed {
                node.probe_attempts = 0;
                node.cache.verified = !restart;
                node.cache.failures = 0;
                node.cache.checked_at_ms = now;
                node.cache.strategy.clone_from(&candidate);
                node.selection_pending = restart;
            } else {
                node.cache.verified = false;
                node.cache.next_index = (node.cache.next_index + 1) % count;
                node.probe_attempts = node.probe_attempts.saturating_add(1);
                if node.probe_attempts >= count {
                    node.probe_attempts = 0;
                    node.cache.next_index = 0;
                    node.cache.failures = node.cache.failures.saturating_add(1);
                    node.cache.last_failure_at_ms = now;
                    node.selection_pending = false;
                }
            }
            if restart {
                node.pending_strategy = Some(candidate);
                node.starting = true;
            }
            st.publish_snapshot();
            restart
        };
        if restart {
            if let Err(err) = env.transports.stop(id).await {
                warn!(%err, "could not replace node strategy");
                let mut st = env.lock();
                st.nodes.record_wake_failure(id, env.clock.now_ms());
                st.publish_snapshot();
            } else if let Err(err) = launch(&env, id, &token).await {
                warn!(%err, "strategy launch failed");
            }
        }
        drop(permit);
        env.wake.notify_one();
    });
}
