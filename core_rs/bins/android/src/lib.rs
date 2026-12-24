//! Thin Android host library crate (`libflclashm.so`).
//!
//! Exposes the minimal Android host adapter stub and version entrypoints
//! without C++ or JNI dependencies during Wave 0 so `aarch64-linux-android`
//! compilation stays fast and reproducible.

use std::sync::{Arc, Mutex};

use flclashm_api::API_VERSION;
use flclashm_compiler::DefaultProfileCompiler;
use flclashm_coordinator::{
    CoordinatorDeps, NoopTransportSupervisor, RuntimeCoordinator, RuntimeCoordinatorHandle,
};
use flclashm_engine::EngineAdapter;
use flclashm_platform::{
    HostPaths, NetworkSnapshot, PlatformError, PlatformHost, ProcessInfo, ProcessQuery,
};
use flclashm_service::{BackendService, InMemoryStore, ServiceError};

/// Crate version of the Android Rust core wrapper.
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// C ABI entrypoint returning the supported backend API version (`1`).
#[allow(unsafe_code, reason = "C ABI version symbol for Android cdylib")]
#[unsafe(no_mangle)]
pub extern "C" fn flclashm_core_api_version() -> u32 {
    API_VERSION
}

/// Stub [`PlatformHost`] implementation for Android (JNI hooks wired in later waves).
#[derive(Debug)]
pub struct AndroidPlatformHost {
    paths: HostPaths,
    self_packages: Vec<String>,
    network: Mutex<NetworkSnapshot>,
}

impl AndroidPlatformHost {
    /// Creates an Android host bound to the application's private directory layout.
    pub fn new(paths: HostPaths, self_packages: Vec<String>) -> Self {
        Self {
            paths,
            self_packages,
            network: Mutex::new(NetworkSnapshot::default()),
        }
    }

    /// Updates the cached network snapshot pushed from Android ConnectivityManager.
    pub fn update_network(&self, snapshot: NetworkSnapshot) {
        *self
            .network
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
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
        #[cfg(target_os = "android")]
        {
            Err(PlatformError::Unsupported(
                "Android VpnService.protect JNI callback is not yet wired".to_owned(),
            ))
        }
        #[cfg(not(target_os = "android"))]
        {
            Err(PlatformError::Unsupported(
                "AndroidPlatformHost.protect_socket requires Android runtime".to_owned(),
            ))
        }
    }

    fn resolve_process(&self, _query: &ProcessQuery) -> Result<Option<ProcessInfo>, PlatformError> {
        Ok(None)
    }

    fn paths(&self) -> &HostPaths {
        &self.paths
    }

    fn emit_event(&self, _event: &[u8]) {}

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

/// Constructs an Android [`BackendService`] instance backed by [`AndroidPlatformHost`].
pub fn create_android_service(
    instance_id: impl Into<String>,
    paths: HostPaths,
    self_packages: Vec<String>,
) -> Result<BackendService, ServiceError> {
    let host = Arc::new(AndroidPlatformHost::new(paths, self_packages));
    let compiler = Arc::new(DefaultProfileCompiler::default());
    let store = Arc::new(InMemoryStore::new());
    BackendService::open(instance_id, host, compiler, store)
}

/// Spawns an Android [`RuntimeCoordinator`] backed by [`AndroidPlatformHost`] and the given engine.
pub fn spawn_android_coordinator(
    instance_id: impl Into<String>,
    paths: HostPaths,
    self_packages: Vec<String>,
    engine: Arc<dyn EngineAdapter>,
) -> RuntimeCoordinatorHandle {
    RuntimeCoordinator::spawn(CoordinatorDeps {
        instance_id: instance_id.into(),
        host: Arc::new(AndroidPlatformHost::new(paths, self_packages)),
        compiler: Arc::new(DefaultProfileCompiler::default()),
        engine,
        transports: Arc::new(NoopTransportSupervisor),
        channel_capacity: 32,
    })
}

#[cfg(test)]
mod tests {
    use flclashm_api::API_VERSION;
    use flclashm_platform::{HostPaths, PlatformError, PlatformHost};

    use super::{
        AndroidPlatformHost, CORE_VERSION, create_android_service, flclashm_core_api_version,
    };

    #[test]
    fn android_wrapper_exports_api_version_and_opens_service() {
        assert_eq!(flclashm_core_api_version(), API_VERSION);
        assert!(!CORE_VERSION.is_empty());

        let host = AndroidPlatformHost::new(
            HostPaths::from_root("/data/user/0/com.makriq.flclash"),
            vec!["com.makriq.flclash".to_owned()],
        );
        assert_eq!(host.platform_name(), "android");
        assert!(matches!(
            host.protect_socket(-1),
            Err(PlatformError::InvalidFd(-1))
        ));

        let service = create_android_service(
            "android-1",
            HostPaths::from_root("/data/user/0/com.makriq.flclash"),
            vec!["com.makriq.flclash".to_owned()],
        )
        .expect("open android service");
        assert_eq!(service.capabilities().platform, "android");
    }
}
