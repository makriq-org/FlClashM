use async_trait::async_trait;
use flclashm_api::{API_VERSION, NodeSnapshot, ReceiptStatus, RuntimeObservation, RuntimeState};
use flclashm_compiler::{CompileInput, DefaultProfileCompiler, RawProfile, TransportSpec};
use flclashm_coordinator::{
    CancellationToken, CoordinatorDeps, RawRuntimeCommand, RuntimeCoordinator,
    RuntimeCoordinatorHandle, SupervisorError, TransportSupervisor,
};
use flclashm_engine::test_support::MockEngineAdapter;
use flclashm_platform::test_support::MockPlatformHost;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Default)]
struct Processes {
    starts: AtomicUsize,
    probes: AtomicUsize,
    alive: AtomicBool,
    reject_replacement: AtomicBool,
    hold_replacement: AtomicBool,
    replacement_started: AtomicBool,
}

#[async_trait]
impl TransportSupervisor for Processes {
    async fn prepare(&self, _: &[TransportSpec]) -> Result<(), SupervisorError> {
        Ok(())
    }
    async fn start(&self, spec: &TransportSpec) -> Result<(), SupervisorError> {
        assert_eq!(spec.name, "light");
        assert!(!self.alive.swap(true, Ordering::SeqCst));
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn launch_node(
        &self,
        spec: &TransportSpec,
        strategy: Option<&str>,
    ) -> Result<(), SupervisorError> {
        if let Some(strategy) = strategy {
            assert!(matches!(strategy, "-s1" | "-s2"));
            self.replacement_started
                .store(strategy == "-s2", Ordering::SeqCst);
            if strategy == "-s2" && self.reject_replacement.load(Ordering::SeqCst) {
                return Err(SupervisorError::StartFailed {
                    node_id: spec.node_id.clone(),
                    message: "serving port unavailable".into(),
                });
            }
        }
        self.start(spec).await
    }
    async fn ready(&self, _: &TransportSpec) -> bool {
        !self.hold_replacement.load(Ordering::SeqCst)
            || !self.replacement_started.load(Ordering::SeqCst)
    }
    async fn probe_strategy(
        &self,
        _: &TransportSpec,
        strategy: &str,
        urls: &[String],
        _: &CancellationToken,
    ) -> bool {
        assert_eq!(urls, ["https://example.org/"]);
        self.probes.fetch_add(1, Ordering::SeqCst);
        strategy == "-s2"
    }
    async fn stop(&self, _: &str) -> Result<(), SupervisorError> {
        self.stop_all().await
    }
    async fn stop_all(&self) -> Result<(), SupervisorError> {
        self.alive.store(false, Ordering::SeqCst);
        Ok(())
    }
    async fn observe(&self, _: &str) -> Result<RuntimeObservation, SupervisorError> {
        Ok(RuntimeObservation {
            state: if self.alive.load(Ordering::SeqCst) {
                RuntimeState::Running
            } else {
                RuntimeState::Stopped
            },
            ..Default::default()
        })
    }
    async fn snapshots(&self) -> Vec<NodeSnapshot> {
        vec![]
    }
}

async fn wait_for(handle: &RuntimeCoordinatorHandle, ready: impl Fn(&NodeSnapshot) -> bool) {
    let mut updates = handle.subscribe();
    tokio::time::timeout(Duration::from_secs(8), async {
        updates
            .wait_for(|snap| snap.nodes.iter().any(&ready))
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

fn coordinator(
    engine: Arc<MockEngineAdapter>,
    transports: &Arc<Processes>,
) -> RuntimeCoordinatorHandle {
    RuntimeCoordinator::spawn(CoordinatorDeps {
        instance_id: "node-cycle".into(),
        host: Arc::new(MockPlatformHost::new("/tmp/node-cycle")),
        compiler: Arc::new(DefaultProfileCompiler::default().with_service_key([7; 32])),
        engine,
        transports: transports.clone(),
        channel_capacity: 8,
    })
}

#[tokio::test]
async fn no_ingress_keeps_light_nodes_available_until_ui_detaches() {
    let transports = Arc::new(Processes::default());
    let engine = Arc::new(MockEngineAdapter::new());
    let h = coordinator(engine.clone(), &transports);
    h.set_ui_session(true, 1).await.unwrap();
    for method in ["connect", "apply"] {
        let mut input = CompileInput::default();
        if method == "apply" {
            engine.set_no_ingress(true);
            input.profile = Some(RawProfile {
                id: "light".into(),
                text: "proxies: [{name: light, type: byedpi, strategy: '-s1'}]\nrules: ['MATCH,light']\n".into(),
                ..Default::default()
            });
        }
        h.submit_raw(RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: method.into(),
            method: method.into(),
            input_raw: Some(serde_json::to_string(&input).unwrap()),
            expected_generation: None,
        })
        .await
        .unwrap();
        let receipt = h.await_operation(method).await.unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Succeeded, "{receipt:?}");
    }
    assert!(!h.snapshot().desired_running);
    assert!(!engine.is_running());
    wait_for(&h, |n| n.state == RuntimeState::Running).await;
    assert!(transports.alive.load(Ordering::SeqCst));
    h.set_ui_session(false, 2).await.unwrap();
    assert!(!transports.alive.load(Ordering::SeqCst));
    h.shutdown().await.unwrap();
}

fn auto_profile() -> CompileInput {
    CompileInput {
        profile: Some(RawProfile {
            id: "test".into(),
            text: r#"
proxies:
  - {name: light, type: byedpi, strategies: ['-s1', '-s2'], test-urls: ['https://example.org/']}
rules: ['MATCH,light']
"#
            .into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn failed_strategy_replacement_restores_the_serving_strategy() {
    let transports = Arc::new(Processes::default());
    transports.reject_replacement.store(true, Ordering::SeqCst);
    let h = coordinator(Arc::new(MockEngineAdapter::new()), &transports);
    h.platform_event(
        &serde_json::from_value(json!({"seq":1,"kind":"network","available":true,"scope":"wifi"}))
            .unwrap(),
    )
    .await
    .unwrap();
    h.submit_raw(RawRuntimeCommand {
        api_version: API_VERSION,
        operation_id: "connect".into(),
        method: "connect".into(),
        input_raw: Some(serde_json::to_string(&auto_profile()).unwrap()),
        expected_generation: None,
    })
    .await
    .unwrap();
    assert_eq!(
        h.await_operation("connect").await.unwrap().status,
        ReceiptStatus::Succeeded
    );
    wait_for(&h, |n| {
        n.state == RuntimeState::Running && transports.starts.load(Ordering::SeqCst) == 2
    })
    .await;
    let node = h.inspect_node("light").unwrap();
    assert_eq!(node.strategy, "-s1");
    assert!(!node.selection_pending && !node.strategy_verified);
    assert_eq!(transports.probes.load(Ordering::SeqCst), 2);
    assert!(transports.alive.load(Ordering::SeqCst));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn ui_warm_detach_restart_and_automatic_strategy_have_observable_effects() {
    let transports = Arc::new(Processes::default());
    let h = coordinator(Arc::new(MockEngineAdapter::new()), &transports);
    let profile = auto_profile();
    let command = |method: &str| RawRuntimeCommand {
        api_version: API_VERSION,
        operation_id: method.into(),
        method: method.into(),
        input_raw: Some(serde_json::to_string(&profile).unwrap()),
        expected_generation: None,
    };
    h.set_ui_session(true, 1).await.unwrap();
    h.submit_raw(command("warm")).await.unwrap();
    let warm = h.await_operation("warm").await.unwrap();
    assert_eq!(warm.status, ReceiptStatus::Succeeded, "{warm:?}");
    wait_for(&h, |n| n.state == RuntimeState::Running).await;
    assert!(!h.snapshot().desired_running);
    h.set_ui_session(false, 3).await.unwrap();
    h.set_ui_session(true, 2).await.unwrap();
    assert!(!transports.alive.load(Ordering::SeqCst));
    assert!(h.restart_node("light").await.is_err());
    h.platform_event(
        &serde_json::from_value(json!({"seq":1,"kind":"network","available":true,"scope":"wifi"}))
            .unwrap(),
    )
    .await
    .unwrap();
    transports.hold_replacement.store(true, Ordering::SeqCst);
    h.submit_raw(command("connect")).await.unwrap();
    assert_eq!(
        h.await_operation("connect").await.unwrap().status,
        ReceiptStatus::Succeeded
    );
    wait_for(&h, |n| {
        n.state == RuntimeState::Starting && n.selection_pending
    })
    .await;
    assert!(!h.snapshot().nodes[0].can_reselect);
    assert!(!h.inspect_node("light").unwrap().can_reselect);
    assert!(h.reselect_node("light").await.is_err());
    transports.hold_replacement.store(false, Ordering::SeqCst);
    wait_for(&h, |n| {
        n.strategy_verified
            && n.state == RuntimeState::Running
            && transports.starts.load(Ordering::SeqCst) >= 3
    })
    .await;
    assert!(h.snapshot().nodes[0].can_reselect);
    assert!(h.inspect_node("light").unwrap().can_reselect);
    assert_eq!(h.inspect_node("light").unwrap().strategy, "-s2");
    let starts = transports.starts.load(Ordering::SeqCst);
    h.restart_node("light").await.unwrap();
    assert_eq!(transports.starts.load(Ordering::SeqCst), starts + 1);
    wait_for(&h, |n| n.can_reselect).await;
    h.reselect_node("light").await.unwrap();
    wait_for(&h, |n| n.strategy_verified && !n.selection_pending).await;
    assert_eq!(transports.probes.load(Ordering::SeqCst), 4);
    for (seq, scope, probes) in [(2, "cellular", 6), (3, "wifi", 7)] {
        h.platform_event(
            &serde_json::from_value(json!({
                "kind":"network", "available":true, "scope":scope, "seq":seq
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        wait_for(&h, |n| {
            n.strategy_verified && transports.probes.load(Ordering::SeqCst) >= probes
        })
        .await;
        assert_eq!(transports.probes.load(Ordering::SeqCst), probes);
    }
    h.shutdown().await.unwrap();
    assert!(!transports.alive.load(Ordering::SeqCst));
}

#[test]
fn heavy_node_retries_and_only_sleeps_after_last_connection_is_idle() {
    use flclashm_coordinator::{HEAVY_IDLE_TIMEOUT, NodePolicyTable, RoutingGraph, wake_backoff};
    let spec: TransportSpec = serde_json::from_value(json!({
        "nodeId":"rtc", "name":"call", "type":"olcrtc", "host":"127.0.0.1",
        "port":2345, "udp":false
    }))
    .unwrap();
    let mut nodes = NodePolicyTable::default();
    nodes.prepare(&[spec], Default::default());
    let graph = RoutingGraph {
        roots: vec!["call".into()],
        ..Default::default()
    };
    assert_eq!(nodes.evaluate_reconcile(&graph, &[], true, 0).wake, ["rtc"]);
    nodes.record_wake_failure("rtc", 0);
    let retry = wake_backoff(1).as_millis() as i64;
    assert!(
        nodes
            .evaluate_reconcile(&graph, &[], true, retry - 1)
            .wake
            .is_empty()
    );
    assert_eq!(
        nodes.evaluate_reconcile(&graph, &[], true, retry).wake,
        ["rtc"]
    );
    nodes.mark_running("rtc");
    let empty = RoutingGraph::default();
    let idle = HEAVY_IDLE_TIMEOUT.as_millis() as i64;
    let active = vec![vec!["call".into()]];
    assert!(
        nodes
            .evaluate_reconcile(&empty, &[], true, retry)
            .sleep
            .is_empty()
    );
    assert!(
        nodes
            .evaluate_reconcile(&empty, &active, true, retry + idle)
            .sleep
            .is_empty()
    );
    assert!(
        nodes
            .evaluate_reconcile(&empty, &[], true, retry + idle + 1)
            .sleep
            .is_empty()
    );
    assert_eq!(
        nodes
            .evaluate_reconcile(&empty, &[], true, retry + 2 * idle + 1)
            .sleep,
        ["rtc"]
    );
    let details = nodes.inspect_by_name("call").unwrap();
    assert!(!details.awake);
    assert_eq!(details.state, RuntimeState::Sleeping);
}
