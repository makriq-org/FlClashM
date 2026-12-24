//! Application service, storage v1 compatibility contracts, and API v1 dispatcher.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use flclashm_api::{
    API_VERSION, ApiError, ApiMethod, ApplicationCommandMethod, Capabilities, CatalogProfile,
    CatalogSnapshot, ErrorCode, MAX_OPERATION_ID_BYTES, MAX_REQUEST_BYTES, Presentation,
    QueryMethod, RawRequestEnvelope, Receipt, RequestEnvelope, ResponseEnvelope,
    RuntimeCommandMethod, RuntimeObservation, RuntimeSnapshot, RuntimeState, STORAGE_VERSION,
    Snapshot, TransportErrorCode,
};
use flclashm_compiler::{PlanData, ProfileCompiler, RuntimePlan};
use flclashm_platform::PlatformHost;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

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
    #[serde(default)]
    pub settings: Map<String, Value>,
    #[serde(default)]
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
    pub version: u32,
    #[serde(default)]
    pub bootstrap_complete: bool,
    #[serde(default)]
    pub legacy_resume: bool,
    #[serde(default)]
    pub legacy_time_zone: String,
    #[serde(default)]
    pub legacy_utc_offset: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<Receipt>,
}

impl Default for ApplicationJournal {
    fn default() -> Self {
        Self {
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

/// On-disk runtime state compatible with Go `backend.Document` (`version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeDocument {
    pub version: u32,
    pub generation: u64,
    pub sequence: u64,
    pub desired_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_plan: Option<PlanData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<Receipt>,
}

impl Default for RuntimeDocument {
    fn default() -> Self {
        Self {
            version: STORAGE_VERSION,
            generation: 0,
            sequence: 0,
            desired_running: false,
            applied_plan: None,
            receipts: Vec::new(),
        }
    }
}

impl RuntimeDocument {
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.version != STORAGE_VERSION {
            return Err(StorageError::UnsupportedVersion(self.version));
        }
        if let Some(plan) = &self.applied_plan {
            RuntimePlan::restore(plan.clone())
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            if plan.generation > self.generation {
                return Err(StorageError::InvalidDocument(
                    "applied generation exceeds high-water mark".to_owned(),
                ));
            }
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
        let doc = self
            .state
            .lock()
            .expect("in-memory store poisoned")
            .catalog
            .clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
        doc.validate()?;
        self.state.lock().expect("in-memory store poisoned").catalog = doc.clone();
        Ok(())
    }

    fn load_journal(&self) -> Result<ApplicationJournal, StorageError> {
        let doc = self
            .state
            .lock()
            .expect("in-memory store poisoned")
            .journal
            .clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError> {
        doc.validate()?;
        self.state.lock().expect("in-memory store poisoned").journal = doc.clone();
        Ok(())
    }

    fn load_runtime(&self) -> Result<RuntimeDocument, StorageError> {
        let doc = self
            .state
            .lock()
            .expect("in-memory store poisoned")
            .runtime
            .clone();
        doc.validate()?;
        Ok(doc)
    }

    fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError> {
        doc.validate()?;
        self.state.lock().expect("in-memory store poisoned").runtime = doc.clone();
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
    receipts: BTreeMap<String, Receipt>,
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
        let _ = store.load_journal()?;
        let runtime_doc = store.load_runtime()?;
        let applied_plan = runtime_doc
            .applied_plan
            .clone()
            .map(RuntimePlan::restore)
            .transpose()
            .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;

        let instance_id = instance_id.into();
        let runtime = RuntimeSnapshot {
            instance_id: instance_id.clone(),
            api_version: API_VERSION,
            seq: runtime_doc.sequence,
            nodes: Vec::new(),
            nodes_generation: 0,
            generation: runtime_doc.generation,
            applied_generation: applied_plan.as_ref().map_or(0, |plan| plan.generation()),
            desired_running: runtime_doc.desired_running,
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
                receipts: BTreeMap::new(),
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
        let guard = self.state.lock().expect("service lock poisoned");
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
        let guard = self.state.lock().expect("service lock poisoned");
        let has_active_profile = catalog
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty());
        let mode = catalog
            .settings
            .get("patchClashConfig")
            .and_then(|v| v.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("rule")
            .to_owned();
        let requires_vpn = catalog
            .settings
            .get("vpnProps")
            .and_then(|v| v.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Ok(Presentation {
            requires_vpn,
            has_active_profile,
            mode,
            global_mode_enabled: true,
            notification_title: "FlClashM".to_owned(),
            applied_generation: guard.runtime.applied_generation,
            theme_mode: None,
            pure_black: false,
            runtime: Some(guard.runtime.clone()),
        })
    }

    /// Marks the service closed so further requests fail with `backend_closed`.
    pub fn close(&self) {
        self.state.lock().expect("service lock poisoned").closed = true;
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

        if self.state.lock().expect("service lock poisoned").closed {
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
            QueryMethod::Capabilities => {
                ResponseEnvelope::ok(op_id, serde_json::to_value(self.capabilities()).unwrap())
            }
            QueryMethod::Snapshot => match self.snapshot() {
                Ok(snapshot) => {
                    ResponseEnvelope::ok(op_id, serde_json::to_value(snapshot).unwrap())
                }
                Err(err) => ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(ErrorCode::Failed, err.to_string()),
                ),
            },
            QueryMethod::Presentation => match self.presentation() {
                Ok(presentation) => {
                    ResponseEnvelope::ok(op_id, serde_json::to_value(presentation).unwrap())
                }
                Err(err) => ResponseEnvelope::err(
                    op_id,
                    ApiError::rejected(ErrorCode::Failed, err.to_string()),
                ),
            },
            QueryMethod::RuntimeView => {
                let guard = self.state.lock().expect("service lock poisoned");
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
                let target = params
                    .as_ref()
                    .and_then(|p| p.get("operationId"))
                    .and_then(Value::as_str);
                let Some(target_id) = target.filter(|s| !s.is_empty()) else {
                    return ResponseEnvelope::err(
                        op_id,
                        ApiError::transport(
                            TransportErrorCode::InvalidRequest,
                            "target operationId is required",
                        ),
                    );
                };
                let guard = self.state.lock().expect("service lock poisoned");
                match guard.receipts.get(target_id) {
                    Some(receipt) => {
                        ResponseEnvelope::ok(op_id, serde_json::to_value(receipt).unwrap())
                    }
                    None => ResponseEnvelope::err(
                        op_id,
                        ApiError::rejected(ErrorCode::Failed, "unknown operation"),
                    ),
                }
            }
            QueryMethod::OperationCancel => {
                let target = params
                    .as_ref()
                    .and_then(|p| p.get("operationId"))
                    .and_then(Value::as_str);
                let Some(target_id) = target.filter(|s| !s.is_empty()) else {
                    return ResponseEnvelope::err(
                        op_id,
                        ApiError::transport(
                            TransportErrorCode::InvalidRequest,
                            "target operationId is required",
                        ),
                    );
                };
                let guard = self.state.lock().expect("service lock poisoned");
                ResponseEnvelope::ok(op_id, Value::Bool(guard.receipts.contains_key(target_id)))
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
        let mut receipt = Receipt::accepted(&op_id, command.as_str());
        let mut guard = self.state.lock().expect("service lock poisoned");
        receipt.generation = Some(guard.runtime.generation);
        guard.receipts.insert(op_id.clone(), receipt.clone());
        ResponseEnvelope::ok(op_id, serde_json::to_value(receipt).unwrap())
    }

    fn dispatch_application_command(
        &self,
        op_id: String,
        command: ApplicationCommandMethod,
    ) -> ResponseEnvelope<Value> {
        let receipt = Receipt::accepted(&op_id, command.as_str());
        let mut guard = self.state.lock().expect("service lock poisoned");
        guard.receipts.insert(op_id.clone(), receipt.clone());
        ResponseEnvelope::ok(op_id, serde_json::to_value(receipt).unwrap())
    }
}

fn serialize_response(response: &ResponseEnvelope<Value>) -> Vec<u8> {
    serde_json::to_vec(response).expect("ResponseEnvelope serialization is infallible")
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

        let unknown_field = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"op-1","method":"snapshot","extra":true}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&unknown_field).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::InvalidRequest);

        service.close();
        let closed =
            service.handle_raw(br#"{"apiVersion":1,"operationId":"op-2","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&closed).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::BackendClosed);
    }
}
