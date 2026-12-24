//! Application service, storage v1 compatibility contracts, and API v1 dispatcher.

use std::collections::{BTreeMap, VecDeque};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

use flclashm_api::{
    API_VERSION, ApiError, ApiMethod, ApplicationCommandMethod, Capabilities, CatalogProfile,
    CatalogSnapshot, ErrorCode, MAX_OPERATION_ID_BYTES, MAX_REQUEST_BYTES, Presentation,
    QueryMethod, RawRequestEnvelope, Receipt, ReceiptStatus, RequestEnvelope, ResponseEnvelope,
    RuntimeCommandMethod, RuntimeObservation, RuntimeSnapshot, RuntimeState, STORAGE_VERSION,
    Snapshot, TransportErrorCode,
};
use flclashm_compiler::{PlanData, ProfileCompiler, RuntimePlan, SecurityPolicy};
use flclashm_platform::PlatformHost;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

const MAX_RETAINED_RECEIPTS: usize = 128;

fn is_false(value: &bool) -> bool {
    !*value
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Storage compatibility errors for `STORAGE_VERSION = 1` documents.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("unsupported storage version: {0} (expected {STORAGE_VERSION})")]
    UnsupportedVersion(u32),

    #[error("revision conflict: expected {expected}, actual {actual}")]
    Conflict { expected: u64, actual: u64 },

    #[error("resource not found: {0}")]
    NotFound(String),

    #[error("invalid storage document: {0}")]
    InvalidDocument(String),

    #[error("storage backend failure: {0}")]
    Backend(String),
}

/// On-disk profile catalog compatible with Go `profiles.Document` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogDocument {
    pub version: u32,
    pub revision: u64,
    #[serde(default)]
    pub migrated: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub settings: Map<String, Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub profiles: Vec<CatalogProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoring: Option<Value>,
}

impl Default for CatalogDocument {
    fn default() -> Self {
        Self {
            version: STORAGE_VERSION,
            revision: 0,
            migrated: false,
            settings: Map::new(),
            profiles: Vec::new(),
            authoring: None,
        }
    }
}

impl CatalogDocument {
    /// Validates `STORAGE_VERSION` before trusting a loaded catalog document.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        Ok(())
    }

    /// Projects the persisted document into the API v1 [`CatalogSnapshot`].
    pub fn to_snapshot(&self) -> CatalogSnapshot {
        CatalogSnapshot {
            version: Some(self.version),
            revision: self.revision,
            migrated: self.migrated,
            settings: self.settings.clone(),
            profiles: self.profiles.clone(),
            authoring: self.authoring.clone(),
        }
    }
}

/// On-disk application receipt journal compatible with Go `service.appDocument` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationJournal {
    #[serde(default, skip_serializing_if = "is_false")]
    pub notices_migrated: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub subscription_notices: BTreeMap<String, i64>,
    pub version: u32,
    #[serde(default)]
    pub bootstrap_complete: bool,
    #[serde(default)]
    pub legacy_resume: bool,
    #[serde(default)]
    pub legacy_time_zone: String,
    #[serde(default)]
    pub legacy_utc_offset: i32,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub receipts: Vec<Receipt>,
}

impl Default for ApplicationJournal {
    fn default() -> Self {
        Self {
            notices_migrated: false,
            subscription_notices: BTreeMap::new(),
            version: STORAGE_VERSION,
            bootstrap_complete: false,
            legacy_resume: false,
            legacy_time_zone: String::new(),
            legacy_utc_offset: 0,
            receipts: Vec::new(),
        }
    }
}

impl ApplicationJournal {
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        Ok(())
    }
}

/// Desired runtime state persisted in `backend-v1.json` (Go `backend.Desired`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesiredState {
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// Persisted wake flag for a built-in external transport node (Go `backend.NodePersisted`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodePersisted {
    #[serde(default)]
    pub awake: bool,
}

/// Last committed runtime plan and input persisted in `backend-v1.json` (Go `backend.Applied`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedState {
    pub plan: PlanData,
    pub input: Value,
    #[serde(default)]
    pub running: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub nodes: BTreeMap<String, NodePersisted>,
}

/// In-flight journal entry persisted in `backend-v1.json` (Go `backend.Pending`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingState {
    pub fingerprint: String,
    pub operation_id: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub generation: u64,
}

/// On-disk runtime state compatible with Go `backend.Document` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeDocument {
    pub version: u32,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub desired: DesiredState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<AppliedState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingState>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub receipts: Vec<Receipt>,
}

impl Default for RuntimeDocument {
    fn default() -> Self {
        Self {
            version: STORAGE_VERSION,
            generation: 0,
            sequence: 0,
            desired: DesiredState::default(),
            applied: None,
            pending: None,
            receipts: Vec::new(),
        }
    }
}

impl RuntimeDocument {
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        if let Some(applied) = &self.applied {
            RuntimePlan::restore(applied.plan.clone())
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            if applied.plan.generation > self.generation {
                return Err(StorageError::InvalidDocument(
                    "applied generation exceeds high-water mark".to_owned(),
                ));
            }
            if !applied.input.is_object() {
                return Err(StorageError::InvalidDocument(
                    "applied input must be a JSON object".to_owned(),
                ));
            }
        }
        if let Some(input) = &self.desired.input
            && !input.is_object()
        {
            return Err(StorageError::InvalidDocument(
                "desired input must be a JSON object".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Persistence contract supporting `StorageVersion = 1` documents.
pub trait BackendStore: Send + Sync {
    fn load_catalog(&self) -> Result<CatalogDocument, StorageError>;
    fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError>;

    fn load_journal(&self) -> Result<ApplicationJournal, StorageError>;
    fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError>;

    fn load_runtime(&self) -> Result<RuntimeDocument, StorageError>;
    fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError>;
}

/// Thread-safe in-memory [`BackendStore`] suitable for tests and early Wave 0 wiring.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    state: Mutex<InMemoryStoreState>,
}

#[derive(Debug, Default)]
struct InMemoryStoreState {
    catalog: CatalogDocument,
    journal: ApplicationJournal,
    runtime: RuntimeDocument,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BackendStore for InMemoryStore {
    fn load_catalog(&self) -> Result<CatalogDocument, StorageError> {
        let doc = lock_unpoisoned(&self.state).catalog.clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
        doc.validate()?;
        lock_unpoisoned(&self.state).catalog = doc.clone();
        Ok(())
    }

    fn load_journal(&self) -> Result<ApplicationJournal, StorageError> {
        let doc = lock_unpoisoned(&self.state).journal.clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError> {
        doc.validate()?;
        lock_unpoisoned(&self.state).journal = doc.clone();
        Ok(())
    }

    fn load_runtime(&self) -> Result<RuntimeDocument, StorageError> {
        let doc = lock_unpoisoned(&self.state).runtime.clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError> {
        doc.validate()?;
        lock_unpoisoned(&self.state).runtime = doc.clone();
        Ok(())
    }
}

/// Errors produced by [`BackendService`].
#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error("backend service is closed")]
    Closed,
}

/// Portable backend service and API v1 JSON dispatcher.
pub struct BackendService {
    instance_id: String,
    host: Arc<dyn PlatformHost>,
    compiler: Arc<dyn ProfileCompiler>,
    store: Arc<dyn BackendStore>,
    state: Mutex<ServiceRuntimeState>,
}

struct ServiceRuntimeState {
    closed: bool,
    seq: u64,
    runtime: RuntimeSnapshot,
    applied_plan: Option<Arc<RuntimePlan>>,
    runtime_receipts: BTreeMap<String, Receipt>,
    runtime_receipt_order: VecDeque<String>,
    app_receipts: BTreeMap<String, Receipt>,
    app_receipt_order: VecDeque<String>,
}

impl ServiceRuntimeState {
    fn record_receipt(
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
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationIdParams {
    operation_id: String,
}

impl BackendService {
    /// Opens a [`BackendService`] using the supplied host, compiler, and store.
    pub fn open(
        instance_id: impl Into<String>,
        host: Arc<dyn PlatformHost>,
        compiler: Arc<dyn ProfileCompiler>,
        store: Arc<dyn BackendStore>,
    ) -> Result<Self, ServiceError> {
        let _ = store.load_catalog()?;
        let journal = store.load_journal()?;
        let runtime_doc = store.load_runtime()?;
        let (applied_plan, applied_running) = match &runtime_doc.applied {
            Some(applied) => {
                let plan = RuntimePlan::restore(applied.plan.clone())
                    .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
                (Some(plan), applied.running)
            }
            None => (None, false),
        };

        let mut runtime_receipts = BTreeMap::new();
        let mut runtime_receipt_order = VecDeque::new();
        for mut receipt in runtime_doc.receipts {
            if receipt.status == ReceiptStatus::Accepted {
                receipt.status = ReceiptStatus::Interrupted;
                receipt.error = Some("operation interrupted before commit".to_owned());
            }
            ServiceRuntimeState::record_receipt(
                &mut runtime_receipts,
                &mut runtime_receipt_order,
                receipt,
            );
        }
        if let Some(pending) = &runtime_doc.pending
            && !runtime_receipts.contains_key(&pending.operation_id)
        {
            ServiceRuntimeState::record_receipt(
                &mut runtime_receipts,
                &mut runtime_receipt_order,
                Receipt {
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
                },
            );
        }

        let mut app_receipts = BTreeMap::new();
        let mut app_receipt_order = VecDeque::new();
        for mut receipt in journal.receipts {
            if receipt.status == ReceiptStatus::Accepted {
                receipt.status = ReceiptStatus::Interrupted;
                receipt.error = Some("operation interrupted before acknowledgement".to_owned());
            }
            ServiceRuntimeState::record_receipt(&mut app_receipts, &mut app_receipt_order, receipt);
        }

        let instance_id = instance_id.into();
        let runtime = RuntimeSnapshot {
            instance_id: instance_id.clone(),
            api_version: API_VERSION,
            seq: runtime_doc.sequence,
            nodes: Vec::new(),
            nodes_generation: 0,
            generation: runtime_doc.generation,
            applied_generation: applied_plan.as_ref().map_or(0, |plan| plan.generation()),
            desired_running: runtime_doc.desired.running,
            applied_running,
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

        Ok(Self {
            instance_id,
            host,
            compiler,
            store,
            state: Mutex::new(ServiceRuntimeState {
                closed: false,
                seq: runtime_doc.sequence,
                runtime,
                applied_plan,
                runtime_receipts,
                runtime_receipt_order,
                app_receipts,
                app_receipt_order,
            }),
        })
    }

    /// Returns the configured [`PlatformHost`].
    pub fn host(&self) -> &Arc<dyn PlatformHost> {
        &self.host
    }

    /// Returns the configured [`ProfileCompiler`].
    pub fn compiler(&self) -> &Arc<dyn ProfileCompiler> {
        &self.compiler
    }

    /// Returns the `capabilities` payload for this service instance.
    pub fn capabilities(&self) -> Capabilities {
        Capabilities::for_platform(self.host.platform_name())
    }

    /// Returns a point-in-time API v1 [`Snapshot`].
    pub fn snapshot(&self) -> Result<Snapshot, ServiceError> {
        let catalog = self.store.load_catalog()?;
        let guard = lock_unpoisoned(&self.state);
        Ok(Snapshot {
            api_version: API_VERSION,
            seq: guard.seq,
            runtime: guard.runtime.clone(),
            catalog: catalog.to_snapshot(),
        })
    }

    /// Returns the read-only [`Presentation`] projection.
    pub fn presentation(&self) -> Result<Presentation, ServiceError> {
        let catalog = self.store.load_catalog()?;
        let guard = lock_unpoisoned(&self.state);
        let selected_id = catalog
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let active_profile = selected_id.and_then(|id| {
            catalog.profiles.iter().find(|profile| {
                profile
                    .metadata
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|candidate| candidate == id)
            })
        });
        let has_active_profile = active_profile.is_some();

        let mut provider_headers = BTreeMap::new();
        if let Some(headers) = active_profile
            .and_then(|profile| profile.metadata.get("providerHeaders"))
            .and_then(Value::as_object)
        {
            for (key, value) in headers {
                if let Some(text) = value.as_str() {
                    provider_headers.insert(key.clone(), text.to_owned());
                }
            }
        }
        let global_mode_enabled =
            !SecurityPolicy::has_provider_special(&provider_headers, "noglobal");

        let mut mode = catalog
            .settings
            .get("patchClashConfig")
            .and_then(|v| v.get("mode"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or("rule")
            .to_owned();
        if !global_mode_enabled && mode.eq_ignore_ascii_case("global") {
            mode = "rule".to_owned();
        }

        let requires_vpn = catalog
            .settings
            .get("vpnProps")
            .and_then(|v| v.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let theme_props = catalog
            .settings
            .get("themeProps")
            .and_then(Value::as_object);
        let theme_mode = theme_props
            .and_then(|props| props.get("themeMode"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let pure_black = theme_props
            .and_then(|props| props.get("pureBlack"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        Ok(Presentation {
            requires_vpn,
            has_active_profile,
            mode,
            global_mode_enabled,
            notification_title: "FlClashM".to_owned(),
            applied_generation: guard.runtime.applied_generation,
            theme_mode,
            pure_black,
            runtime: Some(guard.runtime.clone()),
        })
    }

    /// Marks the service closed so further requests fail with `backend_closed`.
    pub fn close(&self) {
        lock_unpoisoned(&self.state).closed = true;
    }

    /// Returns the service instance identifier.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Transport-independent JSON boundary matching Go `service.App.Handle`.
    pub fn handle_raw(&self, raw: &[u8]) -> Vec<u8> {
        if raw.len() > MAX_REQUEST_BYTES {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                "",
                ApiError::transport(
                    TransportErrorCode::RequestTooLarge,
                    "request exceeds size limit",
                ),
            ));
        }

        let Ok(text) = std::str::from_utf8(raw) else {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                "",
                ApiError::transport(
                    TransportErrorCode::InvalidRequest,
                    "invalid backend request",
                ),
            ));
        };

        let Ok(raw_req) = serde_json::from_str::<RawRequestEnvelope>(text) else {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                "",
                ApiError::transport(
                    TransportErrorCode::InvalidRequest,
                    "invalid backend request",
                ),
            ));
        };

        if raw_req.api_version != API_VERSION {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                raw_req.operation_id,
                ApiError::transport(
                    TransportErrorCode::UnsupportedVersion,
                    "unsupported API version",
                ),
            ));
        }

        if raw_req.operation_id.is_empty() || raw_req.operation_id.len() > MAX_OPERATION_ID_BYTES {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                raw_req.operation_id,
                ApiError::transport(
                    TransportErrorCode::InvalidRequest,
                    "operationId must contain 1..128 bytes",
                ),
            ));
        }

        if lock_unpoisoned(&self.state).closed {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                raw_req.operation_id,
                ApiError {
                    code: TransportErrorCode::BackendClosed,
                    message: "backend is closing".to_owned(),
                    error_code: Some(ErrorCode::Closed),
                    error_details: BTreeMap::new(),
                },
            ));
        }

        let method = match ApiMethod::from_str(&raw_req.method) {
            Ok(method) => method,
            Err(_) => {
                let message = if raw_req.method.starts_with("runtime.") {
                    "unsupported runtime command"
                } else {
                    "unsupported application command"
                };
                return serialize_response(&ResponseEnvelope::<Value>::err(
                    raw_req.operation_id,
                    ApiError::rejected(ErrorCode::Failed, message),
                ));
            }
        };

        let response = self.handle_request(RequestEnvelope {
            api_version: raw_req.api_version,
            operation_id: raw_req.operation_id,
            method,
            params: raw_req.params,
        });
        serialize_response(&response)
    }

    /// Dispatches a validated API v1 [`RequestEnvelope`].
    pub fn handle_request(&self, request: RequestEnvelope) -> ResponseEnvelope<Value> {
        let op_id = request.operation_id.clone();
        match request.method {
            ApiMethod::Query(query) => self.dispatch_query(op_id, query, request.params),
            ApiMethod::RuntimeCommand(cmd) => self.dispatch_runtime_command(op_id, cmd),
            ApiMethod::ApplicationCommand(cmd) => self.dispatch_application_command(op_id, cmd),
        }
    }

    fn dispatch_query(
        &self,
        op_id: String,
        query: QueryMethod,
        params: Option<Value>,
    ) -> ResponseEnvelope<Value> {
        match query {
            QueryMethod::Capabilities => ok_serialized(op_id, &self.capabilities()),
            QueryMethod::Snapshot => match self.snapshot() {
                Ok(snapshot) => ok_serialized(op_id, &snapshot),
                Err(err) => ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(ErrorCode::Failed, err.to_string()),
                ),
            },
            QueryMethod::Presentation => match self.presentation() {
                Ok(presentation) => ok_serialized(op_id, &presentation),
                Err(err) => ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(ErrorCode::Failed, err.to_string()),
                ),
            },
            QueryMethod::RuntimeView => {
                let guard = lock_unpoisoned(&self.state);
                match &guard.applied_plan {
                    Some(plan) => match serde_json::from_str::<Value>(plan.payload_json()) {
                        Ok(value) => ResponseEnvelope::ok(op_id, value),
                        Err(err) => ResponseEnvelope::err(
                            op_id,
                            ApiError::rejected(ErrorCode::Failed, err.to_string()),
                        ),
                    },
                    None => ResponseEnvelope::ok(op_id, Value::Null),
                }
            }
            QueryMethod::SettingsGet => match self.store.load_catalog() {
                Ok(catalog) => ResponseEnvelope::ok(op_id, Value::Object(catalog.settings)),
                Err(err) => ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(ErrorCode::Failed, err.to_string()),
                ),
            },
            QueryMethod::OperationGet => {
                let Some(target_id) = decode_operation_id_params(params) else {
                    return ResponseEnvelope::err(
                        op_id,
                        ApiError::transport(
                            TransportErrorCode::InvalidRequest,
                            "target operationId is required",
                        ),
                    );
                };
                let guard = lock_unpoisoned(&self.state);
                match guard
                    .app_receipts
                    .get(&target_id)
                    .or_else(|| guard.runtime_receipts.get(&target_id))
                {
                    Some(receipt) => ok_serialized(op_id, receipt),
                    None => ResponseEnvelope::err(
                        op_id,
                        ApiError::rejected(ErrorCode::Failed, "unknown operation"),
                    ),
                }
            }
            QueryMethod::OperationCancel => {
                let Some(target_id) = decode_operation_id_params(params) else {
                    return ResponseEnvelope::err(
                        op_id,
                        ApiError::transport(
                            TransportErrorCode::InvalidRequest,
                            "target operationId is required",
                        ),
                    );
                };
                let mut guard = lock_unpoisoned(&self.state);
                let cancelled = cancel_receipt_in_map(&mut guard.app_receipts, &target_id)
                    || cancel_receipt_in_map(&mut guard.runtime_receipts, &target_id);
                ResponseEnvelope::ok(op_id, Value::Bool(cancelled))
            }
            _ => ResponseEnvelope::err(
                op_id,
                ApiError::rejected(
                    ErrorCode::Failed,
                    format!("query `{}` handler is not yet wired", query.as_str()),
                ),
            ),
        }
    }

    fn dispatch_runtime_command(
        &self,
        op_id: String,
        command: RuntimeCommandMethod,
    ) -> ResponseEnvelope<Value> {
        let mut guard = lock_unpoisoned(&self.state);
        if guard.app_receipts.contains_key(&op_id) {
            return ResponseEnvelope::err(
                op_id,
                ApiError::rejected(
                    ErrorCode::Failed,
                    "operationId belongs to an application command",
                ),
            );
        }
        if let Some(existing) = guard.runtime_receipts.get(&op_id) {
            if existing
                .method
                .as_deref()
                .is_some_and(|m| m != command.as_str())
                && command != RuntimeCommandMethod::Toggle
            {
                return ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(
                        ErrorCode::Failed,
                        "operationId reused for a different command",
                    ),
                );
            }
            return ok_serialized(op_id, existing);
        }
        let mut receipt = Receipt::accepted(&op_id, command.as_str());
        receipt.generation = Some(guard.runtime.generation);
        let state = &mut *guard;
        ServiceRuntimeState::record_receipt(
            &mut state.runtime_receipts,
            &mut state.runtime_receipt_order,
            receipt.clone(),
        );
        ok_serialized(op_id, &receipt)
    }

    fn dispatch_application_command(
        &self,
        op_id: String,
        command: ApplicationCommandMethod,
    ) -> ResponseEnvelope<Value> {
        let mut guard = lock_unpoisoned(&self.state);
        if guard.runtime_receipts.contains_key(&op_id) {
            return ResponseEnvelope::err(
                op_id,
                ApiError::rejected(
                    ErrorCode::Failed,
                    "operationId belongs to a runtime command",
                ),
            );
        }
        if let Some(existing) = guard.app_receipts.get(&op_id) {
            if existing
                .method
                .as_deref()
                .is_some_and(|m| m != command.as_str())
            {
                return ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(
                        ErrorCode::Failed,
                        "operationId reused for a different command",
                    ),
                );
            }
            return ok_serialized(op_id, existing);
        }
        let receipt = Receipt::accepted(&op_id, command.as_str());
        let state = &mut *guard;
        ServiceRuntimeState::record_receipt(
            &mut state.app_receipts,
            &mut state.app_receipt_order,
            receipt.clone(),
        );
        ok_serialized(op_id, &receipt)
    }
}

fn decode_operation_id_params(params: Option<Value>) -> Option<String> {
    let raw = params.unwrap_or_else(|| Value::Object(Map::new()));
    let parsed: OperationIdParams = serde_json::from_value(raw).ok()?;
    (!parsed.operation_id.is_empty()).then_some(parsed.operation_id)
}

fn cancel_receipt_in_map(map: &mut BTreeMap<String, Receipt>, operation_id: &str) -> bool {
    let Some(receipt) = map.get_mut(operation_id) else {
        return false;
    };
    if receipt.status != ReceiptStatus::Accepted {
        return false;
    }
    receipt.status = ReceiptStatus::Cancelled;
    receipt.error_code = Some(ErrorCode::Cancelled);
    receipt.error = Some("operation cancelled".to_owned());
    true
}

fn ok_serialized<T: Serialize>(op_id: String, value: &T) -> ResponseEnvelope<Value> {
    match serde_json::to_value(value) {
        Ok(encoded) => ResponseEnvelope::ok(op_id, encoded),
        Err(err) => ResponseEnvelope::err(
            op_id,
            ApiError::rejected(ErrorCode::Failed, err.to_string()),
        ),
    }
}

fn serialize_response(response: &ResponseEnvelope<Value>) -> Vec<u8> {
    serde_json::to_vec(response).unwrap_or_else(|_| {
        br#"{"apiVersion":1,"operationId":"","error":{"code":"command_rejected","message":"failed to encode response","errorCode":"failed"}}"#.to_vec()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use flclashm_api::{
        API_VERSION, ApplicationCommandMethod, Capabilities, QueryMethod, ResponseEnvelope,
        RuntimeCommandMethod, STORAGE_VERSION, Snapshot, TransportErrorCode,
    };
    use flclashm_compiler::DefaultProfileCompiler;
    use flclashm_platform::test_support::MockPlatformHost;
    use serde_json::{Value, json};

    use super::{
        ApplicationJournal, BackendService, BackendStore, CatalogDocument, InMemoryStore,
        RuntimeDocument, StorageError,
    };

    fn new_service() -> BackendService {
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-service-test"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        BackendService::open("inst-test", host, compiler, store).expect("open service")
    }

    #[test]
    fn storage_v1_documents_reject_incompatible_versions() {
        let store = InMemoryStore::new();
        let bad_catalog = CatalogDocument {
            version: STORAGE_VERSION + 1,
            ..CatalogDocument::default()
        };
        assert!(matches!(
            store.save_catalog(&bad_catalog),
            Err(StorageError::UnsupportedVersion(2))
        ));

        let bad_journal = ApplicationJournal {
            version: 0,
            ..ApplicationJournal::default()
        };
        assert!(matches!(
            store.save_journal(&bad_journal),
            Err(StorageError::UnsupportedVersion(0))
        ));

        let bad_runtime = RuntimeDocument {
            version: 99,
            ..RuntimeDocument::default()
        };
        assert!(matches!(
            store.save_runtime(&bad_runtime),
            Err(StorageError::UnsupportedVersion(99))
        ));
    }

    #[test]
    fn dispatcher_handles_capabilities_snapshot_and_all_contract_methods() {
        let service = new_service();

        let cap_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"cap-1","method":"capabilities","params":{}}"#,
        );
        let cap_resp: ResponseEnvelope<Capabilities> = serde_json::from_slice(&cap_raw).unwrap();
        assert_eq!(cap_resp.api_version, API_VERSION);
        assert_eq!(
            cap_resp.result.unwrap(),
            Capabilities::for_platform("android")
        );

        let snap_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"snap-1","method":"snapshot","params":{}}"#,
        );
        let snap_resp: ResponseEnvelope<Snapshot> = serde_json::from_slice(&snap_raw).unwrap();
        assert_eq!(snap_resp.result.unwrap().runtime.instance_id, "inst-test");

        for method in QueryMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .chain(RuntimeCommandMethod::ALL.iter().map(|m| m.as_str()))
            .chain(ApplicationCommandMethod::ALL.iter().map(|m| m.as_str()))
        {
            let payload = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": format!("op-{method}"),
                "method": method,
                "params": {}
            }))
            .unwrap();
            let raw = service.handle_raw(&payload);
            let resp: ResponseEnvelope<Value> = serde_json::from_slice(&raw).unwrap();
            if let Some(err) = resp.error {
                assert_ne!(err.message, "unsupported application command");
                assert_ne!(err.message, "unsupported runtime command");
            }
        }
    }

    #[test]
    fn dispatcher_rejects_bad_version_unknown_fields_and_closed_service() {
        let service = new_service();

        let bad_version =
            service.handle_raw(br#"{"apiVersion":2,"operationId":"op-1","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&bad_version).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::UnsupportedVersion
        );

        let missing_version = service.handle_raw(br#"{"operationId":"op-1","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&missing_version).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::UnsupportedVersion
        );

        let unknown_field = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"op-1","method":"snapshot","extra":true}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&unknown_field).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::InvalidRequest);

        let unknown_param = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"op-get","method":"operation.get","params":{"operationId":"x","extra":1}}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&unknown_param).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::InvalidRequest);

        service.close();
        let closed =
            service.handle_raw(br#"{"apiVersion":1,"operationId":"op-2","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&closed).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::BackendClosed);
    }

    #[test]
    fn operation_cancel_transitions_receipt_and_enforces_operation_id_uniqueness() {
        let service = new_service();

        let started = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"runtime.start","params":{}}"#,
        );
        let resp: ResponseEnvelope<flclashm_api::Receipt> =
            serde_json::from_slice(&started).unwrap();
        assert_eq!(
            resp.result.unwrap().status,
            flclashm_api::ReceiptStatus::Accepted
        );

        // Idempotent retry returns the same receipt.
        let retry = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"runtime.start","params":{}}"#,
        );
        let resp: ResponseEnvelope<flclashm_api::Receipt> = serde_json::from_slice(&retry).unwrap();
        assert_eq!(resp.result.unwrap().operation_id, "rt-1");

        // Reusing operationId for another command or namespace is rejected.
        let conflict = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"runtime.stop","params":{}}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&conflict).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::CommandRejected
        );

        let cross_ns = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"settings.patch","params":{}}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&cross_ns).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::CommandRejected
        );

        // First cancel succeeds and transitions receipt to Cancelled; second cancel returns false.
        let cancel_first = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"c-1","method":"operation.cancel","params":{"operationId":"rt-1"}}"#,
        );
        let resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_first).unwrap();
        assert_eq!(resp.result, Some(true));

        let cancel_second = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"c-2","method":"operation.cancel","params":{"operationId":"rt-1"}}"#,
        );
        let resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_second).unwrap();
        assert_eq!(resp.result, Some(false));

        let fetched = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"g-1","method":"operation.get","params":{"operationId":"rt-1"}}"#,
        );
        let resp: ResponseEnvelope<flclashm_api::Receipt> =
            serde_json::from_slice(&fetched).unwrap();
        let receipt = resp.result.unwrap();
        assert_eq!(receipt.status, flclashm_api::ReceiptStatus::Cancelled);
        assert_eq!(receipt.error_code, Some(flclashm_api::ErrorCode::Cancelled));
    }

    #[test]
    fn storage_v1_documents_deserialize_go_backend_and_application_journals() {
        let sealed =
            flclashm_compiler::RuntimePlan::seal(2, &json!({"profileId": "p1"}), Vec::new())
                .expect("seal plan");
        let plan_json = serde_json::to_value(sealed.to_plan_data()).unwrap();
        let go_runtime_json = json!({
            "version": 1,
            "generation": 2,
            "sequence": 9,
            "desired": {
                "running": true,
                "input": { "version": 1, "settings": {} }
            },
            "applied": {
                "plan": plan_json,
                "input": { "version": 1, "settings": {} },
                "running": true,
                "nodes": { "byedpi-1": { "awake": true } }
            },
            "pending": {
                "fingerprint": "fp-1",
                "operationId": "op-pending",
                "method": "connect",
                "generation": 2
            },
            "receipts": []
        });
        let runtime_doc: RuntimeDocument = serde_json::from_value(go_runtime_json).unwrap();
        runtime_doc
            .validate()
            .expect("Go backend-v1.json must validate");
        assert!(runtime_doc.desired.running);
        assert!(runtime_doc.applied.as_ref().unwrap().running);

        let go_app_json = json!({
            "noticesMigrated": true,
            "subscriptionNotices": { "p1": 1765300000 },
            "version": 1,
            "bootstrapComplete": true,
            "legacyResume": false,
            "legacyTimeZone": "UTC",
            "legacyUtcOffset": 0,
            "receipts": []
        });
        let journal: ApplicationJournal = serde_json::from_value(go_app_json).unwrap();
        journal
            .validate()
            .expect("Go application-v1.json must validate");
        assert!(journal.notices_migrated);
        assert_eq!(journal.subscription_notices.get("p1"), Some(&1_765_300_000));

        let store = Arc::new(InMemoryStore::new());
        store.save_runtime(&runtime_doc).unwrap();
        store.save_journal(&journal).unwrap();
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-go-compat"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open("inst-go", host, compiler, store).unwrap();

        let snap = service.snapshot().unwrap();
        assert_eq!(snap.runtime.applied_generation, 2);
        assert!(snap.runtime.applied_running);

        // Orphaned pending operation from Go journal is exposed as interrupted.
        let fetched = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"g-pending","method":"operation.get","params":{"operationId":"op-pending"}}"#,
        );
        let resp: ResponseEnvelope<flclashm_api::Receipt> =
            serde_json::from_slice(&fetched).unwrap();
        assert_eq!(
            resp.result.unwrap().status,
            flclashm_api::ReceiptStatus::Interrupted
        );
    }

    #[test]
    fn presentation_projects_theme_and_noglobal_policy() {
        let store = Arc::new(InMemoryStore::new());
        let mut catalog = CatalogDocument::default();
        catalog
            .settings
            .insert("currentProfileId".to_owned(), json!("p1"));
        catalog
            .settings
            .insert("patchClashConfig".to_owned(), json!({"mode": "global"}));
        catalog.settings.insert(
            "themeProps".to_owned(),
            json!({"themeMode": "dark", "pureBlack": true}),
        );
        let mut meta = serde_json::Map::new();
        meta.insert("id".to_owned(), json!("p1"));
        meta.insert(
            "providerHeaders".to_owned(),
            json!({"flclashm-special": "noglobal"}),
        );
        catalog.profiles.push(flclashm_api::CatalogProfile {
            source_missing: false,
            metadata: meta,
            revision: 1,
            digest: None,
        });
        store.save_catalog(&catalog).unwrap();

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-pres"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open("inst-pres", host, compiler, store).unwrap();
        let pres = service.presentation().unwrap();
        assert!(pres.has_active_profile);
        assert!(!pres.global_mode_enabled);
        assert_eq!(pres.mode, "rule");
        assert_eq!(pres.theme_mode.as_deref(), Some("dark"));
        assert!(pres.pure_black);
    }
}
