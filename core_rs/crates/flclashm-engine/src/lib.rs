//! Asynchronous engine adapter boundary for FlClashM.
//!
//! Decouples the backend coordinator from the underlying proxy engine so
//! `concord-engine` (and test doubles) can be plugged in without any Android
//! dependency.

use async_trait::async_trait;
use flclashm_api::RuntimeState;
use flclashm_platform::TunSource;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

/// Engine mechanism contract implemented by `concord-engine` in Wave 2.
#[async_trait]
pub trait EngineAdapter: Send + Sync {
    /// Installs a newly compiled configuration into the engine.
    async fn apply_config(&self, config: &EngineConfig) -> Result<(), EngineError>;

    /// Starts the engine data plane.
    async fn start(&self) -> Result<(), EngineError>;

    /// Stops the engine data plane and fences any prior asynchronous start.
    async fn stop(&self) -> Result<(), EngineError>;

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
