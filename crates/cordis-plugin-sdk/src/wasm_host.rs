//! Host import bridge for `wasm32` (`cordis:plugin@0.2.0` Wasm Component guests).
//!
//! A `wasm32-wasip2` guest component generated against `cordis-plugin.wit`
//! registers its WIT `host` import bindings via [`install_wasm_host_ops`] before
//! invoking `Context::from_wasm_root()`, allowing identical `cordis-plugin-sdk`
//! `Context` code (`provide`, `service`, `new_service_realm`,
//! `with_service_realms`, `with_child_scope`, `emit_event`, `open_stream`, etc.)
//! to execute across Static, Stabby, and Wasm targets.

use std::sync::{Arc, OnceLock};

use crate::portable_codec::WireCodec;
use crate::{PluginError, PluginResult};

/// Low-level WIT `cordis:plugin/host@0.2.0` import table supplied by a Wasm
/// Component guest's generated bindings.
pub trait WasmHostOps: Send + Sync + 'static {
    /// `host::log(level, target, message)`
    fn log(&self, level: u8, target: &str, message: &str);
    /// `host::caller-plugin-id()`
    fn caller_plugin_id(&self) -> Option<String>;
    /// `host::caller-has-permission(permission-id)`
    fn caller_has_permission(&self, permission_id: &str) -> bool;
    /// `host::container-dir(kind)`
    fn container_dir(&self, kind: u8) -> Option<String>;
    /// `host::provide-service(ctx-handle, service-name, codecs)`
    fn provide_service(
        &self,
        ctx_handle: u64,
        service_name: &str,
        codecs: &[WireCodec],
    ) -> PluginResult<u64>;
    /// `host::unpublish-service(pub-id)`
    fn unpublish_service(&self, pub_id: u64) -> PluginResult<()>;
    /// `host::negotiate-service-codec(ctx-handle, service-name, consumer-codecs)`
    fn negotiate_service_codec(
        &self,
        ctx_handle: u64,
        service_name: &str,
        consumer_codecs: &[WireCodec],
    ) -> PluginResult<Option<WireCodec>>;
    /// `host::call-service(ctx-handle, service-name, method, codec, payload)`
    fn call_service(
        &self,
        ctx_handle: u64,
        service_name: &str,
        method: &str,
        codec: WireCodec,
        payload: &[u8],
    ) -> PluginResult<Vec<u8>>;
    /// `host::new-service-realm()`
    fn new_service_realm(&self) -> PluginResult<u64>;
    /// `host::with-isolated-service(ctx-handle, service-name)`
    fn with_isolated_service(&self, ctx_handle: u64, service_name: &str) -> PluginResult<u64>;
    /// `host::with-service-realms(ctx-handle, realms)`
    fn with_service_realms(
        &self,
        ctx_handle: u64,
        realms: &[(String, u64)],
    ) -> PluginResult<u64>;
    /// `host::scope(ctx-handle)`
    fn scope(&self, ctx_handle: u64) -> PluginResult<u64>;
    /// `host::with-child-scope(ctx-handle)`
    fn with_child_scope(&self, ctx_handle: u64) -> PluginResult<u64>;
    /// `host::drop-handle(kind, handle-id)`
    fn drop_handle(&self, kind: u8, handle_id: u64);
    /// `host::emit-event(ctx-handle, event-name, scoped, codec, payload, origin-tag)`
    fn emit_event(
        &self,
        ctx_handle: u64,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: &[u8],
        origin_tag: Option<u64>,
    ) -> PluginResult<()>;
    /// `host::query-event(ctx-handle, event-name, scoped, codec, payload, origin-tag)`
    fn query_event(
        &self,
        ctx_handle: u64,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: &[u8],
        origin_tag: Option<u64>,
    ) -> PluginResult<Option<Vec<u8>>>;
    /// `host::waterfall-event(ctx-handle, event-name, scoped, codec, payload, origin-tag)`
    fn waterfall_event(
        &self,
        ctx_handle: u64,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: &[u8],
        origin_tag: Option<u64>,
    ) -> PluginResult<Vec<u8>>;
    /// `host::stream-open(ctx-handle, initial-credit)`
    fn stream_open(&self, ctx_handle: u64, initial_credit: u32) -> PluginResult<(u64, u64)>;
    /// `host::stream-send(tx-handle, codec, payload)`
    fn stream_send(&self, tx_handle: u64, codec: WireCodec, payload: &[u8]) -> PluginResult<()>;
    /// `host::stream-recv(rx-handle)`
    fn stream_recv(&self, rx_handle: u64) -> PluginResult<Option<(WireCodec, Vec<u8>)>>;
    /// `host::stream-grant(rx-handle, credit)`
    fn stream_grant(&self, rx_handle: u64, credit: u32) -> PluginResult<()>;
    /// `host::stream-close(handle)`
    fn stream_close(&self, handle: u64) -> PluginResult<()>;
}

static WASM_HOST_OPS: OnceLock<Arc<dyn WasmHostOps>> = OnceLock::new();

/// Install the WIT `cordis:plugin/host@0.2.0` import adapter for this Wasm
/// Component guest.
pub fn install_wasm_host_ops(ops: Arc<dyn WasmHostOps>) -> Result<(), Arc<dyn WasmHostOps>> {
    WASM_HOST_OPS.set(ops)
}

fn ops() -> PluginResult<&'static Arc<dyn WasmHostOps>> {
    WASM_HOST_OPS.get().ok_or_else(|| {
        PluginError::with_code(
            "cordis/wasm-host-uninitialized",
            "wasm host ops have not been installed via install_wasm_host_ops",
        )
    })
}

/// Owned handle to a host-side Wasm context (`0` = root active context,
/// non-`0` = derived context auto-dropped via `host::drop-handle`).
#[derive(Debug)]
pub(crate) struct WasmContextHandle {
    pub(crate) id: u64,
}

impl WasmContextHandle {
    pub(crate) const fn root() -> Self {
        Self { id: 0 }
    }

    pub(crate) const fn derived(id: u64) -> Self {
        Self { id }
    }
}

impl Drop for WasmContextHandle {
    fn drop(&mut self) {
        if self.id != 0 {
            drop_handle(
                cordis_plugin_abi::c_abi_v1::HANDLE_KIND_DERIVED_CONTEXT,
                self.id,
            );
        }
    }
}

/// Owned handle guard for host-side Wasm `ServiceRealm` and `Scope` handles.
#[derive(Debug)]
pub(crate) struct WasmHandleGuard {
    pub(crate) kind: u8,
    pub(crate) id: u64,
}

impl Drop for WasmHandleGuard {
    fn drop(&mut self) {
        if self.id != 0 {
            drop_handle(self.kind, self.id);
        }
    }
}

pub(crate) fn log(level: u8, target: &str, message: &str) {
    if let Some(host) = WASM_HOST_OPS.get() {
        host.log(level, target, message);
    }
}

pub(crate) fn caller_plugin_id() -> Option<String> {
    WASM_HOST_OPS.get()?.caller_plugin_id()
}

pub(crate) fn caller_has_permission(permission_id: &str) -> bool {
    WASM_HOST_OPS
        .get()
        .is_some_and(|host| host.caller_has_permission(permission_id))
}

pub(crate) fn container_dir(kind: u8) -> Option<String> {
    WASM_HOST_OPS.get()?.container_dir(kind)
}

pub(crate) fn drop_handle(kind: u8, handle_id: u64) {
    if let Some(host) = WASM_HOST_OPS.get() {
        host.drop_handle(kind, handle_id);
    }
}

pub(crate) fn provide_service(
    ctx_handle: u64,
    service_name: &str,
    codecs: &[WireCodec],
) -> PluginResult<u64> {
    ops()?.provide_service(ctx_handle, service_name, codecs)
}

pub(crate) fn unpublish_service(pub_id: u64) -> PluginResult<()> {
    ops()?.unpublish_service(pub_id)
}

pub(crate) fn negotiate_service_codec(
    ctx_handle: u64,
    service_name: &str,
    consumer_codecs: &[WireCodec],
) -> PluginResult<Option<WireCodec>> {
    ops()?.negotiate_service_codec(ctx_handle, service_name, consumer_codecs)
}

pub(crate) fn call_service(
    ctx_handle: u64,
    service_name: &str,
    method: &str,
    codec: WireCodec,
    payload: &[u8],
) -> PluginResult<Vec<u8>> {
    ops()?.call_service(ctx_handle, service_name, method, codec, payload)
}

pub(crate) fn new_service_realm() -> PluginResult<u64> {
    ops()?.new_service_realm()
}

pub(crate) fn with_isolated_service(ctx_handle: u64, service_name: &str) -> PluginResult<u64> {
    ops()?.with_isolated_service(ctx_handle, service_name)
}

pub(crate) fn with_service_realms(
    ctx_handle: u64,
    realms: &[(String, u64)],
) -> PluginResult<u64> {
    ops()?.with_service_realms(ctx_handle, realms)
}

pub(crate) fn scope(ctx_handle: u64) -> PluginResult<u64> {
    ops()?.scope(ctx_handle)
}

pub(crate) fn with_child_scope(ctx_handle: u64) -> PluginResult<u64> {
    ops()?.with_child_scope(ctx_handle)
}

pub(crate) fn emit_event(
    ctx_handle: u64,
    event_name: &str,
    scoped: bool,
    codec: WireCodec,
    payload: &[u8],
    origin_tag: Option<u64>,
) -> PluginResult<()> {
    ops()?.emit_event(ctx_handle, event_name, scoped, codec, payload, origin_tag)
}

pub(crate) fn query_event(
    ctx_handle: u64,
    event_name: &str,
    scoped: bool,
    codec: WireCodec,
    payload: &[u8],
    origin_tag: Option<u64>,
) -> PluginResult<Option<Vec<u8>>> {
    ops()?.query_event(ctx_handle, event_name, scoped, codec, payload, origin_tag)
}

pub(crate) fn waterfall_event(
    ctx_handle: u64,
    event_name: &str,
    scoped: bool,
    codec: WireCodec,
    payload: &[u8],
    origin_tag: Option<u64>,
) -> PluginResult<Vec<u8>> {
    ops()?.waterfall_event(ctx_handle, event_name, scoped, codec, payload, origin_tag)
}

pub(crate) fn stream_open(ctx_handle: u64, initial_credit: u32) -> PluginResult<(u64, u64)> {
    ops()?.stream_open(ctx_handle, initial_credit)
}

pub(crate) fn stream_send(tx_handle: u64, codec: WireCodec, payload: &[u8]) -> PluginResult<()> {
    ops()?.stream_send(tx_handle, codec, payload)
}

pub(crate) fn stream_recv(rx_handle: u64) -> PluginResult<Option<(WireCodec, Vec<u8>)>> {
    ops()?.stream_recv(rx_handle)
}

pub(crate) fn stream_grant(rx_handle: u64, credit: u32) -> PluginResult<()> {
    ops()?.stream_grant(rx_handle, credit)
}

pub(crate) fn stream_close(handle: u64) -> PluginResult<()> {
    ops()?.stream_close(handle)
}
