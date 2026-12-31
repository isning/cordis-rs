//! Precompiled Wasmtime component bindings for `cordis:plugin@0.4.0`.
//!
//! Host resource marker types are intentionally left unmapped (no `with:`) so
//! this crate compiles once as a cold leaf with zero reverse coupling to host
//! executor crates.

cordis_plugin_abi::with_cordis_plugin_wit!(wasmtime::component::bindgen, {
    world: "plugin",
    imports: { default: async | trappable },
    exports: { default: async },
});
