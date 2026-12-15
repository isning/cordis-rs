//! Host import bridge for `wasm32` (`cordis:plugin@0.2.0` Wasm Component guests).
//!
//! A `wasm32-wasip2` guest component generated against `cordis-plugin.wit`
//! registers its WIT `host` import bindings via [`install_wasm_host_ops`] before
//! invoking `Context::from_wasm_root()`, allowing identical `cordis-plugin-sdk`
//! `Context` code (`provide`, `service`, `new_service_realm`,
//! `with_service_realms`, `with_child_scope`, `emit_event`, `open_stream`, etc.)
//! to execute across Static, Stabby, and Wasm targets.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::portable_codec::{AlignedBytes16, WireCodec};
use crate::{BoxFuture, PluginError, PluginResult};

/// WIT `cordis:plugin/types@0.2.0#event-role` listener role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WasmEventRole {
    /// Fire-and-forget observer (`event-role::observer`).
    Observer = 0,
    /// Query responder (`event-role::responder`).
    Responder = 1,
    /// Waterfall mapper (`event-role::mapper`).
    Mapper = 2,
    /// Reserved around middleware (`event-role::around`).
    Around = 3,
}

/// Low-level WIT `cordis:plugin/host@0.2.0` import table supplied by a Wasm
/// Component guest's generated bindings.
///
/// Every method in this trait corresponds 1:1 to `interface host` in
/// `crates/cordis-plugin-abi/wit/cordis-plugin.wit`.
pub trait WasmHostOps: Send + Sync + 'static {
    /// `host::generation() -> u64`
    fn generation(&self) -> u64;

    /// `host::has-capability(name, scope) -> bool`
    fn has_capability(&self, name: &str, scope: &str) -> bool;

    /// `host::provide-service(ctx-handle, service-name, contract-id, codecs, callback-id)`
    fn provide_service(
        &self,
        ctx_handle: u64,
        service_name: &str,
        contract_id: &str,
        codecs: &[WireCodec],
        callback_id: u32,
    ) -> PluginResult<u64>;

    /// `host::unpublish-service(pub-handle)`
    fn unpublish_service(&self, pub_id: u64) -> PluginResult<()>;

    /// `host::negotiate-service-codec(ctx-handle, service-name, contract-id, preferred-codecs)`
    fn negotiate_service_codec(
        &self,
        ctx_handle: u64,
        service_name: &str,
        contract_id: &str,
        preferred_codecs: &[WireCodec],
    ) -> PluginResult<WireCodec>;

    /// `host::call-service(ctx-handle, service-name, contract-id, codec, method, payload)`
    fn call_service(
        &self,
        ctx_handle: u64,
        service_name: &str,
        contract_id: &str,
        codec: WireCodec,
        method: &str,
        payload: &[u8],
    ) -> PluginResult<(WireCodec, Vec<u8>)>;

    /// `host::subscribe-event(ctx-handle, event-name, role, codecs, callback-id, listener-flags)`
    fn subscribe_event(
        &self,
        ctx_handle: u64,
        event_name: &str,
        role: WasmEventRole,
        codecs: &[WireCodec],
        callback_id: u32,
        listener_flags: u8,
    ) -> PluginResult<u32>;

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
    ) -> PluginResult<Option<(WireCodec, Vec<u8>)>>;

    /// `host::waterfall-event(ctx-handle, event-name, scoped, codec, payload, origin-tag)`
    fn waterfall_event(
        &self,
        ctx_handle: u64,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: &[u8],
        origin_tag: Option<u64>,
    ) -> PluginResult<(WireCodec, Vec<u8>)>;

    /// `host::new-service-realm()`
    fn new_service_realm(&self) -> PluginResult<u64>;

    /// `host::with-isolated-service(ctx-handle, service-name)`
    fn with_isolated_service(&self, ctx_handle: u64, service_name: &str) -> PluginResult<u64>;

    /// `host::with-service-realms(ctx-handle, mappings)`
    fn with_service_realms(
        &self,
        ctx_handle: u64,
        realms: &[(String, u64)],
    ) -> PluginResult<u64>;

    /// `host::scope(ctx-handle)`
    fn scope(&self, ctx_handle: u64) -> PluginResult<u64>;

    /// `host::with-child-scope(ctx-handle)`
    fn with_child_scope(&self, ctx_handle: u64) -> PluginResult<u64>;

    /// `host::drop-handle(handle-kind, handle-id)`
    fn drop_handle(&self, kind: u8, handle_id: u64);

    /// `host::stream-open(initial-credit)`
    fn stream_open(&self, initial_credit: u32) -> PluginResult<(u64, u64)>;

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

// ---------------------------------------------------------------------------
// Guest-side callback dispatch & cleanup tables
// ---------------------------------------------------------------------------

/// Erased async handler registered for a guest-provided Portable Service.
pub type WasmServiceHandler = Arc<
    dyn Fn(String, WireCodec, Vec<u8>) -> BoxFuture<'static, PluginResult<AlignedBytes16>>
        + Send
        + Sync,
>;

/// Erased async handler registered for a guest-subscribed Event listener.
pub type WasmEventHandler = Arc<
    dyn Fn(String, WireCodec, Vec<u8>) -> BoxFuture<'static, PluginResult<Option<(WireCodec, Vec<u8>)>>>
        + Send
        + Sync,
>;

/// Erased async cleanup callback registered via `Context::effect` / `effect_sync`
/// on `wasm32`, drained when the guest `dispose` entrypoint executes.
pub type WasmCleanupFn = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

static NEXT_CALLBACK_ID: AtomicU32 = AtomicU32::new(1);
static SERVICE_CALLBACKS: OnceLock<Mutex<HashMap<u32, WasmServiceHandler>>> = OnceLock::new();
static EVENT_CALLBACKS: OnceLock<Mutex<HashMap<u32, WasmEventHandler>>> = OnceLock::new();
static CLEANUP_CALLBACKS: OnceLock<Mutex<Vec<WasmCleanupFn>>> = OnceLock::new();

fn service_callbacks() -> &'static Mutex<HashMap<u32, WasmServiceHandler>> {
    SERVICE_CALLBACKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn event_callbacks() -> &'static Mutex<HashMap<u32, WasmEventHandler>> {
    EVENT_CALLBACKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cleanup_callbacks() -> &'static Mutex<Vec<WasmCleanupFn>> {
    CLEANUP_CALLBACKS.get_or_init(|| Mutex::new(Vec::new()))
}

fn alloc_callback_id() -> u32 {
    loop {
        let id = NEXT_CALLBACK_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Register a guest-side Portable Service handler and return its `callback_id`.
pub fn register_service_callback(handler: WasmServiceHandler) -> u32 {
    let id = alloc_callback_id();
    let mut map = service_callbacks()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.insert(id, handler);
    id
}

/// Remove a previously registered guest-side Portable Service handler.
pub fn unregister_service_callback(callback_id: u32) {
    let removed = {
        let mut map = service_callbacks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&callback_id)
    };
    drop(removed);
}

/// Register a guest-side Event listener handler and return its `callback_id`.
pub fn register_event_callback(handler: WasmEventHandler) -> u32 {
    let id = alloc_callback_id();
    let mut map = event_callbacks().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(id, handler);
    id
}

/// Remove a previously registered guest-side Event listener handler.
pub fn unregister_event_callback(callback_id: u32) {
    let removed = {
        let mut map = event_callbacks().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&callback_id)
    };
    drop(removed);
}

/// Register a guest-local async cleanup closure to be drained on `dispose`.
pub fn register_cleanup(cleanup: WasmCleanupFn) {
    let mut list = cleanup_callbacks()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    list.push(cleanup);
}

/// Register a guest-local synchronous cleanup closure to be drained on `dispose`.
pub fn register_sync_cleanup(cleanup: Box<dyn FnOnce() + Send>) {
    register_cleanup(Box::new(move || {
        cleanup();
        Box::pin(async {})
    }));
}

fn block_on_wasm<F: std::future::Future>(fut: F) -> PluginResult<F::Output> {
    static WASM_RT: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    if tokio::runtime::Handle::try_current().is_err() {
        let rt = WASM_RT
            .get_or_init(|| {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| PluginError::with_code("cordis/wasm-runtime", e.clone()))?;
        return Ok(rt.block_on(fut));
    }
    // Re-entrant guest callback while already inside a Tokio runtime:
    // poll synchronously with a wake-tracking waker instead of nesting `block_on`.
    struct FlagWaker(std::sync::atomic::AtomicBool);
    impl std::task::Wake for FlagWaker {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
        fn wake_by_ref(self: &std::sync::Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let flag = std::sync::Arc::new(FlagWaker(std::sync::atomic::AtomicBool::new(false)));
    let waker = std::task::Waker::from(std::sync::Arc::clone(&flag));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    for _ in 0..65_536 {
        flag.0.store(false, std::sync::atomic::Ordering::Release);
        match fut.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(out) => return Ok(out),
            std::task::Poll::Pending => {
                if !flag.0.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(PluginError::with_code(
                        "cordis/wasm-reentrant-pending",
                        "re-entrant wasm32 callback yielded pending without synchronous readiness",
                    ));
                }
            }
        }
    }
    Err(PluginError::with_code(
        "cordis/wasm-reentrant-pending",
        "re-entrant wasm32 callback exceeded synchronous poll budget",
    ))
}

/// Dispatch an incoming WIT `guest::invoke-service` call asynchronously.
pub async fn invoke_service_async(
    callback_id: u32,
    codec: WireCodec,
    method: &str,
    payload: &[u8],
) -> PluginResult<(WireCodec, Vec<u8>)> {
    crate::portable_codec::check_payload_size(payload)?;
    let handler = {
        let map = service_callbacks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&callback_id).cloned()
    };
    let Some(handler) = handler else {
        return Err(PluginError::with_code(
            "cordis/unknown-callback",
            format!("no wasm service handler registered for callback_id {callback_id}"),
        ));
    };
    let resp = (handler)(method.to_owned(), codec, payload.to_vec()).await?;
    Ok((codec, resp.as_slice().to_vec()))
}

/// Dispatch an incoming WIT `guest::invoke-service` call synchronously by
/// driving the service handler on a current-thread Tokio runtime.
pub fn invoke_service(
    callback_id: u32,
    codec: WireCodec,
    method: &str,
    payload: &[u8],
) -> PluginResult<(WireCodec, Vec<u8>)> {
    block_on_wasm(invoke_service_async(callback_id, codec, method, payload))?
}

/// Dispatch an incoming WIT `guest::invoke-event` call asynchronously.
pub async fn invoke_event_async(
    callback_id: u32,
    codec: WireCodec,
    event_name: &str,
    payload: &[u8],
) -> PluginResult<Option<(WireCodec, Vec<u8>)>> {
    crate::portable_codec::check_payload_size(payload)?;
    let handler = {
        let map = event_callbacks().lock().unwrap_or_else(|e| e.into_inner());
        map.get(&callback_id).cloned()
    };
    let Some(handler) = handler else {
        return Err(PluginError::with_code(
            "cordis/unknown-callback",
            format!("no wasm event handler registered for callback_id {callback_id}"),
        ));
    };
    (handler)(event_name.to_owned(), codec, payload.to_vec()).await
}

/// Dispatch an incoming WIT `guest::invoke-event` call synchronously.
pub fn invoke_event(
    callback_id: u32,
    codec: WireCodec,
    event_name: &str,
    payload: &[u8],
) -> PluginResult<Option<(WireCodec, Vec<u8>)>> {
    block_on_wasm(invoke_event_async(callback_id, codec, event_name, payload))?
}

/// Drain all guest-local cleanups registered via `Context::effect` /
/// `Context::effect_sync` in LIFO order and clear registered callback tables.
pub async fn drain_cleanups_async() {
    let cleanups = {
        let mut list = cleanup_callbacks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *list)
    };
    for cleanup in cleanups.into_iter().rev() {
        cleanup().await;
    }
    let services = {
        let mut map = service_callbacks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *map)
    };
    let events = {
        let mut map = event_callbacks().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *map)
    };
    drop(services);
    drop(events);
}

/// Synchronously drain all guest-local cleanups during WIT `guest::dispose`.
pub fn drain_cleanups() -> PluginResult<()> {
    block_on_wasm(drain_cleanups_async())
}

// ---------------------------------------------------------------------------
// Fail-closed WasmContextHandle & host handle guards
// ---------------------------------------------------------------------------

/// Owned handle to a host-side Wasm context.
///
/// - [`Self::Root`]: root active context (`0`).
/// - [`Self::Derived`]: host-allocated derived context (`id != 0`), auto-dropped
///   via `host::drop-handle`.
/// - [`Self::Invalid`]: failed context derivation; every subsequent host call
///   fails closed with `cordis/invalid-wasm-context` instead of silently falling
///   back to root (`0`).
#[derive(Debug)]
pub(crate) enum WasmContextHandle {
    Root,
    Derived(u64),
    Invalid,
}

impl WasmContextHandle {
    pub(crate) const fn root() -> Self {
        Self::Root
    }

    pub(crate) const fn derived(id: u64) -> Self {
        if id == 0 {
            Self::Invalid
        } else {
            Self::Derived(id)
        }
    }

    pub(crate) const fn invalid() -> Self {
        Self::Invalid
    }

    pub(crate) fn handle_id(&self) -> PluginResult<u64> {
        match self {
            Self::Root => Ok(0),
            Self::Derived(id) => Ok(*id),
            Self::Invalid => Err(PluginError::with_code(
                "cordis/invalid-wasm-context",
                "derived wasm context handle is invalid",
            )),
        }
    }
}

impl Drop for WasmContextHandle {
    fn drop(&mut self) {
        if let Self::Derived(id) = *self {
            drop_handle(
                cordis_plugin_abi::c_abi_v1::HANDLE_KIND_DERIVED_CONTEXT,
                id,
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

// ---------------------------------------------------------------------------
// WIT host import wrappers
// ---------------------------------------------------------------------------

pub fn generation() -> PluginResult<u64> {
    Ok(ops()?.generation())
}

pub fn has_capability(name: &str, scope: &str) -> bool {
    WASM_HOST_OPS
        .get()
        .is_some_and(|host| host.has_capability(name, scope))
}

pub(crate) fn drop_handle(kind: u8, handle_id: u64) {
    if let Some(host) = WASM_HOST_OPS.get() {
        host.drop_handle(kind, handle_id);
    }
}

pub(crate) fn provide_service(
    ctx_handle: u64,
    service_name: &str,
    contract_id: &str,
    codecs: &[WireCodec],
    callback_id: u32,
) -> PluginResult<u64> {
    ops()?.provide_service(ctx_handle, service_name, contract_id, codecs, callback_id)
}

pub(crate) fn unpublish_service(pub_id: u64) -> PluginResult<()> {
    ops()?.unpublish_service(pub_id)
}

pub(crate) fn negotiate_service_codec(
    ctx_handle: u64,
    service_name: &str,
    contract_id: &str,
    preferred_codecs: &[WireCodec],
) -> PluginResult<WireCodec> {
    ops()?.negotiate_service_codec(ctx_handle, service_name, contract_id, preferred_codecs)
}

pub(crate) fn call_service(
    ctx_handle: u64,
    service_name: &str,
    contract_id: &str,
    codec: WireCodec,
    method: &str,
    payload: &[u8],
) -> PluginResult<(WireCodec, Vec<u8>)> {
    ops()?.call_service(ctx_handle, service_name, contract_id, codec, method, payload)
}

pub fn subscribe_event(
    ctx_handle: u64,
    event_name: &str,
    role: WasmEventRole,
    codecs: &[WireCodec],
    callback_id: u32,
    listener_flags: u8,
) -> PluginResult<u32> {
    ops()?.subscribe_event(
        ctx_handle,
        event_name,
        role,
        codecs,
        callback_id,
        listener_flags,
    )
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
) -> PluginResult<Option<(WireCodec, Vec<u8>)>> {
    ops()?.query_event(ctx_handle, event_name, scoped, codec, payload, origin_tag)
}

pub(crate) fn waterfall_event(
    ctx_handle: u64,
    event_name: &str,
    scoped: bool,
    codec: WireCodec,
    payload: &[u8],
    origin_tag: Option<u64>,
) -> PluginResult<(WireCodec, Vec<u8>)> {
    ops()?.waterfall_event(ctx_handle, event_name, scoped, codec, payload, origin_tag)
}

pub(crate) fn stream_open(initial_credit: u32) -> PluginResult<(u64, u64)> {
    ops()?.stream_open(initial_credit)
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
