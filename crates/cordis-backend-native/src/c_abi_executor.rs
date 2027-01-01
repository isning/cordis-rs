//! Minimal `extern "C"` thin-waist native `.so` executor (`c_abi_v1`).
//!
//! Loads non-Rust native shared libraries (C, C++, Zig, Go c-shared, etc.)
//! implementing the 4-symbol thin-waist protocol (`cordis_alloc`,
//! `cordis_free`, `cordis_plugin_entry`, plus optional
//! `cordis_service_dispatch`) and bridges them into `cordis-core` as standard
//! Fibers using universal `CBOR`/`JSON` codec negotiation.
//!
//! Supports sharing a single [`Arc<LoadedCAbiLibrary>`] across multiple
//! [`CAbiInstance`]s (1 staging + 1 `dlopen`, `DR2-C2` / `AP-38`).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_core::event::{OpaqueWirePayload, Routing, WireBytes};
use cordis_core::service::ServiceName;
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::PluginAuthority;
use cordis_permissions::validate_identifier_256;
use cordis_plugin_abi::c_abi_v1::{
    OP_CALL_SERVICE, OP_EMIT_EVENT, OP_LOG, OP_PROVIDE_SERVICE, STATUS_CODEC_UNSUPPORTED,
    STATUS_INTERNAL, STATUS_INVALID_ARG, STATUS_OK, STATUS_PERMISSION_DENIED,
    STATUS_QUOTA_EXCEEDED, STATUS_UNAVAILABLE, SYMBOL_ALLOC, SYMBOL_ENTRY, SYMBOL_FREE,
    SYMBOL_SERVICE_DISPATCH,
};
use cordis_plugin_abi::ffi_util::{ffi_guard, ffi_guard_with};
use cordis_plugin_abi::v1::{AbiStatusCode, WireCodec};
use parking_lot::Mutex as SyncMutex;
use serde::Deserialize;
use thiserror::Error;

use crate::library_staging::{
    LoadedNativeLibraryHandle, NativeUnloadPolicy, StagePolicy, StagedFileLease,
};
use crate::runtime_store::PreloadedRuntime;
use cordis_foreign::authority::{
    check_scoped_authority_capability, default_restricted_authority, with_host_caller_authority,
};
use cordis_foreign::dual_lane::{
    CodecId, CodecRequest, CodecResponse, CodecSet, MAX_EVENT_PAYLOAD_BYTES,
    MAX_HOST_HANDLES_PER_PLUGIN, MAX_PORTABLE_PAYLOAD_BYTES, bind_codec_service,
    decode_cbor_bounded, decode_json_bounded, default_portable_contract, provide_codec_service,
};
use cordis_foreign::error_map::{
    core_psf, map_codec_service_error, map_foreign_wire_dispatch_error, map_portable_service_error,
};
use cordis_foreign::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};

/// Function signature for guest allocator `cordis_alloc`.
pub type CordisAllocFn = unsafe extern "C" fn(len: usize) -> *mut u8;
/// Function signature for guest deallocator `cordis_free`.
pub type CordisFreeFn = unsafe extern "C" fn(ptr: *mut u8, len: usize);
/// Function signature for guest plugin entry `cordis_plugin_entry`.
///
/// # Safety / Borrowing Contract
/// `host_ctx` is strictly borrowed for the synchronous duration of
/// `cordis_plugin_entry`. Plugins MUST NOT retain `host_ctx`, pass it to
/// background threads, or invoke `host_call` on it after `cordis_plugin_entry`
/// returns.
pub type CordisPluginEntryFn =
    unsafe extern "C" fn(host_ctx: *mut c_void, cfg_ptr: *const u8, cfg_len: usize) -> u32;
/// Function signature for optional guest service dispatch `cordis_service_dispatch`.
pub type CordisServiceDispatchFn = unsafe extern "C" fn(
    svc_ptr: *const u8,
    svc_len: usize,
    codec: u8,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> u32;
/// Function signature for host callback `cordis_host_call`.
pub type CordisHostCallFn = unsafe extern "C" fn(
    host_ctx: *mut c_void,
    op: u32,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> u32;

/// C-compatible host context pointer passed as `host_ctx` to
/// `cordis_plugin_entry`.
///
/// C plugins cast `host_ctx` to `CordisHostContext*` and invoke
/// `ctx->host_call(host_ctx, op, req_ptr, req_len, &out_ptr, &out_len)`.
#[repr(C)]
pub struct CordisHostContext {
    /// Host callback entrypoint (`cordis_host_call`).
    pub host_call: CordisHostCallFn,
    /// Opaque host-owned state pointer.
    pub user_data: *mut c_void,
}

/// Structured error returned when loading, validating, or activating a C ABI
/// shared library plugin.
#[derive(Debug, Error)]
pub enum CAbiLoadError {
    /// Failed to open the shared library via OS dynamic loader.
    #[error("failed to load C shared library `{path}`: {message}")]
    LibraryOpen {
        /// Library path.
        path: PathBuf,
        /// Underlying loader diagnostic.
        message: String,
    },
    /// Required `c_abi_v1` symbol was missing from the shared library.
    #[error("missing required C ABI symbol `{symbol}` in `{path}`: {message}")]
    MissingSymbol {
        /// Library path.
        path: PathBuf,
        /// Missing symbol name.
        symbol: &'static str,
        /// Underlying loader diagnostic.
        message: String,
    },
    /// Guest `cordis_plugin_entry` returned a non-zero error status.
    #[error("C plugin `{name}` entry failed with status {status}")]
    EntryFailed {
        /// Plugin name.
        name: String,
        /// Status code returned by `cordis_plugin_entry`.
        status: u32,
    },
    /// Guest panicked or trapped across the C ABI boundary.
    #[error("C plugin `{name}` trapped: {detail}")]
    Trapped {
        /// Plugin name.
        name: String,
        /// Trap diagnostic.
        detail: String,
    },
}

/// Shared loaded C ABI dynamic library handle that can be reused across
/// multiple [`CAbiInstance`]s with 1 staging and 1 `dlopen` (`AP-38` / `DR2-C2`).
pub struct LoadedCAbiLibrary {
    alloc: CordisAllocFn,
    free: CordisFreeFn,
    entry: CordisPluginEntryFn,
    service_dispatch: Option<CordisServiceDispatchFn>,
    // Unique RAII dynamic library owner; dropped last so `dlclose` (if
    // `UnloadOnDrop`) runs after all function-pointer users have exited.
    handle: LoadedNativeLibraryHandle,
}

// SAFETY: Resolved C function pointers stay valid for the lifetime of `handle`.
unsafe impl Send for LoadedCAbiLibrary {}
unsafe impl Sync for LoadedCAbiLibrary {}

impl std::fmt::Debug for LoadedCAbiLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedCAbiLibrary")
            .field("staged_path", &self.staged_path())
            .field("unload_policy", &self.unload_policy())
            .field("has_service_dispatch", &self.has_service_dispatch())
            .finish()
    }
}

impl LoadedCAbiLibrary {
    /// Returns the staged or immutable filesystem path loaded by the OS loader.
    pub fn staged_path(&self) -> &Path {
        self.handle.lease().path()
    }

    /// Returns the underlying shared [`StagedFileLease`].
    pub fn staged_lease(&self) -> &Arc<StagedFileLease> {
        self.handle.lease()
    }

    /// Returns the shared [`Arc<PreloadedRuntime>`] lease bound to this library, if any.
    pub fn preloaded_runtime(&self) -> Option<&Arc<PreloadedRuntime>> {
        self.handle.preloaded_runtime()
    }

    /// Returns the effective [`NativeUnloadPolicy`] bound to this loaded library.
    #[must_use]
    pub fn unload_policy(&self) -> NativeUnloadPolicy {
        self.handle.unload_policy()
    }

    /// Returns whether the library exported the optional `cordis_service_dispatch` symbol.
    #[must_use]
    pub const fn has_service_dispatch(&self) -> bool {
        self.service_dispatch.is_some()
    }
}

/// Filesystem path source parameters for a not-yet-loaded [`CAbiDefinition`].
#[derive(Clone, Debug)]
pub struct CAbiPathSource {
    /// Path to the compiled C `.so` / `.dylib` / `.dll`.
    pub library_path: PathBuf,
    /// Library staging policy before `dlopen`.
    pub stage_policy: StagePolicy,
    /// OS dynamic library unload policy.
    pub unload_policy: NativeUnloadPolicy,
    /// Optional preloaded shared runtime lease retained for the lifetime of the library.
    pub preloaded_runtime: Option<Arc<PreloadedRuntime>>,
}

/// Closed library source sum type for [`CAbiDefinition`].
#[derive(Clone, Debug)]
pub enum CAbiLibrarySource {
    /// Load and stage a dynamic library from a filesystem path during `prepare()`.
    Path(CAbiPathSource),
    /// Reuse an already-loaded [`Arc<LoadedCAbiLibrary>`] with zero path cloning.
    Preloaded(Arc<LoadedCAbiLibrary>),
}

/// Typestate-parameterized definition describing a native C ABI `.so` plugin.
///
/// Path-specific options (`.with_stage_policy`, `.with_unload_policy`,
/// `.with_preloaded_runtime`) are available at compile time strictly on
/// `CAbiDefinition<CAbiPathSource>` returned by [`CAbiDefinition::from_path`],
/// preventing no-op option mutations on preloaded definitions.
#[derive(Clone, Debug)]
pub struct CAbiDefinition<S = CAbiLibrarySource> {
    /// Logical plugin name.
    pub name: String,
    /// Closed library source (`CAbiPathSource` or `CAbiLibrarySource`).
    pub source: S,
    /// Optional serialized JSON config bytes passed to `cordis_plugin_entry`.
    pub config_bytes: Vec<u8>,
    /// Declared `cordis-core` Service injection dependencies.
    pub inject: InjectSpec,
    /// Mandatory fail-closed permission authority governing hostcalls.
    pub authority: Arc<PluginAuthority>,
}

impl CAbiDefinition<CAbiLibrarySource> {
    /// Create a [`CAbiDefinition<CAbiPathSource>`] from a plugin name and shared library path.
    ///
    /// Defaults to a fail-closed deny-all [`PluginAuthority`]; callers must
    /// attach explicit grants via [`Self::with_authority`] for privileged hostcalls.
    pub fn from_path(
        name: impl Into<String>,
        library_path: impl AsRef<Path>,
    ) -> CAbiDefinition<CAbiPathSource> {
        let name = name.into();
        let authority = default_restricted_authority(&name);
        CAbiDefinition {
            name,
            source: CAbiPathSource {
                library_path: library_path.as_ref().to_path_buf(),
                stage_policy: StagePolicy::default(),
                unload_policy: NativeUnloadPolicy::default(),
                preloaded_runtime: None,
            },
            config_bytes: Vec::new(),
            inject: InjectSpec::none(),
            authority,
        }
    }

    /// Create a [`CAbiDefinition`] reusing an already-loaded [`Arc<LoadedCAbiLibrary>`]
    /// with zero `PathBuf` cloning and preserving the loaded library's [`NativeUnloadPolicy`].
    pub fn from_loaded(name: impl Into<String>, library: Arc<LoadedCAbiLibrary>) -> Self {
        let name = name.into();
        let authority = default_restricted_authority(&name);
        Self {
            name,
            source: CAbiLibrarySource::Preloaded(library),
            config_bytes: Vec::new(),
            inject: InjectSpec::none(),
            authority,
        }
    }

    /// Returns the effective [`NativeUnloadPolicy`] configured for this definition.
    #[must_use]
    pub fn unload_policy(&self) -> NativeUnloadPolicy {
        match &self.source {
            CAbiLibrarySource::Path(path_src) => path_src.unload_policy,
            CAbiLibrarySource::Preloaded(lib) => lib.unload_policy(),
        }
    }
}

impl CAbiDefinition<CAbiPathSource> {
    /// Override the library staging policy.
    #[must_use]
    pub fn with_stage_policy(mut self, policy: StagePolicy) -> Self {
        self.source.stage_policy = policy;
        self
    }

    /// Override the OS library unload policy.
    #[must_use]
    pub fn with_unload_policy(mut self, policy: NativeUnloadPolicy) -> Self {
        self.source.unload_policy = policy;
        self
    }

    /// Attach a shared [`Arc<PreloadedRuntime>`] lease so the preloaded runtime stays
    /// alive for the lifetime of the loaded C ABI dynamic library.
    #[must_use]
    pub fn with_preloaded_runtime(mut self, runtime: Arc<PreloadedRuntime>) -> Self {
        self.source.preloaded_runtime = Some(runtime);
        self
    }
}

impl<S> CAbiDefinition<S> {
    /// Attach raw config bytes (JSON/CBOR) forwarded to `cordis_plugin_entry`.
    #[must_use]
    pub fn with_config_bytes(mut self, bytes: Vec<u8>) -> Self {
        self.config_bytes = bytes;
        self
    }

    /// Declare Service dependencies required before activation.
    #[must_use]
    pub fn with_inject(mut self, inject: InjectSpec) -> Self {
        self.inject = inject;
        self
    }

    /// Override the fail-closed [`PluginAuthority`] governing `c_abi_v1` hostcalls.
    #[must_use]
    pub fn with_authority(mut self, authority: Arc<PluginAuthority>) -> Self {
        self.authority = authority;
        self
    }
}

impl From<CAbiDefinition<CAbiPathSource>> for CAbiDefinition<CAbiLibrarySource> {
    fn from(def: CAbiDefinition<CAbiPathSource>) -> Self {
        Self {
            name: def.name,
            source: CAbiLibrarySource::Path(def.source),
            config_bytes: def.config_bytes,
            inject: def.inject,
            authority: def.authority,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvideServiceReq {
    service: String,
    #[serde(default)]
    codecs: Option<Vec<String>>,
}

fn default_c_abi_method() -> String {
    "call".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallServiceReq {
    service: String,
    #[serde(default = "default_c_abi_method")]
    method: String,
    #[serde(default)]
    payload: serde_json::Value,
    #[serde(default)]
    codecs: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitEventReq {
    event: String,
    #[serde(default)]
    payload: serde_json::Value,
}

/// Parse codec names from a `c_abi_v1` JSON descriptor, failing closed on any
/// unknown codec name or non-polyglot (`rkyv` / `postcard`) codec.
pub(crate) fn parse_c_abi_codec_set(names: Option<&[String]>) -> Result<CodecSet, u32> {
    let Some(list) = names else {
        return Ok(CodecSet::polyglot_default());
    };
    if list.is_empty() {
        return Ok(CodecSet::polyglot_default());
    }
    let mut codecs = Vec::with_capacity(list.len());
    for item in list {
        let codec = CodecId::parse(item.as_str()).ok_or(STATUS_CODEC_UNSUPPORTED)?;
        if matches!(codec, CodecId::Rkyv | CodecId::Postcard) {
            return Err(STATUS_CODEC_UNSUPPORTED);
        }
        codecs.push(codec);
    }
    Ok(CodecSet::new(codecs))
}

/// Convert a JSON value to the negotiated [`CodecId`] (`Cbor` or `Json`).
pub(crate) fn encode_json_value_for_codec(
    value: &serde_json::Value,
    codec: CodecId,
) -> Result<Vec<u8>, u32> {
    match codec {
        CodecId::Json => serde_json::to_vec(value).map_err(|_| STATUS_INVALID_ARG),
        CodecId::Cbor => {
            let mut out = Vec::new();
            ciborium::into_writer(value, &mut out).map_err(|_| STATUS_INVALID_ARG)?;
            Ok(out)
        }
        CodecId::Rkyv | CodecId::Postcard | _ => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Decode response bytes in `codec` (`Cbor` or `Json`) into a depth-bounded
/// JSON value for uniform consumption by C and Core Wasm guests.
pub(crate) fn decode_codec_bytes_to_json(
    codec: CodecId,
    bytes: &[u8],
) -> Result<serde_json::Value, u32> {
    match codec {
        CodecId::Json => decode_json_bounded(bytes).map_err(|_| STATUS_INTERNAL),
        CodecId::Cbor => decode_cbor_bounded(bytes).map_err(|_| STATUS_INTERNAL),
        CodecId::Rkyv | CodecId::Postcard | _ => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Shared host-side `c_abi_v1` operation dispatcher used by both native C
/// `.so` plugins and Core Wasm modules.
pub(crate) async fn dispatch_c_abi_host_op_async<A, F>(
    context: &ForeignContext,
    op: u32,
    req_bytes: &[u8],
    authorize: A,
    register_service: F,
) -> Result<Vec<u8>, u32>
where
    A: FnOnce(&str, &str) -> Result<(), u32>,
    F: FnOnce(&str, CodecSet) -> Result<(), u32>,
{
    match op {
        OP_PROVIDE_SERVICE => {
            let req: ProvideServiceReq =
                decode_json_bounded(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.service).map_err(|_| STATUS_INVALID_ARG)?;
            authorize("service:provide", &req.service)?;
            let codecs = parse_c_abi_codec_set(req.codecs.as_deref())?;
            register_service(&req.service, codecs)?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_CALL_SERVICE => {
            let req: CallServiceReq =
                decode_json_bounded(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.service).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.method).map_err(|_| STATUS_INVALID_ARG)?;
            authorize("service:call", &req.service)?;
            let preferred = parse_c_abi_codec_set(req.codecs.as_deref())?;
            let contract =
                default_portable_contract(&req.service).map_err(|_| STATUS_INVALID_ARG)?;
            let svc_name = ServiceName::new(req.service);
            let bound = bind_codec_service(context, &svc_name, &contract, &preferred)
                .map_err(|err| map_codec_service_error(&err).status as u32)?;
            let codec = bound.codec();
            let wire_payload = encode_json_value_for_codec(&req.payload, codec)?;
            let reply_bytes = bound
                .call(&req.method, wire_payload)
                .await
                .map_err(|err| map_codec_service_error(&err).status as u32)?;
            let decoded = decode_codec_bytes_to_json(codec, &reply_bytes)?;
            let envelope = serde_json::json!({
                "codec": codec.as_str(),
                "payload": decoded,
            });
            serde_json::to_vec(&envelope).map_err(|_| STATUS_INTERNAL)
        }
        OP_EMIT_EVENT => {
            let req: EmitEventReq =
                decode_json_bounded(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.event).map_err(|_| STATUS_INVALID_ARG)?;
            authorize("event:emit", &req.event)?;
            let payload_bytes = serde_json::to_vec(&req.payload).map_err(|_| STATUS_INVALID_ARG)?;
            if payload_bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
                return Err(STATUS_QUOTA_EXCEEDED);
            }
            let scope = context.scope().map_err(|_| STATUS_UNAVAILABLE)?;
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(CodecId::Json),
                bytes: WireBytes::Owned(Arc::new(payload_bytes)),
                origin_tag: None,
            };
            context
                .emit_wire(req.event, Routing::Scoped(scope), wire_payload)
                .await
                .map_err(|err| map_foreign_wire_dispatch_error(&err).status as u32)?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_LOG => {
            let msg = std::str::from_utf8(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            context.logger().info(msg);
            Ok(Vec::new())
        }
        // Valid ABI opcodes not exposed over the thin-waist C/Core-Wasm boundary.
        4 | 6..=11 => Err(STATUS_UNAVAILABLE),
        _ => Err(STATUS_INVALID_ARG),
    }
}

#[inline]
fn ffi_bytes_ptr(bytes: &[u8]) -> *const u8 {
    if bytes.is_empty() {
        std::ptr::null()
    } else {
        bytes.as_ptr()
    }
}

struct InFlightState {
    closed: bool,
    active: usize,
}

pub(crate) struct CAbiInFlightTracker {
    state: SyncMutex<InFlightState>,
    notify: tokio::sync::Notify,
}

pub(crate) struct CAbiInFlightGuard {
    tracker: Arc<CAbiInFlightTracker>,
}

impl Drop for CAbiInFlightGuard {
    fn drop(&mut self) {
        let should_notify = {
            let mut st = self.tracker.state.lock();
            st.active = st
                .active
                .checked_sub(1)
                .expect("CAbiInFlightGuard active count underflow");
            st.active == 0
        };
        if should_notify {
            self.tracker.notify.notify_waiters();
        }
    }
}

impl CAbiInFlightTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: SyncMutex::new(InFlightState {
                closed: false,
                active: 0,
            }),
            notify: tokio::sync::Notify::new(),
        })
    }

    fn enter(self: &Arc<Self>) -> Option<CAbiInFlightGuard> {
        let mut st = self.state.lock();
        if st.closed {
            return None;
        }
        st.active = st
            .active
            .checked_add(1)
            .expect("CAbiInFlightTracker active count overflow");
        drop(st);
        Some(CAbiInFlightGuard {
            tracker: Arc::clone(self),
        })
    }

    async fn close_and_drain(&self) {
        {
            let mut st = self.state.lock();
            st.closed = true;
            if st.active == 0 {
                return;
            }
        }
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().active == 0 {
                break;
            }
            notified.await;
        }
    }
}

struct NativeCAbiHostState {
    context: ForeignContext,
    library: Arc<LoadedCAbiLibrary>,
    retained: Arc<SyncMutex<Vec<cordis_core::service::MultiLaneServicePublication>>>,
    cancelled: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
    authority: Arc<PluginAuthority>,
    in_flight: Arc<CAbiInFlightTracker>,
}

unsafe extern "C" fn native_c_abi_host_call(
    host_ctx: *mut c_void,
    op: u32,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> u32 {
    let state_ptr = host_ctx as *const NativeCAbiHostState;
    if state_ptr.is_null() || !state_ptr.is_aligned() {
        return STATUS_INVALID_ARG;
    }
    ffi_guard(STATUS_INTERNAL, || {
        // SAFETY: `host_ctx` is `thin->user_data`, pointing to `NativeCAbiHostState`
        // valid strictly for the synchronous duration of `cordis_plugin_entry`.
        let state = unsafe { &*state_ptr };
        if state.cancelled.load(Ordering::Acquire) {
            return STATUS_UNAVAILABLE;
        }

        if out_ptr.is_null() != out_len.is_null() {
            return STATUS_INVALID_ARG;
        }
        if !out_ptr.is_null() && (!out_ptr.is_aligned() || !out_len.is_aligned()) {
            return STATUS_INVALID_ARG;
        }
        let req_bytes: &[u8] = if req_len == 0 {
            &[]
        } else if req_ptr.is_null() || req_len > MAX_PORTABLE_PAYLOAD_BYTES {
            return STATUS_INVALID_ARG;
        } else {
            // SAFETY: Guest passed a valid buffer `(req_ptr, req_len)`.
            unsafe { std::slice::from_raw_parts(req_ptr, req_len) }
        };

        let ctx = state.context.clone();
        let lib = Arc::clone(&state.library);
        let retained = Arc::clone(&state.retained);
        let authority = Arc::clone(&state.authority);
        struct PendingPubGuard(Option<cordis_core::service::MultiLaneServicePublication>);
        impl Drop for PendingPubGuard {
            fn drop(&mut self) {
                if let Some(pub_guard) = self.0.take() {
                    let _ = pub_guard.remove();
                }
            }
        }
        let mut pending_publication = PendingPubGuard(None);

        let caller_authority = Arc::clone(&authority);
        let resp_bytes = match state.runtime.block_on(with_host_caller_authority(
            Some(caller_authority),
            dispatch_c_abi_host_op_async(
                &ctx,
                op,
                req_bytes,
                |cap_name, scope| {
                    if check_scoped_authority_capability(&authority, cap_name, scope) {
                        Ok(())
                    } else {
                        Err(STATUS_PERMISSION_DENIED)
                    }
                },
                |service_name, codecs| {
                    let Some(dispatch_fn) = lib.service_dispatch else {
                        return Err(STATUS_UNAVAILABLE);
                    };
                    if retained.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                        return Err(STATUS_QUOTA_EXCEEDED);
                    }
                    let lib_for_svc = Arc::clone(&lib);
                    let in_flight_for_svc = Arc::clone(&state.in_flight);
                    let svc_name_owned = service_name.to_owned();
                    let contract =
                        default_portable_contract(service_name).map_err(|_| STATUS_INVALID_ARG)?;
                    let publication = provide_codec_service(
                        &ctx,
                        ServiceName::from(service_name.to_owned()),
                        contract,
                        codecs,
                        None,
                        move |request: CodecRequest| {
                            let lib_inner = Arc::clone(&lib_for_svc);
                            let in_flight_inner = Arc::clone(&in_flight_for_svc);
                            let svc_name = svc_name_owned.clone();
                            Box::pin(async move {
                                let Some(in_flight_guard) = in_flight_inner.enter() else {
                                    return Err(core_psf(
                                        AbiStatusCode::Draining,
                                        "C ABI plugin instance is closing",
                                    ));
                                };
                                let req_codec = request.codec;
                                let req_payload = request.payload;
                                let out = tokio::task::spawn_blocking(move || {
                                    let _guard = in_flight_guard;
                                    let tag = WireCodec::from(req_codec) as u8;
                                    let mut resp_ptr: *mut u8 = std::ptr::null_mut();
                                    let mut resp_len: usize = 0;
                                    let status = ffi_guard_with(
                                        |diag| {
                                            Err(core_psf(
                                                AbiStatusCode::Internal,
                                                format!("C service dispatch panicked: {diag}"),
                                            ))
                                        },
                                        || unsafe {
                                            Ok((dispatch_fn)(
                                                ffi_bytes_ptr(svc_name.as_bytes()),
                                                svc_name.len(),
                                                tag,
                                                ffi_bytes_ptr(&req_payload),
                                                req_payload.len(),
                                                &mut resp_ptr,
                                                &mut resp_len,
                                            ))
                                        },
                                    )?;

                                    if status != STATUS_OK {
                                        let abi_status = AbiStatusCode::from_u32(status)
                                            .unwrap_or(AbiStatusCode::Internal);
                                        return Err(core_psf(
                                            abi_status,
                                            format!(
                                                "C service dispatch returned status {status}"
                                            ),
                                        ));
                                    }

                                    if (resp_len > 0 && resp_ptr.is_null())
                                        || resp_len > MAX_PORTABLE_PAYLOAD_BYTES
                                    {
                                        if !resp_ptr.is_null() {
                                            ffi_guard((), || unsafe {
                                                (lib_inner.free)(resp_ptr, resp_len);
                                            });
                                        }
                                        let err_status = if resp_len > MAX_PORTABLE_PAYLOAD_BYTES {
                                            AbiStatusCode::QuotaExceeded
                                        } else {
                                            AbiStatusCode::InvalidArg
                                        };
                                        return Err(core_psf(
                                            err_status,
                                            format!(
                                                "C service dispatch returned invalid buffer (ptr={resp_ptr:p}, len={resp_len})"
                                            ),
                                        ));
                                    }

                                    let out = if resp_len == 0 {
                                        if !resp_ptr.is_null() {
                                            ffi_guard((), || unsafe {
                                                (lib_inner.free)(resp_ptr, 0);
                                            });
                                        }
                                        Vec::new()
                                    } else {
                                        let slice = unsafe {
                                            std::slice::from_raw_parts(resp_ptr, resp_len)
                                        };
                                        let copied = slice.to_vec();
                                        ffi_guard((), || unsafe {
                                            (lib_inner.free)(resp_ptr, resp_len);
                                        });
                                        copied
                                    };
                                    Ok(out)
                                })
                                .await
                                .map_err(|err| {
                                    core_psf(
                                        AbiStatusCode::Internal,
                                        format!("C service dispatch task failed: {err}"),
                                    )
                                })??;

                                Ok(CodecResponse {
                                    codec: req_codec,
                                    payload: out,
                                })
                            })
                        },
                    )
                    .map_err(|err| map_portable_service_error(&err).status as u32)?;
                    if state.cancelled.load(Ordering::Acquire) {
                        let _ = publication.remove();
                        return Err(STATUS_UNAVAILABLE);
                    }
                    pending_publication.0 = Some(publication);
                    Ok(())
                },
            ),
        )) {
            Ok(bytes) => bytes,
            Err(code) => return code,
        };

        // Validate cancellation & handle quota BEFORE invoking guest `cordis_alloc`
        // so rejection paths never perform doomed guest allocations (`Spec A2 §4.1`),
        // while holding `retained.lock()` across `cordis_alloc` and deferring
        // `guard.push(...)` until `cordis_alloc` succeeds so `alloc` failure drops
        // that exact publication via `ArmedPub::drop` without popping from `retained`.
        struct ArmedPub(core::mem::ManuallyDrop<cordis_core::service::MultiLaneServicePublication>);
        impl ArmedPub {
            fn into_inner(self) -> cordis_core::service::MultiLaneServicePublication {
                let mut me = core::mem::ManuallyDrop::new(self);
                // SAFETY: `me` suppresses `Drop`, moving the inner publication out once.
                unsafe { core::mem::ManuallyDrop::take(&mut me.0) }
            }
        }
        impl Drop for ArmedPub {
            fn drop(&mut self) {
                // SAFETY: `Drop` runs only when `into_inner` was not called.
                let pub_guard = unsafe { core::mem::ManuallyDrop::take(&mut self.0) };
                let _ = pub_guard.remove();
            }
        }

        let locked_pub = match pending_publication.0.take() {
            Some(publication) => {
                let guard = retained.lock();
                if state.cancelled.load(Ordering::Acquire) {
                    drop(guard);
                    let _ = publication.remove();
                    return STATUS_UNAVAILABLE;
                }
                if guard.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                    drop(guard);
                    let _ = publication.remove();
                    return STATUS_QUOTA_EXCEEDED;
                }
                Some((guard, ArmedPub(core::mem::ManuallyDrop::new(publication))))
            }
            None => None,
        };

        let mut allocated_reply: Option<(*mut u8, usize)> = None;
        if !out_ptr.is_null() && !out_len.is_null() && !resp_bytes.is_empty() {
            let alloc_fn = state.library.alloc;
            let len = resp_bytes.len();
            let guest_buf = ffi_guard(std::ptr::null_mut(), || unsafe { (alloc_fn)(len) });
            if guest_buf.is_null() {
                return STATUS_INTERNAL;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(resp_bytes.as_ptr(), guest_buf, len);
            }
            allocated_reply = Some((guest_buf, len));
        }

        if let Some((mut guard, armed)) = locked_pub {
            guard.push(armed.into_inner());
        }

        if !out_ptr.is_null() && !out_len.is_null() {
            match allocated_reply {
                Some((guest_buf, len)) => unsafe {
                    *out_ptr = guest_buf;
                    *out_len = len;
                },
                None => unsafe {
                    *out_ptr = std::ptr::null_mut();
                    *out_len = 0;
                },
            }
        }
        STATUS_OK
    })
}

/// Active Fiber generation instance backed by a native C `.so` library.
pub struct CAbiInstance {
    definition: CAbiDefinition,
    library: Arc<LoadedCAbiLibrary>,
    retained: Arc<SyncMutex<Vec<cordis_core::service::MultiLaneServicePublication>>>,
    live_instances: Arc<AtomicUsize>,
    in_flight: Arc<CAbiInFlightTracker>,
}

impl CAbiInstance {
    /// Reserves an in-flight guest execution guard if this instance has not yet
    /// begun closing (`None` once `close()` has closed admission).
    pub(crate) fn enter_in_flight(&self) -> Option<CAbiInFlightGuard> {
        self.in_flight.enter()
    }
}

impl Drop for CAbiInstance {
    fn drop(&mut self) {
        self.live_instances.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ForeignInstance for CAbiInstance {
    type Error = CAbiLoadError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        let Some(entry_guard) = self.enter_in_flight() else {
            let name = self.definition.name.clone();
            return Box::pin(async move {
                Err(CAbiLoadError::EntryFailed {
                    name,
                    status: STATUS_UNAVAILABLE,
                })
            });
        };
        let library = Arc::clone(&self.library);
        let retained = Arc::clone(&self.retained);
        let config_bytes = self.definition.config_bytes.clone();
        let plugin_name = self.definition.name.clone();
        let authority = Arc::clone(&self.definition.authority);
        let in_flight = Arc::clone(&self.in_flight);

        Box::pin(async move {
            let entry_guard = entry_guard;
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .map_err(|err| CAbiLoadError::Trapped {
                    name: plugin_name.clone(),
                    detail: err.to_string(),
                })?;

            let cancelled = Arc::new(AtomicBool::new(false));
            struct CancelActivateGuard {
                cancelled: Arc<AtomicBool>,
                retained: Arc<SyncMutex<Vec<cordis_core::service::MultiLaneServicePublication>>>,
                armed: bool,
            }
            impl Drop for CancelActivateGuard {
                fn drop(&mut self) {
                    if self.armed {
                        let drained = {
                            let mut guard = self.retained.lock();
                            self.cancelled.store(true, Ordering::Release);
                            std::mem::take(&mut *guard)
                        };
                        for publication in drained {
                            let _ = publication.remove();
                        }
                    }
                }
            }
            let mut cancel_guard = CancelActivateGuard {
                cancelled: Arc::clone(&cancelled),
                retained: Arc::clone(&retained),
                armed: true,
            };

            let runtime = tokio::runtime::Handle::current();
            let host_state = Box::new(NativeCAbiHostState {
                context,
                library: Arc::clone(&library),
                retained,
                cancelled,
                runtime,
                authority,
                in_flight,
            });

            let status = match tokio::task::spawn_blocking(move || {
                let _entry_guard = entry_guard;
                let mut host_ctx = CordisHostContext {
                    host_call: native_c_abi_host_call,
                    user_data: (&*host_state as *const NativeCAbiHostState) as *mut c_void,
                };
                let res = ffi_guard_with(Err, || unsafe {
                    Ok((library.entry)(
                        (&mut host_ctx as *mut CordisHostContext) as *mut c_void,
                        ffi_bytes_ptr(&config_bytes),
                        config_bytes.len(),
                    ))
                });
                drop(host_state);
                res
            })
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(detail)) => {
                    return Err(CAbiLoadError::Trapped {
                        name: plugin_name,
                        detail,
                    });
                }
                Err(join_err) => {
                    return Err(CAbiLoadError::Trapped {
                        name: plugin_name,
                        detail: format!("C ABI entry task failed: {join_err}"),
                    });
                }
            };

            if status != STATUS_OK {
                return Err(CAbiLoadError::EntryFailed {
                    name: plugin_name,
                    status,
                });
            }

            cancel_guard.armed = false;
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            let drained = std::mem::take(&mut *self.retained.lock());
            for publication in drained {
                let _ = publication.remove();
            }
            self.in_flight.close_and_drain().await;
            Ok(())
        })
    }
}

/// Executor hosting native non-Rust C ABI `.so` plugins (`c_abi_v1`).
#[derive(Clone, Default)]
pub struct CAbiExecutor {
    live_instances: Arc<AtomicUsize>,
}

impl CAbiExecutor {
    /// Construct a new [`CAbiExecutor`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently live C ABI Fiber instances.
    pub fn live_instance_count(&self) -> usize {
        self.live_instances.load(Ordering::Acquire)
    }

    /// Wrap this executor as a `cordis-core` [`ForeignPlugin`].
    pub fn plugin(&self, name: impl Into<String>, inject: InjectSpec) -> ForeignPlugin<Self> {
        ForeignPlugin::new(name, Arc::new(self.clone())).with_inject(inject)
    }

    /// Stage and `dlopen` a C ABI dynamic library from `library_path`,
    /// bound to an optional shared [`Arc<PreloadedRuntime>`] lease (`AP-38`).
    pub fn load_library(
        library_path: impl AsRef<Path>,
        stage_policy: StagePolicy,
        unload_policy: NativeUnloadPolicy,
        preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    ) -> Result<Arc<LoadedCAbiLibrary>, CAbiLoadError> {
        let library_path = library_path.as_ref();
        let handle = LoadedNativeLibraryHandle::load_from_path(
            library_path,
            stage_policy,
            unload_policy,
            preloaded_runtime,
        )
        .map_err(|e| CAbiLoadError::LibraryOpen {
            path: library_path.to_path_buf(),
            message: e.to_string(),
        })?;
        Self::resolve_symbols_from_handle(library_path, handle)
    }

    /// `dlopen` a C ABI dynamic library directly from an already-staged
    /// [`Arc<StagedFileLease>`] (`AP-38`).
    pub fn load_library_from_lease(
        staged_lease: Arc<StagedFileLease>,
        unload_policy: NativeUnloadPolicy,
        preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    ) -> Result<Arc<LoadedCAbiLibrary>, CAbiLoadError> {
        let display_path = staged_lease.path().to_path_buf();
        let handle = LoadedNativeLibraryHandle::load_from_lease(
            staged_lease,
            unload_policy,
            preloaded_runtime,
        )
        .map_err(|e| CAbiLoadError::LibraryOpen {
            path: display_path.clone(),
            message: e.to_string(),
        })?;
        Self::resolve_symbols_from_handle(&display_path, handle)
    }

    fn resolve_symbols_from_handle(
        display_path: &Path,
        handle: LoadedNativeLibraryHandle,
    ) -> Result<Arc<LoadedCAbiLibrary>, CAbiLoadError> {
        let lib_ref = handle.library();
        let alloc: CordisAllocFn = unsafe {
            *lib_ref
                .get::<CordisAllocFn>(SYMBOL_ALLOC.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: display_path.to_path_buf(),
                    symbol: SYMBOL_ALLOC,
                    message: e.to_string(),
                })?
        };
        let free: CordisFreeFn = unsafe {
            *lib_ref
                .get::<CordisFreeFn>(SYMBOL_FREE.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: display_path.to_path_buf(),
                    symbol: SYMBOL_FREE,
                    message: e.to_string(),
                })?
        };
        let entry: CordisPluginEntryFn = unsafe {
            *lib_ref
                .get::<CordisPluginEntryFn>(SYMBOL_ENTRY.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: display_path.to_path_buf(),
                    symbol: SYMBOL_ENTRY,
                    message: e.to_string(),
                })?
        };
        let service_dispatch: Option<CordisServiceDispatchFn> = unsafe {
            lib_ref
                .get::<CordisServiceDispatchFn>(SYMBOL_SERVICE_DISPATCH.as_bytes())
                .ok()
                .map(|sym| *sym)
        };

        Ok(Arc::new(LoadedCAbiLibrary {
            alloc,
            free,
            entry,
            service_dispatch,
            handle,
        }))
    }

    /// Validate a [`CAbiDefinition`] (verifying required symbols) and seal a
    /// [`PreparedPlugin`] ready for `root.spawn(...)`.
    pub fn prepare_plugin(
        &self,
        definition: impl Into<CAbiDefinition>,
    ) -> Result<PreparedPlugin, CAbiLoadError> {
        let definition = definition.into();
        let plugin = self.plugin(definition.name.clone(), definition.inject.clone());
        let input = plugin.prepare(definition)?;
        Ok(PreparedPlugin::from_input(plugin, input))
    }

    /// Validate a [`CAbiDefinition`] and seal a [`PreparedChange`] ready for
    /// hot-reload `FiberHandle::update` / `era_swap`.
    pub fn prepare_change(
        &self,
        definition: impl Into<CAbiDefinition>,
    ) -> Result<PreparedChange, CAbiLoadError> {
        let definition = definition.into();
        let plugin = self.plugin(definition.name.clone(), definition.inject.clone());
        let input = plugin.prepare(definition)?;
        Ok(PreparedChange::from_input::<ForeignPlugin<Self>>(input))
    }
}

/// Prepared C ABI plugin definition holding the validated shared library.
#[derive(Clone)]
pub struct PreparedCAbiDefinition {
    definition: CAbiDefinition,
    library: Arc<LoadedCAbiLibrary>,
}

impl PluginExecutor for CAbiExecutor {
    type Config = CAbiDefinition;
    type Definition = PreparedCAbiDefinition;
    type Instance = CAbiInstance;
    type Error = CAbiLoadError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        let library = match &config.source {
            CAbiLibrarySource::Preloaded(existing) => Arc::clone(existing),
            CAbiLibrarySource::Path(path_src) => Self::load_library(
                &path_src.library_path,
                path_src.stage_policy,
                path_src.unload_policy,
                path_src.preloaded_runtime.clone(),
            )?,
        };
        Ok(PreparedCAbiDefinition {
            definition: config,
            library,
        })
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let live_instances = Arc::clone(&self.live_instances);
        Box::pin(async move {
            live_instances.fetch_add(1, Ordering::AcqRel);
            Ok(CAbiInstance {
                definition: definition.definition,
                library: definition.library,
                retained: Arc::new(SyncMutex::new(Vec::new())),
                in_flight: CAbiInFlightTracker::new(),
                live_instances,
            })
        })
    }
}

#[cfg(all(test, not(miri)))]
mod unit_tests {
    use super::*;
    use crate::test_harness::{self as harness, cordis_test};

    #[test]
    fn c_abi_executor_load_refusals_and_host_call_pointer_guards_fail_closed() {
        let exec = CAbiExecutor::new();
        assert_eq!(exec.live_instance_count(), 0);
        let _plug = exec.plugin("c.abi.test", InjectSpec::default());

        let missing = CAbiExecutor::load_library(
            Path::new("/nonexistent/cordis-missing-c-abi.so"),
            StagePolicy::default(),
            NativeUnloadPolicy::default(),
            None,
        );
        assert!(matches!(missing, Err(CAbiLoadError::LibraryOpen { .. })));

        let bad_lease =
            crate::library_staging::stage_dynamic_library_bytes_lease(b"not-an-elf", "bad_c_abi")
                .expect("stage non-elf lease");
        let bad_open =
            CAbiExecutor::load_library_from_lease(bad_lease, NativeUnloadPolicy::default(), None);
        assert!(matches!(bad_open, Err(CAbiLoadError::LibraryOpen { .. })));

        assert_eq!(
            unsafe {
                native_c_abi_host_call(
                    std::ptr::null_mut(),
                    OP_LOG,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            STATUS_INVALID_ARG
        );
        assert_eq!(
            unsafe {
                native_c_abi_host_call(
                    std::ptr::dangling_mut::<c_void>(),
                    OP_LOG,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            STATUS_INVALID_ARG
        );
    }

    cordis_test! {
        async fn c_abi_default_call_method_emit_payload_boundary_and_inflight_drain_hold() {
            let root = cordis_core::Context::new();
            let fctx = ForeignContext::try_new(root.clone()).expect("foreign root");
            fctx.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .expect("bind reentrant domain");

            let contract = default_portable_contract("c.abi.default.svc").unwrap();
            let pub_guard = provide_codec_service(
                &fctx,
                ServiceName::new("c.abi.default.svc"),
                contract,
                CodecSet::new(vec![CodecId::Json]),
                None,
                |req: CodecRequest| {
                    Box::pin(async move {
                        assert_eq!(req.method, "call");
                        Ok(CodecResponse {
                            codec: req.codec,
                            payload: br#"{"method":"call"}"#.to_vec(),
                        })
                    })
                },
            )
            .expect("provide codec service");

            let call_out = dispatch_c_abi_host_op_async(
                &fctx,
                OP_CALL_SERVICE,
                br#"{"service":"c.abi.default.svc"}"#,
                |_, _| Ok(()),
                |_, _| Ok(()),
            )
            .await
            .expect("call service with omitted method defaults to `call`");
            let call_val: serde_json::Value = serde_json::from_slice(&call_out).unwrap();
            assert_eq!(call_val["payload"]["method"], "call");
            drop(pub_guard);

            let exact_req = serde_json::to_vec(&serde_json::json!({
                "event": "c.abi.bound.ev",
                "payload": "a".repeat(MAX_EVENT_PAYLOAD_BYTES - 2),
            }))
            .unwrap();
            let exact_res = dispatch_c_abi_host_op_async(
                &fctx,
                OP_EMIT_EVENT,
                &exact_req,
                |_, _| Ok(()),
                |_, _| Ok(()),
            )
            .await;
            assert_eq!(exact_res, Ok(br#"{"ok":true}"#.to_vec()));

            for extra in [1_usize, 2] {
                let over_req = serde_json::to_vec(&serde_json::json!({
                    "event": "c.abi.bound.ev",
                    "payload": "a".repeat(MAX_EVENT_PAYLOAD_BYTES - 2 + extra),
                }))
                .unwrap();
                let over_res = dispatch_c_abi_host_op_async(
                    &fctx,
                    OP_EMIT_EVENT,
                    &over_req,
                    |_, _| Ok(()),
                    |_, _| Ok(()),
                )
                .await;
                assert_eq!(over_res, Err(STATUS_QUOTA_EXCEEDED));
            }

            let tracker = CAbiInFlightTracker::new();
            let g1 = tracker.enter().expect("first guard");
            let g2 = tracker.enter().expect("second guard");
            let mut drain_fut = Box::pin(tracker.close_and_drain());
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(
                drain_fut.as_mut().poll(&mut cx).is_pending(),
                "close_and_drain must stay pending while active guards > 0"
            );
            assert!(tracker.enter().is_none(), "closed tracker rejects new enters");
            drop(g1);
            assert!(drain_fut.as_mut().poll(&mut cx).is_pending());
            drop(g2);
            assert!(drain_fut.as_mut().poll(&mut cx).is_ready());
        }
    }
}
