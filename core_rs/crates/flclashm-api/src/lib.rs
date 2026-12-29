//! Strict `serde` contract for FlClashM backend API v1.
//!
//! Wire names, envelopes, error codes, receipts, snapshots, and events mirror
//! `spec/api_v1_contract.json`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error;

/// Supported API schema version.
pub const API_VERSION: u32 = 1;

/// Compatible on-disk storage schema version.
pub const STORAGE_VERSION: u32 = 1;

/// Compatible compiled runtime plan version.
pub const PLAN_VERSION: u32 = 1;

/// Maximum serialized JSON request size accepted at the API boundary (16 MiB).
pub const MAX_REQUEST_BYTES: usize = 16 << 20;

/// Maximum byte length of `operationId`.
pub const MAX_OPERATION_ID_BYTES: usize = 128;

/// Built-in external transport names reported in `capabilities`.
pub const BUILTIN_TRANSPORTS: [&str; 6] = [
    "naiveproxy",
    "olcrtc",
    "byedpi",
    "stormdns",
    "qwdtt",
    "soar",
];

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_none_or_zero_i64(value: &Option<i64>) -> bool {
    matches!(value, None | Some(0))
}

fn default_api_version() -> u32 {
    API_VERSION
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Parsing error for API v1 method names.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown API v1 method: {0}")]
pub struct UnknownMethodError(pub String);

/// All 25 read-only / direct query methods of API v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QueryMethod {
    #[serde(rename = "capabilities")]
    Capabilities,
    #[serde(rename = "snapshot")]
    Snapshot,
    #[serde(rename = "presentation")]
    Presentation,
    #[serde(rename = "runtime.view")]
    RuntimeView,
    #[serde(rename = "settings.get")]
    SettingsGet,
    #[serde(rename = "profile.get")]
    ProfileGet,
    #[serde(rename = "profile.inspect")]
    ProfileInspect,
    #[serde(rename = "operation.get")]
    OperationGet,
    #[serde(rename = "operation.cancel")]
    OperationCancel,
    #[serde(rename = "authoring.snapshot")]
    AuthoringSnapshot,
    #[serde(rename = "authoring.evaluate")]
    AuthoringEvaluate,
    #[serde(rename = "authoring.parseLinks")]
    AuthoringParseLinks,
    #[serde(rename = "authoring.resource.read")]
    AuthoringResourceRead,
    #[serde(rename = "resource.get")]
    ResourceGet,
    #[serde(rename = "provider.inspect")]
    ProviderInspect,
    #[serde(rename = "proxy.inspect")]
    ProxyInspect,
    #[serde(rename = "linkSession.start")]
    LinkSessionStart,
    #[serde(rename = "linkSession.get")]
    LinkSessionGet,
    #[serde(rename = "linkSession.stop")]
    LinkSessionStop,
    #[serde(rename = "ipQuality.get")]
    IpQualityGet,
    #[serde(rename = "platform.refreshNetwork")]
    PlatformRefreshNetwork,
    #[serde(rename = "blob.create")]
    BlobCreate,
    #[serde(rename = "blob.append")]
    BlobAppend,
    #[serde(rename = "blob.read")]
    BlobRead,
    #[serde(rename = "blob.delete")]
    BlobDelete,
}

impl QueryMethod {
    /// Canonical list of all 25 query methods in contract order.
    pub const ALL: [Self; 25] = [
        Self::Capabilities,
        Self::Snapshot,
        Self::Presentation,
        Self::RuntimeView,
        Self::SettingsGet,
        Self::ProfileGet,
        Self::ProfileInspect,
        Self::OperationGet,
        Self::OperationCancel,
        Self::AuthoringSnapshot,
        Self::AuthoringEvaluate,
        Self::AuthoringParseLinks,
        Self::AuthoringResourceRead,
        Self::ResourceGet,
        Self::ProviderInspect,
        Self::ProxyInspect,
        Self::LinkSessionStart,
        Self::LinkSessionGet,
        Self::LinkSessionStop,
        Self::IpQualityGet,
        Self::PlatformRefreshNetwork,
        Self::BlobCreate,
        Self::BlobAppend,
        Self::BlobRead,
        Self::BlobDelete,
    ];

    /// Returns the exact API v1 wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capabilities => "capabilities",
            Self::Snapshot => "snapshot",
            Self::Presentation => "presentation",
            Self::RuntimeView => "runtime.view",
            Self::SettingsGet => "settings.get",
            Self::ProfileGet => "profile.get",
            Self::ProfileInspect => "profile.inspect",
            Self::OperationGet => "operation.get",
            Self::OperationCancel => "operation.cancel",
            Self::AuthoringSnapshot => "authoring.snapshot",
            Self::AuthoringEvaluate => "authoring.evaluate",
            Self::AuthoringParseLinks => "authoring.parseLinks",
            Self::AuthoringResourceRead => "authoring.resource.read",
            Self::ResourceGet => "resource.get",
            Self::ProviderInspect => "provider.inspect",
            Self::ProxyInspect => "proxy.inspect",
            Self::LinkSessionStart => "linkSession.start",
            Self::LinkSessionGet => "linkSession.get",
            Self::LinkSessionStop => "linkSession.stop",
            Self::IpQualityGet => "ipQuality.get",
            Self::PlatformRefreshNetwork => "platform.refreshNetwork",
            Self::BlobCreate => "blob.create",
            Self::BlobAppend => "blob.append",
            Self::BlobRead => "blob.read",
            Self::BlobDelete => "blob.delete",
        }
    }
}

impl fmt::Display for QueryMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QueryMethod {
    type Err = UnknownMethodError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|method| method.as_str() == s)
            .ok_or_else(|| UnknownMethodError(s.to_owned()))
    }
}

/// All 6 runtime lifecycle command methods of API v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuntimeCommandMethod {
    #[serde(rename = "runtime.toggle")]
    Toggle,
    #[serde(rename = "runtime.start")]
    Start,
    #[serde(rename = "runtime.apply")]
    Apply,
    #[serde(rename = "runtime.restart")]
    Restart,
    #[serde(rename = "runtime.stop")]
    Stop,
    #[serde(rename = "runtime.recover")]
    Recover,
}

impl RuntimeCommandMethod {
    /// Canonical list of all 6 runtime commands in contract order.
    pub const ALL: [Self; 6] = [
        Self::Toggle,
        Self::Start,
        Self::Apply,
        Self::Restart,
        Self::Stop,
        Self::Recover,
    ];

    /// Returns the exact API v1 wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Toggle => "runtime.toggle",
            Self::Start => "runtime.start",
            Self::Apply => "runtime.apply",
            Self::Restart => "runtime.restart",
            Self::Stop => "runtime.stop",
            Self::Recover => "runtime.recover",
        }
    }
}

impl fmt::Display for RuntimeCommandMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RuntimeCommandMethod {
    type Err = UnknownMethodError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|method| method.as_str() == s)
            .ok_or_else(|| UnknownMethodError(s.to_owned()))
    }
}

/// All 32 application and engine command methods of API v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApplicationCommandMethod {
    #[serde(rename = "authoring.copyProxy")]
    AuthoringCopyProxy,
    #[serde(rename = "provider.export")]
    ProviderExport,
    #[serde(rename = "authoring.resource.export")]
    AuthoringResourceExport,
    #[serde(rename = "storage.clearCache")]
    StorageClearCache,
    #[serde(rename = "storage.collect")]
    StorageCollect,
    #[serde(rename = "profile.clearCache")]
    ProfileClearCache,
    #[serde(rename = "authoring.replace")]
    AuthoringReplace,
    #[serde(rename = "authoring.import")]
    AuthoringImport,
    #[serde(rename = "authoring.resource.update")]
    AuthoringResourceUpdate,
    #[serde(rename = "resource.put")]
    ResourcePut,
    #[serde(rename = "resource.refresh")]
    ResourceRefresh,
    #[serde(rename = "profile.render")]
    ProfileRender,
    #[serde(rename = "subscription.update")]
    SubscriptionUpdate,
    #[serde(rename = "ui.attach")]
    UiAttach,
    #[serde(rename = "ui.detach")]
    UiDetach,
    #[serde(rename = "data.reset")]
    DataReset,
    #[serde(rename = "settings.patch")]
    SettingsPatch,
    #[serde(rename = "profile.put")]
    ProfilePut,
    #[serde(rename = "profile.delete")]
    ProfileDelete,
    #[serde(rename = "profile.select")]
    ProfileSelect,
    #[serde(rename = "profile.reorder")]
    ProfileReorder,
    #[serde(rename = "profile.validate")]
    ProfileValidate,
    #[serde(rename = "profile.export")]
    ProfileExport,
    #[serde(rename = "proxy.select")]
    ProxySelect,
    #[serde(rename = "node.restart")]
    NodeRestart,
    #[serde(rename = "node.reselect")]
    NodeReselect,
    #[serde(rename = "subscription.refresh")]
    SubscriptionRefresh,
    #[serde(rename = "profile.import.url")]
    ProfileImportUrl,
    #[serde(rename = "profile.import.file")]
    ProfileImportFile,
    #[serde(rename = "backup.export")]
    BackupExport,
    #[serde(rename = "backup.restore")]
    BackupRestore,
    #[serde(rename = "engine.command")]
    EngineCommand,
}

impl ApplicationCommandMethod {
    /// Canonical list of all 32 application commands in contract order.
    pub const ALL: [Self; 32] = [
        Self::AuthoringCopyProxy,
        Self::ProviderExport,
        Self::AuthoringResourceExport,
        Self::StorageClearCache,
        Self::StorageCollect,
        Self::ProfileClearCache,
        Self::AuthoringReplace,
        Self::AuthoringImport,
        Self::AuthoringResourceUpdate,
        Self::ResourcePut,
        Self::ResourceRefresh,
        Self::ProfileRender,
        Self::SubscriptionUpdate,
        Self::UiAttach,
        Self::UiDetach,
        Self::DataReset,
        Self::SettingsPatch,
        Self::ProfilePut,
        Self::ProfileDelete,
        Self::ProfileSelect,
        Self::ProfileReorder,
        Self::ProfileValidate,
        Self::ProfileExport,
        Self::ProxySelect,
        Self::NodeRestart,
        Self::NodeReselect,
        Self::SubscriptionRefresh,
        Self::ProfileImportUrl,
        Self::ProfileImportFile,
        Self::BackupExport,
        Self::BackupRestore,
        Self::EngineCommand,
    ];

    /// Returns the exact API v1 wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthoringCopyProxy => "authoring.copyProxy",
            Self::ProviderExport => "provider.export",
            Self::AuthoringResourceExport => "authoring.resource.export",
            Self::StorageClearCache => "storage.clearCache",
            Self::StorageCollect => "storage.collect",
            Self::ProfileClearCache => "profile.clearCache",
            Self::AuthoringReplace => "authoring.replace",
            Self::AuthoringImport => "authoring.import",
            Self::AuthoringResourceUpdate => "authoring.resource.update",
            Self::ResourcePut => "resource.put",
            Self::ResourceRefresh => "resource.refresh",
            Self::ProfileRender => "profile.render",
            Self::SubscriptionUpdate => "subscription.update",
            Self::UiAttach => "ui.attach",
            Self::UiDetach => "ui.detach",
            Self::DataReset => "data.reset",
            Self::SettingsPatch => "settings.patch",
            Self::ProfilePut => "profile.put",
            Self::ProfileDelete => "profile.delete",
            Self::ProfileSelect => "profile.select",
            Self::ProfileReorder => "profile.reorder",
            Self::ProfileValidate => "profile.validate",
            Self::ProfileExport => "profile.export",
            Self::ProxySelect => "proxy.select",
            Self::NodeRestart => "node.restart",
            Self::NodeReselect => "node.reselect",
            Self::SubscriptionRefresh => "subscription.refresh",
            Self::ProfileImportUrl => "profile.import.url",
            Self::ProfileImportFile => "profile.import.file",
            Self::BackupExport => "backup.export",
            Self::BackupRestore => "backup.restore",
            Self::EngineCommand => "engine.command",
        }
    }
}

impl fmt::Display for ApplicationCommandMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApplicationCommandMethod {
    type Err = UnknownMethodError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|method| method.as_str() == s)
            .ok_or_else(|| UnknownMethodError(s.to_owned()))
    }
}

/// Any valid API v1 method across queries, runtime commands, and application commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApiMethod {
    Query(QueryMethod),
    RuntimeCommand(RuntimeCommandMethod),
    ApplicationCommand(ApplicationCommandMethod),
}

impl ApiMethod {
    /// Returns the exact API v1 wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Query(method) => method.as_str(),
            Self::RuntimeCommand(method) => method.as_str(),
            Self::ApplicationCommand(method) => method.as_str(),
        }
    }
}

impl fmt::Display for ApiMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApiMethod {
    type Err = UnknownMethodError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(method) = QueryMethod::from_str(s) {
            return Ok(Self::Query(method));
        }
        if let Ok(method) = RuntimeCommandMethod::from_str(s) {
            return Ok(Self::RuntimeCommand(method));
        }
        if let Ok(method) = ApplicationCommandMethod::from_str(s) {
            return Ok(Self::ApplicationCommand(method));
        }
        Err(UnknownMethodError(s.to_owned()))
    }
}

impl Serialize for ApiMethod {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApiMethod {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Strictly-typed API v1 request envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestEnvelope {
    pub api_version: u32,
    pub operation_id: String,
    pub method: ApiMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Raw request envelope used by dispatchers before validating `method` so
/// missing `apiVersion` returns `unsupported_version`, missing `operationId`
/// returns the Go-compatible length error, and unknown commands return
/// `command_rejected` rather than a parse failure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawRequestEnvelope {
    #[serde(default)]
    pub api_version: u32,
    #[serde(default)]
    pub operation_id: String,
    #[serde(default)]
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Transport-level API rejection code (`ApiError.code`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportErrorCode {
    RequestTooLarge,
    InvalidRequest,
    UnsupportedVersion,
    ResetInProgress,
    BackendClosed,
    CommandRejected,
}

impl TransportErrorCode {
    pub const ALL: [Self; 6] = [
        Self::RequestTooLarge,
        Self::InvalidRequest,
        Self::UnsupportedVersion,
        Self::ResetInProgress,
        Self::BackendClosed,
        Self::CommandRejected,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RequestTooLarge => "request_too_large",
            Self::InvalidRequest => "invalid_request",
            Self::UnsupportedVersion => "unsupported_version",
            Self::ResetInProgress => "reset_in_progress",
            Self::BackendClosed => "backend_closed",
            Self::CommandRejected => "command_rejected",
        }
    }
}

/// Machine-readable operation failure classification (`Receipt.errorCode` / `ApiError.errorCode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Superseded,
    Cancelled,
    Closed,
    Failed,
    Conflict,
    ProfileInvalid,
    SubscriptionDownloadFailed,
    SubscriptionHttpError,
    PasswordRequired,
    InvalidPassword,
    NodeStartFailed,
}

impl ErrorCode {
    pub const ALL: [Self; 11] = [
        Self::Superseded,
        Self::Cancelled,
        Self::Closed,
        Self::Failed,
        Self::Conflict,
        Self::ProfileInvalid,
        Self::SubscriptionDownloadFailed,
        Self::SubscriptionHttpError,
        Self::PasswordRequired,
        Self::InvalidPassword,
        Self::NodeStartFailed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Superseded => "superseded",
            Self::Cancelled => "cancelled",
            Self::Closed => "closed",
            Self::Failed => "failed",
            Self::Conflict => "conflict",
            Self::ProfileInvalid => "profile_invalid",
            Self::SubscriptionDownloadFailed => "subscription_download_failed",
            Self::SubscriptionHttpError => "subscription_http_error",
            Self::PasswordRequired => "password_required",
            Self::InvalidPassword => "invalid_password",
            Self::NodeStartFailed => "node_start_failed",
        }
    }
}

/// Structured error returned inside [`ResponseEnvelope`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiError {
    pub code: TransportErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub error_details: BTreeMap<String, Value>,
}

impl ApiError {
    /// Creates a transport-level error without an inner `ErrorCode`.
    pub fn transport(code: TransportErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            error_code: None,
            error_details: BTreeMap::new(),
        }
    }

    /// Creates a `command_rejected` error carrying a stable [`ErrorCode`].
    pub fn rejected(error_code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: TransportErrorCode::CommandRejected,
            message: message.into(),
            error_code: Some(error_code),
            error_details: BTreeMap::new(),
        }
    }
}

/// API v1 JSON response envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", bound(deserialize = "T: Deserialize<'de>"))]
pub struct ResponseEnvelope<T = Value> {
    pub api_version: u32,
    #[serde(default)]
    pub operation_id: String,
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub result: Option<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}

impl<T> ResponseEnvelope<T> {
    /// Constructs a successful API v1 response envelope.
    pub fn ok(operation_id: impl Into<String>, result: T) -> Self {
        Self {
            api_version: API_VERSION,
            operation_id: operation_id.into(),
            result: Some(result),
            error: None,
        }
    }

    /// Constructs an error API v1 response envelope.
    pub fn err(operation_id: impl Into<String>, error: ApiError) -> Self {
        Self {
            api_version: API_VERSION,
            operation_id: operation_id.into(),
            result: None,
            error: Some(error),
        }
    }
}

/// Lifecycle state of an asynchronous command receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptStatus {
    Accepted,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

impl ReceiptStatus {
    pub const ALL: [Self; 5] = [
        Self::Accepted,
        Self::Succeeded,
        Self::Failed,
        Self::Cancelled,
        Self::Interrupted,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Reference to a chunked transfer blob managed by `blob.*` queries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    pub token: String,
    pub size: u64,
}

/// Operation receipt returned for runtime and application commands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    #[serde(default, skip_serializing_if = "is_false")]
    pub permission_required: bool,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub status: ReceiptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub error_details: BTreeMap<String, Value>,
}

impl Receipt {
    /// Creates an accepted receipt for an operation.
    pub fn accepted(operation_id: impl Into<String>, method: impl Into<String>) -> Self {
        Self {
            permission_required: false,
            operation_id: operation_id.into(),
            fingerprint: None,
            method: Some(method.into()),
            status: ReceiptStatus::Accepted,
            generation: None,
            revision: None,
            profile_id: None,
            runtime_operation_id: None,
            blob: None,
            error: None,
            error_code: None,
            error_details: BTreeMap::new(),
        }
    }
}

/// Observed state of the runtime engine / transport plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeState {
    #[default]
    Stopped,
    Sleeping,
    Starting,
    Running,
    Unknown,
    Degraded,
}

/// Observation reported by engine, transport, and platform adapters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeObservation {
    pub state: RuntimeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Runtime state snapshot of a single external transport node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeSnapshot {
    pub node_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub state: RuntimeState,
    pub awake: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strategy_verified: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub selection_pending: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_reselect: bool,
}

/// Coordinator runtime snapshot embedded inside [`Snapshot`] and [`BackendEvent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    pub instance_id: String,
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    pub seq: u64,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub nodes: Vec<NodeSnapshot>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub nodes_generation: u64,
    pub generation: u64,
    pub applied_generation: u64,
    pub desired_running: bool,
    pub applied_running: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub suspended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_ssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_transport: Option<String>,
    pub observed: RuntimeObservation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_none_or_zero_i64")]
    pub started_at: Option<i64>,
}

/// Profile entry inside [`CatalogSnapshot`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogProfile {
    #[serde(default, skip_serializing_if = "is_false")]
    pub source_missing: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub metadata: serde_json::Map<String, Value>,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// Catalog portion of [`Snapshot`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub migrated: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub settings: serde_json::Map<String, Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub profiles: Vec<CatalogProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoring: Option<Value>,
}

/// Full backend snapshot returned by the `snapshot` query.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub api_version: u32,
    pub seq: u64,
    pub runtime: RuntimeSnapshot,
    pub catalog: CatalogSnapshot,
}

/// Capabilities payload returned by the `capabilities` query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub api_version: u32,
    pub storage_version: u32,
    pub platform: String,
    pub transports: Vec<String>,
}

impl Capabilities {
    /// Builds the standard API v1 capabilities payload for the given platform.
    pub fn for_platform(platform: impl Into<String>) -> Self {
        Self {
            api_version: API_VERSION,
            storage_version: STORAGE_VERSION,
            platform: platform.into(),
            transports: BUILTIN_TRANSPORTS.into_iter().map(str::to_owned).collect(),
        }
    }
}

/// Profile source record returned by `profile.get`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileGetResponse {
    pub metadata: serde_json::Map<String, Value>,
    pub source: String,
    pub revision: u64,
    pub digest: String,
}

/// Resource format reported by `provider.inspect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderFormat {
    Text,
    Mrs,
    Binary,
}

/// Provider metadata returned by `provider.inspect`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInspectResponse {
    pub format: ProviderFormat,
    pub size: u64,
    pub editable: bool,
}

/// LAN link import session returned by `linkSession.start` and `linkSession.get`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkSession {
    pub session_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub expires_at: String,
}

/// IP quality lookup response returned by `ipQuality.get`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpQualityResponse {
    pub quality: serde_json::Map<String, Value>,
    pub checked_at: String,
}

/// Read-only notification/tile/widget projection returned by `presentation`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Presentation {
    pub requires_vpn: bool,
    pub has_active_profile: bool,
    pub mode: String,
    pub global_mode_enabled: bool,
    pub notification_title: String,
    pub applied_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pure_black: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeSnapshot>,
}

/// Engine command payload submitted via `engine.command`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineCommand {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// OS platform observation kind delivered from the host into the coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlatformEventKind {
    Network,
    Screen,
    Service,
    Revoked,
}

impl PlatformEventKind {
    pub const ALL: [Self; 4] = [Self::Network, Self::Screen, Self::Service, Self::Revoked];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Screen => "screen",
            Self::Service => "service",
            Self::Revoked => "revoked",
        }
    }
}

/// OS platform event forwarded into the backend coordinator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformEvent {
    pub seq: u64,
    pub kind: PlatformEventKind,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub dns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "is_none_or_zero_i64")]
    pub network_handle: Option<i64>,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub validated: bool,
    #[serde(default)]
    pub screen_on: bool,
    #[serde(default)]
    pub dozing: bool,
}

/// Classification of events emitted by the backend event stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendEventKind {
    StateChanged,
    ResyncRequired,
}

impl BackendEventKind {
    pub const ALL: [Self; 2] = [Self::StateChanged, Self::ResyncRequired];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StateChanged => "state_changed",
            Self::ResyncRequired => "resync_required",
        }
    }
}

/// Backend event frame published to subscribers (`service.Event` in Go API v1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendEvent {
    pub api_version: u32,
    pub seq: u64,
    pub runtime: RuntimeSnapshot,
    pub catalog_revision: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resync_required: bool,
}

impl BackendEvent {
    /// Returns the logical kind of this event frame.
    pub const fn kind(&self) -> BackendEventKind {
        if self.resync_required {
            BackendEventKind::ResyncRequired
        } else {
            BackendEventKind::StateChanged
        }
    }
}
