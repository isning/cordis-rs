//! WebAssembly (Component Model and Core Wasm) runtime backend for Cordis.

#[cfg(not(target_arch = "wasm32"))]
pub mod backend;
#[cfg(not(target_arch = "wasm32"))]
mod core_host_op;
#[cfg(not(target_arch = "wasm32"))]
pub mod wasi_permissions;
#[cfg(not(target_arch = "wasm32"))]
mod wasm_executor;

#[cfg(not(target_arch = "wasm32"))]
pub use backend::WasmBackend;
#[cfg(not(target_arch = "wasm32"))]
pub use cordis_bundle::WasmBundleExtension;
#[cfg(not(target_arch = "wasm32"))]
pub use wasi_permissions::{
    PermissionedWasmStoreState, build_confined_wasi_ctx, check_wasi_socket_addr,
    check_wasm_outbound_connect, link_permissioned_host_imports,
};
#[cfg(not(target_arch = "wasm32"))]
pub use wasm_executor::{
    CORDIS_WIT_PACKAGE, WasmArtifactKind, WasmComponentDefinition, WasmComponentInstance,
    WasmLoadError, WasmtimeExecutor, detect_wasm_artifact_kind,
};

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
pub(crate) mod test_harness;
