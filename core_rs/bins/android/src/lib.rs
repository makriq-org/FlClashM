//! Android host library crate (`libflclashm.so`).
//!
//! Composes all 6 FlClashM Rust backend crates into [`AndroidBackendRuntime`]
//! and exposes the direct Android JNI symbols for `com.follow.clashx.core.Core`
//! without C++, CMake, or Go shared libraries.

pub mod broker;
pub mod compiler;
#[cfg(target_os = "android")]
mod jni_bridge;
pub mod runtime;

use std::sync::Arc;

use flclashm_api::API_VERSION;
use flclashm_compiler::DefaultProfileCompiler;
use flclashm_coordinator::{
    CoordinatorDeps, NoopTransportSupervisor, RuntimeCoordinator, RuntimeCoordinatorHandle,
};
use flclashm_engine::EngineAdapter;
use flclashm_platform::HostPaths;
use flclashm_service::{BackendService, InMemoryStore, ServiceError};

pub use broker::{AndroidPlatformBroker, EventCallback, EventSinkHub};
pub use compiler::{AndroidProfileCompiler, validate_isolated_file};
pub use runtime::{
    ALLOWED_BACKEND_PACKAGES, AndroidBackendRuntime, AndroidPlatformHost,
    CoordinatorRuntimeDelegate, TunCallbackBridge, android_host_paths, backend_node_port_offset,
    valid_backend_host,
};

/// Crate version of the Android Rust core wrapper.
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// C ABI entrypoint returning the supported backend API version (`1`).
#[allow(unsafe_code, reason = "C ABI version symbol for Android cdylib")]
#[unsafe(no_mangle)]
pub extern "C" fn flclashm_core_api_version() -> u32 {
    API_VERSION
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
