//! Direct in-process embedding of `concord-engine` without Go or C FFI.
//!
//! Bridges [`flclashm_platform::PlatformHost`] into `concord_platform::Platform`
//! (`protect_socket` + `resolve_process`), drives `concord_engine::Engine`
//! lifecycle, manages per-proxy [`UdpTokenBridge`] instances for ByeDPI, and
//! exposes the [`ControllerBackend`] surface for [`EmbeddedController`].

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use concord_common::{
    CoreEvent, CoreOptions, EventSink, FlowKey, LogLevel as ConcordLogLevel, Network,
    ProcessInfo as ConcordProcessInfo, RawSocket, TestUrl,
};
#[cfg(unix)]
use concord_engine::InheritedTun;
use concord_engine::{
    DelayTarget, Engine, EngineConfig as ConcordEngineConfig, HostProfile, ProfileSource,
    ProxyView, SetupRequest, StatusRanges,
};
use concord_platform::{InterfaceInfo, NativePlatform, Platform, Protection};
use flclashm_api::RuntimeState;
use flclashm_platform::{PlatformError, PlatformHost, ProcessProtocol, ProcessQuery, TunSource};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

use crate::controller::{ControllerBackend, ControllerConfig, EmbeddedController};
use crate::diagnostics::{
    DelayResult, DnsQueryResult, OutboundIpResult, ProbeRequest, ProbeResult, ServiceCheckItem,
    run_http_probe,
};
use crate::udp_token_bridge::UdpTokenBridge;
use crate::{
    ConnectionCloseFilter, EngineAdapter, EngineConfig, EngineDiagnostics, EngineError, LogLevel,
    LogRecord, ProviderInfo, RuleInfo, TrafficSnapshot, TunOptions,
};

const LOG_BROADCAST_CAPACITY: usize = 256;

/// Bridges [`flclashm_platform::PlatformHost`] to `concord_platform::Platform`.
struct HostPlatformBridge {
    host: Arc<dyn PlatformHost>,
    native: NativePlatform,
    dns_override: StdRwLock<Option<Vec<SocketAddr>>>,
}

impl HostPlatformBridge {
    fn new(host: Arc<dyn PlatformHost>) -> Self {
        Self {
            host,
            native: NativePlatform::new(),
            dns_override: StdRwLock::new(None),
        }
    }

    fn set_dns_override(&self, servers: Vec<SocketAddr>) {
        let mut guard = self
            .dns_override
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = if servers.is_empty() {
            None
        } else {
            Some(servers)
        };
    }
}

#[async_trait]
impl Platform for HostPlatformBridge {
    fn protect(&self, socket: RawSocket) -> Protection {
        let Ok(fd) = i32::try_from(socket.0) else {
            return Protection::Refused;
        };
        match self.host.protect_socket(fd) {
            Ok(()) => Protection::Protected,
            Err(PlatformError::Unsupported(_)) => {
                if self.host.platform_name() == "android" {
                    Protection::Deferred
                } else {
                    Protection::Protected
                }
            }
            Err(PlatformError::ProtectSocketFailed { .. }) => Protection::Deferred,
            Err(_) => Protection::Refused,
        }
    }

    async fn find_owner(&self, flow: &FlowKey) -> Option<ConcordProcessInfo> {
        let host = Arc::clone(&self.host);
        let query = ProcessQuery {
            protocol: match flow.network {
                Network::Tcp => ProcessProtocol::Tcp,
                Network::Udp => ProcessProtocol::Udp,
            },
            source: flow.src,
            destination: flow.dst,
            uid: None,
        };
        let resolved = tokio::task::spawn_blocking(move || host.resolve_process(&query))
            .await
            .ok()?
            .ok()?;

        if let Some(info) = resolved {
            let name = info
                .package_name
                .or_else(|| info.executable.clone())
                .unwrap_or_default();
            let path = info.executable.unwrap_or_default();
            return Some(ConcordProcessInfo {
                uid: info.uid,
                name,
                path,
            });
        }

        if self.host.platform_name() != "android" {
            return self.native.find_owner(flow).await;
        }
        None
    }

    fn default_interface(&self) -> Option<InterfaceInfo> {
        if self.host.platform_name() == "android" {
            None
        } else {
            self.native.default_interface()
        }
    }

    fn interface_for(&self, dest: IpAddr) -> Option<InterfaceInfo> {
        if self.host.platform_name() == "android" {
            None
        } else {
            self.native.interface_for(dest)
        }
    }

    fn system_dns(&self) -> Option<Vec<SocketAddr>> {
        if let Some(override_dns) = self
            .dns_override
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Some(override_dns);
        }
        if self.host.platform_name() == "android" {
            Some(Vec::new())
        } else {
            self.native.system_dns()
        }
    }

    fn is_local_ip(&self, ip: IpAddr) -> bool {
        if self.host.platform_name() == "android" {
            ip.is_loopback()
        } else {
            self.native.is_local_ip(ip)
        }
    }

    fn local_prefixes(&self) -> Vec<(IpAddr, u8)> {
        if self.host.platform_name() == "android" {
            Vec::new()
        } else {
            self.native.local_prefixes()
        }
    }

    fn set_excluded_interfaces(&self, names: Vec<String>) {
        self.native.set_excluded_interfaces(names);
    }

    fn set_tun_dns_servers(&self, servers: Vec<IpAddr>) {
        self.native.set_tun_dns_servers(servers);
    }

    fn network_changed(&self) {
        self.native.network_changed();
    }
}

/// Captures Concord events (logs + route epochs) without RPC overhead.
struct ConcordEventSink {
    logs: broadcast::Sender<LogRecord>,
    route_epoch: AtomicU64,
    route_version: AtomicU64,
}

impl ConcordEventSink {
    fn new() -> Self {
        let (logs, _) = broadcast::channel(LOG_BROADCAST_CAPACITY);
        Self {
            logs,
            route_epoch: AtomicU64::new(0),
            route_version: AtomicU64::new(0),
        }
    }

    fn subscribe_logs(&self) -> broadcast::Receiver<LogRecord> {
        self.logs.subscribe()
    }
}

impl EventSink for ConcordEventSink {
    fn enabled(&self) -> bool {
        self.logs.receiver_count() > 0
    }

    fn publish(&self, event: CoreEvent) {
        match event {
            CoreEvent::Log(rec) => {
                let _ = self.logs.send(LogRecord {
                    level: map_concord_log_level(rec.level),
                    payload: rec.payload,
                });
            }
            CoreEvent::RouteChanged(view) => {
                self.route_epoch.store(view.stamp.epoch, Ordering::SeqCst);
                self.route_version
                    .store(view.stamp.version, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

fn map_concord_log_level(level: ConcordLogLevel) -> LogLevel {
    match level {
        ConcordLogLevel::Debug => LogLevel::Debug,
        ConcordLogLevel::Info => LogLevel::Info,
        ConcordLogLevel::Warning => LogLevel::Warning,
        ConcordLogLevel::Error => LogLevel::Error,
        ConcordLogLevel::Silent => LogLevel::Silent,
    }
}

#[derive(Default)]
struct AdapterState {
    initialized: bool,
    applied_generation: Option<u64>,
    applied_digest: Option<String>,
    tun_active: bool,
    dns_servers: Vec<String>,
    udp_bridges: Vec<UdpTokenBridge>,
    controller_config: Option<ControllerConfig>,
    controller: Option<EmbeddedController>,
}

/// Production [`EngineAdapter`] embedding `concord-engine` directly in Rust.
pub struct ConcordEngineAdapter {
    host: Arc<dyn PlatformHost>,
    platform: Arc<HostPlatformBridge>,
    sink: Arc<ConcordEventSink>,
    engine: Arc<Engine>,
    state: AsyncMutex<AdapterState>,
    sdk_version: i32,
    running: AtomicBool,
    last_dns: StdMutex<Vec<String>>,
}

impl ConcordEngineAdapter {
    /// Creates a new [`ConcordEngineAdapter`] bound to `host`.
    ///
    /// Must be called inside a `tokio` runtime context (required by `concord-engine`).
    pub fn new(host: Arc<dyn PlatformHost>) -> Self {
        let profile = if host.platform_name() == "android" {
            HostProfile::android()
        } else {
            HostProfile::native()
        };
        Self::with_host_profile(host, profile, 0)
    }

    /// Creates a new [`ConcordEngineAdapter`] with an explicit Concord [`HostProfile`]
    /// and optional Android SDK version.
    pub fn with_host_profile(
        host: Arc<dyn PlatformHost>,
        profile: HostProfile,
        sdk_version: i32,
    ) -> Self {
        let platform = Arc::new(HostPlatformBridge::new(Arc::clone(&host)));
        let sink = Arc::new(ConcordEventSink::new());
        let engine = Engine::new(ConcordEngineConfig {
            sink: sink.clone(),
            host: profile,
            platform: platform.clone(),
        });
        Self {
            host,
            platform,
            sink,
            engine,
            state: AsyncMutex::new(AdapterState::default()),
            sdk_version,
            running: AtomicBool::new(false),
            last_dns: StdMutex::new(Vec::new()),
        }
    }

    /// Returns a reference to the underlying `concord_engine::Engine`.
    pub fn raw_engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Ensures the Concord engine home directory has been initialized.
    async fn ensure_initialized(&self, state: &mut AdapterState) -> Result<(), EngineError> {
        if state.initialized && self.engine.is_initialized() {
            return Ok(());
        }
        let home = &self.host.paths().runtime_dir;
        tokio::fs::create_dir_all(home)
            .await
            .map_err(|err| EngineError::StartFailed(format!("create engine home dir: {err}")))?;
        let home_str = home.to_string_lossy().into_owned();
        self.engine
            .init_async(&home_str, self.sdk_version)
            .await
            .map_err(|err| EngineError::StartFailed(format!("concord init: {err}")))?;
        state.initialized = true;
        Ok(())
    }

    /// Starts or replaces the built-in HTTP/WebSocket controller backed by this adapter.
    pub async fn configure_controller(
        self: &Arc<Self>,
        config: Option<ControllerConfig>,
    ) -> Result<Option<SocketAddr>, EngineError> {
        let mut state = self.state.lock().await;
        if state.controller_config == config {
            return Ok(state.controller.as_ref().map(EmbeddedController::addr));
        }
        if let Some(old) = state.controller.take() {
            old.stop().await;
        }
        state.controller_config = None;

        let Some(cfg) = config else {
            return Ok(None);
        };
        if cfg.external_controller.trim().is_empty() {
            state.controller_config = Some(cfg);
            return Ok(None);
        }
        // Hold a weak reference to break the Arc cycle between ConcordEngineAdapter
        // and EmbeddedController's accept_loop task.
        let backend: Arc<dyn ControllerBackend> = Arc::new(WeakControllerBackend {
            adapter: Arc::downgrade(self),
        });
        let started = EmbeddedController::start(cfg.clone(), backend).await?;
        let addr = started.addr();
        state.controller = Some(started);
        state.controller_config = Some(cfg);
        Ok(Some(addr))
    }

    /// Returns the currently bound embedded controller address, if active.
    pub async fn controller_addr(&self) -> Option<SocketAddr> {
        self.state
            .lock()
            .await
            .controller
            .as_ref()
            .map(EmbeddedController::addr)
    }

    /// Adopts an already-owned Unix TUN descriptor (safe wrapper around
    /// `Engine::start_inherited_tun` so `flclashm-engine` keeps `unsafe_code = "deny"`).
    #[cfg(unix)]
    pub async fn start_tun_owned_fd(
        &self,
        fd: OwnedFd,
        options: TunOptions,
    ) -> Result<(), EngineError> {
        let mut addresses = Vec::new();
        if let Some(v4) = options.ipv4_address {
            addresses.push(v4);
        }
        if let Some(v6) = options.ipv6_address {
            addresses.push(v6);
        }
        let dns = self
            .last_dns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let inherited = InheritedTun {
            mtu: Some(options.mtu),
            address: addresses,
            dns,
            congestion_controller: None,
        };
        self.engine
            .start_inherited_tun(fd, inherited)
            .await
            .map_err(|err| EngineError::TunFailed(err.to_string()))?;
        let mut state = self.state.lock().await;
        state.tun_active = true;
        self.running
            .store(self.engine.is_running(), Ordering::SeqCst);
        Ok(())
    }

    /// Selects `proxy` inside selector/fallback `group`.
    pub async fn select_proxy(&self, group: &str, proxy: &str) -> Result<(), EngineError> {
        self.engine
            .select(group, proxy)
            .await
            .map_err(|err| EngineError::InvalidConfig(format!("select proxy: {err:?}")))?;
        Ok(())
    }

    /// Returns current proxy group selections (`group -> proxy`).
    pub fn selections(&self) -> BTreeMap<String, String> {
        self.engine.selections()
    }

    /// Returns a Clash-compatible JSON map of all proxies and groups.
    pub fn proxies_snapshot_json(&self) -> Value {
        let views = self.engine.proxy_views();
        let states = self.engine.node_states(None);
        let state_by_name: HashMap<&str, _> =
            states.iter().map(|st| (st.name.as_ref(), st)).collect();

        let mut map = Map::new();
        for (name, view) in &views.proxies {
            let state = state_by_name.get(name.as_ref());
            let alive = state.is_some_and(|st| st.health.alive);
            let udp = state.is_some_and(|st| st.udp);
            let history: Vec<Value> = state
                .map(|st| {
                    st.health
                        .history
                        .iter()
                        .map(|rec| {
                            let ms = rec
                                .time
                                .duration_since(UNIX_EPOCH)
                                .map_or(0, |d| d.as_millis() as u64);
                            json!({ "time": ms, "delay": rec.delay })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let entry = match view {
                ProxyView::Node(node) => json!({
                    "name": node.name.as_ref(),
                    "type": node.kind,
                    "udp": udp,
                    "alive": alive,
                    "history": history,
                }),
                ProxyView::Group(group) => json!({
                    "name": group.name.as_ref(),
                    "type": group.kind,
                    "now": group.now.clone().unwrap_or_default(),
                    "all": group
                        .all
                        .as_ref()
                        .map(|list| list.iter().map(|s| s.as_ref()).collect::<Vec<&str>>())
                        .unwrap_or_default(),
                    "hidden": group.hidden,
                    "udp": udp,
                    "alive": alive,
                    "history": history,
                }),
            };
            map.insert(name.to_string(), entry);
        }
        Value::Object(map)
    }

    /// Returns compiled rules currently installed in Concord.
    pub fn rules(&self) -> Vec<RuleInfo> {
        self.engine
            .rules()
            .into_iter()
            .map(|r| RuleInfo {
                rule_type: r.kind,
                payload: r.payload,
                proxy: r.target,
            })
            .collect()
    }

    /// Returns proxy and rule providers loaded in Concord.
    pub fn providers(&self) -> Vec<ProviderInfo> {
        self.engine
            .providers()
            .list()
            .into_iter()
            .map(|p| ProviderInfo {
                name: p.name,
                kind: p.kind.to_owned(),
                vehicle_type: p.vehicle_type.to_owned(),
                count: p.count as u64,
                path: p.path,
                updated_at: p.update_at,
                behavior: p.behavior.to_owned(),
                format: p.format.to_owned(),
            })
            .collect()
    }

    /// Returns a Clash-compatible JSON snapshot of active connections and traffic totals.
    pub fn connections_snapshot_json(&self) -> Value {
        let (up_total, down_total) = self.engine.traffic_total(false);
        let memory = self.engine.memory_stats().rss;
        let conns: Vec<Value> = self
            .engine
            .connections()
            .into_iter()
            .map(|rec| {
                let start_ms = rec
                    .start
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                let chains: Vec<&str> = rec.chains.iter().map(|s| s.as_ref()).collect();
                let dst_ip = rec.meta.dst_ip.map(|ip| ip.to_string()).unwrap_or_default();
                let host = if !rec.meta.host.is_empty() {
                    rec.meta.host.to_string()
                } else {
                    rec.meta.sniff_host.to_string()
                };
                json!({
                    "id": rec.seq.to_string(),
                    "metadata": {
                        "uid": rec.meta.uid.unwrap_or(0),
                        "network": rec.meta.network.as_str(),
                        "type": format!("{:?}", rec.meta.inbound.kind).to_ascii_lowercase(),
                        "sourceIP": rec.meta.src.ip().to_string(),
                        "destinationIP": dst_ip,
                        "sourcePort": rec.meta.src.port().to_string(),
                        "destinationPort": rec.meta.dst_port.to_string(),
                        "host": host,
                        "process": rec.meta.process,
                        "processPath": rec.meta.process_path,
                    },
                    "upload": rec.upload.load(Ordering::Relaxed),
                    "download": rec.download.load(Ordering::Relaxed),
                    "start": start_ms,
                    "chains": chains,
                    "rule": rec.rule.as_ref(),
                    "rulePayload": rec.rule_payload.as_ref(),
                })
            })
            .collect();
        json!({
            "downloadTotal": down_total,
            "uploadTotal": up_total,
            "connections": conns,
            "memory": memory,
        })
    }

    /// Resets active connections, DNS cache, and outbound sessions after a network change.
    pub fn reset_network(&self) {
        self.engine.reset_network();
    }

    /// Notifies Concord that the underlying OS network changed.
    pub fn network_changed(&self) {
        self.engine.network_changed();
    }

    /// Flushes FakeIP mappings.
    pub fn flush_fake_ip(&self) {
        self.engine.flush_fake_ip();
    }

    /// Clears the engine DNS cache.
    pub fn clear_dns_cache(&self) {
        self.engine.clear_dns_cache();
    }

    /// Runs a proxy latency test through Concord's built-in URL tester.
    pub async fn delay_test(
        &self,
        proxy: &str,
        url: &str,
        timeout: Duration,
        expected_status: Option<&str>,
    ) -> Result<DelayResult, EngineError> {
        let ranges = expected_status
            .and_then(StatusRanges::parse)
            .unwrap_or_default();
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(5000);
        let test = self.engine.prepare_delay(url, ranges, timeout_ms);
        let res = test.run(&DelayTarget::Direct, proxy).await;
        Ok(DelayResult {
            name: res.name,
            url: res.url,
            value: res.value,
        })
    }

    /// Runs a DNS query through Concord's active resolver.
    pub async fn dns_query(
        &self,
        domain: &str,
        qtype: &str,
    ) -> Result<DnsQueryResult, EngineError> {
        let start = Instant::now();
        let view = self
            .engine
            .dns_query(domain, qtype)
            .await
            .map_err(|err| EngineError::DiagnosticsUnavailable(err.to_string()))?;
        let delay_ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
        Ok(DnsQueryResult {
            domain: domain.to_owned(),
            qtype: qtype.to_owned(),
            rcode: dns_rcode_name(view.rcode).to_owned(),
            answers: view.answers.into_iter().map(|r| r.data).collect(),
            cached: false,
            delay_ms,
            error: None,
        })
    }

    /// Probes the outbound public IP address via Concord's native prober.
    pub async fn probe_outbound_ip(
        &self,
        proxy: &str,
        urls: &[String],
        timeout: Duration,
    ) -> Result<OutboundIpResult, EngineError> {
        let timeout_ms = i64::try_from(timeout.as_millis()).unwrap_or(10_000);
        let reply = self
            .engine
            .probe_outbound_ip(proxy.to_owned(), urls.to_vec(), timeout_ms, None)
            .await;
        Ok(OutboundIpResult {
            url: reply.url,
            body: reply.body,
            delay: reply.delay,
            chains: reply.chains,
            error: reply.error.map(str::to_owned),
            core_epoch: reply.core_epoch,
            picks_version: reply.route_version,
        })
    }

    /// Runs Concord's built-in service availability checks for `names`.
    pub async fn probe_services(
        &self,
        proxy: &str,
        names: &[String],
        timeout: Duration,
    ) -> Result<Vec<ServiceCheckItem>, EngineError> {
        let timeout_ms = i64::try_from(timeout.as_millis()).unwrap_or(10_000);
        let items = self
            .engine
            .probe_services(proxy.to_owned(), names.to_vec(), timeout_ms)
            .await;
        Ok(items
            .into_iter()
            .map(|item| ServiceCheckItem {
                name: item.name,
                status: item.status.to_owned(),
                region: (!item.region.is_empty()).then_some(item.region),
                ip: (!item.ip.is_empty()).then_some(item.ip),
                delay: item.delay,
                chains: item.chains,
                checked_at: item.checked_at,
                core_epoch: item.core_epoch,
                picks_version: item.route_version,
            })
            .collect())
    }

    /// Executes an HTTP diagnostic probe directly or through the active local
    /// SOCKS5 / mixed listener.
    pub async fn probe_http(&self, req: &ProbeRequest) -> ProbeResult {
        let proxy = if req.proxy_name.eq_ignore_ascii_case("DIRECT") {
            None
        } else {
            self.engine.general().await.and_then(|g| {
                let port = if g.socks_port > 0 {
                    g.socks_port
                } else {
                    g.mixed_port
                };
                (port > 0).then_some(("127.0.0.1", port))
            })
        };
        run_http_probe(req, proxy).await
    }

    /// Subscribes to live engine log records.
    pub fn subscribe_logs(&self) -> broadcast::Receiver<LogRecord> {
        self.sink.subscribe_logs()
    }

    /// Completely shuts down the controller, UDP bridges, and Concord engine.
    pub async fn shutdown(&self) {
        let (bridges, controller) = {
            let mut state = self.state.lock().await;
            state.tun_active = false;
            state.initialized = false;
            state.applied_generation = None;
            state.applied_digest = None;
            state.dns_servers.clear();
            state.controller_config = None;
            (
                std::mem::take(&mut state.udp_bridges),
                state.controller.take(),
            )
        };
        self.platform.set_dns_override(Vec::new());
        self.last_dns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        if let Some(ctrl) = controller {
            ctrl.stop().await;
        }
        for bridge in bridges {
            bridge.stop().await;
        }
        self.running.store(false, Ordering::SeqCst);
        self.engine.shutdown().await;
    }
}

#[async_trait]
impl EngineAdapter for ConcordEngineAdapter {
    async fn apply_config(&self, config: &EngineConfig) -> Result<(), EngineError> {
        let parsed: Value = serde_json::from_str(&config.payload_json)
            .map_err(|err| EngineError::InvalidConfig(format!("invalid JSON payload: {err}")))?;
        let Some(root_obj) = parsed.as_object() else {
            return Err(EngineError::InvalidConfig(
                "engine config payload must be a JSON object".to_owned(),
            ));
        };

        // Support both sealed RuntimePlan payloads (`{"config": {...}, "selected-map": {...}}`)
        // and raw Clash/Concord JSON objects directly.
        let mut staged = match root_obj.get("config").and_then(Value::as_object) {
            Some(inner) => inner.clone(),
            None => root_obj.clone(),
        };

        // Strip controller keys (managed by EmbeddedController, not Concord's own controller).
        for key in [
            "external-controller",
            "external-controller-tls",
            "external-controller-unix",
            "external-controller-pipe",
            "external-ui",
            "external-ui-url",
            "external-ui-name",
            "secret",
        ] {
            staged.remove(key);
        }

        // Host-owned TUN (Android) must not auto-start desktop TUN during setup.
        if self.host.platform_name() == "android"
            && let Some(tun) = staged.get_mut("tun").and_then(Value::as_object_mut)
        {
            tun.insert("enable".to_owned(), Value::Bool(false));
        }

        // Start pure-Rust UDP token bridges for any SOCKS5 proxy carrying `flclashm-udp-token: true`
        // in both top-level `proxies` and inline `proxy-providers.*.payload`.
        let mut new_bridges = Vec::new();
        if let Some(proxies) = staged.get_mut("proxies").and_then(Value::as_array_mut)
            && let Err(err) = attach_udp_token_bridges(proxies, &mut new_bridges).await
        {
            for started in new_bridges {
                started.stop().await;
            }
            return Err(err);
        }
        if let Some(providers) = staged
            .get_mut("proxy-providers")
            .and_then(Value::as_object_mut)
        {
            for provider in providers.values_mut() {
                if let Some(provider_obj) = provider.as_object_mut()
                    && provider_obj
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t == "inline")
                    && let Some(payload) = provider_obj
                        .get_mut("payload")
                        .and_then(Value::as_array_mut)
                    && let Err(err) = attach_udp_token_bridges(payload, &mut new_bridges).await
                {
                    for started in new_bridges {
                        started.stop().await;
                    }
                    return Err(err);
                }
            }
        }

        let selected = extract_selected_map(root_obj);
        let test_url = root_obj
            .get("test-url")
            .and_then(Value::as_str)
            .and_then(TestUrl::new);
        let options = CoreOptions {
            test_url,
            ..CoreOptions::default()
        };

        let profile_bytes = match serde_json::to_vec(&Value::Object(staged)) {
            Ok(bytes) => bytes,
            Err(err) => {
                for started in new_bridges {
                    started.stop().await;
                }
                return Err(EngineError::InvalidConfig(format!(
                    "serialize staged concord config: {err}"
                )));
            }
        };

        let old_bridges = {
            let mut state = self.state.lock().await;
            if let Err(err) = self.ensure_initialized(&mut state).await {
                drop(state);
                for started in new_bridges {
                    started.stop().await;
                }
                return Err(err);
            }

            let setup_res = self
                .engine
                .setup(SetupRequest {
                    source: ProfileSource::Text(profile_bytes),
                    selected,
                    options,
                })
                .await;

            if let Err(err) = setup_res {
                drop(state);
                for started in new_bridges {
                    started.stop().await;
                }
                return Err(EngineError::InvalidConfig(err.to_string()));
            }

            state.applied_generation = Some(config.generation);
            state.applied_digest = Some(config.digest.clone());
            std::mem::replace(&mut state.udp_bridges, new_bridges)
        };

        for old in old_bridges {
            old.stop().await;
        }
        Ok(())
    }

    async fn start(&self) -> Result<(), EngineError> {
        let mut state = self.state.lock().await;
        self.ensure_initialized(&mut state).await?;
        let ticket = self
            .engine
            .life_ticket()
            .map_err(|err| EngineError::StartFailed(err.to_string()))?;
        drop(state);

        self.engine
            .start_listeners_with(ticket)
            .await
            .map_err(|err| EngineError::StartFailed(err.to_string()))?;
        self.running.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self) -> Result<(), EngineError> {
        let ticket = self.engine.life_ticket().ok();
        if let Some(ticket) = ticket {
            let _ = self.engine.stop_listeners_with(ticket).await;
        }
        self.engine.stop_vpn_tun().await;
        self.engine.close_all_connections();
        let mut state = self.state.lock().await;
        state.tun_active = false;
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn forget(&self) -> Result<(), EngineError> {
        self.shutdown().await;
        Ok(())
    }

    async fn start_tun(&self, source: TunSource, options: TunOptions) -> Result<(), EngineError> {
        if !self.running.load(Ordering::SeqCst) && !self.engine.is_running() {
            return Err(EngineError::NotStarted);
        }
        match source {
            TunSource::SystemDevice(device) => {
                let device_opt = (!device.trim().is_empty()).then_some(device);
                self.engine
                    .start_named_tun(device_opt)
                    .await
                    .map_err(|err| EngineError::TunFailed(err.to_string()))?;
                self.state.lock().await.tun_active = true;
                Ok(())
            }
            TunSource::Fd(fd) => {
                if fd < 0 {
                    return Err(EngineError::TunFailed(format!(
                        "invalid TUN file descriptor: {fd}"
                    )));
                }
                if options.mtu == 0 {
                    return Err(EngineError::TunFailed(
                        "TUN MTU must be positive".to_owned(),
                    ));
                }
                Err(EngineError::TunFailed(
                    "raw integer fd adoption must pass OwnedFd via start_tun_owned_fd to preserve unsafe_code=deny".to_owned(),
                ))
            }
        }
    }

    async fn stop_tun(&self) -> Result<(), EngineError> {
        if self.engine.named_tun_supported() {
            let _ = self.engine.disable_tun().await;
        } else {
            self.engine.stop_vpn_tun().await;
        }
        self.state.lock().await.tun_active = false;
        Ok(())
    }

    async fn update_dns(&self, servers: &[String]) -> Result<(), EngineError> {
        let normalized: Vec<String> = servers
            .iter()
            .filter_map(|raw| normalize_dns_server(raw))
            .collect();
        let parsed_addrs: Vec<SocketAddr> = normalized
            .iter()
            .filter_map(|s| s.parse::<SocketAddr>().ok())
            .collect();
        self.platform.set_dns_override(parsed_addrs);
        *self
            .last_dns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = servers.to_vec();
        self.state.lock().await.dns_servers = servers.to_vec();
        self.engine.update_system_dns(normalized.join(","));
        Ok(())
    }

    async fn close_connections(&self, filter: ConnectionCloseFilter) -> Result<u64, EngineError> {
        let active = self.engine.connections();
        if let Some(id) = filter.connection_id.as_deref() {
            if let Ok(seq) = id.parse::<u64>() {
                let exists = active.iter().any(|c| c.seq == seq);
                self.engine.close_connections_by_seq(&[seq]);
                return Ok(u64::from(exists));
            }
            let matched: Vec<u64> = active
                .iter()
                .filter(|c| c.id == id)
                .map(|c| c.seq)
                .collect();
            let count = matched.len() as u64;
            if !matched.is_empty() {
                self.engine.close_connections_by_seq(&matched);
            }
            return Ok(count);
        }

        if let Some(group) = filter.proxy_group.as_deref() {
            let matched: Vec<u64> = active
                .iter()
                .filter(|c| c.chains.iter().any(|hop| hop.as_ref() == group))
                .map(|c| c.seq)
                .collect();
            let count = matched.len() as u64;
            if !matched.is_empty() {
                self.engine.close_connections_by_seq(&matched);
            }
            return Ok(count);
        }

        let count = active.len() as u64;
        self.engine.close_all_connections();
        Ok(count)
    }

    async fn traffic_snapshot(&self) -> Result<TrafficSnapshot, EngineError> {
        let (up_speed, down_speed) = self.engine.traffic_now(false);
        let (up_total, down_total) = self.engine.traffic_total(false);
        let active = self.engine.connections().len() as u64;
        Ok(TrafficSnapshot {
            upload_bytes: u64::try_from(up_total).unwrap_or(0),
            download_bytes: u64::try_from(down_total).unwrap_or(0),
            upload_speed_bps: u64::try_from(up_speed).unwrap_or(0),
            download_speed_bps: u64::try_from(down_speed).unwrap_or(0),
            active_connections: active,
        })
    }

    async fn diagnose(&self) -> Result<EngineDiagnostics, EngineError> {
        let state = self.state.lock().await;
        let faults = self.engine.faults();
        let is_running = self.running.load(Ordering::SeqCst) || self.engine.is_running();
        let runtime_state = if !is_running {
            RuntimeState::Stopped
        } else if !faults.is_empty() {
            RuntimeState::Degraded
        } else {
            RuntimeState::Running
        };
        let notes = faults
            .into_iter()
            .map(|f| format!("{:?} ({}): {}", f.service, f.address, f.message))
            .collect();
        Ok(EngineDiagnostics {
            state: runtime_state,
            engine_name: "concord".to_owned(),
            engine_version: concord_engine::VERSION.to_owned(),
            applied_generation: state.applied_generation,
            applied_digest: state.applied_digest.clone(),
            tun_active: state.tun_active,
            dns_servers: state.dns_servers.clone(),
            notes,
        })
    }
}

#[async_trait]
impl ControllerBackend for ConcordEngineAdapter {
    async fn version(&self) -> String {
        concord_engine::VERSION.to_owned()
    }

    async fn configs_json(&self) -> Value {
        let Some(general) = self.engine.general().await else {
            return json!({ "mode": "rule" });
        };
        json!({
            "port": general.port,
            "socks-port": general.socks_port,
            "redir-port": general.redir_port,
            "tproxy-port": general.tproxy_port,
            "mixed-port": general.mixed_port,
            "allow-lan": general.allow_lan,
            "bind-address": general.bind_address,
            "mode": format!("{:?}", general.mode).to_ascii_lowercase(),
            "log-level": format!("{:?}", general.log_level).to_ascii_lowercase(),
            "ipv6": general.ipv6,
            "tcp-concurrent": general.tcp_concurrent,
            "unified-delay": general.unified_delay,
            "interface-name": general.interface_name,
        })
    }

    async fn proxies_json(&self) -> Value {
        self.proxies_snapshot_json()
    }

    async fn proxy_by_name_json(&self, name: &str) -> Option<Value> {
        self.proxies_snapshot_json().get(name).cloned()
    }

    async fn select_proxy(&self, group: &str, proxy: &str) -> Result<(), EngineError> {
        ConcordEngineAdapter::select_proxy(self, group, proxy).await
    }

    async fn rules_json(&self) -> Value {
        let list: Vec<Value> = self
            .rules()
            .into_iter()
            .map(|r| {
                json!({
                    "type": r.rule_type,
                    "payload": r.payload,
                    "proxy": r.proxy,
                })
            })
            .collect();
        Value::Array(list)
    }

    async fn connections_json(&self) -> Value {
        self.connections_snapshot_json()
    }

    async fn close_all_connections(&self) -> Result<(), EngineError> {
        let _ = self
            .close_connections(ConnectionCloseFilter::default())
            .await?;
        Ok(())
    }

    async fn close_connection(&self, id: &str) -> Result<(), EngineError> {
        let _ = self
            .close_connections(ConnectionCloseFilter {
                connection_id: Some(id.to_owned()),
                proxy_group: None,
            })
            .await?;
        Ok(())
    }

    async fn proxy_providers_json(&self) -> Value {
        let mut out = Map::new();
        for p in self.providers() {
            if p.kind.eq_ignore_ascii_case("proxy") {
                out.insert(
                    p.name.clone(),
                    json!({
                        "name": p.name,
                        "type": p.kind,
                        "vehicleType": p.vehicle_type,
                        "count": p.count,
                        "updatedAt": p.updated_at,
                    }),
                );
            }
        }
        Value::Object(out)
    }

    async fn rule_providers_json(&self) -> Value {
        let mut out = Map::new();
        for p in self.providers() {
            if p.kind.eq_ignore_ascii_case("rule") {
                out.insert(
                    p.name.clone(),
                    json!({
                        "name": p.name,
                        "type": p.kind,
                        "vehicleType": p.vehicle_type,
                        "count": p.count,
                        "behavior": p.behavior,
                        "format": p.format,
                        "updatedAt": p.updated_at,
                    }),
                );
            }
        }
        Value::Object(out)
    }

    async fn flush_fake_ip(&self) -> Result<(), EngineError> {
        ConcordEngineAdapter::flush_fake_ip(self);
        Ok(())
    }

    async fn clear_dns_cache(&self) -> Result<(), EngineError> {
        ConcordEngineAdapter::clear_dns_cache(self);
        Ok(())
    }

    async fn traffic(&self) -> TrafficSnapshot {
        self.traffic_snapshot().await.unwrap_or_default()
    }

    async fn memory_bytes(&self) -> u64 {
        self.engine.memory_stats().rss
    }

    fn subscribe_logs(&self) -> broadcast::Receiver<LogRecord> {
        ConcordEngineAdapter::subscribe_logs(self)
    }
}

/// Weak wrapper used by [`ConcordEngineAdapter::configure_controller`] so the
/// embedded controller's background task never pins the adapter alive past drop.
struct WeakControllerBackend {
    adapter: Weak<ConcordEngineAdapter>,
}

#[async_trait]
impl ControllerBackend for WeakControllerBackend {
    async fn version(&self) -> String {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::version(a.as_ref()).await,
            None => concord_engine::VERSION.to_owned(),
        }
    }

    async fn configs_json(&self) -> Value {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::configs_json(a.as_ref()).await,
            None => json!({ "mode": "rule" }),
        }
    }

    async fn proxies_json(&self) -> Value {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::proxies_json(a.as_ref()).await,
            None => json!({}),
        }
    }

    async fn proxy_by_name_json(&self, name: &str) -> Option<Value> {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::proxy_by_name_json(a.as_ref(), name).await,
            None => None,
        }
    }

    async fn select_proxy(&self, group: &str, proxy: &str) -> Result<(), EngineError> {
        let Some(a) = self.adapter.upgrade() else {
            return Err(EngineError::NotStarted);
        };
        ControllerBackend::select_proxy(a.as_ref(), group, proxy).await
    }

    async fn rules_json(&self) -> Value {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::rules_json(a.as_ref()).await,
            None => json!([]),
        }
    }

    async fn connections_json(&self) -> Value {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::connections_json(a.as_ref()).await,
            None => json!({
                "downloadTotal": 0,
                "uploadTotal": 0,
                "connections": [],
                "memory": 0,
            }),
        }
    }

    async fn close_all_connections(&self) -> Result<(), EngineError> {
        let Some(a) = self.adapter.upgrade() else {
            return Err(EngineError::NotStarted);
        };
        ControllerBackend::close_all_connections(a.as_ref()).await
    }

    async fn close_connection(&self, id: &str) -> Result<(), EngineError> {
        let Some(a) = self.adapter.upgrade() else {
            return Err(EngineError::NotStarted);
        };
        ControllerBackend::close_connection(a.as_ref(), id).await
    }

    async fn proxy_providers_json(&self) -> Value {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::proxy_providers_json(a.as_ref()).await,
            None => json!({}),
        }
    }

    async fn rule_providers_json(&self) -> Value {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::rule_providers_json(a.as_ref()).await,
            None => json!({}),
        }
    }

    async fn flush_fake_ip(&self) -> Result<(), EngineError> {
        let Some(a) = self.adapter.upgrade() else {
            return Err(EngineError::NotStarted);
        };
        ControllerBackend::flush_fake_ip(a.as_ref()).await
    }

    async fn clear_dns_cache(&self) -> Result<(), EngineError> {
        let Some(a) = self.adapter.upgrade() else {
            return Err(EngineError::NotStarted);
        };
        ControllerBackend::clear_dns_cache(a.as_ref()).await
    }

    async fn traffic(&self) -> TrafficSnapshot {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::traffic(a.as_ref()).await,
            None => TrafficSnapshot::default(),
        }
    }

    async fn memory_bytes(&self) -> u64 {
        match self.adapter.upgrade() {
            Some(a) => ControllerBackend::memory_bytes(a.as_ref()).await,
            None => 0,
        }
    }

    fn subscribe_logs(&self) -> broadcast::Receiver<LogRecord> {
        match self.adapter.upgrade() {
            Some(a) => ConcordEngineAdapter::subscribe_logs(a.as_ref()),
            None => {
                let (_tx, rx) = broadcast::channel(1);
                rx
            }
        }
    }
}

async fn attach_udp_token_bridges(
    proxies: &mut [Value],
    bridges: &mut Vec<UdpTokenBridge>,
) -> Result<(), EngineError> {
    for item in proxies {
        let Some(proxy) = item.as_object_mut() else {
            continue;
        };
        let use_token = proxy
            .get("flclashm-udp-token")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !use_token {
            continue;
        }
        let host = proxy
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let port = parse_json_port(proxy.get("port"));
        let user = proxy
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let pass = proxy
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        let bridge = UdpTokenBridge::start(&host, port, &user, &pass)
            .await
            .map_err(|err| EngineError::InvalidConfig(format!("start udp token bridge: {err}")))?;
        proxy.insert("port".to_owned(), Value::from(bridge.port()));
        proxy.remove("flclashm-udp-token");
        bridges.push(bridge);
    }
    Ok(())
}

fn extract_selected_map(root: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(selected) = root.get("selected-map").and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in selected {
        if let Some(target) = v.as_str() {
            out.insert(k.clone(), target.to_owned());
        }
    }
    out
}

fn parse_json_port(value: Option<&Value>) -> u16 {
    let Some(val) = value else {
        return 0;
    };
    if let Some(n) = val.as_u64() {
        return u16::try_from(n).unwrap_or(0);
    }
    if let Some(s) = val.as_str() {
        return s.trim().parse::<u16>().unwrap_or(0);
    }
    0
}

fn normalize_dns_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.parse::<SocketAddr>().is_ok() {
        return Some(trimmed.to_owned());
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, 53).to_string());
    }
    None
}

fn dns_rcode_name(rcode: u16) -> &'static str {
    match rcode {
        0 => "NOERROR",
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        4 => "NOTIMP",
        5 => "REFUSED",
        _ => "UNKNOWN",
    }
}

/// Returns current unix timestamp in milliseconds.
#[allow(dead_code, reason = "helper for timestamped diagnostic events")]
pub(crate) fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
