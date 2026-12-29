//! Asynchronous `tokio` runtime coordinator actor, node demand/reconciliation
//! policy, platform OS event policy, and external process transport supervisor.
//!
//! Only [`RuntimeCoordinator`] owns mutating transitions on [`EngineAdapter`],
//! [`TransportSupervisor`], and [`PlatformLifecycleAdapter`]. Commands are
//! accepted responsively on an actor loop, durably journaled with canonical
//! SHA-256 request fingerprints, serialized for side effects, and fenced by
//! monotonic generations and per-operation [`CancellationToken`]s.

pub mod node_demand;
pub mod node_policy;
mod nodes;
pub mod platform_policy;
pub mod store;
pub mod transport;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use flclashm_api::{
    API_VERSION, BackendEvent, EngineCommand, ErrorCode, MAX_OPERATION_ID_BYTES, NodeSnapshot,
    PlatformEvent, Receipt, ReceiptStatus, RuntimeCommandMethod, RuntimeObservation,
    RuntimeSnapshot, RuntimeState,
};
use flclashm_compiler::{CompileInput, CompilerError, ProfileCompiler, RuntimePlan, TransportSpec};
use flclashm_engine::{EngineAdapter, EngineConfig, EngineError};
use flclashm_platform::PlatformHost;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot, watch};
pub use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub use node_demand::{
    GroupProbe, HEAVY_DEMAND_CHECK_INTERVAL, HEAVY_IDLE_TIMEOUT, HEAVY_PROBE_RETRY_INTERVAL,
    HEAVY_START_POLL_INTERVAL, HeavyNodeState, NodeDemand, RoutingGraph, RoutingGroup,
    compute_node_demand, heavy_startup_timeout, is_demand_managed, is_heavy_node,
    reachable_fallback_groups, wake_backoff,
};
pub use node_policy::{
    NodeDetails, NodePolicyTable, NodeRuntime, ReconcilePlan, StrategyCache, safe_node_metadata,
    strategy_retry_backoff,
};
pub use platform_policy::{
    Clock, HEALTH_PROBE_THROTTLE, ManualClock, NETWORK_RESET_THROTTLE, NoopPlatformEffects,
    NoopPlatformLifecycle, PlatformDecision, PlatformEffects, PlatformLifecycleAdapter,
    PlatformPolicyState, SCREEN_OFF_GRACE, SystemClock, WATCHDOG_PROBE_INTERVAL, plan_excluded_raw,
};
pub use store::{
    AppliedDocument, CoordinatorDocument, CoordinatorStore, DesiredDocument, FileCoordinatorStore,
    InMemoryCoordinatorStore, MAX_RETAINED_RECEIPTS, PendingDocument, PersistedNodeState,
    StoreError,
};
pub use transport::{
    PhysicalDnsProvider, ProcessSupervisorConfig, ProcessTransportSupervisor, TransportLogSink,
};

/// Maximum number of concurrent accepted runtime/engine operations admitted.
const MAX_ACCEPTED_OPERATIONS: usize = 8;

/// Monotonic counter for generated instance IDs when caller omits one.
static INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Errors returned by [`TransportSupervisor`].
#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("transport preparation failed: {0}")]
    PrepareFailed(String),

    #[error("failed to start transport `{node_id}`: {message}")]
    StartFailed { node_id: String, message: String },

    #[error("failed to stop transport `{node_id}`: {message}")]
    StopFailed { node_id: String, message: String },

    #[error("unknown transport node: {0}")]
    UnknownNode(String),
}

/// Separate process supervisor interface for the 6 external transports:
/// `byedpi`, `olcrtc`, `qwdtt`, `stormdns`, `soar`, `naiveproxy`.
#[async_trait]
pub trait TransportSupervisor: Send + Sync {
    /// Prepares external transport configurations and working files for the plan.
    async fn prepare(&self, specs: &[TransportSpec]) -> Result<(), SupervisorError>;

    /// Starts a single external transport process.
    async fn start(&self, spec: &TransportSpec) -> Result<(), SupervisorError>;

    /// Start without blocking the command lane while the listener comes up.
    async fn launch_node(
        &self,
        spec: &TransportSpec,
        strategy: Option<&str>,
    ) -> Result<(), SupervisorError> {
        if strategy.is_some() {
            return Err(SupervisorError::PrepareFailed(
                "strategy override unsupported".into(),
            ));
        }
        self.start(spec).await
    }

    async fn ready(&self, _spec: &TransportSpec) -> bool {
        true
    }

    /// Probe a compiled ByeDPI candidate on an isolated loopback listener.
    async fn probe_strategy(
        &self,
        _spec: &TransportSpec,
        _strategy: &str,
        _urls: &[String],
        _cancel: &CancellationToken,
    ) -> bool {
        false
    }

    /// Stops a single external transport process by `node_id`.
    async fn stop(&self, node_id: &str) -> Result<(), SupervisorError>;

    /// Stops and fences all running external transport processes.
    async fn stop_all(&self) -> Result<(), SupervisorError>;

    /// Observes the health/state of a single transport node.
    async fn observe(&self, node_id: &str) -> Result<RuntimeObservation, SupervisorError>;

    /// Returns read-only snapshots of all supervised transport nodes.
    async fn snapshots(&self) -> Vec<NodeSnapshot>;

    /// Optional batch start hook for a compiled plan (used by rollback & test harnesses).
    async fn start_plan(&self, plan: &RuntimePlan) -> Result<(), SupervisorError> {
        for spec in plan.transports() {
            if !is_demand_managed(spec)
                && let Err(err) = self.start(spec).await
            {
                let _ = self.stop_all().await;
                return Err(err);
            }
        }
        Ok(())
    }

    /// Optional aggregate observation of all supervised transports.
    async fn observe_all(
        &self,
        expected_running: bool,
    ) -> Result<RuntimeObservation, SupervisorError> {
        let state = if expected_running {
            RuntimeState::Running
        } else {
            RuntimeState::Stopped
        };
        Ok(RuntimeObservation {
            state,
            message: None,
            reason: None,
        })
    }
}

/// No-op supervisor used when no external transports are configured.
#[derive(Debug, Default)]
pub struct NoopTransportSupervisor;

#[async_trait]
impl TransportSupervisor for NoopTransportSupervisor {
    async fn prepare(&self, _specs: &[TransportSpec]) -> Result<(), SupervisorError> {
        Ok(())
    }

    async fn start(&self, _spec: &TransportSpec) -> Result<(), SupervisorError> {
        Ok(())
    }

    async fn stop(&self, _node_id: &str) -> Result<(), SupervisorError> {
        Ok(())
    }

    async fn stop_all(&self) -> Result<(), SupervisorError> {
        Ok(())
    }

    async fn observe(&self, _node_id: &str) -> Result<RuntimeObservation, SupervisorError> {
        Ok(RuntimeObservation {
            state: RuntimeState::Stopped,
            message: None,
            reason: None,
        })
    }

    async fn snapshots(&self) -> Vec<NodeSnapshot> {
        Vec::new()
    }
}

/// Asynchronous compiler contract supporting cancellation-aware and raw-JSON compilation.
#[async_trait]
pub trait AsyncPlanCompiler: Send + Sync {
    async fn compile_plan(
        &self,
        input: &Value,
        generation: u64,
        cancel: CancellationToken,
    ) -> Result<Arc<RuntimePlan>, CompilerError>;
}

struct SyncCompilerAdapter {
    gate: Arc<AsyncMutex<()>>,
    inner: Arc<dyn ProfileCompiler>,
}

#[async_trait]
impl AsyncPlanCompiler for SyncCompilerAdapter {
    async fn compile_plan(
        &self,
        input: &Value,
        generation: u64,
        cancel: CancellationToken,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        if cancel.is_cancelled() {
            return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
        }
        let permit = self.gate.clone().lock_owned().await;
        let compiler = Arc::clone(&self.inner);
        let compile_input: CompileInput = if input.is_null() {
            CompileInput::default()
        } else {
            <CompileInput as serde::Deserialize>::deserialize(input)
                .map_err(|err| CompilerError::InvalidJson(err.to_string()))?
        };
        tokio::task::spawn_blocking(move || {
            // Dropping the async caller cannot cancel a blocking compiler.
            let _permit = permit;
            compiler.compile(&compile_input, generation)
        })
        .await
        .map_err(|err| CompilerError::ValidationFailed(err.to_string()))?
    }
}

/// Errors returned when submitting commands to [`RuntimeCoordinatorHandle`].
#[derive(Debug, Error)]
pub enum CoordinatorError {
    #[error("coordinator actor is closed")]
    Closed,

    #[error("operation queue is full")]
    QueueFull,

    #[error("unknown operation: {0}")]
    UnknownOperation(String),

    #[error("operationId reused for a different command: {0}")]
    OperationIdConflict(String),

    #[error("unsupported API version: {0}")]
    UnsupportedVersion(u32),

    #[error("invalid coordinator request: {0}")]
    InvalidRequest(String),

    #[error("no profile configured")]
    NoProfileConfigured,

    #[error("operation superseded")]
    Superseded,

    #[error("storage error: {0}")]
    Storage(#[from] StoreError),
}

/// Runtime command submitted to the coordinator actor.
#[derive(Clone, Debug)]
pub struct RuntimeCommand {
    pub operation_id: String,
    pub method: RuntimeCommandMethod,
    pub input: Option<CompileInput>,
}

/// Extended runtime command supporting raw JSON inputs, `connect`, and explicit `apiVersion`.
#[derive(Clone, Debug)]
pub struct RawRuntimeCommand {
    pub api_version: u32,
    pub operation_id: String,
    pub method: String,
    pub input_raw: Option<String>,
    pub expected_generation: Option<u64>,
}

impl RawRuntimeCommand {
    pub fn from_runtime_command(cmd: RuntimeCommand) -> Self {
        let input_raw = cmd
            .input
            .and_then(|input| serde_json::to_string(&input).ok());
        Self {
            api_version: API_VERSION,
            operation_id: cmd.operation_id,
            method: cmd.method.as_str().to_owned(),
            input_raw,
            expected_generation: None,
        }
    }
}

/// Dependencies required to spawn a [`RuntimeCoordinator`] actor (Wave 0/1 API).
pub struct CoordinatorDeps {
    pub instance_id: String,
    pub host: Arc<dyn PlatformHost>,
    pub compiler: Arc<dyn ProfileCompiler>,
    pub engine: Arc<dyn EngineAdapter>,
    pub transports: Arc<dyn TransportSupervisor>,
    pub channel_capacity: usize,
}

/// Extended configuration for [`RuntimeCoordinator::open`] with durable storage,
/// platform lifecycle, platform OS effects, and deterministic clock.
pub struct CoordinatorConfig {
    pub instance_id: Option<String>,
    pub host: Arc<dyn PlatformHost>,
    pub store: Arc<dyn CoordinatorStore>,
    pub compiler: Arc<dyn AsyncPlanCompiler>,
    pub engine: Arc<dyn EngineAdapter>,
    pub transports: Arc<dyn TransportSupervisor>,
    pub platform: Arc<dyn PlatformLifecycleAdapter>,
    pub effects: Arc<dyn PlatformEffects>,
    pub clock: Arc<dyn Clock>,
    pub channel_capacity: usize,
}

#[derive(Clone)]
struct ExecutionRecord {
    operation_id: String,
    fingerprint: String,
    method: String,
    epoch: u64,
    cancel: CancellationToken,
    receipt: Receipt,
}

struct SharedState {
    instance_id: String,
    closed: bool,
    epoch: u64,
    event_seq: u64,
    document: CoordinatorDocument,
    resident_digest: Option<String>,
    // Unknown can mean either a cold start or a failed cleanup of a live plan.
    // Only this coordinator's observations can establish a prior connection.
    has_observed_running: bool,
    observed: RuntimeObservation,
    started_at: Option<i64>,
    suspended: bool,
    policy: PlatformPolicyState,
    network_pending: bool,
    network_retry_at_ms: Option<i64>,
    ui_session: (u64, bool),
    node_cancel: CancellationToken,
    nodes: NodePolicyTable,
    active_op_id: Option<String>,
    executions: HashMap<String, ExecutionRecord>,
    waiters: HashMap<String, Vec<oneshot::Sender<Result<Receipt, CoordinatorError>>>>,
    snapshot_tx: watch::Sender<RuntimeSnapshot>,
    events: Option<broadcast::Sender<BackendEvent>>,
    catalog_revision: u64,
    store: Arc<dyn CoordinatorStore>,
}

impl SharedState {
    fn check_capacity(&self, stop: bool) -> Result<(), CoordinatorError> {
        let mut pending = self
            .executions
            .values()
            .filter(|e| e.receipt.status == ReceiptStatus::Accepted);
        // Cancellation does not release a slot until the worker has finished.
        let count = pending.clone().count();
        if count > MAX_ACCEPTED_OPERATIONS
            || (count == MAX_ACCEPTED_OPERATIONS
                && (!stop || pending.any(|e| e.method == "stop" && !e.cancel.is_cancelled())))
        {
            return Err(CoordinatorError::QueueFull);
        }
        Ok(())
    }

    fn excluded_on_current_network(&self, applied: &AppliedDocument) -> bool {
        let network = &self.policy.network;
        plan_excluded_raw(
            &applied.plan.payload,
            network.ssid.as_deref(),
            network.transport.as_deref(),
        )
    }

    fn node_commands_available(&self) -> bool {
        !self.closed
            && self.active_op_id.is_none()
            && self.document.desired.running
            && self.observed.state == RuntimeState::Running
    }

    fn node_snapshots(&self) -> Vec<flclashm_api::NodeSnapshot> {
        let mut nodes = self.nodes.snapshots();
        if !self.node_commands_available() || !self.policy.network.available {
            for node in &mut nodes {
                node.can_reselect = false;
            }
        }
        nodes
    }

    fn build_snapshot(&self) -> RuntimeSnapshot {
        let (applied_generation, applied_running) = match &self.document.applied {
            Some(applied) => (applied.plan.generation, applied.running),
            None => (0, false),
        };
        RuntimeSnapshot {
            instance_id: self.instance_id.clone(),
            api_version: API_VERSION,
            seq: self.event_seq,
            nodes: self.node_snapshots(),
            nodes_generation: applied_generation,
            generation: self.document.generation,
            applied_generation,
            desired_running: self.document.desired.running,
            applied_running,
            suspended: self.suspended,
            network_ssid: self.policy.network.ssid.clone(),
            network_transport: self.policy.network.transport.clone(),
            observed: self.observed.clone(),
            operation_id: self
                .document
                .pending
                .as_ref()
                .map(|p| p.operation_id.clone()),
            started_at: self.started_at,
        }
    }

    fn save_document(&mut self, mut next: CoordinatorDocument) -> Result<(), StoreError> {
        next.sequence = self.document.sequence.max(self.event_seq).saturating_add(1);
        self.store.save(&next)?;
        self.document = next;
        Ok(())
    }

    fn publish_snapshot(&mut self) {
        self.event_seq = self.event_seq.saturating_add(1);
        let snap = self.build_snapshot();
        let _ = self.snapshot_tx.send(snap.clone());
        let event = BackendEvent {
            api_version: API_VERSION,
            seq: snap.seq,
            runtime: snap,
            catalog_revision: self.catalog_revision,
            resync_required: false,
        };
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    fn notify_waiters(&mut self, operation_id: &str, receipt: &Receipt) {
        if let Some(waiters) = self.waiters.remove(operation_id) {
            for waiter in waiters {
                let _ = waiter.send(Ok(receipt.clone()));
            }
        }
    }

    fn retain_bounded_executions(&mut self, keep_id: &str) {
        while self.executions.len() > MAX_RETAINED_RECEIPTS {
            let victim = self
                .executions
                .iter()
                .find(|(id, rec)| {
                    id.as_str() != keep_id && rec.receipt.status != ReceiptStatus::Accepted
                })
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                break;
            };
            self.executions.remove(&victim);
        }
    }
}

struct RuntimeEnv {
    compiler: Arc<dyn AsyncPlanCompiler>,
    engine: Arc<dyn EngineAdapter>,
    transports: Arc<dyn TransportSupervisor>,
    platform: Arc<dyn PlatformLifecycleAdapter>,
    effects: Arc<dyn PlatformEffects>,
    clock: Arc<dyn Clock>,
    command_lock: AsyncMutex<()>,
    probe_slot: Arc<tokio::sync::Semaphore>,
    wake: Arc<tokio::sync::Notify>,
    shutdown: CancellationToken,
    state: std::sync::Mutex<SharedState>,
}

impl RuntimeEnv {
    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

enum ActorMessage {
    SubmitRaw {
        command: Box<RawRuntimeCommand>,
        ack: oneshot::Sender<Result<Receipt, CoordinatorError>>,
    },
    SubmitEngineCommand {
        operation_id: String,
        command: EngineCommand,
        ack: oneshot::Sender<Result<Receipt, CoordinatorError>>,
    },
    PlatformLost {
        operation_id: String,
        revoked: bool,
        reply: oneshot::Sender<Result<(), CoordinatorError>>,
    },
    GetOperation {
        operation_id: String,
        reply: oneshot::Sender<Result<Receipt, CoordinatorError>>,
    },
    CancelOperation {
        operation_id: String,
        reply: oneshot::Sender<bool>,
    },
    AwaitOperation {
        operation_id: String,
        reply: oneshot::Sender<Result<Receipt, CoordinatorError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Cloneable handle used by `flclashm-service` and tests to talk to [`RuntimeCoordinator`].
#[derive(Clone)]
pub struct RuntimeCoordinatorHandle {
    tx: mpsc::Sender<ActorMessage>,
    snapshots: watch::Receiver<RuntimeSnapshot>,
    env: Arc<RuntimeEnv>,
}

impl RuntimeCoordinatorHandle {
    /// Submits a typed runtime command and returns its initial `accepted` [`Receipt`].
    pub async fn submit(&self, command: RuntimeCommand) -> Result<Receipt, CoordinatorError> {
        self.submit_raw(RawRuntimeCommand::from_runtime_command(command))
            .await
    }

    /// Submits a raw runtime command (with explicit `apiVersion`, `connect`, or raw JSON input).
    pub async fn submit_raw(
        &self,
        command: RawRuntimeCommand,
    ) -> Result<Receipt, CoordinatorError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        if matches!(command.method.as_str(), "stop" | "runtime.stop") {
            self.tx
                .send(ActorMessage::SubmitRaw {
                    command: Box::new(command),
                    ack: ack_tx,
                })
                .await
                .map_err(|_| CoordinatorError::Closed)?;
            return ack_rx.await.map_err(|_| CoordinatorError::Closed)?;
        }
        self.tx
            .try_send(ActorMessage::SubmitRaw {
                command: Box::new(command),
                ack: ack_tx,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => CoordinatorError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => CoordinatorError::Closed,
            })?;
        ack_rx.await.map_err(|_| CoordinatorError::Closed)?
    }

    /// Serialize catalog changes with the runtime snapshot and its sequence.
    pub fn publish_catalog(&self, revision: u64) {
        let mut st = self.env.lock();
        if !st.closed {
            st.catalog_revision = st.catalog_revision.max(revision);
            st.publish_snapshot();
        }
    }

    /// Submits an `engine.command` (including `platform.event` and `platform.tick`).
    pub async fn submit_engine_command(
        &self,
        operation_id: impl Into<String>,
        command: EngineCommand,
    ) -> Result<Receipt, CoordinatorError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.tx
            .try_send(ActorMessage::SubmitEngineCommand {
                operation_id: operation_id.into(),
                command,
                ack: ack_tx,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => CoordinatorError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => CoordinatorError::Closed,
            })?;
        ack_rx.await.map_err(|_| CoordinatorError::Closed)?
    }

    /// Handles platform service loss (`revoked = false`) or OS VPN revocation (`revoked = true`).
    pub async fn platform_lost(
        &self,
        operation_id: impl Into<String>,
        revoked: bool,
    ) -> Result<(), CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorMessage::PlatformLost {
                operation_id: operation_id.into(),
                revoked,
                reply: reply_tx,
            })
            .await
            .map_err(|_| CoordinatorError::Closed)?;
        reply_rx.await.map_err(|_| CoordinatorError::Closed)?
    }

    /// OS observations are ordered by their source sequence, never by durable command IDs.
    pub async fn platform_event(&self, event: &PlatformEvent) -> Result<bool, CoordinatorError> {
        let _guard = self.env.command_lock.lock().await;
        if self.env.shutdown.is_cancelled() {
            return Err(CoordinatorError::Closed);
        }
        apply_platform_event(&self.env, Some(event))
            .await
            .map_err(|(_, _, msg)| CoordinatorError::InvalidRequest(msg))
    }

    /// Reads the latest known [`Receipt`] for `operation_id`.
    pub async fn operation(
        &self,
        operation_id: impl Into<String>,
    ) -> Result<Receipt, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorMessage::GetOperation {
                operation_id: operation_id.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| CoordinatorError::Closed)?;
        reply_rx.await.map_err(|_| CoordinatorError::Closed)?
    }

    /// Requests explicit cancellation of an accepted (queued or in-flight) operation.
    pub async fn cancel(&self, operation_id: impl Into<String>) -> Result<bool, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorMessage::CancelOperation {
                operation_id: operation_id.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| CoordinatorError::Closed)?;
        reply_rx.await.map_err(|_| CoordinatorError::Closed)
    }

    /// Waits until `operation_id` reaches a terminal status and returns its final [`Receipt`].
    pub async fn await_operation(
        &self,
        operation_id: impl Into<String>,
    ) -> Result<Receipt, CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorMessage::AwaitOperation {
                operation_id: operation_id.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| CoordinatorError::Closed)?;
        reply_rx.await.map_err(|_| CoordinatorError::Closed)?
    }

    /// Returns the latest published [`RuntimeSnapshot`].
    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.snapshots.borrow().clone()
    }

    /// Subscribes to live [`RuntimeSnapshot`] updates.
    pub fn subscribe(&self) -> watch::Receiver<RuntimeSnapshot> {
        self.snapshots.clone()
    }

    /// Returns the last committed `(RuntimePlan, input JSON)` pair if any.
    pub fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)> {
        let st = self.env.lock();
        let applied = st.document.applied.as_ref()?;
        let plan = RuntimePlan::restore(applied.plan.clone()).ok()?;
        Some((plan, applied.input.clone()))
    }

    /// Returns `(applied_input, desired_input)` JSON values for settings ownership reconciliation.
    pub fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
        let st = self.env.lock();
        let applied = st.document.applied.as_ref().map(|a| a.input.clone());
        let desired = st.document.desired.input.clone();
        (applied, desired)
    }

    /// Inspects read-only runtime diagnostics for a single built-in node by name.
    pub fn inspect_node(&self, name: &str) -> Option<NodeDetails> {
        let st = self.env.lock();
        let mut details = st.nodes.inspect_by_name(name)?;
        details.can_reselect &= st.node_commands_available() && st.policy.network.available;
        Some(details)
    }

    /// Gracefully shuts down the coordinator actor, stopping platform, engine, and transports.
    pub async fn shutdown(&self) -> Result<(), CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorMessage::Shutdown { reply: reply_tx })
            .await
            .map_err(|_| CoordinatorError::Closed)?;
        reply_rx.await.map_err(|_| CoordinatorError::Closed)
    }
}

/// `tokio`-driven actor owning runtime state transitions, receipts, rollback, and superseding.
pub struct RuntimeCoordinator {
    env: Arc<RuntimeEnv>,
    rx: mpsc::Receiver<ActorMessage>,
    event_forwarder: tokio::task::JoinHandle<()>,
}

impl RuntimeCoordinator {
    /// Spawns a [`RuntimeCoordinator`] with in-memory storage (backwards-compatible Wave 0/1 entrypoint).
    pub fn spawn(deps: CoordinatorDeps) -> RuntimeCoordinatorHandle {
        let config = CoordinatorConfig {
            instance_id: Some(deps.instance_id),
            host: deps.host,
            store: Arc::new(InMemoryCoordinatorStore::new()),
            compiler: Arc::new(SyncCompilerAdapter {
                gate: Default::default(),
                inner: deps.compiler,
            }),
            engine: deps.engine,
            transports: deps.transports,
            platform: Arc::new(NoopPlatformLifecycle::default()),
            effects: Arc::new(NoopPlatformEffects),
            clock: Arc::new(SystemClock),
            channel_capacity: deps.channel_capacity,
        };
        // InMemoryCoordinatorStore starts empty and always loads cleanly.
        Self::open_internal(config, false)
    }

    /// Opens a [`RuntimeCoordinator`] backed by a durable [`CoordinatorStore`].
    ///
    /// Restores persisted generation, desired/applied state, marks orphaned
    /// accepted/pending operations as `interrupted`, assigns a fresh
    /// `instance_id` when omitted, and initializes `observed.state = Unknown`.
    pub fn open(config: CoordinatorConfig) -> Result<RuntimeCoordinatorHandle, CoordinatorError> {
        let mut doc = config.store.load()?;
        if doc.recover_orphaned_on_open() {
            doc.sequence = doc.sequence.saturating_add(1);
            config.store.save(&doc)?;
        }
        Ok(Self::open_with_doc(config, doc, true))
    }

    fn open_internal(config: CoordinatorConfig, start_unknown: bool) -> RuntimeCoordinatorHandle {
        let doc = config.store.load().unwrap_or_default();
        Self::open_with_doc(config, doc, start_unknown)
    }

    fn open_with_doc(
        config: CoordinatorConfig,
        doc: CoordinatorDocument,
        start_unknown: bool,
    ) -> RuntimeCoordinatorHandle {
        let capacity = config.channel_capacity.clamp(8, 256);
        let (tx, rx) = mpsc::channel(capacity);

        let instance_id = config
            .instance_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(generate_instance_id);

        let initial_observed_state = if start_unknown {
            RuntimeState::Unknown
        } else {
            RuntimeState::Stopped
        };
        let (applied_generation, applied_running) = match &doc.applied {
            Some(a) => (a.plan.generation, a.running),
            None => (0, false),
        };
        let initial_snapshot = RuntimeSnapshot {
            instance_id: instance_id.clone(),
            api_version: API_VERSION,
            seq: doc.sequence,
            nodes: Vec::new(),
            nodes_generation: applied_generation,
            generation: doc.generation,
            applied_generation,
            desired_running: doc.desired.running,
            applied_running,
            suspended: false,
            network_ssid: None,
            network_transport: None,
            observed: RuntimeObservation {
                state: initial_observed_state,
                message: None,
                reason: None,
            },
            operation_id: doc.pending.as_ref().map(|p| p.operation_id.clone()),
            started_at: None,
        };
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);

        // One ordered, bounded stream for catalog and runtime. A slow JNI consumer
        // receives an explicit resync marker. No callbacks under the state mutex.
        let (events, mut rx_events) = broadcast::channel::<BackendEvent>(64);
        let host = config.host;
        let shutdown = CancellationToken::new();
        let event_forwarder = tokio::spawn(async move {
            let mut lost = false;
            loop {
                match rx_events.recv().await {
                    Ok(mut event) => {
                        event.resync_required = std::mem::take(&mut lost);
                        if let Ok(encoded) = serde_json::to_vec(&event) {
                            host.emit_event(&encoded);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => lost = true,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let env = Arc::new(RuntimeEnv {
            compiler: config.compiler,
            engine: config.engine,
            transports: config.transports,
            platform: config.platform,
            effects: config.effects,
            clock: config.clock,
            command_lock: AsyncMutex::new(()),
            probe_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            wake: Arc::new(tokio::sync::Notify::new()),
            shutdown,
            state: std::sync::Mutex::new(SharedState {
                instance_id,
                closed: false,
                epoch: doc.generation,
                event_seq: doc.sequence,
                document: doc,
                resident_digest: None,
                has_observed_running: false,
                observed: RuntimeObservation {
                    state: initial_observed_state,
                    message: None,
                    reason: None,
                },
                started_at: None,
                suspended: false,
                policy: PlatformPolicyState::default(),
                network_pending: false,
                network_retry_at_ms: None,
                ui_session: (0, false),
                node_cancel: CancellationToken::new(),
                nodes: NodePolicyTable::default(),
                active_op_id: None,
                executions: HashMap::new(),
                waiters: HashMap::new(),
                snapshot_tx,
                events: Some(events),
                catalog_revision: 0,
                store: config.store,
            }),
        });

        let actor = Self {
            env: Arc::clone(&env),
            rx,
            event_forwarder,
        };
        tokio::spawn(actor.run());
        tokio::spawn(maintenance(
            Arc::downgrade(&env),
            env.wake.clone(),
            env.shutdown.clone(),
        ));

        RuntimeCoordinatorHandle {
            tx,
            snapshots: snapshot_rx,
            env,
        }
    }

    async fn run(mut self) {
        while let Some(msg) = self.rx.recv().await {
            if !self.handle_message(msg).await {
                break;
            }
        }
        self.env.shutdown.cancel();
    }

    async fn handle_message(&mut self, msg: ActorMessage) -> bool {
        match msg {
            ActorMessage::SubmitRaw { command, ack } => {
                let res = accept_runtime_command(&self.env, *command);
                let _ = ack.send(res);
                true
            }
            ActorMessage::SubmitEngineCommand {
                operation_id,
                command,
                ack,
            } => {
                let res = accept_engine_command(&self.env, operation_id, command);
                let _ = ack.send(res);
                true
            }
            ActorMessage::PlatformLost {
                operation_id,
                revoked,
                reply,
            } => {
                let env = Arc::clone(&self.env);
                tokio::spawn(async move {
                    let res = handle_platform_lost(&env, operation_id, revoked).await;
                    let _ = reply.send(res);
                });
                true
            }
            ActorMessage::GetOperation {
                operation_id,
                reply,
            } => {
                let res = lookup_receipt(&self.env, &operation_id);
                let _ = reply.send(res);
                true
            }
            ActorMessage::CancelOperation {
                operation_id,
                reply,
            } => {
                let cancelled = cancel_operation(&self.env, &operation_id);
                let _ = reply.send(cancelled);
                true
            }
            ActorMessage::AwaitOperation {
                operation_id,
                reply,
            } => {
                await_or_register_waiter(&self.env, operation_id, reply);
                true
            }
            ActorMessage::Shutdown { reply } => {
                debug!("shutting down runtime coordinator");
                shutdown_coordinator(&self.env).await;
                // Drain through the final Stopped event without holding either lock.
                if let Err(err) = (&mut self.event_forwarder).await {
                    warn!(%err, "runtime event forwarder failed");
                }
                let _ = reply.send(());
                false
            }
        }
    }
}

fn generate_instance_id() -> String {
    let seq = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let digest = Sha256::digest(format!("flclashm-instance-{seq}-{nanos}").as_bytes());
    hex::encode(&digest[..16])
}

/// Normalizes a runtime command method wire name (`runtime.apply` or `apply` -> `apply`).
fn normalize_runtime_method(raw: &str) -> Result<String, CoordinatorError> {
    let stripped = raw.strip_prefix("runtime.").unwrap_or(raw);
    match stripped {
        "apply" | "connect" | "start" | "stop" | "restart" | "recover" | "toggle" | "forget"
        | "warm" => Ok(stripped.to_owned()),
        other => Err(CoordinatorError::InvalidRequest(format!(
            "unsupported backend method: {other}"
        ))),
    }
}

/// Serialize in stable key order without changing the order used by the compiler.
/// Writing directly into the digest avoids a second profile-sized buffer.
struct Canonical<'a>(&'a Value);

impl serde::Serialize for Canonical<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_unstable_by_key(|(key, _)| *key);
                serializer.collect_map(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key, Canonical(value))),
                )
            }
            Value::Array(items) => serializer.collect_seq(items.iter().map(Canonical)),
            scalar => scalar.serialize(serializer),
        }
    }
}

pub fn canonical_json_value(value: &Value) -> String {
    serde_json::to_string(&Canonical(value)).expect("serializing a JSON value cannot fail")
}

fn parse_and_fingerprint(
    api_version: u32,
    operation_id: &str,
    method: &str,
    input_raw: Option<&str>,
) -> Result<(String, Option<Value>), CoordinatorError> {
    if api_version != API_VERSION {
        return Err(CoordinatorError::UnsupportedVersion(api_version));
    }
    if operation_id.is_empty() || operation_id.len() > MAX_OPERATION_ID_BYTES {
        return Err(CoordinatorError::InvalidRequest(
            "operationId must contain 1..128 bytes".to_owned(),
        ));
    }

    let parsed_input = match input_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let val: Value = serde_json::from_str(raw)
                .map_err(|err| CoordinatorError::InvalidRequest(format!("invalid JSON: {err}")))?;
            if !val.is_object() {
                return Err(CoordinatorError::InvalidRequest(
                    "input must be a JSON object".to_owned(),
                ));
            }
            Some(val)
        }
        None => None,
    };

    let mut hash = Sha256::new();
    hash.update(format!("v={api_version}|m={method}|i="));
    if let Some(value) = &parsed_input {
        serde_json::to_writer(&mut hash, &Canonical(value))
            .map_err(|err| CoordinatorError::InvalidRequest(err.to_string()))?;
    }
    let fp = hex::encode(hash.finalize());
    Ok((fp, parsed_input))
}

fn accept_runtime_command(
    env: &Arc<RuntimeEnv>,
    cmd: RawRuntimeCommand,
) -> Result<Receipt, CoordinatorError> {
    let method = normalize_runtime_method(&cmd.method)?;
    let (fp, input_val) = parse_and_fingerprint(
        cmd.api_version,
        &cmd.operation_id,
        &method,
        cmd.input_raw.as_deref(),
    )?;

    let (exec_record, prior_desired) = {
        let mut st = env.lock();
        if st.closed {
            return Err(CoordinatorError::Closed);
        }

        // Idempotency & conflict check against in-memory and persisted receipts
        // MUST run before `expected_generation` so retrying an already-accepted
        // operation after it bumped `epoch` returns its receipt instead of `Superseded`.
        if let Some(existing) = st.executions.get(&cmd.operation_id) {
            if existing.fingerprint != fp {
                return Err(CoordinatorError::OperationIdConflict(cmd.operation_id));
            }
            return Ok(existing.receipt.clone());
        }
        if let Some(existing) = st
            .document
            .receipts
            .iter()
            .find(|r| r.operation_id == cmd.operation_id)
        {
            if existing.fingerprint.as_deref() != Some(fp.as_str()) {
                return Err(CoordinatorError::OperationIdConflict(cmd.operation_id));
            }
            return Ok(existing.clone());
        }

        if let Some(expected) = cmd.expected_generation
            && st.epoch != expected
        {
            return Err(CoordinatorError::Superseded);
        }

        let effective_method = if method == "toggle" {
            if st.document.desired.running {
                "stop".to_owned()
            } else {
                "start".to_owned()
            }
        } else {
            method.clone()
        };

        st.check_capacity(effective_method == "stop")?;
        let next_epoch = st.epoch.saturating_add(1);
        let mut next_doc = st.document.clone();
        let prior_desired = next_doc.desired.clone();
        next_doc.generation = next_epoch;

        match effective_method.as_str() {
            "apply" | "connect" | "restart" | "warm" => {
                if let Some(val) = &input_val {
                    next_doc.desired.input = Some(val.clone());
                } else if next_doc.desired.input.is_none() {
                    next_doc.desired.input = Some(Value::Object(Map::new()));
                }
                if effective_method == "connect" {
                    next_doc.desired.running = true;
                } else if effective_method == "warm" {
                    next_doc.desired.running = false;
                }
            }
            "forget" => {
                next_doc.desired = DesiredDocument::default();
            }
            "start" => {
                next_doc.desired.running = true;
                if next_doc.desired.input.is_none() {
                    if let Some(val) = &input_val {
                        next_doc.desired.input = Some(val.clone());
                    } else if let Some(applied) = &next_doc.applied {
                        next_doc.desired.input = Some(applied.input.clone());
                    } else {
                        next_doc.desired.input = Some(Value::Object(Map::new()));
                    }
                }
            }
            "stop" => {
                next_doc.desired.running = false;
                if let Some(applied) = &next_doc.applied {
                    next_doc.desired.input = Some(applied.input.clone());
                }
            }
            "recover" => {
                if let Some(applied) = &next_doc.applied {
                    next_doc.desired.input = Some(applied.input.clone());
                } else {
                    next_doc.desired = DesiredDocument::default();
                }
            }
            _ => {}
        }

        let mut receipt = Receipt::accepted(&cmd.operation_id, &effective_method);
        receipt.fingerprint = Some(fp.clone());
        receipt.generation = Some(next_epoch);

        next_doc.pending = Some(PendingDocument {
            fingerprint: fp.clone(),
            operation_id: cmd.operation_id.clone(),
            method: effective_method.clone(),
            node_id: None,
            generation: next_epoch,
        });
        next_doc.upsert_receipt(receipt.clone());
        st.save_document(next_doc)?;

        // Cancel any previously active / queued operations so they yield immediately.
        if matches!(effective_method.as_str(), "stop" | "forget") {
            st.network_pending = false;
            st.network_retry_at_ms = None;
        }
        st.epoch = next_epoch;
        st.node_cancel.cancel();
        st.node_cancel = CancellationToken::new();
        for existing in st.executions.values() {
            if existing.receipt.status == ReceiptStatus::Accepted {
                existing.cancel.cancel();
            }
        }

        let record = ExecutionRecord {
            operation_id: cmd.operation_id.clone(),
            fingerprint: fp,
            method: effective_method,
            epoch: next_epoch,
            cancel: CancellationToken::new(),
            receipt: receipt.clone(),
        };
        st.active_op_id = Some(cmd.operation_id.clone());
        st.executions.insert(cmd.operation_id, record.clone());
        st.publish_snapshot();
        (record, prior_desired)
    };

    let worker_env = Arc::clone(env);
    let receipt_out = exec_record.receipt.clone();
    tokio::spawn(async move {
        execute_runtime_operation(worker_env, exec_record, prior_desired).await;
    });
    Ok(receipt_out)
}

fn accept_engine_command(
    env: &Arc<RuntimeEnv>,
    operation_id: String,
    command: EngineCommand,
) -> Result<Receipt, CoordinatorError> {
    if command.method.is_empty() || command.method.len() > 128 {
        return Err(CoordinatorError::InvalidRequest(
            "invalid engine command".to_owned(),
        ));
    }
    let encoded_cmd = serde_json::to_string(&command)
        .map_err(|err| CoordinatorError::InvalidRequest(err.to_string()))?;
    let (fp, _) = parse_and_fingerprint(
        API_VERSION,
        &operation_id,
        "engine.command",
        Some(&encoded_cmd),
    )?;

    let exec_record = {
        let mut st = env.lock();
        if st.closed {
            return Err(CoordinatorError::Closed);
        }
        if let Some(existing) = st.executions.get(&operation_id) {
            if existing.fingerprint != fp {
                return Err(CoordinatorError::OperationIdConflict(operation_id));
            }
            return Ok(existing.receipt.clone());
        }
        if let Some(existing) = st
            .document
            .receipts
            .iter()
            .find(|r| r.operation_id == operation_id)
        {
            if existing.fingerprint.as_deref() != Some(fp.as_str()) {
                return Err(CoordinatorError::OperationIdConflict(operation_id));
            }
            return Ok(existing.clone());
        }

        st.check_capacity(false)?;
        let epoch = st.epoch;
        let mut receipt = Receipt::accepted(&operation_id, "engine.command");
        receipt.fingerprint = Some(fp.clone());
        receipt.generation = Some(epoch);

        let mut next_doc = st.document.clone();
        next_doc.upsert_receipt(receipt.clone());
        st.save_document(next_doc)?;

        let record = ExecutionRecord {
            operation_id: operation_id.clone(),
            fingerprint: fp,
            method: "engine.command".to_owned(),
            epoch,
            cancel: CancellationToken::new(),
            receipt: receipt.clone(),
        };
        st.executions.insert(operation_id, record.clone());
        record
    };

    let worker_env = Arc::clone(env);
    let receipt_out = exec_record.receipt.clone();
    tokio::spawn(async move {
        execute_engine_command(worker_env, exec_record, command).await;
    });
    Ok(receipt_out)
}

fn check_current(
    env: &RuntimeEnv,
    exec: &ExecutionRecord,
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    let st = env.lock();
    if st.closed {
        return Err((
            ReceiptStatus::Cancelled,
            ErrorCode::Closed,
            "backend closed".to_owned(),
        ));
    }
    if st.epoch != exec.epoch {
        return Err((
            ReceiptStatus::Cancelled,
            ErrorCode::Superseded,
            "operation superseded".to_owned(),
        ));
    }
    if exec.cancel.is_cancelled() {
        return Err((
            ReceiptStatus::Cancelled,
            ErrorCode::Cancelled,
            "operation cancelled".to_owned(),
        ));
    }
    Ok(())
}

async fn execute_runtime_operation(
    env: Arc<RuntimeEnv>,
    exec: ExecutionRecord,
    prior_desired: DesiredDocument,
) {
    let _cmd_guard = env.command_lock.lock().await;

    let mut hold_attempted = false;
    let mut hold_acquired = false;
    if check_current(&env, &exec).is_ok() {
        hold_attempted = true;
        hold_acquired = env
            .platform
            .begin_operation(&exec.operation_id)
            .await
            .is_ok();
    }

    let result = match check_current(&env, &exec) {
        Err(err) => Err(err),
        Ok(()) => perform_runtime_operation(&env, &exec, &prior_desired).await,
    };

    if hold_attempted {
        // Spawn `end_operation` so awaiting a bounded 5 s window for receipt publication
        // never drops or aborts the underlying platform broker future mid-flight.
        let platform = Arc::clone(&env.platform);
        let op_id = exec.operation_id.clone();
        let release_handle = tokio::spawn(async move {
            let _ = platform.end_operation(&op_id).await;
        });
        if hold_acquired {
            let _ = tokio::time::timeout(Duration::from_secs(5), release_handle).await;
        }
    }

    let mut st = env.lock();
    let already_closed = st.closed;
    let mut final_receipt = exec.receipt.clone();
    match result {
        Ok(()) => {
            final_receipt.status = ReceiptStatus::Succeeded;
            final_receipt.error = None;
            final_receipt.error_code = None;
        }
        Err((status, code, msg)) => {
            // Re-classify cancellation against latest epoch/closed state.
            let (status, code, msg) = if already_closed {
                (
                    ReceiptStatus::Cancelled,
                    ErrorCode::Closed,
                    "backend closed".to_owned(),
                )
            } else if st.epoch != exec.epoch {
                (
                    ReceiptStatus::Cancelled,
                    ErrorCode::Superseded,
                    "operation superseded".to_owned(),
                )
            } else if exec.cancel.is_cancelled() {
                (
                    ReceiptStatus::Cancelled,
                    ErrorCode::Cancelled,
                    "operation cancelled".to_owned(),
                )
            } else {
                (status, code, msg)
            };
            final_receipt.status = status;
            if msg == "VPN permission is required" {
                final_receipt.permission_required = true;
            }
            final_receipt.error_code = Some(code);
            final_receipt.error = Some(msg);

            let needs_persist = !st.document.receipts.iter().any(|r| {
                r.operation_id == exec.operation_id && r.status != ReceiptStatus::Accepted
            });
            if needs_persist {
                // Persist failure/cancellation receipt (including during shutdown so reopen
                // sees `Cancelled/Closed` rather than `Interrupted`), while retaining `pending`
                // on failure so reopen + recover knows an interrupted/failed switch occurred.
                let mut next_doc = st.document.clone();
                if exec.epoch > next_doc.generation {
                    next_doc.generation = exec.epoch;
                }
                if !already_closed
                    && exec.cancel.is_cancelled()
                    && st.epoch == exec.epoch
                    && exec.method != "stop"
                    && exec.method != "forget"
                {
                    next_doc.desired = prior_desired;
                } else if st.epoch == exec.epoch
                    && status == ReceiptStatus::Failed
                    && exec.method == "apply"
                {
                    // A superseded install can leave an uncommitted input in prior_desired.
                    // Retry the last confirmed profile on Start, never the rejected one.
                    next_doc.desired.input = next_doc
                        .applied
                        .as_ref()
                        .map(|applied| applied.input.clone())
                        .or(prior_desired.input);
                }
                next_doc.upsert_receipt(final_receipt.clone());
                if let Err(save_err) = st.save_document(next_doc) {
                    warn!(error = %save_err, "failed to persist failure receipt");
                }
            }
        }
    }

    if let Some(stored) = st.executions.get_mut(&exec.operation_id) {
        stored.receipt = final_receipt.clone();
    }
    if st.active_op_id.as_deref() == Some(exec.operation_id.as_str()) {
        st.active_op_id = None;
    }
    if !already_closed {
        st.publish_snapshot();
    }
    st.notify_waiters(&exec.operation_id, &final_receipt);
    st.retain_bounded_executions(&exec.operation_id);
    env.wake.notify_one();
}

async fn perform_runtime_operation(
    env: &RuntimeEnv,
    exec: &ExecutionRecord,
    prior_desired: &DesiredDocument,
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    check_current(env, exec)?;
    // STOP and FORGET never compile!
    if exec.method == "stop" || exec.method == "forget" {
        let is_forget = exec.method == "forget";
        cleanup_runtime_inner(env, is_forget).await?;
        check_current(env, exec)?;
        let mut st = env.lock();
        if st.epoch != exec.epoch || exec.cancel.is_cancelled() {
            return Err((
                ReceiptStatus::Cancelled,
                ErrorCode::Superseded,
                "operation superseded".to_owned(),
            ));
        }
        let mut committed = st.document.clone();
        if is_forget {
            committed.desired = DesiredDocument::default();
            committed.applied = None;
        } else if let Some(applied) = committed.applied.as_mut() {
            applied.running = false;
            applied.nodes = st.nodes.persisted();
        }
        committed.pending = None;
        let mut ok_receipt = exec.receipt.clone();
        ok_receipt.status = ReceiptStatus::Succeeded;
        committed.upsert_receipt(ok_receipt);
        st.save_document(committed)
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err.to_string()))?;
        if is_forget {
            st.nodes = NodePolicyTable::default();
        }
        st.suspended = false;
        return Ok(());
    }

    // Admission already committed the intent and pending receipt atomically.
    let (previous_doc, mut intent) = {
        let st = env.lock();
        if st.epoch != exec.epoch {
            return Err((
                ReceiptStatus::Cancelled,
                ErrorCode::Superseded,
                "operation superseded".into(),
            ));
        }
        let mut previous = st.document.clone();
        let next = std::mem::replace(&mut previous.desired, prior_desired.clone());
        (previous, next)
    };

    // Compile plan when desired input is present.
    let compiled_plan = if let Some(input_val) = &intent.input {
        let result = tokio::select! {
            biased;
            () = exec.cancel.cancelled() => return check_current(env, exec),
            result = env.compiler.compile_plan(input_val, exec.epoch, exec.cancel.clone()) => result,
        };
        match result {
            Ok(plan) if plan.generation() == exec.epoch => Some(plan),
            result => {
                let (code, message) = match result {
                    Ok(_) => (
                        ErrorCode::Failed,
                        "compiler returned invalid generation".to_owned(),
                    ),
                    Err(err) => (err.error_code(), err.to_string()),
                };
                return preparation_failed(env, exec, &previous_doc, code, message).await;
            }
        }
    } else {
        None
    };

    check_current(env, exec)?;

    let (ssid, transport) = {
        let st = env.lock();
        (
            st.policy.network.ssid.clone(),
            st.policy.network.transport.clone(),
        )
    };
    let mut suspended = intent.running
        && compiled_plan.as_ref().is_some_and(|plan| {
            plan_excluded_raw(plan.payload_json(), ssid.as_deref(), transport.as_deref())
        });
    let mut effective_running = intent.running && !suspended;

    // Pre-flight validation of the final persisted document size before mutating the live
    // engine/runtime, so oversized inputs cannot diverge live runtime from persisted state.
    let validation = {
        let st = env.lock();
        let mut candidate = st.document.clone();
        if let Some(plan) = &compiled_plan {
            let input_for_applied = intent
                .input
                .clone()
                .unwrap_or_else(|| Value::Object(Map::new()));
            candidate.applied = Some(AppliedDocument {
                plan: plan.to_plan_data(),
                input: input_for_applied,
                running: effective_running,
                nodes: st.nodes.persisted(),
            });
        } else if let Some(applied) = candidate.applied.as_mut() {
            applied.running = effective_running;
            applied.nodes = st.nodes.persisted();
        }
        candidate.pending = None;
        let mut ok_receipt = exec.receipt.clone();
        ok_receipt.status = ReceiptStatus::Succeeded;
        candidate.upsert_receipt(ok_receipt);
        candidate
            .validate()
            .and_then(|()| candidate.check_serialized_size())
    };
    if let Err(err) = validation {
        return preparation_failed(env, exec, &previous_doc, ErrorCode::Failed, err.to_string())
            .await;
    }

    let mut apply_err: Option<(ReceiptStatus, ErrorCode, String)> = None;
    let mut handled_in_place = false;

    if let Some(plan) = compiled_plan.as_deref()
        && exec.method != "restart"
        && let Some(prev_applied) = &previous_doc.applied
        && prev_applied.running == effective_running
    {
        let is_resident = {
            let st = env.lock();
            let expected_state = if effective_running {
                RuntimeState::Running
            } else {
                RuntimeState::Stopped
            };
            st.resident_digest.as_deref() == Some(prev_applied.plan.digest.as_str())
                && st.observed.state == expected_state
        };
        if is_resident && observe_runtime(env, effective_running).await.is_ok() {
            if prev_applied.plan.digest == plan.digest() {
                let (desired_selected, close_on_select) = extract_plan_selection_info(plan);
                let live_drifted = env
                    .engine
                    .live_selections()
                    .await
                    .is_some_and(|live| selection_drifted_from_live(&desired_selected, &live));
                if !live_drifted {
                    handled_in_place = true;
                } else if let Ok(old_plan) = RuntimePlan::restore(prev_applied.plan.clone()) {
                    let old_cfg = EngineConfig {
                        generation: old_plan.generation(),
                        digest: old_plan.digest().to_owned(),
                        payload_json: old_plan.payload_json().to_owned(),
                    };
                    let next_cfg = EngineConfig {
                        generation: plan.generation(),
                        digest: plan.digest().to_owned(),
                        payload_json: plan.payload_json().to_owned(),
                    };
                    match env.engine.apply_selection(&old_cfg, &next_cfg).await {
                        Ok(true) => {
                            handled_in_place = true;
                            {
                                let mut st = env.lock();
                                st.resident_digest = Some(plan.digest().to_owned());
                            }
                            if let Err(err) = close_or_reset_connections(env, close_on_select).await
                            {
                                apply_err = Some(map_engine_error(err));
                            } else if let Err(obs_err) =
                                observe_runtime(env, effective_running).await
                            {
                                apply_err = Some(obs_err);
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            handled_in_place = true;
                            apply_err = Some(map_engine_error(err));
                        }
                    }
                }
            } else if let Ok(old_plan) = RuntimePlan::restore(prev_applied.plan.clone()) {
                let old_cfg = EngineConfig {
                    generation: old_plan.generation(),
                    digest: old_plan.digest().to_owned(),
                    payload_json: old_plan.payload_json().to_owned(),
                };
                let next_cfg = EngineConfig {
                    generation: plan.generation(),
                    digest: plan.digest().to_owned(),
                    payload_json: plan.payload_json().to_owned(),
                };
                if selection_only(&old_plan, plan) {
                    let (old_selected, _) = extract_plan_selection_info(&old_plan);
                    let (next_selected, close_on_select) = extract_plan_selection_info(plan);
                    let live_before = env.engine.live_selections().await;
                    let selection_changed = old_selected != next_selected
                        || live_before
                            .as_ref()
                            .is_some_and(|live| selection_drifted_from_live(&next_selected, live));
                    match env.engine.apply_selection(&old_cfg, &next_cfg).await {
                        Ok(true) => {
                            handled_in_place = true;
                            {
                                let mut st = env.lock();
                                st.resident_digest = Some(plan.digest().to_owned());
                            }
                            if selection_changed
                                && let Err(err) =
                                    close_or_reset_connections(env, close_on_select).await
                            {
                                apply_err = Some(map_engine_error(err));
                            } else if let Err(obs_err) =
                                observe_runtime(env, effective_running).await
                            {
                                apply_err = Some(obs_err);
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            handled_in_place = true;
                            apply_err = Some(map_engine_error(err));
                        }
                    }
                } else if live_settings_only(&old_plan, plan) {
                    match env.engine.apply_live_settings(&old_cfg, &next_cfg).await {
                        // Full installation handles losing the final ingress by
                        // switching to a stopped resident plan.
                        Err(EngineError::NoIngress)
                            if matches!(exec.method.as_str(), "apply" | "recover" | "warm") => {}
                        Ok(true) => {
                            handled_in_place = true;
                            {
                                let mut st = env.lock();
                                st.resident_digest = Some(plan.digest().to_owned());
                            }
                            if let Err(obs_err) = observe_runtime(env, effective_running).await {
                                apply_err = Some(obs_err);
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            handled_in_place = true;
                            apply_err = Some(map_engine_error(err));
                        }
                    }
                }
            }
        }
    }

    if !handled_in_place {
        match install_plan(env, exec, compiled_plan.as_deref(), effective_running).await {
            Err(err) => apply_err = Some(err),
            Ok(false) if effective_running => {
                intent.running = false;
                suspended = false;
                effective_running = false;
            }
            Ok(_) => {}
        }
    }

    if let Some(err) = apply_err {
        return rollback_and_fail(env, exec, &previous_doc, err).await;
    }

    check_current(env, exec)?;

    let next_selection = compiled_plan
        .as_deref()
        .filter(|plan| !plan.transports().is_empty())
        .map(extract_selected_from_plan);
    let save_err = {
        let mut st = env.lock();
        if st.epoch != exec.epoch || exec.cancel.is_cancelled() {
            return Err((
                ReceiptStatus::Cancelled,
                ErrorCode::Superseded,
                "operation superseded".to_owned(),
            ));
        }
        let mut committed = st.document.clone();
        committed.desired.running = intent.running;
        if let Some(plan) = compiled_plan {
            let input_for_applied = intent
                .input
                .take()
                .unwrap_or_else(|| Value::Object(Map::new()));
            committed.applied = Some(AppliedDocument {
                plan: plan.to_plan_data(),
                input: input_for_applied,
                running: effective_running,
                nodes: st.nodes.persisted(),
            });
        } else if let Some(applied) = committed.applied.as_mut() {
            applied.running = effective_running;
            applied.nodes = st.nodes.persisted();
        }
        committed.pending = None;
        let mut ok_receipt = exec.receipt.clone();
        ok_receipt.status = ReceiptStatus::Succeeded;
        committed.upsert_receipt(ok_receipt);
        match st.save_document(committed) {
            Ok(()) => {
                st.suspended = suspended;
                if let Some(selected) = next_selection {
                    st.nodes.set_selected(selected);
                }
                None
            }
            Err(err) => Some((ReceiptStatus::Failed, ErrorCode::Failed, err.to_string())),
        }
    };
    if let Some(err) = save_err {
        return rollback_and_fail(env, exec, &previous_doc, err).await;
    }
    Ok(())
}

async fn install_plan(
    env: &RuntimeEnv,
    exec: &ExecutionRecord,
    plan: Option<&RuntimePlan>,
    running: bool,
) -> Result<bool, (ReceiptStatus, ErrorCode, String)> {
    cleanup_runtime(env).await?;
    check_current(env, exec)?;

    if let Some(plan) = plan {
        // 1. transports.prepare
        env.transports
            .prepare(plan.transports())
            .await
            .map_err(|err| {
                (
                    ReceiptStatus::Failed,
                    ErrorCode::NodeStartFailed,
                    err.to_string(),
                )
            })?;
        {
            let selected = extract_selected_from_plan(plan);
            let mut st = env.lock();
            st.nodes.prepare(plan.transports(), selected);
            if !running {
                st.nodes.mark_all_stopped();
            }
        }
        check_current(env, exec)?;

        // 2. transports.start (when running)
        if running {
            env.transports.start_plan(plan).await.map_err(|err| {
                (
                    ReceiptStatus::Failed,
                    ErrorCode::NodeStartFailed,
                    err.to_string(),
                )
            })?;
            {
                let mut st = env.lock();
                for spec in plan.transports() {
                    if !is_demand_managed(spec) {
                        st.nodes.mark_running(&spec.node_id);
                    }
                }
            }
            check_current(env, exec)?;
        }

        // 3. engine.apply
        let engine_cfg = EngineConfig {
            generation: plan.generation(),
            digest: plan.digest().to_owned(),
            payload_json: plan.payload_json().to_owned(),
        };
        env.engine
            .apply_config(&engine_cfg)
            .await
            .map_err(map_engine_error)?;
        {
            let mut st = env.lock();
            st.resident_digest = Some(plan.digest().to_owned());
        }
        check_current(env, exec)?;
    }

    if running {
        if let Some(plan) = plan
            && plan_requires_vpn(plan)
        {
            let granted = env
                .platform
                .vpn_permission()
                .await
                .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
            if !granted {
                return Err((
                    ReceiptStatus::Failed,
                    ErrorCode::Failed,
                    "VPN permission is required".to_owned(),
                ));
            }
        }

        // 4. engine.start + ingress check
        env.engine.start().await.map_err(map_engine_error)?;
        match env.engine.check_ingress().await {
            Err(EngineError::NoIngress)
                if matches!(exec.method.as_str(), "apply" | "recover" | "warm") =>
            {
                cleanup_runtime(env).await?;
                observe_runtime(env, false).await?;
                // Stop leaves the applied configuration in the engine. As for
                // warm, the attached UI can now prepare its light transports.
                if let Some(plan) = plan {
                    env.lock().resident_digest = Some(plan.digest().to_owned());
                }
                return Ok(false);
            }
            result => result.map_err(map_engine_error)?,
        }
        check_current(env, exec)?;

        // 5. platform.start
        if let Some(plan) = plan {
            env.platform
                .start(plan)
                .await
                .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
        }
        check_current(env, exec)?;

        // 6. platformStarted initial screen/awake policy effects
        let (screen_active, awake) = {
            let now_ms = env.clock.now_ms();
            let mut st = env.lock();
            st.policy.on_started(now_ms)
        };
        env.effects
            .screen_active(screen_active)
            .await
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
        env.effects
            .awake(awake)
            .await
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
        check_current(env, exec)?;
    }

    observe_runtime(env, running).await?;
    Ok(running)
}

async fn cleanup_runtime(env: &RuntimeEnv) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    cleanup_runtime_inner(env, false).await
}

async fn cleanup_runtime_inner(
    env: &RuntimeEnv,
    forget_engine: bool,
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    let platform_res = env.platform.stop().await;
    let engine_res = if forget_engine {
        env.engine.forget().await
    } else {
        env.engine.stop().await
    };
    let transport_res = env.transports.stop_all().await;

    let mut errors = Vec::new();
    if let Err(err) = platform_res {
        errors.push(err);
    }
    if let Err(err) = engine_res {
        errors.push(err.to_string());
    }
    if let Err(err) = transport_res {
        errors.push(err.to_string());
    }

    let mut st = env.lock();
    st.resident_digest = None;
    st.nodes.mark_all_stopped();
    st.started_at = None;
    if errors.is_empty() {
        st.observed = RuntimeObservation {
            state: RuntimeState::Stopped,
            message: None,
            reason: None,
        };
        Ok(())
    } else {
        let joined = errors.join("; ");
        st.observed = RuntimeObservation {
            state: RuntimeState::Unknown,
            message: Some("runtime cleanup failed".to_owned()),
            reason: None,
        };
        Err((ReceiptStatus::Failed, ErrorCode::Failed, joined))
    }
}

async fn observe_runtime(
    env: &RuntimeEnv,
    expected_running: bool,
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    let expected = if expected_running {
        RuntimeState::Running
    } else {
        RuntimeState::Stopped
    };

    let diag = env.engine.diagnose().await.map_err(map_engine_error)?;
    if diag.state != expected {
        return Err((
            ReceiptStatus::Failed,
            ErrorCode::Failed,
            format!("engine observed {:?}, expected {:?}", diag.state, expected),
        ));
    }

    let transport_obs = env
        .transports
        .observe_all(expected_running)
        .await
        .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err.to_string()))?;
    if transport_obs.state != expected {
        return Err((
            ReceiptStatus::Failed,
            ErrorCode::Failed,
            format!(
                "transports observed {:?}, expected {:?}",
                transport_obs.state, expected
            ),
        ));
    }

    let platform_obs = env
        .platform
        .observe()
        .await
        .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
    if platform_obs.state != expected {
        return Err((
            ReceiptStatus::Failed,
            ErrorCode::Failed,
            format!(
                "platform observed {:?}, expected {:?}",
                platform_obs.state, expected
            ),
        ));
    }

    let now_ms = env.clock.now_ms();
    let mut st = env.lock();
    st.observed = RuntimeObservation {
        state: expected,
        message: None,
        reason: None,
    };
    st.has_observed_running |= expected_running;
    if expected_running && st.started_at.is_none() {
        st.started_at = Some(now_ms.max(1));
    }
    Ok(())
}

// A superseded install can already have torn down the previous connection.
// A preparation error alone must never interrupt a still-resident plan.
async fn preparation_failed(
    env: &RuntimeEnv,
    exec: &ExecutionRecord,
    previous: &CoordinatorDocument,
    code: ErrorCode,
    message: String,
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    check_current(env, exec)?;
    let error = (ReceiptStatus::Failed, code, message);
    let restore = previous.desired.running
        && previous.applied.as_ref().is_some_and(|applied| {
            let st = env.lock();
            applied.running
                && st.has_observed_running
                && !st.suspended
                && st.document.desired.running
                && (st.resident_digest.as_deref() != Some(applied.plan.digest.as_str())
                    || st.observed.state != RuntimeState::Running)
                && !st.excluded_on_current_network(applied)
        });
    if restore {
        return rollback_and_fail(env, exec, previous, error).await;
    }
    Err(error)
}

async fn rollback_and_fail(
    env: &RuntimeEnv,
    exec: &ExecutionRecord,
    previous: &CoordinatorDocument,
    original_err: (ReceiptStatus, ErrorCode, String),
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    let superseded = {
        let st = env.lock();
        st.closed || st.epoch != exec.epoch
    };
    if superseded {
        let _ = cleanup_runtime(env).await;
        return Err(original_err);
    }

    if let Some(prev_applied) = &previous.applied
        && let Ok(restored_plan) = RuntimePlan::restore(prev_applied.plan.clone())
    {
        let should_run = prev_applied.running
            && previous.desired.running
            && !env.lock().excluded_on_current_network(prev_applied);
        let rollback_exec = ExecutionRecord {
            operation_id: format!("rollback-{}", exec.operation_id),
            fingerprint: String::new(),
            method: "rollback".to_owned(),
            epoch: exec.epoch,
            cancel: CancellationToken::new(),
            receipt: exec.receipt.clone(),
        };
        if install_plan(
            env,
            &rollback_exec,
            Some(restored_plan.as_ref()),
            should_run,
        )
        .await
        .is_err()
        {
            let _ = cleanup_runtime(env).await;
        }
    } else {
        let _ = cleanup_runtime(env).await;
    }

    Err(original_err)
}

async fn execute_engine_command(
    env: Arc<RuntimeEnv>,
    exec: ExecutionRecord,
    command: EngineCommand,
) {
    let _cmd_guard = env.command_lock.lock().await;

    let outcome = match check_current(&env, &exec) {
        Err(err) => Err(err),
        Ok(()) => match command.method.as_str() {
            "platform.event" | "platform.tick" => execute_platform_command(&env, &command).await,
            "connections.close" => env
                .engine
                .close_connections(flclashm_engine::ConnectionCloseFilter::default())
                .await
                .map(|_| ())
                .map_err(map_engine_error),
            _ => env
                .engine
                .execute_command(&command)
                .await
                .map_err(map_engine_error),
        },
    };

    let mut st = env.lock();
    let already_closed = st.closed;
    let mut final_receipt = exec.receipt.clone();
    match outcome {
        Ok(()) => {
            final_receipt.status = ReceiptStatus::Succeeded;
            final_receipt.error = None;
            final_receipt.error_code = None;
        }
        Err((status, code, msg)) => {
            final_receipt.status = status;
            final_receipt.error_code = Some(code);
            final_receipt.error = Some(msg);
        }
    }

    let needs_persist = !st
        .document
        .receipts
        .iter()
        .any(|r| r.operation_id == exec.operation_id && r.status != ReceiptStatus::Accepted);
    if needs_persist {
        let mut next_doc = st.document.clone();
        next_doc.upsert_receipt(final_receipt.clone());
        let _ = st.save_document(next_doc);
    }
    if let Some(stored) = st.executions.get_mut(&exec.operation_id) {
        stored.receipt = final_receipt.clone();
    }
    if !already_closed {
        st.publish_snapshot();
    }
    st.notify_waiters(&exec.operation_id, &final_receipt);
    st.retain_bounded_executions(&exec.operation_id);
}

async fn execute_platform_command(
    env: &RuntimeEnv,
    command: &EngineCommand,
) -> Result<(), (ReceiptStatus, ErrorCode, String)> {
    let event: Option<PlatformEvent> = if command.method == "platform.event" {
        let Some(params) = &command.params else {
            return Err((
                ReceiptStatus::Failed,
                ErrorCode::Failed,
                "missing platform.event params".to_owned(),
            ));
        };
        let parsed: PlatformEvent = serde_json::from_value(params.clone())
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err.to_string()))?;
        Some(parsed)
    } else {
        None
    };

    apply_platform_event(env, event.as_ref()).await.map(|_| ())
}

async fn apply_platform_event(
    env: &RuntimeEnv,
    event: Option<&PlatformEvent>,
) -> Result<bool, (ReceiptStatus, ErrorCode, String)> {
    let now_ms = env.clock.now_ms();
    let decision = {
        let st = env.lock();
        let running = st.document.desired.running && st.observed.state == RuntimeState::Running;
        st.policy.plan(event, running, now_ms)
    };
    if decision.ignored {
        return Ok(false);
    }

    if let Some(active) = decision.screen_active {
        env.effects
            .screen_active(active)
            .await
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
    }
    if let Some(dns) = &decision.system_dns {
        env.effects
            .system_dns(dns)
            .await
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
    }
    if decision.reset_network {
        env.effects
            .reset_network()
            .await
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
    }
    if let Some(awake) = decision.set_awake {
        env.effects
            .awake(awake)
            .await
            .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
    }

    if decision.probe_health {
        let healthy = env.effects.probe_health().await.unwrap_or(false);
        if !healthy {
            env.effects
                .reset_network()
                .await
                .map_err(|err| (ReceiptStatus::Failed, ErrorCode::Failed, err))?;
        }
    }

    let mut st = env.lock();
    let meta_changed = st.policy.commit(event, &decision, now_ms);
    if event.is_some_and(|ev| ev.kind == flclashm_api::PlatformEventKind::Network) {
        st.network_pending = true;
        st.network_retry_at_ms = None;
        if decision.network_changed || decision.network_recovered || !st.policy.network.available {
            st.nodes.reset_heavy_backoff();
            st.node_cancel.cancel();
            st.node_cancel = CancellationToken::new();
        }
    }
    if event.is_some() {
        env.wake.notify_one();
    }
    if meta_changed {
        st.publish_snapshot();
    }
    Ok(true)
}

fn network_recovery_backoff_ms(failures: u32) -> i64 {
    2_000i64
        .saturating_mul(1i64 << failures.saturating_sub(1).min(5))
        .min(60_000)
}

// No timer while idle. Commands and OS observations wake this single worker;
// the command mutex serializes effects, but never blocks admission or Stop.
async fn maintenance(
    weak: std::sync::Weak<RuntimeEnv>,
    wake: Arc<tokio::sync::Notify>,
    shutdown: CancellationToken,
) {
    let mut delay = None;
    let mut network_recover: Option<(String, u64)> = None;
    let mut network_failures: u32 = 0;
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            () = wake.notified() => {},
            () = async {
                if let Some(duration) = delay {
                    tokio::time::sleep(duration).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
        let Some(env) = weak.upgrade() else { return };
        let _guard = env.command_lock.lock().await;
        if let Some((op_id, net_seq)) = network_recover.take() {
            match lookup_receipt(&env, &op_id) {
                Ok(rc) if rc.status == ReceiptStatus::Accepted => {
                    network_recover = Some((op_id, net_seq));
                }
                Ok(rc) if rc.status == ReceiptStatus::Failed => {
                    let mut st = env.lock();
                    if st.network_pending && st.policy.network.seq == net_seq {
                        network_failures = network_failures.saturating_add(1);
                        let backoff_ms = network_recovery_backoff_ms(network_failures);
                        st.network_retry_at_ms =
                            Some(env.clock.now_ms().saturating_add(backoff_ms));
                    } else {
                        network_failures = 0;
                    }
                }
                _ => {
                    network_failures = 0;
                }
            }
        }
        let (running, reconcile, retry_wait) = {
            let mut st = env.lock();
            if st.closed {
                return;
            }
            if st.active_op_id.is_some() {
                delay = None;
                continue;
            }
            let running = st.observed.state == RuntimeState::Running && st.document.desired.running;
            let needs_reconcile = st.network_pending
                && st.document.desired.running
                && st.document.applied.as_ref().is_some_and(|applied| {
                    // A failed suspension and rollback can leave the engine stopped
                    // while the last committed policy still says "not suspended".
                    if !(st.suspended || (st.has_observed_running && applied.running)) {
                        return false;
                    }
                    let excluded = st.excluded_on_current_network(applied);
                    let expected = if excluded {
                        RuntimeState::Stopped
                    } else {
                        RuntimeState::Running
                    };
                    st.suspended != excluded || st.observed.state != expected
                });
            if !needs_reconcile {
                st.network_pending = false;
                st.network_retry_at_ms = None;
                network_failures = 0;
            }
            let retry_wait = if needs_reconcile {
                let now_ms = env.clock.now_ms();
                st.network_retry_at_ms
                    .map(|at| at.saturating_sub(now_ms))
                    .filter(|&rem| rem > 0)
                    .map(|rem| Duration::from_millis(rem as u64))
            } else {
                None
            };
            let reconcile = (needs_reconcile && retry_wait.is_none())
                .then_some((st.epoch, st.policy.network.seq));
            (running, reconcile, retry_wait)
        };
        if let Some((generation, net_seq)) = reconcile {
            let op_id = format!("network-{}", generate_instance_id());
            let result = accept_runtime_command(
                &env,
                RawRuntimeCommand {
                    api_version: API_VERSION,
                    operation_id: op_id.clone(),
                    method: "recover".into(),
                    input_raw: None,
                    expected_generation: Some(generation),
                },
            );
            if result.is_ok() {
                network_recover = Some((op_id, net_seq));
                delay = None;
            } else {
                network_failures = network_failures.saturating_add(1);
                let backoff_ms = network_recovery_backoff_ms(network_failures);
                env.lock().network_retry_at_ms =
                    Some(env.clock.now_ms().saturating_add(backoff_ms));
                delay = Some(Duration::from_millis(backoff_ms as u64));
            }
            continue;
        }
        delay = nodes::reconcile(&env, running).await;
        if running {
            if let Err((_, _, msg)) = apply_platform_event(&env, None).await {
                warn!(%msg, "platform timer failed");
            }
            let st = env.lock();
            let next = [st.policy.next_probe_ms, st.policy.release_at_ms]
                .into_iter()
                .flatten()
                .min();
            if let Some(ms) = next {
                let timer =
                    Duration::from_millis(ms.saturating_sub(env.clock.now_ms()).max(1000) as u64);
                delay = Some(delay.map_or(timer, |d| d.min(timer)));
            }
        }
        if let Some(wait) = retry_wait {
            delay = Some(delay.map_or(wait, |d| d.min(wait)));
        }
    }
}

async fn handle_platform_lost(
    env: &Arc<RuntimeEnv>,
    operation_id: String,
    revoked: bool,
) -> Result<(), CoordinatorError> {
    let (generation, wanted, suspended) = {
        let st = env.lock();
        (st.epoch, st.document.desired.running, st.suspended)
    };
    if !wanted || (suspended && !revoked) {
        return Ok(());
    }

    let method = if revoked {
        "stop"
    } else {
        let obs = env
            .platform
            .observe()
            .await
            .map_err(CoordinatorError::InvalidRequest)?;
        if obs.state == RuntimeState::Running {
            return Ok(());
        }
        "recover"
    };

    accept_runtime_command(
        env,
        RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: operation_id.clone(),
            method: method.to_owned(),
            input_raw: None,
            expected_generation: Some(generation),
        },
    )?;

    let (tx, rx) = oneshot::channel();
    await_or_register_waiter(env, operation_id, tx);
    let receipt = rx.await.map_err(|_| CoordinatorError::Closed)??;
    if receipt.status == ReceiptStatus::Succeeded {
        Ok(())
    } else {
        Err(CoordinatorError::InvalidRequest(
            receipt
                .error
                .unwrap_or_else(|| "platform recovery failed".to_owned()),
        ))
    }
}

fn lookup_receipt(env: &RuntimeEnv, operation_id: &str) -> Result<Receipt, CoordinatorError> {
    let st = env.lock();
    if let Some(exec) = st.executions.get(operation_id) {
        return Ok(exec.receipt.clone());
    }
    if let Some(receipt) = st
        .document
        .receipts
        .iter()
        .find(|r| r.operation_id == operation_id)
    {
        return Ok(receipt.clone());
    }
    Err(CoordinatorError::UnknownOperation(operation_id.to_owned()))
}

fn cancel_operation(env: &RuntimeEnv, operation_id: &str) -> bool {
    let st = env.lock();
    let Some(exec) = st.executions.get(operation_id) else {
        return false;
    };
    if exec.receipt.status != ReceiptStatus::Accepted {
        return false;
    }
    if st
        .document
        .receipts
        .iter()
        .any(|r| r.operation_id == operation_id && r.status != ReceiptStatus::Accepted)
    {
        return false;
    }
    exec.cancel.cancel();
    true
}

fn await_or_register_waiter(
    env: &RuntimeEnv,
    operation_id: String,
    reply: oneshot::Sender<Result<Receipt, CoordinatorError>>,
) {
    let mut st = env.lock();
    if let Some(exec) = st.executions.get(&operation_id) {
        if exec.receipt.status != ReceiptStatus::Accepted {
            let _ = reply.send(Ok(exec.receipt.clone()));
        } else {
            st.waiters.entry(operation_id).or_default().push(reply);
        }
        return;
    }
    if let Some(receipt) = st
        .document
        .receipts
        .iter()
        .find(|r| r.operation_id == operation_id)
        .cloned()
    {
        let _ = reply.send(Ok(receipt));
        return;
    }
    let _ = reply.send(Err(CoordinatorError::UnknownOperation(operation_id)));
}

async fn shutdown_coordinator(env: &Arc<RuntimeEnv>) {
    env.shutdown.cancel();
    {
        let mut st = env.lock();
        st.closed = true;
        st.node_cancel.cancel();
        for exec in st.executions.values() {
            exec.cancel.cancel();
        }
    }

    // A cancelled, isolated candidate must finish reaping its process before
    // the next backend can reuse the runtime directory.
    let _probe = env.probe_slot.acquire().await;
    let _cmd_guard = env.command_lock.lock().await;
    let _ = env.platform.stop().await;
    let _ = env.transports.stop_all().await;
    let _ = env.engine.stop().await;

    let mut st = env.lock();
    let pending_ids: Vec<String> = st
        .executions
        .iter()
        .filter(|(_, e)| e.receipt.status == ReceiptStatus::Accepted)
        .map(|(id, _)| id.clone())
        .collect();
    let mut next_doc = st.document.clone();
    let mut cancelled_any = false;
    for id in pending_ids {
        if let Some(exec) = st.executions.get_mut(&id) {
            exec.receipt.status = ReceiptStatus::Cancelled;
            exec.receipt.error_code = Some(ErrorCode::Closed);
            exec.receipt.error = Some("backend closed".to_owned());
            let final_r = exec.receipt.clone();
            next_doc.upsert_receipt(final_r.clone());
            cancelled_any = true;
            st.notify_waiters(&id, &final_r);
        }
    }
    if cancelled_any {
        let _ = st.save_document(next_doc);
    }
    for (_, waiters) in std::mem::take(&mut st.waiters) {
        for waiter in waiters {
            let _ = waiter.send(Err(CoordinatorError::Closed));
        }
    }
    st.nodes.mark_all_stopped();
    st.started_at = None;
    st.observed = RuntimeObservation {
        state: RuntimeState::Stopped,
        message: None,
        reason: None,
    };
    st.publish_snapshot();
    st.events.take();
}

fn plan_requires_vpn(plan: &RuntimePlan) -> bool {
    serde_json::from_str::<Value>(plan.payload_json())
        .ok()
        .and_then(|v| {
            v.get("coreState")?
                .get("vpn-props")?
                .get("enable")?
                .as_bool()
        })
        .unwrap_or(false)
}

fn extract_plan_selection_info(plan: &RuntimePlan) -> (BTreeMap<String, String>, bool) {
    let Ok(val) = serde_json::from_str::<Value>(plan.payload_json()) else {
        return (BTreeMap::new(), false);
    };
    let mut selected = BTreeMap::new();
    if let Some(map) = val.get("selected-map").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(target) = v.as_str() {
                selected.insert(k.clone(), target.to_owned());
            }
        }
    }
    let close_on_select = val
        .get("closeConnectionsOnSelect")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (selected, close_on_select)
}

fn selection_drifted_from_live(
    desired: &BTreeMap<String, String>,
    live: &BTreeMap<String, String>,
) -> bool {
    desired
        .iter()
        .any(|(group, target)| live.get(group) != Some(target))
}

async fn close_or_reset_connections(
    env: &RuntimeEnv,
    close_on_select: bool,
) -> Result<(), EngineError> {
    let method = if close_on_select {
        "connections.close"
    } else {
        "connections.reset"
    };
    env.engine
        .execute_command(&EngineCommand {
            method: method.to_owned(),
            params: None,
        })
        .await
}

fn selection_only(previous: &RuntimePlan, next: &RuntimePlan) -> bool {
    fn strip(plan: &RuntimePlan) -> Option<Value> {
        let mut val: Value = serde_json::from_str(plan.payload_json()).ok()?;
        let obj = val.as_object_mut()?;
        obj.remove("selected-map");
        obj.remove("closeConnectionsOnSelect");
        obj.remove("excludeSSIDs");
        obj.remove("suspendRules");
        if let Some(state) = obj.get_mut("coreState").and_then(Value::as_object_mut) {
            state.remove("current-profile-name");
        }
        Some(val)
    }
    match (strip(previous), strip(next)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

fn live_settings_only(previous: &RuntimePlan, next: &RuntimePlan) -> bool {
    const LIVE_KEYS: [&str; 8] = [
        "mode",
        "log-level",
        "tcp-concurrent",
        "unified-delay",
        "find-process-mode",
        "allow-lan",
        "mixed-port",
        "external-controller",
    ];
    fn strip(plan: &RuntimePlan) -> Option<Value> {
        let mut val: Value = serde_json::from_str(plan.payload_json()).ok()?;
        let obj = val.as_object_mut()?;
        obj.remove("excludeSSIDs");
        obj.remove("suspendRules");
        let system_proxy = obj
            .get("coreState")
            .and_then(|s| s.get("vpn-props"))
            .and_then(|v| v.get("systemProxy"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for section in ["config", "patch"] {
            let fields = obj.get_mut(section)?.as_object_mut()?;
            for key in LIVE_KEYS {
                // A system proxy endpoint is baked into VpnService.Builder.
                if key == "mixed-port" && system_proxy {
                    continue;
                }
                fields.remove(key);
            }
        }
        Some(val)
    }
    match (strip(previous), strip(next)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

fn extract_selected_from_plan(plan: &RuntimePlan) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(val) = serde_json::from_str::<Value>(plan.payload_json()) else {
        return out;
    };
    if let Some(map) = val.get("selected-map").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

fn map_engine_error(err: EngineError) -> (ReceiptStatus, ErrorCode, String) {
    match err {
        EngineError::Cancelled => (
            ReceiptStatus::Cancelled,
            ErrorCode::Cancelled,
            err.to_string(),
        ),
        other => (ReceiptStatus::Failed, ErrorCode::Failed, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use flclashm_api::{ErrorCode, ReceiptStatus, RuntimeCommandMethod, RuntimeState};
    use flclashm_compiler::{CompileInput, DefaultProfileCompiler};
    use flclashm_engine::test_support::MockEngineAdapter;
    use flclashm_engine::{
        ConnectionCloseFilter, EngineAdapter, EngineConfig, EngineDiagnostics, EngineError,
        TrafficSnapshot, TunOptions,
    };
    use flclashm_platform::TunSource;
    use flclashm_platform::test_support::MockPlatformHost;
    use tokio::sync::Notify;

    use super::{
        CoordinatorDeps, CoordinatorError, NoopTransportSupervisor, RuntimeCommand,
        RuntimeCoordinator,
    };

    #[test]
    fn fingerprint_preserves_existing_receipts_and_input_key_order() {
        use sha2::{Digest, Sha256};
        let raw = r#"{"z":true,"a":[{"y":"a\nb","x":1},null]}"#;
        let canonical = r#"v=1|m=apply|i={"a":[{"x":1,"y":"a\nb"},null],"z":true}"#;
        let (fp, input) = super::parse_and_fingerprint(1, "id", "apply", Some(raw)).unwrap();
        assert_eq!(fp, hex::encode(Sha256::digest(canonical)));
        assert_eq!(input.unwrap().to_string(), raw);
    }

    #[tokio::test]
    async fn lagging_event_consumer_is_told_to_resync_before_receiving_newer_revisions() {
        let host = Arc::new(MockPlatformHost::new("/tmp/coord-events"));
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "events".into(),
            host: host.clone(),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine: Arc::new(MockEngineAdapter::new()),
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 8,
        });
        // The current-thread executor cannot drain the stream before the first yield.
        for rev in 1..=100 {
            handle.publish_catalog(rev);
        }
        handle.publish_catalog(99);
        let seq = handle.snapshot().seq;
        tokio::time::timeout(Duration::from_secs(3), async {
            while host.emitted_events().last().is_none_or(|frame| {
                serde_json::from_slice::<super::BackendEvent>(frame)
                    .unwrap()
                    .seq
                    != seq
            }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let events: Vec<super::BackendEvent> = host
            .emitted_events()
            .iter()
            .map(|frame| serde_json::from_slice(frame).unwrap())
            .collect();
        assert!(events[0].resync_required);
        assert!(events.windows(2).all(|pair| {
            !pair[1].resync_required
                && pair[0].seq + 1 == pair[1].seq
                && pair[0].catalog_revision <= pair[1].catalog_revision
        }));
        let last = events.last().unwrap();
        assert_eq!(last.catalog_revision, 100);
        assert_eq!(last.runtime.seq, seq);
        handle
            .submit(RuntimeCommand {
                operation_id: "start".into(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("start").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert_eq!(handle.snapshot().observed.state, RuntimeState::Running);
        handle.shutdown().await.unwrap();
        let final_event: super::BackendEvent =
            serde_json::from_slice(host.emitted_events().last().unwrap()).unwrap();
        assert_eq!(final_event.runtime, handle.snapshot());
        assert_eq!(final_event.runtime.observed.state, RuntimeState::Stopped);
    }

    #[tokio::test]
    async fn coordinator_runs_apply_start_stop_and_idempotency() {
        let host = Arc::new(MockPlatformHost::new("/tmp/coord-test"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let engine = Arc::new(MockEngineAdapter::new());
        let transports = Arc::new(NoopTransportSupervisor);

        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "inst-1".to_owned(),
            host: host.clone(),
            compiler,
            engine: engine.clone(),
            transports,
            channel_capacity: 16,
        });

        let accepted = handle
            .submit(RuntimeCommand {
                operation_id: "op-apply".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .expect("apply accepted");
        assert_eq!(accepted.status, ReceiptStatus::Accepted);

        let done = handle.await_operation("op-apply").await.unwrap();
        assert_eq!(done.status, ReceiptStatus::Succeeded);
        assert!(!engine.is_running());

        let replay = handle
            .submit(RuntimeCommand {
                operation_id: "op-apply".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();
        assert_eq!(replay.status, ReceiptStatus::Succeeded);

        let conflict = handle
            .submit(RuntimeCommand {
                operation_id: "op-apply".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await;
        assert!(matches!(
            conflict,
            Err(CoordinatorError::OperationIdConflict(_))
        ));

        handle
            .submit(RuntimeCommand {
                operation_id: "op-start".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: None,
            })
            .await
            .unwrap();
        let started = handle.await_operation("op-start").await.unwrap();
        assert_eq!(started.status, ReceiptStatus::Succeeded);
        assert!(engine.is_running());
        assert_eq!(handle.snapshot().observed.state, RuntimeState::Running);

        handle
            .submit(RuntimeCommand {
                operation_id: "op-stop".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await
            .unwrap();
        let stopped = handle.await_operation("op-stop").await.unwrap();
        assert_eq!(stopped.status, ReceiptStatus::Succeeded);
        assert!(!engine.is_running());

        handle.shutdown().await.unwrap();
    }

    #[derive(Default)]
    struct BlockingEngine {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        running: std::sync::atomic::AtomicBool,
        stop_failures: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl EngineAdapter for BlockingEngine {
        async fn probe_member(&self, proxy: &str, _: &str, _: &str) -> bool {
            assert_ne!(
                proxy, "outer",
                "successful leaf should end the health check"
            );
            proxy == "leaf"
        }

        async fn apply_config(&self, _config: &EngineConfig) -> Result<(), EngineError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }

        async fn start(&self) -> Result<(), EngineError> {
            self.running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn stop(&self) -> Result<(), EngineError> {
            use std::sync::atomic::Ordering::SeqCst;
            self.running.store(false, SeqCst);
            if let Ok(remaining) = self
                .stop_failures
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            {
                if remaining == 2 {
                    // Let the next command supersede this install during cleanup.
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                return Err(EngineError::StopFailed("injected cleanup failure".into()));
            }
            Ok(())
        }

        async fn start_tun(
            &self,
            _source: TunSource,
            _options: TunOptions,
        ) -> Result<(), EngineError> {
            Ok(())
        }

        async fn stop_tun(&self) -> Result<(), EngineError> {
            Ok(())
        }

        async fn update_dns(&self, _servers: &[String]) -> Result<(), EngineError> {
            Ok(())
        }

        async fn close_connections(
            &self,
            _filter: ConnectionCloseFilter,
        ) -> Result<u64, EngineError> {
            Ok(0)
        }

        async fn traffic_snapshot(&self) -> Result<TrafficSnapshot, EngineError> {
            Ok(TrafficSnapshot::default())
        }

        async fn diagnose(&self) -> Result<EngineDiagnostics, EngineError> {
            Ok(EngineDiagnostics {
                state: if self.running.load(std::sync::atomic::Ordering::SeqCst) {
                    RuntimeState::Running
                } else {
                    RuntimeState::Stopped
                },
                engine_name: "blocking".to_owned(),
                engine_version: "0.0.0".to_owned(),
                ..EngineDiagnostics::default()
            })
        }
    }

    #[tokio::test]
    async fn group_health_check_stops_at_first_success() {
        let probes = ["outer", "leaf", "failed"].map(|proxy| super::GroupProbe {
            proxy: proxy.into(),
            ..Default::default()
        });
        assert!(super::nodes::probe_groups(&BlockingEngine::default(), &probes).await);
    }

    #[test]
    fn pending_strategy_scans_take_turns_and_skip_stopped_nodes() {
        let config = serde_json::json!({
            "mode":"auto", "fallbackArgs":"-s1", "strategies":["-s1","-s2"],
            "strategyTest":{"urls":["https://example.org/"]}
        });
        let specs = ["a", "b", "c"].map(|id| {
            serde_json::from_value(serde_json::json!({
                "nodeId": id, "name": id, "type":"byedpi", "host":"127.0.0.1",
                "port":2345, "udp":false, "files":{"config":config.to_string()}
            }))
            .unwrap()
        });
        let mut table = super::NodePolicyTable::default();
        table.prepare(&specs, Default::default());
        for id in ["a", "c"] {
            table.mark_running(id);
        }
        for expected in ["a", "c", "a", "c"] {
            let node = table.next_strategy_node("wifi", 0).unwrap();
            assert_eq!(node.spec.node_id, expected);
            node.select_network("wifi".into(), 0);
            node.selection_pending = true;
        }
    }

    #[tokio::test]
    async fn invalid_profile_on_cold_start_does_not_launch_persisted_plan() {
        let store = Arc::new(super::InMemoryCoordinatorStore::new());
        let open = |engine: Arc<MockEngineAdapter>| {
            RuntimeCoordinator::open(super::CoordinatorConfig {
                instance_id: None,
                host: Arc::new(MockPlatformHost::new("/tmp/coord-cold-invalid")),
                store: store.clone(),
                compiler: Arc::new(super::SyncCompilerAdapter {
                    gate: Default::default(),
                    inner: Arc::new(DefaultProfileCompiler::default()),
                }),
                engine,
                transports: Arc::new(NoopTransportSupervisor),
                platform: Arc::new(super::NoopPlatformLifecycle::default()),
                effects: Arc::new(super::NoopPlatformEffects),
                clock: Arc::new(super::SystemClock),
                channel_capacity: 16,
            })
            .unwrap()
        };
        let first = open(Arc::new(MockEngineAdapter::new()));
        first
            .submit(RuntimeCommand {
                operation_id: "start".into(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();
        assert_eq!(
            first.await_operation("start").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        first.shutdown().await.unwrap();

        let engine = Arc::new(MockEngineAdapter::new());
        let reopened = open(engine.clone());
        let snapshot = reopened.snapshot();
        assert!(snapshot.desired_running && snapshot.applied_running);
        assert_eq!(snapshot.observed.state, RuntimeState::Unknown);
        reopened
            .submit_raw(super::RawRuntimeCommand {
                api_version: flclashm_api::API_VERSION,
                operation_id: "invalid".into(),
                method: "apply".into(),
                input_raw: Some(r#"{"version":1,"profile":{"id":"b","text":"rules: ["}}"#.into()),
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            reopened
                .await_operation("invalid")
                .await
                .unwrap()
                .error_code,
            Some(ErrorCode::ProfileInvalid)
        );
        assert_eq!(engine.applied_generation(), None);
        assert!(!engine.is_running());
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_profile_after_superseded_install_restores_running_plan() {
        superseded_install(false, 0).await;
    }

    #[tokio::test]
    async fn invalid_profile_after_two_cleanup_failures_restores_running_plan() {
        superseded_install(false, 2).await;
    }

    #[tokio::test]
    async fn stop_supersedes_rollback_after_invalid_profile() {
        superseded_install(true, 0).await;
    }

    async fn superseded_install(stop_during_rollback: bool, cleanup_failures: usize) {
        let engine = Arc::new(BlockingEngine::default());
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "inst-restore".to_owned(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-restore")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine: engine.clone(),
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });
        let submit = |id: &str, method: &str, input: &str| {
            handle.submit_raw(super::RawRuntimeCommand {
                api_version: flclashm_api::API_VERSION,
                operation_id: id.into(),
                method: method.into(),
                input_raw: Some(input.into()),
                expected_generation: None,
            })
        };
        let good = serde_json::to_string(&CompileInput::default()).unwrap();
        submit("first", "connect", &good).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), engine.entered.notified())
            .await
            .unwrap();
        engine.release.notify_one();
        assert_eq!(
            handle.await_operation("first").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert_eq!(handle.snapshot().observed.state, RuntimeState::Running);
        engine
            .stop_failures
            .store(cleanup_failures, std::sync::atomic::Ordering::SeqCst);
        submit(
            "A",
            "apply",
            r#"{"version":1,"profile":{"id":"a","text":"rules: ['MATCH,REJECT']"}}"#,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), engine.entered.notified())
            .await
            .unwrap();
        submit(
            "B",
            "apply",
            r#"{"version":1,"profile":{"id":"b","text":"rules: ["}}"#,
        )
        .await
        .unwrap();
        engine.release.notify_one();
        // The invalid second profile must restore the original plan.
        tokio::time::timeout(Duration::from_secs(3), engine.entered.notified())
            .await
            .expect("rollback started");
        if stop_during_rollback {
            handle
                .submit(RuntimeCommand {
                    operation_id: "stop".into(),
                    method: RuntimeCommandMethod::Stop,
                    input: None,
                })
                .await
                .unwrap();
        }
        engine.release.notify_one();
        assert_eq!(
            handle.await_operation("A").await.unwrap().status,
            ReceiptStatus::Cancelled
        );
        let result = handle.await_operation("B").await.unwrap();
        if stop_during_rollback {
            assert_eq!(result.error_code, Some(ErrorCode::Superseded));
            assert_eq!(
                handle.await_operation("stop").await.unwrap().status,
                ReceiptStatus::Succeeded
            );
            let snapshot = handle.snapshot();
            assert!(!snapshot.desired_running && !snapshot.applied_running);
            assert_eq!(snapshot.observed.state, RuntimeState::Stopped);
        } else {
            assert_eq!(result.error_code, Some(ErrorCode::ProfileInvalid));
            let snapshot = handle.snapshot();
            assert!(snapshot.desired_running && snapshot.applied_running);
            assert_eq!(snapshot.applied_generation, 1);
            assert_eq!(snapshot.observed.state, RuntimeState::Running);
            let (applied, desired) = handle.runtime_inputs();
            assert_eq!(desired, applied);
        }
        assert_eq!(
            engine.running.load(std::sync::atomic::Ordering::SeqCst),
            !stop_during_rollback
        );
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_stops_still_count_towards_queue_capacity() {
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "stop-capacity".into(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-stop-capacity")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine: Arc::new(MockEngineAdapter::new()),
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });
        let guard = handle.env.command_lock.lock().await;
        for index in 0..=super::MAX_ACCEPTED_OPERATIONS {
            let id = format!("stop-{index}");
            handle
                .submit(RuntimeCommand {
                    operation_id: id.clone(),
                    method: RuntimeCommandMethod::Stop,
                    input: None,
                })
                .await
                .unwrap();
            assert!(handle.cancel(id).await.unwrap());
        }
        let overflow = handle
            .submit(RuntimeCommand {
                operation_id: "overflow".into(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await;
        assert!(matches!(overflow, Err(CoordinatorError::QueueFull)));
        drop(guard);
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn newer_stop_supersedes_blocked_apply_without_deadlock() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let engine = Arc::new(BlockingEngine {
            entered: entered.clone(),
            release: release.clone(),
            ..Default::default()
        });
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "inst-sup".to_owned(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-sup")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine,
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });

        handle
            .submit(RuntimeCommand {
                operation_id: "slow-apply".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("apply entered");

        for index in 1..=super::MAX_ACCEPTED_OPERATIONS {
            let result = handle
                .submit_engine_command(
                    format!("queue-{index}"),
                    flclashm_api::EngineCommand {
                        method: "connections.close".into(),
                        params: None,
                    },
                )
                .await;
            if index < super::MAX_ACCEPTED_OPERATIONS {
                assert_eq!(result.unwrap().status, ReceiptStatus::Accepted);
            } else {
                assert!(matches!(result, Err(super::CoordinatorError::QueueFull)));
            }
        }
        handle
            .submit(RuntimeCommand {
                operation_id: "preempt-stop".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await
            .unwrap();

        release.notify_one();

        let slow_rc = handle.await_operation("slow-apply").await.unwrap();
        assert_eq!(slow_rc.status, ReceiptStatus::Cancelled);
        assert_eq!(slow_rc.error_code, Some(ErrorCode::Superseded));

        for index in 1..super::MAX_ACCEPTED_OPERATIONS {
            let result = handle
                .await_operation(format!("queue-{index}"))
                .await
                .unwrap();
            assert_eq!(result.status, ReceiptStatus::Cancelled);
        }
        let stop_rc = handle.await_operation("preempt-stop").await.unwrap();
        assert_eq!(stop_rc.status, ReceiptStatus::Succeeded);
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idempotent_expected_generation_warm_forget_and_invalid_input() {
        let host = Arc::new(MockPlatformHost::new("/tmp/coord-wave2-review"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let engine = Arc::new(MockEngineAdapter::new());
        let transports = Arc::new(NoopTransportSupervisor);

        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "inst-review".to_owned(),
            host,
            compiler,
            engine: engine.clone(),
            transports,
            channel_capacity: 16,
        });

        let warm_cmd = super::RawRuntimeCommand {
            api_version: flclashm_api::API_VERSION,
            operation_id: "op-warm".to_owned(),
            method: "warm".to_owned(),
            input_raw: Some(serde_json::to_string(&CompileInput::default()).unwrap()),
            expected_generation: Some(0),
        };
        let first = handle.submit_raw(warm_cmd.clone()).await.unwrap();
        assert_eq!(first.status, ReceiptStatus::Accepted);
        let done = handle.await_operation("op-warm").await.unwrap();
        assert_eq!(done.status, ReceiptStatus::Succeeded);
        assert!(!engine.is_running());
        assert!(handle.applied().is_some());
        let (applied_in, desired_in) = handle.runtime_inputs();
        assert!(applied_in.is_some());
        assert!(desired_in.is_some());

        // Retrying the same operationId with its original expected_generation must return
        // the idempotent receipt rather than failing with Superseded.
        let retry = handle.submit_raw(warm_cmd).await.unwrap();
        assert_eq!(retry.status, ReceiptStatus::Succeeded);

        // Invalid CompileInput must fail instead of silently compiling default empty input.
        handle
            .submit_raw(super::RawRuntimeCommand {
                api_version: flclashm_api::API_VERSION,
                operation_id: "op-bad-input".to_owned(),
                method: "apply".to_owned(),
                input_raw: Some(r#"{"version":"not-a-number"}"#.to_owned()),
                expected_generation: None,
            })
            .await
            .unwrap();
        let bad_rc = handle.await_operation("op-bad-input").await.unwrap();
        assert_eq!(bad_rc.status, ReceiptStatus::Failed);
        assert_eq!(bad_rc.error_code, Some(ErrorCode::ProfileInvalid));
        assert_eq!(handle.runtime_inputs(), (applied_in, desired_in));
        handle
            .submit(RuntimeCommand {
                operation_id: "start-after-invalid-apply".into(),
                method: RuntimeCommandMethod::Start,
                input: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle
                .await_operation("start-after-invalid-apply")
                .await
                .unwrap()
                .status,
            ReceiptStatus::Succeeded
        );
        assert!(engine.is_running());

        // `forget` must clear applied plan and desired state without compiling.
        handle
            .submit_raw(super::RawRuntimeCommand {
                api_version: flclashm_api::API_VERSION,
                operation_id: "op-forget".to_owned(),
                method: "forget".to_owned(),
                input_raw: None,
                expected_generation: None,
            })
            .await
            .unwrap();
        let forgot = handle.await_operation("op-forget").await.unwrap();
        assert_eq!(forgot.status, ReceiptStatus::Succeeded);
        assert!(handle.applied().is_none());
        assert_eq!(handle.runtime_inputs(), (None, None));

        handle.shutdown().await.unwrap();
    }

    #[test]
    fn file_coordinator_store_accepts_go_null_collections_and_writes_0600() {
        let dir =
            std::env::temp_dir().join(format!("flclashm-coord-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = super::FileCoordinatorStore::new(&dir).unwrap();

        let go_null_doc = r#"{
            "version": 1,
            "generation": 0,
            "sequence": 1,
            "desired": { "running": false },
            "receipts": null
        }"#;
        std::fs::write(store.path(), go_null_doc).unwrap();
        let loaded = super::CoordinatorStore::load(&store).unwrap();
        assert!(loaded.receipts.is_empty());

        super::CoordinatorStore::save(&store, &loaded).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn forget_clears_node_table_and_invokes_engine_forget() {
        let host = Arc::new(MockPlatformHost::new("/tmp/coord-forget-nodes"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let engine = Arc::new(MockEngineAdapter::new());
        let transports = Arc::new(NoopTransportSupervisor);

        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "inst-forget-nodes".to_owned(),
            host,
            compiler,
            engine: engine.clone(),
            transports,
            channel_capacity: 16,
        });

        let input = CompileInput {
            version: 1,
            profile: Some(flclashm_compiler::RawProfile {
                id: "p-byedpi".to_owned(),
                text: "proxies:\n  - {name: DPI, type: byedpi, strategy: '-s1'}\nrules: ['MATCH,DPI']\n"
                    .to_owned(),
                ..flclashm_compiler::RawProfile::default()
            }),
            ..CompileInput::default()
        };
        handle
            .submit(RuntimeCommand {
                operation_id: "op-apply-dpi".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(input),
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("op-apply-dpi").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        let node_name = handle
            .snapshot()
            .nodes
            .first()
            .expect("compiled node must appear in snapshot")
            .name
            .clone();
        assert!(handle.inspect_node(&node_name).is_some());
        assert_eq!(engine.applied_generation(), Some(1));

        // `stop` must preserve the node table and applied plan.
        handle
            .submit(RuntimeCommand {
                operation_id: "op-stop-dpi".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("op-stop-dpi").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert_eq!(handle.snapshot().nodes.len(), 1);
        assert_eq!(engine.applied_generation(), Some(1));

        // `forget` must clear the node table and invoke `engine.forget()`.
        handle
            .submit_raw(super::RawRuntimeCommand {
                api_version: flclashm_api::API_VERSION,
                operation_id: "op-forget-dpi".to_owned(),
                method: "forget".to_owned(),
                input_raw: None,
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle
                .await_operation("op-forget-dpi")
                .await
                .unwrap()
                .status,
            ReceiptStatus::Succeeded
        );
        assert!(handle.snapshot().nodes.is_empty());
        assert!(handle.inspect_node(&node_name).is_none());
        assert_eq!(engine.applied_generation(), None);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_persists_cancelled_closed_receipt_for_inflight_operation() {
        let dir = std::env::temp_dir().join(format!(
            "flclashm-coord-shutdown-persist-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let engine = Arc::new(BlockingEngine {
            entered: entered.clone(),
            release: release.clone(),
            ..Default::default()
        });
        let store = Arc::new(super::FileCoordinatorStore::new(&dir).unwrap());
        let handle = RuntimeCoordinator::open(super::CoordinatorConfig {
            instance_id: Some("inst-shutdown-persist".to_owned()),
            host: Arc::new(MockPlatformHost::new(&dir)),
            store: store.clone(),
            compiler: Arc::new(super::SyncCompilerAdapter {
                gate: Default::default(),
                inner: Arc::new(DefaultProfileCompiler::default()),
            }),
            engine,
            transports: Arc::new(NoopTransportSupervisor),
            platform: Arc::new(super::NoopPlatformLifecycle::default()),
            effects: Arc::new(super::NoopPlatformEffects),
            clock: Arc::new(super::SystemClock),
            channel_capacity: 16,
        })
        .unwrap();

        handle
            .submit(RuntimeCommand {
                operation_id: "op-inflight-shutdown".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("apply entered");

        // Start shutdown while `apply_config` is blocked, then release the engine.
        let shutdown_handle = handle.clone();
        let shutdown_task = tokio::spawn(async move { shutdown_handle.shutdown().await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        release.notify_one();
        shutdown_task.await.unwrap().unwrap();

        // Reopen from disk and verify the receipt was persisted as `Cancelled/Closed`,
        // not recovered as `Interrupted`.
        let reopened = RuntimeCoordinator::open(super::CoordinatorConfig {
            instance_id: Some("inst-shutdown-reopen".to_owned()),
            host: Arc::new(MockPlatformHost::new(&dir)),
            store: Arc::new(super::FileCoordinatorStore::new(&dir).unwrap()),
            compiler: Arc::new(super::SyncCompilerAdapter {
                gate: Default::default(),
                inner: Arc::new(DefaultProfileCompiler::default()),
            }),
            engine: Arc::new(MockEngineAdapter::new()),
            transports: Arc::new(NoopTransportSupervisor),
            platform: Arc::new(super::NoopPlatformLifecycle::default()),
            effects: Arc::new(super::NoopPlatformEffects),
            clock: Arc::new(super::SystemClock),
            channel_capacity: 16,
        })
        .unwrap();
        let rc = reopened.operation("op-inflight-shutdown").await.unwrap();
        assert_eq!(rc.status, ReceiptStatus::Cancelled);
        assert_eq!(rc.error_code, Some(ErrorCode::Closed));
        reopened.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FailCommitOnceStore {
        inner: super::InMemoryCoordinatorStore,
        fail_generation: std::sync::atomic::AtomicU64,
    }

    impl super::CoordinatorStore for FailCommitOnceStore {
        fn load(&self) -> Result<super::CoordinatorDocument, super::StoreError> {
            self.inner.load()
        }

        fn save(&self, doc: &super::CoordinatorDocument) -> Result<(), super::StoreError> {
            let target = self
                .fail_generation
                .load(std::sync::atomic::Ordering::SeqCst);
            if target != 0 && doc.generation == target && doc.pending.is_none() {
                self.fail_generation
                    .store(0, std::sync::atomic::Ordering::SeqCst);
                return Err(super::StoreError::InvalidDocument(
                    "simulated commit persistence failure".to_owned(),
                ));
            }
            self.inner.save(doc)
        }
    }

    #[tokio::test]
    async fn commit_save_failure_rolls_back_live_runtime_and_size_check_enforces_limit() {
        let mut doc = super::CoordinatorDocument::default();
        doc.desired.input = Some(serde_json::json!({ "blob": "x".repeat(4096) }));
        assert!(doc.check_serialized_size_within(1024).is_err());
        assert!(doc.check_serialized_size_within(16 * 1024).is_ok());

        let store = Arc::new(FailCommitOnceStore {
            inner: super::InMemoryCoordinatorStore::new(),
            fail_generation: std::sync::atomic::AtomicU64::new(0),
        });
        let engine = Arc::new(MockEngineAdapter::new());
        let handle = RuntimeCoordinator::open(super::CoordinatorConfig {
            instance_id: Some("inst-commit-rollback".to_owned()),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-commit-rollback")),
            store: store.clone(),
            compiler: Arc::new(super::SyncCompilerAdapter {
                gate: Default::default(),
                inner: Arc::new(DefaultProfileCompiler::default()),
            }),
            engine: engine.clone(),
            transports: Arc::new(NoopTransportSupervisor),
            platform: Arc::new(super::NoopPlatformLifecycle::default()),
            effects: Arc::new(super::NoopPlatformEffects),
            clock: Arc::new(super::SystemClock),
            channel_capacity: 16,
        })
        .unwrap();

        // Generation 1: connect and verify running.
        handle
            .submit_raw(super::RawRuntimeCommand {
                api_version: flclashm_api::API_VERSION,
                operation_id: "op-connect-1".to_owned(),
                method: "connect".to_owned(),
                input_raw: Some(serde_json::to_string(&CompileInput::default()).unwrap()),
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("op-connect-1").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert!(engine.is_running());
        assert_eq!(engine.applied_generation(), Some(1));

        // Generation 2: fail final commit save; live runtime must roll back to generation 1.
        store
            .fail_generation
            .store(2, std::sync::atomic::Ordering::SeqCst);
        handle
            .submit(RuntimeCommand {
                operation_id: "op-apply-2".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();
        let rc2 = handle.await_operation("op-apply-2").await.unwrap();
        assert_eq!(rc2.status, ReceiptStatus::Failed);
        assert!(engine.is_running(), "live engine must roll back to running");
        assert_eq!(
            engine.applied_generation(),
            Some(1),
            "live engine must roll back to generation 1 plan"
        );

        handle.shutdown().await.unwrap();
    }

    struct FailingBeginPlatform {
        begins: std::sync::atomic::AtomicUsize,
        ends: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl super::PlatformLifecycleAdapter for FailingBeginPlatform {
        async fn start(&self, _plan: &super::RuntimePlan) -> Result<(), String> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), String> {
            Ok(())
        }

        async fn observe(&self) -> Result<flclashm_api::RuntimeObservation, String> {
            Ok(flclashm_api::RuntimeObservation {
                state: RuntimeState::Stopped,
                message: None,
                reason: None,
            })
        }

        async fn begin_operation(&self, _operation_id: &str) -> Result<(), String> {
            self.begins
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("begin_operation timed out".to_owned())
        }

        async fn end_operation(&self, _operation_id: &str) -> Result<(), String> {
            self.ends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn begin_operation_failure_still_releases_service_hold() {
        let ends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let platform = Arc::new(FailingBeginPlatform {
            begins: std::sync::atomic::AtomicUsize::new(0),
            ends: Arc::clone(&ends),
        });
        let handle = RuntimeCoordinator::open(super::CoordinatorConfig {
            instance_id: Some("inst-hold-release".to_owned()),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-hold-release")),
            store: Arc::new(super::InMemoryCoordinatorStore::new()),
            compiler: Arc::new(super::SyncCompilerAdapter {
                gate: Default::default(),
                inner: Arc::new(DefaultProfileCompiler::default()),
            }),
            engine: Arc::new(MockEngineAdapter::new()),
            transports: Arc::new(NoopTransportSupervisor),
            platform: platform.clone(),
            effects: Arc::new(super::NoopPlatformEffects),
            clock: Arc::new(super::SystemClock),
            channel_capacity: 16,
        })
        .unwrap();

        handle
            .submit(RuntimeCommand {
                operation_id: "op-begin-fail".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();
        let rc = handle.await_operation("op-begin-fail").await.unwrap();
        assert_eq!(rc.status, ReceiptStatus::Failed);
        assert_eq!(platform.begins.load(std::sync::atomic::Ordering::SeqCst), 1);

        // end_operation is spawned asynchronously on begin failure; wait briefly for it.
        let released = tokio::time::timeout(Duration::from_secs(2), async {
            while ends.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            released.is_ok(),
            "end_operation must be called even when begin_operation fails"
        );

        handle.shutdown().await.unwrap();
    }

    struct SelectionTrackingEngine {
        inner: MockEngineAdapter,
        live_selected: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
        applied_selections: std::sync::atomic::AtomicUsize,
        commands: std::sync::Mutex<Vec<String>>,
    }

    impl SelectionTrackingEngine {
        fn new() -> Self {
            Self {
                inner: MockEngineAdapter::new(),
                live_selected: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                applied_selections: std::sync::atomic::AtomicUsize::new(0),
                commands: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl super::EngineAdapter for SelectionTrackingEngine {
        async fn apply_config(
            &self,
            config: &flclashm_engine::EngineConfig,
        ) -> Result<(), flclashm_engine::EngineError> {
            self.inner.apply_config(config).await?;
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&config.payload_json)
                && let Some(map) = val
                    .get("selected-map")
                    .and_then(serde_json::Value::as_object)
            {
                let mut live = self.live_selected.lock().unwrap();
                live.clear();
                for (k, v) in map {
                    if let Some(s) = v.as_str() {
                        live.insert(k.clone(), s.to_owned());
                    }
                }
            }
            Ok(())
        }

        async fn apply_selection(
            &self,
            _old: &flclashm_engine::EngineConfig,
            next: &flclashm_engine::EngineConfig,
        ) -> Result<bool, flclashm_engine::EngineError> {
            self.applied_selections
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&next.payload_json)
                && let Some(map) = val
                    .get("selected-map")
                    .and_then(serde_json::Value::as_object)
            {
                let mut live = self.live_selected.lock().unwrap();
                live.clear();
                for (k, v) in map {
                    if let Some(s) = v.as_str() {
                        live.insert(k.clone(), s.to_owned());
                    }
                }
            }
            Ok(true)
        }

        async fn live_selections(&self) -> Option<std::collections::BTreeMap<String, String>> {
            Some(self.live_selected.lock().unwrap().clone())
        }

        async fn execute_command(
            &self,
            command: &flclashm_api::EngineCommand,
        ) -> Result<(), flclashm_engine::EngineError> {
            self.commands.lock().unwrap().push(command.method.clone());
            Ok(())
        }

        async fn start(&self) -> Result<(), flclashm_engine::EngineError> {
            self.inner.start().await
        }

        async fn stop(&self) -> Result<(), flclashm_engine::EngineError> {
            self.inner.stop().await
        }

        async fn start_tun(
            &self,
            source: flclashm_platform::TunSource,
            options: flclashm_engine::TunOptions,
        ) -> Result<(), flclashm_engine::EngineError> {
            self.inner.start_tun(source, options).await
        }

        async fn stop_tun(&self) -> Result<(), flclashm_engine::EngineError> {
            self.inner.stop_tun().await
        }

        async fn update_dns(&self, servers: &[String]) -> Result<(), flclashm_engine::EngineError> {
            self.inner.update_dns(servers).await
        }

        async fn close_connections(
            &self,
            filter: flclashm_engine::ConnectionCloseFilter,
        ) -> Result<u64, flclashm_engine::EngineError> {
            self.inner.close_connections(filter).await
        }

        async fn traffic_snapshot(
            &self,
        ) -> Result<flclashm_engine::TrafficSnapshot, flclashm_engine::EngineError> {
            self.inner.traffic_snapshot().await
        }

        async fn diagnose(
            &self,
        ) -> Result<flclashm_engine::EngineDiagnostics, flclashm_engine::EngineError> {
            self.inner.diagnose().await
        }
    }

    #[tokio::test]
    async fn live_selection_drift_is_reconciled_and_close_connections_on_select_runs() {
        let engine = Arc::new(SelectionTrackingEngine::new());
        let handle = RuntimeCoordinator::open(super::CoordinatorConfig {
            instance_id: Some("inst-sel-close".to_owned()),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-sel-close")),
            store: Arc::new(super::InMemoryCoordinatorStore::new()),
            compiler: Arc::new(super::SyncCompilerAdapter {
                gate: Default::default(),
                inner: Arc::new(DefaultProfileCompiler::default()),
            }),
            engine: engine.clone(),
            transports: Arc::new(NoopTransportSupervisor),
            platform: Arc::new(super::NoopPlatformLifecycle::default()),
            effects: Arc::new(super::NoopPlatformEffects),
            clock: Arc::new(super::SystemClock),
            channel_capacity: 16,
        })
        .unwrap();

        let make_input = |selected: &str, close_on_select: bool| -> CompileInput {
            CompileInput {
                profile: Some(flclashm_compiler::RawProfile {
                    id: "p1".to_owned(),
                    revision: 1,
                    text: "proxies:\n  - {name: A, type: direct}\n  - {name: B, type: direct}\nproxy-groups:\n  - {name: Proxy, type: select, proxies: [A, B]}\nrules: ['MATCH,Proxy']\n".to_owned(),
                    metadata: serde_json::Map::from_iter([
                        ("id".to_owned(), serde_json::json!("p1")),
                        ("selectedMap".to_owned(), serde_json::json!({ "Proxy": selected })),
                    ]),
                    source_missing: false,
                }),
                settings: serde_json::Map::from_iter([(
                    "appSetting".to_owned(),
                    serde_json::json!({ "closeConnections": close_on_select }),
                )]),
                ..CompileInput::default()
            }
        };

        // 1. Connect with Proxy -> A
        handle
            .submit(RuntimeCommand {
                operation_id: "op-sel-1".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: Some(make_input("A", true)),
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("op-sel-1").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert_eq!(
            engine
                .live_selected
                .lock()
                .unwrap()
                .get("Proxy")
                .map(String::as_str),
            Some("A")
        );

        // 2. Change selection to Proxy -> B with closeConnections=true -> must call connections.close
        handle
            .submit(RuntimeCommand {
                operation_id: "op-sel-2".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(make_input("B", true)),
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("op-sel-2").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert_eq!(
            engine.commands.lock().unwrap().as_slice(),
            &["connections.close".to_owned()]
        );

        // 3. Simulate external controller changing live selection away from B back to A;
        // re-applying the exact same plan (same digest!) must detect drift and reconcile B.
        engine
            .live_selected
            .lock()
            .unwrap()
            .insert("Proxy".to_owned(), "A".to_owned());
        engine.commands.lock().unwrap().clear();
        let before_count = engine
            .applied_selections
            .load(std::sync::atomic::Ordering::SeqCst);
        handle
            .submit(RuntimeCommand {
                operation_id: "op-sel-3".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(make_input("B", true)),
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("op-sel-3").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert!(
            engine
                .applied_selections
                .load(std::sync::atomic::Ordering::SeqCst)
                > before_count,
            "live selection drift must trigger apply_selection even when digest matches"
        );
        assert_eq!(
            engine
                .live_selected
                .lock()
                .unwrap()
                .get("Proxy")
                .map(String::as_str),
            Some("B")
        );
        assert_eq!(
            engine.commands.lock().unwrap().as_slice(),
            &["connections.close".to_owned()]
        );

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn leaving_excluded_wifi_recovers_after_failed_suspend_and_rollback() {
        failed_network_suspend(2).await;
    }

    #[tokio::test]
    async fn rollback_does_not_restart_vpn_on_excluded_wifi() {
        failed_network_suspend(1).await;
    }

    async fn failed_network_suspend(cleanup_failures: usize) {
        let engine = Arc::new(BlockingEngine::default());
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "failed-suspend".into(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-failed-suspend")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine: engine.clone(),
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });
        let network = |seq: u64, ssid: &str| {
            serde_json::from_value(serde_json::json!({
                "kind":"network", "seq":seq, "available":true, "validated":true,
                "transport":"wifi", "ssid":ssid, "scope":ssid,
            }))
            .unwrap()
        };
        engine.release.notify_one();
        handle
            .submit_raw(super::RawRuntimeCommand {
                api_version: super::API_VERSION,
                operation_id: "connect".into(),
                method: "connect".into(),
                input_raw: Some(r#"{"version":1,"settings":{"excludeSSIDs":["Office"]}}"#.into()),
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("connect").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        let mut updates = handle.subscribe();
        engine
            .stop_failures
            .store(cleanup_failures, std::sync::atomic::Ordering::SeqCst);
        engine.release.notify_one();
        handle.platform_event(&network(1, "Office")).await.unwrap();
        let failed = tokio::time::timeout(
            Duration::from_secs(3),
            updates.wait_for(|snap| snap.observed.state == RuntimeState::Stopped),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        assert!(!failed.suspended && failed.desired_running);
        assert_eq!(
            handle
                .await_operation(failed.operation_id.unwrap())
                .await
                .unwrap()
                .status,
            ReceiptStatus::Failed
        );

        engine.release.notify_one();
        handle.platform_event(&network(2, "Home")).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            updates.wait_for(|snap| {
                snap.observed.state == RuntimeState::Running && snap.operation_id.is_none()
            }),
        )
        .await
        .unwrap()
        .unwrap();
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn network_recovery_retries_after_transient_failure_and_cancels_on_stop() {
        let engine = Arc::new(MockEngineAdapter::new());
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "net-retry".into(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-net-retry")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine: engine.clone(),
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });
        let wait_snap = |pred: fn(&super::RuntimeSnapshot) -> bool| {
            let h = handle.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(6), async {
                    while !pred(&h.snapshot()) {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .unwrap();
            }
        };
        handle
            .submit_raw(super::RawRuntimeCommand {
                api_version: super::API_VERSION,
                operation_id: "connect".into(),
                method: "connect".into(),
                input_raw: Some(r#"{"version":1,"settings":{"excludeSSIDs":["Office"]}}"#.into()),
                expected_generation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle.await_operation("connect").await.unwrap().status,
            ReceiptStatus::Succeeded
        );
        let net = |seq: u64, ssid: Option<&str>, transport: &str| {
            serde_json::from_value(serde_json::json!({
                "kind": "network",
                "seq": seq,
                "available": true,
                "validated": true,
                "ssid": ssid,
                "transport": transport,
                "scope": format!("{transport}:{}", ssid.unwrap_or("none")),
            }))
            .unwrap()
        };

        // 1. Enter excluded Wi-Fi -> suspends while desired.running stays true.
        assert!(
            handle
                .platform_event(&net(1, Some("Office"), "wifi"))
                .await
                .unwrap()
        );
        wait_snap(|s| s.suspended && s.operation_id.is_none()).await;
        assert!(handle.snapshot().desired_running);

        // 2. Leave excluded Wi-Fi with one transient apply failure -> retries and recovers.
        engine.set_fail_next_apply(Some("transient handover error".into()));
        let gen_suspended = handle.snapshot().generation;
        assert!(
            handle
                .platform_event(&net(2, None, "cellular"))
                .await
                .unwrap()
        );
        let failed_op = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snap = handle.snapshot();
                if snap.generation > gen_suspended
                    && let Some(op_id) = snap.operation_id
                {
                    break op_id;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            handle.await_operation(failed_op).await.unwrap().status,
            ReceiptStatus::Failed
        );
        assert!(handle.snapshot().suspended);
        assert_eq!(handle.snapshot().observed.state, RuntimeState::Stopped);
        wait_snap(|s| !s.suspended && s.observed.state == RuntimeState::Running).await;

        // 3. Re-enter excluded Wi-Fi, leave with failure, then explicit Stop cancels retry.
        assert!(
            handle
                .platform_event(&net(3, Some("Office"), "wifi"))
                .await
                .unwrap()
        );
        wait_snap(|s| s.suspended && s.operation_id.is_none()).await;
        engine.set_fail_next_apply(Some("transient error before stop".into()));
        let gen_before_fail = handle.snapshot().generation;
        assert!(
            handle
                .platform_event(&net(4, None, "cellular"))
                .await
                .unwrap()
        );
        let failed_op2 = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snap = handle.snapshot();
                if snap.generation > gen_before_fail
                    && let Some(op_id) = snap.operation_id
                {
                    break op_id;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            handle.await_operation(failed_op2).await.unwrap().status,
            ReceiptStatus::Failed
        );
        handle
            .submit(RuntimeCommand {
                operation_id: "stop-cancels-retry".into(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await
            .unwrap();
        assert_eq!(
            handle
                .await_operation("stop-cancels-retry")
                .await
                .unwrap()
                .status,
            ReceiptStatus::Succeeded
        );
        let gen_after_stop = handle.snapshot().generation;
        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert_eq!(handle.snapshot().generation, gen_after_stop);
        assert!(!handle.snapshot().desired_running);
        assert_eq!(handle.snapshot().observed.state, RuntimeState::Stopped);
        handle.shutdown().await.unwrap();
    }
}
