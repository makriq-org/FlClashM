//! Asynchronous engine adapter boundary and direct `concord` embedding for FlClashM.
//!
//! Decouples the backend coordinator from the underlying proxy engine so
//! `concord-engine` (and test doubles) can be plugged in without any Android
//! dependency.

#[cfg(any(not(target_os = "android"), feature = "concord-native"))]
pub mod concord;
pub mod controller;
pub mod diagnostics;
pub mod udp_token_bridge;

use std::collections::BTreeMap;

use async_trait::async_trait;
use flclashm_api::{EngineCommand, RuntimeState};
use flclashm_platform::TunSource;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(any(not(target_os = "android"), feature = "concord-native"))]
pub use concord::ConcordEngineAdapter;
pub use controller::{
    ControllerBackend, ControllerConfig, ControllerCorsConfig, EmbeddedController,
};
pub use diagnostics::{
    CONCORD_NATIVE_SERVICES, DEFAULT_PROBE_TIMEOUT, DELAY_FAILED, DELAY_TIMED_OUT, DelayResult,
    DnsQueryResult, OUTBOUND_IP_MAX_BODY, OutboundIpResult, ProbeRequest, ProbeResult,
    SERVICE_AVAILABLE, SERVICE_BLOCKED, SERVICE_COMING_SOON, SERVICE_DISALLOWED_ISP,
    SERVICE_FAILED, SERVICE_ORIGINALS_ONLY, SERVICE_RESTRICTED, SERVICE_TIMEOUT,
    SERVICE_UNAVAILABLE, SERVICE_UNSUPPORTED_REGION, ServiceCheckItem, mentions_public_ip,
    run_http_probe,
};
pub use udp_token_bridge::{
    BridgeError, DEFAULT_UDP_BRIDGE_IDLE_TIMEOUT, UdpTokenBridge, is_valid_socks5_udp_packet,
};

/// Errors returned by an [`EngineAdapter`] implementation.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("invalid engine configuration: {0}")]
    InvalidConfig(String),

    #[error("engine is not started")]
    NotStarted,

    #[error("engine start failed: {0}")]
    StartFailed(String),

    #[error("engine stop failed: {0}")]
    StopFailed(String),

    #[error("TUN lifecycle failed: {0}")]
    TunFailed(String),

    #[error("DNS update failed: {0}")]
    DnsUpdateFailed(String),

    #[error("connection close failed: {0}")]
    ConnectionCloseFailed(String),

    #[error("engine diagnostics unavailable: {0}")]
    DiagnosticsUnavailable(String),

    #[error("engine operation cancelled")]
    Cancelled,

    #[error("enable a proxy port or turn on VPN before starting")]
    NoIngress,
}

/// Sealed configuration handoff passed to [`EngineAdapter::apply_config`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineConfig {
    pub generation: u64,
    pub digest: String,
    pub payload_json: String,
}

/// TUN configuration parameters passed alongside [`TunSource`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunOptions {
    pub mtu: u32,
    pub ipv4_address: Option<String>,
    pub ipv6_address: Option<String>,
    pub auto_route: bool,
    pub strict_route: bool,
}

impl Default for TunOptions {
    fn default() -> Self {
        Self {
            mtu: 9000,
            ipv4_address: Some("172.19.0.1/30".to_owned()),
            ipv6_address: None,
            auto_route: false,
            strict_route: false,
        }
    }
}

/// Filter selecting which active connections should be closed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionCloseFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_group: Option<String>,
}

/// Snapshot of a single proxy group in the engine's live routing graph.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingGroup {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub now: String,
    #[serde(default)]
    pub fixed: String,
    #[serde(default)]
    pub test_url: String,
    #[serde(default)]
    pub expected_status: String,
    #[serde(default)]
    pub alive: BTreeMap<String, bool>,
}

/// Snapshot of the engine's live routing graph used for pure demand evaluation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingGraph {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub groups: BTreeMap<String, RoutingGroup>,
    #[serde(default)]
    pub dialer_proxies: BTreeMap<String, String>,
}

/// Point-in-time traffic counters reported by the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSnapshot {
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub upload_speed_bps: u64,
    pub download_speed_bps: u64,
    pub active_connections: u64,
}

/// Diagnostic snapshot returned by [`EngineAdapter::diagnose`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineDiagnostics {
    pub state: RuntimeState,
    pub engine_name: String,
    pub engine_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_digest: Option<String>,
    pub tun_active: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dns_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Rule entry returned by engine inspection and `/rules`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleInfo {
    #[serde(rename = "type")]
    pub rule_type: String,
    pub payload: String,
    pub proxy: String,
}

/// Proxy or rule provider summary returned by engine inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub vehicle_type: String,
    pub count: u64,
    pub path: String,
    pub updated_at: String,
    pub behavior: String,
    pub format: String,
}

/// Log severity level matching Clash/Concord log streaming semantics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Warning,
    Error,
    Silent,
}

impl LogLevel {
    /// Parses a Clash log level string (`debug`, `info`, `warning`, `error`, `silent`).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Self::Debug,
            "info" => Self::Info,
            "warning" | "warn" => Self::Warning,
            "error" => Self::Error,
            "silent" => Self::Silent,
            _ => Self::Info,
        }
    }

    /// Returns the Clash wire representation of this log level.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Silent => "silent",
        }
    }
}

/// Single engine log line published over `/logs` WebSocket streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    pub level: LogLevel,
    pub payload: String,
}

/// Engine mechanism contract implemented by [`ConcordEngineAdapter`] and test doubles.
#[async_trait]
pub trait EngineAdapter: Send + Sync {
    /// Installs a newly compiled configuration into the engine.
    async fn apply_config(&self, config: &EngineConfig) -> Result<(), EngineError>;

    /// Applies live general/controller settings in-place without restarting the VPN or transports.
    ///
    /// Returns `Ok(true)` if applied in-place, `Ok(false)` to fall back to a full `apply_config`.
    async fn apply_live_settings(
        &self,
        _old: &EngineConfig,
        _next: &EngineConfig,
    ) -> Result<bool, EngineError> {
        Ok(false)
    }

    /// Applies proxy group selections in-place without restarting the VPN or transports.
    ///
    /// Returns `Ok(true)` if applied in-place, `Ok(false)` to fall back to a full `apply_config`.
    async fn apply_selection(
        &self,
        _old: &EngineConfig,
        _next: &EngineConfig,
    ) -> Result<bool, EngineError> {
        Ok(false)
    }

    /// Returns the engine's current live proxy group selections (`group -> now`),
    /// when supported and initialized.
    async fn live_selections(&self) -> Option<BTreeMap<String, String>> {
        None
    }

    /// Routing and active connection chains, only requested for demand-managed nodes.
    fn routing_snapshot(&self) -> (RoutingGraph, Vec<Vec<String>>) {
        Default::default()
    }

    /// Refresh a group member's health after its listener becomes ready.
    async fn probe_member(&self, _proxy: &str, _url: &str, _status: &str) -> bool {
        false
    }

    /// Verifies that the applied configuration exposes at least one usable ingress
    /// (VPN/TUN or proxy listener), returning [`EngineError::NoIngress`] if none is active.
    async fn check_ingress(&self) -> Result<(), EngineError> {
        Ok(())
    }

    /// Executes an arbitrary runtime engine command (`dns.clear`, `traffic.reset`, etc.).
    async fn execute_command(&self, _command: &EngineCommand) -> Result<(), EngineError> {
        Ok(())
    }

    /// Starts the engine data plane.
    async fn start(&self) -> Result<(), EngineError>;

    /// Stops the engine data plane and fences any prior asynchronous start.
    async fn stop(&self) -> Result<(), EngineError>;

    /// Stops the engine and releases all resources associated with the previous plan
    /// (controller, UDP token bridges, and cached config/state) for full data reset.
    async fn forget(&self) -> Result<(), EngineError> {
        self.stop().await
    }

    /// Attaches and starts the TUN interface from the given [`TunSource`].
    async fn start_tun(&self, source: TunSource, options: TunOptions) -> Result<(), EngineError>;

    /// Detaches and stops the active TUN interface.
    async fn stop_tun(&self) -> Result<(), EngineError>;

    /// Updates upstream system DNS servers observed by the platform.
    async fn update_dns(&self, servers: &[String]) -> Result<(), EngineError>;

    /// Closes active connections matching `filter`, returning the count closed.
    async fn close_connections(&self, filter: ConnectionCloseFilter) -> Result<u64, EngineError>;

    /// Reads current traffic counters and active connection count.
    async fn traffic_snapshot(&self) -> Result<TrafficSnapshot, EngineError>;

    /// Returns a read-only diagnostic snapshot of the engine state.
    async fn diagnose(&self) -> Result<EngineDiagnostics, EngineError>;
}

/// In-memory [`EngineAdapter`] test double for host tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use flclashm_api::RuntimeState;
    use flclashm_platform::TunSource;

    use super::{
        ConnectionCloseFilter, EngineAdapter, EngineConfig, EngineDiagnostics, EngineError,
        TrafficSnapshot, TunOptions,
    };

    #[derive(Debug, Default)]
    struct MockEngineState {
        running: bool,
        applied: Option<EngineConfig>,
        tun: Option<(TunSource, TunOptions)>,
        dns: Vec<String>,
        closed_calls: usize,
        fail_next_apply: Option<String>,
        no_ingress: bool,
    }

    /// Deterministic mock [`EngineAdapter`] for unit tests.
    #[derive(Debug, Default)]
    pub struct MockEngineAdapter {
        state: Mutex<MockEngineState>,
    }

    impl MockEngineAdapter {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn set_fail_next_apply(&self, message: Option<String>) {
            self.state
                .lock()
                .expect("mock engine lock poisoned")
                .fail_next_apply = message;
        }

        pub fn set_no_ingress(&self, no_ingress: bool) {
            self.state
                .lock()
                .expect("mock engine lock poisoned")
                .no_ingress = no_ingress;
        }

        pub fn is_running(&self) -> bool {
            self.state
                .lock()
                .expect("mock engine lock poisoned")
                .running
        }

        pub fn applied_generation(&self) -> Option<u64> {
            self.state
                .lock()
                .expect("mock engine lock poisoned")
                .applied
                .as_ref()
                .map(|cfg| cfg.generation)
        }
    }

    #[async_trait]
    impl EngineAdapter for MockEngineAdapter {
        async fn check_ingress(&self) -> Result<(), EngineError> {
            if self
                .state
                .lock()
                .expect("mock engine lock poisoned")
                .no_ingress
            {
                Err(EngineError::NoIngress)
            } else {
                Ok(())
            }
        }

        async fn apply_config(&self, config: &EngineConfig) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            if let Some(msg) = state.fail_next_apply.take() {
                return Err(EngineError::InvalidConfig(msg));
            }
            state.applied = Some(config.clone());
            Ok(())
        }

        async fn start(&self) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            state.running = true;
            Ok(())
        }

        async fn stop(&self) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            state.running = false;
            state.tun = None;
            Ok(())
        }

        async fn forget(&self) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            state.running = false;
            state.applied = None;
            state.tun = None;
            state.dns.clear();
            Ok(())
        }

        async fn start_tun(
            &self,
            source: TunSource,
            options: TunOptions,
        ) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            if !state.running {
                return Err(EngineError::NotStarted);
            }
            state.tun = Some((source, options));
            Ok(())
        }

        async fn stop_tun(&self) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            state.tun = None;
            Ok(())
        }

        async fn update_dns(&self, servers: &[String]) -> Result<(), EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            state.dns = servers.to_vec();
            Ok(())
        }

        async fn close_connections(
            &self,
            _filter: ConnectionCloseFilter,
        ) -> Result<u64, EngineError> {
            let mut state = self.state.lock().expect("mock engine lock poisoned");
            state.closed_calls += 1;
            Ok(0)
        }

        async fn traffic_snapshot(&self) -> Result<TrafficSnapshot, EngineError> {
            Ok(TrafficSnapshot::default())
        }

        async fn diagnose(&self) -> Result<EngineDiagnostics, EngineError> {
            let state = self.state.lock().expect("mock engine lock poisoned");
            Ok(EngineDiagnostics {
                state: if state.running {
                    RuntimeState::Running
                } else {
                    RuntimeState::Stopped
                },
                engine_name: "mock".to_owned(),
                engine_version: "0.0.0".to_owned(),
                applied_generation: state.applied.as_ref().map(|c| c.generation),
                applied_digest: state.applied.as_ref().map(|c| c.digest.clone()),
                tun_active: state.tun.is_some(),
                dns_servers: state.dns.clone(),
                notes: Vec::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionCloseFilter, EngineConfig, TunOptions};
    use flclashm_platform::TunSource;

    #[test]
    fn engine_config_and_tun_options_round_trip() {
        let cfg = EngineConfig {
            generation: 3,
            digest: "deadbeef".to_owned(),
            payload_json: "{}".to_owned(),
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: EngineConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, cfg);

        let tun = TunSource::Fd(19);
        let opts = TunOptions::default();
        assert_eq!(opts.mtu, 9000);
        assert_eq!(tun, TunSource::Fd(19));

        let filter = ConnectionCloseFilter::default();
        assert!(filter.connection_id.is_none());
    }
}
