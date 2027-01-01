//! Cross-backend conformance helpers for registering standard runtime backends.

use std::sync::Arc;

use cordis_backend_native::{NativeBackend, NativeUnloadPolicy};
use cordis_backend_wasm::WasmBackend;
use cordis_loader::hot_reload::HotReloadController;
use cordis_loader::routing::UnifiedArtifactResolver;

/// Registers default [`WasmBackend`] and [`NativeBackend`] instances on `resolver`,
/// wiring `resolver.native_abi_table()` into [`NativeBackend`] for zero-copy dual-lane dispatch.
pub fn register_default_backends(resolver: &UnifiedArtifactResolver) {
    let wasm = WasmBackend::new().expect("initialize WasmBackend");
    let native = NativeBackend::new()
        .with_native_abi_table(Arc::clone(resolver.native_abi_table()));
    resolver.register_backend(wasm);
    resolver.register_backend(native);
}

/// Registers [`WasmBackend`] and [`NativeBackend`] with explicit unload policies on `controller`.
pub fn register_controller_backends(
    controller: &HotReloadController,
    stabby_unload: NativeUnloadPolicy,
    c_abi_unload: NativeUnloadPolicy,
) {
    let wasm = WasmBackend::new().expect("initialize WasmBackend");
    let native = NativeBackend::new()
        .with_native_abi_table(Arc::clone(controller.resolver().native_abi_table()))
        .with_stabby_unload_policy(stabby_unload)
        .with_c_abi_unload_policy(c_abi_unload);
    controller.register_backend(wasm);
    controller.register_backend(native);
}
