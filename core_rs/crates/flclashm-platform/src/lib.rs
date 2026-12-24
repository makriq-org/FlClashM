//! Cross-platform host abstraction for FlClashM Rust backend.
//!
//! This crate intentionally contains no JNI, Android SDK, or OS-specific
//! bindings so all backend crates remain portable and testable on any host OS.

use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by a [`PlatformHost`] implementation.
#[derive(Debug, Error)]
pub enum PlatformError {
    /// Socket file descriptor is negative or otherwise invalid.
    #[error("invalid socket file descriptor: {0}")]
    InvalidFd(i32),

    /// Host failed to protect a socket from VPN routing loops.
    #[error("failed to protect socket fd {fd}: {message}")]
    ProtectSocketFailed { fd: i32, message: String },

    /// Host failed to resolve process metadata for a connection tuple.
    #[error("process lookup failed: {0}")]
    ProcessLookupFailed(String),

    /// Host failed to deliver a backend event payload.
    #[error("event emission failed: {0}")]
    EventEmitFailed(String),

    /// Operation is unsupported on the current platform.
    #[error("unsupported platform operation: {0}")]
    Unsupported(String),

    /// Underlying I/O error.
    #[error("platform I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Private application directories supplied by the trusted platform host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPaths {
    /// Persistent backend state directory (profiles, journals, runtime state).
    pub data_dir: PathBuf,
    /// Ephemeral cache directory.
    pub cache_dir: PathBuf,
    /// Runtime working directory (sockets, transient transport configs).
    pub runtime_dir: PathBuf,
    /// Directory containing raw profile files.
    pub profiles_dir: PathBuf,
    /// Directory containing read-only runtime assets (geo databases, transport binaries).
    pub assets_dir: PathBuf,
}

impl HostPaths {
    /// Creates a standard directory layout rooted under a single base path.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let base = root.into();
        Self {
            data_dir: base.join("data"),
            cache_dir: base.join("cache"),
            runtime_dir: base.join("runtime"),
            profiles_dir: base.join("profiles"),
            assets_dir: base.join("assets"),
        }
    }
}

/// Source of a TUN interface handed to the engine adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum TunSource {
    /// Detached file descriptor provided by Android `VpnService.Builder.establish()`.
    Fd(i32),
    /// Named OS TUN device for future desktop targets (e.g. `flclashm0`, `utun4`).
    SystemDevice(String),
}

/// Transport type reported by the host network monitor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkTransport {
    #[default]
    Unknown,
    Wifi,
    Cellular,
    Ethernet,
    Vpn,
    Other,
}

impl NetworkTransport {
    /// Returns the wire representation shared with API v1 snapshots.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Wifi => "wifi",
            Self::Cellular => "cellular",
            Self::Ethernet => "ethernet",
            Self::Vpn => "vpn",
            Self::Other => "other",
        }
    }
}

/// Snapshot of host network and power observations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSnapshot {
    pub sequence: u64,
    pub available: bool,
    pub validated: bool,
    pub transport: NetworkTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dns_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_handle: Option<i64>,
    pub screen_on: bool,
    pub dozing: bool,
}

/// L4 transport protocol for process ownership lookups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessProtocol {
    Tcp,
    Udp,
}

/// Connection tuple passed to [`PlatformHost::resolve_process`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessQuery {
    pub protocol: ProcessProtocol,
    pub source: SocketAddr,
    pub destination: SocketAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
}

/// Resolved process/application identity for routing rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
}

/// Platform host boundary implemented by Android (and future desktop hosts).
pub trait PlatformHost: Send + Sync {
    /// Canonical platform identifier reported in `capabilities` (e.g. `"android"`).
    fn platform_name(&self) -> &'static str;

    /// Protects an outbound socket descriptor so it bypasses the active VPN/TUN.
    fn protect_socket(&self, fd: i32) -> Result<(), PlatformError>;

    /// Resolves owning process or package information for a socket connection.
    fn resolve_process(&self, query: &ProcessQuery) -> Result<Option<ProcessInfo>, PlatformError>;

    /// Returns the immutable application directory layout.
    fn paths(&self) -> &HostPaths;

    /// Emits a serialized backend event frame to the host UI/event sink.
    fn emit_event(&self, event: &[u8]);

    /// Returns the latest observed network snapshot.
    fn network_snapshot(&self) -> NetworkSnapshot {
        NetworkSnapshot::default()
    }

    /// Returns package identifiers belonging to the host application itself
    /// (used by security policy to enforce self-bypass on Android).
    fn self_packages(&self) -> &[String] {
        &[]
    }
}

/// Deterministic in-memory [`PlatformHost`] for cross-platform host tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::{
        HostPaths, NetworkSnapshot, PlatformError, PlatformHost, ProcessInfo, ProcessQuery,
    };

    /// In-memory mock implementation of [`PlatformHost`].
    #[derive(Debug)]
    pub struct MockPlatformHost {
        platform: &'static str,
        paths: HostPaths,
        self_packages: Vec<String>,
        protected_fds: Mutex<Vec<i32>>,
        protect_error: Mutex<Option<String>>,
        processes: Mutex<HashMap<ProcessQuery, ProcessInfo>>,
        events: Mutex<Vec<Vec<u8>>>,
        network: Mutex<NetworkSnapshot>,
    }

    impl MockPlatformHost {
        /// Creates a new mock host with directories rooted at `root`.
        pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
            Self {
                platform: "android",
                paths: HostPaths::from_root(root),
                self_packages: vec!["com.makriq.flclash".to_owned()],
                protected_fds: Mutex::new(Vec::new()),
                protect_error: Mutex::new(None),
                processes: Mutex::new(HashMap::new()),
                events: Mutex::new(Vec::new()),
                network: Mutex::new(NetworkSnapshot {
                    sequence: 1,
                    available: true,
                    validated: true,
                    screen_on: true,
                    ..NetworkSnapshot::default()
                }),
            }
        }

        /// Overrides the reported platform identifier.
        pub fn with_platform(mut self, platform: &'static str) -> Self {
            self.platform = platform;
            self
        }

        /// Overrides self package identifiers.
        pub fn with_self_packages(mut self, packages: Vec<String>) -> Self {
            self.self_packages = packages;
            self
        }

        /// Injects an error to be returned by subsequent `protect_socket` calls.
        pub fn set_protect_error(&self, error: Option<String>) {
            *self.protect_error.lock().expect("mock lock poisoned") = error;
        }

        /// Registers a deterministic process resolution result.
        pub fn insert_process(&self, query: ProcessQuery, info: ProcessInfo) {
            self.processes
                .lock()
                .expect("mock lock poisoned")
                .insert(query, info);
        }

        /// Updates the reported network snapshot.
        pub fn set_network_snapshot(&self, snapshot: NetworkSnapshot) {
            *self.network.lock().expect("mock lock poisoned") = snapshot;
        }

        /// Returns all file descriptors successfully passed to `protect_socket`.
        pub fn protected_fds(&self) -> Vec<i32> {
            self.protected_fds
                .lock()
                .expect("mock lock poisoned")
                .clone()
        }

        /// Returns all raw event frames emitted through `emit_event`.
        pub fn emitted_events(&self) -> Vec<Vec<u8>> {
            self.events.lock().expect("mock lock poisoned").clone()
        }
    }

    impl PlatformHost for MockPlatformHost {
        fn platform_name(&self) -> &'static str {
            self.platform
        }

        fn protect_socket(&self, fd: i32) -> Result<(), PlatformError> {
            if fd < 0 {
                return Err(PlatformError::InvalidFd(fd));
            }
            if let Some(message) = self
                .protect_error
                .lock()
                .expect("mock lock poisoned")
                .clone()
            {
                return Err(PlatformError::ProtectSocketFailed { fd, message });
            }
            self.protected_fds
                .lock()
                .expect("mock lock poisoned")
                .push(fd);
            Ok(())
        }

        fn resolve_process(
            &self,
            query: &ProcessQuery,
        ) -> Result<Option<ProcessInfo>, PlatformError> {
            Ok(self
                .processes
                .lock()
                .expect("mock lock poisoned")
                .get(query)
                .cloned())
        }

        fn paths(&self) -> &HostPaths {
            &self.paths
        }

        fn emit_event(&self, event: &[u8]) {
            self.events
                .lock()
                .expect("mock lock poisoned")
                .push(event.to_vec());
        }

        fn network_snapshot(&self) -> NetworkSnapshot {
            self.network.lock().expect("mock lock poisoned").clone()
        }

        fn self_packages(&self) -> &[String] {
            &self.self_packages
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::test_support::MockPlatformHost;
    use super::{
        NetworkTransport, PlatformError, PlatformHost, ProcessInfo, ProcessProtocol, ProcessQuery,
        TunSource,
    };

    #[test]
    fn mock_platform_host_records_sockets_events_and_processes() {
        let host = MockPlatformHost::new("/tmp/flclashm-test");
        assert_eq!(host.platform_name(), "android");
        assert_eq!(host.self_packages(), &["com.makriq.flclash"]);

        host.protect_socket(42).expect("valid fd should succeed");
        assert_eq!(host.protected_fds(), vec![42]);

        let err = host.protect_socket(-1).expect_err("negative fd must fail");
        assert!(matches!(err, PlatformError::InvalidFd(-1)));

        let query = ProcessQuery {
            protocol: ProcessProtocol::Tcp,
            source: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000),
            destination: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443),
            uid: Some(10123),
        };
        let expected = ProcessInfo {
            uid: Some(10123),
            pid: Some(999),
            package_name: Some("org.example.app".to_owned()),
            executable: None,
        };
        host.insert_process(query.clone(), expected.clone());
        assert_eq!(host.resolve_process(&query).unwrap(), Some(expected));

        host.emit_event(br#"{"seq":1}"#);
        assert_eq!(host.emitted_events(), vec![br#"{"seq":1}"#.to_vec()]);
    }

    #[test]
    fn tun_source_and_network_transport_variants_are_serializable() {
        assert_eq!(NetworkTransport::Wifi.as_str(), "wifi");
        let android_tun = TunSource::Fd(17);
        let desktop_tun = TunSource::SystemDevice("flclashm0".to_owned());
        assert_ne!(android_tun, desktop_tun);
    }
}
