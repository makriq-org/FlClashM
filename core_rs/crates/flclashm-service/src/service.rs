//! Full portable FlClashM backend application service and API v1 dispatcher.
//!
//! Composes `ProfileRepository`, `Subscriptions`, `BlobStore`, `IpQualityCache`,
//! `LinkSessionManager`, `ProfileCompiler`, and `RuntimeDelegate` into a single
//! cross-platform service implementing all 25 queries, 32 application commands,
//! and 6 runtime commands of API v1.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use flclashm_api::{
    API_VERSION, ApiError, ApiMethod, ApplicationCommandMethod, BackendEvent, BlobRef,
    Capabilities, EngineCommand, ErrorCode, MAX_OPERATION_ID_BYTES, MAX_REQUEST_BYTES,
    PlatformEvent, PlatformEventKind, Presentation, ProfileGetResponse, QueryMethod,
    RawRequestEnvelope, Receipt, ReceiptStatus, RequestEnvelope, ResponseEnvelope,
    RuntimeCommandMethod, Snapshot, TransportErrorCode,
};
use flclashm_compiler::{CompileCapabilities, CompileInput, ProfileCompiler, RawProfile};
use flclashm_platform::PlatformHost;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use thiserror::Error;
use url::Url;

use crate::authoring::{
    AuthoringObject, Collections, collections_from_value, field_str, id_string, is_builtin,
    merge_collections, normalize_collections, parse_rule, prune_profile, rule_action, scoped,
};
use crate::backup::{BackupError, BlobStore, export_backup, restore_backup};
use crate::codec::{
    MAX_RESOURCE_BYTES, compile_rules, decode_links, dump_rules, inspect_resource,
    parse_profile_yaml, render_yaml_from_json,
};
use crate::customization::{customize_settings, decode_provider_header, retain_applied_settings};
use crate::http::{Clock, HttpClient, HttpRequest, RustlsHttpClient, SystemClock};
use crate::inspect::{
    InspectPackageDeps, build_profile_config_with_options, free_name, import_override_keys,
    inspect_profile_input_with_options, new_declaration_id, proxy_comparable,
};
use crate::ip_quality::IpQualityCache;
use crate::js_eval::{DEFAULT_JS_TIMEOUT, evaluate_js_script};
use crate::link_session::{LinkSessionConfig, LinkSessionManager};
use crate::notifications::{
    SubscriptionNotifier, check_subscription_notices, migrate_notices_into_journal,
    prune_subscription_notices,
};
use crate::profiles::{
    ProfileRecord, ProfileRepository, SourceValidator, apply_default_profile_metadata,
    read_legacy_source_file,
};
use crate::runtime_delegate::{LocalRuntimeDelegate, RuntimeDelegate, record_receipt};
use crate::store::{
    ApplicationJournal, BackendStore, MAX_CATALOG_BYTES, MAX_PROFILE_BYTES, StorageError,
    fingerprint_matches_go_or_raw, go_json_sha256_hex, lock_unpoisoned, random_hex, sha256_hex,
};
use crate::subscriptions::{
    DeviceHeadersProvider, Subscriptions, extract_string_map, provider_header, provider_special,
};

/// Callback for reading runtime provider bytes by `(name, kind)` (`"proxy"` | `"rule"`).
pub type ProviderResourceReader = Arc<dyn Fn(&str, &str) -> Result<Vec<u8>, String> + Send + Sync>;

/// Callback for reading a proxy definition by name (`authoring.copyProxy`).
pub type ProxyDefinitionReader =
    Arc<dyn Fn(&str) -> Result<Map<String, Value>, String> + Send + Sync>;

/// Callback for inspecting a live proxy by name (`proxy.inspect`).
pub type ProxyInspector = Arc<dyn Fn(&str) -> Result<Map<String, Value>, String> + Send + Sync>;

/// Callback for refreshing host network state (`platform.refreshNetwork`).
pub type NetworkRefresher = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Callback for reading legacy profile source text by profile ID during one-time migration.
pub type LegacySourceReader =
    Arc<dyn Fn(&str) -> Result<Option<String>, StorageError> + Send + Sync>;

/// Errors produced by [`BackendService`].
#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error("backend service is closed")]
    Closed,
}

/// Optional configuration used by [`BackendService::open_with_options`].
pub struct ServiceOptions {
    pub instance_id: String,
    pub host: Arc<dyn PlatformHost>,
    pub compiler: Arc<dyn ProfileCompiler>,
    pub store: Arc<dyn BackendStore>,
    pub runtime: Option<Arc<dyn RuntimeDelegate>>,
    pub http_client: Option<Arc<dyn HttpClient>>,
    pub clock: Option<Arc<dyn Clock>>,
    pub notifier: Option<Arc<dyn SubscriptionNotifier>>,
    pub validate_source: Option<SourceValidator>,
    pub device_headers: Option<DeviceHeadersProvider>,
    pub user_agent: String,
    pub legacy_settings: Option<Vec<u8>>,
    pub legacy_running: bool,
    pub legacy_time_zone: String,
    pub legacy_utc_offset: i32,
    /// When `true`, [`BackendService::open_with_options`] skips launching boot
    /// resume/recovery commands so the host can publish the backend handle first
    /// and then invoke [`BackendService::start_boot_resume`].
    pub defer_boot_resume: bool,
    pub read_legacy_source: Option<LegacySourceReader>,
    pub read_provider_resource: Option<ProviderResourceReader>,
    pub read_proxy_definition: Option<ProxyDefinitionReader>,
    pub inspect_proxy: Option<ProxyInspector>,
    pub refresh_network: Option<NetworkRefresher>,
    pub installed_packages: Option<Vec<String>>,
    pub package_lists: Option<BTreeMap<String, String>>,
    pub link_session_config: LinkSessionConfig,
}

impl ServiceOptions {
    /// Creates default [`ServiceOptions`] from required host, compiler, and store.
    pub fn new(
        instance_id: impl Into<String>,
        host: Arc<dyn PlatformHost>,
        compiler: Arc<dyn ProfileCompiler>,
        store: Arc<dyn BackendStore>,
    ) -> Self {
        Self {
            instance_id: instance_id.into(),
            host,
            compiler,
            store,
            runtime: None,
            http_client: None,
            clock: None,
            notifier: None,
            validate_source: None,
            device_headers: None,
            user_agent: "FlClashM".to_owned(),
            legacy_settings: None,
            legacy_running: false,
            legacy_time_zone: String::new(),
            legacy_utc_offset: 0,
            defer_boot_resume: false,
            read_legacy_source: None,
            read_provider_resource: None,
            read_proxy_definition: None,
            inspect_proxy: None,
            refresh_network: None,
            installed_packages: None,
            package_lists: None,
            link_session_config: LinkSessionConfig::default(),
        }
    }
}

/// Portable backend service and API v1 JSON dispatcher.
pub struct BackendService {
    instance_id: String,
    host: Arc<dyn PlatformHost>,
    compiler: Arc<dyn ProfileCompiler>,
    store: Arc<dyn BackendStore>,
    runtime: Arc<dyn RuntimeDelegate>,
    profiles: Arc<ProfileRepository>,
    subscriptions: Arc<Subscriptions>,
    blobs: Arc<BlobStore>,
    ip_quality: IpQualityCache,
    link_session: LinkSessionManager,
    clock: Arc<dyn Clock>,
    notifier: Option<Arc<dyn SubscriptionNotifier>>,
    validate_source: SourceValidator,
    read_provider_resource: Option<ProviderResourceReader>,
    read_proxy_definition: Option<ProxyDefinitionReader>,
    inspect_proxy: Option<ProxyInspector>,
    refresh_network: Option<NetworkRefresher>,
    installed_packages: Option<Vec<String>>,
    package_lists: Option<BTreeMap<String, String>>,
    resetting: AtomicBool,
    reset_generation: AtomicU64,
    reset_barrier: RwLock<()>,
    ui_sequence: AtomicU64,
    event_sequence: AtomicU64,
    last_network_rule_key: Mutex<String>,
    notice_lock: Mutex<()>,
    op_cv: Condvar,
    state: Mutex<ServiceState>,
}

struct ActiveOpControl {
    cancelled: Arc<AtomicBool>,
    committing: bool,
}

// A validator or host callback can unwind. Never leave close() waiting for
// an operation that no longer has a worker.
struct ActiveOperation<'a> {
    service: &'a BackendService,
    id: &'a str,
    cancelled: Arc<AtomicBool>,
    reset_generation: u64,
}

impl ActiveOperation<'_> {
    // Acquire only after downloads and parsing, immediately before the first write.
    // The guard excludes reset during mutation. The committing flag lasts through
    // receipt persistence so close cannot return between those two writes.
    fn begin_commit(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, ()>, crate::subscriptions::SubscriptionError> {
        let read = self
            .service
            .reset_barrier
            .read()
            .unwrap_or_else(|e| e.into_inner());
        self.service
            .enter_irreversible_commit(self.id, &self.cancelled, self.reset_generation)?;
        Ok(read)
    }
}

impl Drop for ActiveOperation<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(&self.service.state)
            .active_ops
            .remove(self.id);
        self.service.op_cv.notify_all();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServicePhase {
    Open,
    Closing,
    Closed,
}

struct ServiceState {
    phase: ServicePhase,
    journal: ApplicationJournal,
    app_receipts: BTreeMap<String, Receipt>,
    app_receipt_order: VecDeque<String>,
    active_ops: BTreeMap<String, ActiveOpControl>,
    inflight_runtime_ops: BTreeSet<String>,
    known_runtime_ops: BTreeSet<String>,
    known_runtime_op_order: VecDeque<String>,
}

const MAX_KNOWN_RUNTIME_OPS: usize = 256;

struct RuntimeOpReservation<'a> {
    state: &'a Mutex<ServiceState>,
    op_id: String,
    committed: bool,
}

impl<'a> RuntimeOpReservation<'a> {
    fn mark_committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for RuntimeOpReservation<'_> {
    fn drop(&mut self) {
        let mut guard = lock_unpoisoned(self.state);
        guard.inflight_runtime_ops.remove(&self.op_id);
        if self.committed && guard.known_runtime_ops.insert(self.op_id.clone()) {
            guard.known_runtime_op_order.push_back(self.op_id.clone());
            while guard.known_runtime_op_order.len() > MAX_KNOWN_RUNTIME_OPS {
                if let Some(oldest) = guard.known_runtime_op_order.pop_front() {
                    guard.known_runtime_ops.remove(&oldest);
                }
            }
        }
    }
}

#[derive(Debug)]
struct CommandFailure {
    message: String,
    error_code: ErrorCode,
    details: BTreeMap<String, Value>,
}

impl CommandFailure {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::Failed,
            details: BTreeMap::new(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_code: ErrorCode::Conflict,
            details: BTreeMap::new(),
        }
    }
}

impl From<StorageError> for CommandFailure {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::Conflict { .. } => Self::conflict(err.to_string()),
            other => Self::failed(other.to_string()),
        }
    }
}

impl From<BackupError> for CommandFailure {
    fn from(err: BackupError) -> Self {
        Self {
            message: err.message,
            error_code: err.error_code,
            details: BTreeMap::new(),
        }
    }
}

impl From<crate::subscriptions::SubscriptionError> for CommandFailure {
    fn from(err: crate::subscriptions::SubscriptionError) -> Self {
        Self {
            message: err.message,
            error_code: err.error_code,
            details: err.details,
        }
    }
}

impl BackendService {
    /// Opens a [`BackendService`] using default options (backward-compatible Wave 0/1 API).
    pub fn open(
        instance_id: impl Into<String>,
        host: Arc<dyn PlatformHost>,
        compiler: Arc<dyn ProfileCompiler>,
        store: Arc<dyn BackendStore>,
    ) -> Result<Self, ServiceError> {
        Self::open_with_options(ServiceOptions::new(instance_id, host, compiler, store))
    }

    /// Opens a [`BackendService`] with full Wave 2 options (HTTP client, clock, notifier,
    /// legacy migration, provider readers, runtime delegate, and link session config).
    pub fn open_with_options(options: ServiceOptions) -> Result<Self, ServiceError> {
        let validate_source: SourceValidator = options.validate_source.unwrap_or_else(|| {
            Arc::new(|source: &str| {
                let _ = parse_profile_yaml(source)?;
                Ok(())
            })
        });

        let profiles = Arc::new(ProfileRepository::open(
            Arc::clone(&options.store),
            Arc::clone(&validate_source),
        )?);

        let legacy_bytes: &[u8] = match options.legacy_settings.as_deref() {
            Some(bytes) if !bytes.is_empty() => bytes,
            _ => b"{}",
        };
        let profiles_dir = options.host.paths().profiles_dir.clone();
        let reader = options.read_legacy_source.clone();
        profiles.migrate(legacy_bytes, |id| {
            if let Some(cb) = &reader {
                cb(id)
            } else {
                read_legacy_source_file(&profiles_dir, id)
            }
        })?;

        let mut journal = options.store.load_journal()?;
        let mut journal_dirty = false;
        let mut app_receipts = BTreeMap::new();
        let mut app_receipt_order = VecDeque::new();
        for mut receipt in std::mem::take(&mut journal.receipts) {
            if receipt.status == ReceiptStatus::Accepted {
                receipt.status = ReceiptStatus::Interrupted;
                receipt.error = Some("operation interrupted before acknowledgement".to_owned());
                journal_dirty = true;
            }
            record_receipt(&mut app_receipts, &mut app_receipt_order, receipt);
        }
        if migrate_notices_into_journal(&mut journal, options.legacy_settings.as_deref()) {
            journal_dirty = true;
        }
        if !journal.bootstrap_complete {
            if journal.legacy_time_zone.is_empty() && !options.legacy_time_zone.is_empty() {
                journal.legacy_time_zone = options.legacy_time_zone;
                journal.legacy_utc_offset = options.legacy_utc_offset;
                journal_dirty = true;
            }
            if options.legacy_running && !journal.legacy_resume {
                journal.legacy_resume = true;
                journal_dirty = true;
            }
        }
        journal.receipts = app_receipt_order
            .iter()
            .filter_map(|id| app_receipts.get(id).cloned())
            .collect();
        if journal_dirty {
            options.store.save_journal(&journal)?;
        }

        let runtime: Arc<dyn RuntimeDelegate> = match options.runtime {
            Some(delegate) => delegate,
            None => Arc::new(LocalRuntimeDelegate::open(
                options.instance_id.clone(),
                Arc::clone(&options.compiler),
                Arc::clone(&options.store),
            )?),
        };

        let http_client: Arc<dyn HttpClient> = options
            .http_client
            .unwrap_or_else(|| Arc::new(RustlsHttpClient::new()));
        let clock: Arc<dyn Clock> = options.clock.unwrap_or_else(|| Arc::new(SystemClock));
        let legacy_offset =
            effective_legacy_utc_offset(&journal.legacy_time_zone, journal.legacy_utc_offset);
        let subscriptions = Arc::new(
            Subscriptions::new(
                Arc::clone(&profiles),
                Arc::clone(&http_client),
                Arc::clone(&clock),
                options.user_agent,
                options.device_headers,
            )
            .with_legacy_utc_offset(legacy_offset),
        );

        let storage_dir = options.store.storage_dir().map(PathBuf::from);
        let blobs = Arc::new(match &storage_dir {
            Some(dir) => BlobStore::on_disk(dir),
            None => BlobStore::in_memory(),
        });
        let ip_quality =
            IpQualityCache::new(storage_dir, Arc::clone(&http_client), Arc::clone(&clock));
        let link_session = LinkSessionManager::new(options.link_session_config);
        let initial_seq = runtime.snapshot().seq;

        let service = Self {
            instance_id: options.instance_id,
            host: options.host,
            compiler: options.compiler,
            store: options.store,
            runtime,
            profiles,
            subscriptions,
            blobs,
            ip_quality,
            link_session,
            clock,
            notifier: options.notifier,
            validate_source,
            read_provider_resource: options.read_provider_resource,
            read_proxy_definition: options.read_proxy_definition,
            inspect_proxy: options.inspect_proxy,
            refresh_network: options.refresh_network,
            installed_packages: options.installed_packages,
            package_lists: options.package_lists,
            resetting: AtomicBool::new(false),
            reset_generation: AtomicU64::new(0),
            reset_barrier: RwLock::new(()),
            ui_sequence: AtomicU64::new(0),
            event_sequence: AtomicU64::new(initial_seq),
            last_network_rule_key: Mutex::new(String::new()),
            notice_lock: Mutex::new(()),
            op_cv: Condvar::new(),
            state: Mutex::new(ServiceState {
                phase: ServicePhase::Open,
                journal,
                app_receipts,
                app_receipt_order,
                active_ops: BTreeMap::new(),
                inflight_runtime_ops: BTreeSet::new(),
                known_runtime_ops: BTreeSet::new(),
                known_runtime_op_order: VecDeque::new(),
            }),
        };
        service.runtime.publish_catalog(service.profiles.revision());
        if !options.defer_boot_resume {
            service.run_boot_resume()?;
        }
        Ok(service)
    }

    /// Executes deferred boot resume / cold-start VPN recovery after the host
    /// has published the backend instance (preventing `getAndroidVpnOptions` races).
    pub fn start_boot_resume(&self) -> Result<(), ServiceError> {
        self.run_boot_resume()
    }

    fn run_boot_resume(&self) -> Result<(), ServiceError> {
        let bootstrap = {
            let guard = lock_unpoisoned(&self.state);
            !guard.journal.bootstrap_complete && guard.journal.legacy_resume
        };
        let applied = self.runtime.applied();

        if applied.is_none() && bootstrap {
            if let Some((profile_id, has_url)) = self.current_missing_source_profile() {
                // Consume the one-time legacy resume before starting network work.
                // Capture current generation before spawning so an explicit `stop`
                // while downloading rejects the stale deferred `connect`.
                let expected_generation = self.runtime.snapshot().generation;
                self.disable_bootstrap()?;
                if has_url {
                    let profiles = Arc::clone(&self.profiles);
                    let subscriptions = Arc::clone(&self.subscriptions);
                    let runtime = Arc::clone(&self.runtime);
                    let host = Arc::clone(&self.host);
                    let send_headers = self.device_headers_requested(None);
                    let _ = std::thread::Builder::new()
                        .name("flclashm-boot-resume".to_owned())
                        .spawn(move || {
                            if subscriptions.update(&profile_id, send_headers).is_ok()
                                && let Ok(input) =
                                    capture_profile_input_from(&profiles, host.as_ref(), None)
                                && input.profile.is_some()
                            {
                                let _ = runtime.submit_runtime(
                                    &new_id("boot"),
                                    "connect",
                                    Some(input),
                                    Some(expected_generation),
                                );
                            }
                        });
                }
                return Ok(());
            }

            let captured = self.capture_profile_input(None)?;
            if captured.profile.is_none() {
                // Damaged or skipped legacy selection must never resume with a default plan.
                self.disable_bootstrap()?;
                return Ok(());
            }

            self.disable_bootstrap()?;
            self.runtime
                .submit_runtime(&new_id("boot"), "connect", Some(captured), None)
                .map_err(|err| ServiceError::Storage(StorageError::Backend(err.message)))?;
            return Ok(());
        }

        if applied.is_some() {
            if bootstrap {
                self.disable_bootstrap()?;
            }
            if self.runtime.snapshot().desired_running {
                // Cold-start recovery for an already-confirmed running plan on disk
                // (matching Go `service.go:272-304`).
                self.runtime
                    .submit_runtime(&new_id("boot"), "recover", None, None)
                    .map_err(|err| ServiceError::Storage(StorageError::Backend(err.message)))?;
            }
        } else if !bootstrap && self.runtime.snapshot().desired_running {
            // Withdraw an unconfirmed first-connect running intent when no plan ever committed.
            let _ = self
                .runtime
                .submit_runtime(&new_id("boot"), "recover", None, None);
        }

        Ok(())
    }

    fn current_missing_source_profile(&self) -> Option<(String, bool)> {
        let id = self
            .profiles
            .setting("currentProfileId")
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())?;
        let rec = self.profiles.get(&id).ok()?;
        if !rec.source_missing {
            return None;
        }
        let has_url = rec
            .metadata
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|u| !u.trim().is_empty());
        Some((id, has_url))
    }

    /// Returns the configured [`PlatformHost`].
    pub fn host(&self) -> &Arc<dyn PlatformHost> {
        &self.host
    }

    /// Returns the configured [`ProfileCompiler`].
    pub fn compiler(&self) -> &Arc<dyn ProfileCompiler> {
        &self.compiler
    }

    /// Returns the service instance identifier.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the `capabilities` payload for this service instance.
    pub fn capabilities(&self) -> Capabilities {
        Capabilities::for_platform(self.host.platform_name())
    }

    /// Returns the underlying [`BlobStore`] (for reading/uploading blobs in tests and host bridges).
    pub fn blobs(&self) -> &Arc<BlobStore> {
        &self.blobs
    }

    /// Reads a stored profile record and raw source by profile ID.
    pub fn profile_source(&self, id: &str) -> Result<ProfileRecord, StorageError> {
        self.profiles.get(id)
    }

    /// Exports compatible legacy settings JSON.
    pub fn export_settings(&self) -> Result<Vec<u8>, StorageError> {
        self.profiles.export_legacy()
    }

    /// Returns a point-in-time API v1 [`Snapshot`].
    pub fn snapshot(&self) -> Result<Snapshot, ServiceError> {
        let event_seq = self.event_sequence.load(Ordering::SeqCst);
        let runtime = self.runtime.snapshot();
        let catalog = self.profiles.snapshot();
        let seq = event_seq.max(runtime.seq);
        Ok(Snapshot {
            api_version: API_VERSION,
            seq,
            runtime,
            catalog: catalog.to_snapshot(),
        })
    }

    /// Returns the read-only [`Presentation`] projection matching Go `App.Presentation()`.
    pub fn presentation(&self) -> Result<Presentation, ServiceError> {
        let catalog = self.profiles.snapshot();
        let rt = self.runtime.snapshot();
        let selected_id = catalog
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());

        let active_profile = selected_id.and_then(|id| {
            catalog.profiles.iter().find(|p| {
                p.metadata
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|candidate| candidate == id)
            })
        });
        let has_active_profile = active_profile.is_some();

        let provider_headers =
            extract_string_map(active_profile.and_then(|p| p.metadata.get("providerHeaders")));
        let global_mode_enabled = !provider_special(&provider_headers, "noglobal");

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

        let mut notification_title = "FlClashM".to_owned();

        if rt.applied_generation > 0
            && let Some((plan, applied_input)) = self.runtime.applied()
            && let Ok(prepared) = serde_json::from_str::<Value>(plan.payload_json())
        {
            let mut title = "FlClashM".to_owned();
            let mut server_info_group = String::new();
            let mut input_selected = BTreeMap::new();

            if let Some(prof) = applied_input.get("profile").and_then(Value::as_object) {
                if let Some(pid) = prof.get("id").and_then(Value::as_str)
                    && !pid.is_empty()
                {
                    title = pid.to_owned();
                }
                if let Some(meta) = prof.get("metadata").and_then(Value::as_object) {
                    if let Some(label) = meta.get("label").and_then(Value::as_str)
                        && !label.is_empty()
                    {
                        title = label.to_owned();
                    }
                    let applied_headers = extract_string_map(meta.get("providerHeaders"));
                    if let Some(raw_service) = provider_header(&applied_headers, "servicename") {
                        let decoded = decode_provider_header(raw_service);
                        if !decoded.is_empty() {
                            title = decoded;
                        }
                    }
                    if let Some(raw_info) = provider_header(&applied_headers, "serverinfo") {
                        server_info_group = decode_provider_header(raw_info);
                    }
                    input_selected = extract_string_map(meta.get("selectedMap"));
                }
            }

            if let Some(applied_mode) = prepared
                .get("config")
                .and_then(|c| c.get("mode"))
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
            {
                mode = applied_mode.to_owned();
            }

            let mut saved_selected = extract_string_map(prepared.get("selected-map"));
            if saved_selected.is_empty() {
                saved_selected = input_selected;
            }

            let rules: Vec<String> = prepared
                .get("config")
                .and_then(|c| c.get("rules"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let sub_rules: BTreeMap<String, Vec<String>> = prepared
                .get("config")
                .and_then(|c| c.get("sub-rules"))
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .map(|(k, v)| {
                            let list = v
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            (k.clone(), list)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let global_rule = presentation_uses_global(&rules, &sub_rules);

            let mut groups: Vec<String> = Vec::new();
            if !server_info_group.is_empty() {
                groups.push(server_info_group);
            }
            groups.push("GLOBAL".to_owned());
            if let Some(cfg_groups) = prepared
                .get("config")
                .and_then(|c| c.get("proxy-groups"))
                .and_then(Value::as_array)
            {
                for g in cfg_groups {
                    if let Some(name) = g.get("name").and_then(Value::as_str) {
                        groups.push(name.to_owned());
                    }
                }
            }

            notification_title = title;
            for group in &groups {
                match mode.to_ascii_lowercase().as_str() {
                    "direct" => continue,
                    "global" => {
                        if group != "GLOBAL" {
                            continue;
                        }
                    }
                    _ => {
                        if group == "GLOBAL" && !global_rule {
                            continue;
                        }
                    }
                }
                let mut name = saved_selected.get(group).cloned().unwrap_or_default();
                let mut seen = BTreeSet::new();
                while !name.is_empty() && seen.insert(name.clone()) {
                    let Some(next) = saved_selected.get(&name) else {
                        break;
                    };
                    if next.is_empty() {
                        break;
                    }
                    name = next.clone();
                }
                if !name.is_empty() && name != "DIRECT" && name != "REJECT" {
                    notification_title.push_str(" / ");
                    notification_title.push_str(&name);
                    break;
                }
            }
        }

        Ok(Presentation {
            requires_vpn,
            has_active_profile,
            mode,
            global_mode_enabled,
            notification_title,
            applied_generation: rt.applied_generation,
            theme_mode,
            pure_black,
            runtime: Some(rt),
        })
    }

    /// Retains resolved applied settings into `patchClashConfig` (with catalog revision fence).
    pub fn retain_applied_settings(&self) {
        let Some((plan, applied_input)) = self.runtime.applied() else {
            return;
        };
        let Ok(payload) = serde_json::from_str::<Value>(plan.payload_json()) else {
            return;
        };
        retain_applied_settings(
            &self.profiles,
            self.host.platform_name(),
            &payload,
            &applied_input,
        );
    }

    /// Evaluates subscription expiry notices at an RFC3339 timestamp string.
    pub fn check_notices_rfc3339(&self, at_rfc3339: &str) -> Result<(), ServiceError> {
        let dt = DateTime::parse_from_rfc3339(at_rfc3339)
            .map_err(|err| {
                ServiceError::Storage(StorageError::InvalidDocument(format!(
                    "invalid RFC3339 timestamp `{at_rfc3339}`: {err}"
                )))
            })?
            .with_timezone(&Utc);
        self.check_notices(dt)
    }

    /// Evaluates subscription expiry notices at `at` and persists deduplication state.
    pub fn check_notices(&self, at: DateTime<Utc>) -> Result<(), ServiceError> {
        let Some(notifier) = &self.notifier else {
            return Ok(());
        };
        if self.resetting.load(Ordering::SeqCst) {
            return Ok(());
        }
        check_subscription_notices(
            &self.notice_lock,
            &self.profiles,
            notifier.as_ref(),
            at,
            |key, expire| {
                let guard = lock_unpoisoned(&self.state);
                guard.phase != ServicePhase::Open
                    || guard.journal.subscription_notices.get(key).copied() == Some(expire)
            },
            |key, expire, profile_count, profile_ids| {
                let mut guard = lock_unpoisoned(&self.state);
                guard.journal.subscription_notices.insert(key, expire);
                prune_subscription_notices(
                    &mut guard.journal.subscription_notices,
                    profile_count,
                    profile_ids,
                );
                self.persist_journal_locked(&mut guard)
            },
        )?;
        Ok(())
    }

    /// Run one maintenance pass on the service worker, even with no attached UI.
    pub fn maintenance_tick(&self) {
        if lock_unpoisoned(&self.state).phase != ServicePhase::Open
            || self.resetting.load(Ordering::SeqCst)
        {
            return;
        }
        let now = self.clock.now();
        let _ = self.check_notices(now);
        for (id, revision) in self.subscriptions.due_revisions(now) {
            if lock_unpoisoned(&self.state).phase != ServicePhase::Open {
                break;
            }
            self.dispatch_application_command(
                new_id("refresh"),
                ApplicationCommandMethod::SubscriptionRefresh,
                Some(json!({"profileId": id, "deviceHeaders": true})),
                Some(revision),
            );
        }
    }

    /// Processes a host platform event (including network scenario rules).
    pub fn notify_platform(&self, event: PlatformEvent) {
        if event.kind == PlatformEventKind::Network {
            self.evaluate_network_rules(&event);
        }
    }

    /// Waits for an application operation receipt by `operation_id` to reach a terminal state.
    pub fn await_operation(&self, operation_id: &str) -> Result<Receipt, String> {
        let mut guard = lock_unpoisoned(&self.state);
        loop {
            let Some(receipt) = guard.app_receipts.get(operation_id) else {
                return Err("unknown application operation".to_owned());
            };
            if receipt.status != ReceiptStatus::Accepted || guard.phase == ServicePhase::Closed {
                return Ok(receipt.clone());
            }
            guard = self
                .op_cv
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Waits for a runtime operation receipt by `operation_id`.
    pub fn await_runtime(&self, operation_id: &str) -> Result<Receipt, String> {
        self.runtime
            .await_operation(operation_id)
            .map_err(|err| err.message)
    }

    /// Stop admitting requests immediately. Downloads can finish after close,
    /// but a profile commit owns the journal until its final receipt is recorded.
    pub fn close(&self) {
        let mut guard = lock_unpoisoned(&self.state);
        if guard.phase == ServicePhase::Closed {
            return;
        }
        guard.phase = ServicePhase::Closing;
        for op in guard.active_ops.values().filter(|op| !op.committing) {
            op.cancelled.store(true, Ordering::SeqCst);
        }
        guard = self
            .op_cv
            .wait_while(guard, |state| {
                state.active_ops.values().any(|op| op.committing)
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.phase = ServicePhase::Closed;
        drop(guard);
        self.op_cv.notify_all();
        self.link_session.close();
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

        if self.resetting.load(Ordering::SeqCst)
            && ((raw_req.method.starts_with("blob.") && raw_req.method != "blob.read")
                || raw_req.method == "engine.command"
                || raw_req.method == "linkSession.start")
        {
            return serialize_response(&ResponseEnvelope::<Value>::err(
                raw_req.operation_id,
                ApiError::transport(
                    TransportErrorCode::ResetInProgress,
                    "data reset in progress",
                ),
            ));
        }

        if lock_unpoisoned(&self.state).phase != ServicePhase::Open {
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
            ApiMethod::RuntimeCommand(cmd) => {
                self.dispatch_runtime_command(op_id, cmd, request.params)
            }
            ApiMethod::ApplicationCommand(cmd) => {
                self.dispatch_application_command(op_id, cmd, request.params, None)
            }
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
                Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
            },
            QueryMethod::Presentation => match self.presentation() {
                Ok(presentation) => ok_serialized(op_id, &presentation),
                Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
            },
            QueryMethod::RuntimeView => match self.runtime.applied() {
                Some((plan, _)) => match serde_json::from_str::<Value>(plan.payload_json()) {
                    Ok(val) => ResponseEnvelope::ok(op_id, val),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
                },
                None => ResponseEnvelope::ok(op_id, Value::Null),
            },
            QueryMethod::SettingsGet => match self.profiles.export_legacy() {
                Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(val) => ResponseEnvelope::ok(op_id, val),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
                },
                Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
            },
            QueryMethod::ProfileGet => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.profiles.get(&p.profile_id) {
                    Ok(rec) => ok_serialized(
                        op_id,
                        &ProfileGetResponse {
                            metadata: rec.metadata,
                            source: rec.source,
                            revision: rec.revision,
                            digest: rec.digest,
                        },
                    ),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
                }
            }
            QueryMethod::ProfileInspect => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                if let Err(err) = self.profiles.get(&p.profile_id) {
                    return rejected(op_id, ErrorCode::Failed, err.to_string());
                }
                let input = match self.capture_profile_input(Some(&p.profile_id)) {
                    Ok(inp) => inp,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err.to_string()),
                };
                let profiles_dir = self.host.paths().profiles_dir.to_string_lossy();
                let deps = InspectPackageDeps {
                    installed_packages: self.installed_packages.as_deref(),
                    package_lists: self.package_lists.as_ref(),
                };
                match inspect_profile_input_with_options(&input, &profiles_dir, deps) {
                    Ok(inspection) => ok_serialized(op_id, &inspection),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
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
                let app_receipt = lock_unpoisoned(&self.state)
                    .app_receipts
                    .get(&target_id)
                    .cloned();
                match app_receipt.or_else(|| self.runtime.operation(&target_id)) {
                    Some(receipt) => ok_serialized(op_id, &receipt),
                    None => rejected(op_id, ErrorCode::Failed, "unknown operation"),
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
                let (mut cancelled, linked_runtime) = {
                    let mut guard = lock_unpoisoned(&self.state);
                    let linked = guard
                        .app_receipts
                        .get(&target_id)
                        .and_then(|r| r.runtime_operation_id.clone());
                    let is_committing = guard
                        .active_ops
                        .get(&target_id)
                        .is_some_and(|op| op.committing);
                    if is_committing {
                        (false, None)
                    } else {
                        if let Some(op) = guard.active_ops.get(&target_id) {
                            op.cancelled.store(true, Ordering::SeqCst);
                        }
                        let did = cancel_receipt_in_map(&mut guard.app_receipts, &target_id);
                        if did {
                            let _ = self.persist_journal_locked(&mut guard);
                            self.op_cv.notify_all();
                        }
                        (did, linked)
                    }
                };
                if let Some(rt_id) = linked_runtime {
                    cancelled = self.runtime.cancel(&rt_id) || cancelled;
                }
                if !cancelled {
                    cancelled = self.runtime.cancel(&target_id);
                }
                ResponseEnvelope::ok(op_id, Value::Bool(cancelled))
            }
            QueryMethod::AuthoringSnapshot => match self.profiles.authoring_snapshot() {
                Ok(snap) => ok_serialized(op_id, &snap),
                Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
            },
            QueryMethod::AuthoringEvaluate => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    script: String,
                    config: Option<Map<String, Value>>,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                let Some(config) = p.config else {
                    return rejected(op_id, ErrorCode::Failed, "config object is required");
                };
                match evaluate_js_script(&p.script, &config, DEFAULT_JS_TIMEOUT) {
                    Ok(result) => ResponseEnvelope::ok(op_id, json!({ "config": result })),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::AuthoringParseLinks => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    source: String,
                    #[serde(default)]
                    token: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                let source = match self.read_source_param(&p.source, &p.token) {
                    Ok(s) => s,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match decode_links(&source) {
                    Ok(proxies) => ResponseEnvelope::ok(op_id, json!({ "proxies": proxies })),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::AuthoringResourceRead => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    collection: String,
                    #[serde(default)]
                    id: Value,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.read_authoring_resource(&p.collection, &id_string(Some(&p.id))) {
                    Ok(res) => ResponseEnvelope::ok(op_id, res),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::ResourceGet => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    collection: String,
                    #[serde(default)]
                    id: Value,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self
                    .profiles
                    .resource(&p.collection, &id_string(Some(&p.id)))
                {
                    Ok((row, rev)) => {
                        ResponseEnvelope::ok(op_id, json!({ "revision": rev, "declaration": row }))
                    }
                    Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
                }
            }
            QueryMethod::ProviderInspect => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    name: String,
                    #[serde(default, rename = "type")]
                    kind: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.read_provider_resource_bytes(&p.name, &p.kind) {
                    Ok(data) => ok_serialized(op_id, &inspect_resource(&data)),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::ProxyInspect => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    name: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                if p.name.is_empty() {
                    return rejected(op_id, ErrorCode::Failed, "proxy name is required");
                }
                if let Some(inspector) = &self.inspect_proxy {
                    match inspector(&p.name) {
                        Ok(res) => ResponseEnvelope::ok(op_id, Value::Object(res)),
                        Err(err) => rejected(op_id, ErrorCode::Failed, err),
                    }
                } else {
                    ResponseEnvelope::ok(op_id, json!({ "name": p.name }))
                }
            }
            QueryMethod::LinkSessionStart => {
                if let Err(err) = decode_empty_params(params) {
                    return rejected(op_id, ErrorCode::Failed, err);
                }
                match self.link_session.start() {
                    Ok(session) => ok_serialized(op_id, &session),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::LinkSessionGet => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    session_id: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.link_session.get(&p.session_id) {
                    Ok(session) => ok_serialized(op_id, &session),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::LinkSessionStop => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    session_id: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                self.link_session.stop_id(&p.session_id);
                ResponseEnvelope::ok(op_id, Value::Bool(true))
            }
            QueryMethod::IpQualityGet => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    ip: String,
                    #[serde(default)]
                    refresh: bool,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.ip_quality.get(&p.ip, p.refresh) {
                    Ok(res) => ok_serialized(op_id, &res),
                    Err(err) => rejected(op_id, ErrorCode::Failed, err),
                }
            }
            QueryMethod::PlatformRefreshNetwork => {
                if let Err(err) = decode_empty_params(params) {
                    return rejected(op_id, ErrorCode::Failed, err);
                }
                if let Some(refresher) = &self.refresh_network {
                    match refresher() {
                        Ok(()) => ResponseEnvelope::ok(op_id, Value::Bool(true)),
                        Err(err) => rejected(op_id, ErrorCode::Failed, err),
                    }
                } else {
                    ResponseEnvelope::ok(op_id, Value::Bool(true))
                }
            }
            QueryMethod::BlobCreate => match self.blobs.create() {
                Ok(blob) => ok_serialized(op_id, &blob),
                Err(err) => rejected(op_id, err.error_code, err.message),
            },
            QueryMethod::BlobAppend => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    token: String,
                    #[serde(default)]
                    offset: i64,
                    #[serde(default)]
                    data: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.blobs.append(&p.token, p.offset, &p.data) {
                    Ok(blob) => ok_serialized(op_id, &blob),
                    Err(err) => rejected(op_id, err.error_code, err.message),
                }
            }
            QueryMethod::BlobRead => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    token: String,
                    #[serde(default)]
                    offset: i64,
                    #[serde(default)]
                    limit: i64,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.blobs.read(&p.token, p.offset, p.limit) {
                    Ok(resp) => ok_serialized(op_id, &resp),
                    Err(err) => rejected(op_id, err.error_code, err.message),
                }
            }
            QueryMethod::BlobDelete => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    token: String,
                }
                let p: Params = match decode_params(params) {
                    Ok(p) => p,
                    Err(err) => return rejected(op_id, ErrorCode::Failed, err),
                };
                match self.blobs.delete(&p.token) {
                    Ok(()) => ResponseEnvelope::ok(op_id, Value::Bool(true)),
                    Err(err) => rejected(op_id, err.error_code, err.message),
                }
            }
        }
    }

    fn reserve_runtime_op(
        &self,
        op_id: &str,
    ) -> Result<RuntimeOpReservation<'_>, (ErrorCode, &'static str)> {
        let mut guard = lock_unpoisoned(&self.state);
        if self.resetting.load(Ordering::SeqCst) {
            return Err((ErrorCode::Failed, "data reset in progress"));
        }
        if guard.app_receipts.contains_key(op_id) {
            return Err((
                ErrorCode::Failed,
                "operationId belongs to an application command",
            ));
        }
        if !guard.inflight_runtime_ops.insert(op_id.to_owned()) {
            return Err((ErrorCode::Failed, "operationId is already in progress"));
        }
        Ok(RuntimeOpReservation {
            state: &self.state,
            op_id: op_id.to_owned(),
            committed: false,
        })
    }

    fn dispatch_runtime_command(
        &self,
        op_id: String,
        command: RuntimeCommandMethod,
        params: Option<Value>,
    ) -> ResponseEnvelope<Value> {
        let mut reservation = match self.reserve_runtime_op(&op_id) {
            Ok(r) => r,
            Err((code, msg)) => return rejected(op_id, code, msg),
        };
        if let Err(err) = decode_empty_params(params) {
            return rejected(op_id, ErrorCode::Failed, err);
        }

        let rt_snap = self.runtime.snapshot();
        let canonical = crate::runtime_delegate::canonical_runtime_method;
        let mapped_method = canonical(command.as_str(), rt_snap.desired_running);

        if let Some(existing) = self.runtime.operation(&op_id) {
            reservation.mark_committed();
            if existing.method.as_deref().is_none_or(|method| {
                let prior = canonical(method, rt_snap.desired_running);
                if command == RuntimeCommandMethod::Toggle {
                    !matches!(prior, "connect" | "stop")
                } else {
                    prior != mapped_method
                }
            }) {
                return rejected(
                    op_id,
                    ErrorCode::Failed,
                    "operationId reused for a different command",
                );
            }
            return ok_serialized(op_id, &existing);
        }

        if mapped_method == "stop" {
            let _ = self.disable_bootstrap();
        }

        let input = if matches!(mapped_method, "apply" | "connect" | "restart") {
            let captured = match self.capture_profile_input(None) {
                Ok(c) => c,
                Err(err) => return rejected(op_id, ErrorCode::Failed, err.to_string()),
            };
            if (mapped_method == "connect" || rt_snap.desired_running) && captured.profile.is_none()
            {
                return rejected(op_id, ErrorCode::Failed, "no profile selected");
            }
            Some(captured)
        } else {
            None
        };

        let expected_gen = if matches!(
            command,
            RuntimeCommandMethod::Toggle
                | RuntimeCommandMethod::Apply
                | RuntimeCommandMethod::Start
                | RuntimeCommandMethod::Restart
        ) {
            Some(rt_snap.generation)
        } else {
            None
        };

        match self
            .runtime
            .submit_runtime(&op_id, mapped_method, input, expected_gen)
        {
            Ok(receipt) => {
                reservation.mark_committed();
                drop(reservation);
                self.retain_applied_settings();
                self.publish_event();
                ok_serialized(op_id, &receipt)
            }
            Err(err) => rejected(op_id, err.error_code, err.message),
        }
    }

    fn dispatch_application_command(
        &self,
        op_id: String,
        command: ApplicationCommandMethod,
        params: Option<Value>,
        scheduled_revision: Option<u64>,
    ) -> ResponseEnvelope<Value> {
        // Capture `reset_generation` BEFORE checking `resetting` so a concurrent
        // `data.reset` that completes before we acquire `self.state` below is always
        // detected when we re-check both `resetting` and `reset_generation` under lock.
        let start_reset_gen = self.reset_generation.load(Ordering::SeqCst);
        if self.resetting.load(Ordering::SeqCst) {
            return rejected(op_id, ErrorCode::Failed, "data reset in progress");
        }

        // Synchronous `profile.validate` preview mode when explicit `ageSecretKey` key is present.
        if command == ApplicationCommandMethod::ProfileValidate
            && params
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|obj| obj.contains_key("ageSecretKey"))
        {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct PreviewParams {
                #[serde(default)]
                source: String,
                #[serde(default)]
                token: String,
                #[serde(default)]
                age_secret_key: String,
            }
            let p: PreviewParams = match decode_params(params) {
                Ok(p) => p,
                Err(err) => return rejected(op_id, ErrorCode::Failed, err),
            };
            let message = match self.read_source_param(&p.source, &p.token) {
                Ok(src) => {
                    let decoded = if !p.age_secret_key.is_empty() {
                        crate::subscriptions::decode_age_profile(&src, &p.age_secret_key)
                    } else {
                        Ok(src)
                    };
                    match decoded {
                        Ok(plain) => match (self.validate_source)(&plain) {
                            Ok(()) => String::new(),
                            Err(err) => err,
                        },
                        Err(err) => err,
                    }
                }
                Err(err) => err,
            };
            return ResponseEnvelope::ok(op_id, json!({ "message": message }));
        }

        // `engine.command` routes directly through RuntimeDelegate (matching Go `api.go`).
        if command == ApplicationCommandMethod::EngineCommand {
            let mut reservation = match self.reserve_runtime_op(&op_id) {
                Ok(r) => r,
                Err((code, msg)) => return rejected(op_id, code, msg),
            };
            let cmd: EngineCommand = match decode_params(params) {
                Ok(c) => c,
                Err(err) => return rejected(op_id, ErrorCode::Failed, err),
            };
            return match self.runtime.submit_engine_command(&op_id, cmd) {
                Ok(receipt) => {
                    reservation.mark_committed();
                    ok_serialized(op_id, &receipt)
                }
                Err(err) => rejected(op_id, err.error_code, err.message),
            };
        }

        if self.runtime.operation(&op_id).is_some() {
            return rejected(
                op_id,
                ErrorCode::Failed,
                "operationId belongs to a runtime command",
            );
        }

        let params_obj = match params {
            None => Value::Object(Map::new()),
            Some(v) if v.is_object() => v,
            Some(_) => {
                return rejected(
                    op_id,
                    ErrorCode::Failed,
                    "command parameters must be an object",
                );
            }
        };

        let fingerprint_json = match request_fingerprint_json(command.as_str(), &params_obj) {
            Ok(bytes) => bytes,
            Err(err) => return rejected(op_id, ErrorCode::Failed, err),
        };
        let fingerprint = go_json_sha256_hex(&fingerprint_json);

        // Check idempotency / conflict under lock and persist initial `accepted` receipt
        // before publishing it in memory so a journal persistence error never strands `op_id`.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut guard = lock_unpoisoned(&self.state);
            if guard.phase != ServicePhase::Open {
                return rejected(op_id, ErrorCode::Closed, "backend closed");
            }
            if self.resetting.load(Ordering::SeqCst)
                || self.reset_generation.load(Ordering::SeqCst) != start_reset_gen
            {
                return rejected(op_id, ErrorCode::Failed, "data reset in progress");
            }
            if guard.inflight_runtime_ops.contains(&op_id)
                || guard.known_runtime_ops.contains(&op_id)
            {
                return rejected(
                    op_id,
                    ErrorCode::Failed,
                    "operationId belongs to a runtime command",
                );
            }
            if let Some(existing) = guard.app_receipts.get(&op_id) {
                if existing.method.as_deref() != Some(command.as_str())
                    || !fingerprint_matches_go_or_raw(
                        existing.fingerprint.as_deref(),
                        &fingerprint_json,
                    )
                {
                    return rejected(
                        op_id,
                        ErrorCode::Failed,
                        "operationId reused for a different command",
                    );
                }
                return ok_serialized(op_id, existing);
            }
            let mut accepted = Receipt::accepted(&op_id, command.as_str());
            accepted.fingerprint = Some(fingerprint.clone());
            let mut next_receipts = guard.app_receipts.clone();
            let mut next_order = guard.app_receipt_order.clone();
            record_receipt(&mut next_receipts, &mut next_order, accepted);
            let mut next_journal = guard.journal.clone();
            next_journal.receipts = next_order
                .iter()
                .filter_map(|id| next_receipts.get(id).cloned())
                .collect();
            if let Err(err) = self.store.save_journal(&next_journal) {
                return rejected(op_id, ErrorCode::Failed, err.to_string());
            }
            guard.app_receipts = next_receipts;
            guard.app_receipt_order = next_order;
            guard.journal = next_journal;
            guard.active_ops.insert(
                op_id.clone(),
                ActiveOpControl {
                    cancelled: Arc::clone(&cancel_flag),
                    committing: false,
                },
            );
        }

        let active = ActiveOperation {
            service: self,
            id: &op_id,
            cancelled: cancel_flag,
            reset_generation: start_reset_gen,
        };
        let outcome =
            self.perform_application_command(command, params_obj, &active, scheduled_revision);
        let mut final_receipt = match outcome {
            Ok(mut r) => {
                r.operation_id = op_id.clone();
                r.fingerprint = Some(fingerprint);
                r.method = Some(command.as_str().to_owned());
                r.status = ReceiptStatus::Succeeded;
                r
            }
            Err(fail) => {
                let mut err_msg = fail.message;
                if err_msg.len() > 2048 {
                    let mut end = 2048;
                    while end > 0 && !err_msg.is_char_boundary(end) {
                        end -= 1;
                    }
                    err_msg.truncate(end);
                }
                let mut r = Receipt::accepted(&op_id, command.as_str());
                r.fingerprint = Some(fingerprint);
                r.status = ReceiptStatus::Failed;
                r.error = Some(err_msg);
                r.error_code = Some(fail.error_code);
                r.error_details = fail.details;
                r
            }
        };

        {
            let mut guard = lock_unpoisoned(&self.state);
            // Only irreversible commits can finalize during shutdown. A late
            // download must never overwrite a reopened service's journal.
            let may_finalize = match guard.phase {
                ServicePhase::Open => true,
                ServicePhase::Closing => {
                    guard.active_ops.get(&op_id).is_some_and(|op| op.committing)
                }
                ServicePhase::Closed => false,
            };
            if !may_finalize {
                return rejected(op_id.clone(), ErrorCode::Closed, "backend closed");
            }
            if let Some(existing) = guard.app_receipts.get(&op_id)
                && existing.status == ReceiptStatus::Cancelled
            {
                // Preserve already-committed `Cancelled` state rather than overwriting
                // it with the result of a racing operation.
                final_receipt = existing.clone();
            } else {
                let mut next_receipts = guard.app_receipts.clone();
                let mut next_order = guard.app_receipt_order.clone();
                record_receipt(&mut next_receipts, &mut next_order, final_receipt.clone());
                let mut next_journal = guard.journal.clone();
                next_journal.receipts = next_order
                    .iter()
                    .filter_map(|id| next_receipts.get(id).cloned())
                    .collect();
                if self.store.save_journal(&next_journal).is_ok() {
                    guard.app_receipts = next_receipts;
                    guard.app_receipt_order = next_order;
                    guard.journal = next_journal;
                } else {
                    final_receipt.status = ReceiptStatus::Failed;
                    final_receipt.error_code = Some(ErrorCode::Failed);
                    final_receipt.error = Some("application journal commit failed".to_owned());
                    let state = &mut *guard;
                    record_receipt(
                        &mut state.app_receipts,
                        &mut state.app_receipt_order,
                        final_receipt.clone(),
                    );
                    state.journal.receipts = state
                        .app_receipt_order
                        .iter()
                        .filter_map(|id| state.app_receipts.get(id).cloned())
                        .collect();
                }
            }
        }
        drop(active);
        self.publish_event();
        ok_serialized(op_id, &final_receipt)
    }

    fn perform_application_command(
        &self,
        command: ApplicationCommandMethod,
        params: Value,
        active: &ActiveOperation<'_>,
        scheduled_revision: Option<u64>,
    ) -> Result<Receipt, CommandFailure> {
        let op_id = active.id;
        let cancel_flag = &active.cancelled;
        let start_reset_gen = active.reset_generation;
        let mut result = Receipt::accepted(op_id, command.as_str());
        let mut should_apply = false;

        match command {
            ApplicationCommandMethod::SettingsPatch => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    patch: Option<Map<String, Value>>,
                    #[serde(default)]
                    expected_revision: u64,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let Some(patch) = p.patch else {
                    return Err(CommandFailure::failed("settings patch is required"));
                };
                let close_before =
                    app_close_connections(self.profiles.setting("appSetting").as_ref());
                let _read = active.begin_commit()?;
                let ownership_changed =
                    self.patch_settings_with_ownership_change(&patch, p.expected_revision)?;
                should_apply = ownership_changed;

                for (key, val) in &patch {
                    match key.as_str() {
                        "patchClashConfig" | "vpnProps" | "networkProps" | "overrideDns"
                        | "scriptProps" | "currentProfileId" | "excludeSSIDs" | "networkRules" => {
                            should_apply = true;
                        }
                        "appSetting" => {
                            if let Some(fields) = val.as_object() {
                                for field in
                                    ["overrideNetworkSettings", "testUrl", "closeConnections"]
                                {
                                    if fields.contains_key(field) {
                                        should_apply = true;
                                    }
                                }
                                if fields.contains_key("ownedSettings") {
                                    self.customize_for_selection()?;
                                    let close_after = app_close_connections(
                                        self.profiles.setting("appSetting").as_ref(),
                                    );
                                    if close_after != close_before {
                                        should_apply = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            ApplicationCommandMethod::ProfilePut => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    metadata: Option<Map<String, Value>>,
                    source: Option<String>,
                    #[serde(default)]
                    expected_revision: u64,
                    #[serde(default)]
                    select: bool,
                }
                let mut p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let Some(mut metadata) = p.metadata else {
                    return Err(CommandFailure::failed("profile metadata is required"));
                };
                if p.source.is_none()
                    && metadata.get("type").and_then(Value::as_str) == Some("custom")
                    && p.expected_revision == 0
                {
                    p.source = Some("{}".to_owned());
                    metadata.insert("autoUpdate".to_owned(), Value::Bool(false));
                }
                let id = match metadata.get("id").and_then(Value::as_str) {
                    Some(existing) if !existing.is_empty() => existing.to_owned(),
                    _ => {
                        let generated = self.clock.now().timestamp_millis().to_string();
                        metadata.insert("id".to_owned(), Value::String(generated.clone()));
                        generated
                    }
                };
                let metadata_keys: Vec<String> = metadata.keys().cloned().collect();
                let _read = active.begin_commit()?;
                let record = if let Some(source) = &p.source {
                    metadata.insert(
                        "lastUpdateDate".to_owned(),
                        Value::String(self.clock.now().to_rfc3339()),
                    );
                    if p.expected_revision == 0 {
                        apply_default_profile_metadata(&mut metadata);
                    }
                    self.profiles.put(metadata, source, p.expected_revision)?
                } else {
                    self.profiles
                        .update_metadata(&id, metadata, p.expected_revision)?
                };
                result.profile_id = Some(id.clone());
                result.revision = Some(record.revision);

                if p.select {
                    let mut sel = Map::new();
                    sel.insert("currentProfileId".to_owned(), Value::String(id));
                    self.patch_settings(&sel, 0)?;
                    self.customize_for_selection()?;
                    should_apply = true;
                } else if self.is_current(&id) || self.current_uses_profile(&id) {
                    if p.source.is_some() {
                        should_apply = true;
                    } else {
                        for key in metadata_keys {
                            if matches!(
                                key.as_str(),
                                "selectedMap"
                                    | "overrideData"
                                    | "overrides"
                                    | "extendType"
                                    | "scriptId"
                                    | "matchTarget"
                                    | "type"
                                    | "providerHeaders"
                                    | "label"
                            ) {
                                should_apply = true;
                            }
                        }
                    }
                }
            }
            ApplicationCommandMethod::ProfileDelete => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: String,
                    #[serde(default)]
                    expected_revision: u64,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let uses = self.current_uses_profile(&p.profile_id);
                let mut stop_op_id: Option<String> = None;
                let _read = active.begin_commit()?;
                let changed = self.profiles.delete_with_selection(
                    &p.profile_id,
                    p.expected_revision,
                    Some(|| {
                        self.disable_bootstrap()?;
                        let rt_id = runtime_op_id(op_id);
                        let receipt = self
                            .runtime
                            .submit_runtime(&rt_id, "stop", None, None)
                            .map_err(|err| StorageError::Backend(err.message))?;
                        stop_op_id = Some(receipt.operation_id);
                        Ok(())
                    }),
                )?;
                result.profile_id = Some(p.profile_id);
                result.runtime_operation_id = stop_op_id;
                self.customize_for_selection()?;
                if result.runtime_operation_id.is_some() {
                    result.revision = Some(self.profiles.revision());
                    return Ok(result);
                }
                should_apply = changed || uses;
            }
            ApplicationCommandMethod::ProfileSelect => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: Option<String>,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let _read = active.begin_commit()?;
                if let Some(pid) = &p.profile_id {
                    let record = self.profiles.get(pid)?;
                    result.profile_id = Some(pid.clone());
                    self.customize_for_profile(&record.metadata, false, true)?;
                }
                let mut patch = Map::new();
                patch.insert(
                    "currentProfileId".to_owned(),
                    match &p.profile_id {
                        Some(pid) => Value::String(pid.clone()),
                        None => Value::Null,
                    },
                );
                self.patch_settings(&patch, 0)?;
                if p.profile_id.is_none() {
                    self.customize_for_selection()?;
                }
                should_apply = true;
            }
            ApplicationCommandMethod::ProfileReorder => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_ids: Vec<String>,
                    #[serde(default)]
                    expected_revision: u64,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let _read = active.begin_commit()?;
                self.profiles.reorder(&p.profile_ids, p.expected_revision)?;
            }
            ApplicationCommandMethod::ProfileValidate => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    source: String,
                    #[serde(default)]
                    token: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let source = if !p.token.is_empty() {
                    let bytes = self.blobs.read_all_bounded(&p.token, MAX_PROFILE_BYTES)?;
                    String::from_utf8(bytes)
                        .map_err(|_| CommandFailure::failed("profile must be UTF-8"))?
                } else {
                    p.source
                };
                (self.validate_source)(&source).map_err(|msg| CommandFailure {
                    message: msg,
                    error_code: ErrorCode::ProfileInvalid,
                    details: BTreeMap::new(),
                })?;
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::ProfileExport => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let record = self.profiles.get(&p.profile_id)?;
                if record.metadata.get("type").and_then(Value::as_str) == Some("custom") {
                    let blob = self.render_profile(&p.profile_id, false, "")?;
                    result.blob = Some(blob);
                    result.profile_id = Some(p.profile_id);
                    result.revision = Some(record.revision);
                    return Ok(result);
                }
                let blob = self.blobs.create()?;
                let size = self
                    .blobs
                    .write_all(&blob.token, record.source.as_bytes())?;
                result.blob = Some(BlobRef {
                    token: blob.token,
                    size,
                });
                result.profile_id = Some(p.profile_id);
                result.revision = Some(record.revision);
                return Ok(result);
            }
            ApplicationCommandMethod::ProfileRender => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: String,
                    #[serde(default)]
                    counts_only: bool,
                    #[serde(default)]
                    format: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let blob = self.render_profile(&p.profile_id, p.counts_only, &p.format)?;
                result.blob = Some(blob);
                result.profile_id = Some(p.profile_id);
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::ProfileImportFile => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    age_secret_key: String,
                    #[serde(default)]
                    token: String,
                    metadata: Option<Map<String, Value>>,
                    #[serde(default)]
                    select: bool,
                    #[serde(default)]
                    expected_revision: u64,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let Some(mut metadata) = p.metadata else {
                    return Err(CommandFailure::failed("profile metadata is required"));
                };
                let bytes = self.blobs.read_all_bounded(&p.token, MAX_PROFILE_BYTES)?;
                let raw_source = String::from_utf8(bytes)
                    .map_err(|_| CommandFailure::failed("source must be bounded UTF-8"))?;
                let source = if !p.age_secret_key.is_empty() {
                    let decoded =
                        crate::subscriptions::decode_age_profile(&raw_source, &p.age_secret_key)
                            .map_err(CommandFailure::failed)?;
                    metadata.insert("ageSecretKey".to_owned(), Value::String(p.age_secret_key));
                    decoded
                } else {
                    raw_source
                };
                let nested = json!({
                    "metadata": metadata,
                    "source": source,
                    "select": p.select,
                    "expectedRevision": p.expected_revision,
                });
                return self.perform_application_command(
                    ApplicationCommandMethod::ProfilePut,
                    nested,
                    active,
                    None,
                );
            }
            ApplicationCommandMethod::ProfileImportUrl => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    metadata: Option<Map<String, Value>>,
                    #[serde(default)]
                    select: bool,
                    #[serde(default)]
                    device_headers: Option<bool>,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let Some(mut metadata) = p.metadata else {
                    return Err(CommandFailure::failed("profile metadata is required"));
                };
                let id = match metadata.get("id").and_then(Value::as_str) {
                    Some(existing) if !existing.is_empty() => existing.to_owned(),
                    _ => {
                        let generated = new_id("profile");
                        metadata.insert("id".to_owned(), Value::String(generated.clone()));
                        generated
                    }
                };
                apply_default_profile_metadata(&mut metadata);
                let send_headers = self.device_headers_requested(p.device_headers);
                let check_alive = || -> Result<(), crate::subscriptions::SubscriptionError> {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return Err(crate::subscriptions::SubscriptionError {
                            message: "operation cancelled".to_owned(),
                            error_code: ErrorCode::Cancelled,
                            details: BTreeMap::new(),
                        });
                    }
                    if self.reset_generation.load(Ordering::SeqCst) != start_reset_gen {
                        return Err(crate::subscriptions::SubscriptionError::failed(
                            "operation invalidated by data reset",
                        ));
                    }
                    Ok(())
                };
                let record = self.subscriptions.import_with_commit(
                    metadata,
                    send_headers,
                    Some(Arc::clone(cancel_flag)),
                    check_alive,
                    |meta, src, expected_rev| {
                        let _read = active.begin_commit()?;
                        self.profiles
                            .put(meta, src, expected_rev)
                            .map_err(Into::into)
                    },
                )?;
                let _read = self.reset_barrier.read().unwrap_or_else(|e| e.into_inner());
                check_alive()?;
                result.profile_id = Some(id.clone());
                result.revision = Some(record.revision);
                self.customize_for_profile(&record.metadata, true, p.select)?;
                if p.select {
                    let mut patch = Map::new();
                    patch.insert("currentProfileId".to_owned(), Value::String(id));
                    self.patch_settings(&patch, 0)?;
                    should_apply = true;
                }
            }
            ApplicationCommandMethod::SubscriptionRefresh
            | ApplicationCommandMethod::SubscriptionUpdate => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    profile_id: String,
                    #[serde(default)]
                    device_headers: Option<bool>,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let send_headers = self.device_headers_requested(p.device_headers);
                let check_alive = || -> Result<(), crate::subscriptions::SubscriptionError> {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return Err(crate::subscriptions::SubscriptionError {
                            message: "operation cancelled".to_owned(),
                            error_code: ErrorCode::Cancelled,
                            details: BTreeMap::new(),
                        });
                    }
                    if self.reset_generation.load(Ordering::SeqCst) != start_reset_gen {
                        return Err(crate::subscriptions::SubscriptionError::failed(
                            "operation invalidated by data reset",
                        ));
                    }
                    Ok(())
                };
                let record = self.subscriptions.update_with_commit(
                    &p.profile_id,
                    send_headers,
                    scheduled_revision,
                    Some(Arc::clone(cancel_flag)),
                    check_alive,
                    |meta, src, expected_rev| {
                        let _read = active.begin_commit()?;
                        self.profiles
                            .put(meta, src, expected_rev)
                            .map_err(Into::into)
                    },
                )?;
                let _read = self.reset_barrier.read().unwrap_or_else(|e| e.into_inner());
                check_alive()?;
                let _ = self.check_notices(self.clock.now());
                if self.is_current(&p.profile_id) {
                    self.customize_for_profile(&record.metadata, false, false)?;
                }
                result.profile_id = Some(p.profile_id.clone());
                result.revision = Some(record.revision);
                if self.is_current(&p.profile_id) || self.current_uses_profile(&p.profile_id) {
                    should_apply = true;
                }
            }
            ApplicationCommandMethod::ProxySelect => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    group: String,
                    #[serde(default)]
                    proxy: String,
                    #[serde(default)]
                    reset: bool,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                if p.group.is_empty() || (!p.reset && p.proxy.is_empty()) {
                    return Err(CommandFailure::failed("group and proxy are required"));
                }
                let id = self
                    .profiles
                    .setting("currentProfileId")
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                if id.is_empty() {
                    return Err(CommandFailure::failed("no active profile"));
                }
                let _read = active.begin_commit()?;
                for attempt in 0..8 {
                    let record = self.profiles.metadata(&id)?;
                    let mut selected = extract_string_map(record.metadata.get("selectedMap"));
                    if p.reset {
                        selected.remove(&p.group);
                    } else {
                        selected.insert(p.group.clone(), p.proxy.clone());
                    }
                    let mut patch = Map::new();
                    patch.insert(
                        "selectedMap".to_owned(),
                        serde_json::to_value(&selected).unwrap_or_else(|_| json!({})),
                    );
                    match self.profiles.update_metadata(&id, patch, record.revision) {
                        Ok(_) => break,
                        Err(StorageError::Conflict { .. }) if attempt < 7 => continue,
                        Err(err) => return Err(err.into()),
                    }
                }
                should_apply = self.is_current(&id);
            }
            ApplicationCommandMethod::NodeRestart | ApplicationCommandMethod::NodeReselect => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    name: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                if p.name.is_empty() {
                    return Err(CommandFailure::failed("node name is required"));
                }
                let res = if command == ApplicationCommandMethod::NodeRestart {
                    self.runtime.restart_node(&p.name)
                } else {
                    self.runtime.reselect_node(&p.name)
                };
                res.map_err(|err| CommandFailure {
                    message: err.message,
                    error_code: err.error_code,
                    details: BTreeMap::new(),
                })?;
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::AuthoringReplace => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    expected_revision: Option<u64>,
                    collections: Option<Value>,
                    #[serde(default)]
                    profiles: Vec<Map<String, Value>>,
                    #[serde(default)]
                    deleted_profile_ids: Vec<String>,
                    #[serde(default)]
                    token: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let Some(expected) = p.expected_revision else {
                    return Err(CommandFailure::failed("expectedRevision is required"));
                };
                let cols = if !p.token.is_empty() {
                    if p.collections.is_some() {
                        return Err(CommandFailure::failed("specify collections or token"));
                    }
                    let raw = self.blobs.read_all_bounded(&p.token, MAX_CATALOG_BYTES)?;
                    let val: Value = serde_json::from_slice(&raw)
                        .map_err(|err| CommandFailure::failed(err.to_string()))?;
                    collections_from_value(Some(&val))
                        .map_err(|err| CommandFailure::failed(err.to_string()))?
                } else {
                    let Some(val) = p.collections else {
                        return Err(CommandFailure::failed("authoring collections are required"));
                    };
                    collections_from_value(Some(&val))
                        .map_err(|err| CommandFailure::failed(err.to_string()))?
                };
                let mut stop_op_id: Option<String> = None;
                let _read = active.begin_commit()?;
                self.profiles.replace_authoring_transaction(
                    cols,
                    &p.profiles,
                    &p.deleted_profile_ids,
                    expected,
                    Some(|| {
                        self.disable_bootstrap()?;
                        let rt_id = runtime_op_id(op_id);
                        let receipt = self
                            .runtime
                            .submit_runtime(&rt_id, "stop", None, None)
                            .map_err(|err| StorageError::Backend(err.message))?;
                        stop_op_id = Some(receipt.operation_id);
                        Ok(())
                    }),
                )?;
                result.revision = Some(expected + 1);
                if stop_op_id.is_some() {
                    result.runtime_operation_id = stop_op_id;
                    return Ok(result);
                }
                should_apply = true;
            }
            ApplicationCommandMethod::AuthoringImport => {
                let imported = self.import_authoring(params, active)?;
                let pid = imported.profile_id.clone().unwrap_or_default();
                result = imported;
                should_apply = self.is_current(&pid);
            }
            ApplicationCommandMethod::AuthoringCopyProxy => {
                return self.copy_proxy(params, active);
            }
            ApplicationCommandMethod::ResourcePut
            | ApplicationCommandMethod::ResourceRefresh
            | ApplicationCommandMethod::AuthoringResourceUpdate => {
                result = self.resource_mutation(command, params, active)?;
                should_apply = true;
            }
            ApplicationCommandMethod::ProviderExport
            | ApplicationCommandMethod::AuthoringResourceExport => {
                return self.export_resource(command, params, op_id);
            }
            ApplicationCommandMethod::StorageClearCache
            | ApplicationCommandMethod::StorageCollect
            | ApplicationCommandMethod::ProfileClearCache => {
                return self.cache_command(command, params, op_id);
            }
            ApplicationCommandMethod::BackupExport => {
                #[derive(Deserialize, Default)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    password: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let profiles_dir = self
                    .store
                    .storage_dir()
                    .map(|_| self.host.paths().profiles_dir.as_path());
                let blob = export_backup(&self.profiles, &self.blobs, profiles_dir, &p.password)?;
                result.blob = Some(blob);
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::BackupRestore => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    token: String,
                    #[serde(default)]
                    only_profiles: bool,
                    #[serde(default)]
                    replace: bool,
                    #[serde(default)]
                    password: String,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let profiles_dir = self
                    .store
                    .storage_dir()
                    .map(|_| self.host.paths().profiles_dir.as_path());
                let _read = active.begin_commit()?;
                restore_backup(
                    &self.profiles,
                    &self.blobs,
                    profiles_dir,
                    &p.token,
                    p.only_profiles,
                    p.replace,
                    &p.password,
                )?;
                let captured = self.capture_profile_input(None)?;
                let rt_snap = self.runtime.snapshot();
                let rt_id = new_id("restore");
                let (method, input) = if captured.profile.is_none() {
                    self.disable_bootstrap()?;
                    ("stop", None)
                } else {
                    ("restart", Some(captured))
                };
                let rt_receipt = self
                    .runtime
                    .submit_runtime(&rt_id, method, input, Some(rt_snap.generation))
                    .map_err(|err| CommandFailure {
                        message: err.message,
                        error_code: err.error_code,
                        details: BTreeMap::new(),
                    })?;
                self.retain_applied_settings();
                result.runtime_operation_id = Some(rt_receipt.operation_id);
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::UiDetach => {
                decode_empty_params(Some(params)).map_err(CommandFailure::failed)?;
                let seq = self.ui_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                self.runtime
                    .set_ui_session(false, seq)
                    .map_err(|err| CommandFailure::failed(err.message))?;
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::UiAttach => {
                #[derive(Deserialize, Default)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Params {
                    #[serde(default)]
                    restore: bool,
                }
                let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
                let seq = self.ui_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                self.runtime
                    .set_ui_session(true, seq)
                    .map_err(|err| CommandFailure::failed(err.message))?;
                let catalog = self.profiles.snapshot();
                let auto_run = catalog
                    .settings
                    .get("appSetting")
                    .and_then(|v| v.get("autoRun"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let rt_snap = self.runtime.snapshot();
                if rt_snap.desired_running {
                    result.revision = Some(catalog.revision);
                    return Ok(result);
                }
                let current_id = catalog
                    .settings
                    .get("currentProfileId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if current_id.is_empty() || self.profiles.get(current_id).is_err() {
                    result.revision = Some(catalog.revision);
                    return Ok(result);
                }
                let captured = self.capture_profile_input(None)?;
                let method = if !auto_run || p.restore {
                    "warm"
                } else {
                    "connect"
                };
                match self.runtime.submit_runtime(
                    &runtime_op_id(op_id),
                    method,
                    Some(captured),
                    Some(rt_snap.generation),
                ) {
                    Ok(rt_receipt) => {
                        result.runtime_operation_id = Some(rt_receipt.operation_id);
                    }
                    Err(err) if err.error_code == ErrorCode::Superseded => {}
                    Err(err) => {
                        return Err(CommandFailure {
                            message: err.message,
                            error_code: err.error_code,
                            details: BTreeMap::new(),
                        });
                    }
                }
                result.revision = Some(self.profiles.revision());
                return Ok(result);
            }
            ApplicationCommandMethod::DataReset => {
                decode_empty_params(Some(params)).map_err(CommandFailure::failed)?;
                if self
                    .resetting
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return Err(CommandFailure::failed("data reset in progress"));
                }
                let reset_res = (|| -> Result<Receipt, CommandFailure> {
                    // Advance reset generation and signal all other in-flight operations
                    // under `self.state` lock so a racing command either gets cancelled here
                    // or observes the incremented generation on registration.
                    let _write_barrier = self
                        .reset_barrier
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    self.enter_irreversible_commit(op_id, cancel_flag, start_reset_gen)?;
                    {
                        let mut guard = lock_unpoisoned(&self.state);
                        self.reset_generation.fetch_add(1, Ordering::SeqCst);
                        let other_ids: Vec<String> = guard
                            .active_ops
                            .keys()
                            .filter(|id| id.as_str() != op_id)
                            .cloned()
                            .collect();
                        for other_id in &other_ids {
                            if let Some(op) = guard.active_ops.get(other_id) {
                                op.cancelled.store(true, Ordering::SeqCst);
                            }
                            let _ = cancel_receipt_in_map(&mut guard.app_receipts, other_id);
                        }
                        if !other_ids.is_empty() {
                            let _ = self.persist_journal_locked(&mut guard);
                            self.op_cv.notify_all();
                        }
                    }

                    self.disable_bootstrap()?;
                    let rt_receipt = self
                        .runtime
                        .submit_runtime(&runtime_op_id(op_id), "forget", None, None)
                        .map_err(|err| CommandFailure::failed(err.message))?;
                    let completed = self
                        .runtime
                        .await_operation(&rt_receipt.operation_id)
                        .map_err(|err| CommandFailure::failed(err.message))?;
                    if completed.status != ReceiptStatus::Succeeded {
                        return Err(CommandFailure::failed(
                            completed
                                .error
                                .unwrap_or_else(|| "forget failed".to_owned()),
                        ));
                    }
                    self.profiles.reset()?;
                    self.clear_profile_artifacts()?;
                    self.link_session.close();
                    self.ip_quality.clear();
                    self.blobs.clear_all()?;
                    {
                        let mut guard = lock_unpoisoned(&self.state);
                        guard.journal.subscription_notices.clear();
                        guard.known_runtime_ops.clear();
                        guard.known_runtime_op_order.clear();
                        self.persist_journal_locked(&mut guard)?;
                    }
                    self.profiles.collect_sources()?;
                    let mut r = Receipt::accepted(op_id, "data.reset");
                    r.runtime_operation_id = Some(rt_receipt.operation_id);
                    r.revision = Some(self.profiles.revision());
                    Ok(r)
                })();
                self.resetting.store(false, Ordering::SeqCst);
                return reset_res;
            }
            ApplicationCommandMethod::EngineCommand => {
                // Handled directly before application journal entry.
                return Err(CommandFailure::failed("engine.command already handled"));
            }
        }

        if should_apply {
            let rt_receipt = self.apply_current(&runtime_op_id(op_id), false)?;
            result.runtime_operation_id = Some(rt_receipt.operation_id);
            self.retain_applied_settings();
        }
        if result.revision.is_none() || result.revision == Some(0) {
            result.revision = Some(self.profiles.revision());
        }
        Ok(result)
    }

    /// Atomically verifies that `op_id` has not been cancelled or invalidated by a
    /// concurrent `data.reset` and marks it as entering irreversible profile commit
    /// so `operation.cancel` can no longer return `true` once persistence begins.
    fn enter_irreversible_commit(
        &self,
        op_id: &str,
        cancel_flag: &Arc<AtomicBool>,
        start_reset_gen: u64,
    ) -> Result<(), crate::subscriptions::SubscriptionError> {
        let mut guard = lock_unpoisoned(&self.state);
        if guard.phase != ServicePhase::Open
            || cancel_flag.load(Ordering::SeqCst)
            || guard
                .app_receipts
                .get(op_id)
                .is_some_and(|r| r.status == ReceiptStatus::Cancelled)
        {
            return Err(crate::subscriptions::SubscriptionError {
                message: "operation cancelled".to_owned(),
                error_code: ErrorCode::Cancelled,
                details: BTreeMap::new(),
            });
        }
        if self.reset_generation.load(Ordering::SeqCst) != start_reset_gen {
            return Err(crate::subscriptions::SubscriptionError::failed(
                "operation invalidated by data reset",
            ));
        }
        if let Some(op) = guard.active_ops.get_mut(op_id) {
            op.committing = true;
        }
        Ok(())
    }

    fn clear_profile_artifacts(&self) -> Result<(), CommandFailure> {
        if self.store.storage_dir().is_none() {
            return Ok(());
        }
        let providers_dir = self.host.paths().profiles_dir.join("providers");
        match std::fs::remove_dir_all(&providers_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CommandFailure::failed(format!(
                "clear provider artifacts: {err}"
            ))),
        }
    }

    fn apply_current(&self, rt_op_id: &str, connect: bool) -> Result<Receipt, CommandFailure> {
        if self.resetting.load(Ordering::SeqCst) {
            return Err(CommandFailure::failed("data reset in progress"));
        }
        let rt_snap = self.runtime.snapshot();
        let captured = self.capture_profile_input(None)?;
        let (method, input) = if captured.profile.is_none() && rt_snap.desired_running {
            self.disable_bootstrap()?;
            ("stop", None)
        } else if connect {
            ("connect", Some(captured))
        } else {
            ("apply", Some(captured))
        };
        self.runtime
            .submit_runtime(rt_op_id, method, input, Some(rt_snap.generation))
            .map_err(|err| CommandFailure {
                message: err.message,
                error_code: err.error_code,
                details: BTreeMap::new(),
            })
    }

    fn capture_profile_input(
        &self,
        override_profile_id: Option<&str>,
    ) -> Result<CompileInput, StorageError> {
        capture_profile_input_from(&self.profiles, self.host.as_ref(), override_profile_id)
    }

    fn render_profile(
        &self,
        id: &str,
        counts_only: bool,
        format: &str,
    ) -> Result<BlobRef, CommandFailure> {
        if !format.is_empty() && format != "yaml" {
            return Err(CommandFailure::failed("unsupported profile render format"));
        }
        if counts_only && !format.is_empty() {
            return Err(CommandFailure::failed(
                "counts do not support a render format",
            ));
        }
        let input = self.capture_profile_input(Some(id))?;
        let profiles_dir = self.host.paths().profiles_dir.to_string_lossy();
        let deps = InspectPackageDeps {
            installed_packages: self.installed_packages.as_deref(),
            package_lists: self.package_lists.as_ref(),
        };
        let config = build_profile_config_with_options(&input, &profiles_dir, deps)
            .map_err(CommandFailure::failed)?;
        let value = if counts_only {
            let count = |k: &str| config.get(k).and_then(Value::as_array).map_or(0, Vec::len);
            json!({
                "groups": count("proxy-groups"),
                "proxies": count("proxies"),
                "rules": count("rules"),
            })
        } else {
            Value::Object(config)
        };
        let data = if format == "yaml" {
            render_yaml_from_json(&value).into_bytes()
        } else {
            serde_json::to_vec(&value).map_err(|err| CommandFailure::failed(err.to_string()))?
        };
        let blob = self.blobs.create()?;
        let size = match self.blobs.write_all(&blob.token, &data) {
            Ok(sz) => sz,
            Err(err) => {
                let _ = self.blobs.delete(&blob.token);
                return Err(err.into());
            }
        };
        Ok(BlobRef {
            token: blob.token,
            size,
        })
    }

    fn resource_mutation(
        &self,
        command: ApplicationCommandMethod,
        params: Value,
        active: &ActiveOperation<'_>,
    ) -> Result<Receipt, CommandFailure> {
        let op_id = active.id;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Params {
            #[serde(default)]
            collection: String,
            #[serde(default)]
            id: Value,
            expected_revision: Option<u64>,
            content: Option<String>,
            content_base64: Option<String>,
            #[serde(default)]
            token: String,
        }
        let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
        let id = id_string(Some(&p.id));
        let (row, rev) = self.profiles.resource(&p.collection, &id)?;
        if let Some(expected) = p.expected_revision
            && rev != expected
        {
            return Err(CommandFailure::conflict("profile revision changed"));
        }
        if command != ApplicationCommandMethod::AuthoringResourceUpdate
            && p.expected_revision.is_none()
        {
            return Err(CommandFailure::failed("expectedRevision is required"));
        }

        let (data, is_binary) = match command {
            ApplicationCommandMethod::ResourceRefresh
            | ApplicationCommandMethod::AuthoringResourceUpdate => {
                let address = field_str(&row, "url");
                let parsed = Url::parse(address)
                    .map_err(|_| CommandFailure::failed("resource URL must be HTTP(S)"))?;
                if parsed.host_str().is_none() || !matches!(parsed.scheme(), "http" | "https") {
                    return Err(CommandFailure::failed("resource URL must be HTTP(S)"));
                }
                let mut headers = BTreeMap::new();
                headers.insert(
                    "User-Agent".to_owned(),
                    self.subscriptions.user_agent().to_owned(),
                );
                let resp = self
                    .subscriptions
                    .client()
                    .get(&HttpRequest {
                        url: address.to_owned(),
                        headers,
                        timeout: Duration::from_secs(120),
                        max_body_bytes: MAX_PROFILE_BYTES,
                    })
                    .map_err(|err| CommandFailure::failed(err.to_string()))?;
                if resp.status == 206 {
                    return Err(CommandFailure::failed(
                        "resource returned a partial response",
                    ));
                }
                if !(200..300).contains(&resp.status) {
                    return Err(CommandFailure::failed(format!(
                        "resource HTTP status {}",
                        resp.status
                    )));
                }
                let bin = p.collection == "clashProviders" && field_str(&row, "format") == "mrs";
                (resp.body, bin)
            }
            ApplicationCommandMethod::ResourcePut => {
                let mut choices = 0usize;
                let mut bytes = Vec::new();
                let mut bin = false;
                if let Some(content) = p.content {
                    choices += 1;
                    bytes = content.into_bytes();
                }
                if let Some(b64) = p.content_base64 {
                    choices += 1;
                    bytes = STANDARD
                        .decode(&b64)
                        .map_err(|err| CommandFailure::failed(err.to_string()))?;
                    bin = true;
                }
                if !p.token.is_empty() {
                    choices += 1;
                    bytes = self.blobs.read_all_bounded(&p.token, MAX_PROFILE_BYTES)?;
                    bin = p.collection == "clashProviders" && field_str(&row, "format") == "mrs";
                }
                if choices != 1 {
                    return Err(CommandFailure::failed(
                        "one resource content or token is required",
                    ));
                }
                (bytes, bin)
            }
            _ => return Err(CommandFailure::failed("unsupported resource mutation")),
        };

        if data.len() > MAX_PROFILE_BYTES {
            return Err(CommandFailure::failed("resource exceeds size limit"));
        }
        if !is_binary && std::str::from_utf8(&data).is_err() {
            return Err(CommandFailure::failed("resource must be UTF-8"));
        }

        let mut patch = AuthoringObject::new();
        patch.insert(
            "lastUpdateTime".to_owned(),
            Value::String(self.clock.now().to_rfc3339()),
        );
        if is_binary {
            if p.collection != "clashProviders" {
                return Err(CommandFailure::failed(
                    "binary content is only supported for rule providers",
                ));
            }
            patch.insert(
                "contentBase64".to_owned(),
                Value::String(STANDARD.encode(&data)),
            );
            patch.insert("content".to_owned(), Value::Null);
        } else {
            let text = String::from_utf8(data.clone())
                .map_err(|_| CommandFailure::failed("resource must be UTF-8"))?;
            patch.insert("content".to_owned(), Value::String(text));
            patch.insert("contentBase64".to_owned(), Value::Null);
        }

        if p.collection == "clashProviders" {
            let (info, _) = compile_rules(&data, false).map_err(CommandFailure::failed)?;
            patch.insert("behavior".to_owned(), Value::String(info.behavior));
            patch.insert("format".to_owned(), Value::String(info.format));
            patch.insert(
                "contentBase64".to_owned(),
                Value::String(STANDARD.encode(&data)),
            );
            patch.insert("content".to_owned(), Value::Null);
        }

        if p.collection == "iconSets" {
            let parsed: Value = serde_json::from_slice(&data)
                .map_err(|_| CommandFailure::failed("invalid icon set"))?;
            let icons = match parsed {
                Value::Array(arr) => arr,
                Value::Object(mut obj) => match obj.remove("icons") {
                    Some(Value::Array(arr)) => arr,
                    _ => return Err(CommandFailure::failed("invalid icon set")),
                },
                _ => return Err(CommandFailure::failed("invalid icon set")),
            };
            for icon in &icons {
                let Some(obj) = icon.as_object() else {
                    return Err(CommandFailure::failed("invalid icon declaration"));
                };
                if field_str(obj, "name").trim().is_empty()
                    || field_str(obj, "url").trim().is_empty()
                {
                    return Err(CommandFailure::failed("invalid icon declaration"));
                }
            }
            patch.insert("icons".to_owned(), Value::Array(icons));
        }

        let _read = active.begin_commit()?;
        self.profiles.put_resource(&p.collection, &id, patch, rev)?;
        let mut receipt = Receipt::accepted(op_id, command.as_str());
        receipt.revision = Some(rev + 1);
        Ok(receipt)
    }

    fn export_resource(
        &self,
        command: ApplicationCommandMethod,
        params: Value,
        op_id: &str,
    ) -> Result<Receipt, CommandFailure> {
        let (mut data, as_text) = if command == ApplicationCommandMethod::ProviderExport {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct Params {
                #[serde(default)]
                name: String,
                #[serde(default, rename = "type")]
                kind: String,
                #[serde(default)]
                as_text: bool,
            }
            let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
            let bytes = self
                .read_provider_resource_bytes(&p.name, &p.kind)
                .map_err(CommandFailure::failed)?;
            (bytes, p.as_text)
        } else {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct Params {
                #[serde(default)]
                collection: String,
                #[serde(default)]
                id: Value,
                #[serde(default)]
                as_text: bool,
            }
            let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
            let (row, _) = self
                .profiles
                .resource(&p.collection, &id_string(Some(&p.id)))?;
            let bytes =
                saved_resource_bytes(&row, &p.collection).map_err(CommandFailure::failed)?;
            if bytes.is_empty() && !field_str(&row, "url").is_empty() {
                return Err(CommandFailure::failed(
                    "resource has no saved content; update it before exporting",
                ));
            }
            (bytes, p.as_text)
        };

        if as_text {
            data = dump_rules(&data).map_err(CommandFailure::failed)?;
        }
        if data.len() > MAX_RESOURCE_BYTES {
            return Err(CommandFailure::failed("resource exceeds 16 MiB limit"));
        }
        let blob = self.blobs.create()?;
        let size = match self.blobs.write_all(&blob.token, &data) {
            Ok(sz) => sz,
            Err(err) => {
                let _ = self.blobs.delete(&blob.token);
                return Err(err.into());
            }
        };
        let mut receipt = Receipt::accepted(op_id, command.as_str());
        receipt.blob = Some(BlobRef {
            token: blob.token,
            size,
        });
        Ok(receipt)
    }

    fn cache_command(
        &self,
        command: ApplicationCommandMethod,
        params: Value,
        op_id: &str,
    ) -> Result<Receipt, CommandFailure> {
        let (effect, payload) = if command == ApplicationCommandMethod::ProfileClearCache {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct Params {
                #[serde(default)]
                profile_id: String,
            }
            let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
            let _ = self.profiles.get(&p.profile_id)?;
            ("cache.clear", json!({ "profileId": p.profile_id }))
        } else {
            decode_empty_params(Some(params)).map_err(CommandFailure::failed)?;
            let name = if command == ApplicationCommandMethod::StorageCollect {
                "cache.collect"
            } else {
                "cache.clear"
            };
            (name, json!({}))
        };

        let rt_receipt = self
            .runtime
            .submit_engine_command(
                &runtime_op_id(op_id),
                EngineCommand {
                    method: effect.to_owned(),
                    params: Some(payload),
                },
            )
            .map_err(|err| CommandFailure::failed(err.message))?;
        let completed = self
            .runtime
            .await_operation(&rt_receipt.operation_id)
            .map_err(|err| CommandFailure::failed(err.message))?;
        if completed.status != ReceiptStatus::Succeeded {
            return Err(CommandFailure::failed(
                completed
                    .error
                    .unwrap_or_else(|| "cache command failed".to_owned()),
            ));
        }
        if command == ApplicationCommandMethod::StorageCollect {
            self.profiles.collect_sources()?;
        }
        let mut receipt = Receipt::accepted(op_id, command.as_str());
        receipt.runtime_operation_id = Some(rt_receipt.operation_id);
        receipt.revision = Some(self.profiles.revision());
        Ok(receipt)
    }

    fn copy_proxy(
        &self,
        params: Value,
        active: &ActiveOperation<'_>,
    ) -> Result<Receipt, CommandFailure> {
        let op_id = active.id;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Params {
            #[serde(default)]
            name: String,
        }
        let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
        if p.name.is_empty() || p.name.len() > 1024 {
            return Err(CommandFailure::failed("proxy name required"));
        }
        let Some(reader) = &self.read_proxy_definition else {
            return Err(CommandFailure::failed("proxy definitions unavailable"));
        };
        let mut definition = reader(&p.name).map_err(CommandFailure::failed)?;
        if definition.is_empty() {
            return Err(CommandFailure::failed("proxy definition unavailable"));
        }
        let mut snapshot = self.profiles.authoring_snapshot()?;
        let comparable = proxy_comparable(&definition);
        let mut taken: BTreeSet<String> = ["DIRECT", "REJECT", "GLOBAL", "PASS"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        if let Some(rows) = snapshot.collections.get("customProxies") {
            for row in rows {
                if let Some(existing) = row.get("definition").and_then(Value::as_object) {
                    if proxy_comparable(existing) == comparable {
                        let mut receipt = Receipt::accepted(op_id, "authoring.copyProxy");
                        receipt.revision = Some(snapshot.revision);
                        return Ok(receipt);
                    }
                    if let Some(name) = existing.get("name").and_then(Value::as_str) {
                        taken.insert(name.to_owned());
                    }
                }
            }
        }
        if let Some(rows) = snapshot.collections.get("proxyGroups") {
            for row in rows {
                taken.insert(field_str(row, "name").to_owned());
            }
        }
        let chosen = free_name(&p.name, &mut taken);
        definition.insert("name".to_owned(), Value::String(chosen));
        definition.remove("dialer-proxy");

        let mut row = AuthoringObject::new();
        row.insert("id".to_owned(), json!(new_declaration_id()));
        row.insert("definition".to_owned(), Value::Object(definition));
        snapshot
            .collections
            .entry("customProxies".to_owned())
            .or_default()
            .push(row);
        let _read = active.begin_commit()?;
        self.profiles
            .replace_authoring(snapshot.collections, snapshot.revision)?;

        let mut receipt = Receipt::accepted(op_id, "authoring.copyProxy");
        receipt.revision = Some(self.profiles.revision());
        Ok(receipt)
    }

    fn import_authoring(
        &self,
        params: Value,
        active: &ActiveOperation<'_>,
    ) -> Result<Receipt, CommandFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Params {
            #[serde(default)]
            source: String,
            #[serde(default)]
            token: String,
            #[serde(default)]
            age_secret_key: String,
            #[serde(default)]
            profile_id: String,
            #[serde(default)]
            metadata: Option<Map<String, Value>>,
            expected_revision: Option<u64>,
            #[serde(default)]
            select: bool,
            #[serde(default)]
            replace: bool,
            #[serde(default)]
            links: bool,
            #[serde(default)]
            provider_sources: BTreeMap<String, String>,
        }
        let p: Params = decode_params(Some(params)).map_err(CommandFailure::failed)?;
        let Some(expected) = p.expected_revision else {
            return Err(CommandFailure::failed("expectedRevision is required"));
        };
        let snapshot = self.profiles.snapshot();
        if snapshot.revision != expected {
            return Err(CommandFailure::conflict("profile revision changed"));
        }
        let raw_source = self
            .read_source_param(&p.source, &p.token)
            .map_err(CommandFailure::failed)?;
        let source = if !p.age_secret_key.is_empty() {
            crate::subscriptions::decode_age_profile(&raw_source, &p.age_secret_key)
                .map_err(CommandFailure::failed)?
        } else {
            raw_source
        };

        let mut config = if p.links {
            let proxies = decode_links(&source).map_err(CommandFailure::failed)?;
            let names: Vec<Value> = proxies
                .iter()
                .filter_map(|pr| pr.get("name").cloned())
                .collect();
            let values: Vec<Value> = proxies.into_iter().map(Value::Object).collect();
            let mut m = Map::new();
            m.insert("proxies".to_owned(), Value::Array(values));
            m.insert(
                "proxy-groups".to_owned(),
                json!([{ "name": "Proxy", "type": "select", "proxies": names }]),
            );
            m.insert("rules".to_owned(), json!(["MATCH,Proxy"]));
            m
        } else {
            parse_profile_yaml(&source).map_err(CommandFailure::failed)?
        };

        let recognized = [
            "proxies",
            "proxy-groups",
            "rules",
            "proxy-providers",
            "rule-providers",
            "dns",
            "ntp",
            "sniffer",
        ]
        .iter()
        .any(|k| config.contains_key(*k));
        if !recognized {
            return Err(CommandFailure::failed(
                "source contains no custom profile sections",
            ));
        }

        let mut collections: Collections = collections_from_value(snapshot.authoring.as_ref())
            .map_err(|err| CommandFailure::failed(err.to_string()))?;
        collections = normalize_collections(collections);

        let id = if p.profile_id.is_empty() {
            new_id("profile")
        } else {
            p.profile_id
        };
        let mut metadata = Map::new();
        let mut exists = false;
        for record in &snapshot.profiles {
            if record.metadata.get("id").and_then(Value::as_str) == Some(id.as_str()) {
                metadata = record.metadata.clone();
                exists = true;
                break;
            }
        }
        if let Some(patch_meta) = p.metadata {
            for (k, v) in patch_meta {
                if k == "id" && v.as_str() != Some(id.as_str()) {
                    return Err(CommandFailure::failed("profile id is immutable"));
                }
                metadata.insert(k, v);
            }
        }
        metadata.insert("id".to_owned(), Value::String(id.clone()));
        metadata.insert("type".to_owned(), Value::String("custom".to_owned()));
        metadata.insert("autoUpdate".to_owned(), Value::Bool(false));
        metadata
            .entry("label".to_owned())
            .or_insert_with(|| Value::String("Imported".to_owned()));
        apply_default_profile_metadata(&mut metadata);
        if p.replace && exists {
            prune_profile(&mut collections, &id);
        }

        let mut records: Vec<ProfileRecord> = Vec::new();
        let mut profile_labels: BTreeSet<String> = BTreeSet::new();
        let mut provider_by_url: BTreeMap<String, String> = BTreeMap::new();
        let mut rule_labels: BTreeSet<String> = BTreeSet::new();
        let mut rule_by_url: BTreeMap<String, String> = BTreeMap::new();

        for rec in &snapshot.profiles {
            let pid = field_str(&rec.metadata, "id");
            let label = match field_str(&rec.metadata, "label") {
                "" => pid,
                l => l,
            };
            if !(exists && pid == id) {
                profile_labels.insert(label.to_owned());
            }
            if field_str(&rec.metadata, "type") != "custom" {
                let url_str = field_str(&rec.metadata, "url");
                if !url_str.is_empty() {
                    provider_by_url.insert(url_str.to_owned(), label.to_owned());
                }
            }
        }
        if let Some(rows) = collections.get("clashProviders") {
            for row in rows {
                let label = field_str(row, "label");
                rule_labels.insert(label.to_owned());
                let url_str = field_str(row, "url");
                if !url_str.is_empty() {
                    rule_by_url.insert(url_str.to_owned(), label.to_owned());
                }
            }
        }

        let chosen_label = free_name(field_str(&metadata, "label"), &mut profile_labels);
        metadata.insert("label".to_owned(), Value::String(chosen_label));

        let mut provider_names: BTreeMap<String, String> = BTreeMap::new();
        let mut rule_names: BTreeMap<String, String> = BTreeMap::new();
        let mut provider_options = Map::new();

        for section in ["proxy-providers", "rule-providers"] {
            let Some(values) = config.get(section).and_then(Value::as_object) else {
                continue;
            };
            let mut names: Vec<String> = values.keys().cloned().collect();
            names.sort();
            for name in names {
                let def = values
                    .get(&name)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let address = def.get("url").and_then(Value::as_str).unwrap_or("");
                let remote =
                    def.get("type").and_then(Value::as_str) == Some("http") && !address.is_empty();
                let existing_label = if remote {
                    if section == "proxy-providers" {
                        provider_by_url.get(address).cloned()
                    } else {
                        rule_by_url.get(address).cloned()
                    }
                } else {
                    None
                };
                if let Some(lbl) = existing_label {
                    if section == "proxy-providers" {
                        provider_names.insert(name, lbl);
                    } else {
                        rule_names.insert(name, lbl);
                    }
                    continue;
                }
                let label = if section == "proxy-providers" {
                    let lbl = free_name(&name, &mut profile_labels);
                    provider_names.insert(name.clone(), lbl.clone());
                    if remote {
                        provider_by_url.insert(address.to_owned(), lbl.clone());
                    }
                    lbl
                } else {
                    let lbl = free_name(&name, &mut rule_labels);
                    rule_names.insert(name.clone(), lbl.clone());
                    if remote {
                        rule_by_url.insert(address.to_owned(), lbl.clone());
                    }
                    lbl
                };

                let data = if let Some(tok) = p.provider_sources.get(&name)
                    && !tok.is_empty()
                {
                    self.blobs.read_all_bounded(tok, MAX_PROFILE_BYTES)?
                } else if remote {
                    let mut headers = BTreeMap::new();
                    headers.insert(
                        "User-Agent".to_owned(),
                        self.subscriptions.user_agent().to_owned(),
                    );
                    let resp = self
                        .subscriptions
                        .client()
                        .get(&HttpRequest {
                            url: address.to_owned(),
                            headers,
                            timeout: Duration::from_secs(120),
                            max_body_bytes: MAX_PROFILE_BYTES,
                        })
                        .map_err(|err| CommandFailure::failed(err.to_string()))?;
                    if resp.status == 206 {
                        return Err(CommandFailure::failed(
                            "provider returned a partial response",
                        ));
                    }
                    if !(200..300).contains(&resp.status) {
                        return Err(CommandFailure::failed(format!(
                            "provider HTTP status {}",
                            resp.status
                        )));
                    }
                    resp.body
                } else if def.get("type").and_then(Value::as_str) == Some("inline") {
                    let Some(payload) = def.get("payload").and_then(Value::as_array) else {
                        return Err(CommandFailure::failed("inline provider requires payload"));
                    };
                    let key = if section == "proxy-providers" {
                        "proxies"
                    } else {
                        "payload"
                    };
                    let mut wrapper = Map::new();
                    wrapper.insert(key.to_owned(), Value::Array(payload.clone()));
                    serde_json::to_vec(&Value::Object(wrapper))
                        .map_err(|err| CommandFailure::failed(err.to_string()))?
                } else {
                    return Err(CommandFailure::failed(format!(
                        "provider {name} requires an explicit blob source"
                    )));
                };

                if data.len() > MAX_PROFILE_BYTES {
                    return Err(CommandFailure::failed("provider exceeds size limit"));
                }

                if section == "proxy-providers" {
                    let decoded = String::from_utf8(data)
                        .map_err(|_| CommandFailure::failed("provider must be UTF-8"))?;
                    (self.validate_source)(&decoded).map_err(CommandFailure::failed)?;
                    let pid = new_id("provider");
                    let kind = if remote { "url" } else { "file" };
                    let mut m = Map::new();
                    m.insert("id".to_owned(), Value::String(pid));
                    m.insert("label".to_owned(), Value::String(label));
                    m.insert("type".to_owned(), Value::String(kind.to_owned()));
                    m.insert("url".to_owned(), Value::String(address.to_owned()));
                    apply_default_profile_metadata(&mut m);
                    records.push(ProfileRecord {
                        source_missing: false,
                        metadata: m,
                        source: decoded,
                        revision: 0,
                        digest: String::new(),
                    });
                } else {
                    let (info, _) = compile_rules(&data, false).map_err(CommandFailure::failed)?;
                    let mut row = AuthoringObject::new();
                    row.insert("id".to_owned(), json!(new_declaration_id()));
                    row.insert("label".to_owned(), Value::String(label));
                    row.insert("url".to_owned(), Value::String(address.to_owned()));
                    row.insert(
                        "contentBase64".to_owned(),
                        Value::String(STANDARD.encode(&data)),
                    );
                    row.insert("behavior".to_owned(), Value::String(info.behavior));
                    row.insert("format".to_owned(), Value::String(info.format));
                    collections
                        .entry("clashProviders".to_owned())
                        .or_default()
                        .push(row);
                }
            }
            if section == "proxy-providers" {
                for (name, val) in values {
                    let Some(obj) = val.as_object() else {
                        continue;
                    };
                    let mut opts = Map::new();
                    for key in ["health-check", "filter", "exclude-filter", "override"] {
                        if let Some(v) = obj.get(key)
                            && !v.is_null()
                        {
                            opts.insert(key.to_owned(), v.clone());
                        }
                    }
                    if !opts.is_empty()
                        && let Some(mapped) = provider_names.get(name)
                    {
                        provider_options.insert(mapped.clone(), Value::Object(opts));
                    }
                }
            }
        }

        let mut taken: BTreeSet<String> = [
            "DIRECT",
            "REJECT",
            "REJECT-DROP",
            "PASS",
            "COMPATIBLE",
            "GLOBAL",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut held: BTreeMap<String, String> = BTreeMap::new();
        let mut proxy_ids: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(rows) = collections.get("customProxies") {
            for row in rows {
                if let Some(def) = row.get("definition").and_then(Value::as_object) {
                    let name = field_str(def, "name").to_owned();
                    taken.insert(name.clone());
                    held.insert(proxy_comparable(def), name.clone());
                    if let Some(id_val) = row.get("id") {
                        proxy_ids.insert(name, id_val.clone());
                    }
                }
            }
        }
        if let Some(rows) = collections.get("proxyGroups") {
            for row in rows {
                taken.insert(field_str(row, "name").to_owned());
            }
        }

        let mut mapping: BTreeMap<String, String> = BTreeMap::new();
        let mut imported_names: Vec<String> = Vec::new();
        let raw_proxies = config
            .get("proxies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for val in &raw_proxies {
            let mut def = val.as_object().cloned().unwrap_or_default();
            let name = field_str(&def, "name").to_owned();
            if name.is_empty() {
                return Err(CommandFailure::failed("imported proxy name is required"));
            }
            let comp = proxy_comparable(&def);
            let actual = if let Some(existing) = held.get(&comp) {
                existing.clone()
            } else {
                let chosen = free_name(&name, &mut taken);
                def.insert("name".to_owned(), Value::String(chosen.clone()));
                def.remove("dialer-proxy");
                let new_id_val = json!(new_declaration_id());
                let mut row = AuthoringObject::new();
                row.insert("id".to_owned(), new_id_val.clone());
                row.insert("definition".to_owned(), Value::Object(def));
                collections
                    .entry("customProxies".to_owned())
                    .or_default()
                    .push(row);
                held.insert(comp, chosen.clone());
                proxy_ids.insert(chosen.clone(), new_id_val);
                chosen
            };
            mapping.entry(name).or_insert_with(|| actual.clone());
            imported_names.push(actual);
        }

        let raw_groups = config
            .get("proxy-groups")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut group_names = Vec::with_capacity(raw_groups.len());
        for val in &raw_groups {
            let name = val
                .as_object()
                .map(|o| field_str(o, "name"))
                .unwrap_or("")
                .to_owned();
            let actual = free_name(&name, &mut taken);
            mapping.entry(name).or_insert_with(|| actual.clone());
            group_names.push(actual);
        }

        let rename_one = |name: &str| -> String {
            mapping
                .get(name)
                .cloned()
                .unwrap_or_else(|| name.to_owned())
        };
        let rename_list = |val: Option<&Value>, names: &BTreeMap<String, String>| -> Value {
            let mut out = Vec::new();
            let mut seen = BTreeSet::new();
            if let Some(arr) = val.and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        let mapped = names.get(s).map(String::as_str).unwrap_or(s);
                        if seen.insert(mapped.to_owned()) {
                            out.push(Value::String(mapped.to_owned()));
                        }
                    }
                }
            }
            Value::Array(out)
        };

        let mut dialer_rows = Vec::new();
        for (i, val) in raw_proxies.iter().enumerate() {
            if let Some(target) = val
                .as_object()
                .and_then(|o| o.get("dialer-proxy"))
                .and_then(Value::as_str)
                && !target.is_empty()
                && let Some(pid_val) = proxy_ids.get(&imported_names[i])
            {
                let mut row = AuthoringObject::new();
                row.insert("profileId".to_owned(), Value::String(id.clone()));
                row.insert("proxyId".to_owned(), pid_val.clone());
                row.insert("target".to_owned(), Value::String(rename_one(target)));
                dialer_rows.push(row);
            }
        }
        if !dialer_rows.is_empty() {
            let mut incoming = Collections::new();
            incoming.insert("proxyDialers".to_owned(), dialer_rows);
            collections = merge_collections(collections, incoming);
        }

        for (i, val) in raw_groups.iter().enumerate() {
            let mut group = val.as_object().cloned().unwrap_or_default();
            group.insert("name".to_owned(), Value::String(group_names[i].clone()));
            group.insert("id".to_owned(), json!(new_declaration_id()));
            group.insert("profileId".to_owned(), Value::String(id.clone()));
            let renamed_proxies = rename_list(group.get("proxies"), &mapping);
            group.insert("proxies".to_owned(), renamed_proxies);
            let renamed_use = rename_list(group.get("use"), &provider_names);
            group.insert("use".to_owned(), renamed_use);
            for key in ["default-selected", "empty-fallback"] {
                if let Some(v) = group.get(key).and_then(Value::as_str)
                    && !v.is_empty()
                {
                    let renamed = rename_one(v);
                    group.insert(key.to_owned(), Value::String(renamed));
                }
            }
            if let Some(pos_map) = group.get("use-position").and_then(Value::as_object) {
                let mut positions = Map::new();
                for (name, pos) in pos_map {
                    let mapped = provider_names.get(name).unwrap_or(name);
                    positions.insert(mapped.clone(), pos.clone());
                }
                if !positions.is_empty() {
                    group.insert("use-position".to_owned(), Value::Object(positions));
                }
            }
            collections
                .entry("proxyGroups".to_owned())
                .or_default()
                .push(group);
        }

        if let Some(raw_rules) = config.get("rules").and_then(Value::as_array) {
            for val in raw_rules {
                let line = val.as_str().unwrap_or("");
                let mut row =
                    parse_rule(line).map_err(|err| CommandFailure::failed(err.to_string()))?;
                row.insert("id".to_owned(), json!(new_declaration_id()));
                row.insert("profileId".to_owned(), Value::String(id.clone()));
                let target = field_str(&row, "ruleTarget").to_owned();
                if !target.is_empty() && !is_builtin(&target) {
                    row.insert("ruleTarget".to_owned(), Value::String(rename_one(&target)));
                }
                let provider = field_str(&row, "ruleProvider").to_owned();
                if !provider.is_empty()
                    && let Some(mapped) = rule_names.get(&provider)
                {
                    row.insert("ruleProvider".to_owned(), Value::String(mapped.clone()));
                }
                if !rule_names.is_empty()
                    && matches!(
                        rule_action(&row).as_str(),
                        "AND" | "OR" | "NOT" | "SUB-RULE"
                    )
                {
                    let content = field_str(&row, "content").to_owned();
                    if !content.is_empty() {
                        let rewritten = rename_logical_rule_set_refs(&content, &rule_names);
                        row.insert("content".to_owned(), Value::String(rewritten));
                    }
                }
                collections.entry("rules".to_owned()).or_default().push(row);
            }
        }

        let mut overrides = Map::new();
        overrides.insert(
            "proxy-providers".to_owned(),
            Value::Object(provider_options),
        );
        for section in ["dns", "ntp", "sniffer"] {
            if let Some(val) = config.get(section) {
                overrides.insert(section.to_owned(), val.clone());
                if let Some(obj) = val.as_object() {
                    overrides.insert(
                        format!("{section}-override-keys"),
                        Value::Array(import_override_keys(section, obj)),
                    );
                }
            }
        }
        let renamed_overrides = rename_references(Value::Object(overrides), &mapping, &rule_names);
        metadata.insert("overrides".to_owned(), renamed_overrides);

        for key in [
            "proxies",
            "proxy-groups",
            "proxy-providers",
            "rule-providers",
            "rules",
            "dns",
            "ntp",
            "sniffer",
        ] {
            config.remove(key);
        }
        metadata.insert("customConfig".to_owned(), Value::Object(config));

        records.push(ProfileRecord {
            source_missing: false,
            metadata,
            source: "{}".to_owned(),
            revision: 0,
            digest: String::new(),
        });

        let selected = p.select.then_some(id.as_str());
        let _read = active.begin_commit()?;
        self.profiles
            .import_authoring(records, collections, snapshot.revision, selected)?;

        let mut receipt = Receipt::accepted("", "authoring.import");
        receipt.profile_id = Some(id);
        receipt.revision = Some(snapshot.revision + 1);
        Ok(receipt)
    }

    fn read_source_param(&self, source: &str, token: &str) -> Result<String, String> {
        if !source.is_empty() && !token.is_empty() {
            return Err("specify source or token".to_owned());
        }
        let text = if !token.is_empty() {
            let bytes = self
                .blobs
                .read_all_bounded(token, MAX_PROFILE_BYTES)
                .map_err(|err| err.message)?;
            String::from_utf8(bytes).map_err(|_| "source must be bounded UTF-8".to_owned())?
        } else {
            source.to_owned()
        };
        if text.len() > MAX_PROFILE_BYTES {
            return Err("source must be bounded UTF-8".to_owned());
        }
        Ok(text)
    }

    fn read_provider_resource_bytes(&self, name: &str, kind: &str) -> Result<Vec<u8>, String> {
        if name.trim().is_empty() || name.len() > 1024 || name.contains('\0') {
            return Err("provider name is required and must contain 1..1024 bytes".to_owned());
        }
        if kind != "proxy" && kind != "rule" {
            return Err("provider type must be proxy or rule".to_owned());
        }
        let Some(reader) = &self.read_provider_resource else {
            return Err("provider resource reader is unavailable".to_owned());
        };
        let data = reader(name, kind)?;
        if data.len() > MAX_RESOURCE_BYTES {
            return Err("provider resource exceeds 16 MiB limit".to_owned());
        }
        Ok(data)
    }

    fn read_authoring_resource(&self, collection: &str, id: &str) -> Result<Value, String> {
        let (row, _) = self
            .profiles
            .resource(collection, id)
            .map_err(|err| err.to_string())?;
        let data = saved_resource_bytes(&row, collection)?;
        let mut out = Map::new();
        out.insert(
            "contentBase64".to_owned(),
            Value::String(STANDARD.encode(&data)),
        );
        out.insert("size".to_owned(), json!(data.len()));
        let last = field_str(&row, "lastUpdateTime");
        if !last.is_empty() {
            out.insert("lastModified".to_owned(), Value::String(last.to_owned()));
        }
        Ok(Value::Object(out))
    }

    fn patch_settings(
        &self,
        patch: &Map<String, Value>,
        expected: u64,
    ) -> Result<(), StorageError> {
        let _ = self.patch_settings_with_ownership_change(patch, expected)?;
        Ok(())
    }

    fn patch_settings_with_ownership_change(
        &self,
        patch: &Map<String, Value>,
        expected: u64,
    ) -> Result<bool, StorageError> {
        for _ in 0..8 {
            let snapshot = self.profiles.snapshot();
            let revision = snapshot.revision;
            if expected != 0 && revision != expected {
                return Err(StorageError::Conflict {
                    expected,
                    actual: revision,
                });
            }
            match self.profiles.update_settings(patch, revision) {
                Ok(()) => {
                    let Some(raw_app) = patch.get("appSetting") else {
                        return Ok(false);
                    };
                    let before = snapshot.settings.get("appSetting");
                    let after_val = self.profiles.setting("appSetting");
                    let after = after_val.as_ref();
                    if runtime_ownership_differs(before, after) {
                        return Ok(true);
                    }
                    if let Some(fields) = raw_app.as_object()
                        && !fields.contains_key("ownedSettings")
                    {
                        return Ok(false);
                    }
                    let (applied, pending) = self.runtime.runtime_inputs();
                    for candidate in [applied, pending].into_iter().flatten() {
                        let candidate_app =
                            candidate.get("settings").and_then(|s| s.get("appSetting"));
                        if runtime_ownership_differs(candidate_app, after) {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
                Err(StorageError::Conflict { .. }) if expected == 0 => continue,
                Err(err) => return Err(err),
            }
        }
        Err(StorageError::Conflict {
            expected,
            actual: self.profiles.revision(),
        })
    }

    fn customize_for_profile(
        &self,
        metadata: &Map<String, Value>,
        is_new: bool,
        selecting: bool,
    ) -> Result<(), StorageError> {
        let id = metadata.get("id").and_then(Value::as_str).unwrap_or("");
        if selecting || self.is_current(id) {
            customize_settings(&self.profiles, metadata, is_new, selecting)?;
        }
        Ok(())
    }

    fn customize_for_selection(&self) -> Result<(), StorageError> {
        let id = self
            .profiles
            .setting("currentProfileId")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        if id.is_empty() {
            return customize_settings(&self.profiles, &Map::new(), false, false);
        }
        match self.profiles.get(&id) {
            Ok(rec) => customize_settings(&self.profiles, &rec.metadata, false, false),
            Err(_) => Ok(()),
        }
    }

    fn is_current(&self, id: &str) -> bool {
        !id.is_empty()
            && self
                .profiles
                .setting("currentProfileId")
                .and_then(|v| v.as_str().map(str::to_owned))
                .as_deref()
                == Some(id)
    }

    fn current_uses_profile(&self, id: &str) -> bool {
        let snapshot = self.profiles.snapshot();
        let current = snapshot
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if current.is_empty() || current == id {
            return false;
        }
        let mut label = String::new();
        let mut is_custom = false;
        for record in &snapshot.profiles {
            let pid = field_str(&record.metadata, "id");
            if pid == id {
                let raw_label = field_str(&record.metadata, "label");
                label = if raw_label.is_empty() {
                    id.to_owned()
                } else {
                    raw_label.to_owned()
                };
            }
            if pid == current {
                is_custom = field_str(&record.metadata, "type") == "custom";
            }
        }
        if !is_custom || label.is_empty() {
            return false;
        }
        let Ok(cols) = collections_from_value(snapshot.authoring.as_ref()) else {
            return false;
        };
        let Some(groups) = cols.get("proxyGroups") else {
            return false;
        };
        for row in scoped(groups, current) {
            if row.get("include-all-providers").and_then(Value::as_bool) == Some(true)
                || row.get("include-all").and_then(Value::as_bool) == Some(true)
            {
                return true;
            }
            if let Some(arr) = row.get("use").and_then(Value::as_array)
                && arr.iter().any(|v| v.as_str() == Some(label.as_str()))
            {
                return true;
            }
        }
        false
    }

    fn device_headers_requested(&self, requested: Option<bool>) -> bool {
        if !requested.unwrap_or(true) {
            return false;
        }
        self.profiles
            .setting("sendDeviceHeaders")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    fn disable_bootstrap(&self) -> Result<(), StorageError> {
        let mut guard = lock_unpoisoned(&self.state);
        guard.journal.legacy_resume = false;
        guard.journal.bootstrap_complete = true;
        self.persist_journal_locked(&mut guard)
    }

    fn persist_journal_locked(&self, guard: &mut ServiceState) -> Result<(), StorageError> {
        if guard.phase == ServicePhase::Closed {
            return Err(StorageError::Backend("backend closed".to_owned()));
        }
        guard.journal.receipts = guard
            .app_receipt_order
            .iter()
            .filter_map(|id| guard.app_receipts.get(id).cloned())
            .collect();
        self.store.save_journal(&guard.journal)
    }

    fn publish_event(&self) {
        if self.runtime.publish_catalog(self.profiles.revision()) {
            return;
        }
        let seq = self.event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let event = BackendEvent {
            api_version: API_VERSION,
            seq,
            runtime: self.runtime.snapshot(),
            catalog_revision: self.profiles.revision(),
            resync_required: false,
        };
        if let Ok(encoded) = serde_json::to_vec(&event) {
            self.host.emit_event(&encoded);
        }
    }

    fn evaluate_network_rules(&self, event: &PlatformEvent) {
        if !event.available {
            return;
        }
        let transport = event
            .transport
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if transport.is_empty() || transport == "none" {
            return;
        }
        let ssid = event.ssid.as_deref().unwrap_or("");
        let scope = event.scope.as_deref().unwrap_or("");
        let key = format!("{transport}|{ssid}|{scope}");
        {
            let mut last = lock_unpoisoned(&self.last_network_rule_key);
            if *last == key {
                return;
            }
            *last = key;
        }
        let catalog = self.profiles.snapshot();
        let Some(rules_val) = catalog.settings.get("networkRules") else {
            return;
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Rule {
            #[serde(default)]
            enabled: bool,
            #[serde(default)]
            transport: String,
            #[serde(default)]
            ssid: String,
            #[serde(default)]
            action: String,
            #[serde(default)]
            profile_id: String,
            #[serde(default)]
            group: String,
            #[serde(default)]
            proxy: String,
        }
        let Ok(rules) = serde_json::from_value::<Vec<Rule>>(rules_val.clone()) else {
            return;
        };
        let current_profile_id = catalog
            .settings
            .get("currentProfileId")
            .and_then(Value::as_str)
            .unwrap_or("");

        for rule in rules {
            if !rule.enabled {
                continue;
            }
            let rt = rule.transport.trim().to_ascii_lowercase();
            if !rt.is_empty() && rt != "any" && rt != transport {
                continue;
            }
            if !rule.ssid.is_empty() && rule.ssid != ssid {
                continue;
            }
            match rule.action.trim().to_ascii_lowercase().as_str() {
                "profile" => {
                    let target = rule.profile_id.trim();
                    if target.is_empty() || target == current_profile_id {
                        return;
                    }
                    let _ = self.handle_request(RequestEnvelope {
                        api_version: API_VERSION,
                        operation_id: new_id("scheduled"),
                        method: ApiMethod::ApplicationCommand(
                            ApplicationCommandMethod::ProfileSelect,
                        ),
                        params: Some(json!({ "profileId": target })),
                    });
                    return;
                }
                "proxy" => {
                    if rule.profile_id != current_profile_id {
                        continue;
                    }
                    let group = rule.group.trim();
                    let proxy = rule.proxy.trim();
                    if group.is_empty() || proxy.is_empty() {
                        return;
                    }
                    let _ = self.handle_request(RequestEnvelope {
                        api_version: API_VERSION,
                        operation_id: new_id("scheduled"),
                        method: ApiMethod::ApplicationCommand(
                            ApplicationCommandMethod::ProxySelect,
                        ),
                        params: Some(json!({ "group": group, "proxy": proxy })),
                    });
                    return;
                }
                _ => {}
            }
        }
    }
}

fn saved_resource_bytes(row: &AuthoringObject, collection: &str) -> Result<Vec<u8>, String> {
    let mut data = if let Some(encoded) = row
        .get("contentBase64")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let max_encoded = MAX_RESOURCE_BYTES.div_ceil(3) * 4;
        if encoded.len() > max_encoded {
            return Err("resource exceeds 16 MiB limit".to_owned());
        }
        STANDARD
            .decode(encoded)
            .map_err(|err| format!("invalid base64 resource: {err}"))?
    } else {
        field_str(row, "content").as_bytes().to_vec()
    };

    if collection == "iconSets"
        && data.is_empty()
        && let Some(icons_val) = row.get("icons")
        && !icons_val.is_null()
    {
        data = serde_json::to_vec(icons_val).map_err(|err| err.to_string())?;
    }
    if data.len() > MAX_RESOURCE_BYTES {
        return Err("resource exceeds 16 MiB limit".to_owned());
    }
    Ok(data)
}

fn presentation_uses_global(rules: &[String], sub_rules: &BTreeMap<String, Vec<String>>) -> bool {
    let mut pending: Vec<String> = rules.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(line) = pending.pop() {
        let Ok(rule) = parse_rule(&line) else {
            continue;
        };
        if rule_action(&rule) == "SUB-RULE" {
            let name = field_str(&rule, "subRule").to_owned();
            if seen.insert(name.clone())
                && let Some(children) = sub_rules.get(&name)
            {
                pending.extend(children.iter().cloned());
            }
        } else if field_str(&rule, "ruleTarget") == "GLOBAL" {
            return true;
        }
    }
    false
}

fn rename_references(
    value: Value,
    mapping: &BTreeMap<String, String>,
    rule_names: &BTreeMap<String, String>,
) -> Value {
    match value {
        Value::String(s) => {
            if let Some(mapped) = mapping.get(&s) {
                return Value::String(mapped.clone());
            }
            let s = replace_hash_proxy_ref(&s, mapping);
            let s = replace_rule_set_refs(&s, rule_names);
            Value::String(s)
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, entry) in map {
                let renamed_key = match rename_references(Value::String(k), mapping, rule_names) {
                    Value::String(s) => s,
                    _ => String::new(),
                };
                out.insert(renamed_key, rename_references(entry, mapping, rule_names));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|entry| rename_references(entry, mapping, rule_names))
                .collect(),
        ),
        other => other,
    }
}

/// Replaces the exact proxy/group name in a DNS server fragment (`...#Name` or `...#Name&...`)
/// in a single lookup so prefix collisions (`A` vs `AB`) and chained renames cannot occur.
fn replace_hash_proxy_ref(s: &str, mapping: &BTreeMap<String, String>) -> String {
    if mapping.is_empty() {
        return s.to_owned();
    }
    let Some((prefix, fragment)) = s.split_once('#') else {
        return s.to_owned();
    };
    if let Some(mapped) = mapping.get(fragment) {
        return format!("{prefix}#{mapped}");
    }
    if let Some((name, query)) = fragment.split_once('&')
        && let Some(mapped) = mapping.get(name)
    {
        return format!("{prefix}#{mapped}&{query}");
    }
    s.to_owned()
}

/// Replaces exact rule-set names in `rule-set:<name>` / `rule-set:<n1>,<n2>` expressions
/// in a single pass so prefix collisions (`A` vs `AB`) and chained renames cannot occur.
fn replace_rule_set_refs(s: &str, rule_names: &BTreeMap<String, String>) -> String {
    if rule_names.is_empty() || !s.contains("rule-set:") {
        return s.to_owned();
    }
    let map_token = |token: &str| -> String {
        let trimmed = token.trim();
        let leading = token.len() - token.trim_start().len();
        let trailing = token.len() - token.trim_end().len();
        let mapped = if let Some(inner) = trimmed.strip_prefix("rule-set:") {
            rule_names
                .get(inner)
                .map(|new_name| format!("rule-set:{new_name}"))
        } else {
            rule_names.get(trimmed).cloned()
        };
        match mapped {
            Some(new_val) => format!(
                "{}{}{}",
                &token[..leading],
                new_val,
                &token[token.len() - trailing..]
            ),
            None => token.to_owned(),
        }
    };
    if let Some(rest) = s.strip_prefix("rule-set:") {
        let replaced: Vec<String> = rest.split(',').map(map_token).collect();
        return format!("rule-set:{}", replaced.join(","));
    }
    let replaced: Vec<String> = s
        .split(',')
        .map(|part| {
            let trimmed = part.trim();
            if trimmed.starts_with("rule-set:") {
                map_token(part)
            } else {
                part.to_owned()
            }
        })
        .collect();
    replaced.join(",")
}

/// Rewrites exact `RULE-SET,<name>` references inside logical rule expressions
/// (`AND`, `OR`, `NOT`, `SUB-RULE`) in a single pass so prefix collisions (`ads` vs `ads_extra`)
/// and chained renames cannot occur.
fn rename_logical_rule_set_refs(content: &str, rule_names: &BTreeMap<String, String>) -> String {
    if rule_names.is_empty() || !content.contains('(') {
        return content.to_owned();
    }
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'(' {
            let ch = content[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        out.push('(');
        i += 1;
        let ws_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&content[ws_start..i]);
        let rest = &content[i..];
        if rest
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("RULE-SET"))
        {
            let after_kw = i + 8;
            let mut comma_pos = after_kw;
            while comma_pos < bytes.len() && bytes[comma_pos].is_ascii_whitespace() {
                comma_pos += 1;
            }
            if comma_pos < bytes.len() && bytes[comma_pos] == b',' {
                out.push_str(&content[i..=comma_pos]);
                i = comma_pos + 1;
                let name_start = i;
                while i < bytes.len() && bytes[i] != b',' && bytes[i] != b')' {
                    i += 1;
                }
                let raw_name = &content[name_start..i];
                let trimmed = raw_name.trim();
                let leading = raw_name.len() - raw_name.trim_start().len();
                let trailing = raw_name.len() - raw_name.trim_end().len();
                if let Some(mapped) = rule_names.get(trimmed) {
                    out.push_str(&raw_name[..leading]);
                    out.push_str(mapped);
                    out.push_str(&raw_name[raw_name.len() - trailing..]);
                } else {
                    out.push_str(raw_name);
                }
            }
        }
    }
    out
}

fn capture_profile_input_from(
    profiles: &ProfileRepository,
    host: &dyn PlatformHost,
    override_profile_id: Option<&str>,
) -> Result<CompileInput, StorageError> {
    for _ in 0..8 {
        let catalog = profiles.snapshot();
        let id = match override_profile_id {
            Some(pid) => pid.to_owned(),
            None => catalog
                .settings
                .get("currentProfileId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        };

        let mut input = CompileInput {
            version: 1,
            catalog_revision: catalog.revision,
            profile: None,
            profiles: BTreeMap::new(),
            settings: catalog.settings.clone(),
            authoring: catalog.authoring.clone(),
            capabilities: CompileCapabilities::from_host(host),
        };

        let mut is_custom = false;
        if !id.is_empty() {
            match profiles.get(&id) {
                Ok(rec) => {
                    is_custom = rec.metadata.get("type").and_then(Value::as_str) == Some("custom");
                    input.profile = Some(RawProfile {
                        id: id.clone(),
                        revision: rec.revision,
                        text: rec.source,
                        metadata: rec.metadata,
                        source_missing: rec.source_missing,
                    });
                }
                Err(err) => {
                    if profiles.revision() != catalog.revision {
                        continue;
                    }
                    if !matches!(err, StorageError::NotFound(_)) {
                        return Err(err);
                    }
                }
            }
        }

        if override_profile_id.is_some() && input.profile.is_none() {
            return Err(StorageError::NotFound(format!("profile {id}")));
        }

        if input.profile.is_some() && is_custom {
            let cols = collections_from_value(catalog.authoring.as_ref())
                .map_err(|err| StorageError::InvalidDocument(err.to_string()))?;
            let mut used = BTreeSet::new();
            let mut all = false;
            if let Some(groups) = cols.get("proxyGroups") {
                for row in scoped(groups, &id) {
                    if let Some(arr) = row.get("use").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                used.insert(s.to_owned());
                            }
                        }
                    }
                    if row.get("include-all-providers").and_then(Value::as_bool) == Some(true)
                        || row.get("include-all").and_then(Value::as_bool) == Some(true)
                    {
                        all = true;
                    }
                }
            }
            for entry in &catalog.profiles {
                let kind = entry
                    .metadata
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = entry
                    .metadata
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let label = entry
                    .metadata
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(key);
                if kind == "custom" || (!all && !used.contains(label)) {
                    continue;
                }
                let rec = profiles.get(key)?;
                input.profiles.insert(
                    key.to_owned(),
                    RawProfile {
                        id: key.to_owned(),
                        revision: rec.revision,
                        text: rec.source,
                        metadata: rec.metadata,
                        source_missing: rec.source_missing,
                    },
                );
            }
        }

        if profiles.revision() != catalog.revision {
            continue;
        }
        return Ok(input);
    }

    Err(StorageError::Conflict {
        expected: 0,
        actual: profiles.revision(),
    })
}

fn runtime_ownership_differs(before: Option<&Value>, after: Option<&Value>) -> bool {
    for key in ["vpn.accessControl", "vpn.appIsolation", "clash.mixed-port"] {
        if setting_owned(before, key) != setting_owned(after, key) {
            return true;
        }
    }
    false
}

fn setting_owned(raw: Option<&Value>, key: &str) -> bool {
    raw.and_then(|v| v.get("ownedSettings"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(key)))
}

fn effective_legacy_utc_offset(tz_name: &str, stored_offset: i32) -> i32 {
    if stored_offset != 0 {
        return stored_offset;
    }
    let trimmed = tz_name.trim();
    let offset_part = trimmed
        .strip_prefix("UTC")
        .or_else(|| trimmed.strip_prefix("GMT"))
        .unwrap_or(trimmed);
    let (sign, rest) = if let Some(r) = offset_part.strip_prefix('+') {
        (1, r)
    } else if let Some(r) = offset_part.strip_prefix('-') {
        (-1, r)
    } else {
        return 0;
    };
    let (hours, mins) = if let Some((h, m)) = rest.split_once(':') {
        let Ok(h) = h.parse::<i32>() else {
            return 0;
        };
        let Ok(m) = m.parse::<i32>() else {
            return 0;
        };
        (h, m)
    } else if let Ok(h) = rest.parse::<i32>() {
        (h, 0)
    } else {
        return 0;
    };
    if hours > 23 || mins > 59 {
        return 0;
    }
    sign * (hours * 3600 + mins * 60)
}

fn app_close_connections(raw: Option<&Value>) -> bool {
    raw.and_then(|v| v.get("closeConnections"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn request_fingerprint_json(method: &str, params: &Value) -> Result<Vec<u8>, String> {
    let Some(obj) = params.as_object() else {
        return Err("command parameters must be an object".to_owned());
    };
    let mut cleaned = obj.clone();
    cleaned.remove("password");
    let canonical = canonicalize_value(&Value::Object(cleaned));
    let pair = Value::Array(vec![Value::String(method.to_owned()), canonical]);
    serde_json::to_vec(&pair).map_err(|err| err.to_string())
}

fn canonicalize_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

fn runtime_op_id(op_id: &str) -> String {
    format!("runtime-{}", sha256_hex(op_id.as_bytes()))
}

fn new_id(prefix: &str) -> String {
    match random_hex(16) {
        Ok(hex_str) => format!("{prefix}-{hex_str}"),
        Err(_) => format!("{prefix}-{}", Utc::now().timestamp_nanos_opt().unwrap_or(0)),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationIdParams {
    operation_id: String,
}

fn decode_operation_id_params(params: Option<Value>) -> Option<String> {
    let raw = params.unwrap_or_else(|| Value::Object(Map::new()));
    let parsed: OperationIdParams = serde_json::from_value(raw).ok()?;
    (!parsed.operation_id.is_empty()).then_some(parsed.operation_id)
}

fn decode_params<T: for<'de> Deserialize<'de>>(params: Option<Value>) -> Result<T, String> {
    let raw = params.unwrap_or_else(|| Value::Object(Map::new()));
    serde_json::from_value(raw).map_err(|err| format!("invalid command parameters: {err}"))
}

fn decode_empty_params(params: Option<Value>) -> Result<(), String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    let _: Empty = decode_params(params)?;
    Ok(())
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

fn rejected(
    op_id: String,
    error_code: ErrorCode,
    message: impl Into<String>,
) -> ResponseEnvelope<Value> {
    ResponseEnvelope::err(op_id, ApiError::rejected(error_code, message))
}

fn ok_serialized<T: serde::Serialize>(op_id: String, value: &T) -> ResponseEnvelope<Value> {
    match serde_json::to_value(value) {
        Ok(encoded) => ResponseEnvelope::ok(op_id, encoded),
        Err(err) => rejected(op_id, ErrorCode::Failed, err.to_string()),
    }
}

fn serialize_response(response: &ResponseEnvelope<Value>) -> Vec<u8> {
    serde_json::to_vec(response).unwrap_or_else(|_| {
        br#"{"apiVersion":1,"operationId":"","error":{"code":"command_rejected","message":"failed to encode response","errorCode":"failed"}}"#.to_vec()
    })
}
