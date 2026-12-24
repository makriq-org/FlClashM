//! Language-independent Golden Contract Suite loader, schema validator, and
//! differential parity runner for FlClashM (`spec/golden/`).
//!
//! This crate is 100% cross-platform and contains no Android dependencies. It
//! loads all fixtures across `api_v1`, `compile`, `service`, and `coordinator`,
//! validates their schema and completeness, executes active Wave 1 parity checks
//! against `flclashm-api`, `flclashm-compiler`, `flclashm-service`, and
//! `flclashm-coordinator`, and exposes typed runners for Wave 2 crates.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use flclashm_api::{
    API_VERSION, ApiMethod, ApplicationCommandMethod, BUILTIN_TRANSPORTS, BackendEvent,
    BackendEventKind, Capabilities, CatalogSnapshot, EngineCommand, ErrorCode, IpQualityResponse,
    LinkSession, MAX_OPERATION_ID_BYTES, MAX_REQUEST_BYTES, PLAN_VERSION, PlatformEvent,
    PlatformEventKind, Presentation, ProfileGetResponse, ProviderInspectResponse, QueryMethod,
    Receipt, ReceiptStatus, ResponseEnvelope, RuntimeCommandMethod, RuntimeState, STORAGE_VERSION,
    Snapshot, TransportErrorCode,
};
use flclashm_compiler::{
    CompileCapabilities, CompileInput, DefaultProfileCompiler, ProfileCompiler, RawProfile,
    RuntimePlan, SecurityPolicy, TransportKind,
};
use flclashm_coordinator::{
    CoordinatorDeps, CoordinatorError, NoopTransportSupervisor, RuntimeCommand, RuntimeCoordinator,
};
use flclashm_engine::test_support::MockEngineAdapter;
use flclashm_platform::test_support::MockPlatformHost;
use flclashm_service::{
    ApplicationJournal, BackendService, BackendStore, CatalogDocument, InMemoryStore,
    RuntimeDocument,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use thiserror::Error;

/// Expected schema version for all files in `spec/golden/`.
pub const GOLDEN_SCHEMA_VERSION: u32 = 1;

/// Errors returned while discovering, validating, or running golden fixtures.
#[derive(Debug, Error)]
pub enum GoldenError {
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON parse error in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("schema validation failed in {fixture}: {message}")]
    Schema { fixture: String, message: String },

    #[error("contract assertion failed in {fixture}: {message}")]
    Assertion { fixture: String, message: String },
}

fn schema_err(fixture: impl Into<String>, message: impl Into<String>) -> GoldenError {
    GoldenError::Schema {
        fixture: fixture.into(),
        message: message.into(),
    }
}

fn assert_err(fixture: impl Into<String>, message: impl Into<String>) -> GoldenError {
    GoldenError::Assertion {
        fixture: fixture.into(),
        message: message.into(),
    }
}

// ============================================================================
// API v1 fixture models
// ============================================================================

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiMethodsCatalog {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub api_version: u32,
    pub storage_version: u32,
    pub plan_version: u32,
    pub max_request_bytes: usize,
    pub max_operation_id_bytes: usize,
    pub builtin_transports: Vec<String>,
    pub queries: Vec<String>,
    pub runtime_commands: Vec<String>,
    pub application_commands: Vec<String>,
    pub transport_error_codes: Vec<String>,
    pub error_codes: Vec<String>,
    pub receipt_statuses: Vec<String>,
    pub platform_event_kinds: Vec<String>,
    pub backend_event_kinds: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiEnvelopesFile {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub cases: Vec<ApiEnvelopeCase>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiEnvelopeCase {
    pub name: String,
    #[serde(default)]
    pub raw: String,
    #[serde(default)]
    pub oversized_bytes: usize,
    #[serde(default)]
    pub close_before: bool,
    pub expect: ApiEnvelopeExpect,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiEnvelopeExpect {
    pub api_version: u32,
    pub operation_id: String,
    pub error_code: TransportErrorCode,
    #[serde(default)]
    pub inner_error_code: Option<ErrorCode>,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiPayloadsRoundtrip {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub capabilities: Value,
    pub snapshot: Value,
    pub presentation: Value,
    pub receipts: BTreeMap<String, Value>,
    pub backend_events: BTreeMap<String, Value>,
    pub platform_events: Vec<Value>,
    pub go_null_compat: GoNullCompatPayloads,
    pub profile_get: Value,
    pub provider_inspect: Vec<Value>,
    pub link_session: Value,
    pub ip_quality: Value,
    pub engine_command: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoNullCompatPayloads {
    pub catalog_with_nulls: Value,
    pub platform_event_with_null_dns_and_zero_handle: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiLifecycleFile {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub steps: Vec<ApiLifecycleStep>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiLifecycleStep {
    pub name: String,
    pub request: Value,
    #[serde(default)]
    pub expect_ok: Option<OkCheck>,
    #[serde(default)]
    pub expect_error: Option<ErrorCheck>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OkCheck {
    #[serde(default)]
    pub exact: Option<Value>,
    #[serde(default)]
    pub required_keys: Vec<String>,
    #[serde(default)]
    pub field_equals: BTreeMap<String, Value>,
    #[serde(default)]
    pub path_equals: BTreeMap<String, Value>,
    #[serde(default)]
    pub status_one_of: Vec<String>,
    #[serde(default)]
    pub error_contains: Option<String>,
    #[serde(default)]
    pub is_object: bool,
    #[serde(default)]
    pub collection_count: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ErrorCheck {
    pub code: TransportErrorCode,
    #[serde(default)]
    pub error_code: Option<ErrorCode>,
    #[serde(default)]
    pub message_contains: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ApiV1Suite {
    pub catalog: ApiMethodsCatalog,
    pub envelopes: ApiEnvelopesFile,
    pub payloads: ApiPayloadsRoundtrip,
    pub lifecycle: ApiLifecycleFile,
}

// ============================================================================
// Compile fixture models
// ============================================================================

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileFixtureFile {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub cases: Vec<CompileCase>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileCase {
    pub name: String,
    pub capabilities: CompileCapabilitiesSpec,
    pub generation: u64,
    pub input: CompileInputSpec,
    pub expect: CompileExpect,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileCapabilitiesSpec {
    pub platform: String,
    #[serde(default)]
    pub home_dir: String,
    #[serde(default)]
    pub profiles_dir: String,
    #[serde(default)]
    pub self_packages: Vec<String>,
    #[serde(default)]
    pub installed_packages: Vec<String>,
    #[serde(default)]
    pub port_offset: i32,
    #[serde(default)]
    pub service_key_hex: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileInputSpec {
    pub version: u32,
    #[serde(default)]
    pub catalog_revision: u64,
    #[serde(default)]
    pub profile: Option<RawProfileSpec>,
    #[serde(default)]
    pub profiles: BTreeMap<String, RawProfile>,
    #[serde(default)]
    pub settings: Map<String, Value>,
    #[serde(default)]
    pub authoring: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RawProfileSpec {
    #[serde(default)]
    pub source_missing: bool,
    pub id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub text_file: Option<String>,
    #[serde(default)]
    pub metadata: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileExpect {
    #[serde(default)]
    pub ok: Option<CompileExpectOk>,
    #[serde(default)]
    pub error: Option<CompileExpectError>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileExpectError {
    pub error_code: ErrorCode,
    #[serde(default)]
    pub message_contains: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompileExpectOk {
    pub plan_version: u32,
    pub generation: u64,
    pub security_version: u32,
    pub profile_id: String,
    #[serde(default)]
    pub test_url: Option<String>,
    #[serde(default)]
    pub close_connections_on_select: Option<bool>,
    #[serde(default)]
    pub diagnostics: Option<Vec<String>>,
    #[serde(default)]
    pub selected_map: Option<Map<String, Value>>,
    #[serde(default)]
    pub exclude_ssids: Option<Vec<String>>,
    #[serde(default)]
    pub suspend_rules: Option<Vec<Value>>,
    #[serde(default)]
    pub config_checks: Vec<PathCheck>,
    #[serde(default)]
    pub patch_checks: Vec<PathCheck>,
    #[serde(default)]
    pub core_state_checks: Vec<PathCheck>,
    #[serde(default)]
    pub proxy_checks: Vec<NamedEntryCheck>,
    #[serde(default)]
    pub group_checks: Vec<NamedEntryCheck>,
    #[serde(default)]
    pub node_checks: Vec<NodeCheck>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PathCheck {
    pub path: Vec<String>,
    #[serde(default)]
    pub equals: Option<Value>,
    #[serde(default)]
    pub contains: Option<Value>,
    #[serde(default)]
    pub absent: bool,
    #[serde(default)]
    pub key_order: Vec<String>,
    #[serde(default)]
    pub len: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamedEntryCheck {
    pub name: String,
    #[serde(default)]
    pub field_equals: BTreeMap<String, Value>,
    #[serde(default)]
    pub absent_fields: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeCheck {
    #[serde(rename = "type")]
    pub kind: TransportKind,
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub port_range: Vec<u16>,
    pub udp: bool,
    pub always_on: bool,
    #[serde(default)]
    pub require_auth_metadata: bool,
    #[serde(default)]
    pub metadata_equals: BTreeMap<String, String>,
    #[serde(default)]
    pub file_checks: Vec<FileCheck>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileCheck {
    pub suffix: String,
    #[serde(default)]
    pub contains: Vec<String>,
    #[serde(default)]
    pub not_contains: Vec<String>,
}

// ============================================================================
// Service fixture models
// ============================================================================

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceFixture {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub seed: Option<ServiceSeed>,
    pub steps: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceSeed {
    #[serde(default)]
    pub now_rfc3339: Option<String>,
    #[serde(default)]
    pub profiles_json: Option<Value>,
    #[serde(default)]
    pub sources: BTreeMap<String, String>,
    #[serde(default)]
    pub application_v1_json: Option<Value>,
    #[serde(default)]
    pub backend_v1_json: Option<Value>,
    #[serde(default)]
    pub legacy_settings: Option<Value>,
    #[serde(default)]
    pub legacy_sources: BTreeMap<String, String>,
    #[serde(default)]
    pub http_stub: Option<Value>,
}

// ============================================================================
// Coordinator fixture models
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorFixtureKind {
    StateMachine,
    RollbackMatrix,
    NodeDemand,
    PlatformEvents,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RollbackExpectAfterFailure {
    pub observed_state: RuntimeState,
    pub applied_payload: Value,
    pub keep_old_generation: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RollbackExpectAfterReopenRecover {
    pub applied_input: Value,
    pub pending_cleared: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CoordinatorFixture {
    pub schema_version: u32,
    pub id: String,
    pub description: String,
    pub kind: CoordinatorFixtureKind,
    #[serde(default)]
    pub steps: Vec<Value>,
    #[serde(default)]
    pub initial_input: Option<Value>,
    #[serde(default)]
    pub failing_input: Option<Value>,
    #[serde(default)]
    pub failure_steps: Vec<String>,
    #[serde(default)]
    pub expect_after_failure: Option<RollbackExpectAfterFailure>,
    #[serde(default)]
    pub expect_after_reopen_recover: Option<RollbackExpectAfterReopenRecover>,
    #[serde(default)]
    pub vectors: Vec<NodeDemandVector>,
    #[serde(default)]
    pub network_scenario: Vec<Value>,
    #[serde(default)]
    pub service_and_revocation_scenario: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeDemandVector {
    pub name: String,
    pub graph: Value,
    #[serde(default)]
    pub selected_map: BTreeMap<String, String>,
    pub heavy: BTreeMap<String, Value>,
    pub fallback_auto: bool,
    pub expect_demand: BTreeMap<String, Value>,
}

// ============================================================================
// Suite container & discovery
// ============================================================================

/// Complete parsed Golden Contract Suite loaded from `spec/golden/`.
#[derive(Clone, Debug)]
pub struct GoldenSuite {
    pub root: PathBuf,
    pub api_v1: ApiV1Suite,
    pub compile: Vec<CompileFixtureFile>,
    pub service: Vec<ServiceFixture>,
    pub coordinator: Vec<CoordinatorFixture>,
}

impl GoldenSuite {
    /// Discovers `spec/golden/` relative to the Cargo workspace.
    pub fn from_workspace() -> Result<Self, GoldenError> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../spec/golden");
        Self::discover(&root)
    }

    /// Loads and validates every fixture under `golden_root`.
    pub fn discover(golden_root: &Path) -> Result<Self, GoldenError> {
        let api_dir = golden_root.join("api_v1");
        let catalog: ApiMethodsCatalog = read_json(&api_dir.join("methods_catalog.json"))?;
        let envelopes: ApiEnvelopesFile = read_json(&api_dir.join("envelopes_and_errors.json"))?;
        let payloads: ApiPayloadsRoundtrip = read_json(&api_dir.join("payloads_roundtrip.json"))?;
        let lifecycle: ApiLifecycleFile =
            read_json(&api_dir.join("receipt_lifecycle_and_conflicts.json"))?;

        let compile_dir = golden_root.join("compile");
        let compile: Vec<CompileFixtureFile> = read_json_dir(&compile_dir)?;

        let service_dir = golden_root.join("service");
        let service: Vec<ServiceFixture> = read_json_dir(&service_dir)?;

        let coord_dir = golden_root.join("coordinator");
        let coordinator: Vec<CoordinatorFixture> = read_json_dir(&coord_dir)?;

        let suite = Self {
            root: golden_root.to_path_buf(),
            api_v1: ApiV1Suite {
                catalog,
                envelopes,
                payloads,
                lifecycle,
            },
            compile,
            service,
            coordinator,
        };
        suite.validate_schema()?;
        Ok(suite)
    }

    /// Validates schema versions, unique fixture IDs, referenced YAML files,
    /// and coverage invariants across all 4 categories.
    pub fn validate_schema(&self) -> Result<(), GoldenError> {
        let mut seen_ids = BTreeSet::new();
        let mut register_id = |id: &str, version: u32| -> Result<(), GoldenError> {
            if version != GOLDEN_SCHEMA_VERSION {
                return Err(schema_err(
                    id,
                    format!("unsupported schemaVersion {version}"),
                ));
            }
            if id.is_empty() || !seen_ids.insert(id.to_owned()) {
                return Err(schema_err(id, "empty or duplicate fixture id"));
            }
            Ok(())
        };

        register_id(&self.api_v1.catalog.id, self.api_v1.catalog.schema_version)?;
        register_id(
            &self.api_v1.envelopes.id,
            self.api_v1.envelopes.schema_version,
        )?;
        register_id(
            &self.api_v1.payloads.id,
            self.api_v1.payloads.schema_version,
        )?;
        register_id(
            &self.api_v1.lifecycle.id,
            self.api_v1.lifecycle.schema_version,
        )?;

        let compile_dir = self.root.join("compile");
        let mut covered_transports = BTreeSet::new();
        let mut total_compile_cases = 0usize;
        for file in &self.compile {
            register_id(&file.id, file.schema_version)?;
            if file.cases.is_empty() {
                return Err(schema_err(&file.id, "compile fixture has no cases"));
            }
            let mut case_names = BTreeSet::new();
            for tc in &file.cases {
                total_compile_cases += 1;
                if !case_names.insert(tc.name.as_str()) {
                    return Err(schema_err(
                        &file.id,
                        format!("duplicate case name `{}`", tc.name),
                    ));
                }
                if tc.expect.ok.is_some() == tc.expect.error.is_some() {
                    return Err(schema_err(
                        &file.id,
                        format!(
                            "case `{}` must specify exactly one of expect.ok or expect.error",
                            tc.name
                        ),
                    ));
                }
                if let Some(profile) = &tc.input.profile
                    && let Some(text_file) = &profile.text_file
                {
                    let resolved = compile_dir.join(text_file);
                    let content =
                        fs::read_to_string(&resolved).map_err(|source| GoldenError::Io {
                            path: resolved.clone(),
                            source,
                        })?;
                    if content.trim().is_empty() {
                        return Err(schema_err(
                            &file.id,
                            format!("textFile `{text_file}` is empty"),
                        ));
                    }
                }
                if !tc.capabilities.service_key_hex.is_empty() {
                    let bytes = hex::decode(&tc.capabilities.service_key_hex).map_err(|err| {
                        schema_err(&file.id, format!("invalid serviceKeyHex: {err}"))
                    })?;
                    if bytes.len() != 32 {
                        return Err(schema_err(
                            &file.id,
                            "serviceKeyHex must decode to 32 bytes",
                        ));
                    }
                }
                if let Some(ok) = &tc.expect.ok {
                    for check in ok
                        .config_checks
                        .iter()
                        .chain(&ok.patch_checks)
                        .chain(&ok.core_state_checks)
                    {
                        if check.path.is_empty() {
                            return Err(schema_err(
                                &file.id,
                                format!("case `{}` has PathCheck with empty path", tc.name),
                            ));
                        }
                        if !check.absent
                            && check.equals.is_none()
                            && check.contains.is_none()
                            && check.len.is_none()
                            && check.key_order.is_empty()
                        {
                            return Err(schema_err(
                                &file.id,
                                format!(
                                    "case `{}` has PathCheck at `{}` with no assertion",
                                    tc.name,
                                    check.path.join(".")
                                ),
                            ));
                        }
                    }
                    for node in &ok.node_checks {
                        if !node.port_range.is_empty()
                            && (node.port_range.len() != 2
                                || node.port_range[0] > node.port_range[1])
                        {
                            return Err(schema_err(
                                &file.id,
                                format!(
                                    "node `{}` has invalid portRange {:?}",
                                    node.name, node.port_range
                                ),
                            ));
                        }
                        covered_transports.insert(node.kind.as_str());
                    }
                }
            }
        }
        for kind in TransportKind::ALL {
            if !covered_transports.contains(kind.as_str()) {
                return Err(schema_err(
                    "compile",
                    format!(
                        "missing golden compile coverage for transport `{}`",
                        kind.as_str()
                    ),
                ));
            }
        }
        if total_compile_cases < 25 {
            return Err(schema_err(
                "compile",
                format!("expected at least 25 compile cases, found {total_compile_cases}"),
            ));
        }

        if self.service.len() < 7 {
            return Err(schema_err(
                "service",
                format!(
                    "expected at least 7 service fixtures, found {}",
                    self.service.len()
                ),
            ));
        }
        for fixture in &self.service {
            register_id(&fixture.id, fixture.schema_version)?;
            if fixture.steps.is_empty() {
                return Err(schema_err(&fixture.id, "service fixture has no steps"));
            }
        }

        let mut coord_kinds = BTreeSet::new();
        for fixture in &self.coordinator {
            register_id(&fixture.id, fixture.schema_version)?;
            match fixture.kind {
                CoordinatorFixtureKind::StateMachine => {
                    if fixture.steps.is_empty() {
                        return Err(schema_err(
                            &fixture.id,
                            "state_machine fixture has no steps",
                        ));
                    }
                }
                CoordinatorFixtureKind::NodeDemand => {
                    if fixture.vectors.is_empty() {
                        return Err(schema_err(
                            &fixture.id,
                            "node_demand fixture has no vectors",
                        ));
                    }
                }
                CoordinatorFixtureKind::PlatformEvents => {
                    if fixture.network_scenario.is_empty()
                        && fixture.service_and_revocation_scenario.is_empty()
                    {
                        return Err(schema_err(
                            &fixture.id,
                            "platform_events fixture has no scenario steps",
                        ));
                    }
                }
                CoordinatorFixtureKind::RollbackMatrix => {
                    if fixture.initial_input.is_none() {
                        return Err(schema_err(
                            &fixture.id,
                            "rollback_matrix fixture missing initialInput",
                        ));
                    }
                    if fixture.failing_input.is_none() {
                        return Err(schema_err(
                            &fixture.id,
                            "rollback_matrix fixture missing failingInput",
                        ));
                    }
                    if fixture.failure_steps.is_empty() {
                        return Err(schema_err(
                            &fixture.id,
                            "rollback_matrix fixture has empty failureSteps",
                        ));
                    }
                    if fixture.expect_after_failure.is_none() {
                        return Err(schema_err(
                            &fixture.id,
                            "rollback_matrix fixture missing expectAfterFailure",
                        ));
                    }
                    if fixture.expect_after_reopen_recover.is_none() {
                        return Err(schema_err(
                            &fixture.id,
                            "rollback_matrix fixture missing expectAfterReopenRecover",
                        ));
                    }
                }
            }
            coord_kinds.insert(fixture.kind);
        }
        for required in [
            CoordinatorFixtureKind::StateMachine,
            CoordinatorFixtureKind::RollbackMatrix,
            CoordinatorFixtureKind::NodeDemand,
            CoordinatorFixtureKind::PlatformEvents,
        ] {
            if !coord_kinds.contains(&required) {
                return Err(schema_err(
                    "coordinator",
                    format!("missing coordinator fixture kind {required:?}"),
                ));
            }
        }

        Ok(())
    }

    /// Resolves a `RawProfileSpec` into a concrete [`RawProfile`] (loading `textFile` if present).
    pub fn resolve_profile(&self, spec: &RawProfileSpec) -> Result<RawProfile, GoldenError> {
        let text = if let Some(text_file) = &spec.text_file {
            let path = self.root.join("compile").join(text_file);
            fs::read_to_string(&path).map_err(|source| GoldenError::Io { path, source })?
        } else {
            spec.text.clone()
        };
        Ok(RawProfile {
            id: spec.id.clone(),
            revision: spec.revision,
            text,
            metadata: spec.metadata.clone(),
            source_missing: spec.source_missing,
        })
    }

    /// Verifies `spec/golden/api_v1/methods_catalog.json` against `flclashm-api`.
    pub fn verify_api_v1_catalog(&self) -> Result<(), GoldenError> {
        let cat = &self.api_v1.catalog;
        if cat.api_version != API_VERSION
            || cat.storage_version != STORAGE_VERSION
            || cat.plan_version != PLAN_VERSION
            || cat.max_request_bytes != MAX_REQUEST_BYTES
            || cat.max_operation_id_bytes != MAX_OPERATION_ID_BYTES
        {
            return Err(assert_err(&cat.id, "API/storage/plan constants mismatch"));
        }

        let rust_transports: Vec<String> =
            BUILTIN_TRANSPORTS.iter().map(|s| (*s).to_owned()).collect();
        if cat.builtin_transports != rust_transports {
            return Err(assert_err(&cat.id, "builtinTransports mismatch"));
        }

        let rust_queries: Vec<&str> = QueryMethod::ALL.iter().map(|m| m.as_str()).collect();
        if cat.queries.len() != 25
            || cat.queries.iter().map(String::as_str).collect::<Vec<_>>() != rust_queries
        {
            return Err(assert_err(&cat.id, "queries list mismatch"));
        }

        let rust_rt: Vec<&str> = RuntimeCommandMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .collect();
        if cat.runtime_commands.len() != 6
            || cat
                .runtime_commands
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                != rust_rt
        {
            return Err(assert_err(&cat.id, "runtimeCommands list mismatch"));
        }

        let rust_app: Vec<&str> = ApplicationCommandMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .collect();
        if cat.application_commands.len() != 32
            || cat
                .application_commands
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                != rust_app
        {
            return Err(assert_err(&cat.id, "applicationCommands list mismatch"));
        }

        let rust_transport_errors: Vec<&str> =
            TransportErrorCode::ALL.iter().map(|c| c.as_str()).collect();
        if cat
            .transport_error_codes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != rust_transport_errors
        {
            return Err(assert_err(&cat.id, "transportErrorCodes mismatch"));
        }

        let rust_error_codes: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
        if cat
            .error_codes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != rust_error_codes
        {
            return Err(assert_err(&cat.id, "errorCodes mismatch"));
        }

        let rust_receipt_statuses: Vec<&str> =
            ReceiptStatus::ALL.iter().map(|s| s.as_str()).collect();
        if cat
            .receipt_statuses
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != rust_receipt_statuses
        {
            return Err(assert_err(&cat.id, "receiptStatuses mismatch"));
        }

        let rust_platform_events: Vec<&str> =
            PlatformEventKind::ALL.iter().map(|k| k.as_str()).collect();
        if cat
            .platform_event_kinds
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != rust_platform_events
        {
            return Err(assert_err(&cat.id, "platformEventKinds mismatch"));
        }

        let rust_backend_events: Vec<&str> =
            BackendEventKind::ALL.iter().map(|k| k.as_str()).collect();
        if cat
            .backend_event_kinds
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != rust_backend_events
        {
            return Err(assert_err(&cat.id, "backendEventKinds mismatch"));
        }

        let mut seen = BTreeSet::new();
        for name in cat
            .queries
            .iter()
            .chain(&cat.runtime_commands)
            .chain(&cat.application_commands)
        {
            if !seen.insert(name.as_str()) {
                return Err(assert_err(&cat.id, format!("duplicate method `{name}`")));
            }
            let parsed =
                ApiMethod::from_str(name).map_err(|err| assert_err(&cat.id, err.to_string()))?;
            if parsed.as_str() != name {
                return Err(assert_err(
                    &cat.id,
                    format!("round-trip mismatch for `{name}`"),
                ));
            }
        }
        Ok(())
    }

    /// Verifies lossless serde round-trip of all payloads in `payloads_roundtrip.json`.
    pub fn verify_api_v1_payloads(&self) -> Result<(), GoldenError> {
        let p = &self.api_v1.payloads;
        assert_roundtrip::<Capabilities>(&p.id, "capabilities", &p.capabilities)?;
        assert_roundtrip::<Snapshot>(&p.id, "snapshot", &p.snapshot)?;
        assert_roundtrip::<Presentation>(&p.id, "presentation", &p.presentation)?;
        assert_roundtrip::<ProfileGetResponse>(&p.id, "profileGet", &p.profile_get)?;
        assert_roundtrip::<LinkSession>(&p.id, "linkSession", &p.link_session)?;
        assert_roundtrip::<IpQualityResponse>(&p.id, "ipQuality", &p.ip_quality)?;
        assert_roundtrip::<EngineCommand>(&p.id, "engineCommand", &p.engine_command)?;

        for (name, val) in &p.receipts {
            assert_roundtrip::<Receipt>(&p.id, &format!("receipts.{name}"), val)?;
        }
        if p.receipts.len() != 5 {
            return Err(assert_err(&p.id, "expected all 5 receipt statuses"));
        }

        for (name, val) in &p.backend_events {
            let decoded: BackendEvent =
                assert_roundtrip(&p.id, &format!("backendEvents.{name}"), val)?;
            let expected_kind = if name == "resyncRequired" {
                BackendEventKind::ResyncRequired
            } else {
                BackendEventKind::StateChanged
            };
            if decoded.kind() != expected_kind {
                return Err(assert_err(
                    &p.id,
                    format!("backendEvents.{name} kind mismatch"),
                ));
            }
        }

        for (idx, val) in p.platform_events.iter().enumerate() {
            assert_roundtrip::<PlatformEvent>(&p.id, &format!("platformEvents[{idx}]"), val)?;
        }
        for (idx, val) in p.provider_inspect.iter().enumerate() {
            assert_roundtrip::<ProviderInspectResponse>(
                &p.id,
                &format!("providerInspect[{idx}]"),
                val,
            )?;
        }

        // Go null-collection & zero omitempty compatibility.
        let catalog: CatalogSnapshot =
            serde_json::from_value(p.go_null_compat.catalog_with_nulls.clone())
                .map_err(|err| assert_err(&p.id, format!("catalogWithNulls: {err}")))?;
        if catalog.revision != 3 || !catalog.settings.is_empty() || !catalog.profiles.is_empty() {
            return Err(assert_err(&p.id, "catalogWithNulls decoded unexpectedly"));
        }

        let pe: PlatformEvent = serde_json::from_value(
            p.go_null_compat
                .platform_event_with_null_dns_and_zero_handle
                .clone(),
        )
        .map_err(|err| assert_err(&p.id, format!("platformEventWithNullDns: {err}")))?;
        let reencoded = serde_json::to_value(&pe)
            .map_err(|err| assert_err(&p.id, format!("reencode platformEvent: {err}")))?;
        if !pe.dns.is_empty() || reencoded.get("networkHandle").is_some() {
            return Err(assert_err(
                &p.id,
                "zero networkHandle must omit on re-serialization",
            ));
        }

        Ok(())
    }

    /// Executes `methods_catalog`, `envelopes_and_errors`, and
    /// `receipt_lifecycle_and_conflicts` directly against `flclashm-service::BackendService`.
    pub fn verify_api_v1_dispatcher(&self) -> Result<(), GoldenError> {
        // 1. All 63 methods recognized by BackendService::handle_raw.
        let service = open_fresh_rust_service();
        for (idx, method) in self
            .api_v1
            .catalog
            .queries
            .iter()
            .chain(&self.api_v1.catalog.runtime_commands)
            .chain(&self.api_v1.catalog.application_commands)
            .enumerate()
        {
            let payload = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": format!("rust-method-{idx}-{method}"),
                "method": method,
                "params": {}
            }))
            .expect("serialize request");
            let raw = service.handle_raw(&payload);
            let resp: ResponseEnvelope<Value> = serde_json::from_slice(&raw)
                .map_err(|err| assert_err(&self.api_v1.catalog.id, err.to_string()))?;
            if let Some(err) = resp.error
                && (err.message == "unsupported application command"
                    || err.message == "unsupported runtime command")
            {
                return Err(assert_err(
                    &self.api_v1.catalog.id,
                    format!("method `{method}` rejected as unsupported: {}", err.message),
                ));
            }
        }

        // 2. All negative envelope & transport validation cases.
        for tc in &self.api_v1.envelopes.cases {
            let svc = open_fresh_rust_service();
            if tc.close_before {
                svc.close();
            }
            let raw_req = if tc.oversized_bytes > 0 {
                vec![b'a'; tc.oversized_bytes]
            } else {
                tc.raw.as_bytes().to_vec()
            };
            let raw_resp = svc.handle_raw(&raw_req);
            let resp: ResponseEnvelope<Value> = serde_json::from_slice(&raw_resp)
                .map_err(|err| assert_err(&tc.name, err.to_string()))?;
            if resp.api_version != tc.expect.api_version {
                return Err(assert_err(&tc.name, "apiVersion mismatch"));
            }
            if resp.operation_id != tc.expect.operation_id {
                return Err(assert_err(
                    &tc.name,
                    format!(
                        "operationId = {:?}, want {:?}",
                        resp.operation_id, tc.expect.operation_id
                    ),
                ));
            }
            let err = resp
                .error
                .ok_or_else(|| assert_err(&tc.name, "expected error response"))?;
            if err.code != tc.expect.error_code
                || err.error_code != tc.expect.inner_error_code
                || err.message != tc.expect.message
            {
                return Err(assert_err(
                    &tc.name,
                    format!(
                        "got ({:?}, {:?}, {:?}), want ({:?}, {:?}, {:?})",
                        err.code,
                        err.error_code,
                        err.message,
                        tc.expect.error_code,
                        tc.expect.inner_error_code,
                        tc.expect.message
                    ),
                ));
            }
        }

        // 3. Receipt lifecycle & operationId conflict sequence.
        let svc = open_fresh_rust_service();
        for step in &self.api_v1.lifecycle.steps {
            let raw_req = serde_json::to_vec(&step.request)
                .map_err(|err| assert_err(&step.name, err.to_string()))?;
            let raw_resp = svc.handle_raw(&raw_req);
            let resp: ResponseEnvelope<Value> = serde_json::from_slice(&raw_resp)
                .map_err(|err| assert_err(&step.name, err.to_string()))?;
            verify_response_envelope(
                &step.name,
                &resp,
                step.expect_ok.as_ref(),
                step.expect_error.as_ref(),
            )?;
        }

        Ok(())
    }

    /// Executes `service/storage_v1_reopen_interrupted_receipts.json` against `flclashm-service`.
    pub fn verify_storage_v1_hydration(&self) -> Result<(), GoldenError> {
        let fixture = self
            .service
            .iter()
            .find(|f| f.id == "service_storage_v1_reopen_interrupted_receipts")
            .ok_or_else(|| {
                assert_err(
                    "service",
                    "missing service_storage_v1_reopen_interrupted_receipts fixture",
                )
            })?;
        let seed = fixture
            .seed
            .as_ref()
            .ok_or_else(|| assert_err(&fixture.id, "missing seed"))?;

        let catalog: CatalogDocument = serde_json::from_value(
            seed.profiles_json
                .clone()
                .ok_or_else(|| assert_err(&fixture.id, "missing profilesJson"))?,
        )
        .map_err(|err| assert_err(&fixture.id, err.to_string()))?;
        let journal: ApplicationJournal = serde_json::from_value(
            seed.application_v1_json
                .clone()
                .ok_or_else(|| assert_err(&fixture.id, "missing applicationV1Json"))?,
        )
        .map_err(|err| assert_err(&fixture.id, err.to_string()))?;
        let runtime_doc: RuntimeDocument = serde_json::from_value(
            seed.backend_v1_json
                .clone()
                .ok_or_else(|| assert_err(&fixture.id, "missing backendV1Json"))?,
        )
        .map_err(|err| assert_err(&fixture.id, err.to_string()))?;

        let store = Arc::new(InMemoryStore::new());
        store
            .save_catalog(&catalog)
            .map_err(|err| assert_err(&fixture.id, err.to_string()))?;
        store
            .save_journal(&journal)
            .map_err(|err| assert_err(&fixture.id, err.to_string()))?;
        store
            .save_runtime(&runtime_doc)
            .map_err(|err| assert_err(&fixture.id, err.to_string()))?;

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-golden-storage"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let svc = BackendService::open("inst-golden-storage", host, compiler, store)
            .map_err(|err| assert_err(&fixture.id, err.to_string()))?;

        let snap = svc
            .snapshot()
            .map_err(|err| assert_err(&fixture.id, err.to_string()))?;
        if snap.catalog.revision != 3
            || snap.runtime.applied_generation != 2
            || !snap.runtime.applied_running
            || !snap.runtime.desired_running
        {
            return Err(assert_err(&fixture.id, "hydrated snapshot mismatch"));
        }

        for target_id in ["app-inflight-1", "rt-pending-1", "rt-accepted-1"] {
            let req = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": format!("get-{target_id}"),
                "method": "operation.get",
                "params": { "operationId": target_id }
            }))
            .expect("serialize request");
            let raw = svc.handle_raw(&req);
            let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&raw)
                .map_err(|err| assert_err(&fixture.id, err.to_string()))?;
            let receipt = resp
                .result
                .ok_or_else(|| assert_err(&fixture.id, format!("missing receipt {target_id}")))?;
            if receipt.status != ReceiptStatus::Interrupted {
                return Err(assert_err(
                    &fixture.id,
                    format!(
                        "receipt `{target_id}` status = {:?}, want Interrupted",
                        receipt.status
                    ),
                ));
            }
        }

        Ok(())
    }

    /// Verifies Wave 1 `flclashm-compiler` invariants (`SecurityPolicy`,
    /// `RuntimePlan::seal`/`restore`, version & missing-source rejections)
    /// driven directly from `spec/golden/compile/` fixtures.
    pub fn verify_compiler_wave1_invariants(&self) -> Result<(), GoldenError> {
        let compiler = DefaultProfileCompiler::new(SecurityPolicy);

        // Verify negative version & missing-source cases from golden compile suite.
        let errors_file = self
            .compile
            .iter()
            .find(|f| f.id == "compile_errors_and_validation")
            .ok_or_else(|| assert_err("compile", "missing compile_errors_and_validation"))?;
        for case_name in [
            "unsupported_input_version",
            "missing_profile_source_non_custom",
        ] {
            let tc = errors_file
                .cases
                .iter()
                .find(|c| c.name == case_name)
                .ok_or_else(|| assert_err("compile", format!("missing case {case_name}")))?;
            let input = self.build_compile_input(tc)?;
            if compiler.compile(&input, tc.generation).is_ok() {
                return Err(assert_err(
                    case_name,
                    "DefaultProfileCompiler accepted invalid input",
                ));
            }
        }

        // Verify Android SecurityPolicy (noglobal, androidsecure, onlytun, selfBypass)
        // from compile_security_policy_android.json.
        let sec_file = self
            .compile
            .iter()
            .find(|f| f.id == "compile_security_policy_android")
            .ok_or_else(|| assert_err("compile", "missing compile_security_policy_android"))?;
        let tc = sec_file
            .cases
            .iter()
            .find(|c| c.name == "androidsecure_noglobal_onlytun_and_provider_hints")
            .ok_or_else(|| assert_err("compile", "missing androidsecure case"))?;
        let input = self.build_compile_input(tc)?;
        let plan = compiler
            .compile(&input, tc.generation)
            .map_err(|err| assert_err(&tc.name, err.to_string()))?;
        let restored = RuntimePlan::restore(plan.to_plan_data())
            .map_err(|err| assert_err(&tc.name, err.to_string()))?;
        if restored.digest() != plan.digest() || restored.generation() != tc.generation {
            return Err(assert_err(&tc.name, "RuntimePlan restore mismatch"));
        }
        let payload: Value = serde_json::from_str(plan.payload_json())
            .map_err(|err| assert_err(&tc.name, err.to_string()))?;
        if payload["patch"]["mode"] != "rule"
            || payload["patch"]["mixed-port"] != 0
            || payload["vpn"]["systemProxy"] != false
            || payload["vpn"]["accessControl"]["acceptList"] != json!(["com.example.app"])
        {
            return Err(assert_err(
                &tc.name,
                format!("SecurityPolicy mismatch in payload: {payload}"),
            ));
        }

        Ok(())
    }

    /// Runs Wave 1 coordinator lifecycle, superseding, and operationId conflict
    /// parity checks directly against `flclashm-coordinator::RuntimeCoordinator`.
    pub async fn verify_coordinator_wave1_lifecycle(&self) -> Result<(), GoldenError> {
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-golden-coord"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let engine = Arc::new(MockEngineAdapter::new());
        let transports = Arc::new(NoopTransportSupervisor);

        let coord = RuntimeCoordinator::spawn(CoordinatorDeps {
            instance_id: "inst-golden-coord".to_owned(),
            host,
            compiler,
            engine,
            transports,
            channel_capacity: 32,
        });

        let apply_rc = coord
            .submit(RuntimeCommand {
                operation_id: "op-apply-1".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .map_err(|err| assert_err("coordinator", err.to_string()))?;
        if apply_rc.status != ReceiptStatus::Accepted {
            return Err(assert_err("coordinator", "expected accepted receipt"));
        }
        let apply_done = coord
            .await_operation("op-apply-1")
            .await
            .map_err(|err| assert_err("coordinator", err.to_string()))?;
        if apply_done.status != ReceiptStatus::Succeeded {
            return Err(assert_err("coordinator", "apply did not succeed"));
        }
        if coord.snapshot().observed.state != RuntimeState::Stopped {
            return Err(assert_err(
                "coordinator",
                "apply while stopped should stay stopped",
            ));
        }

        // Idempotent retry returns the same succeeded receipt; conflict with different method fails.
        let retry = coord
            .submit(RuntimeCommand {
                operation_id: "op-apply-1".to_owned(),
                method: RuntimeCommandMethod::Apply,
                input: Some(CompileInput::default()),
            })
            .await
            .map_err(|err| assert_err("coordinator", err.to_string()))?;
        if retry.status != ReceiptStatus::Succeeded {
            return Err(assert_err(
                "coordinator",
                "idempotent retry did not return succeeded",
            ));
        }
        let conflict = coord
            .submit(RuntimeCommand {
                operation_id: "op-apply-1".to_owned(),
                method: RuntimeCommandMethod::Stop,
                input: None,
            })
            .await;
        if !matches!(conflict, Err(CoordinatorError::OperationIdConflict(_))) {
            return Err(assert_err("coordinator", "expected OperationIdConflict"));
        }

        // Start -> Restart -> Recover -> Stop -> Recover(stays stopped).
        for (op_id, method, want_state, want_running) in [
            (
                "op-start-1",
                RuntimeCommandMethod::Start,
                RuntimeState::Running,
                true,
            ),
            (
                "op-restart-1",
                RuntimeCommandMethod::Restart,
                RuntimeState::Running,
                true,
            ),
            (
                "op-recover-1",
                RuntimeCommandMethod::Recover,
                RuntimeState::Running,
                true,
            ),
            (
                "op-stop-1",
                RuntimeCommandMethod::Stop,
                RuntimeState::Stopped,
                false,
            ),
            (
                "op-recover-stopped",
                RuntimeCommandMethod::Recover,
                RuntimeState::Stopped,
                false,
            ),
        ] {
            coord
                .submit(RuntimeCommand {
                    operation_id: op_id.to_owned(),
                    method,
                    input: Some(CompileInput::default()),
                })
                .await
                .map_err(|err| assert_err(op_id, err.to_string()))?;
            let done = coord
                .await_operation(op_id)
                .await
                .map_err(|err| assert_err(op_id, err.to_string()))?;
            if done.status != ReceiptStatus::Succeeded {
                return Err(assert_err(
                    op_id,
                    format!("expected succeeded, got {:?}", done.status),
                ));
            }
            let snap = coord.snapshot();
            if snap.observed.state != want_state || snap.desired_running != want_running {
                return Err(assert_err(
                    op_id,
                    format!(
                        "snapshot state={:?} desired_running={}, want {:?}/{}",
                        snap.observed.state, snap.desired_running, want_state, want_running
                    ),
                ));
            }
        }

        coord
            .shutdown()
            .await
            .map_err(|err| assert_err("coordinator", err.to_string()))?;
        Ok(())
    }

    /// Full differential runner for ALL `spec/golden/compile/*.json` cases.
    ///
    /// Intended for Wave 2 once `flclashm-compiler` implements YAML normalization,
    /// proxy chains, JS scripts, and all 6 external transport compilers.
    pub fn run_compile_parity_suite(
        &self,
        compiler: &dyn ProfileCompiler,
    ) -> Result<usize, GoldenError> {
        let mut passed = 0usize;
        for file in &self.compile {
            for tc in &file.cases {
                let input = self.build_compile_input(tc)?;
                let result = compiler.compile(&input, tc.generation);
                if let Some(expected_err) = &tc.expect.error {
                    let case_id = format!("{}/{}", file.id, tc.name);
                    match result {
                        Ok(_) => {
                            return Err(assert_err(
                                case_id,
                                format!(
                                    "expected error ({:?}, containing {:?})",
                                    expected_err.error_code, expected_err.message_contains
                                ),
                            ));
                        }
                        Err(err) => {
                            if err.error_code() != expected_err.error_code {
                                return Err(assert_err(
                                    case_id,
                                    format!(
                                        "errorCode = {:?}, want {:?} (err: {err})",
                                        err.error_code(),
                                        expected_err.error_code
                                    ),
                                ));
                            }
                            if !expected_err.message_contains.is_empty()
                                && !err.to_string().contains(&expected_err.message_contains)
                            {
                                return Err(assert_err(
                                    case_id,
                                    format!(
                                        "error `{err}` does not contain `{}`",
                                        expected_err.message_contains
                                    ),
                                ));
                            }
                        }
                    }
                } else if let Some(ok) = &tc.expect.ok {
                    let case_id = format!("{}/{}", file.id, tc.name);
                    let plan = result.map_err(|err| assert_err(&case_id, err.to_string()))?;
                    let restored = RuntimePlan::restore(plan.to_plan_data()).map_err(|err| {
                        assert_err(&case_id, format!("RestorePlan failed: {err}"))
                    })?;
                    if restored.digest() != plan.digest()
                        || restored.generation() != plan.generation()
                    {
                        return Err(assert_err(&case_id, "RestorePlan round-trip mismatch"));
                    }
                    let plan_again = compiler.compile(&input, tc.generation).map_err(|err| {
                        assert_err(&case_id, format!("second compile failed: {err}"))
                    })?;
                    if plan_again.digest() != plan.digest() {
                        return Err(assert_err(
                            &case_id,
                            format!(
                                "non-deterministic compile digest: first={} second={}",
                                plan.digest(),
                                plan_again.digest()
                            ),
                        ));
                    }
                    verify_compiled_plan(&case_id, &plan, ok)?;
                }
                passed += 1;
            }
        }
        Ok(passed)
    }

    fn build_compile_input(&self, tc: &CompileCase) -> Result<CompileInput, GoldenError> {
        let profile = match &tc.input.profile {
            Some(spec) => Some(self.resolve_profile(spec)?),
            None => None,
        };
        Ok(CompileInput {
            version: tc.input.version,
            catalog_revision: tc.input.catalog_revision,
            profile,
            profiles: tc.input.profiles.clone(),
            settings: tc.input.settings.clone(),
            authoring: tc.input.authoring.clone(),
            capabilities: CompileCapabilities {
                platform: tc.capabilities.platform.clone(),
                self_packages: tc.capabilities.self_packages.clone(),
            },
        })
    }
}

/// Verifies every declared expectation in [`CompileExpectOk`] against a compiled [`RuntimePlan`].
pub fn verify_compiled_plan(
    case_id: &str,
    plan: &RuntimePlan,
    ok: &CompileExpectOk,
) -> Result<(), GoldenError> {
    if plan.version() != ok.plan_version || plan.generation() != ok.generation {
        return Err(assert_err(case_id, "plan version or generation mismatch"));
    }
    let payload: Value = serde_json::from_str(plan.payload_json())
        .map_err(|err| assert_err(case_id, err.to_string()))?;
    if payload["securityVersion"] != json!(ok.security_version) {
        return Err(assert_err(case_id, "securityVersion mismatch"));
    }
    if payload["profileId"] != json!(ok.profile_id) {
        return Err(assert_err(case_id, "profileId mismatch"));
    }
    if let Some(want_url) = &ok.test_url {
        let got = payload.get("test-url").and_then(Value::as_str);
        if got != Some(want_url.as_str()) {
            return Err(assert_err(
                case_id,
                format!("test-url = {got:?}, want {want_url:?}"),
            ));
        }
    }
    if let Some(want_close) = ok.close_connections_on_select {
        let got = payload
            .get("closeConnectionsOnSelect")
            .and_then(Value::as_bool);
        if got != Some(want_close) {
            return Err(assert_err(
                case_id,
                format!("closeConnectionsOnSelect = {got:?}, want {want_close}"),
            ));
        }
    }
    if let Some(want_diags) = &ok.diagnostics {
        let got = extract_string_array(
            case_id,
            "diagnostics",
            payload.get("diagnostics"),
            want_diags.is_empty(),
        )?;
        if &got != want_diags {
            return Err(assert_err(
                case_id,
                format!("diagnostics = {got:?}, want {want_diags:?}"),
            ));
        }
    }
    if let Some(want_selected) = &ok.selected_map {
        let got = payload.get("selected-map").and_then(Value::as_object);
        if got != Some(want_selected) {
            return Err(assert_err(
                case_id,
                format!("selected-map = {got:?}, want {want_selected:?}"),
            ));
        }
    }
    if let Some(want_ssids) = &ok.exclude_ssids {
        let got = extract_string_array(
            case_id,
            "excludeSSIDs",
            payload.get("excludeSSIDs"),
            want_ssids.is_empty(),
        )?;
        if &got != want_ssids {
            return Err(assert_err(
                case_id,
                format!("excludeSSIDs = {got:?}, want {want_ssids:?}"),
            ));
        }
    }
    if let Some(want_rules) = &ok.suspend_rules {
        let got: &[Value] = match payload.get("suspendRules") {
            Some(Value::Array(arr)) => arr.as_slice(),
            Some(Value::Null) | None if want_rules.is_empty() => &[],
            other => {
                return Err(assert_err(
                    case_id,
                    format!("suspendRules = {other:?}, want {want_rules:?}"),
                ));
            }
        };
        if got != want_rules.as_slice() {
            return Err(assert_err(
                case_id,
                format!("suspendRules = {got:?}, want {want_rules:?}"),
            ));
        }
    }
    for check in &ok.config_checks {
        verify_path_check(case_id, "config", &payload["config"], check)?;
    }
    for check in &ok.patch_checks {
        verify_path_check(case_id, "patch", &payload["patch"], check)?;
    }
    for check in &ok.core_state_checks {
        verify_path_check(case_id, "coreState", &payload["coreState"], check)?;
    }
    for check in &ok.proxy_checks {
        verify_named_entry_check(case_id, &payload["config"], "proxies", check)?;
    }
    for check in &ok.group_checks {
        verify_named_entry_check(case_id, &payload["config"], "proxy-groups", check)?;
    }
    if !ok.node_checks.is_empty() {
        let nodes = plan.transports();
        if nodes.len() != ok.node_checks.len() {
            return Err(assert_err(
                case_id,
                format!(
                    "nodes count = {}, want {}",
                    nodes.len(),
                    ok.node_checks.len()
                ),
            ));
        }
        for (idx, (got, want)) in nodes.iter().zip(&ok.node_checks).enumerate() {
            if got.kind != want.kind
                || got.name != want.name
                || got.host != want.host
                || got.udp != want.udp
                || got.always_on != want.always_on
            {
                return Err(assert_err(
                    case_id,
                    format!("node[{idx}] = {got:?}, want {want:?}"),
                ));
            }
            let want_id = format!("{}-{}", want.kind.as_str(), md5_hex(want.name.as_bytes()));
            if got.node_id != want_id {
                return Err(assert_err(
                    case_id,
                    format!("node[{idx}].nodeId = {:?}, want {:?}", got.node_id, want_id),
                ));
            }
            if want.port_range.len() == 2
                && (got.port < want.port_range[0] || got.port > want.port_range[1])
            {
                return Err(assert_err(
                    case_id,
                    format!(
                        "node[{idx}].port = {} outside [{}, {}]",
                        got.port, want.port_range[0], want.port_range[1]
                    ),
                ));
            }
            if want.require_auth_metadata {
                let has_user = got
                    .metadata
                    .get("service-auth-user")
                    .is_some_and(|v| !v.is_empty());
                let has_pass = got
                    .metadata
                    .get("service-auth-password")
                    .is_some_and(|v| !v.is_empty());
                if !has_user || !has_pass {
                    return Err(assert_err(
                        case_id,
                        format!("node[{idx}] missing auth metadata: {:?}", got.metadata),
                    ));
                }
            }
            for (k, want_val) in &want.metadata_equals {
                let actual = got.metadata.get(k).map(String::as_str);
                if actual != Some(want_val.as_str()) {
                    return Err(assert_err(
                        case_id,
                        format!("node[{idx}].metadata[{k:?}] = {actual:?}, want {want_val:?}"),
                    ));
                }
            }
            for fc in &want.file_checks {
                let key = format!(
                    "built-in-proxies/{}/{}/{}",
                    got.kind.as_str(),
                    got.node_id,
                    fc.suffix
                );
                let content = got.files.get(&key).ok_or_else(|| {
                    assert_err(
                        case_id,
                        format!(
                            "node[{idx}] missing artifact file {key:?} (have: {:?})",
                            got.files.keys().collect::<Vec<_>>()
                        ),
                    )
                })?;
                for sub in &fc.contains {
                    if !content.contains(sub) {
                        return Err(assert_err(
                            case_id,
                            format!("artifact {key} missing {sub:?}"),
                        ));
                    }
                }
                for sub in &fc.not_contains {
                    if content.contains(sub) {
                        return Err(assert_err(
                            case_id,
                            format!("artifact {key} unexpectedly contains {sub:?}"),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn extract_string_array(
    case_id: &str,
    field: &str,
    value: Option<&Value>,
    allow_empty_null: bool,
) -> Result<Vec<String>, GoldenError> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| assert_err(case_id, format!("{field} entry is not a string")))
            })
            .collect(),
        Some(Value::Null) | None if allow_empty_null => Ok(Vec::new()),
        other => Err(assert_err(
            case_id,
            format!("{field} expected string array, got {other:?}"),
        )),
    }
}

fn verify_named_entry_check(
    case_id: &str,
    config: &Value,
    section: &str,
    check: &NamedEntryCheck,
) -> Result<(), GoldenError> {
    let entries = config
        .get(section)
        .and_then(Value::as_array)
        .ok_or_else(|| assert_err(case_id, format!("config.{section} missing or not an array")))?;
    let found = entries
        .iter()
        .filter_map(Value::as_object)
        .find(|obj| obj.get("name").and_then(Value::as_str) == Some(check.name.as_str()))
        .ok_or_else(|| {
            assert_err(
                case_id,
                format!("config.{section} entry {:?} not found", check.name),
            )
        })?;
    for (k, want) in &check.field_equals {
        if found.get(k) != Some(want) {
            return Err(assert_err(
                case_id,
                format!(
                    "config.{section}[{:?}].{k} = {:?}, want {want}",
                    check.name,
                    found.get(k)
                ),
            ));
        }
    }
    for k in &check.absent_fields {
        if found.contains_key(k) {
            return Err(assert_err(
                case_id,
                format!(
                    "config.{section}[{:?}].{k} expected absent, got {:?}",
                    check.name,
                    found.get(k)
                ),
            ));
        }
    }
    Ok(())
}

/// Pure RFC 1321 MD5 hex digest matching Go `md5Text` used for deterministic transport `nodeId`s.
fn md5_hex(data: &[u8]) -> String {
    const SHIFT: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(*word);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(SHIFT[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
}

fn verify_path_check(
    case_id: &str,
    section: &str,
    root: &Value,
    check: &PathCheck,
) -> Result<(), GoldenError> {
    let mut cur = Some(root);
    for seg in &check.path {
        cur = match cur {
            Some(Value::Object(map)) => map.get(seg),
            Some(Value::Array(arr)) => seg.parse::<usize>().ok().and_then(|i| arr.get(i)),
            _ => None,
        };
    }
    if check.absent {
        if cur.is_some() {
            return Err(assert_err(
                case_id,
                format!("{section}.{} expected absent", check.path.join(".")),
            ));
        }
        return Ok(());
    }
    let val = cur.ok_or_else(|| {
        assert_err(
            case_id,
            format!("{section}.{} missing", check.path.join(".")),
        )
    })?;
    if let Some(expected) = &check.equals
        && val != expected
    {
        return Err(assert_err(
            case_id,
            format!(
                "{section}.{} = {val}, want {expected}",
                check.path.join(".")
            ),
        ));
    }
    if let Some(needle) = &check.contains {
        let arr = val.as_array().ok_or_else(|| {
            assert_err(
                case_id,
                format!("{section}.{} expected array", check.path.join(".")),
            )
        })?;
        if !arr.contains(needle) {
            return Err(assert_err(
                case_id,
                format!("{section}.{} missing {needle}", check.path.join(".")),
            ));
        }
    }
    if let Some(want_len) = check.len {
        let arr = val.as_array().ok_or_else(|| {
            assert_err(
                case_id,
                format!("{section}.{} expected array", check.path.join(".")),
            )
        })?;
        if arr.len() != want_len {
            return Err(assert_err(
                case_id,
                format!(
                    "{section}.{} len = {}, want {want_len}",
                    check.path.join("."),
                    arr.len()
                ),
            ));
        }
    }
    if !check.key_order.is_empty() {
        let obj = val.as_object().ok_or_else(|| {
            assert_err(
                case_id,
                format!(
                    "{section}.{} expected object for keyOrder",
                    check.path.join(".")
                ),
            )
        })?;
        let keys: Vec<String> = obj.keys().cloned().collect();
        if keys != check.key_order {
            return Err(assert_err(
                case_id,
                format!(
                    "{section}.{} keyOrder = {keys:?}, want {:?}",
                    check.path.join("."),
                    check.key_order
                ),
            ));
        }
    }
    Ok(())
}

fn verify_response_envelope(
    step_name: &str,
    resp: &ResponseEnvelope<Value>,
    expect_ok: Option<&OkCheck>,
    expect_err: Option<&ErrorCheck>,
) -> Result<(), GoldenError> {
    if let Some(want_err) = expect_err {
        let err = resp
            .error
            .as_ref()
            .ok_or_else(|| assert_err(step_name, "expected error envelope, got ok"))?;
        if err.code != want_err.code {
            return Err(assert_err(
                step_name,
                format!("error.code = {:?}, want {:?}", err.code, want_err.code),
            ));
        }
        if let Some(inner) = want_err.error_code
            && err.error_code != Some(inner)
        {
            return Err(assert_err(
                step_name,
                format!(
                    "error.errorCode = {:?}, want {:?}",
                    err.error_code,
                    Some(inner)
                ),
            ));
        }
        if let Some(sub) = &want_err.message_contains
            && !err.message.contains(sub)
        {
            return Err(assert_err(
                step_name,
                format!("error.message `{}` missing `{sub}`", err.message),
            ));
        }
        return Ok(());
    }
    if let Some(err) = &resp.error {
        return Err(assert_err(
            step_name,
            format!("unexpected error: {:?} ({})", err.code, err.message),
        ));
    }
    if let Some(ok) = expect_ok {
        let result = resp
            .result
            .as_ref()
            .ok_or_else(|| assert_err(step_name, "missing result payload"))?;
        if let Some(exact) = &ok.exact
            && result != exact
        {
            return Err(assert_err(
                step_name,
                format!("result = {result}, want {exact}"),
            ));
        }
        let needs_object = ok.is_object
            || !ok.required_keys.is_empty()
            || !ok.field_equals.is_empty()
            || !ok.status_one_of.is_empty()
            || ok.error_contains.is_some();
        if needs_object {
            let obj = result
                .as_object()
                .ok_or_else(|| assert_err(step_name, "expected JSON object result"))?;
            for key in &ok.required_keys {
                if !obj.contains_key(key) {
                    return Err(assert_err(step_name, format!("missing key `{key}`")));
                }
            }
            for (k, want) in &ok.field_equals {
                if obj.get(k) != Some(want) {
                    return Err(assert_err(
                        step_name,
                        format!("field `{k}` = {:?}, want {want}", obj.get(k)),
                    ));
                }
            }
            if !ok.status_one_of.is_empty() {
                let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
                if !ok.status_one_of.iter().any(|s| s == status) {
                    return Err(assert_err(
                        step_name,
                        format!("status `{status}` not in {:?}", ok.status_one_of),
                    ));
                }
            }
            if let Some(substr) = &ok.error_contains {
                let err_msg = obj.get("error").and_then(Value::as_str).unwrap_or("");
                if !err_msg.contains(substr) {
                    return Err(assert_err(
                        step_name,
                        format!("result.error `{err_msg}` missing `{substr}`"),
                    ));
                }
            }
        }
        for (dot_path, want) in &ok.path_equals {
            let mut cur = Some(result);
            for seg in dot_path.split('.') {
                cur = match cur {
                    Some(Value::Object(map)) => map.get(seg),
                    Some(Value::Array(arr)) => seg.parse::<usize>().ok().and_then(|i| arr.get(i)),
                    _ => None,
                };
            }
            if cur != Some(want) {
                return Err(assert_err(
                    step_name,
                    format!("path `{dot_path}` = {cur:?}, want {want}"),
                ));
            }
        }
        if let Some(want_count) = ok.collection_count {
            let actual_count = match result {
                Value::Array(arr) => arr.len(),
                Value::Object(map) => map
                    .get("collections")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        assert_err(
                            step_name,
                            "expected object result to contain `collections` map for collectionCount",
                        )
                    })?
                    .len(),
                other => {
                    return Err(assert_err(
                        step_name,
                        format!("expected array/object for collectionCount, got {other}"),
                    ));
                }
            };
            if actual_count != want_count {
                return Err(assert_err(
                    step_name,
                    format!("collectionCount = {actual_count}, want {want_count}"),
                ));
            }
        }
    }
    Ok(())
}

fn open_fresh_rust_service() -> BackendService {
    let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-golden-api"));
    let compiler = Arc::new(DefaultProfileCompiler::default());
    let store = Arc::new(InMemoryStore::new());
    BackendService::open("inst-golden-api", host, compiler, store).expect("open BackendService")
}

fn assert_roundtrip<T>(fixture_id: &str, label: &str, raw: &Value) -> Result<T, GoldenError>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let decoded: T = serde_json::from_value(raw.clone())
        .map_err(|err| assert_err(fixture_id, format!("decode {label}: {err}")))?;
    let encoded = serde_json::to_value(&decoded)
        .map_err(|err| assert_err(fixture_id, format!("encode {label}: {err}")))?;
    if &encoded != raw {
        return Err(assert_err(
            fixture_id,
            format!("round-trip mismatch for {label}:\n  got:  {encoded}\n  want: {raw}"),
        ));
    }
    Ok(decoded)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, GoldenError> {
    let raw = fs::read_to_string(path).map_err(|source| GoldenError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&raw).map_err(|source| GoldenError::Json {
        path: path.to_path_buf(),
        source,
    })
}

fn read_json_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> Result<Vec<T>, GoldenError> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|source| GoldenError::Io {
            path: dir.to_path_buf(),
            source,
        })?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        out.push(read_json(&path)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use flclashm_api::RuntimeState;
    use flclashm_compiler::{RuntimePlan, TransportKind, TransportSpec};
    use serde_json::{Map, Value, json};

    use super::{
        CompileExpectOk, CoordinatorFixtureKind, FileCheck, GoldenError, GoldenSuite,
        NamedEntryCheck, NodeCheck, md5_hex, verify_compiled_plan,
    };

    fn full_sample_expect_and_plan() -> (CompileExpectOk, Value, TransportSpec) {
        let node_id = format!("naiveproxy-{}", md5_hex(b"Naive"));
        let artifact_key = format!("built-in-proxies/naiveproxy/{node_id}/config.json");
        let mut files = BTreeMap::new();
        files.insert(
            artifact_key,
            r#"{"proxy":"https://u:p@example.com:443","no-post-quantum":true}"#.to_owned(),
        );
        let mut metadata = BTreeMap::new();
        metadata.insert("service-auth-user".to_owned(), "u1".to_owned());
        metadata.insert("service-auth-password".to_owned(), "p1".to_owned());
        metadata.insert("custom-tag".to_owned(), "v1".to_owned());

        let transport = TransportSpec {
            node_id,
            kind: TransportKind::Naiveproxy,
            name: "Naive".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 35010,
            udp: false,
            always_on: false,
            files,
            metadata,
        };

        let payload = json!({
            "securityVersion": 4,
            "profileId": "p1",
            "test-url": "https://www.gstatic.com/generate_204",
            "closeConnectionsOnSelect": true,
            "diagnostics": ["warn-1"],
            "selected-map": { "Main": "Naive" },
            "excludeSSIDs": ["OfficeWiFi"],
            "suspendRules": [{ "transport": "wifi", "ssid": "OfficeWiFi" }],
            "config": {
                "proxies": [
                    { "name": "Naive", "type": "socks5", "server": "127.0.0.1", "udp": false }
                ],
                "proxy-groups": [
                    { "name": "Main", "type": "select", "proxies": ["Naive"] }
                ]
            },
            "patch": {},
            "coreState": {}
        });

        let mut selected_map = Map::new();
        selected_map.insert("Main".to_owned(), json!("Naive"));

        let mut proxy_fields = BTreeMap::new();
        proxy_fields.insert("type".to_owned(), json!("socks5"));
        proxy_fields.insert("udp".to_owned(), json!(false));

        let mut group_fields = BTreeMap::new();
        group_fields.insert("type".to_owned(), json!("select"));

        let mut meta_eq = BTreeMap::new();
        meta_eq.insert("custom-tag".to_owned(), "v1".to_owned());

        let expect = CompileExpectOk {
            plan_version: 1,
            generation: 3,
            security_version: 4,
            profile_id: "p1".to_owned(),
            test_url: Some("https://www.gstatic.com/generate_204".to_owned()),
            close_connections_on_select: Some(true),
            diagnostics: Some(vec!["warn-1".to_owned()]),
            selected_map: Some(selected_map),
            exclude_ssids: Some(vec!["OfficeWiFi".to_owned()]),
            suspend_rules: Some(vec![json!({ "transport": "wifi", "ssid": "OfficeWiFi" })]),
            config_checks: Vec::new(),
            patch_checks: Vec::new(),
            core_state_checks: Vec::new(),
            proxy_checks: vec![NamedEntryCheck {
                name: "Naive".to_owned(),
                field_equals: proxy_fields,
                absent_fields: vec!["flclashm-udp-token".to_owned()],
            }],
            group_checks: vec![NamedEntryCheck {
                name: "Main".to_owned(),
                field_equals: group_fields,
                absent_fields: vec!["hidden".to_owned()],
            }],
            node_checks: vec![NodeCheck {
                kind: TransportKind::Naiveproxy,
                name: "Naive".to_owned(),
                host: "127.0.0.1".to_owned(),
                port_range: vec![35000, 35511],
                udp: false,
                always_on: false,
                require_auth_metadata: true,
                metadata_equals: meta_eq,
                file_checks: vec![FileCheck {
                    suffix: "config.json".to_owned(),
                    contains: vec!["\"no-post-quantum\":true".to_owned()],
                    not_contains: vec!["forbidden-token".to_owned()],
                }],
            }],
        };

        (expect, payload, transport)
    }

    #[test]
    fn md5_hex_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn rollback_matrix_fixture_preserves_inputs_and_expectations_and_validates_schema() {
        let suite = GoldenSuite::from_workspace().expect("load workspace golden suite");
        let rollback = suite
            .coordinator
            .iter()
            .find(|f| f.kind == CoordinatorFixtureKind::RollbackMatrix)
            .expect("rollback_matrix fixture");
        assert_eq!(rollback.initial_input, Some(json!({ "profile": "old" })));
        assert_eq!(rollback.failing_input, Some(json!({ "profile": "new" })));
        let after_failure = rollback
            .expect_after_failure
            .as_ref()
            .expect("expectAfterFailure");
        assert_eq!(after_failure.observed_state, RuntimeState::Running);
        assert_eq!(after_failure.applied_payload, json!({ "profile": "old" }));
        assert!(after_failure.keep_old_generation);
        let after_recover = rollback
            .expect_after_reopen_recover
            .as_ref()
            .expect("expectAfterReopenRecover");
        assert_eq!(after_recover.applied_input, json!({ "profile": "old" }));
        assert!(after_recover.pending_cleared);

        // Removing any of the four required rollback fields must fail schema validation.
        for missing in [
            "initialInput",
            "failingInput",
            "expectAfterFailure",
            "expectAfterReopenRecover",
        ] {
            let mut mutated = suite.clone();
            let target = mutated
                .coordinator
                .iter_mut()
                .find(|f| f.kind == CoordinatorFixtureKind::RollbackMatrix)
                .unwrap();
            match missing {
                "initialInput" => target.initial_input = None,
                "failingInput" => target.failing_input = None,
                "expectAfterFailure" => target.expect_after_failure = None,
                "expectAfterReopenRecover" => target.expect_after_reopen_recover = None,
                _ => unreachable!(),
            }
            let err = mutated
                .validate_schema()
                .expect_err("missing rollback field must fail schema validation");
            assert!(
                matches!(err, GoldenError::Schema { ref message, .. } if message.contains(missing)),
                "unexpected error for {missing}: {err}"
            );
        }
    }

    #[test]
    fn verify_compiled_plan_accepts_exact_match_and_rejects_every_field_mismatch() {
        let (expect, base_payload, base_node) = full_sample_expect_and_plan();
        let valid = RuntimePlan::seal(3, &base_payload, vec![base_node.clone()]).unwrap();
        verify_compiled_plan("valid", &valid, &expect).expect("exact plan must pass");

        let assert_rejects = |label: &str, payload: Value, nodes: Vec<TransportSpec>| {
            let plan = RuntimePlan::seal(3, &payload, nodes).unwrap();
            let err = verify_compiled_plan(label, &plan, &expect)
                .expect_err(&format!("{label} must be rejected"));
            assert!(
                matches!(err, GoldenError::Assertion { .. }),
                "{label}: unexpected error variant {err:?}"
            );
        };

        // Top-level Prepared fields.
        let mut p = base_payload.clone();
        p["test-url"] = json!("https://wrong.example/204");
        assert_rejects("wrong_test_url", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["closeConnectionsOnSelect"] = json!(false);
        assert_rejects("wrong_close_connections", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["diagnostics"] = json!(["different-diag"]);
        assert_rejects("wrong_diagnostics", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["selected-map"] = json!({ "Main": "Other" });
        assert_rejects("wrong_selected_map", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["excludeSSIDs"] = json!(["OtherWiFi"]);
        assert_rejects("wrong_exclude_ssids", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["suspendRules"] = json!([]);
        assert_rejects("wrong_suspend_rules", p, vec![base_node.clone()]);

        // Proxy & group checks.
        let mut p = base_payload.clone();
        p["config"]["proxies"][0]["type"] = json!("http");
        assert_rejects("wrong_proxy_field", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["config"]["proxies"][0]["flclashm-udp-token"] = json!("leaked");
        assert_rejects("unexpected_absent_proxy_field", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["config"]["proxy-groups"][0]["type"] = json!("fallback");
        assert_rejects("wrong_group_field", p, vec![base_node.clone()]);

        let mut p = base_payload.clone();
        p["config"]["proxy-groups"] = json!([]);
        assert_rejects("missing_group_entry", p, vec![base_node.clone()]);

        // Node checks: transport kind, nodeId, portRange, auth metadata, metadataEquals, files.
        let mut n = base_node.clone();
        n.kind = TransportKind::Byedpi;
        assert_rejects("wrong_node_kind", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        n.node_id = "naiveproxy-deadbeef".to_owned();
        assert_rejects("wrong_node_id", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        n.port = 1080;
        assert_rejects("port_out_of_range", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        n.metadata.remove("service-auth-password");
        assert_rejects("missing_auth_metadata", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        n.metadata.insert("custom-tag".to_owned(), "v2".to_owned());
        assert_rejects("wrong_metadata_equals", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        n.files.clear();
        assert_rejects("missing_node_artifact_file", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        for content in n.files.values_mut() {
            *content = r#"{"proxy":"https://u:p@example.com:443"}"#.to_owned();
        }
        assert_rejects("missing_file_contains", base_payload.clone(), vec![n]);

        let mut n = base_node.clone();
        for content in n.files.values_mut() {
            content.push_str(" forbidden-token");
        }
        assert_rejects(
            "unexpected_file_not_contains",
            base_payload.clone(),
            vec![n],
        );
    }

    #[test]
    fn verify_compiled_plan_rejects_mismatches_against_real_golden_fixtures() {
        let suite = GoldenSuite::from_workspace().expect("load workspace golden suite");

        // Case 1: transport_naiveproxy.json with matching node count but wrong transport & empty files.
        let naive_case = suite
            .compile
            .iter()
            .find(|f| f.id == "compile_transport_naiveproxy")
            .and_then(|f| f.cases.first())
            .expect("naiveproxy case");
        let naive_ok = naive_case.expect.ok.as_ref().expect("expect.ok");
        let wrong_node = TransportSpec {
            node_id: format!("byedpi-{}", md5_hex(b"Naive")),
            kind: TransportKind::Byedpi,
            name: "Naive".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 35001,
            udp: false,
            always_on: false,
            files: BTreeMap::new(),
            metadata: BTreeMap::new(),
        };
        let naive_plan = RuntimePlan::seal(
            1,
            &json!({
                "securityVersion": 4,
                "profileId": "p-naive",
                "config": {
                    "proxies": [{ "name": "Naive", "type": "socks5", "server": "127.0.0.1", "udp": false }]
                },
                "patch": {},
                "coreState": {}
            }),
            vec![wrong_node],
        )
        .unwrap();
        assert!(verify_compiled_plan(&naive_case.name, &naive_plan, naive_ok).is_err());

        // Case 2: yaml_normalization_and_merges.json explicit empty testUrl with non-empty test-url.
        let yaml_case = suite
            .compile
            .iter()
            .find(|f| f.id == "compile_yaml_normalization_and_merges")
            .and_then(|f| {
                f.cases
                    .iter()
                    .find(|c| c.name == "explicit_empty_test_url_retained")
            })
            .expect("explicit_empty_test_url_retained case");
        let yaml_ok = yaml_case.expect.ok.as_ref().expect("expect.ok");
        let wrong_url_plan = RuntimePlan::seal(
            2,
            &json!({
                "securityVersion": 4,
                "profileId": "empty-test-url",
                "test-url": "https://www.gstatic.com/generate_204",
                "closeConnectionsOnSelect": false,
                "config": {},
                "patch": {},
                "coreState": { "current-profile-name": "empty-test-url" }
            }),
            Vec::new(),
        )
        .unwrap();
        assert!(verify_compiled_plan(&yaml_case.name, &wrong_url_plan, yaml_ok).is_err());
    }

    #[test]
    fn verify_response_envelope_rejects_non_object_and_enforces_all_ok_checks() {
        use super::{OkCheck, verify_response_envelope};
        use flclashm_api::ResponseEnvelope;

        // Non-object result must fail when requiredKeys / fieldEquals / statusOneOf / errorContains is requested.
        let non_obj_resp = ResponseEnvelope::ok("op-1", json!(["a", "b"]));
        let check_keys = OkCheck {
            required_keys: vec!["id".to_owned()],
            ..Default::default()
        };
        assert!(
            verify_response_envelope("non_obj", &non_obj_resp, Some(&check_keys), None).is_err()
        );

        // collectionCount passes on matching array length and fails on mismatch.
        let check_count_ok = OkCheck {
            collection_count: Some(2),
            ..Default::default()
        };
        verify_response_envelope("count_ok", &non_obj_resp, Some(&check_count_ok), None)
            .expect("collectionCount=2 must pass");
        let check_count_bad = OkCheck {
            collection_count: Some(3),
            ..Default::default()
        };
        assert!(
            verify_response_envelope("count_bad", &non_obj_resp, Some(&check_count_bad), None)
                .is_err()
        );

        // For object results, collectionCount counts entries in `result.collections` (matching Go).
        let collections_resp = ResponseEnvelope::ok(
            "op-cols",
            json!({ "collections": { "a": {}, "b": {} }, "other": 1 }),
        );
        verify_response_envelope(
            "collections_count_ok",
            &collections_resp,
            Some(&check_count_ok),
            None,
        )
        .expect("object collections count=2 must pass");
        let check_count_one = OkCheck {
            collection_count: Some(1),
            ..Default::default()
        };
        assert!(
            verify_response_envelope(
                "collections_count_bad",
                &collections_resp,
                Some(&check_count_one),
                None,
            )
            .is_err()
        );

        // pathEquals and errorContains are enforced strictly.
        let obj_resp = ResponseEnvelope::ok(
            "op-2",
            json!({
                "nested": { "items": [{ "name": "alpha" }] },
                "error": "profile source missing"
            }),
        );
        let mut path_ok = BTreeMap::new();
        path_ok.insert("nested.items.0.name".to_owned(), json!("alpha"));
        let ok_check = OkCheck {
            path_equals: path_ok,
            error_contains: Some("source missing".to_owned()),
            ..Default::default()
        };
        verify_response_envelope("path_and_err_ok", &obj_resp, Some(&ok_check), None)
            .expect("matching pathEquals and errorContains must pass");

        let mut path_bad = BTreeMap::new();
        path_bad.insert("nested.items.0.name".to_owned(), json!("beta"));
        let bad_path_check = OkCheck {
            path_equals: path_bad,
            ..Default::default()
        };
        assert!(
            verify_response_envelope("path_bad", &obj_resp, Some(&bad_path_check), None).is_err()
        );

        let bad_err_check = OkCheck {
            error_contains: Some("other reason".to_owned()),
            ..Default::default()
        };
        assert!(
            verify_response_envelope("err_bad", &obj_resp, Some(&bad_err_check), None).is_err()
        );
    }

    #[test]
    fn golden_schema_rejects_unknown_fields_and_wrong_compile_error_code() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use flclashm_compiler::{CompileInput, CompilerError, ProfileCompiler};

        // Unknown field in CompileExpectOk must fail deserialization instead of silently passing.
        let typo_json = json!({
            "planVersion": 1,
            "generation": 1,
            "securityVersion": 4,
            "profileId": "p1",
            "diagnosticsCount": 0
        });
        assert!(serde_json::from_value::<CompileExpectOk>(typo_json).is_err());

        // run_compile_parity_suite must reject errorCode mismatch on negative compile cases.
        struct WrongErrorCodeCompiler;
        impl ProfileCompiler for WrongErrorCodeCompiler {
            fn compile(
                &self,
                _input: &CompileInput,
                _generation: u64,
            ) -> Result<Arc<RuntimePlan>, CompilerError> {
                // Returns ErrorCode::Failed instead of ErrorCode::ProfileInvalid.
                Err(CompilerError::InvalidGeneration)
            }
        }
        let mut suite = GoldenSuite::from_workspace().expect("load suite");
        suite
            .compile
            .retain(|f| f.id == "compile_errors_and_validation");
        let err = suite
            .run_compile_parity_suite(&WrongErrorCodeCompiler)
            .expect_err("wrong errorCode must fail");
        assert!(
            err.to_string().contains("errorCode"),
            "unexpected error: {err}"
        );

        // Non-deterministic compile digest must be rejected on positive compile cases.
        struct NonDeterministicCompiler(AtomicU64);
        impl ProfileCompiler for NonDeterministicCompiler {
            fn compile(
                &self,
                _input: &CompileInput,
                generation: u64,
            ) -> Result<Arc<RuntimePlan>, CompilerError> {
                let seq = self.0.fetch_add(1, Ordering::Relaxed);
                RuntimePlan::seal(
                    generation,
                    &json!({
                        "securityVersion": 4,
                        "profileId": "p1",
                        "nonce": seq,
                        "config": {},
                        "patch": {},
                        "coreState": {}
                    }),
                    Vec::new(),
                )
            }
        }
        let mut ok_suite = GoldenSuite::from_workspace().expect("load suite");
        ok_suite
            .compile
            .retain(|f| f.id == "compile_yaml_normalization_and_merges");
        let err = ok_suite
            .run_compile_parity_suite(&NonDeterministicCompiler(AtomicU64::new(0)))
            .expect_err("non-deterministic digest must fail");
        assert!(
            err.to_string().contains("non-deterministic"),
            "unexpected error: {err}"
        );
    }
}
