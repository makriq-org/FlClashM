//! Asynchronous `tokio` runtime coordinator actor and external transport supervisor.
//!
//! Only [`RuntimeCoordinator`] owns mutating transitions on [`EngineAdapter`]
//! and [`TransportSupervisor`]. Commands are serialized through bounded channels,
//! assigned monotonic generations, and older in-flight operations are marked
//! `superseded` when a newer user/runtime command arrives.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use async_trait::async_trait;
use flclashm_api::{
    API_VERSION, BackendEvent, ErrorCode, NodeSnapshot, Receipt, ReceiptStatus,
    RuntimeCommandMethod, RuntimeObservation, RuntimeSnapshot, RuntimeState,
};
use flclashm_compiler::{CompileInput, ProfileCompiler, RuntimePlan, TransportSpec};
use flclashm_engine::{EngineAdapter, EngineConfig, EngineError};
use flclashm_platform::PlatformHost;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, warn};

/// Maximum number of retained completed operation receipts in coordinator memory.
const MAX_RETAINED_RECEIPTS: usize = 128;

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

    /// Stops a single external transport process by `node_id`.
    async fn stop(&self, node_id: &str) -> Result<(), SupervisorError>;

    /// Stops and fences all running external transport processes.
    async fn stop_all(&self) -> Result<(), SupervisorError>;

    /// Observes the health/state of a single transport node.
    async fn observe(&self, node_id: &str) -> Result<RuntimeObservation, SupervisorError>;

    /// Returns read-only snapshots of all supervised transport nodes.
    async fn snapshots(&self) -> Vec<NodeSnapshot>;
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
}

/// Runtime command submitted to the coordinator actor.
#[derive(Clone, Debug)]
pub struct RuntimeCommand {
    pub operation_id: String,
    pub method: RuntimeCommandMethod,
    pub input: Option<CompileInput>,
}

enum ActorMessage {
    Submit {
        command: Box<RuntimeCommand>,
        ack: oneshot::Sender<Result<Receipt, CoordinatorError>>,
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

struct PendingOperation {
    command: RuntimeCommand,
    generation: u64,
}

/// Cloneable handle used by `flclashm-service` and tests to talk to [`RuntimeCoordinator`].
#[derive(Clone)]
pub struct RuntimeCoordinatorHandle {
    tx: mpsc::Sender<ActorMessage>,
    snapshots: watch::Receiver<RuntimeSnapshot>,
}

impl RuntimeCoordinatorHandle {
    /// Submits a runtime command and returns its initial `accepted` [`Receipt`].
    pub async fn submit(&self, command: RuntimeCommand) -> Result<Receipt, CoordinatorError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.tx
            .try_send(ActorMessage::Submit {
                command: Box::new(command),
                ack: ack_tx,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => CoordinatorError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => CoordinatorError::Closed,
            })?;
        ack_rx.await.map_err(|_| CoordinatorError::Closed)?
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

    /// Requests cancellation of an accepted operation.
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

    /// Gracefully shuts down the coordinator actor, stopping engine and transports.
    pub async fn shutdown(&self) -> Result<(), CoordinatorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorMessage::Shutdown { reply: reply_tx })
            .await
            .map_err(|_| CoordinatorError::Closed)?;
        reply_rx.await.map_err(|_| CoordinatorError::Closed)
    }
}

/// Dependencies required to spawn a [`RuntimeCoordinator`] actor.
pub struct CoordinatorDeps {
    pub instance_id: String,
    pub host: Arc<dyn PlatformHost>,
    pub compiler: Arc<dyn ProfileCompiler>,
    pub engine: Arc<dyn EngineAdapter>,
    pub transports: Arc<dyn TransportSupervisor>,
    pub channel_capacity: usize,
}

/// `tokio`-driven actor owning runtime state transitions, receipts, and superseding.
pub struct RuntimeCoordinator {
    host: Arc<dyn PlatformHost>,
    compiler: Arc<dyn ProfileCompiler>,
    engine: Arc<dyn EngineAdapter>,
    transports: Arc<dyn TransportSupervisor>,
    rx: mpsc::Receiver<ActorMessage>,
    snapshot_tx: watch::Sender<RuntimeSnapshot>,
    snapshot: RuntimeSnapshot,
    applied_plan: Option<Arc<RuntimePlan>>,
    receipts: HashMap<String, Receipt>,
    receipt_order: VecDeque<String>,
    waiters: HashMap<String, Vec<oneshot::Sender<Result<Receipt, CoordinatorError>>>>,
    pending_queue: VecDeque<PendingOperation>,
    active_operation_id: Option<String>,
}

impl RuntimeCoordinator {
    /// Spawns the coordinator actor on the current `tokio` runtime.
    pub fn spawn(deps: CoordinatorDeps) -> RuntimeCoordinatorHandle {
        let capacity = deps.channel_capacity.clamp(8, 256);
        let (tx, rx) = mpsc::channel(capacity);

        let initial_snapshot = RuntimeSnapshot {
            instance_id: deps.instance_id,
            api_version: API_VERSION,
            seq: 0,
            nodes: Vec::new(),
            nodes_generation: 0,
            generation: 0,
            applied_generation: 0,
            desired_running: false,
            applied_running: false,
            suspended: false,
            network_ssid: None,
            network_transport: None,
            observed: RuntimeObservation {
                state: RuntimeState::Stopped,
                message: None,
                reason: None,
            },
            operation_id: None,
            started_at: None,
        };
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot.clone());

        let actor = Self {
            host: deps.host,
            compiler: deps.compiler,
            engine: deps.engine,
            transports: deps.transports,
            rx,
            snapshot_tx,
            snapshot: initial_snapshot,
            applied_plan: None,
            receipts: HashMap::new(),
            receipt_order: VecDeque::new(),
            waiters: HashMap::new(),
            pending_queue: VecDeque::new(),
            active_operation_id: None,
        };

        tokio::spawn(actor.run());

        RuntimeCoordinatorHandle {
            tx,
            snapshots: snapshot_rx,
        }
    }

    async fn run(mut self) {
        while let Some(msg) = self.rx.recv().await {
            if !self.handle_message(msg).await {
                break;
            }
            // Drain any additional queued messages before executing so newer
            // commands can supersede stale ones deterministically.
            let mut should_exit = false;
            while let Ok(next_msg) = self.rx.try_recv() {
                if !self.handle_message(next_msg).await {
                    should_exit = true;
                    break;
                }
            }
            if should_exit {
                break;
            }
            while let Some(pending) = self.pending_queue.pop_front() {
                if !self.execute_operation(pending).await {
                    should_exit = true;
                    break;
                }
                while let Ok(next_msg) = self.rx.try_recv() {
                    if !self.handle_message(next_msg).await {
                        should_exit = true;
                        break;
                    }
                }
                if should_exit {
                    break;
                }
            }
            if should_exit {
                break;
            }
        }
        self.fail_all_pending_closed();
    }

    async fn handle_message(&mut self, msg: ActorMessage) -> bool {
        match msg {
            ActorMessage::Submit { command, ack } => {
                let result = self.accept_command(*command);
                let _ = ack.send(result);
                true
            }
            ActorMessage::GetOperation {
                operation_id,
                reply,
            } => {
                let res = self
                    .receipts
                    .get(&operation_id)
                    .cloned()
                    .ok_or(CoordinatorError::UnknownOperation(operation_id));
                let _ = reply.send(res);
                true
            }
            ActorMessage::CancelOperation {
                operation_id,
                reply,
            } => {
                let cancelled =
                    self.cancel_pending(&operation_id, ErrorCode::Cancelled, "operation cancelled");
                let _ = reply.send(cancelled);
                true
            }
            ActorMessage::AwaitOperation {
                operation_id,
                reply,
            } => {
                if let Some(receipt) = self.receipts.get(&operation_id) {
                    if receipt.status != ReceiptStatus::Accepted {
                        let _ = reply.send(Ok(receipt.clone()));
                    } else {
                        self.waiters.entry(operation_id).or_default().push(reply);
                    }
                } else {
                    let _ = reply.send(Err(CoordinatorError::UnknownOperation(operation_id)));
                }
                true
            }
            ActorMessage::Shutdown { reply } => {
                debug!("shutting down runtime coordinator");
                self.fail_all_pending_closed();
                let _ = self.transports.stop_all().await;
                let _ = self.engine.stop().await;
                self.snapshot.applied_running = false;
                self.snapshot.observed = RuntimeObservation {
                    state: RuntimeState::Stopped,
                    message: None,
                    reason: None,
                };
                self.publish_snapshot();
                let _ = reply.send(());
                false
            }
        }
    }

    fn accept_command(&mut self, command: RuntimeCommand) -> Result<Receipt, CoordinatorError> {
        if let Some(existing) = self.receipts.get(&command.operation_id) {
            if existing
                .method
                .as_deref()
                .is_some_and(|m| m != command.method.as_str())
                && command.method != RuntimeCommandMethod::Toggle
            {
                return Err(CoordinatorError::OperationIdConflict(command.operation_id));
            }
            return Ok(existing.clone());
        }

        // Supersede any queued operations waiting behind a newer runtime command.
        while let Some(stale) = self.pending_queue.pop_front() {
            self.finish_receipt(
                &stale.command.operation_id,
                ReceiptStatus::Cancelled,
                Some(ErrorCode::Superseded),
                Some("operation superseded by a newer command".to_owned()),
            );
        }

        self.snapshot.generation = self.snapshot.generation.saturating_add(1);
        let generation = self.snapshot.generation;

        let mut receipt = Receipt::accepted(&command.operation_id, command.method.as_str());
        receipt.generation = Some(generation);
        self.record_receipt(receipt.clone());

        self.pending_queue.push_back(PendingOperation {
            command,
            generation,
        });
        Ok(receipt)
    }

    /// Executes a single queued runtime operation. Returns `false` if a
    /// [`ActorMessage::Shutdown`] was processed while the operation was running
    /// so the actor loop exits immediately.
    async fn execute_operation(&mut self, pending: PendingOperation) -> bool {
        let op_id = pending.command.operation_id.clone();
        if self
            .receipts
            .get(&op_id)
            .is_some_and(|r| r.status != ReceiptStatus::Accepted)
        {
            return true;
        }

        // Re-check whether a newer message arrived before side effects begin.
        if pending.generation < self.snapshot.generation {
            self.finish_receipt(
                &op_id,
                ReceiptStatus::Cancelled,
                Some(ErrorCode::Superseded),
                Some("operation superseded by a newer command".to_owned()),
            );
            return true;
        }

        self.active_operation_id = Some(op_id.clone());

        let effective_method = match pending.command.method {
            RuntimeCommandMethod::Toggle => {
                if self.snapshot.desired_running {
                    RuntimeCommandMethod::Stop
                } else {
                    RuntimeCommandMethod::Start
                }
            }
            other => other,
        };

        let outcome = match effective_method {
            RuntimeCommandMethod::Stop => self.exec_stop().await,
            RuntimeCommandMethod::Restart => {
                if self.snapshot.applied_running {
                    let _ = self.transports.stop_all().await;
                    let _ = self.engine.stop().await;
                    self.snapshot.applied_running = false;
                }
                self.exec_apply_or_start(pending.generation, pending.command.input.as_ref(), true)
                    .await
            }
            RuntimeCommandMethod::Start | RuntimeCommandMethod::Apply => {
                let want_running = effective_method == RuntimeCommandMethod::Start
                    || self.snapshot.desired_running;
                self.exec_apply_or_start(
                    pending.generation,
                    pending.command.input.as_ref(),
                    want_running,
                )
                .await
            }
            RuntimeCommandMethod::Recover => self.exec_recover().await,
            RuntimeCommandMethod::Toggle => unreachable!("toggle resolved above"),
        };

        // Drain messages that arrived during async engine calls.
        while let Ok(msg) = self.rx.try_recv() {
            let keep_going = self.handle_message(msg).await;
            if !keep_going {
                return false;
            }
        }

        self.active_operation_id = None;

        // Only a newer accepted command (higher generation) supersedes us; an
        // idempotent retry of the same operationId keeps the generation intact.
        if pending.generation < self.snapshot.generation {
            self.finish_receipt(
                &op_id,
                ReceiptStatus::Cancelled,
                Some(ErrorCode::Superseded),
                Some("operation superseded by a newer command".to_owned()),
            );
            return true;
        }

        match outcome {
            Ok(()) => {
                self.snapshot.operation_id = Some(op_id.clone());
                self.finish_receipt(&op_id, ReceiptStatus::Succeeded, None, None);
            }
            Err((code, message)) => {
                warn!(operation_id = %op_id, error = %message, "runtime operation failed");
                self.finish_receipt(&op_id, ReceiptStatus::Failed, Some(code), Some(message));
            }
        }
        self.publish_snapshot();
        true
    }

    async fn exec_apply_or_start(
        &mut self,
        generation: u64,
        input: Option<&CompileInput>,
        want_running: bool,
    ) -> Result<(), (ErrorCode, String)> {
        let default_input = CompileInput::default();
        let compile_input = input.unwrap_or(&default_input);
        let plan = self
            .compiler
            .compile(compile_input, generation)
            .map_err(|err| (ErrorCode::ProfileInvalid, err.to_string()))?;

        let engine_cfg = EngineConfig {
            generation: plan.generation(),
            digest: plan.digest().to_owned(),
            payload_json: plan.payload_json().to_owned(),
        };

        self.transports
            .prepare(plan.transports())
            .await
            .map_err(|err| (ErrorCode::NodeStartFailed, err.to_string()))?;

        self.engine
            .apply_config(&engine_cfg)
            .await
            .map_err(map_engine_error)?;

        self.snapshot.desired_running = want_running;
        if want_running {
            for spec in plan.transports() {
                if spec.always_on
                    && let Err(err) = self.transports.start(spec).await
                {
                    let _ = self.transports.stop_all().await;
                    self.snapshot.applied_running = false;
                    self.snapshot.nodes = self.transports.snapshots().await;
                    return Err((ErrorCode::NodeStartFailed, err.to_string()));
                }
            }
            if let Err(err) = self.engine.start().await {
                let _ = self.transports.stop_all().await;
                self.snapshot.applied_running = false;
                self.snapshot.nodes = self.transports.snapshots().await;
                return Err(map_engine_error(err));
            }
            self.snapshot.applied_running = true;
            self.snapshot.observed = RuntimeObservation {
                state: RuntimeState::Running,
                message: None,
                reason: None,
            };
        } else {
            self.snapshot.applied_running = false;
            self.snapshot.observed = RuntimeObservation {
                state: RuntimeState::Stopped,
                message: None,
                reason: None,
            };
        }

        self.snapshot.applied_generation = plan.generation();
        self.snapshot.nodes = self.transports.snapshots().await;
        self.applied_plan = Some(plan);
        Ok(())
    }

    async fn exec_stop(&mut self) -> Result<(), (ErrorCode, String)> {
        self.snapshot.desired_running = false;
        self.transports
            .stop_all()
            .await
            .map_err(|err| (ErrorCode::Failed, err.to_string()))?;
        self.engine.stop().await.map_err(map_engine_error)?;
        self.snapshot.applied_running = false;
        self.snapshot.nodes = self.transports.snapshots().await;
        self.snapshot.observed = RuntimeObservation {
            state: RuntimeState::Stopped,
            message: None,
            reason: None,
        };
        Ok(())
    }

    async fn exec_recover(&mut self) -> Result<(), (ErrorCode, String)> {
        if self.snapshot.desired_running
            && let Some(plan) = self.applied_plan.clone()
        {
            self.transports
                .prepare(plan.transports())
                .await
                .map_err(|err| (ErrorCode::NodeStartFailed, err.to_string()))?;
            let engine_cfg = EngineConfig {
                generation: plan.generation(),
                digest: plan.digest().to_owned(),
                payload_json: plan.payload_json().to_owned(),
            };
            self.engine
                .apply_config(&engine_cfg)
                .await
                .map_err(map_engine_error)?;
            for spec in plan.transports() {
                if spec.always_on
                    && let Err(err) = self.transports.start(spec).await
                {
                    let _ = self.transports.stop_all().await;
                    self.snapshot.applied_running = false;
                    self.snapshot.nodes = self.transports.snapshots().await;
                    return Err((ErrorCode::NodeStartFailed, err.to_string()));
                }
            }
            if let Err(err) = self.engine.start().await {
                let _ = self.transports.stop_all().await;
                self.snapshot.applied_running = false;
                self.snapshot.nodes = self.transports.snapshots().await;
                return Err(map_engine_error(err));
            }
            self.snapshot.applied_running = true;
            self.snapshot.nodes = self.transports.snapshots().await;
            self.snapshot.observed = RuntimeObservation {
                state: RuntimeState::Running,
                message: None,
                reason: None,
            };
            return Ok(());
        }
        self.exec_stop().await
    }

    fn cancel_pending(&mut self, operation_id: &str, code: ErrorCode, message: &str) -> bool {
        let initial_len = self.pending_queue.len();
        self.pending_queue
            .retain(|item| item.command.operation_id != operation_id);
        if self.pending_queue.len() < initial_len {
            self.finish_receipt(
                operation_id,
                ReceiptStatus::Cancelled,
                Some(code),
                Some(message.to_owned()),
            );
            return true;
        }
        false
    }

    fn fail_all_pending_closed(&mut self) {
        if let Some(active_id) = self.active_operation_id.take() {
            self.finish_receipt(
                &active_id,
                ReceiptStatus::Cancelled,
                Some(ErrorCode::Closed),
                Some("backend closed".to_owned()),
            );
        }
        while let Some(pending) = self.pending_queue.pop_front() {
            self.finish_receipt(
                &pending.command.operation_id,
                ReceiptStatus::Cancelled,
                Some(ErrorCode::Closed),
                Some("backend closed".to_owned()),
            );
        }
    }

    fn record_receipt(&mut self, receipt: Receipt) {
        let id = receipt.operation_id.clone();
        if !self.receipts.contains_key(&id) {
            self.receipt_order.push_back(id.clone());
        }
        self.receipts.insert(id, receipt);
        while self.receipt_order.len() > MAX_RETAINED_RECEIPTS {
            if let Some(oldest) = self.receipt_order.pop_front() {
                if self
                    .receipts
                    .get(&oldest)
                    .is_some_and(|r| r.status != ReceiptStatus::Accepted)
                {
                    self.receipts.remove(&oldest);
                } else {
                    self.receipt_order.push_back(oldest);
                    break;
                }
            }
        }
    }

    fn finish_receipt(
        &mut self,
        operation_id: &str,
        status: ReceiptStatus,
        error_code: Option<ErrorCode>,
        error: Option<String>,
    ) {
        if let Some(receipt) = self.receipts.get_mut(operation_id) {
            receipt.status = status;
            receipt.error_code = error_code;
            receipt.error = error;
            let final_receipt = receipt.clone();
            if let Some(waiters) = self.waiters.remove(operation_id) {
                for waiter in waiters {
                    let _ = waiter.send(Ok(final_receipt.clone()));
                }
            }
        }
    }

    fn publish_snapshot(&mut self) {
        self.snapshot.seq = self.snapshot.seq.saturating_add(1);
        let _ = self.snapshot_tx.send(self.snapshot.clone());
        let event = BackendEvent {
            api_version: API_VERSION,
            seq: self.snapshot.seq,
            runtime: self.snapshot.clone(),
            catalog_revision: 0,
            resync_required: false,
        };
        if let Ok(encoded) = serde_json::to_vec(&event) {
            self.host.emit_event(&encoded);
        }
    }
}

fn map_engine_error(err: EngineError) -> (ErrorCode, String) {
    match err {
        EngineError::Cancelled => (ErrorCode::Cancelled, err.to_string()),
        other => (ErrorCode::Failed, other.to_string()),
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

    use super::{CoordinatorDeps, NoopTransportSupervisor, RuntimeCommand, RuntimeCoordinator};

    struct BlockingEngine {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        inner: MockEngineAdapter,
    }

    #[async_trait]
    impl EngineAdapter for BlockingEngine {
        async fn apply_config(&self, config: &EngineConfig) -> Result<(), EngineError> {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.apply_config(config).await
        }

        async fn start(&self) -> Result<(), EngineError> {
            self.inner.start().await
        }

        async fn stop(&self) -> Result<(), EngineError> {
            self.inner.stop().await
        }

        async fn start_tun(
            &self,
            source: TunSource,
            options: TunOptions,
        ) -> Result<(), EngineError> {
            self.inner.start_tun(source, options).await
        }

        async fn stop_tun(&self) -> Result<(), EngineError> {
            self.inner.stop_tun().await
        }

        async fn update_dns(&self, servers: &[String]) -> Result<(), EngineError> {
            self.inner.update_dns(servers).await
        }

        async fn close_connections(
            &self,
            filter: ConnectionCloseFilter,
        ) -> Result<u64, EngineError> {
            self.inner.close_connections(filter).await
        }

        async fn traffic_snapshot(&self) -> Result<TrafficSnapshot, EngineError> {
            self.inner.traffic_snapshot().await
        }

        async fn diagnose(&self) -> Result<EngineDiagnostics, EngineError> {
            self.inner.diagnose().await
        }
    }

    #[tokio::test]
    async fn coordinator_start_stop_and_event_emission() {
        let host = Arc::new(MockPlatformHost::new("/tmp/coord-test"));
        let engine = Arc::new(MockEngineAdapter::new());
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "coord-1".to_owned(),
            host: host.clone(),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine: engine.clone(),
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });

        let start_receipt = handle
            .submit(RuntimeCommand {
                operation_id: "op-start".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();
        assert_eq!(start_receipt.status, ReceiptStatus::Accepted);

        let done = handle.await_operation("op-start").await.unwrap();
        assert_eq!(done.status, ReceiptStatus::Succeeded);
        assert!(engine.is_running());

        let snap = handle.snapshot();
        assert_eq!(snap.observed.state, RuntimeState::Running);
        assert_eq!(snap.applied_generation, 1);
        assert!(!host.emitted_events().is_empty());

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
        assert_eq!(handle.snapshot().observed.state, RuntimeState::Stopped);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn newer_command_supersedes_in_flight_operation() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let engine = Arc::new(BlockingEngine {
            entered: entered.clone(),
            release: release.clone(),
            inner: MockEngineAdapter::new(),
        });
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "coord-2".to_owned(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-superseded")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine,
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });

        handle
            .submit(RuntimeCommand {
                operation_id: "op-old".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("first command reached engine");

        let newer_handle = handle.clone();
        let newer_task = tokio::spawn(async move {
            newer_handle
                .submit(RuntimeCommand {
                    operation_id: "op-new".to_owned(),
                    method: RuntimeCommandMethod::Stop,
                    input: None,
                })
                .await
                .unwrap()
        });

        // Allow the newer message to queue in the channel before releasing the engine.
        tokio::task::yield_now().await;
        release.notify_one();

        let _ = newer_task.await.unwrap();
        let old_final = handle.await_operation("op-old").await.unwrap();
        assert_eq!(old_final.status, ReceiptStatus::Cancelled);
        assert_eq!(old_final.error_code, Some(ErrorCode::Superseded));

        let new_final = handle.await_operation("op-new").await.unwrap();
        assert_eq!(new_final.status, ReceiptStatus::Succeeded);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idempotent_retry_does_not_supersede_in_flight_operation_and_rejects_conflict() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let engine = Arc::new(BlockingEngine {
            entered: entered.clone(),
            release: release.clone(),
            inner: MockEngineAdapter::new(),
        });
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "coord-retry".to_owned(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-retry")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine,
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });

        handle
            .submit(RuntimeCommand {
                operation_id: "op-same".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("operation reached engine");

        let retry_handle = handle.clone();
        let retry_task = tokio::spawn(async move {
            retry_handle
                .submit(RuntimeCommand {
                    operation_id: "op-same".to_owned(),
                    method: RuntimeCommandMethod::Start,
                    input: Some(CompileInput::default()),
                })
                .await
                .unwrap()
        });
        tokio::task::yield_now().await;
        release.notify_one();

        let retry_receipt = retry_task.await.unwrap();
        assert_eq!(retry_receipt.operation_id, "op-same");

        let final_receipt = handle.await_operation("op-same").await.unwrap();
        assert_eq!(final_receipt.status, ReceiptStatus::Succeeded);

        let conflict = handle
            .submit(RuntimeCommand {
                operation_id: "op-same".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await
            .expect_err("reusing operationId for another command must fail");
        assert!(matches!(
            conflict,
            super::CoordinatorError::OperationIdConflict(_)
        ));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_during_in_flight_operation_closes_waiters_and_stops_actor() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let engine = Arc::new(BlockingEngine {
            entered: entered.clone(),
            release: release.clone(),
            inner: MockEngineAdapter::new(),
        });
        let handle = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "coord-shutdown".to_owned(),
            host: Arc::new(MockPlatformHost::new("/tmp/coord-shutdown")),
            compiler: Arc::new(DefaultProfileCompiler::default()),
            engine,
            transports: Arc::new(NoopTransportSupervisor),
            channel_capacity: 16,
        });

        handle
            .submit(RuntimeCommand {
                operation_id: "op-inflight".to_owned(),
                method: RuntimeCommandMethod::Start,
                input: Some(CompileInput::default()),
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("operation reached engine");

        let waiter_handle = handle.clone();
        let waiter_task =
            tokio::spawn(async move { waiter_handle.await_operation("op-inflight").await });

        let shutdown_handle = handle.clone();
        let shutdown_task = tokio::spawn(async move { shutdown_handle.shutdown().await });

        tokio::task::yield_now().await;
        release.notify_one();

        tokio::time::timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("shutdown completed")
            .unwrap()
            .unwrap();

        let final_receipt = tokio::time::timeout(Duration::from_secs(2), waiter_task)
            .await
            .expect("waiter must be released on shutdown")
            .unwrap()
            .unwrap();
        assert_eq!(final_receipt.status, ReceiptStatus::Cancelled);
        assert_eq!(final_receipt.error_code, Some(ErrorCode::Closed));

        // Actor must actually have exited after shutdown.
        let after = handle
            .submit(RuntimeCommand {
                operation_id: "op-after".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await;
        assert!(matches!(after, Err(super::CoordinatorError::Closed)));
    }
}
