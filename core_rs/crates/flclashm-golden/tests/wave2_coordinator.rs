//! Wave 2 full Golden Contract Suite parity test for `flclashm-coordinator`.
//!
//! Executes ALL 6+ scenarios discovered from `spec/golden/coordinator/*.json`
//! without `#[ignore]`:
//! - `coordinator_lifecycle_apply_start_stop_restart_recover`
//! - `coordinator_idempotency_and_operation_id_conflict`
//! - `coordinator_superseding_and_cancellation`
//! - `coordinator_rollback_on_adapter_failure` (all 6 failure boundaries + reopen/recover)
//! - `coordinator_node_demand_and_reconcile` (all 10 pure routing-graph demand vectors)
//! - `coordinator_platform_events_network_revoked_service_loss` (network + screen/Doze + service loss + VPN revocation)

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use flclashm_api::{
    API_VERSION, EngineCommand, ErrorCode, NodeSnapshot, PlatformEvent, Receipt, ReceiptStatus,
    RuntimeObservation, RuntimeSnapshot, RuntimeState,
};
use flclashm_compiler::{CompilerError, RuntimePlan, TransportSpec};
use flclashm_coordinator::{
    AsyncPlanCompiler, CancellationToken, CoordinatorConfig, CoordinatorStore,
    FileCoordinatorStore, GroupProbe, HeavyNodeState, ManualClock, PlatformEffects,
    PlatformLifecycleAdapter, RawRuntimeCommand, RoutingGraph, RuntimeCoordinator,
    RuntimeCoordinatorHandle, SupervisorError, TransportSupervisor, compute_node_demand,
};
use flclashm_engine::{
    ConnectionCloseFilter, EngineAdapter, EngineConfig, EngineDiagnostics, EngineError,
    TrafficSnapshot, TunOptions,
};
use flclashm_golden::{CoordinatorFixture, CoordinatorFixtureKind, GoldenSuite};
use flclashm_platform::TunSource;
use flclashm_platform::test_support::MockPlatformHost;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new() -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "flclashm-golden-wave2-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test tempdir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct TestHostInner {
    calls: Vec<String>,
    states: HashMap<String, bool>,
    fail: Option<String>,
    block: Option<String>,
    entered: Option<watch::Sender<bool>>,
    release: Option<watch::Receiver<bool>>,
    applied_payload: Option<String>,
    compiles: usize,
}

#[derive(Clone, Default)]
struct TestHost {
    inner: Arc<Mutex<TestHostInner>>,
}

impl TestHost {
    fn new() -> Self {
        Self::default()
    }

    fn arm_fail(&self, step: impl Into<String>) {
        self.inner.lock().unwrap().fail = Some(step.into());
    }

    fn arm_block(&self, step: impl Into<String>) -> (watch::Receiver<bool>, watch::Sender<bool>) {
        let (entered_tx, entered_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        let mut guard = self.inner.lock().unwrap();
        guard.block = Some(step.into());
        guard.entered = Some(entered_tx);
        guard.release = Some(release_rx);
        (entered_rx, release_tx)
    }

    fn call_count(&self, name: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.as_str() == name)
            .count()
    }

    fn total_calls(&self) -> usize {
        self.inner.lock().unwrap().calls.len()
    }

    fn compiles(&self) -> usize {
        self.inner.lock().unwrap().compiles
    }

    fn applied_payload(&self) -> Option<String> {
        self.inner.lock().unwrap().applied_payload.clone()
    }

    fn set_state(&self, name: &str, running: bool) {
        self.inner
            .lock()
            .unwrap()
            .states
            .insert(name.to_owned(), running);
    }

    async fn step(&self, name: &str) -> Result<(), String> {
        let (should_fail, block_pair) = {
            let mut guard = self.inner.lock().unwrap();
            guard.calls.push(name.to_owned());
            let fail = if guard.fail.as_deref() == Some(name) {
                guard.fail = None;
                true
            } else {
                false
            };
            let block = if guard.block.as_deref() == Some(name) {
                guard.block = None;
                Some((guard.entered.clone(), guard.release.clone()))
            } else {
                None
            };
            (fail, block)
        };

        if let Some((entered, release)) = block_pair {
            if let Some(entered) = entered {
                let _ = entered.send(true);
            }
            if let Some(mut release) = release {
                let _ = release.wait_for(|&v| v).await;
            }
            // Deliberately ignores cancellation after unblocking to test stale-success fencing.
            return Ok(());
        }
        if should_fail {
            return Err(format!("injected {name}"));
        }
        Ok(())
    }

    async fn set_component(&self, name: &str, running: bool) -> Result<(), String> {
        let step_name = if running {
            format!("{name}.start")
        } else {
            format!("{name}.stop")
        };
        self.step(&step_name).await?;
        self.inner
            .lock()
            .unwrap()
            .states
            .insert(name.to_owned(), running);
        Ok(())
    }

    async fn observe_component(&self, name: &str) -> Result<RuntimeObservation, String> {
        self.step(&format!("{name}.observe")).await?;
        let running = self
            .inner
            .lock()
            .unwrap()
            .states
            .get(name)
            .copied()
            .unwrap_or(false);
        Ok(RuntimeObservation {
            state: if running {
                RuntimeState::Running
            } else {
                RuntimeState::Stopped
            },
            message: None,
            reason: None,
        })
    }
}

#[async_trait]
impl AsyncPlanCompiler for TestHost {
    async fn compile_plan(
        &self,
        input: &Value,
        generation: u64,
        _cancel: CancellationToken,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        self.inner.lock().unwrap().compiles += 1;
        self.step("compile")
            .await
            .map_err(CompilerError::ValidationFailed)?;
        RuntimePlan::seal(generation, input, Vec::new())
    }
}

#[async_trait]
impl EngineAdapter for TestHost {
    async fn apply_config(&self, config: &EngineConfig) -> Result<(), EngineError> {
        self.step("engine.apply")
            .await
            .map_err(EngineError::InvalidConfig)?;
        self.inner.lock().unwrap().applied_payload = Some(config.payload_json.clone());
        Ok(())
    }

    async fn start(&self) -> Result<(), EngineError> {
        self.set_component("engine", true)
            .await
            .map_err(EngineError::StartFailed)
    }

    async fn stop(&self) -> Result<(), EngineError> {
        self.set_component("engine", false)
            .await
            .map_err(EngineError::StopFailed)
    }

    async fn start_tun(&self, _source: TunSource, _options: TunOptions) -> Result<(), EngineError> {
        Ok(())
    }

    async fn stop_tun(&self) -> Result<(), EngineError> {
        Ok(())
    }

    async fn update_dns(&self, _servers: &[String]) -> Result<(), EngineError> {
        Ok(())
    }

    async fn close_connections(&self, _filter: ConnectionCloseFilter) -> Result<u64, EngineError> {
        Ok(0)
    }

    async fn traffic_snapshot(&self) -> Result<TrafficSnapshot, EngineError> {
        Ok(TrafficSnapshot::default())
    }

    async fn diagnose(&self) -> Result<EngineDiagnostics, EngineError> {
        let obs = self
            .observe_component("engine")
            .await
            .map_err(EngineError::DiagnosticsUnavailable)?;
        Ok(EngineDiagnostics {
            state: obs.state,
            engine_name: "test-host".to_owned(),
            engine_version: "0.0.0".to_owned(),
            ..EngineDiagnostics::default()
        })
    }
}

#[async_trait]
impl TransportSupervisor for TestHost {
    async fn prepare(&self, _specs: &[TransportSpec]) -> Result<(), SupervisorError> {
        self.step("transports.prepare")
            .await
            .map_err(SupervisorError::PrepareFailed)
    }

    async fn start(&self, _spec: &TransportSpec) -> Result<(), SupervisorError> {
        self.set_component("transports", true)
            .await
            .map_err(|message| SupervisorError::StartFailed {
                node_id: "transports".to_owned(),
                message,
            })
    }

    async fn start_plan(&self, _plan: &RuntimePlan) -> Result<(), SupervisorError> {
        self.set_component("transports", true)
            .await
            .map_err(|message| SupervisorError::StartFailed {
                node_id: "transports".to_owned(),
                message,
            })
    }

    async fn stop(&self, _node_id: &str) -> Result<(), SupervisorError> {
        self.set_component("transports", false)
            .await
            .map_err(|message| SupervisorError::StopFailed {
                node_id: "transports".to_owned(),
                message,
            })
    }

    async fn stop_all(&self) -> Result<(), SupervisorError> {
        self.set_component("transports", false)
            .await
            .map_err(|message| SupervisorError::StopFailed {
                node_id: "transports".to_owned(),
                message,
            })
    }

    async fn observe(&self, _node_id: &str) -> Result<RuntimeObservation, SupervisorError> {
        self.observe_component("transports")
            .await
            .map_err(SupervisorError::PrepareFailed)
    }

    async fn observe_all(
        &self,
        _expected_running: bool,
    ) -> Result<RuntimeObservation, SupervisorError> {
        self.observe_component("transports")
            .await
            .map_err(SupervisorError::PrepareFailed)
    }

    async fn snapshots(&self) -> Vec<NodeSnapshot> {
        Vec::new()
    }
}

#[async_trait]
impl PlatformLifecycleAdapter for TestHost {
    async fn start(&self, _plan: &RuntimePlan) -> Result<(), String> {
        self.set_component("platform", true).await
    }

    async fn stop(&self) -> Result<(), String> {
        self.set_component("platform", false).await
    }

    async fn observe(&self) -> Result<RuntimeObservation, String> {
        self.observe_component("platform").await
    }
}

#[async_trait]
impl PlatformEffects for TestHost {
    async fn system_dns(&self, servers: &[String]) -> Result<(), String> {
        if let Some(first) = servers.first() {
            self.step(&format!("dns.{first}")).await?;
        }
        Ok(())
    }

    async fn reset_network(&self) -> Result<(), String> {
        self.step("network.reset").await
    }

    async fn screen_active(&self, active: bool) -> Result<(), String> {
        self.step(&format!("screen.{active}")).await
    }

    async fn awake(&self, awake: bool) -> Result<(), String> {
        self.step(&format!("awake.{awake}")).await
    }

    async fn probe_health(&self) -> Result<bool, String> {
        self.step("health.probe").await?;
        Ok(true)
    }
}

fn open_coordinator(
    store: Arc<dyn CoordinatorStore>,
    host: Arc<TestHost>,
    clock: Arc<ManualClock>,
    root: &std::path::Path,
) -> RuntimeCoordinatorHandle {
    RuntimeCoordinator::open(CoordinatorConfig {
        instance_id: None,
        host: Arc::new(MockPlatformHost::new(root)),
        store,
        compiler: host.clone(),
        engine: host.clone(),
        transports: host.clone(),
        platform: host.clone(),
        effects: host,
        clock,
        channel_capacity: 32,
    })
    .expect("open coordinator")
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepSpec {
    action: String,
    #[serde(default)]
    api_version: Option<u32>,
    #[serde(default)]
    operation_id: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    input_raw: Option<String>,
    #[serde(default)]
    step: String,
    #[serde(default)]
    r#as: String,
    #[serde(default)]
    r#ref: String,
    #[serde(default)]
    equals: Option<Value>,
    #[serde(default)]
    expect_new_instance_id: bool,
    #[serde(default)]
    expect_cancelled: Option<bool>,
    #[serde(default)]
    expect_error_contains: Option<String>,
    #[serde(default)]
    expect_receipt: Option<ReceiptCheck>,
    #[serde(default)]
    expect: Option<SnapshotCheck>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptCheck {
    #[serde(default)]
    status: Option<ReceiptStatus>,
    #[serde(default)]
    error_code: Option<ErrorCode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotCheck {
    #[serde(default)]
    desired_running: Option<bool>,
    #[serde(default)]
    applied_running: Option<bool>,
    #[serde(default)]
    observed_state: Option<RuntimeState>,
    #[serde(default)]
    applied_generation_gt: Option<u64>,
    #[serde(default)]
    started_at_gt: Option<i64>,
}

fn assert_receipt(label: &str, receipt: &Receipt, check: Option<&ReceiptCheck>) {
    let Some(check) = check else {
        return;
    };
    if let Some(status) = check.status {
        assert_eq!(
            receipt.status, status,
            "{label}: receipt.status mismatch (receipt={receipt:?})"
        );
    }
    if let Some(code) = check.error_code {
        assert_eq!(
            receipt.error_code,
            Some(code),
            "{label}: receipt.errorCode mismatch (receipt={receipt:?})"
        );
    }
}

fn assert_snapshot(label: &str, snap: &RuntimeSnapshot, check: Option<&SnapshotCheck>) {
    let Some(check) = check else {
        return;
    };
    if let Some(v) = check.desired_running {
        assert_eq!(
            snap.desired_running, v,
            "{label}: desiredRunning mismatch (snap={snap:?})"
        );
    }
    if let Some(v) = check.applied_running {
        assert_eq!(
            snap.applied_running, v,
            "{label}: appliedRunning mismatch (snap={snap:?})"
        );
    }
    if let Some(state) = check.observed_state {
        assert_eq!(
            snap.observed.state, state,
            "{label}: observedState mismatch (snap={snap:?})"
        );
    }
    if let Some(gt) = check.applied_generation_gt {
        assert!(
            snap.applied_generation > gt,
            "{label}: appliedGeneration={} not > {gt}",
            snap.applied_generation
        );
    }
    if let Some(gt) = check.started_at_gt {
        assert!(
            snap.started_at.unwrap_or(0) > gt,
            "{label}: startedAt={:?} not > {gt}",
            snap.started_at
        );
    }
}

async fn run_state_machine_fixture(fixture: &CoordinatorFixture) {
    let tmp = TestTempDir::new();
    let store: Arc<dyn CoordinatorStore> =
        Arc::new(FileCoordinatorStore::new(tmp.path()).expect("file store"));
    let clock = Arc::new(ManualClock::default());
    let mut host = Arc::new(TestHost::new());
    let mut coord = open_coordinator(store.clone(), host.clone(), clock.clone(), tmp.path());

    let mut active_block: Option<(watch::Receiver<bool>, watch::Sender<bool>)> = None;
    let mut compile_counts: HashMap<String, usize> = HashMap::new();
    let mut call_counts: HashMap<String, usize> = HashMap::new();

    for (idx, raw_step) in fixture.steps.iter().enumerate() {
        let step: StepSpec = serde_json::from_value(raw_step.clone())
            .unwrap_or_else(|err| panic!("{} step {idx} decode: {err}", fixture.id));
        let label = format!("{}[step {idx} {}]", fixture.id, step.action);
        let api_version = step.api_version.unwrap_or(API_VERSION);
        let input_raw = step
            .input_raw
            .clone()
            .or_else(|| step.input.as_ref().map(|v| v.to_string()));

        match step.action.as_str() {
            "submitAndAwait" => {
                coord
                    .submit_raw(RawRuntimeCommand {
                        api_version,
                        operation_id: step.operation_id.clone(),
                        method: step.method.clone(),
                        input_raw,
                        expected_generation: None,
                    })
                    .await
                    .unwrap_or_else(|err| panic!("{label}: submit failed: {err}"));
                let receipt = tokio::time::timeout(
                    Duration::from_secs(5),
                    coord.await_operation(&step.operation_id),
                )
                .await
                .unwrap_or_else(|_| panic!("{label}: await timed out"))
                .unwrap_or_else(|err| panic!("{label}: await failed: {err}"));
                assert_receipt(&label, &receipt, step.expect_receipt.as_ref());
            }
            "submit" => {
                let receipt = coord
                    .submit_raw(RawRuntimeCommand {
                        api_version,
                        operation_id: step.operation_id.clone(),
                        method: step.method.clone(),
                        input_raw,
                        expected_generation: None,
                    })
                    .await
                    .unwrap_or_else(|err| panic!("{label}: submit failed: {err}"));
                assert_receipt(&label, &receipt, step.expect_receipt.as_ref());
            }
            "submitExpectError" => {
                let err = coord
                    .submit_raw(RawRuntimeCommand {
                        api_version,
                        operation_id: step.operation_id.clone(),
                        method: step.method.clone(),
                        input_raw,
                        expected_generation: None,
                    })
                    .await
                    .expect_err(&format!("{label}: expected error, got Ok"));
                if let Some(needle) = &step.expect_error_contains {
                    assert!(
                        err.to_string()
                            .to_ascii_lowercase()
                            .contains(&needle.to_ascii_lowercase()),
                        "{label}: error `{err}` does not contain `{needle}`"
                    );
                }
            }
            "await" => {
                let receipt = tokio::time::timeout(
                    Duration::from_secs(5),
                    coord.await_operation(&step.operation_id),
                )
                .await
                .unwrap_or_else(|_| panic!("{label}: await timed out"))
                .unwrap_or_else(|err| panic!("{label}: await failed: {err}"));
                assert_receipt(&label, &receipt, step.expect_receipt.as_ref());
            }
            "cancel" => {
                let cancelled = coord
                    .cancel(&step.operation_id)
                    .await
                    .unwrap_or_else(|err| panic!("{label}: cancel failed: {err}"));
                if let Some(expected) = step.expect_cancelled {
                    assert_eq!(cancelled, expected, "{label}: cancel result mismatch");
                }
            }
            "armBlock" => {
                if let Some((_, release)) = active_block.take() {
                    let _ = release.send(true);
                }
                active_block = Some(host.arm_block(&step.step));
            }
            "waitBlockEntered" => {
                let (entered, _) = active_block
                    .as_mut()
                    .unwrap_or_else(|| panic!("{label}: no armed block"));
                tokio::time::timeout(Duration::from_secs(5), entered.wait_for(|&v| v))
                    .await
                    .unwrap_or_else(|_| panic!("{label}: timed out waiting for block entry"))
                    .unwrap_or_else(|_| panic!("{label}: entered channel closed"));
            }
            "releaseBlock" => {
                if let Some((_, release)) = active_block.take() {
                    let _ = release.send(true);
                }
            }
            "recordCompileCount" => {
                compile_counts.insert(step.r#as.clone(), host.compiles());
            }
            "assertCompileCountEquals" => {
                let want = *compile_counts
                    .get(&step.r#ref)
                    .unwrap_or_else(|| panic!("{label}: unknown ref {}", step.r#ref));
                assert_eq!(host.compiles(), want, "{label}: compile count changed");
            }
            "recordCallCount" => {
                call_counts.insert(step.r#as.clone(), host.total_calls());
            }
            "assertCallCountEquals" => {
                let want = *call_counts
                    .get(&step.r#ref)
                    .unwrap_or_else(|| panic!("{label}: unknown ref {}", step.r#ref));
                assert_eq!(host.total_calls(), want, "{label}: call count changed");
            }
            "assertSnapshot" => {
                assert_snapshot(&label, &coord.snapshot(), step.expect.as_ref());
            }
            "assertAppliedPayload" => {
                let payload = host
                    .applied_payload()
                    .unwrap_or_else(|| panic!("{label}: no applied payload"));
                let got: Value = serde_json::from_str(&payload).expect("parse applied payload");
                let want = step.equals.expect("expected equals payload");
                assert_eq!(got, want, "{label}: applied payload mismatch");
            }
            "reopen" => {
                let prev_id = coord.snapshot().instance_id;
                if let Some((_, release)) = active_block.take() {
                    let _ = release.send(true);
                }
                coord.shutdown().await.expect("shutdown before reopen");
                host = Arc::new(TestHost::new());
                coord = open_coordinator(store.clone(), host.clone(), clock.clone(), tmp.path());
                if step.expect_new_instance_id {
                    assert_ne!(
                        coord.snapshot().instance_id,
                        prev_id,
                        "{label}: reopened coordinator reused instanceId"
                    );
                }
            }
            other => panic!("{label}: unsupported step action `{other}`"),
        }
    }

    if let Some((_, release)) = active_block.take() {
        let _ = release.send(true);
    }
    coord.shutdown().await.expect("final shutdown");
}

async fn run_rollback_matrix_fixture(fixture: &CoordinatorFixture) {
    let initial_input = fixture
        .initial_input
        .as_ref()
        .expect("initialInput")
        .to_string();
    let failing_input = fixture
        .failing_input
        .as_ref()
        .expect("failingInput")
        .to_string();
    let expect_fail = fixture
        .expect_after_failure
        .as_ref()
        .expect("expectAfterFailure");
    let expect_recover = fixture
        .expect_after_reopen_recover
        .as_ref()
        .expect("expectAfterReopenRecover");

    assert_eq!(
        fixture.failure_steps.len(),
        6,
        "expected all 6 rollback failure boundaries"
    );

    for fail_step in &fixture.failure_steps {
        let tmp = TestTempDir::new();
        let store: Arc<dyn CoordinatorStore> =
            Arc::new(FileCoordinatorStore::new(tmp.path()).expect("file store"));
        let clock = Arc::new(ManualClock::default());
        let host = Arc::new(TestHost::new());
        let coord = open_coordinator(store.clone(), host.clone(), clock.clone(), tmp.path());

        // Apply initial plan and start.
        coord
            .submit_raw(RawRuntimeCommand {
                api_version: API_VERSION,
                operation_id: "configure".to_owned(),
                method: "apply".to_owned(),
                input_raw: Some(initial_input.clone()),
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            coord.await_operation("configure").await.unwrap().status,
            ReceiptStatus::Succeeded
        );

        coord
            .submit_raw(RawRuntimeCommand {
                api_version: API_VERSION,
                operation_id: "start".to_owned(),
                method: "start".to_owned(),
                input_raw: None,
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            coord.await_operation("start").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        let old_gen = coord.snapshot().applied_generation;

        // Inject failure at `fail_step` and attempt switching to `failing_input`.
        host.arm_fail(fail_step);
        coord
            .submit_raw(RawRuntimeCommand {
                api_version: API_VERSION,
                operation_id: "switch".to_owned(),
                method: "apply".to_owned(),
                input_raw: Some(failing_input.clone()),
                expected_generation: None,
            })
            .await
            .unwrap();
        let switch_rc = coord.await_operation("switch").await.unwrap();
        assert_eq!(
            switch_rc.status,
            ReceiptStatus::Failed,
            "rollback[{fail_step}]: expected failed switch"
        );

        let snap = coord.snapshot();
        if expect_fail.keep_old_generation {
            assert_eq!(
                snap.applied_generation, old_gen,
                "rollback[{fail_step}]: appliedGeneration changed"
            );
        }
        assert_eq!(
            snap.observed.state, expect_fail.observed_state,
            "rollback[{fail_step}]: observed state after rollback mismatch"
        );
        let got_payload: Value =
            serde_json::from_str(&host.applied_payload().expect("rolled back applied payload"))
                .unwrap();
        assert_eq!(
            got_payload, expect_fail.applied_payload,
            "rollback[{fail_step}]: applied payload after rollback mismatch"
        );

        // Close, reopen from same durable store, and recover.
        coord.shutdown().await.unwrap();
        let reopened_host = Arc::new(TestHost::new());
        let reopened = open_coordinator(store.clone(), reopened_host, clock, tmp.path());
        reopened
            .submit_raw(RawRuntimeCommand {
                api_version: API_VERSION,
                operation_id: "recovery".to_owned(),
                method: "recover".to_owned(),
                input_raw: None,
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            reopened.await_operation("recovery").await.unwrap().status,
            ReceiptStatus::Succeeded,
            "rollback[{fail_step}]: recovery after reopen failed"
        );

        let doc = store.load().expect("load doc after recovery");
        if expect_recover.pending_cleared {
            assert!(
                doc.pending.is_none(),
                "rollback[{fail_step}]: pending was not cleared after recovery: {:?}",
                doc.pending
            );
        }
        let applied = doc.applied.expect("applied document after recovery");
        assert_eq!(
            applied.input, expect_recover.applied_input,
            "rollback[{fail_step}]: recovered applied input mismatch"
        );
        reopened.shutdown().await.unwrap();
    }
}

fn run_node_demand_fixture(fixture: &CoordinatorFixture) {
    assert_eq!(
        fixture.vectors.len(),
        10,
        "expected all 10 ComputeNodeDemand golden vectors"
    );
    for vec in &fixture.vectors {
        let graph: RoutingGraph = serde_json::from_value(vec.graph.clone())
            .unwrap_or_else(|err| panic!("vector `{}` graph decode: {err}", vec.name));
        let mut heavy: BTreeMap<String, HeavyNodeState> = BTreeMap::new();
        for (name, val) in &vec.heavy {
            let st: HeavyNodeState = serde_json::from_value(val.clone())
                .unwrap_or_else(|err| panic!("vector `{}` heavy[{name}] decode: {err}", vec.name));
            heavy.insert(name.clone(), st);
        }
        let got = compute_node_demand(&graph, &vec.selected_map, &heavy, vec.fallback_auto);
        assert_eq!(
            got.len(),
            vec.expect_demand.len(),
            "vector `{}` demand count mismatch: got={got:?}, want={:?}",
            vec.name,
            vec.expect_demand
        );

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct WantDemand {
            needed: bool,
            explicit: bool,
            #[serde(default)]
            probes: Vec<GroupProbe>,
            #[serde(default)]
            pins: BTreeMap<String, String>,
        }

        for (name, want_val) in &vec.expect_demand {
            let want: WantDemand = serde_json::from_value(want_val.clone()).unwrap();
            let actual = got
                .get(name)
                .unwrap_or_else(|| panic!("vector `{}` missing demand for `{name}`", vec.name));
            assert_eq!(
                (actual.needed, actual.explicit),
                (want.needed, want.explicit),
                "vector `{}`[{name}] needed/explicit mismatch",
                vec.name
            );
            assert_eq!(
                actual.probes, want.probes,
                "vector `{}`[{name}] probes mismatch",
                vec.name
            );
            assert_eq!(
                actual.pins, want.pins,
                "vector `{}`[{name}] pins mismatch",
                vec.name
            );
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlatformActionSpec {
    action: String,
    #[serde(default)]
    operation_id: String,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    event: Option<PlatformEvent>,
    #[serde(default)]
    counts: BTreeMap<String, usize>,
    #[serde(default)]
    seconds: i64,
    #[serde(default)]
    revoked: bool,
    #[serde(default)]
    expect: Option<SnapshotCheck>,
}

#[tokio::test]
async fn maintenance_runs_watchdog_and_screen_grace_without_ui_or_tick_commands() {
    let tmp = TestTempDir::new();
    let clock = Arc::new(ManualClock::default());
    let host = Arc::new(TestHost::new());
    let coord = open_coordinator(
        Arc::new(FileCoordinatorStore::new(tmp.path()).unwrap()),
        host.clone(),
        clock.clone(),
        tmp.path(),
    );
    coord
        .submit_raw(RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: "connect".into(),
            method: "connect".into(),
            input_raw: Some(r#"{"nodes":[]}"#.into()),
            expected_generation: None,
        })
        .await
        .unwrap();
    assert_eq!(
        coord.await_operation("connect").await.unwrap().status,
        ReceiptStatus::Succeeded
    );

    // Advance the policy clock before the worker gets the notification.
    for (seq, screen_on, elapsed, effect) in [
        (1, true, 901, "health.probe"),
        (2, false, 121, "awake.false"),
    ] {
        let before = host.call_count(effect);
        let event = serde_json::from_value(serde_json::json!({
            "kind": "screen", "seq": seq, "screenOn": screen_on,
        }))
        .unwrap();
        assert!(coord.platform_event(&event).await.unwrap());
        assert_eq!(host.call_count(effect), before);
        clock.advance_secs(elapsed);
        tokio::time::timeout(Duration::from_secs(3), async {
            while host.call_count(effect) == before {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background effect");
        assert_eq!(host.call_count(effect), before + 1);
    }
    coord.shutdown().await.unwrap();
}

async fn run_platform_events_fixture(fixture: &CoordinatorFixture) {
    // Part 1: networkScenario
    {
        let tmp = TestTempDir::new();
        let store: Arc<dyn CoordinatorStore> =
            Arc::new(FileCoordinatorStore::new(tmp.path()).expect("file store"));
        let clock = Arc::new(ManualClock::default());
        let host = Arc::new(TestHost::new());
        let coord = open_coordinator(store, host.clone(), clock.clone(), tmp.path());

        for (idx, raw) in fixture.network_scenario.iter().enumerate() {
            let step: PlatformActionSpec = serde_json::from_value(raw.clone()).unwrap();
            let label = format!("networkScenario[{idx} {}]", step.action);
            match step.action.as_str() {
                "connect" => {
                    coord
                        .submit_raw(RawRuntimeCommand {
                            api_version: API_VERSION,
                            operation_id: step.operation_id.clone(),
                            method: "connect".to_owned(),
                            input_raw: step.input.as_ref().map(|v| v.to_string()),
                            expected_generation: None,
                        })
                        .await
                        .unwrap();
                    assert_eq!(
                        coord
                            .await_operation(&step.operation_id)
                            .await
                            .unwrap()
                            .status,
                        ReceiptStatus::Succeeded,
                        "{label}"
                    );
                }
                "stop" => {
                    coord
                        .submit_raw(RawRuntimeCommand {
                            api_version: API_VERSION,
                            operation_id: step.operation_id.clone(),
                            method: "stop".to_owned(),
                            input_raw: None,
                            expected_generation: None,
                        })
                        .await
                        .unwrap();
                    assert_eq!(
                        coord
                            .await_operation(&step.operation_id)
                            .await
                            .unwrap()
                            .status,
                        ReceiptStatus::Succeeded,
                        "{label}"
                    );
                }
                "platformEvent" => {
                    let params = serde_json::to_value(step.event.expect("event")).unwrap();
                    coord
                        .submit_engine_command(
                            step.operation_id.clone(),
                            EngineCommand {
                                method: "platform.event".to_owned(),
                                params: Some(params),
                            },
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        coord
                            .await_operation(&step.operation_id)
                            .await
                            .unwrap()
                            .status,
                        ReceiptStatus::Succeeded,
                        "{label}"
                    );
                }
                "platformTick" => {
                    coord
                        .submit_engine_command(
                            step.operation_id.clone(),
                            EngineCommand {
                                method: "platform.tick".to_owned(),
                                params: None,
                            },
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        coord
                            .await_operation(&step.operation_id)
                            .await
                            .unwrap()
                            .status,
                        ReceiptStatus::Succeeded,
                        "{label}"
                    );
                }
                "advanceSeconds" => {
                    clock.advance_secs(step.seconds);
                }
                "assertCallCounts" => {
                    for (name, want) in &step.counts {
                        let got = host.call_count(name);
                        assert_eq!(got, *want, "{label}: call `{name}` count mismatch");
                    }
                }
                "assertSnapshot" => {
                    assert_snapshot(&label, &coord.snapshot(), step.expect.as_ref());
                }
                other => panic!("{label}: unknown action `{other}`"),
            }
        }
        coord.shutdown().await.unwrap();
    }

    // Part 2: serviceAndRevocationScenario
    {
        let tmp = TestTempDir::new();
        let store: Arc<dyn CoordinatorStore> =
            Arc::new(FileCoordinatorStore::new(tmp.path()).expect("file store"));
        let clock = Arc::new(ManualClock::default());
        let mut host = Arc::new(TestHost::new());
        let mut coord = open_coordinator(store.clone(), host.clone(), clock.clone(), tmp.path());

        for (idx, raw) in fixture.service_and_revocation_scenario.iter().enumerate() {
            let step: PlatformActionSpec = serde_json::from_value(raw.clone()).unwrap();
            let label = format!("serviceAndRevocationScenario[{idx} {}]", step.action);
            match step.action.as_str() {
                "connect" => {
                    coord
                        .submit_raw(RawRuntimeCommand {
                            api_version: API_VERSION,
                            operation_id: step.operation_id.clone(),
                            method: "connect".to_owned(),
                            input_raw: step.input.as_ref().map(|v| v.to_string()),
                            expected_generation: None,
                        })
                        .await
                        .unwrap();
                    assert_eq!(
                        coord
                            .await_operation(&step.operation_id)
                            .await
                            .unwrap()
                            .status,
                        ReceiptStatus::Succeeded,
                        "{label}"
                    );
                }
                "recover" => {
                    coord
                        .submit_raw(RawRuntimeCommand {
                            api_version: API_VERSION,
                            operation_id: step.operation_id.clone(),
                            method: "recover".to_owned(),
                            input_raw: None,
                            expected_generation: None,
                        })
                        .await
                        .unwrap();
                    assert_eq!(
                        coord
                            .await_operation(&step.operation_id)
                            .await
                            .unwrap()
                            .status,
                        ReceiptStatus::Succeeded,
                        "{label}"
                    );
                }
                "simulatePlatformDeath" => {
                    host.set_state("platform", false);
                }
                "platformLost" => {
                    coord
                        .platform_lost(step.operation_id.clone(), step.revoked)
                        .await
                        .unwrap_or_else(|err| panic!("{label}: platform_lost failed: {err}"));
                }
                "reopen" => {
                    coord.shutdown().await.unwrap();
                    host = Arc::new(TestHost::new());
                    coord =
                        open_coordinator(store.clone(), host.clone(), clock.clone(), tmp.path());
                }
                "assertSnapshot" => {
                    assert_snapshot(&label, &coord.snapshot(), step.expect.as_ref());
                }
                other => panic!("{label}: unknown action `{other}`"),
            }
        }
        coord.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn wave2_all_golden_coordinator_scenarios_pass() {
    let suite = GoldenSuite::from_workspace().expect("discover spec/golden/");
    assert!(
        suite.coordinator.len() >= 6,
        "expected at least 6 golden coordinator fixtures, got {}",
        suite.coordinator.len()
    );

    let mut executed = 0usize;
    for fixture in &suite.coordinator {
        match fixture.kind {
            CoordinatorFixtureKind::StateMachine => {
                run_state_machine_fixture(fixture).await;
            }
            CoordinatorFixtureKind::RollbackMatrix => {
                run_rollback_matrix_fixture(fixture).await;
            }
            CoordinatorFixtureKind::NodeDemand => {
                run_node_demand_fixture(fixture);
            }
            CoordinatorFixtureKind::PlatformEvents => {
                run_platform_events_fixture(fixture).await;
            }
        }
        executed += 1;
    }

    assert_eq!(executed, suite.coordinator.len());
}
