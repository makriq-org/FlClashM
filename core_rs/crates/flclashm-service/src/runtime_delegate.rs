//! Runtime command delegation trait and default local coordinator-compatible delegate.
//!
//! Decouples `flclashm-service` from `flclashm-coordinator` / `flclashm-engine`
//! while delegating all 6 runtime commands (`runtime.toggle`, `runtime.start`,
//! `runtime.apply`, `runtime.restart`, `runtime.stop`, `runtime.recover`),
//! engine commands, and node lifecycle controls.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use flclashm_api::{
    API_VERSION, EngineCommand, ErrorCode, Receipt, ReceiptStatus, RuntimeCommandMethod,
    RuntimeObservation, RuntimeSnapshot, RuntimeState,
};
use flclashm_compiler::{CompileInput, ProfileCompiler, RuntimePlan};
use serde_json::{Map, Value};

use crate::store::{
    AppliedState, BackendStore, DesiredState, RuntimeDocument, StorageError,
    fingerprint_matches_go_or_raw, go_json_sha256_hex, lock_unpoisoned,
};

const MAX_RETAINED_RECEIPTS: usize = 128;

/// Error returned by [`RuntimeDelegate`] operations.
#[derive(Clone, Debug)]
pub struct RuntimeDelegateError {
    pub message: String,
    pub error_code: ErrorCode,
}

impl RuntimeDelegateError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::Failed,
        }
    }
}

/// Abstraction for delegating runtime lifecycle and engine commands from `BackendService`.
pub trait RuntimeDelegate: Send + Sync {
    /// Returns true if this runtime owns the combined catalog/runtime event stream.
    fn publish_catalog(&self, _revision: u64) -> bool {
        false
    }

    /// Returns the latest point-in-time [`RuntimeSnapshot`].
    fn snapshot(&self) -> RuntimeSnapshot;

    /// Returns the last committed `(RuntimePlan, input JSON)` pair if any.
    fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)>;

    /// Returns `(applied_input, pending_input)` JSON values for ownership reconciliation.
    fn runtime_inputs(&self) -> (Option<Value>, Option<Value>);

    /// Looks up a runtime receipt by `operation_id`.
    fn operation(&self, operation_id: &str) -> Option<Receipt>;

    /// Attempts to cancel an accepted runtime operation; returns true if transitioned.
    fn cancel(&self, operation_id: &str) -> bool;

    /// Submits one of the 6 runtime commands (`runtime.*`) or internal `"forget"` / `"warm"`.
    fn submit_runtime(
        &self,
        operation_id: &str,
        method: &str,
        input: Option<CompileInput>,
        expected_generation: Option<u64>,
    ) -> Result<Receipt, RuntimeDelegateError>;

    /// Submits an [`EngineCommand`] (`cache.clear`, `cache.collect`, `dns.clear`, etc.).
    fn submit_engine_command(
        &self,
        operation_id: &str,
        command: EngineCommand,
    ) -> Result<Receipt, RuntimeDelegateError>;

    /// Restarts an external transport node by name (`node.restart`).
    fn restart_node(&self, _name: &str) -> Result<(), RuntimeDelegateError> {
        Err(RuntimeDelegateError::failed(
            "restart_node unsupported by runtime",
        ))
    }

    /// Reselects strategy for an external transport node by name (`node.reselect`).
    fn reselect_node(&self, _name: &str) -> Result<(), RuntimeDelegateError> {
        Err(RuntimeDelegateError::failed(
            "reselect_node unsupported by runtime",
        ))
    }

    /// Updates UI session attachment state (`ui.attach` / `ui.detach`).
    fn set_ui_session(&self, _attached: bool, _sequence: u64) -> Result<(), RuntimeDelegateError> {
        Err(RuntimeDelegateError::failed(
            "set_ui_session unsupported by runtime",
        ))
    }

    /// Waits for `operation_id` to reach a terminal receipt state.
    fn await_operation(&self, operation_id: &str) -> Result<Receipt, RuntimeDelegateError> {
        self.operation(operation_id)
            .ok_or_else(|| RuntimeDelegateError::failed("unknown operation"))
    }
}

/// Built-in [`RuntimeDelegate`] backed by [`ProfileCompiler`] and [`BackendStore`] (`backend-v1.json`).
///
/// Hydrates `StorageVersion = 1` documents (turning accepted/pending receipts into `interrupted`),
/// compiles and seals `RuntimePlan`s via `ProfileCompiler`, and persists transitions atomically.
pub struct LocalRuntimeDelegate {
    compiler: Arc<dyn ProfileCompiler>,
    store: Arc<dyn BackendStore>,
    state: Mutex<LocalRuntimeState>,
}

#[derive(Clone)]
struct LocalRuntimeState {
    doc: RuntimeDocument,
    snapshot: RuntimeSnapshot,
    applied_plan: Option<Arc<RuntimePlan>>,
    receipts: BTreeMap<String, Receipt>,
    receipt_order: VecDeque<String>,
    ui_sequence: u64,
    ui_attached: bool,
}

impl LocalRuntimeDelegate {
    /// Opens and hydrates runtime state from `store` (`backend-v1.json`).
    pub fn open(
        instance_id: impl Into<String>,
        compiler: Arc<dyn ProfileCompiler>,
        store: Arc<dyn BackendStore>,
    ) -> Result<Self, StorageError> {
        let mut doc = store.load_runtime()?;
        let (applied_plan, applied_running) = match &doc.applied {
            Some(applied) => {
                let plan = RuntimePlan::restore(applied.plan.clone())
                    .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
                (Some(plan), applied.running)
            }
            None => (None, false),
        };

        let mut receipts = BTreeMap::new();
        let mut receipt_order = VecDeque::new();
        let mut hydrated_receipts = Vec::with_capacity(doc.receipts.len());
        for mut receipt in std::mem::take(&mut doc.receipts) {
            if receipt.status == ReceiptStatus::Accepted {
                receipt.status = ReceiptStatus::Interrupted;
                receipt.error = Some("operation interrupted before commit".to_owned());
            }
            record_receipt(&mut receipts, &mut receipt_order, receipt.clone());
            hydrated_receipts.push(receipt);
        }
        if let Some(pending) = &doc.pending
            && !receipts.contains_key(&pending.operation_id)
        {
            let interrupted = Receipt {
                permission_required: false,
                operation_id: pending.operation_id.clone(),
                fingerprint: Some(pending.fingerprint.clone()),
                method: Some(pending.method.clone()),
                status: ReceiptStatus::Interrupted,
                generation: Some(pending.generation),
                revision: None,
                profile_id: None,
                runtime_operation_id: None,
                blob: None,
                error: Some("operation interrupted before commit".to_owned()),
                error_code: None,
                error_details: BTreeMap::new(),
            };
            record_receipt(&mut receipts, &mut receipt_order, interrupted.clone());
            hydrated_receipts.push(interrupted);
        }
        doc.receipts = hydrated_receipts;

        let snapshot = RuntimeSnapshot {
            instance_id: instance_id.into(),
            api_version: API_VERSION,
            seq: doc.sequence,
            nodes: Vec::new(),
            nodes_generation: 0,
            generation: doc.generation,
            applied_generation: applied_plan.as_ref().map_or(0, |p| p.generation()),
            desired_running: doc.desired.running,
            applied_running,
            suspended: false,
            network_ssid: None,
            network_transport: None,
            observed: RuntimeObservation {
                state: if applied_running {
                    RuntimeState::Running
                } else {
                    RuntimeState::Stopped
                },
                message: None,
                reason: None,
            },
            operation_id: None,
            started_at: None,
        };

        Ok(Self {
            compiler,
            store,
            state: Mutex::new(LocalRuntimeState {
                doc,
                snapshot,
                applied_plan,
                receipts,
                receipt_order,
                ui_sequence: 0,
                ui_attached: false,
            }),
        })
    }

    fn persist_state(&self, guard: &mut LocalRuntimeState) -> Result<(), RuntimeDelegateError> {
        guard.doc.receipts = guard
            .receipt_order
            .iter()
            .filter_map(|id| guard.receipts.get(id).cloned())
            .collect();
        self.store
            .save_runtime(&guard.doc)
            .map_err(|err| RuntimeDelegateError::failed(err.to_string()))
    }
}

impl RuntimeDelegate for LocalRuntimeDelegate {
    fn snapshot(&self) -> RuntimeSnapshot {
        lock_unpoisoned(&self.state).snapshot.clone()
    }

    fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)> {
        let guard = lock_unpoisoned(&self.state);
        let plan = guard.applied_plan.clone()?;
        let input = guard
            .doc
            .applied
            .as_ref()
            .map(|a| a.input.clone())
            .unwrap_or_else(|| Value::Object(Map::new()));
        Some((plan, input))
    }

    fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
        let guard = lock_unpoisoned(&self.state);
        let applied = guard.doc.applied.as_ref().map(|a| a.input.clone());
        let desired = guard.doc.desired.input.clone();
        (applied, desired)
    }

    fn operation(&self, operation_id: &str) -> Option<Receipt> {
        lock_unpoisoned(&self.state)
            .receipts
            .get(operation_id)
            .cloned()
    }

    fn cancel(&self, operation_id: &str) -> bool {
        let mut guard = lock_unpoisoned(&self.state);
        if guard
            .receipts
            .get(operation_id)
            .is_none_or(|r| r.status != ReceiptStatus::Accepted)
        {
            return false;
        }
        let mut next = guard.clone();
        if let Some(receipt) = next.receipts.get_mut(operation_id) {
            receipt.status = ReceiptStatus::Cancelled;
            receipt.error_code = Some(ErrorCode::Cancelled);
            receipt.error = Some("operation cancelled".to_owned());
        }
        if self.persist_state(&mut next).is_err() {
            return false;
        }
        *guard = next;
        true
    }

    fn submit_runtime(
        &self,
        operation_id: &str,
        method: &str,
        input: Option<CompileInput>,
        expected_generation: Option<u64>,
    ) -> Result<Receipt, RuntimeDelegateError> {
        let mut guard = lock_unpoisoned(&self.state);
        let canonical_method = canonical_runtime_method(method, guard.snapshot.desired_running);

        if let Some(existing) = guard.receipts.get(operation_id) {
            let existing_method = existing.method.as_deref().unwrap_or("");
            if existing_method == "engine.command" || existing_method.starts_with("engine.") {
                return Err(RuntimeDelegateError::failed(
                    "operationId reused for a different command",
                ));
            }
            let is_toggle = method == RuntimeCommandMethod::Toggle.as_str();
            if !is_toggle
                && !existing_method.is_empty()
                && existing_method != canonical_method
                && existing_method != method
            {
                return Err(RuntimeDelegateError::failed(
                    "operationId reused for a different command",
                ));
            }
            return Ok(existing.clone());
        }

        if let Some(expected) = expected_generation
            && expected != guard.doc.generation
        {
            return Err(RuntimeDelegateError {
                message: format!(
                    "runtime generation changed (expected {expected}, current {})",
                    guard.doc.generation
                ),
                error_code: ErrorCode::Superseded,
            });
        }

        // Prepare every state transition on a detached clone and persist before
        // publishing to in-memory state so a storage failure leaves memory unchanged.
        match canonical_method {
            "forget" => {
                let mut next = guard.clone();
                next.doc.generation = next.doc.generation.saturating_add(1);
                next.doc.sequence = next.doc.sequence.saturating_add(1);
                next.doc.desired = DesiredState::default();
                next.doc.applied = None;
                next.doc.pending = None;
                next.applied_plan = None;
                next.snapshot.generation = next.doc.generation;
                next.snapshot.seq = next.doc.sequence;
                next.snapshot.applied_generation = 0;
                next.snapshot.desired_running = false;
                next.snapshot.applied_running = false;
                next.snapshot.observed = RuntimeObservation {
                    state: RuntimeState::Stopped,
                    message: None,
                    reason: None,
                };
                let mut receipt = Receipt::accepted(operation_id, "forget");
                receipt.status = ReceiptStatus::Succeeded;
                receipt.generation = Some(next.doc.generation);
                record_receipt(&mut next.receipts, &mut next.receipt_order, receipt.clone());
                self.persist_state(&mut next)?;
                *guard = next;
                Ok(receipt)
            }
            "stop" => {
                let mut next = guard.clone();
                next.doc.generation = next.doc.generation.saturating_add(1);
                next.doc.sequence = next.doc.sequence.saturating_add(1);
                next.doc.desired.running = false;
                if let Some(applied) = next.doc.applied.as_mut() {
                    applied.running = false;
                }
                next.snapshot.generation = next.doc.generation;
                next.snapshot.seq = next.doc.sequence;
                next.snapshot.desired_running = false;
                next.snapshot.applied_running = false;
                next.snapshot.observed = RuntimeObservation {
                    state: RuntimeState::Stopped,
                    message: None,
                    reason: None,
                };
                let mut receipt = Receipt::accepted(operation_id, canonical_method);
                receipt.status = ReceiptStatus::Succeeded;
                receipt.generation = Some(next.doc.generation);
                record_receipt(&mut next.receipts, &mut next.receipt_order, receipt.clone());
                self.persist_state(&mut next)?;
                *guard = next;
                Ok(receipt)
            }
            "recover" => {
                let mut next = guard.clone();
                next.doc.generation = next.doc.generation.saturating_add(1);
                next.doc.sequence = next.doc.sequence.saturating_add(1);
                let running = next.doc.desired.running && next.applied_plan.is_some();
                if let Some(applied) = next.doc.applied.as_mut() {
                    applied.running = running;
                }
                next.snapshot.generation = next.doc.generation;
                next.snapshot.seq = next.doc.sequence;
                next.snapshot.applied_running = running;
                next.snapshot.observed = RuntimeObservation {
                    state: if running {
                        RuntimeState::Running
                    } else {
                        RuntimeState::Stopped
                    },
                    message: None,
                    reason: None,
                };
                let mut receipt = Receipt::accepted(operation_id, canonical_method);
                receipt.status = ReceiptStatus::Succeeded;
                receipt.generation = Some(next.doc.generation);
                record_receipt(&mut next.receipts, &mut next.receipt_order, receipt.clone());
                self.persist_state(&mut next)?;
                *guard = next;
                Ok(receipt)
            }
            "connect" | "apply" | "restart" | "warm" => {
                let compile_input = input.unwrap_or_default();
                let next_gen = guard.doc.generation.saturating_add(1);
                let plan = self
                    .compiler
                    .compile(&compile_input, next_gen)
                    .map_err(|err| RuntimeDelegateError {
                        message: err.to_string(),
                        error_code: err.error_code(),
                    })?;

                let input_val = serde_json::to_value(&compile_input)
                    .unwrap_or_else(|_| Value::Object(Map::new()));
                let want_running = match canonical_method {
                    "connect" | "restart" => true,
                    "warm" => false,
                    _ => guard.doc.desired.running,
                };

                let mut next = guard.clone();
                next.doc.generation = next_gen;
                next.doc.sequence = next.doc.sequence.saturating_add(1);
                next.doc.desired = DesiredState {
                    running: want_running,
                    input: Some(input_val.clone()),
                };
                next.doc.applied = Some(AppliedState {
                    plan: plan.to_plan_data(),
                    input: input_val,
                    running: want_running,
                    nodes: BTreeMap::new(),
                });
                next.doc.pending = None;
                next.applied_plan = Some(Arc::clone(&plan));

                next.snapshot.generation = next_gen;
                next.snapshot.seq = next.doc.sequence;
                next.snapshot.applied_generation = plan.generation();
                next.snapshot.desired_running = want_running;
                next.snapshot.applied_running = want_running;
                next.snapshot.operation_id = Some(operation_id.to_owned());
                next.snapshot.observed = RuntimeObservation {
                    state: if want_running {
                        RuntimeState::Running
                    } else {
                        RuntimeState::Stopped
                    },
                    message: None,
                    reason: None,
                };

                let mut receipt = Receipt::accepted(operation_id, canonical_method);
                receipt.status = ReceiptStatus::Succeeded;
                receipt.generation = Some(next_gen);
                record_receipt(&mut next.receipts, &mut next.receipt_order, receipt.clone());
                self.persist_state(&mut next)?;
                *guard = next;
                Ok(receipt)
            }
            _ => Err(RuntimeDelegateError::failed("unsupported runtime command")),
        }
    }

    fn submit_engine_command(
        &self,
        operation_id: &str,
        command: EngineCommand,
    ) -> Result<Receipt, RuntimeDelegateError> {
        let guard = lock_unpoisoned(&self.state);
        let wire_bytes = engine_command_fingerprint_json(&command);
        if let Some(existing) = guard.receipts.get(operation_id) {
            if existing.method.as_deref() != Some("engine.command")
                || !fingerprint_matches_go_or_raw(existing.fingerprint.as_deref(), &wire_bytes)
            {
                return Err(RuntimeDelegateError::failed(
                    "operationId reused for a different command",
                ));
            }
            return Ok(existing.clone());
        }
        Err(RuntimeDelegateError::failed(
            "engine commands require an engine executor",
        ))
    }

    fn set_ui_session(&self, attached: bool, sequence: u64) -> Result<(), RuntimeDelegateError> {
        let mut guard = lock_unpoisoned(&self.state);
        if sequence >= guard.ui_sequence {
            guard.ui_sequence = sequence;
            guard.ui_attached = attached;
        }
        Ok(())
    }
}

/// Computes the Go-compatible SHA-256 fingerprint for `engine.command`
/// (`Request{apiVersion: 1, operationId: "", method: "engine.command", params: canonical(cmd)}`),
/// applying Go `encoding/json` HTML escaping (`<`, `>`, `&`).
pub fn engine_command_fingerprint(command: &EngineCommand) -> String {
    let raw = engine_command_fingerprint_json(command);
    go_json_sha256_hex(&raw)
}

fn engine_command_fingerprint_json(command: &EngineCommand) -> Vec<u8> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct GoEngineFingerprintRequest<'a> {
        api_version: u32,
        operation_id: &'a str,
        method: &'a str,
        params: Value,
    }

    let mut cmd_map = BTreeMap::new();
    cmd_map.insert("method".to_owned(), Value::String(command.method.clone()));
    if let Some(params) = &command.params {
        cmd_map.insert("params".to_owned(), canonicalize_json(params));
    }
    let mut canonical_cmd = Map::new();
    for (k, v) in cmd_map {
        canonical_cmd.insert(k, v);
    }

    let wire = GoEngineFingerprintRequest {
        api_version: API_VERSION,
        operation_id: "",
        method: "engine.command",
        params: Value::Object(canonical_cmd),
    };
    serde_json::to_vec(&wire).unwrap_or_default()
}

fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

pub(crate) fn canonical_runtime_method(method: &str, desired_running: bool) -> &str {
    match method {
        "runtime.toggle" => {
            if desired_running {
                "stop"
            } else {
                "connect"
            }
        }
        "runtime.start" | "start" | "connect" => "connect",
        "runtime.apply" | "apply" => "apply",
        "runtime.restart" | "restart" => "restart",
        "runtime.stop" | "stop" => "stop",
        "runtime.recover" | "recover" => "recover",
        "forget" => "forget",
        "warm" => "warm",
        other => other,
    }
}

pub(crate) fn record_receipt(
    map: &mut BTreeMap<String, Receipt>,
    order: &mut VecDeque<String>,
    receipt: Receipt,
) {
    let id = receipt.operation_id.clone();
    if !map.contains_key(&id) {
        order.push_back(id.clone());
    }
    map.insert(id, receipt);
    while order.len() > MAX_RETAINED_RECEIPTS {
        if let Some(oldest) = order.pop_front() {
            if map
                .get(&oldest)
                .is_some_and(|r| r.status != ReceiptStatus::Accepted)
            {
                map.remove(&oldest);
            } else {
                order.push_back(oldest);
                break;
            }
        }
    }
}
