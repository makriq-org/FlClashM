//! Pure-Rust Android backend runtime composition root.
//!
//! Wires together all 6 workspace crates (`flclashm-api`, `flclashm-platform`,
//! `flclashm-compiler`, `flclashm-service`, `flclashm-engine`, `flclashm-coordinator`)
//! without any JNI or Android SDK dependency so the entire Android lifecycle can
//! be exercised by deterministic host integration tests on Linux.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write as _;
use std::net::IpAddr;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use flclashm_api::{
    API_VERSION, EngineCommand, ErrorCode, PlatformEvent, PlatformEventKind, Receipt,
    RuntimeObservation, RuntimeSnapshot, RuntimeState,
};
use flclashm_compiler::{CompileInput, RuntimePlan, TransportKind};
use flclashm_coordinator::{
    Clock, CoordinatorConfig, CoordinatorError, FileCoordinatorStore, PlatformEffects,
    PlatformLifecycleAdapter, ProcessSupervisorConfig, ProcessTransportSupervisor,
    RawRuntimeCommand, RuntimeCoordinator, RuntimeCoordinatorHandle, SystemClock,
};
use flclashm_engine::{
    ConcordEngineAdapter, ConnectionCloseFilter, EngineAdapter, ProbeRequest, ProviderInfo,
    RuleInfo, TunOptions,
};
use flclashm_platform::{
    HostPaths, NetworkSnapshot, NetworkTransport, PlatformError, PlatformHost, ProcessInfo,
    ProcessProtocol, ProcessQuery,
};
use flclashm_service::{
    BackendService, FileStore, HttpClient, HttpRouteDecision, RuntimeDelegate,
    RuntimeDelegateError, RustlsHttpClient, ServiceOptions, Socks5Endpoint, StreamingHttpRequest,
    SubscriptionNotice, SubscriptionNotifier, load_node_service_key,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::broker::{AndroidPlatformBroker, EventCallback, EventSinkHub};
use crate::compiler::{AndroidProfileCompiler, validate_isolated_file};

const DEFAULT_IPV4_ADDRESS: &str = "172.19.0.1/30";
const DEFAULT_IPV6_ADDRESS: &str = "fdfe:dcba:9876::1/126";
const DEFAULT_DNS_ADDRESS: &str = "172.19.0.2";
const DEFAULT_TEST_URL: &str = "https://www.gstatic.com/generate_204";
const PLATFORM_TIMEOUT: Duration = Duration::from_secs(60);
const SERVICE_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TUNNEL_HTTP_TIMEOUT_MS: u64 = 60_000;
const MAX_TUNNEL_HTTP_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_TUNNEL_HTTP_MAX_LEN: usize = 16 << 20;
const MAX_TUNNEL_HTTP_MAX_LEN: usize = 256 << 20;

static TUNNEL_PART_SEQ: AtomicU64 = AtomicU64::new(1);

/// Trusted Android application package names permitted to open the backend.
pub const ALLOWED_BACKEND_PACKAGES: [&str; 8] = [
    "com.makriq.flclash",
    "com.makriq.flclash.dev",
    "com.makriq.flclash.backendtest",
    "com.makriq.flclash.backendcheck",
    "com.makriq.flclash.rust",
    "com.makriq.flclash.rust.dev",
    "com.makriq.flclash.rust.backendtest",
    "com.makriq.flclash.rust.backendcheck",
];

/// Returns deterministic external-transport port offset per Android package flavor
/// so `dev`, `backendtest`, and `rust` builds never collide on loopback ports.
pub fn backend_node_port_offset(package_name: &str) -> i32 {
    match package_name {
        "com.makriq.flclash.dev" => 4096,
        "com.makriq.flclash.backendtest" => 8192,
        "com.makriq.flclash.backendcheck" => 12288,
        "com.makriq.flclash.rust" => 16384,
        "com.makriq.flclash.rust.dev" => 19456,
        "com.makriq.flclash.rust.backendtest" => 22528,
        "com.makriq.flclash.rust.backendcheck" => 25600,
        _ => 0,
    }
}

/// Validates that `home` is an absolute path and `package_name` is an authorized flavor.
pub fn valid_backend_host(home: &str, package_name: &str) -> bool {
    Path::new(home).is_absolute() && ALLOWED_BACKEND_PACKAGES.contains(&package_name)
}

/// Returns the Android-compatible [`HostPaths`] layout rooted directly at `filesDir`
/// so geo databases, Concord, `profiles/`, and `runtimes/` match the existing Go layout.
pub fn android_host_paths(home: impl Into<PathBuf>) -> HostPaths {
    let base = home.into();
    HostPaths {
        data_dir: base.clone(),
        cache_dir: base.join("cache"),
        runtime_dir: base.clone(),
        profiles_dir: base.join("profiles"),
        assets_dir: base,
    }
}

/// Platform callback surface implemented by JNI `TunInterface` on Android
/// and by test doubles on Linux host tests.
pub trait TunCallbackBridge: Send + Sync {
    fn protect(&self, fd: i32);
    fn resolve_process(&self, protocol: i32, source: &str, target: &str, uid: i32) -> String;
    fn connection_owner(&self, protocol: i32, source: &str, target: &str, uid: i32) -> String;
}

/// Production [`PlatformHost`] implementation for Android.
pub struct AndroidPlatformHost {
    paths: HostPaths,
    self_packages: Vec<String>,
    network: Mutex<NetworkSnapshot>,
    events: Arc<EventSinkHub>,
    tun_callbacks: RwLock<Option<Arc<dyn TunCallbackBridge>>>,
    uid_pkg_cache: RwLock<HashMap<u32, String>>,
}

impl std::fmt::Debug for AndroidPlatformHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AndroidPlatformHost")
            .field("paths", &self.paths)
            .field("self_packages", &self.self_packages)
            .finish()
    }
}

impl AndroidPlatformHost {
    /// Creates an Android host bound to the application's private directory layout.
    pub fn new(paths: HostPaths, self_packages: Vec<String>) -> Self {
        Self::with_events(paths, self_packages, Arc::new(EventSinkHub::new()))
    }

    /// Creates an Android host wired to a shared [`EventSinkHub`].
    pub fn with_events(
        paths: HostPaths,
        self_packages: Vec<String>,
        events: Arc<EventSinkHub>,
    ) -> Self {
        Self {
            paths,
            self_packages,
            network: Mutex::new(NetworkSnapshot::default()),
            events,
            tun_callbacks: RwLock::new(None),
            uid_pkg_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Installs or clears the active [`TunCallbackBridge`] (dropping any prior JNI GlobalRef).
    pub fn set_tun_callbacks(&self, callbacks: Option<Arc<dyn TunCallbackBridge>>) {
        let previous = {
            let mut guard = self
                .tun_callbacks
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *guard, callbacks)
        };
        drop(previous);
    }

    /// Updates the cached network snapshot pushed from Android ConnectivityManager.
    pub fn update_network(&self, snapshot: NetworkSnapshot) {
        *self
            .network
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
    }

    fn cache_uid_package(&self, uid: u32, pkg: String) {
        if pkg.is_empty() {
            return;
        }
        let mut cache = self
            .uid_pkg_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() > 1024 {
            cache.clear();
        }
        cache.insert(uid, pkg);
    }
}

impl PlatformHost for AndroidPlatformHost {
    fn platform_name(&self) -> &'static str {
        "android"
    }

    fn protect_socket(&self, fd: i32) -> Result<(), PlatformError> {
        if fd < 0 {
            return Err(PlatformError::InvalidFd(fd));
        }
        let cb = self
            .tun_callbacks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match cb {
            Some(tun) => {
                tun.protect(fd);
                Ok(())
            }
            None => Err(PlatformError::Unsupported(
                "Android VpnService.protect callback is inactive".to_owned(),
            )),
        }
    }

    fn resolve_process(&self, query: &ProcessQuery) -> Result<Option<ProcessInfo>, PlatformError> {
        let cb = self
            .tun_callbacks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(tun) = cb else {
            return Ok(None);
        };
        let protocol = match query.protocol {
            ProcessProtocol::Tcp => 6,
            ProcessProtocol::Udp => 17,
        };
        let src = query.source.to_string();
        let dst = query.destination.to_string();
        let hint_uid = query.uid.map(|u| u as i32).unwrap_or(-1);

        let owner_raw = tun.connection_owner(protocol, &src, &dst, hint_uid);
        if !owner_raw.is_empty()
            && let Ok(parsed) = serde_json::from_str::<Value>(&owner_raw)
        {
            let has_error = parsed
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let is_unknown = parsed
                .get("unknown")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let explicitly_known = parsed.get("known").and_then(Value::as_bool) == Some(true);
            let uid = parsed
                .get("uid")
                .and_then(Value::as_i64)
                .and_then(|u| u32::try_from(u).ok());
            let packages = parsed.get("packages").and_then(Value::as_array);
            if !has_error
                && !is_unknown
                && (explicitly_known || (uid.is_some() && packages.is_some()))
            {
                let package_name = packages
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let (Some(u), Some(pkg)) = (uid, package_name.clone()) {
                    self.cache_uid_package(u, pkg);
                }
                return Ok(Some(ProcessInfo {
                    uid,
                    pid: None,
                    package_name,
                    executable: None,
                }));
            }
        }

        if let Some(uid) = query.uid {
            if let Some(cached) = self
                .uid_pkg_cache
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&uid)
                .cloned()
            {
                return Ok(Some(ProcessInfo {
                    uid: Some(uid),
                    pid: None,
                    package_name: Some(cached),
                    executable: None,
                }));
            }
            let pkg = tun.resolve_process(protocol, &src, &dst, uid as i32);
            if !pkg.is_empty() {
                self.cache_uid_package(uid, pkg.clone());
                return Ok(Some(ProcessInfo {
                    uid: Some(uid),
                    pid: None,
                    package_name: Some(pkg),
                    executable: None,
                }));
            }
        } else if owner_raw.is_empty() {
            let pkg = tun.resolve_process(protocol, &src, &dst, -1);
            if !pkg.is_empty() {
                return Ok(Some(ProcessInfo {
                    uid: None,
                    pid: None,
                    package_name: Some(pkg),
                    executable: None,
                }));
            }
        }
        Ok(None)
    }

    fn paths(&self) -> &HostPaths {
        &self.paths
    }

    fn emit_event(&self, event: &[u8]) {
        if let Ok(value) = serde_json::from_slice::<Value>(event) {
            self.events.emit_message("backend", value);
        }
    }

    fn network_snapshot(&self) -> NetworkSnapshot {
        self.network
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn self_packages(&self) -> &[String] {
        &self.self_packages
    }
}

/// Receives from a one-shot `mpsc` channel without starving a Tokio multi-thread worker.
fn recv_blocking<T>(rx: std::sync::mpsc::Receiver<T>) -> Result<T, std::sync::mpsc::RecvError> {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(|| rx.recv())
    } else {
        rx.recv()
    }
}

/// Bridges [`flclashm_service::RuntimeDelegate`] to the async [`RuntimeCoordinatorHandle`].
pub struct CoordinatorRuntimeDelegate {
    coordinator: RuntimeCoordinatorHandle,
    rt: tokio::runtime::Handle,
}

impl CoordinatorRuntimeDelegate {
    pub fn new(coordinator: RuntimeCoordinatorHandle, rt: tokio::runtime::Handle) -> Self {
        Self { coordinator, rt }
    }

    fn block_sync<T, F>(&self, fut: F) -> T
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.rt.spawn(async move {
            let res = fut.await;
            let _ = tx.send(res);
        });
        recv_blocking(rx).expect("coordinator runtime task dropped")
    }
}

fn map_coordinator_err(err: CoordinatorError) -> RuntimeDelegateError {
    let error_code = match err {
        CoordinatorError::Superseded => ErrorCode::Superseded,
        CoordinatorError::Closed => ErrorCode::Closed,
        _ => ErrorCode::Failed,
    };
    RuntimeDelegateError {
        message: err.to_string(),
        error_code,
    }
}

impl RuntimeDelegate for CoordinatorRuntimeDelegate {
    fn publish_catalog(&self, revision: u64) -> bool {
        self.coordinator.publish_catalog(revision);
        true
    }

    fn restart_node(&self, name: &str) -> Result<(), RuntimeDelegateError> {
        let handle = self.coordinator.clone();
        let name = name.to_owned();
        self.block_sync(async move { handle.restart_node(&name).await })
            .map_err(map_coordinator_err)
    }

    fn reselect_node(&self, name: &str) -> Result<(), RuntimeDelegateError> {
        let handle = self.coordinator.clone();
        let name = name.to_owned();
        self.block_sync(async move { handle.reselect_node(&name).await })
            .map_err(map_coordinator_err)
    }

    fn set_ui_session(&self, attached: bool, sequence: u64) -> Result<(), RuntimeDelegateError> {
        let handle = self.coordinator.clone();
        self.block_sync(async move { handle.set_ui_session(attached, sequence).await })
            .map_err(map_coordinator_err)
    }

    fn snapshot(&self) -> RuntimeSnapshot {
        self.coordinator.snapshot()
    }

    fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)> {
        self.coordinator.applied()
    }

    fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
        self.coordinator.runtime_inputs()
    }

    fn operation(&self, operation_id: &str) -> Option<Receipt> {
        let handle = self.coordinator.clone();
        let id = operation_id.to_owned();
        self.block_sync(async move { handle.operation(id).await.ok() })
    }

    fn cancel(&self, operation_id: &str) -> bool {
        let handle = self.coordinator.clone();
        let id = operation_id.to_owned();
        self.block_sync(async move { handle.cancel(id).await.unwrap_or(false) })
    }

    fn submit_runtime(
        &self,
        operation_id: &str,
        method: &str,
        input: Option<CompileInput>,
        expected_generation: Option<u64>,
    ) -> Result<Receipt, RuntimeDelegateError> {
        let input_raw = match input {
            Some(inp) => Some(
                serde_json::to_string(&inp)
                    .map_err(|err| RuntimeDelegateError::failed(err.to_string()))?,
            ),
            None => None,
        };
        let cmd = RawRuntimeCommand {
            api_version: API_VERSION,
            operation_id: operation_id.to_owned(),
            method: method.to_owned(),
            input_raw,
            expected_generation,
        };
        let handle = self.coordinator.clone();
        self.block_sync(async move { handle.submit_raw(cmd).await })
            .map_err(map_coordinator_err)
    }

    fn submit_engine_command(
        &self,
        operation_id: &str,
        command: EngineCommand,
    ) -> Result<Receipt, RuntimeDelegateError> {
        let handle = self.coordinator.clone();
        let op = operation_id.to_owned();
        self.block_sync(async move { handle.submit_engine_command(op, command).await })
            .map_err(map_coordinator_err)
    }

    fn await_operation(&self, operation_id: &str) -> Result<Receipt, RuntimeDelegateError> {
        let handle = self.coordinator.clone();
        let id = operation_id.to_owned();
        self.block_sync(async move { handle.await_operation(id).await })
            .map_err(map_coordinator_err)
    }
}

/// Bridges [`PlatformLifecycleAdapter`] to Android `BackendHost` via [`AndroidPlatformBroker`].
struct AndroidPlatformLifecycle {
    broker: Arc<AndroidPlatformBroker>,
}

#[async_trait]
impl PlatformLifecycleAdapter for AndroidPlatformLifecycle {
    async fn begin_operation(&self, operation_id: &str) -> Result<(), String> {
        let _ = self
            .broker
            .call(
                "service.hold",
                json!({ "operationId": operation_id }),
                PLATFORM_TIMEOUT,
                None,
            )
            .await?;
        Ok(())
    }

    async fn end_operation(&self, operation_id: &str) -> Result<(), String> {
        let _ = self
            .broker
            .call(
                "service.release",
                json!({ "operationId": operation_id }),
                SERVICE_RELEASE_TIMEOUT,
                None,
            )
            .await?;
        Ok(())
    }

    async fn vpn_permission(&self) -> Result<bool, String> {
        let value = self
            .broker
            .call("permission.vpn", Value::Null, PLATFORM_TIMEOUT, None)
            .await?;
        Ok(value.as_bool().unwrap_or(false))
    }

    async fn start(&self, plan: &RuntimePlan) -> Result<(), String> {
        let _ = self
            .broker
            .call(
                "vpn.start",
                json!({ "generation": plan.generation() }),
                PLATFORM_TIMEOUT,
                None,
            )
            .await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), String> {
        let _ = self
            .broker
            .call("vpn.stop", Value::Null, PLATFORM_TIMEOUT, None)
            .await?;
        Ok(())
    }

    async fn observe(&self) -> Result<RuntimeObservation, String> {
        let value = self
            .broker
            .call("vpn.observe", Value::Null, PLATFORM_TIMEOUT, None)
            .await?;
        let state_str = value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let state = match state_str {
            "running" => RuntimeState::Running,
            "stopped" => RuntimeState::Stopped,
            "degraded" => RuntimeState::Degraded,
            _ => RuntimeState::Unknown,
        };
        Ok(RuntimeObservation {
            state,
            message: value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
            reason: value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// Bridges [`PlatformEffects`] to [`ConcordEngineAdapter`] and [`AndroidPlatformBroker`].
struct AndroidPlatformEffects {
    engine: Arc<ConcordEngineAdapter>,
    broker: Arc<AndroidPlatformBroker>,
    screen_active: Arc<AtomicBool>,
}

#[async_trait]
impl PlatformEffects for AndroidPlatformEffects {
    async fn system_dns(&self, servers: &[String]) -> Result<(), String> {
        self.engine
            .update_dns(servers)
            .await
            .map_err(|err| err.to_string())
    }

    async fn reset_network(&self) -> Result<(), String> {
        self.engine.reset_network();
        let _ = self
            .engine
            .close_connections(ConnectionCloseFilter::default())
            .await;
        Ok(())
    }

    async fn screen_active(&self, active: bool) -> Result<(), String> {
        self.screen_active.store(active, Ordering::SeqCst);
        Ok(())
    }

    async fn awake(&self, awake: bool) -> Result<(), String> {
        let _ = self
            .broker
            .call(
                "vpn.awake",
                json!({ "active": awake }),
                PLATFORM_TIMEOUT,
                None,
            )
            .await?;
        Ok(())
    }

    async fn probe_health(&self) -> Result<bool, String> {
        let target = self.engine.current_test_url();
        if target.trim().is_empty() {
            return Ok(true);
        }
        let res = self
            .engine
            .delay_test("GLOBAL", &target, Duration::from_secs(5), None)
            .await
            .map_err(|err| err.to_string())?;
        Ok(res.value > 0)
    }
}

struct AndroidStrategyTester(RustlsHttpClient);

#[async_trait]
impl flclashm_coordinator::transport::StrategyTester for AndroidStrategyTester {
    async fn test(
        &self,
        node: &flclashm_compiler::TransportSpec,
        urls: &[String],
        cancel: &CancellationToken,
    ) -> bool {
        let endpoint = Socks5Endpoint {
            addr: ([127, 0, 0, 1], node.port).into(),
            username: node.metadata.get("service-auth-user").cloned(),
            password: node.metadata.get("service-auth-password").cloned(),
        };
        let client = self.0.with_same_tls_and_route(None);
        let resolvers: Vec<String> = node
            .files
            .values()
            .find_map(|body| serde_json::from_str::<Value>(body).ok())
            .and_then(|v| serde_json::from_value(v["strategyTest"]["resolvers"].clone()).ok())
            .unwrap_or_default();
        let urls = urls.to_vec();
        let cancelled = Arc::new(AtomicBool::new(false));
        struct CancelOnDrop(Arc<AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _guard = CancelOnDrop(cancelled.clone());
        let task = tokio::task::spawn_blocking(move || {
            urls.into_iter().all(|url| {
                client.probe_strategy_url(&endpoint, &url, &resolvers, cancelled.clone())
            })
        });
        tokio::select! {
            () = cancel.cancelled() => false,
            result = task => result.unwrap_or(false),
        }
    }
}

struct AndroidSubscriptionNotifier {
    broker: Arc<AndroidPlatformBroker>,
    rt: tokio::runtime::Handle,
}

impl SubscriptionNotifier for AndroidSubscriptionNotifier {
    fn notify_subscription(&self, notice: &SubscriptionNotice) -> Result<bool, String> {
        let input = serde_json::to_value(notice).map_err(|err| err.to_string())?;
        let val = self.broker.call_sync(
            &self.rt,
            "notification.subscription",
            input,
            PLATFORM_TIMEOUT,
        )?;
        Ok(val.as_bool().unwrap_or(false))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackendOpenOptions {
    home: String,
    #[serde(default)]
    sdk: i32,
    #[serde(default)]
    abi: String,
    package: String,
    #[serde(default)]
    executables: BTreeMap<String, String>,
    #[serde(default)]
    legacy: Option<Value>,
    #[serde(default)]
    legacy_running: bool,
    #[serde(default)]
    time_zone: String,
    #[serde(default)]
    utc_offset: i32,
    #[serde(default)]
    user_agent: String,
    #[serde(default)]
    certificates: Vec<String>,
    /// Optional test override: when `false`, skips `:validator` broker calls during compilation.
    #[serde(default = "default_true")]
    validate_via_host: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct OuterAction {
    #[serde(default)]
    id: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    data: Value,
}

struct OpenBackend {
    sdk: i32,
    host: Arc<AndroidPlatformHost>,
    engine: Arc<ConcordEngineAdapter>,
    coordinator: RuntimeCoordinatorHandle,
    service: Arc<BackendService>,
    compiler: Arc<AndroidProfileCompiler>,
    tunnel_http_client: RustlsHttpClient,
    shutdown_token: CancellationToken,
    log_task: tokio::task::JoinHandle<()>,
    maintenance_task: tokio::task::JoinHandle<()>,
}

/// Top-level runtime owned by the `:remote` (or `:validator`) Android process.
pub struct AndroidBackendRuntime {
    rt: tokio::runtime::Runtime,
    events: Arc<EventSinkHub>,
    broker: Arc<AndroidPlatformBroker>,
    open_lock: tokio::sync::Mutex<()>,
    open: RwLock<Option<Arc<OpenBackend>>>,
    ui_active: AtomicBool,
    screen_active: Arc<AtomicBool>,
    log_streaming: Arc<AtomicBool>,
    host_event_seq: AtomicU64,
    tunnel_cancels: Mutex<HashMap<String, CancellationToken>>,
}

impl Default for AndroidBackendRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl AndroidBackendRuntime {
    /// Creates a new Android backend runtime with a multi-threaded Tokio worker pool.
    pub fn new() -> Self {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().max(2))
            .unwrap_or(2);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .thread_name("flclashm-rt")
            .build()
            .expect("create Tokio runtime");
        let events = Arc::new(EventSinkHub::new());
        let broker = Arc::new(AndroidPlatformBroker::new(Arc::clone(&events)));
        Self {
            rt,
            events,
            broker,
            open_lock: tokio::sync::Mutex::new(()),
            open: RwLock::new(None),
            ui_active: AtomicBool::new(false),
            screen_active: Arc::new(AtomicBool::new(true)),
            log_streaming: Arc::new(AtomicBool::new(false)),
            host_event_seq: AtomicU64::new(1),
            tunnel_cancels: Mutex::new(HashMap::new()),
        }
    }

    /// Returns a handle to the underlying Tokio runtime.
    pub fn tokio_handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    /// Replaces or clears the process-wide event listener (`Core.setEventListener`).
    pub fn set_event_listener(&self, listener: Option<EventCallback>) {
        self.events.set_listener(listener);
    }

    /// Spawns asynchronous handling of an `invokeAction` envelope and invokes `on_result`
    /// exactly once with the serialized `ActionResult` JSON string.
    pub fn spawn_action<F>(self: &Arc<Self>, raw_json: String, on_result: F)
    where
        F: FnOnce(String) + Send + 'static,
    {
        let runtime = Arc::clone(self);
        self.rt.spawn(async move {
            let reply = runtime.dispatch_action(&raw_json).await;
            on_result(reply);
        });
    }

    /// Blocking wrapper around [`Self::dispatch_action`] for synchronous callers and host tests.
    pub fn dispatch_action_blocking(&self, raw_json: &str) -> String {
        self.rt.block_on(self.dispatch_action(raw_json))
    }

    /// Parses and dispatches an outer `Action` JSON envelope, returning an `ActionResult` JSON string.
    pub async fn dispatch_action(&self, raw_json: &str) -> String {
        let action: OuterAction = match serde_json::from_str(raw_json) {
            Ok(parsed) => parsed,
            Err(err) => {
                return err.to_string();
            }
        };

        let result = self.handle_action(&action.method, action.data).await;
        let (code, data) = match result {
            Ok(val) => (0, val),
            Err(msg) => (-1, Value::String(msg)),
        };
        serde_json::to_string(&json!({
            "id": action.id,
            "method": action.method,
            "data": data,
            "code": code,
        }))
        .unwrap_or_else(|_| {
            r#"{"id":"","method":"","data":"serialization error","code":-1}"#.to_owned()
        })
    }

    // --- Synchronous JNI getters ----------------------------------------------

    pub fn get_traffic(&self) -> String {
        self.get_traffic_filtered(false)
    }

    pub fn get_traffic_filtered(&self, only_proxy: bool) -> String {
        let (up, down) = self
            .current_backend()
            .map(|b| b.engine.traffic_now(only_proxy))
            .unwrap_or((0, 0));
        json!({ "up": up, "down": down }).to_string()
    }

    pub fn get_total_traffic(&self) -> String {
        self.get_total_traffic_filtered(false)
    }

    pub fn get_total_traffic_filtered(&self, only_proxy: bool) -> String {
        let (up, down) = self
            .current_backend()
            .map(|b| b.engine.traffic_total(only_proxy))
            .unwrap_or((0, 0));
        json!({ "up": up, "down": down }).to_string()
    }

    pub fn get_run_time(&self) -> String {
        self.current_backend()
            .and_then(|b| b.engine.tun_started_at_ms())
            .map(|ms| ms.to_string())
            .unwrap_or_default()
    }

    pub fn get_current_profile_name(&self) -> String {
        self.current_backend()
            .and_then(|b| {
                b.engine
                    .current_core_state()
                    .get("current-profile-name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default()
    }

    pub fn get_android_vpn_options(&self) -> String {
        let Some(backend) = self.current_backend() else {
            return String::new();
        };
        let raw = backend.engine.current_raw_config();
        let core_state = backend.engine.current_core_state();
        if raw.is_empty() && core_state.is_null() {
            return String::new();
        }
        let mixed_port = json_port(raw.get("mixed-port"));
        let vpn_props = core_state.get("vpn-props");
        let enable = vpn_props
            .and_then(|v| v.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let system_proxy_pref = vpn_props
            .and_then(|v| v.get("systemProxy"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_bypass = vpn_props
            .and_then(|v| v.get("allowBypass"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ipv6 = vpn_props
            .and_then(|v| v.get("ipv6"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let access_control = vpn_props
            .and_then(|v| v.get("accessControl"))
            .cloned()
            .unwrap_or(Value::Null);
        let bypass_domain = core_state
            .get("bypass-domain")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));

        let tun = raw.get("tun").and_then(Value::as_object);
        let route_address = tun
            .and_then(|t| t.get("route-address"))
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let include_package = tun
            .and_then(|t| t.get("include-package"))
            .cloned()
            .unwrap_or(Value::Null);
        let exclude_package = tun
            .and_then(|t| t.get("exclude-package"))
            .cloned()
            .unwrap_or(Value::Null);

        let mut options = json!({
            "enable": enable,
            "port": mixed_port,
            "accessControl": access_control,
            "allowBypass": allow_bypass,
            "systemProxy": system_proxy_pref && mixed_port != 0,
            "bypassDomain": bypass_domain,
            "routeAddress": route_address,
            "ipv4Address": DEFAULT_IPV4_ADDRESS,
            "ipv6": ipv6,
            "ipv6Address": if ipv6 { DEFAULT_IPV6_ADDRESS } else { "" },
            "dnsServerAddress": DEFAULT_DNS_ADDRESS,
            "includePackage": include_package,
            "excludePackage": exclude_package,
        });
        if let Some(obj) = options.as_object_mut() {
            obj.insert(
                "appIsolation".to_owned(),
                build_app_isolation_options(
                    core_state.get("app-isolation"),
                    backend.sdk,
                    backend.engine.is_tun_active(),
                ),
            );
        }
        options.to_string()
    }

    // --- TUN lifecycle --------------------------------------------------------

    /// Attaches an owned Unix TUN descriptor and callbacks to Concord.
    #[cfg(unix)]
    pub fn start_tun_owned_fd(
        &self,
        fd: Option<OwnedFd>,
        callbacks: Option<Arc<dyn TunCallbackBridge>>,
    ) -> bool {
        let Some(backend) = self.current_backend() else {
            return false;
        };
        backend.host.set_tun_callbacks(callbacks);

        let Some(owned_fd) = fd else {
            return true;
        };

        let raw = backend.engine.current_raw_config();
        let core_state = backend.engine.current_core_state();
        let mtu = raw
            .get("tun")
            .and_then(Value::as_object)
            .and_then(|t| t.get("mtu"))
            .and_then(Value::as_u64)
            .and_then(|m| u32::try_from(m).ok())
            .filter(|&m| m > 0)
            .unwrap_or(9000);
        let ipv6 = core_state
            .get("vpn-props")
            .and_then(|v| v.get("ipv6"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let options = TunOptions {
            mtu,
            ipv4_address: Some(DEFAULT_IPV4_ADDRESS.to_owned()),
            ipv6_address: ipv6.then(|| DEFAULT_IPV6_ADDRESS.to_owned()),
            auto_route: false,
            strict_route: false,
        };

        let engine = Arc::clone(&backend.engine);
        let result = self.block_on_rt(async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                engine.start_tun_owned_fd(owned_fd, options),
            )
            .await
        });
        match result {
            Ok(Ok(())) => true,
            _ => {
                backend.host.set_tun_callbacks(None);
                false
            }
        }
    }

    /// Stops any active TUN session and releases the cached JNI `TunInterface` GlobalRef.
    pub fn stop_tun(&self) {
        let Some(backend) = self.current_backend() else {
            return;
        };
        let engine = Arc::clone(&backend.engine);
        self.block_on_rt(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), engine.stop_tun()).await;
        });
        backend.host.set_tun_callbacks(None);
    }

    // --- Internal action routing ---------------------------------------------

    fn current_backend(&self) -> Option<Arc<OpenBackend>> {
        self.open
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn block_on_rt<T, F>(&self, fut: F) -> T
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.rt.spawn(async move {
            let value = fut.await;
            let _ = tx.send(value);
        });
        recv_blocking(rx).expect("runtime worker dropped")
    }

    async fn handle_action(&self, method: &str, data: Value) -> Result<Value, String> {
        match method {
            "backend.platform.complete" => Ok(Value::Bool(self.broker.complete(&data))),
            "backend.open" => {
                let opts: BackendOpenOptions =
                    serde_json::from_value(data).map_err(|err| err.to_string())?;
                self.open_backend(opts).await?;
                Ok(Value::Bool(true))
            }
            "backend.validate" => {
                let home = data
                    .get("home")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing validation home".to_owned())?;
                let path = data
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing validation path".to_owned())?;
                let issue = validate_isolated_file(Path::new(home), Path::new(path)).await;
                Ok(Value::String(issue))
            }
            "backend" => {
                let backend = self
                    .current_backend()
                    .ok_or_else(|| "backend is not ready".to_owned())?;
                let raw_bytes = match data {
                    Value::String(s) => s.into_bytes(),
                    other => serde_json::to_vec(&other).map_err(|err| err.to_string())?,
                };
                let service = Arc::clone(&backend.service);
                let reply_bytes =
                    tokio::task::spawn_blocking(move || service.handle_raw(&raw_bytes))
                        .await
                        .map_err(|err| err.to_string())?;
                let reply_val: Value = serde_json::from_slice(&reply_bytes).unwrap_or_else(|_| {
                    Value::String(String::from_utf8_lossy(&reply_bytes).into())
                });
                Ok(reply_val)
            }
            "backend.host.event" => {
                let event: PlatformEvent =
                    serde_json::from_value(data).map_err(|err| err.to_string())?;
                self.handle_host_event(event).await?;
                Ok(Value::Bool(true))
            }
            "getIsInit" => Ok(Value::Bool(self.current_backend().is_some())),
            "getCoreVersion" => Ok(Value::String(format!("v{}", concord_version_string()))),
            "forceGc" => Ok(Value::Bool(true)),
            "setUiActive" | "setHostActive" => {
                let active = data.as_bool().unwrap_or(false);
                self.ui_active.store(active, Ordering::SeqCst);
                if !active && let Some(backend) = self.current_backend() {
                    let _ = backend.engine.watch_route(false);
                }
                Ok(Value::Bool(true))
            }
            "setScreenActive" => {
                let active = data.as_bool().unwrap_or(false);
                self.screen_active.store(active, Ordering::SeqCst);
                Ok(Value::Bool(true))
            }
            "startLog" => {
                self.log_streaming.store(true, Ordering::SeqCst);
                Ok(Value::Bool(true))
            }
            "stopLog" => {
                self.log_streaming.store(false, Ordering::SeqCst);
                Ok(Value::Bool(true))
            }
            "getTraffic" => {
                let only = data.as_bool().unwrap_or(false);
                Ok(Value::String(self.get_traffic_filtered(only)))
            }
            "getTotalTraffic" => {
                let only = data.as_bool().unwrap_or(false);
                Ok(Value::String(self.get_total_traffic_filtered(only)))
            }
            "resetTraffic" => {
                if let Some(b) = self.current_backend() {
                    b.engine.reset_traffic();
                }
                Ok(Value::Bool(true))
            }
            "getRunTime" => Ok(Value::String(self.get_run_time())),
            "getCurrentProfileName" => Ok(Value::String(self.get_current_profile_name())),
            "getAndroidVpnOptions" => Ok(Value::String(self.get_android_vpn_options())),
            "getProxies" => {
                let value = self
                    .current_backend()
                    .map(|b| b.engine.proxies_with_descriptions_json())
                    .unwrap_or_else(|| json!({}));
                Ok(value)
            }
            "getProxiesData" => Ok(self.handle_get_proxies_data()),
            "changeProxy" => self.handle_change_proxy(data).await,
            "asyncTestDelay" => self.handle_async_test_delay(data).await,
            "getConnections" => {
                let snap = self
                    .current_backend()
                    .map(|b| b.engine.connections_snapshot_json())
                    .unwrap_or_else(|| {
                        json!({
                            "downloadTotal": 0,
                            "uploadTotal": 0,
                            "connections": [],
                            "memory": 0,
                        })
                    });
                Ok(Value::String(snap.to_string()))
            }
            "getConnectionCount" => {
                let count = self
                    .current_backend()
                    .map(|b| b.engine.connection_count())
                    .unwrap_or(0);
                Ok(Value::from(count as u64))
            }
            "closeConnection" => {
                let id = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?
                    .to_owned();
                let closed = if let Some(b) = self.current_backend() {
                    b.engine
                        .close_connections(ConnectionCloseFilter {
                            connection_id: Some(id),
                            proxy_group: None,
                        })
                        .await
                        .is_ok()
                } else {
                    false
                };
                Ok(Value::Bool(closed))
            }
            "closeConnections" => {
                if let Some(b) = self.current_backend() {
                    let _ = b
                        .engine
                        .close_connections(ConnectionCloseFilter::default())
                        .await;
                }
                Ok(Value::Bool(true))
            }
            "resetConnections" => {
                if let Some(b) = self.current_backend() {
                    b.engine.reset_network();
                }
                Ok(Value::Bool(true))
            }
            "getExternalProviders" => Ok(Value::String(self.handle_get_external_providers())),
            "getExternalProvider" => {
                let name = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?;
                Ok(Value::String(self.handle_get_external_provider(name)))
            }
            "updateExternalProvider" => {
                let name = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?;
                let Some(b) = self.current_backend() else {
                    return Ok(Value::String("external provider is not exist".to_owned()));
                };
                let msg = match b.engine.update_provider(name).await {
                    Ok(()) => String::new(),
                    Err(err) => err.to_string(),
                };
                Ok(Value::String(msg))
            }
            "sideLoadExternalProvider" => {
                let raw = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?;
                let params: Map<String, Value> = match serde_json::from_str(raw) {
                    Ok(m) => m,
                    Err(err) => return Ok(Value::String(err.to_string())),
                };
                let name = params
                    .get("providerName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let content = params
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let Some(b) = self.current_backend() else {
                    return Ok(Value::String("external provider is not exist".to_owned()));
                };
                let msg = match b.engine.side_load_provider(name, content).await {
                    Ok(()) => String::new(),
                    Err(err) => err.to_string(),
                };
                Ok(Value::String(msg))
            }
            "updateGeoData" => {
                let raw = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?;
                let params: Map<String, Value> = match serde_json::from_str(raw) {
                    Ok(m) => m,
                    Err(err) => return Ok(Value::String(err.to_string())),
                };
                let geo_type = params
                    .get("geo-type")
                    .and_then(Value::as_str)
                    .unwrap_or("MMDB");
                let kind = match geo_type {
                    "GeoIp" => "MMDB",
                    "GeoSite" => "GEOSITE",
                    other => other,
                };
                let Some(b) = self.current_backend() else {
                    return Ok(Value::String("engine is not connected".to_owned()));
                };
                let msg = match b.engine.update_geo(kind) {
                    Ok(()) => String::new(),
                    Err(err) => err.to_string(),
                };
                Ok(Value::String(msg))
            }
            "getCountryCode" => Ok(Value::String(String::new())),
            "getMemory" => Ok(Value::String(self.current_memory_rss().to_string())),
            "getMemoryStats" => {
                let rss = self.current_memory_rss();
                Ok(json!({
                    "rss": rss,
                    "heapInuse": 0,
                    "heapIdle": 0,
                    "stackInuse": 0,
                    "runtimeOther": 0,
                }))
            }
            "getRuntimeSnapshot" => Ok(self.handle_runtime_snapshot().await),
            "healthCheck" => {
                let group = data.as_str().unwrap_or("").to_owned();
                self.handle_health_check(&group).await;
                Ok(Value::String(String::new()))
            }
            "healthProbe" => {
                let ok = self.handle_health_probe().await;
                Ok(Value::String(if ok {
                    "ok".to_owned()
                } else {
                    String::new()
                }))
            }
            "updateDns" => {
                let raw = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?;
                let servers: Vec<String> = serde_json::from_str::<Vec<String>>(raw)
                    .unwrap_or_else(|_| raw.split(',').map(|s| s.trim().to_owned()).collect());
                if let Some(b) = self.current_backend() {
                    let _ = b.engine.update_dns(&servers).await;
                    b.engine.clear_dns_cache();
                }
                Ok(Value::Bool(true))
            }
            "probe" => self.handle_probe(data).await,
            "outboundIp" => self.handle_outbound_ip(data).await,
            "serviceCheck" => self.handle_service_check(data).await,
            "dnsQuery" => self.handle_dns_query(data).await,
            "watchRoute" => {
                let watch = decode_param::<bool>(&data)?;
                let state = self
                    .current_backend()
                    .map(|b| b.engine.watch_route(watch))
                    .unwrap_or_else(|| {
                        json!({
                            "core-epoch": 0,
                            "picks-version": 0,
                            "picks": {},
                        })
                    });
                Ok(state)
            }
            "encodeShareLinks" => {
                let values: Vec<Map<String, Value>> = decode_param(&data)?;
                Ok(Value::Array(
                    flclashm_service::codec::encode_links(&values)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ))
            }
            "decodeShareLinks" => {
                let values: Vec<String> = decode_param(&data)?;
                let mut out = Vec::with_capacity(values.len());
                for line in values {
                    let parsed = flclashm_service::codec::decode_links(&line).unwrap_or_default();
                    out.push(Value::Array(
                        parsed.into_iter().map(Value::Object).collect(),
                    ));
                }
                Ok(Value::Array(out))
            }
            "validateFilters" => {
                let values: Vec<String> = decode_param(&data)?;
                let results = values
                    .into_iter()
                    .map(|pattern| match fancy_regex::Regex::new(&pattern) {
                        Ok(_) => Value::String(String::new()),
                        Err(err) => Value::String(err.to_string()),
                    })
                    .collect();
                Ok(Value::Array(results))
            }
            "validateProxies" => self.handle_validate_proxies(data).await,
            "tunnelHTTPRequest" => self.handle_tunnel_http_request(data).await,
            "cancelTunnelHTTPRequest" => {
                let req_id = data
                    .as_str()
                    .ok_or_else(|| "invalid data type".to_owned())?;
                let cancelled = self
                    .tunnel_cancels
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(req_id)
                    .map(|tok| {
                        tok.cancel();
                        true
                    })
                    .unwrap_or(false);
                Ok(Value::Bool(cancelled))
            }
            "shutdown" => {
                self.shutdown_backend().await;
                Ok(Value::Bool(true))
            }
            "crash" => Err("crash disabled in Rust runtime".to_owned()),
            other => Err(format!("unknown method: {other}")),
        }
    }

    async fn open_backend(&self, options: BackendOpenOptions) -> Result<(), String> {
        let _open_guard = self.open_lock.lock().await;
        if self.current_backend().is_some() {
            return Ok(());
        }
        if !valid_backend_host(&options.home, &options.package) {
            return Err("invalid backend host".to_owned());
        }
        let mut extra_der_certs = Vec::with_capacity(options.certificates.len());
        for cert_b64 in &options.certificates {
            let der = BASE64_STANDARD
                .decode(cert_b64)
                .map_err(|_| "invalid host certificate".to_owned())?;
            extra_der_certs.push(der);
        }

        let home = PathBuf::from(&options.home);
        let backend_dir = home.join("backend");
        fs::create_dir_all(&backend_dir).map_err(|err| format!("create backend dir: {err}"))?;

        let service_key = load_node_service_key(&backend_dir)
            .map_err(|err| format!("node service key: {err}"))?;

        let paths = android_host_paths(&home);
        let self_packages: Vec<String> = ALLOWED_BACKEND_PACKAGES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let host = Arc::new(AndroidPlatformHost::with_events(
            paths.clone(),
            self_packages.clone(),
            Arc::clone(&self.events),
        ));
        let host_dyn: Arc<dyn PlatformHost> = host.clone();

        let engine = ConcordEngineAdapter::new_arc(Arc::clone(&host_dyn), options.sdk);
        let base_http = RustlsHttpClient::with_extra_root_certs(extra_der_certs);

        let engine_for_sub_http = Arc::clone(&engine);
        let subscription_http = base_http.with_same_tls_and_route(Some(Arc::new(move || {
            if !engine_for_sub_http.is_tun_active() {
                return HttpRouteDecision::Direct;
            }
            match engine_for_sub_http.tunnel_socks_endpoint() {
                Some(ep) => HttpRouteDecision::Socks5(Socks5Endpoint {
                    addr: ep.addr,
                    username: ep.username,
                    password: ep.password,
                }),
                None => HttpRouteDecision::Unavailable(
                    "concord loopback tunnel listener is not available".to_owned(),
                ),
            }
        })));
        let http_client: Arc<dyn HttpClient> = Arc::new(subscription_http);

        let engine_for_tunnel_http = Arc::clone(&engine);
        let tunnel_http_client =
            base_http.with_same_tls_and_route(Some(Arc::new(move || match engine_for_tunnel_http
                .tunnel_socks_endpoint()
            {
                Some(ep) => HttpRouteDecision::Socks5(Socks5Endpoint {
                    addr: ep.addr,
                    username: ep.username,
                    password: ep.password,
                }),
                None => HttpRouteDecision::Unavailable(
                    "concord loopback tunnel listener is not available".to_owned(),
                ),
            })));

        let port_offset = backend_node_port_offset(&options.package);
        let compiler = Arc::new(AndroidProfileCompiler::new(
            home.clone(),
            paths.profiles_dir.clone(),
            self_packages,
            port_offset,
            service_key,
            options.user_agent.clone(),
            Arc::clone(&http_client),
            Arc::clone(&self.broker),
            self.rt.handle().clone(),
            options.validate_via_host,
        ));

        let mut executables = HashMap::new();
        for kind in TransportKind::ALL {
            if let Some(exec_path) = options.executables.get(kind.as_str())
                && !exec_path.trim().is_empty()
            {
                executables.insert(kind, PathBuf::from(exec_path));
            }
        }

        let abi = if options.abi.trim().is_empty() {
            "arm64-v8a".to_owned()
        } else {
            options.abi.clone()
        };

        let broker_for_dns = Arc::clone(&self.broker);
        let rt_for_dns = self.rt.handle().clone();
        let physical_dns = Arc::new(move || -> Vec<IpAddr> {
            let Ok(val) = broker_for_dns.call_sync(
                &rt_for_dns,
                "network.dns",
                Value::Null,
                Duration::from_secs(5),
            ) else {
                return Vec::new();
            };
            val.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter_map(|s| s.parse::<IpAddr>().ok())
                        .collect()
                })
                .unwrap_or_default()
        });

        let events_for_logs = Arc::clone(&self.events);
        let log_sink = Arc::new(move |kind: &str, line: &str| {
            events_for_logs.emit_message(
                "runtimeLog",
                json!({
                    "type": kind,
                    "line": line,
                }),
            );
        });

        let transports = Arc::new(
            ProcessTransportSupervisor::new(ProcessSupervisorConfig {
                host: Arc::clone(&host_dyn),
                abi,
                executables,
                physical_dns: Some(physical_dns),
                log_sink: Some(log_sink),
                readiness_timeout: Duration::from_secs(10),
            })
            .with_strategy_tester(Arc::new(AndroidStrategyTester(base_http))),
        );

        let coord_store = Arc::new(
            FileCoordinatorStore::new(&backend_dir)
                .map_err(|err| format!("open coordinator store: {err}"))?,
        );
        let platform_lifecycle: Arc<dyn PlatformLifecycleAdapter> =
            Arc::new(AndroidPlatformLifecycle {
                broker: Arc::clone(&self.broker),
            });
        let platform_effects: Arc<dyn PlatformEffects> = Arc::new(AndroidPlatformEffects {
            engine: Arc::clone(&engine),
            broker: Arc::clone(&self.broker),
            screen_active: Arc::clone(&self.screen_active),
        });
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);

        let coordinator = RuntimeCoordinator::open(CoordinatorConfig {
            instance_id: None,
            host: Arc::clone(&host_dyn),
            store: coord_store,
            compiler: compiler.clone(),
            engine: engine.clone(),
            transports,
            platform: platform_lifecycle,
            effects: platform_effects,
            clock,
            channel_capacity: 64,
        })
        .map_err(|err| format!("open runtime coordinator: {err}"))?;

        let instance_id = coordinator.snapshot().instance_id;
        let service_store = Arc::new(
            FileStore::open(&backend_dir).map_err(|err| format!("open backend store: {err}"))?,
        );

        let runtime_delegate: Arc<dyn RuntimeDelegate> = Arc::new(CoordinatorRuntimeDelegate::new(
            coordinator.clone(),
            self.rt.handle().clone(),
        ));

        let mut svc_opts = ServiceOptions::new(
            instance_id,
            Arc::clone(&host_dyn),
            compiler.clone(),
            service_store.clone(),
        );
        svc_opts.runtime = Some(runtime_delegate);
        svc_opts.http_client = Some(Arc::clone(&http_client));
        svc_opts.user_agent = if options.user_agent.is_empty() {
            "FlClashM".to_owned()
        } else {
            options.user_agent.clone()
        };
        svc_opts.notifier = Some(Arc::new(AndroidSubscriptionNotifier {
            broker: Arc::clone(&self.broker),
            rt: self.rt.handle().clone(),
        }));
        if let Some(legacy_val) = &options.legacy
            && let Ok(bytes) = serde_json::to_vec(legacy_val)
        {
            svc_opts.legacy_settings = Some(bytes);
        }
        svc_opts.legacy_running = options.legacy_running;
        svc_opts.legacy_time_zone = options.time_zone.clone();
        svc_opts.legacy_utc_offset = options.utc_offset;
        // Defer boot resume / cold-start recovery until after `self.open` is published
        // so `getAndroidVpnOptions()` can never observe an empty backend slot.
        svc_opts.defer_boot_resume = true;

        let compiler_for_validate = Arc::clone(&compiler);
        svc_opts.validate_source = Some(Arc::new(move |src: &str| {
            compiler_for_validate.validate_source(src)
        }));

        let broker_for_headers = Arc::clone(&self.broker);
        let rt_for_headers = self.rt.handle().clone();
        svc_opts.device_headers = Some(Arc::new(move || {
            let val = broker_for_headers.call_sync(
                &rt_for_headers,
                "device.headers",
                Value::Null,
                Duration::from_secs(10),
            )?;
            let mut out = BTreeMap::new();
            if let Some(obj) = val.as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        out.insert(k.clone(), s.to_owned());
                    }
                }
            }
            Ok(out)
        }));

        let broker_for_refresh = Arc::clone(&self.broker);
        let rt_for_refresh = self.rt.handle().clone();
        svc_opts.refresh_network = Some(Arc::new(move || {
            let _ = broker_for_refresh.call_sync(
                &rt_for_refresh,
                "network.refresh",
                Value::Null,
                Duration::from_secs(10),
            )?;
            Ok(())
        }));

        let engine_for_provider = Arc::clone(&engine);
        let home_for_provider = home.clone();
        svc_opts.read_provider_resource = Some(Arc::new(move |name: &str, kind: &str| {
            if kind != "proxy" && kind != "rule" {
                return Err("unsupported provider type".to_owned());
            }
            let info = engine_for_provider
                .provider_by_name(name)
                .ok_or_else(|| "provider has no cached resource".to_owned())?;
            if !info.kind.eq_ignore_ascii_case(kind)
                || info.vehicle_type.eq_ignore_ascii_case("compatible")
                || info.vehicle_type.eq_ignore_ascii_case("inline")
                || info.path.is_empty()
            {
                return Err("provider has no cached resource".to_owned());
            }
            read_trusted_provider_cache(&home_for_provider, Path::new(&info.path))
        }));

        let engine_for_def = Arc::clone(&engine);
        let rt_for_def = self.rt.handle().clone();
        svc_opts.read_proxy_definition = Some(Arc::new(move |name: &str| {
            let eng = Arc::clone(&engine_for_def);
            let target = name.to_owned();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            rt_for_def.spawn(async move {
                let res = eng.proxy_definition(&target).await;
                let _ = tx.send(res);
            });
            let def = recv_blocking(rx)
                .ok()
                .flatten()
                .and_then(|v| v.as_object().cloned())
                .ok_or_else(|| "proxy definition unavailable".to_owned())?;
            Ok(def)
        }));

        let engine_for_inspect = Arc::clone(&engine);
        let node_inspector = coordinator.clone();
        svc_opts.inspect_proxy = Some(Arc::new(move |name: &str| {
            if name.is_empty() {
                return Err("proxy name is required".to_owned());
            }
            let proxies = engine_for_inspect.proxies_with_descriptions_json();
            let mut item = proxies
                .get(name)
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| "proxy not found".to_owned())?;
            if let Some(all) = item.remove("all").and_then(|v| v.as_array().cloned()) {
                item.insert("membersCount".to_owned(), Value::from(all.len() as u64));
            }
            if let Some(history) = item.get_mut("history").and_then(Value::as_array_mut)
                && history.len() > 10
            {
                let drain_count = history.len() - 10;
                history.drain(..drain_count);
            }
            item.remove("extra");
            if let Some(node) = node_inspector.inspect_node(name) {
                item.insert("displayType".into(), Value::from(node.display_type.clone()));
                item.insert(
                    "node".into(),
                    serde_json::to_value(node).map_err(|e| e.to_string())?,
                );
            }
            item.insert(
                "activeConnections".to_owned(),
                Value::from(engine_for_inspect.active_connections_for_proxy(name)),
            );
            Ok(item)
        }));

        let service = Arc::new(
            BackendService::open_with_options(svc_opts)
                .map_err(|err| format!("open backend service: {err}"))?,
        );

        // Forward live Concord logs when UI has enabled `startLog`.
        let mut log_rx = engine.subscribe_logs();
        let log_streaming = Arc::clone(&self.log_streaming);
        let events_for_engine_logs = Arc::clone(&self.events);
        let log_task = self.rt.spawn(async move {
            loop {
                match log_rx.recv().await {
                    Ok(rec) => {
                        if log_streaming.load(Ordering::Relaxed) {
                            events_for_engine_logs.emit_message(
                                "log",
                                json!({
                                    "type": rec.level.as_str(),
                                    "payload": rec.payload,
                                }),
                            );
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let shutdown_token = CancellationToken::new();
        let stop = shutdown_token.clone();
        let worker = Arc::clone(&service);
        let maintenance_task = self.rt.spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
                let service = Arc::clone(&worker);
                if tokio::task::spawn_blocking(move || service.maintenance_tick())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let open_backend = Arc::new(OpenBackend {
            sdk: options.sdk,
            host,
            engine,
            coordinator,
            service,
            compiler,
            tunnel_http_client,
            shutdown_token,
            maintenance_task,
            log_task,
        });

        {
            let mut slot = self
                .open
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(Arc::clone(&open_backend));
        }

        // `start_boot_resume` invokes `RuntimeDelegate::submit_runtime` synchronously;
        // run it on Tokio's blocking pool so a single-core runtime can never starve.
        let service_for_resume = Arc::clone(&open_backend.service);
        let resume_res =
            tokio::task::spawn_blocking(move || service_for_resume.start_boot_resume())
                .await
                .map_err(|err| format!("open backend boot resume task: {err}"))?;
        if let Err(err) = resume_res {
            self.shutdown_backend_locked().await;
            return Err(format!("open backend boot resume: {err}"));
        }
        Ok(())
    }

    async fn shutdown_backend(&self) {
        let _open_guard = self.open_lock.lock().await;
        self.shutdown_backend_locked().await;
    }

    async fn shutdown_backend_locked(&self) {
        self.broker.fail_all("backend shutting down");
        let active_tunnels: Vec<CancellationToken> = {
            let mut guard = self
                .tunnel_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, tok)| tok).collect()
        };
        for tok in active_tunnels {
            tok.cancel();
        }
        let existing = self
            .open
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(backend) = existing {
            backend.shutdown_token.cancel();
            backend.log_task.abort();
            // A profile commit may need the coordinator to submit its final apply.
            // Keep the async executor available until its receipt is durable.
            let service = backend.service.clone();
            let _ = tokio::task::spawn_blocking(move || service.close()).await;
            backend.maintenance_task.abort();
            let _ = backend.coordinator.shutdown().await;
            backend.engine.shutdown().await;
            backend.host.set_tun_callbacks(None);
        }
    }

    async fn handle_host_event(&self, event: PlatformEvent) -> Result<(), String> {
        let backend = self
            .current_backend()
            .ok_or_else(|| "backend is not ready".to_owned())?;
        let seq = self.host_event_seq.fetch_add(1, Ordering::Relaxed);
        let instance = backend.coordinator.snapshot().instance_id;
        match event.kind {
            PlatformEventKind::Service => {
                backend
                    .coordinator
                    .platform_lost(format!("platform-service-{instance}-{seq}"), false)
                    .await
                    .map_err(|err| err.to_string())?;
            }
            PlatformEventKind::Revoked => {
                backend
                    .coordinator
                    .platform_lost(format!("platform-revoked-{instance}-{seq}"), true)
                    .await
                    .map_err(|err| err.to_string())?;
            }
            PlatformEventKind::Network | PlatformEventKind::Screen => {
                if !backend
                    .coordinator
                    .platform_event(&event)
                    .await
                    .map_err(|err| err.to_string())?
                {
                    return Ok(());
                }
                if event.kind == PlatformEventKind::Network {
                    let transport = match event
                        .transport
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "wifi" => NetworkTransport::Wifi,
                        "cellular" => NetworkTransport::Cellular,
                        "ethernet" => NetworkTransport::Ethernet,
                        "vpn" => NetworkTransport::Vpn,
                        "other" => NetworkTransport::Other,
                        _ => NetworkTransport::Unknown,
                    };
                    let prev = backend.host.network_snapshot();
                    backend.host.update_network(NetworkSnapshot {
                        sequence: event.seq,
                        available: event.available,
                        validated: event.validated,
                        transport,
                        ssid: event.ssid.clone(),
                        scope: event.scope.clone(),
                        dns_servers: event.dns.clone(),
                        network_handle: event.network_handle,
                        screen_on: prev.screen_on,
                        dozing: prev.dozing,
                    });
                } else {
                    let mut snap = backend.host.network_snapshot();
                    snap.screen_on = event.screen_on;
                    snap.dozing = event.dozing;
                    backend.host.update_network(snap);
                }

                let svc = Arc::clone(&backend.service);
                let ev_clone = event.clone();
                let _ = tokio::task::spawn_blocking(move || svc.notify_platform(ev_clone)).await;
            }
        }
        Ok(())
    }

    fn handle_get_proxies_data(&self) -> Value {
        let Some(backend) = self.current_backend() else {
            return json!({ "proxies": {}, "all": [] });
        };
        let raw_cfg = backend.engine.current_raw_config();
        let mut names = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(groups) = raw_cfg.get("proxy-groups").and_then(Value::as_array) {
            for item in groups {
                if let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    && seen.insert(name.to_owned())
                {
                    names.push(name.to_owned());
                }
            }
        }
        let proxies = backend.engine.proxies_with_descriptions_json();
        let mut remaining = Vec::new();
        if let Some(map) = proxies.as_object() {
            for (name, val) in map {
                if val.get("all").is_some() && !seen.contains(name) {
                    remaining.push(name.clone());
                }
            }
        }
        remaining.sort();
        names.extend(remaining);
        json!({
            "proxies": proxies,
            "all": names,
        })
    }

    async fn handle_change_proxy(&self, data: Value) -> Result<Value, String> {
        let raw = data
            .as_str()
            .ok_or_else(|| "invalid data type".to_owned())?;
        let parsed: Map<String, Value> = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(err) => return Ok(Value::String(err.to_string())),
        };
        let group = parsed.get("group-name").and_then(Value::as_str);
        let proxy = parsed.get("proxy-name").and_then(Value::as_str);
        let (Some(group), Some(proxy)) = (group, proxy) else {
            return Ok(Value::String("missing group-name or proxy-name".to_owned()));
        };
        let Some(backend) = self.current_backend() else {
            return Ok(Value::String("engine is not connected".to_owned()));
        };
        let msg = match backend.engine.select_proxy(group, proxy).await {
            Ok(()) => String::new(),
            Err(err) => err.to_string(),
        };
        Ok(Value::String(msg))
    }

    async fn handle_async_test_delay(&self, data: Value) -> Result<Value, String> {
        let raw = data
            .as_str()
            .ok_or_else(|| "invalid data type".to_owned())?;
        #[derive(Deserialize)]
        struct TestDelayParams {
            #[serde(rename = "proxy-name", default)]
            proxy_name: String,
            #[serde(rename = "test-url", default)]
            test_url: String,
            #[serde(default)]
            timeout: i64,
        }
        let params: TestDelayParams = match serde_json::from_str(raw) {
            Ok(p) => p,
            Err(_) => return Ok(Value::String(String::new())),
        };
        let Some(backend) = self.current_backend() else {
            return Ok(Value::String(String::new()));
        };
        let timeout_ms = if params.timeout <= 0 {
            8_000u64
        } else {
            (params.timeout as u64).min(60_000)
        };
        let mut test_url = params.test_url;
        if test_url.is_empty() {
            test_url = backend.engine.current_test_url();
        }
        if test_url.is_empty() {
            test_url = DEFAULT_TEST_URL.to_owned();
        }
        let delay = match backend
            .engine
            .delay_test(
                &params.proxy_name,
                &test_url,
                Duration::from_millis(timeout_ms),
                None,
            )
            .await
        {
            Ok(res) => json!({
                "name": res.name,
                "url": res.url,
                "value": res.value,
            }),
            Err(_) => json!({
                "name": params.proxy_name,
                "url": test_url,
                "value": -1,
            }),
        };
        Ok(Value::String(delay.to_string()))
    }

    fn handle_get_external_providers(&self) -> String {
        let Some(backend) = self.current_backend() else {
            return "[]".to_owned();
        };
        let mut list: Vec<ProviderInfo> = backend
            .engine
            .providers()
            .into_iter()
            .filter(|p| !p.vehicle_type.eq_ignore_ascii_case("compatible"))
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let encoded: Vec<Value> = list.iter().map(provider_to_wire_json).collect();
        Value::Array(encoded).to_string()
    }

    fn handle_get_external_provider(&self, name: &str) -> String {
        let Some(backend) = self.current_backend() else {
            return "null".to_owned();
        };
        match backend.engine.provider_by_name(name) {
            Some(p) if !p.vehicle_type.eq_ignore_ascii_case("compatible") => {
                provider_to_wire_json(&p).to_string()
            }
            _ => "null".to_owned(),
        }
    }

    async fn handle_runtime_snapshot(&self) -> Value {
        let Some(backend) = self.current_backend() else {
            return json!({
                "config": { "rule": [] },
                "listeners": {
                    "port": 0,
                    "socks-port": 0,
                    "redir-port": 0,
                    "tproxy-port": 0,
                    "mixed-port": 0,
                    "ss-config": "",
                    "vmess-config": "",
                },
                "running": false,
                "tun-up": false,
            });
        };
        let mut cfg = backend.engine.current_raw_config();
        let live_rules: Vec<Value> = backend
            .engine
            .rules()
            .into_iter()
            .map(|r| Value::String(format_rule_for_snapshot(&r)))
            .collect();
        if !live_rules.is_empty() {
            cfg.insert("rule".to_owned(), Value::Array(live_rules));
        } else if !cfg.contains_key("rule") {
            let fallback = cfg
                .get("rules")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            cfg.insert("rule".to_owned(), fallback);
        }
        let listeners = backend.engine.active_listener_ports_json().await;
        json!({
            "config": Value::Object(cfg),
            "listeners": listeners,
            "running": backend.engine.is_running(),
            "tun-up": backend.engine.is_tun_active(),
        })
    }

    async fn handle_health_check(&self, group_name: &str) {
        let Some(backend) = self.current_backend() else {
            return;
        };
        let proxies = backend.engine.proxies_snapshot_json();
        let Some(map) = proxies.as_object() else {
            return;
        };
        let default_url = {
            let u = backend.engine.current_test_url();
            if u.is_empty() {
                DEFAULT_TEST_URL.to_owned()
            } else {
                u
            }
        };
        let mut targets: Vec<String> = Vec::new();
        for (name, item) in map {
            if !group_name.is_empty() && name != group_name {
                continue;
            }
            if let Some(members) = item.get("all").and_then(Value::as_array) {
                for m in members {
                    if let Some(member_name) = m.as_str() {
                        targets.push(member_name.to_owned());
                    }
                }
            }
        }
        for member in &targets {
            self.events.emit_message(
                "delay",
                json!({ "url": default_url, "name": member, "value": 0 }),
            );
        }
        let sem = Arc::new(Semaphore::new(8));
        let mut handles = Vec::with_capacity(targets.len());
        for member in targets {
            let permit = Arc::clone(&sem);
            let engine = Arc::clone(&backend.engine);
            let events = Arc::clone(&self.events);
            let url = default_url.clone();
            handles.push(tokio::spawn(async move {
                let _guard = permit.acquire().await;
                let value = match engine
                    .delay_test(&member, &url, Duration::from_secs(10), None)
                    .await
                {
                    Ok(res) => res.value,
                    Err(_) => -1,
                };
                events.emit_message(
                    "delay",
                    json!({ "url": url, "name": member, "value": value }),
                );
            }));
        }
        for h in handles {
            let _ = h.await;
        }
    }

    async fn handle_health_probe(&self) -> bool {
        let Some(backend) = self.current_backend() else {
            return false;
        };
        let url = {
            let u = backend.engine.current_test_url();
            if u.is_empty() {
                DEFAULT_TEST_URL.to_owned()
            } else {
                u
            }
        };
        backend
            .engine
            .delay_test("GLOBAL", &url, Duration::from_secs(5), None)
            .await
            .is_ok_and(|res| res.value > 0)
    }

    async fn handle_probe(&self, data: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Params {
            #[serde(default)]
            url: String,
            #[serde(default)]
            method: String,
            #[serde(default)]
            proxy_name: String,
            #[serde(default)]
            headers: BTreeMap<String, String>,
            #[serde(default)]
            timeout: i64,
            #[serde(default)]
            max_body: usize,
        }
        let p: Params = decode_param(&data)?;
        let backend = self
            .current_backend()
            .ok_or_else(|| "backend is not ready".to_owned())?;
        let req = ProbeRequest {
            url: p.url,
            method: if p.method.trim().is_empty() {
                "GET".to_owned()
            } else {
                p.method
            },
            proxy_name: p.proxy_name,
            headers: p.headers,
            timeout_ms: if p.timeout > 0 {
                p.timeout as u64
            } else {
                10_000
            },
            max_body: p.max_body.min(8 << 20),
        };
        let res = backend.engine.probe_http(&req).await;
        let route = backend.engine.route_view_json();
        Ok(json!({
            "status-code": res.status_code,
            "delay": res.delay,
            "body": res.body,
            "url": res.url,
            "chains": res.chains,
            "rule": "",
            "rule-payload": "",
            "error": res.error.unwrap_or_default(),
            "message": res.message.unwrap_or_default(),
            "core-epoch": route.get("core-epoch").and_then(Value::as_u64).unwrap_or(0),
            "picks-version": route.get("picks-version").and_then(Value::as_u64).unwrap_or(0),
        }))
    }

    async fn handle_outbound_ip(&self, data: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Params {
            #[serde(default)]
            proxy_name: String,
            #[serde(default)]
            urls: Vec<String>,
            #[serde(default)]
            timeout: i64,
        }
        let p: Params = decode_param(&data)?;
        if p.urls.len() > 16 {
            return Err("too many IP sources".to_owned());
        }
        let backend = self
            .current_backend()
            .ok_or_else(|| "backend is not ready".to_owned())?;
        let timeout = Duration::from_millis(if p.timeout > 0 {
            (p.timeout as u64).min(60_000)
        } else {
            10_000
        });
        let res = backend
            .engine
            .probe_outbound_ip(&p.proxy_name, &p.urls, timeout)
            .await
            .map_err(|err| err.to_string())?;
        Ok(json!({
            "url": res.url,
            "body": res.body,
            "delay": res.delay,
            "chains": res.chains,
            "error": res.error.unwrap_or_default(),
            "core-epoch": res.core_epoch,
            "picks-version": res.picks_version,
        }))
    }

    async fn handle_service_check(&self, data: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Params {
            #[serde(default)]
            proxy_name: String,
            #[serde(default)]
            names: Vec<String>,
            #[serde(default)]
            timeout: i64,
        }
        let p: Params = decode_param(&data)?;
        let backend = self
            .current_backend()
            .ok_or_else(|| "backend is not ready".to_owned())?;
        let timeout = Duration::from_millis(if p.timeout > 0 {
            (p.timeout as u64).min(60_000)
        } else {
            10_000
        });
        let items = backend
            .engine
            .probe_services(&p.proxy_name, &p.names, timeout)
            .await
            .map_err(|err| err.to_string())?;
        let arr: Vec<Value> = items
            .into_iter()
            .map(|item| {
                json!({
                    "name": item.name,
                    "status": item.status,
                    "region": item.region.unwrap_or_default(),
                    "delay": item.delay,
                    "chains": item.chains,
                    "checked-at": item.checked_at,
                    "core-epoch": item.core_epoch,
                    "picks-version": item.picks_version,
                })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    async fn handle_dns_query(&self, data: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        struct Params {
            #[serde(default)]
            domain: String,
            #[serde(rename = "type", default)]
            qtype: String,
        }
        let p: Params = decode_param(&data)?;
        let backend = self
            .current_backend()
            .ok_or_else(|| "backend is not ready".to_owned())?;
        let qtype = if p.qtype.trim().is_empty() {
            "A".to_owned()
        } else {
            p.qtype
        };
        let res = backend
            .engine
            .dns_query(&p.domain, &qtype)
            .await
            .map_err(|err| err.to_string())?;
        serde_json::to_value(res).map_err(|err| err.to_string())
    }

    async fn handle_validate_proxies(&self, data: Value) -> Result<Value, String> {
        let values: Vec<Map<String, Value>> = decode_param(&data)?;
        let backend = self
            .current_backend()
            .ok_or_else(|| "backend is not ready".to_owned())?;
        let mut results = Vec::with_capacity(values.len());
        for mapping in values {
            let compiler = Arc::clone(&backend.compiler);
            let cfg = json!({
                "proxies": [Value::Object(mapping)],
                "rules": ["MATCH,DIRECT"],
            });
            let res = tokio::task::spawn_blocking(move || compiler.validate_compiled_config(&cfg))
                .await
                .map_err(|err| err.to_string())?;
            match res {
                Ok(()) => results.push(Value::String(String::new())),
                Err(msg) => results.push(Value::String(msg)),
            }
        }
        Ok(Value::Array(results))
    }

    async fn handle_tunnel_http_request(&self, data: Value) -> Result<Value, String> {
        let raw = data
            .as_str()
            .ok_or_else(|| "invalid data type".to_owned())?;
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct TunnelReq {
            #[serde(default)]
            url: String,
            #[serde(default)]
            method: String,
            #[serde(default)]
            headers: BTreeMap<String, String>,
            #[serde(default)]
            body: String,
            #[serde(default)]
            timeout_millis: i64,
            #[serde(default)]
            max_response_len: i64,
            #[serde(default)]
            target_path: String,
            #[serde(default)]
            request_id: String,
        }
        let params: TunnelReq = match serde_json::from_str(raw) {
            Ok(p) => p,
            Err(err) => {
                return Ok(json!({ "error": format!("invalid tunnel HTTP request: {err}") }));
            }
        };
        if params.url.trim().is_empty() {
            return Ok(json!({ "error": "tunnel HTTP request URL is empty" }));
        }
        let Some(backend) = self.current_backend() else {
            return Ok(json!({ "error": "concord loopback tunnel listener is not available" }));
        };

        let timeout_ms = if params.timeout_millis <= 0 {
            DEFAULT_TUNNEL_HTTP_TIMEOUT_MS
        } else {
            (params.timeout_millis as u64).min(MAX_TUNNEL_HTTP_TIMEOUT_MS)
        };
        let max_len = if params.max_response_len <= 0 {
            DEFAULT_TUNNEL_HTTP_MAX_LEN
        } else {
            (params.max_response_len as usize).min(MAX_TUNNEL_HTTP_MAX_LEN)
        };

        let cancel = backend.shutdown_token.child_token();
        if cancel.is_cancelled() {
            return Ok(json!({ "error": "request cancelled" }));
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if !params.request_id.is_empty() {
            self.tunnel_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(params.request_id.clone(), cancel.clone());
            if backend.shutdown_token.is_cancelled() {
                cancel.cancel();
            }
        }
        let cancel_watcher = {
            let token = cancel.clone();
            let flag = Arc::clone(&cancel_flag);
            self.rt.spawn(async move {
                token.cancelled().await;
                flag.store(true, Ordering::SeqCst);
            })
        };

        let client = backend.tunnel_http_client.clone();
        let method = if params.method.trim().is_empty() {
            "GET".to_owned()
        } else {
            params.method.clone()
        };
        let url = params.url.clone();
        let headers = params.headers.clone();
        let body = params.body.into_bytes();
        let target_path = params.target_path.clone();
        let req_id = params.request_id.clone();

        struct TunnelHttpOutcome {
            status: u16,
            headers: BTreeMap<String, Vec<String>>,
            final_url: String,
            body: Vec<u8>,
            written_len: u64,
        }

        let req_tag: String = req_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(48)
            .collect();

        let has_target_path = !target_path.is_empty();
        let publish_guard = Arc::new(Mutex::new(false));
        let publish_guard_blocking = Arc::clone(&publish_guard);
        let cancel_flag_blocking = Arc::clone(&cancel_flag);
        let mut blocking =
            tokio::task::spawn_blocking(move || -> Result<TunnelHttpOutcome, String> {
                let req = StreamingHttpRequest {
                    method,
                    url,
                    headers,
                    body,
                    timeout: Duration::from_millis(timeout_ms),
                    max_redirects: 5,
                    max_response_bytes: max_len as u64,
                    cancel: Some(Arc::clone(&cancel_flag_blocking)),
                };
                if !target_path.is_empty() {
                    let mut opts = fs::OpenOptions::new();
                    opts.create_new(true).write(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    let (part_path, mut file) = {
                        let mut created = None;
                        let mut last_err = None;
                        for _ in 0..64 {
                            let seq = TUNNEL_PART_SEQ.fetch_add(1, Ordering::Relaxed);
                            let candidate = if req_tag.is_empty() {
                                format!("{target_path}.part.{}.{seq}", std::process::id())
                            } else {
                                format!("{target_path}.part.{req_tag}.{seq}")
                            };
                            match opts.open(&candidate) {
                                Ok(f) => {
                                    created = Some((candidate, f));
                                    break;
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                                    last_err = Some(err);
                                }
                                Err(err) => return Err(format!("create response file: {err}")),
                            }
                        }
                        match created {
                            Some(pair) => pair,
                            None => {
                                return Err(format!(
                                    "create response file: {}",
                                    last_err.map(|e| e.to_string()).unwrap_or_else(|| {
                                        "exhausted temporary file names".to_owned()
                                    })
                                ));
                            }
                        }
                    };
                    let stream_res = client.execute_streaming(&req, |chunk| {
                        file.write_all(chunk)
                            .map_err(|err| format!("write response file: {err}"))
                    });
                    let flush_res = file
                        .flush()
                        .map_err(|err| format!("flush response file: {err}"));
                    drop(file);
                    let cancelled = publish_guard_blocking
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if *cancelled || cancel_flag_blocking.load(Ordering::SeqCst) {
                        let _ = fs::remove_file(&part_path);
                        return Err("request cancelled".to_owned());
                    }
                    match (stream_res, flush_res) {
                        (Ok(meta), Ok(())) => {
                            if let Err(err) = fs::rename(&part_path, &target_path) {
                                let _ = fs::remove_file(&part_path);
                                return Err(format!("publish response file: {err}"));
                            }
                            Ok(TunnelHttpOutcome {
                                status: meta.status,
                                headers: meta.headers,
                                final_url: meta.final_url,
                                body: Vec::new(),
                                written_len: meta.written_len,
                            })
                        }
                        (Err(err), _) => {
                            let _ = fs::remove_file(&part_path);
                            Err(err.to_string())
                        }
                        (Ok(_), Err(err)) => {
                            let _ = fs::remove_file(&part_path);
                            Err(err)
                        }
                    }
                } else {
                    let mut mem_body = Vec::new();
                    let meta = client
                        .execute_streaming(&req, |chunk| {
                            mem_body.extend_from_slice(chunk);
                            Ok(())
                        })
                        .map_err(|err| err.to_string())?;
                    if cancel_flag_blocking.load(Ordering::SeqCst) {
                        return Err("request cancelled".to_owned());
                    }
                    Ok(TunnelHttpOutcome {
                        status: meta.status,
                        headers: meta.headers,
                        final_url: meta.final_url,
                        body: mem_body,
                        written_len: 0,
                    })
                }
            });
        let outcome: Result<TunnelHttpOutcome, String> = tokio::select! {
            () = cancel.cancelled() => {
                {
                    let mut cancelled = publish_guard
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *cancelled = true;
                }
                cancel_flag.store(true, Ordering::SeqCst);
                if has_target_path {
                    // Wait for the blocking streaming task to observe cancellation,
                    // close the file handle, and remove `part_path` before returning.
                    match blocking.await {
                        Ok(inner) => inner,
                        Err(_) => Err("request cancelled".to_owned()),
                    }
                } else {
                    Err("request cancelled".to_owned())
                }
            }
            res = &mut blocking => match res {
                Ok(inner) => inner,
                Err(err) => Err(err.to_string()),
            }
        };

        cancel_watcher.abort();
        if !req_id.is_empty() {
            self.tunnel_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&req_id);
        }

        match outcome {
            Err(err) => Ok(json!({ "error": err })),
            Ok(resp) => {
                let mut hdr_map = Map::new();
                for (k, vals) in resp.headers {
                    hdr_map.insert(
                        k,
                        Value::Array(vals.into_iter().map(Value::String).collect()),
                    );
                }
                if !params.target_path.is_empty() {
                    Ok(json!({
                        "status-code": resp.status,
                        "headers": Value::Object(hdr_map),
                        "body": "",
                        "final-url": resp.final_url,
                        "written-len": resp.written_len as i64,
                    }))
                } else {
                    Ok(json!({
                        "status-code": resp.status,
                        "headers": Value::Object(hdr_map),
                        "body": BASE64_STANDARD.encode(&resp.body),
                        "final-url": resp.final_url,
                        "written-len": 0,
                    }))
                }
            }
        }
    }

    fn current_memory_rss(&self) -> u64 {
        if let Some(b) = self.current_backend() {
            let rss = b.engine.memory_rss();
            if rss > 0 {
                return rss;
            }
        }
        read_proc_self_rss().unwrap_or(0)
    }
}

fn concord_version_string() -> &'static str {
    flclashm_engine::concord::concord_version()
}

/// Computes the factual `appIsolation` status payload for `getAndroidVpnOptions`,
/// matching Go `core/isolation_runtime.go` + `core/lib_android.go`.
pub fn build_app_isolation_options(compiled: Option<&Value>, sdk: i32, tun_active: bool) -> Value {
    let raw_mode = compiled
        .and_then(|v| v.get("mode"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mode = match raw_mode.as_str() {
        "off" => "off",
        "balanced" => "balanced",
        "strict" => "strict",
        _ => "balanced",
    };
    let source = compiled
        .and_then(|v| v.get("source"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let profile_id = compiled
        .and_then(|v| v.get("profileId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_app_rules = compiled
        .and_then(|v| v.get("hasAppRules"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let capability = if sdk <= 0 {
        "none"
    } else if sdk < 29 {
        "procfs"
    } else {
        "android"
    };

    let (status, detail) = if !tun_active {
        if mode == "off" {
            ("off", "")
        } else if capability == "none" {
            ("unavailable", "connection owner lookup is unavailable")
        } else {
            ("inactive", "")
        }
    } else if mode == "off" {
        ("off", "")
    } else if capability == "none" {
        ("unavailable", "connection owner lookup is unavailable")
    } else if capability == "procfs" {
        (
            "limited",
            "owner lookup uses /proc/net on this Android version",
        )
    } else {
        // Concord currently exposes process-owner lookup callbacks for routing
        // rules, while per-flow Android app-isolation enforcement hooks are
        // pending in the Concord host policy API. Report unavailable with an
        // actionable detail rather than claiming enforcement is applied.
        (
            "unavailable",
            "app isolation enforcement is pending Concord host policy hook",
        )
    };

    let mut map = Map::new();
    if !profile_id.is_empty() {
        map.insert("profileId".to_owned(), Value::String(profile_id.to_owned()));
    }
    map.insert("mode".to_owned(), Value::String(mode.to_owned()));
    map.insert("source".to_owned(), Value::String(source.to_owned()));
    if has_app_rules {
        map.insert("hasAppRules".to_owned(), Value::Bool(true));
    }
    map.insert("status".to_owned(), Value::String(status.to_owned()));
    if !detail.is_empty() {
        map.insert("detail".to_owned(), Value::String(detail.to_owned()));
    }
    map.insert(
        "capability".to_owned(),
        Value::String(capability.to_owned()),
    );
    Value::Object(map)
}

fn json_port(value: Option<&Value>) -> u16 {
    let Some(v) = value else {
        return 0;
    };
    if let Some(n) = v.as_u64() {
        return u16::try_from(n).unwrap_or(0);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<u16>().unwrap_or(0);
    }
    0
}

fn decode_param<T: serde::de::DeserializeOwned>(data: &Value) -> Result<T, String> {
    if let Some(text) = data.as_str() {
        serde_json::from_str::<T>(text).map_err(|err| err.to_string())
    } else {
        serde_json::from_value::<T>(data.clone()).map_err(|err| err.to_string())
    }
}

fn provider_to_wire_json(p: &ProviderInfo) -> Value {
    json!({
        "name": p.name,
        "type": p.kind,
        "vehicle-type": p.vehicle_type,
        "count": p.count,
        "path": p.path,
        "update-at": p.updated_at,
        "subscription-info": Value::Null,
    })
}

fn format_rule_for_snapshot(rule: &RuleInfo) -> String {
    let kind = match rule.rule_type.as_str() {
        "Domain" => "DOMAIN",
        "DomainSuffix" => "DOMAIN-SUFFIX",
        "DomainKeyword" => "DOMAIN-KEYWORD",
        "DomainRegex" => "DOMAIN-REGEX",
        "DomainWildcard" => "DOMAIN-WILDCARD",
        "GeoSite" => "GEOSITE",
        "GeoIP" => "GEOIP",
        "SrcGeoIP" => "SRC-GEOIP",
        "IPASN" => "IP-ASN",
        "SrcIPASN" => "SRC-IP-ASN",
        "IPCIDR" => "IP-CIDR",
        "SrcIPCIDR" => "SRC-IP-CIDR",
        "IPSuffix" => "IP-SUFFIX",
        "SrcIPSuffix" => "SRC-IP-SUFFIX",
        "SrcPort" => "SRC-PORT",
        "DstPort" => "DST-PORT",
        "InPort" => "IN-PORT",
        "DSCP" => "DSCP",
        "InUser" => "IN-USER",
        "InName" => "IN-NAME",
        "RematchName" => "REMATCH-NAME",
        "InType" => "IN-TYPE",
        "ProcessName" => "PROCESS-NAME",
        "ProcessPath" => "PROCESS-PATH",
        "ProcessNameRegex" => "PROCESS-NAME-REGEX",
        "ProcessPathRegex" => "PROCESS-PATH-REGEX",
        "ProcessNameWildcard" => "PROCESS-NAME-WILDCARD",
        "ProcessPathWildcard" => "PROCESS-PATH-WILDCARD",
        "RuleSet" => "RULE-SET",
        "Network" => "NETWORK",
        "Uid" => "UID",
        "SubRules" => "SUB-RULES",
        "URLRegex" => "URL-REGEX",
        "UserAgent" => "USER-AGENT",
        "Script" => "SCRIPT",
        "Match" => "MATCH",
        "AND" => "AND",
        "OR" => "OR",
        "NOT" => "NOT",
        other => other,
    };
    let upper;
    let mapped = if kind == rule.rule_type {
        upper = kind.to_ascii_uppercase();
        upper.as_str()
    } else {
        kind
    };
    if !rule.payload.is_empty() {
        format!("{mapped},{},{}", rule.payload, rule.proxy)
    } else {
        format!("{mapped},{}", rule.proxy)
    }
}

fn read_trusted_provider_cache(home: &Path, path: &Path) -> Result<Vec<u8>, String> {
    const MAX_BYTES: u64 = 16 << 20;
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        home.join(path)
    };
    let canonical = fs::canonicalize(&resolved)
        .map_err(|_| "provider resource is outside the trusted cache".to_owned())?;
    let trusted_roots = [
        home.join("profiles").join("providers"),
        home.join("providers"),
    ];
    let allowed = trusted_roots.iter().any(|root| {
        fs::canonicalize(root)
            .ok()
            .is_some_and(|canon_root| canonical.starts_with(&canon_root))
    });
    if !allowed {
        return Err("provider resource is outside the trusted cache".to_owned());
    }
    let meta = fs::metadata(&canonical).map_err(|err| err.to_string())?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err("provider resource is not a bounded regular file".to_owned());
    }
    fs::read(&canonical).map_err(|err| err.to_string())
}

fn read_proc_self_rss() -> Option<u64> {
    let raw = fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = raw.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages.saturating_mul(4096))
}
