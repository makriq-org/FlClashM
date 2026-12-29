//! Asynchronous external-process supervisor for all 6 built-in transports:
//! `byedpi`, `olcrtc`, `qwdtt`, `stormdns`, `soar`, `naiveproxy`.
//!
//! Spawns child processes with `tokio::process::Command`, writes compiled
//! configuration artifacts into `PlatformHost::paths().runtime_dir` with `0600`
//! permissions, renders dynamic physical DNS configs, probes TCP readiness,
//! detects unexpected exits via background reaper tasks, supports restart with
//! exponential backoff, and guarantees zombie-free termination on `stop` /
//! `stop_all` / `Drop`.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use flclashm_api::{NodeSnapshot, RuntimeObservation, RuntimeState};
use flclashm_compiler::{TransportKind, TransportSpec};
use flclashm_platform::PlatformHost;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::{SupervisorError, TransportSupervisor};

const SOAR_SYSTEM_DNS_MARKER: &str = "@flclashm-system-dns@";
const SOAR_DIRECT_RESOLVER_LIMIT: usize = 16;
const SOAR_MAX_CACHED_NETWORKS: usize = 8;
const MAX_ARTIFACT_BYTES: usize = 16 << 20;
const MAX_LOG_LINE_BYTES: usize = 8 * 1024;

static PRIVATE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const ALLOWED_ARTIFACT_NAMES: [&str; 5] = [
    "config.json",
    "config.template.json",
    "config.yaml",
    "client_config.toml",
    "client_resolvers.template",
];

/// Callback returning the host's current non-loopback physical DNS resolvers.
pub type PhysicalDnsProvider = Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync>;

/// Optional redacted log sink for external transport stdout/stderr lines.
pub type TransportLogSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Configuration for [`ProcessTransportSupervisor`].
#[derive(Clone)]
pub struct ProcessSupervisorConfig {
    pub host: Arc<dyn PlatformHost>,
    pub abi: String,
    pub executables: HashMap<TransportKind, PathBuf>,
    pub physical_dns: Option<PhysicalDnsProvider>,
    pub log_sink: Option<TransportLogSink>,
    pub readiness_timeout: Duration,
}

impl ProcessSupervisorConfig {
    /// Creates a host supervisor configuration using `host.paths().runtime_dir`.
    pub fn for_host(
        host: Arc<dyn PlatformHost>,
        executables: HashMap<TransportKind, PathBuf>,
    ) -> Self {
        Self {
            host,
            abi: "host".to_owned(),
            executables,
            physical_dns: None,
            log_sink: None,
            readiness_timeout: Duration::from_secs(10),
        }
    }
}

struct ManagedProcess {
    node_id: String,
    kind: TransportKind,
    child: Arc<AsyncMutex<Option<Child>>>,
    exited: Arc<AtomicBool>,
    exit_logged: Arc<AtomicBool>,
    exit_message: Arc<std::sync::Mutex<Option<String>>>,
    exit_notify: Arc<Notify>,
    log_sink: Option<TransportLogSink>,
    reaper_handle: tokio::task::JoinHandle<()>,
    restarts: u32,
}

impl ManagedProcess {
    async fn stop_and_reap(&self) -> Result<(), SupervisorError> {
        let mut child_guard = self.child.lock().await;
        let mut exit_line: Option<String> = None;
        if let Some(child) = child_guard.as_mut() {
            let _ = child.kill().await;
            match timeout(Duration::from_secs(5), child.wait()).await {
                Ok(Ok(status)) => {
                    exit_line = Some(format!("process exited: {status}"));
                }
                Ok(Err(err)) => {
                    exit_line = Some(format!("process exited: {err}"));
                }
                Err(_) => {
                    exit_line = Some("process exited: wait timed out".to_owned());
                }
            }
        }
        *child_guard = None;
        drop(child_guard);
        self.exited.store(true, Ordering::SeqCst);
        if let Some(line) = exit_line
            && !self.exit_logged.swap(true, Ordering::SeqCst)
            && let Some(sink) = &self.log_sink
        {
            sink(self.kind.as_str(), &line);
        }
        self.exit_notify.notify_waiters();
        self.reaper_handle.abort();
        Ok(())
    }

    fn kill_nonblocking(&self) {
        if let Ok(mut guard) = self.child.try_lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.start_kill();
        }
        self.reaper_handle.abort();
    }
}

/// Real `tokio::process::Command` supervisor for all 6 FlClashM external transports.
pub struct ProcessTransportSupervisor {
    config: ProcessSupervisorConfig,
    tester: Option<Arc<dyn StrategyTester>>,
    prepared: AsyncMutex<BTreeMap<String, (String, TransportKind)>>,
    processes: AsyncMutex<HashMap<String, ManagedProcess>>,
}

/// Tests only the compiler-provided URLs through the supplied authenticated probe.
#[async_trait]
pub trait StrategyTester: Send + Sync {
    async fn test(
        &self,
        spec: &TransportSpec,
        urls: &[String],
        cancel: &crate::CancellationToken,
    ) -> bool;
}

impl ProcessTransportSupervisor {
    pub fn with_strategy_tester(mut self, tester: Arc<dyn StrategyTester>) -> Self {
        self.tester = Some(tester);
        self
    }

    /// Creates a new [`ProcessTransportSupervisor`].
    pub fn new(config: ProcessSupervisorConfig) -> Self {
        Self {
            config,
            tester: None,
            prepared: AsyncMutex::new(BTreeMap::new()),
            processes: AsyncMutex::new(HashMap::new()),
        }
    }

    /// Computes and validates the isolated per-node runtime directory inside
    /// `PlatformHost::paths().runtime_dir`.
    pub fn node_directory(&self, spec: &TransportSpec) -> Result<PathBuf, SupervisorError> {
        validate_node_spec(spec)?;
        validate_abi(&self.config.abi)?;
        Ok(self
            .config
            .host
            .paths()
            .runtime_dir
            .join("runtimes")
            .join(spec.kind.as_str())
            .join(&self.config.abi)
            .join("nodes")
            .join(&spec.node_id))
    }

    /// Probes whether `spec`'s loopback TCP port is accepting connections.
    pub async fn is_listening(&self, spec: &TransportSpec) -> bool {
        if spec.host != "127.0.0.1" || spec.port == 0 {
            return false;
        }
        let addr = format!("{}:{}", spec.host, spec.port);
        matches!(
            timeout(Duration::from_millis(200), TcpStream::connect(addr)).await,
            Ok(Ok(_))
        )
    }

    /// Waits until `spec` accepts a TCP connection on loopback or exits/times out.
    pub async fn wait_ready(
        &self,
        spec: &TransportSpec,
        max_wait: Duration,
    ) -> Result<(), SupervisorError> {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            if self.is_listening(spec).await {
                return Ok(());
            }
            {
                let procs = self.processes.lock().await;
                if let Some(proc) = procs.get(&spec.node_id)
                    && proc.exited.load(Ordering::SeqCst)
                {
                    let msg = proc
                        .exit_message
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone()
                        .unwrap_or_else(|| "process exited before becoming ready".to_owned());
                    return Err(SupervisorError::StartFailed {
                        node_id: spec.node_id.clone(),
                        message: msg,
                    });
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(SupervisorError::StartFailed {
                    node_id: spec.node_id.clone(),
                    message: format!(
                        "listener {}:{} did not become ready in time",
                        spec.host, spec.port
                    ),
                });
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Restarts a crashed/degraded transport with exponential backoff (`100ms * 2^attempt`, capped at `30s`).
    pub async fn restart_with_backoff(&self, spec: &TransportSpec) -> Result<(), SupervisorError> {
        let attempt = {
            let procs = self.processes.lock().await;
            procs.get(&spec.node_id).map_or(0, |p| p.restarts)
        };
        if attempt > 0 {
            let delay_ms = 100u64.saturating_mul(1u64 << attempt.min(8)).min(30_000);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        self.stop(&spec.node_id).await?;
        self.start(spec).await?;
        let mut procs = self.processes.lock().await;
        if let Some(p) = procs.get_mut(&spec.node_id) {
            p.restarts = attempt.saturating_add(1);
        }
        Ok(())
    }

    async fn resolve_physical_dns(&self, spec: &TransportSpec) -> Vec<String> {
        let Some(provider) = self.config.physical_dns.clone() else {
            return Vec::new();
        };
        let needs_dns = spec
            .metadata
            .get("depends-on-system-dns")
            .is_some_and(|v| v == "true");
        if !needs_dns {
            return Vec::new();
        }
        let ips = tokio::task::spawn_blocking(move || provider())
            .await
            .unwrap_or_default();
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for ip in ips {
            let unmapped = match ip {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
                other => other,
            };
            if unmapped.is_unspecified()
                || unmapped.is_multicast()
                || unmapped.is_loopback()
                || seen.contains(&unmapped)
            {
                continue;
            }
            seen.push(unmapped);
            out.push(unmapped.to_string());
            if out.len() >= 16 {
                break;
            }
        }
        out
    }

    async fn render_dynamic_dns(
        &self,
        spec: &TransportSpec,
        dir: &Path,
    ) -> Result<(), SupervisorError> {
        let dns = self.resolve_physical_dns(spec).await;
        match spec.kind {
            TransportKind::Soar => render_soar_dns(dir, &dns),
            TransportKind::Qwdtt => render_qwdtt_dns(dir, &dns),
            TransportKind::Olcrtc => render_olcrtc_dns(spec, dir, &dns),
            TransportKind::Stormdns => render_stormdns_resolvers(spec, dir, &dns),
            TransportKind::Byedpi | TransportKind::Naiveproxy => Ok(()),
        }
    }

    fn build_arguments(
        &self,
        spec: &TransportSpec,
        dir: &Path,
        strategy_override: Option<&str>,
    ) -> Result<Vec<String>, SupervisorError> {
        match spec.kind {
            TransportKind::Naiveproxy => {
                Ok(vec![dir.join("config.json").to_string_lossy().into_owned()])
            }
            TransportKind::Olcrtc => {
                Ok(vec![dir.join("config.yaml").to_string_lossy().into_owned()])
            }
            TransportKind::Stormdns => Ok(vec![
                "-config".to_owned(),
                dir.join("client_config.toml")
                    .to_string_lossy()
                    .into_owned(),
                "-resolvers".to_owned(),
                dir.join("client_resolvers.txt")
                    .to_string_lossy()
                    .into_owned(),
            ]),
            TransportKind::Qwdtt | TransportKind::Soar => Ok(vec![
                "-config".to_owned(),
                dir.join("config.json").to_string_lossy().into_owned(),
            ]),
            TransportKind::Byedpi => {
                let user = spec
                    .metadata
                    .get("service-auth-user")
                    .map(String::as_str)
                    .unwrap_or("");
                let pass = spec
                    .metadata
                    .get("service-auth-password")
                    .map(String::as_str)
                    .unwrap_or("");
                if user.is_empty() || pass.is_empty() {
                    return Err(SupervisorError::StartFailed {
                        node_id: spec.node_id.clone(),
                        message: "ByeDPI requires service credentials".to_owned(),
                    });
                }
                let config = spec
                    .files
                    .iter()
                    .find(|(path, _)| path.ends_with("/config.json"))
                    .map(|(_, body)| serde_json::from_str::<Value>(body))
                    .transpose()
                    .map_err(|err| SupervisorError::StartFailed {
                        node_id: spec.node_id.clone(),
                        message: err.to_string(),
                    })?
                    .unwrap_or(Value::Null);
                let strategy = strategy_override
                    .or_else(|| config["args"].as_str())
                    .or_else(|| config["fallbackArgs"].as_str())
                    .unwrap_or("");
                let sni_override = config["strategyTest"]["sni"]
                    .as_str()
                    .filter(|s| !s.is_empty());
                if let Some(sni) = sni_override
                    && (sni.chars().any(|c| c.is_control() || c.is_whitespace())
                        || sni.contains(['/', '@', ':', '\\']))
                {
                    return Err(SupervisorError::StartFailed {
                        node_id: spec.node_id.clone(),
                        message: "invalid ByeDPI SNI hostname".to_owned(),
                    });
                }
                let auth_file = dir.join("auth.txt");
                write_private(&auth_file, format!("{user}\n{pass}\n").as_bytes()).map_err(
                    |err| SupervisorError::StartFailed {
                        node_id: spec.node_id.clone(),
                        message: err.to_string(),
                    },
                )?;
                let mut args = vec![
                    "--ip".to_owned(),
                    "127.0.0.1".to_owned(),
                    "--port".to_owned(),
                    spec.port.to_string(),
                    "--auth-file".to_owned(),
                    auth_file.to_string_lossy().into_owned(),
                ];
                if !spec.udp {
                    args.push("--no-udp".to_owned());
                }
                // Split the trusted strategy template FIRST, then substitute `{sni}` inside
                // each individual argv token without re-splitting to prevent CLI injection.
                let mut strategy_args = split_cli_args(strategy);
                if let Some(sni) = sni_override {
                    for arg in &mut strategy_args {
                        if arg.contains("{sni}") {
                            *arg = arg.replace("{sni}", sni);
                        }
                    }
                }
                args.extend(strategy_args);
                Ok(args)
            }
        }
    }

    async fn launch(
        &self,
        spec: &TransportSpec,
        wait: bool,
        strategy: Option<&str>,
    ) -> Result<(), SupervisorError> {
        let dir = self.node_directory(spec)?;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| SupervisorError::StartFailed {
                node_id: spec.node_id.clone(),
                message: err.to_string(),
            })?;

        let executable = self
            .config
            .executables
            .get(&spec.kind)
            .cloned()
            .ok_or_else(|| SupervisorError::StartFailed {
                node_id: spec.node_id.clone(),
                message: format!(
                    "trusted executable for {} is unavailable",
                    spec.kind.as_str()
                ),
            })?;
        if !executable.is_absolute() {
            return Err(SupervisorError::StartFailed {
                node_id: spec.node_id.clone(),
                message: "trusted transport executable must be an absolute path".to_owned(),
            });
        }

        // Render dynamic DNS config files when required by the transport.
        self.render_dynamic_dns(spec, &dir).await?;

        let args = self.build_arguments(spec, &dir, strategy)?;

        let mut procs = self.processes.lock().await;
        if let Some(existing) = procs.get(&spec.node_id) {
            if !existing.exited.load(Ordering::SeqCst) {
                return Err(SupervisorError::StartFailed {
                    node_id: spec.node_id.clone(),
                    message: "node process already exists".to_owned(),
                });
            }
            if let Some(stale) = procs.remove(&spec.node_id) {
                let _ = stale.stop_and_reap().await;
            }
        }

        // Check port availability just before spawning.
        let bind_addr = format!("{}:{}", spec.host, spec.port);
        match tokio::net::TcpListener::bind(&bind_addr).await {
            Ok(probe_ln) => drop(probe_ln),
            Err(err) => {
                return Err(SupervisorError::StartFailed {
                    node_id: spec.node_id.clone(),
                    message: format!("external listener port {} is unavailable: {err}", spec.port),
                });
            }
        }

        let mut cmd = Command::new(&executable);
        cmd.args(&args)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| SupervisorError::StartFailed {
            node_id: spec.node_id.clone(),
            message: format!("start {} transport: {err}", spec.kind.as_str()),
        })?;

        let redact_user = spec
            .metadata
            .get("service-auth-user")
            .cloned()
            .unwrap_or_default();
        let redact_pass = spec
            .metadata
            .get("service-auth-password")
            .cloned()
            .unwrap_or_default();

        if let Some(stdout) = child.stdout.take() {
            spawn_log_drainer(
                stdout,
                spec.kind.as_str().to_owned(),
                self.config.log_sink.clone(),
                redact_user.clone(),
                redact_pass.clone(),
            );
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_drainer(
                stderr,
                spec.kind.as_str().to_owned(),
                self.config.log_sink.clone(),
                redact_user,
                redact_pass,
            );
        }

        let child_arc = Arc::new(AsyncMutex::new(Some(child)));
        let exited = Arc::new(AtomicBool::new(false));
        let exit_logged = Arc::new(AtomicBool::new(false));
        let exit_message = Arc::new(std::sync::Mutex::new(None));
        let exit_notify = Arc::new(Notify::new());

        let reaper_child = Arc::clone(&child_arc);
        let reaper_exited = Arc::clone(&exited);
        let reaper_exit_logged = Arc::clone(&exit_logged);
        let reaper_msg = Arc::clone(&exit_message);
        let reaper_notify = Arc::clone(&exit_notify);
        let reaper_node_id = spec.node_id.clone();
        let reaper_kind = spec.kind.as_str().to_owned();
        let reaper_log_sink = self.config.log_sink.clone();

        let reaper_handle = tokio::spawn(async move {
            loop {
                let status = {
                    let mut guard = reaper_child.lock().await;
                    let Some(child) = guard.as_mut() else {
                        break;
                    };
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            Some(Ok(status))
                        }
                        Ok(None) => None,
                        Err(err) => {
                            *guard = None;
                            Some(Err(err))
                        }
                    }
                };
                if let Some(outcome) = status {
                    let msg = match outcome {
                        Ok(st) => format!("process exited: {st}"),
                        Err(err) => format!("process exited: {err}"),
                    };
                    debug!(node_id = %reaper_node_id, %msg, "supervised transport exited");
                    if !reaper_exit_logged.swap(true, Ordering::SeqCst)
                        && let Some(sink) = &reaper_log_sink
                    {
                        sink(&reaper_kind, &msg);
                    }
                    *reaper_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
                    reaper_exited.store(true, Ordering::SeqCst);
                    reaper_notify.notify_waiters();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });

        procs.insert(
            spec.node_id.clone(),
            ManagedProcess {
                node_id: spec.node_id.clone(),
                kind: spec.kind,
                child: child_arc,
                exited,
                exit_logged,
                exit_message,
                exit_notify,
                log_sink: self.config.log_sink.clone(),
                reaper_handle,
                restarts: 0,
            },
        );
        drop(procs);

        if wait
            && !self.config.readiness_timeout.is_zero()
            && let Err(err) = self.wait_ready(spec, self.config.readiness_timeout).await
        {
            let _ = self.stop(&spec.node_id).await;
            return Err(err);
        }

        Ok(())
    }
}

impl Drop for ProcessTransportSupervisor {
    fn drop(&mut self) {
        for proc in self.processes.get_mut().values() {
            proc.kill_nonblocking();
        }
    }
}

#[async_trait]
impl TransportSupervisor for ProcessTransportSupervisor {
    async fn prepare(&self, specs: &[TransportSpec]) -> Result<(), SupervisorError> {
        let mut prepared = self.prepared.lock().await;
        prepared.clear();

        for spec in specs {
            if prepared.contains_key(&spec.node_id) {
                return Err(SupervisorError::PrepareFailed(format!(
                    "duplicate transport node id: {}",
                    spec.node_id
                )));
            }
            let dir = self.node_directory(spec)?;
            tokio::fs::create_dir_all(&dir).await.map_err(|err| {
                SupervisorError::PrepareFailed(format!("create node dir {}: {err}", dir.display()))
            })?;

            let prefix = format!("built-in-proxies/{}/{}/", spec.kind.as_str(), spec.node_id);
            for (key, body) in &spec.files {
                let Some(name) = key.strip_prefix(&prefix) else {
                    return Err(SupervisorError::PrepareFailed(format!(
                        "invalid compiler artifact path: {key}"
                    )));
                };
                if !ALLOWED_ARTIFACT_NAMES.contains(&name) || body.len() > MAX_ARTIFACT_BYTES {
                    return Err(SupervisorError::PrepareFailed(format!(
                        "invalid compiler artifact path or size: {key}"
                    )));
                }
                write_private(&dir.join(name), body.as_bytes()).map_err(|err| {
                    SupervisorError::PrepareFailed(format!("write artifact {name}: {err}"))
                })?;
            }
            prepared.insert(spec.node_id.clone(), (spec.name.clone(), spec.kind));
        }
        Ok(())
    }

    async fn start(&self, spec: &TransportSpec) -> Result<(), SupervisorError> {
        self.launch(spec, true, None).await
    }

    async fn launch_node(
        &self,
        spec: &TransportSpec,
        strategy: Option<&str>,
    ) -> Result<(), SupervisorError> {
        self.launch(spec, false, strategy).await
    }

    async fn probe_strategy(
        &self,
        spec: &TransportSpec,
        strategy: &str,
        urls: &[String],
        cancel: &crate::CancellationToken,
    ) -> bool {
        let Some(tester) = &self.tester else {
            return false;
        };
        if spec.kind != TransportKind::Byedpi || urls.is_empty() || cancel.is_cancelled() {
            return false;
        }
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            return false;
        };
        let Ok(addr) = listener.local_addr() else {
            return false;
        };
        let mut candidate = spec.clone();
        candidate.port = addr.port();
        candidate.node_id.push_str("-probe");
        // A separate supervisor owns the probe so it cannot replace the serving process.
        let mut config = self.config.clone();
        config.log_sink = None;
        let probe = Self::new(config);
        drop(listener);
        let passed = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            result = async {
                probe.launch(&candidate, true, Some(strategy)).await.is_ok()
                    && tester.test(&candidate, urls, cancel).await
            } => result,
        };
        let stopped = probe.stop(&candidate.node_id).await.is_ok();
        if let Ok(dir) = probe.node_directory(&candidate) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
        stopped && passed
    }

    async fn ready(&self, spec: &TransportSpec) -> bool {
        self.is_listening(spec).await
    }

    async fn stop(&self, node_id: &str) -> Result<(), SupervisorError> {
        let removed = self.processes.lock().await.remove(node_id);
        if let Some(proc) = removed {
            proc.stop_and_reap().await?;
        }
        Ok(())
    }

    async fn stop_all(&self) -> Result<(), SupervisorError> {
        let all: Vec<ManagedProcess> = {
            let mut procs = self.processes.lock().await;
            procs.drain().map(|(_, v)| v).collect()
        };
        for proc in all {
            if let Err(err) = proc.stop_and_reap().await {
                warn!(node_id = %proc.node_id, error = %err, "failed to stop supervised transport");
            }
        }
        Ok(())
    }

    async fn observe(&self, node_id: &str) -> Result<RuntimeObservation, SupervisorError> {
        let procs = self.processes.lock().await;
        let Some(proc) = procs.get(node_id) else {
            return Ok(RuntimeObservation {
                state: RuntimeState::Stopped,
                message: None,
                reason: None,
            });
        };
        if proc.exited.load(Ordering::SeqCst) {
            let msg = proc
                .exit_message
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            return Ok(RuntimeObservation {
                state: RuntimeState::Degraded,
                message: msg,
                reason: Some("process_exited".to_owned()),
            });
        }
        Ok(RuntimeObservation {
            state: RuntimeState::Running,
            message: None,
            reason: None,
        })
    }

    async fn observe_all(
        &self,
        expected_running: bool,
    ) -> Result<RuntimeObservation, SupervisorError> {
        let procs = self.processes.lock().await;
        if expected_running {
            for proc in procs.values() {
                if proc.exited.load(Ordering::SeqCst) {
                    let msg = proc
                        .exit_message
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    return Ok(RuntimeObservation {
                        state: RuntimeState::Degraded,
                        message: msg,
                        reason: Some("process_exited".to_owned()),
                    });
                }
            }
            return Ok(RuntimeObservation {
                state: RuntimeState::Running,
                message: None,
                reason: None,
            });
        }
        let any_alive = procs.values().any(|p| !p.exited.load(Ordering::SeqCst));
        Ok(RuntimeObservation {
            state: if any_alive {
                RuntimeState::Running
            } else {
                RuntimeState::Stopped
            },
            message: None,
            reason: None,
        })
    }

    async fn snapshots(&self) -> Vec<NodeSnapshot> {
        let prepared = self.prepared.lock().await;
        let procs = self.processes.lock().await;
        let mut out = Vec::with_capacity(prepared.len());
        for (id, (name, kind)) in prepared.iter() {
            let (state, awake) = match procs.get(id) {
                None => (RuntimeState::Stopped, false),
                Some(p) if p.exited.load(Ordering::SeqCst) => (RuntimeState::Degraded, true),
                Some(_) => (RuntimeState::Running, true),
            };
            out.push(NodeSnapshot {
                node_id: id.clone(),
                name: name.clone(),
                kind: Some(kind.as_str().to_owned()),
                state,
                awake,
                strategy_verified: false,
                selection_pending: false,
                can_reselect: false,
            });
        }
        out
    }
}

fn spawn_log_drainer<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: R,
    kind: String,
    sink: Option<TransportLogSink>,
    user: String,
    pass: String,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line_buf = Vec::with_capacity(256);
        let mut discarding = false;
        loop {
            let available = match reader.fill_buf().await {
                Ok([]) | Err(_) => break,
                Ok(buf) => buf,
            };
            let newline_pos = available.iter().position(|&b| b == b'\n');
            let consume = match newline_pos {
                Some(idx) => idx + 1,
                None => available.len(),
            };
            if !discarding {
                let slice = &available[..newline_pos.unwrap_or(consume)];
                if line_buf.len().saturating_add(slice.len()) > MAX_LOG_LINE_BYTES {
                    // Discard oversized lines completely rather than emitting a truncated
                    // prefix where a secret straddling the cap would escape redaction.
                    line_buf.clear();
                    discarding = true;
                } else {
                    line_buf.extend_from_slice(slice);
                }
            }
            reader.consume(consume);

            if newline_pos.is_some() {
                if !discarding && let Some(sink) = &sink {
                    if line_buf.ends_with(b"\r") {
                        line_buf.pop();
                    }
                    let mut line = String::from_utf8_lossy(&line_buf).into_owned();
                    if !user.is_empty() {
                        line = line.replace(&user, "[redacted]");
                    }
                    if !pass.is_empty() {
                        line = line.replace(&pass, "[redacted]");
                    }
                    sink(&kind, &line);
                }
                line_buf.clear();
                discarding = false;
            }
        }
        if !discarding
            && !line_buf.is_empty()
            && let Some(sink) = &sink
        {
            if line_buf.ends_with(b"\r") {
                line_buf.pop();
            }
            let mut line = String::from_utf8_lossy(&line_buf).into_owned();
            if !user.is_empty() {
                line = line.replace(&user, "[redacted]");
            }
            if !pass.is_empty() {
                line = line.replace(&pass, "[redacted]");
            }
            sink(&kind, &line);
        }
    });
}

fn validate_abi(abi: &str) -> Result<(), SupervisorError> {
    match abi {
        "arm64-v8a" | "armeabi-v7a" | "x86_64" | "x86" | "host" => Ok(()),
        other => Err(SupervisorError::PrepareFailed(format!(
            "unsupported host ABI: {other}"
        ))),
    }
}

fn validate_node_spec(spec: &TransportSpec) -> Result<(), SupervisorError> {
    let prefix = format!("{}-", spec.kind.as_str());
    if !spec.node_id.starts_with(&prefix)
        || spec.node_id.contains("..")
        || spec.node_id.contains('/')
        || spec.node_id.contains('\\')
        || spec
            .node_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        || spec.node_id.len() <= prefix.len()
    {
        return Err(SupervisorError::PrepareFailed(format!(
            "invalid node identity: {}",
            spec.node_id
        )));
    }
    if spec.host != "127.0.0.1" || spec.port == 0 {
        return Err(SupervisorError::PrepareFailed(
            "external listener must be loopback with non-zero port".to_owned(),
        ));
    }
    Ok(())
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let (tmp, mut file) = {
        let mut created = None;
        let mut last_err = None;
        for _ in 0..64 {
            let seq = PRIVATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate =
                parent.join(format!(".backend-{stem}.{}.{seq}.tmp", std::process::id()));
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((candidate, f));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        match created {
            Some(pair) => pair,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "exhausted temporary artifact file names",
                    )
                }));
            }
        }
    };
    let write_res = (|| -> std::io::Result<()> {
        std::io::Write::write_all(&mut file, data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

fn render_qwdtt_dns(dir: &Path, dns: &[String]) -> Result<(), SupervisorError> {
    let path = dir.join("config.json");
    if !path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    let mut native: Map<String, Value> = serde_json::from_str(&raw)
        .map_err(|_| SupervisorError::PrepareFailed("invalid qwdtt artifact".to_owned()))?;
    native.insert(
        "teams-cache".to_owned(),
        Value::String(dir.join("teams.json").to_string_lossy().into_owned()),
    );
    if native.get("go-dns").and_then(Value::as_str) == Some("operator") {
        if dns.is_empty() {
            return Err(SupervisorError::PrepareFailed(
                "physical DNS is unavailable".to_owned(),
            ));
        }
        native.insert(
            "dns-fallback".to_owned(),
            Value::Array(dns.iter().cloned().map(Value::String).collect()),
        );
    }
    let rendered = serde_json::to_vec(&Value::Object(native))
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    write_private(&path, &rendered).map_err(|e| SupervisorError::PrepareFailed(e.to_string()))
}

fn render_olcrtc_dns(
    spec: &TransportSpec,
    dir: &Path,
    dns: &[String],
) -> Result<(), SupervisorError> {
    let path = dir.join("config.yaml");
    if !path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    let uses_system_dns = spec
        .metadata
        .get("depends-on-system-dns")
        .is_some_and(|v| v == "true")
        || raw.contains(SOAR_SYSTEM_DNS_MARKER);
    if !uses_system_dns {
        return Ok(());
    }
    let Some(first_dns) = dns.first() else {
        return Err(SupervisorError::PrepareFailed(
            "physical DNS is unavailable".to_owned(),
        ));
    };
    let mut native: Map<String, Value> = serde_json::from_str(&raw)
        .map_err(|_| SupervisorError::PrepareFailed("invalid olcrtc artifact".to_owned()))?;
    let Some(net_obj) = native.get_mut("net").and_then(Value::as_object_mut) else {
        return Err(SupervisorError::PrepareFailed(
            "missing olcrtc network configuration".to_owned(),
        ));
    };
    let formatted = if first_dns.contains(':') {
        format!("[{first_dns}]:53")
    } else {
        format!("{first_dns}:53")
    };
    net_obj.insert("dns".to_owned(), Value::String(formatted));
    let rendered = serde_json::to_vec(&Value::Object(native))
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    write_private(&path, &rendered).map_err(|e| SupervisorError::PrepareFailed(e.to_string()))
}

fn render_stormdns_resolvers(
    spec: &TransportSpec,
    dir: &Path,
    dns: &[String],
) -> Result<(), SupervisorError> {
    let template_path = dir.join("client_resolvers.template");
    if !template_path.exists() {
        return Ok(());
    }
    let template = std::fs::read_to_string(&template_path)
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    let mut lines = Vec::new();
    for line in template.lines() {
        if line == "# @flclashm:system-dns" {
            if dns.is_empty() {
                return Err(SupervisorError::PrepareFailed(
                    "physical DNS is unavailable".to_owned(),
                ));
            }
            lines.extend(dns.iter().cloned());
        } else if !line.trim().is_empty() {
            lines.push(line.to_owned());
        }
    }
    let fingerprint = spec
        .metadata
        .get("cache-fingerprint")
        .map(String::as_str)
        .unwrap_or("");
    if fingerprint.len() != 16
        || !fingerprint
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(SupervisorError::PrepareFailed(
            "invalid StormDNS cache identity".to_owned(),
        ));
    }
    let joined = lines.join("\n");
    let digest = hex::encode(Sha256::digest(joined.as_bytes()));
    let cache_dir = dir.join("cache").join(fingerprint);
    let marker = cache_dir.join(".resolver-digest");
    let changed = std::fs::read_to_string(&marker)
        .map(|old| old != digest)
        .unwrap_or(false);
    if changed {
        let _ = std::fs::remove_dir_all(&cache_dir);
    }
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    write_private(
        &dir.join("client_resolvers.txt"),
        format!("{joined}\n").as_bytes(),
    )
    .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    write_private(&marker, digest.as_bytes())
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))
}

fn render_soar_dns(dir: &Path, dns: &[String]) -> Result<(), SupervisorError> {
    let template_path = dir.join("config.template.json");
    if !template_path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(&template_path)
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    let mut native: Map<String, Value> = serde_json::from_str(&raw)
        .map_err(|_| SupervisorError::PrepareFailed("invalid soar artifact".to_owned()))?;

    let raw_resolvers = json_string_vec(native.get("resolvers"));
    let raw_candidates = json_string_vec(native.get("candidates"));
    let discover = native
        .get("discover")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut seen_ips: Vec<IpAddr> = Vec::new();
    let mut direct: Vec<String> = Vec::new();
    let mut candidates: Vec<String> = Vec::new();

    let mut add_unique = |dst: &mut Vec<String>, addr: &str| {
        let Ok(sock) = addr.trim().parse::<SocketAddr>() else {
            return;
        };
        let ip = sock.ip();
        if seen_ips.contains(&ip) {
            return;
        }
        seen_ips.push(ip);
        dst.push(sock.to_string());
    };

    let mut has_system = false;
    for entry in &raw_resolvers {
        if entry == SOAR_SYSTEM_DNS_MARKER {
            has_system = true;
            for ip in dns {
                let formatted = if ip.contains(':') {
                    format!("[{ip}]:53")
                } else {
                    format!("{ip}:53")
                };
                add_unique(&mut direct, &formatted);
            }
            continue;
        }
        add_unique(&mut direct, entry);
    }
    for entry in &raw_candidates {
        add_unique(&mut candidates, entry);
    }

    if has_system && dns.is_empty() && direct.is_empty() && candidates.is_empty() {
        return Err(SupervisorError::PrepareFailed(
            "physical DNS is unavailable".to_owned(),
        ));
    }
    if direct.is_empty() && candidates.is_empty() {
        return Err(SupervisorError::PrepareFailed(
            "Soar resolved no resolvers".to_owned(),
        ));
    }

    if discover && direct.len() > SOAR_DIRECT_RESOLVER_LIMIT {
        let mut overflow = direct.split_off(SOAR_DIRECT_RESOLVER_LIMIT);
        overflow.extend(candidates);
        candidates = overflow;
    }

    native.insert(
        "resolvers".to_owned(),
        Value::Array(direct.iter().cloned().map(Value::String).collect()),
    );
    native.insert(
        "candidates".to_owned(),
        Value::Array(candidates.iter().cloned().map(Value::String).collect()),
    );
    native.insert("discover".to_owned(), Value::Bool(discover));

    if discover {
        let key_payload = serde_json::json!({
            "zone": native.get("zone"),
            "pubkey": native.get("pubkey"),
            "tcp": native.get("tcp"),
            "direct": direct,
            "candidates": candidates,
        });
        let digest = hex::encode(Sha256::digest(key_payload.to_string().as_bytes()));
        let cache_key = &digest[..16];
        let cache_root = dir.join("cache");
        let cache_dir = cache_root.join(cache_key);
        std::fs::create_dir_all(&cache_dir)
            .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
        prune_cache_dirs(&cache_root, cache_key, SOAR_MAX_CACHED_NETWORKS);
        native.insert(
            "cache_path".to_owned(),
            Value::String(
                cache_dir
                    .join("resolvers.json")
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
    } else {
        native.remove("cache_path");
    }

    let rendered = serde_json::to_vec(&Value::Object(native))
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))?;
    write_private(&dir.join("config.json"), &rendered)
        .map_err(|e| SupervisorError::PrepareFailed(e.to_string()))
}

fn json_string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn prune_cache_dirs(cache_root: &Path, keep: &str, max_keep: usize) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !path.is_dir() || name == keep {
            continue;
        }
        let modified = entry.metadata().and_then(|m| m.modified()).ok();
        dirs.push((path, modified));
    }
    if dirs.len() < max_keep {
        return;
    }
    dirs.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (path, _) in dirs.into_iter().skip(max_keep.saturating_sub(1)) {
        let _ = std::fs::remove_dir_all(path);
    }
}

fn split_cli_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in raw.chars() {
        if escape {
            current.push(ch);
            escape = false;
        } else if ch == '\\' {
            escape = true;
        } else {
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => current.push(ch),
                None if ch == '"' || ch == '\'' => quote = Some(ch),
                None if ch.is_whitespace() => {
                    if !current.is_empty() {
                        args.push(std::mem::take(&mut current));
                    }
                }
                None => current.push(ch),
            }
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use flclashm_api::RuntimeState;
    use flclashm_compiler::{TransportKind, TransportSpec};
    use flclashm_platform::test_support::MockPlatformHost;

    use super::{ProcessSupervisorConfig, ProcessTransportSupervisor, split_cli_args};
    use crate::TransportSupervisor;

    #[test]
    fn split_cli_args_handles_quotes_and_backslash_escapes() {
        let parsed = split_cli_args(r#"-n "foo bar" --host a\ b -s1\:2"#);
        assert_eq!(parsed, vec!["-n", "foo bar", "--host", "a b", "-s1:2"]);
    }

    #[tokio::test]
    async fn byedpi_auto_mode_uses_fallback_args_with_sni_substitution() {
        let dir = std::env::temp_dir().join(format!(
            "flclashm-transport-byedpi-auto-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let host = Arc::new(MockPlatformHost::new(&dir));
        let sup = ProcessTransportSupervisor::new(ProcessSupervisorConfig::for_host(
            host,
            HashMap::new(),
        ));

        let mut files = BTreeMap::new();
        files.insert(
            "built-in-proxies/byedpi/byedpi-auto1/config.json".to_owned(),
            serde_json::json!({
                "mode": "auto",
                "fallbackArgs": "-n {sni} -s1",
                "strategyTest": { "sni": "example.org" }
            })
            .to_string(),
        );
        let mut metadata = BTreeMap::new();
        metadata.insert("service-auth-user".to_owned(), "u".to_owned());
        metadata.insert("service-auth-password".to_owned(), "p".to_owned());
        let spec = TransportSpec {
            node_id: "byedpi-auto1".to_owned(),
            kind: TransportKind::Byedpi,
            name: "DPI".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 35611,
            udp: true,
            always_on: true,
            files,
            metadata,
        };
        sup.prepare(std::slice::from_ref(&spec)).await.unwrap();
        let node_dir = sup.node_directory(&spec).unwrap();
        let args = sup.build_arguments(&spec, &node_dir, None).unwrap();
        assert!(
            args.windows(2).any(|w| w == ["-n", "example.org"]),
            "args={args:?}"
        );
        assert!(args.iter().any(|a| a == "-s1"), "args={args:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observe_all_detects_exited_child_process() {
        let dir =
            std::env::temp_dir().join(format!("flclashm-transport-observe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = Arc::new(MockPlatformHost::new(&dir));
        let mut executables = HashMap::new();
        executables.insert(TransportKind::Naiveproxy, PathBuf::from("/bin/false"));
        let mut cfg = ProcessSupervisorConfig::for_host(host, executables);
        cfg.readiness_timeout = Duration::ZERO;
        let sup = ProcessTransportSupervisor::new(cfg);

        let port = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let spec = TransportSpec {
            node_id: "naiveproxy-exit1".to_owned(),
            kind: TransportKind::Naiveproxy,
            name: "ExitTest".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            udp: false,
            always_on: true,
            files: BTreeMap::new(),
            metadata: BTreeMap::new(),
        };
        sup.start(&spec).await.unwrap();

        let mut observed = RuntimeState::Running;
        for _ in 0..40 {
            let obs = sup.observe_all(true).await.unwrap();
            observed = obs.state;
            if observed == RuntimeState::Degraded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(observed, RuntimeState::Degraded);
        sup.stop_all().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn byedpi_sni_substitution_runs_after_split_and_rejects_unicode_whitespace() {
        let dir = std::env::temp_dir().join(format!(
            "flclashm-transport-byedpi-sni-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let host = Arc::new(MockPlatformHost::new(&dir));
        let sup = ProcessTransportSupervisor::new(ProcessSupervisorConfig::for_host(
            host,
            HashMap::new(),
        ));

        let mut files = BTreeMap::new();
        files.insert(
            "built-in-proxies/byedpi/byedpi-sni1/config.json".to_owned(),
            serde_json::json!({
                "mode": "auto",
                "fallbackArgs": "--tls={sni} -n {sni} -s1",
                "strategyTest": { "sni": "example.org\u{2003}--ip=0.0.0.0" }
            })
            .to_string(),
        );
        let mut metadata = BTreeMap::new();
        metadata.insert("service-auth-user".to_owned(), "u".to_owned());
        metadata.insert("service-auth-password".to_owned(), "p".to_owned());
        let mut spec = TransportSpec {
            node_id: "byedpi-sni1".to_owned(),
            kind: TransportKind::Byedpi,
            name: "DPI".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 35612,
            udp: true,
            always_on: true,
            files,
            metadata,
        };
        sup.prepare(std::slice::from_ref(&spec)).await.unwrap();
        let node_dir = sup.node_directory(&spec).unwrap();

        let err = sup
            .build_arguments(&spec, &node_dir, None)
            .expect_err("Unicode whitespace in ByeDPI SNI must be rejected");
        assert!(err.to_string().contains("invalid ByeDPI SNI"), "err={err}");

        // Valid SNI is substituted into each already-split argv token without re-splitting.
        spec.files.insert(
            "built-in-proxies/byedpi/byedpi-sni1/config.json".to_owned(),
            serde_json::json!({
                "mode": "auto",
                "fallbackArgs": "--tls={sni} -n {sni} -s1",
                "strategyTest": { "sni": "valid.example.org" }
            })
            .to_string(),
        );
        sup.prepare(std::slice::from_ref(&spec)).await.unwrap();
        let args = sup.build_arguments(&spec, &node_dir, None).unwrap();
        assert!(
            args.iter().any(|a| a == "--tls=valid.example.org"),
            "args={args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["-n", "valid.example.org"]),
            "args={args:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn log_drainer_drops_oversized_lines_without_leaking_straddling_secret() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, reader) = tokio::io::duplex(32 * 1024);
        let collected = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let collected_cb = Arc::clone(&collected);
        let sink: super::TransportLogSink = Arc::new(move |_kind, line| {
            collected_cb
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(line.to_owned());
        });

        let secret = "SUPER_SECRET_PASSWORD_12345";
        super::spawn_log_drainer(
            reader,
            "byedpi".to_owned(),
            Some(sink),
            "svcuser".to_owned(),
            secret.to_owned(),
        );

        // 1. Normal line with secret -> redacted.
        writer
            .write_all(format!("ok auth=svcuser:{secret}\n").as_bytes())
            .await
            .unwrap();
        // 2. Oversized line (>8 KiB) with secret straddling byte 8192 -> dropped completely.
        let mut oversized_nl = "a".repeat(super::MAX_LOG_LINE_BYTES - 8);
        oversized_nl.push_str(secret);
        oversized_nl.push('\n');
        writer.write_all(oversized_nl.as_bytes()).await.unwrap();
        // 3. Normal line after oversized line -> still delivered and redacted.
        writer.write_all(b"after-oversized\n").await.unwrap();
        // 4. Oversized line ending at EOF without newline -> also dropped completely.
        let mut oversized_eof = "b".repeat(super::MAX_LOG_LINE_BYTES - 8);
        oversized_eof.push_str(secret);
        writer.write_all(oversized_eof.as_bytes()).await.unwrap();
        drop(writer);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if collected.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("log drainer delivered expected normal lines");
        // Give drainer a moment to finish draining EOF line.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let lines = collected.lock().unwrap().clone();
        assert_eq!(
            lines,
            vec!["ok auth=[redacted]:[redacted]", "after-oversized"]
        );
        assert!(
            lines.iter().all(|l| !l.contains("SUPER_SECRET")),
            "no secret fragment may leak: {lines:?}"
        );
    }
}
