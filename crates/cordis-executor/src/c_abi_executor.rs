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
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_core::event::{DispatchError, OpaqueWirePayload, Routing, WireBytes};
use cordis_core::service::{PortableServiceError, PortableServiceFailure, ServiceName};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::PluginAuthority;
use cordis_plugin_abi::c_abi_v1::{
    OP_CALL_SERVICE, OP_EMIT_EVENT, OP_LOG, OP_PROVIDE_SERVICE, STATUS_CODEC_UNSUPPORTED,
    STATUS_INTERNAL, STATUS_INVALID_ARG, STATUS_OK, STATUS_PERMISSION_DENIED, STATUS_UNAVAILABLE,
    SYMBOL_ALLOC, SYMBOL_ENTRY, SYMBOL_FREE, SYMBOL_SERVICE_DISPATCH,
};
use libloading::Library;
use parking_lot::Mutex as SyncMutex;
use thiserror::Error;

use crate::dual_lane::{
    CodecId, CodecRequest, CodecResponse, CodecServiceError, CodecSet, MAX_HOST_HANDLES_PER_PLUGIN,
    MAX_PORTABLE_PAYLOAD_BYTES, bind_codec_service, decode_cbor_bounded, default_portable_contract,
    provide_codec_service,
};
use crate::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use crate::library_staging::{
    NativeLibraryLoader, NativeUnloadPolicy, StagePolicy, StagedFileLease,
};
use crate::runtime_store::PreloadedRuntime;
use crate::wasi_permissions::{
    check_authority_capability, default_restricted_authority, with_host_caller_authority,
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

/// Unload policy for native C shared libraries (aliased to [`NativeUnloadPolicy`]).
pub type CAbiUnloadPolicy = NativeUnloadPolicy;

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
    // Drop `library` before `preloaded_runtime` and `staged_lease` so `dlclose`
    // completes while the shared runtime and staged copy are still alive.
    library: Option<Library>,
    preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    staged_lease: Arc<StagedFileLease>,
    unload_policy: CAbiUnloadPolicy,
    alloc: CordisAllocFn,
    free: CordisFreeFn,
    entry: CordisPluginEntryFn,
    service_dispatch: Option<CordisServiceDispatchFn>,
}

// SAFETY: Resolved C function pointers and `Library` stay valid while
// `LoadedCAbiLibrary` is held (or retained under `RetainMapping`).
unsafe impl Send for LoadedCAbiLibrary {}
unsafe impl Sync for LoadedCAbiLibrary {}

impl std::fmt::Debug for LoadedCAbiLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedCAbiLibrary")
            .field("staged_path", &self.staged_lease.path())
            .field("unload_policy", &self.unload_policy)
            .field("has_service_dispatch", &self.service_dispatch.is_some())
            .finish()
    }
}

impl Drop for LoadedCAbiLibrary {
    fn drop(&mut self) {
        NativeLibraryLoader::finalize_drop(
            self.library.take(),
            &self.staged_lease,
            self.unload_policy,
        );
        if self.unload_policy == CAbiUnloadPolicy::RetainMapping
            && let Some(runtime) = self.preloaded_runtime.take()
        {
            std::mem::forget(runtime);
        }
    }
}

impl LoadedCAbiLibrary {
    /// Returns the staged or immutable filesystem path loaded by the OS loader.
    pub fn staged_path(&self) -> &Path {
        self.staged_lease.path()
    }

    /// Returns the underlying shared [`StagedFileLease`].
    pub fn staged_lease(&self) -> &Arc<StagedFileLease> {
        &self.staged_lease
    }

    /// Returns the shared [`Arc<PreloadedRuntime>`] lease bound to this library, if any.
    pub fn preloaded_runtime(&self) -> Option<&Arc<PreloadedRuntime>> {
        self.preloaded_runtime.as_ref()
    }

    /// Returns whether the library exported the optional `cordis_service_dispatch` symbol.
    pub fn has_service_dispatch(&self) -> bool {
        self.service_dispatch.is_some()
    }
}

/// Definition describing a native C ABI `.so` plugin to load into Cordis.
#[derive(Clone, Debug)]
pub struct CAbiDefinition {
    /// Logical plugin name.
    pub name: String,
    /// Path to the compiled C `.so` / `.dylib` / `.dll`.
    pub library_path: PathBuf,
    /// Optional preloaded shared library reused across multiple instances (`AP-38`).
    pub preloaded_library: Option<Arc<LoadedCAbiLibrary>>,
    /// Optional preloaded shared runtime lease retained for the lifetime of the loaded library.
    pub preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    /// Optional serialized JSON config bytes passed to `cordis_plugin_entry`.
    pub config_bytes: Vec<u8>,
    /// Declared `cordis-core` Service injection dependencies.
    pub inject: InjectSpec,
    /// Library staging policy before `dlopen`.
    pub stage_policy: StagePolicy,
    /// OS dynamic library unload policy.
    pub unload_policy: CAbiUnloadPolicy,
    /// Mandatory fail-closed permission authority governing hostcalls.
    pub authority: Arc<PluginAuthority>,
}

impl CAbiDefinition {
    /// Create a [`CAbiDefinition`] from a plugin name and shared library path.
    ///
    /// Defaults to a fail-closed deny-all [`PluginAuthority`]; callers must
    /// attach explicit grants via [`Self::with_authority`] for privileged hostcalls.
    pub fn from_path(name: impl Into<String>, library_path: impl AsRef<Path>) -> Self {
        let name = name.into();
        let authority = default_restricted_authority(&name);
        Self {
            name,
            library_path: library_path.as_ref().to_path_buf(),
            preloaded_library: None,
            preloaded_runtime: None,
            config_bytes: Vec::new(),
            inject: InjectSpec::none(),
            stage_policy: StagePolicy::default(),
            unload_policy: CAbiUnloadPolicy::default(),
            authority,
        }
    }

    /// Create a [`CAbiDefinition`] reusing an already-loaded shared [`Arc<LoadedCAbiLibrary>`].
    ///
    /// Defaults to a fail-closed deny-all [`PluginAuthority`]; callers must
    /// attach explicit grants via [`Self::with_authority`] for privileged hostcalls.
    pub fn from_loaded(name: impl Into<String>, library: Arc<LoadedCAbiLibrary>) -> Self {
        let name = name.into();
        let authority = default_restricted_authority(&name);
        Self {
            name,
            library_path: library.staged_path().to_path_buf(),
            preloaded_runtime: library.preloaded_runtime().cloned(),
            preloaded_library: Some(library),
            config_bytes: Vec::new(),
            inject: InjectSpec::none(),
            stage_policy: StagePolicy::default(),
            unload_policy: CAbiUnloadPolicy::default(),
            authority,
        }
    }

    /// Attach raw config bytes (JSON/CBOR) forwarded to `cordis_plugin_entry`.
    pub fn with_config_bytes(mut self, bytes: Vec<u8>) -> Self {
        self.config_bytes = bytes;
        self
    }

    /// Declare Service dependencies required before activation.
    pub fn with_inject(mut self, inject: InjectSpec) -> Self {
        self.inject = inject;
        self
    }

    /// Override the library staging policy.
    pub fn with_stage_policy(mut self, policy: StagePolicy) -> Self {
        self.stage_policy = policy;
        self
    }

    /// Override the OS library unload policy.
    pub fn with_unload_policy(mut self, policy: CAbiUnloadPolicy) -> Self {
        self.unload_policy = policy;
        self
    }

    /// Override the fail-closed [`PluginAuthority`] governing `c_abi_v1` hostcalls.
    pub fn with_authority(mut self, authority: Arc<PluginAuthority>) -> Self {
        self.authority = authority;
        self
    }

    /// Attach a shared [`Arc<PreloadedRuntime>`] lease so the preloaded runtime stays
    /// alive for the lifetime of the loaded C ABI dynamic library.
    pub fn with_preloaded_runtime(mut self, runtime: Arc<PreloadedRuntime>) -> Self {
        self.preloaded_runtime = Some(runtime);
        self
    }
}

/// Parse codec names from a `c_abi_v1` JSON registration descriptor.
pub(crate) fn parse_c_abi_codec_set(
    names: Option<&[serde_json::Value]>,
) -> Result<CodecSet, u32> {
    let Some(list) = names else {
        return Ok(CodecSet::polyglot_default());
    };
    if list.is_empty() {
        return Ok(CodecSet::polyglot_default());
    }
    let mut codecs = Vec::new();
    for item in list {
        if let Some(codec) = item.as_str().and_then(CodecId::parse) {
            codecs.push(codec);
        }
    }
    if codecs.is_empty() {
        Err(STATUS_CODEC_UNSUPPORTED)
    } else {
        Ok(CodecSet::new(codecs))
    }
}

/// Convert JSON payload bytes to the negotiated [`CodecId`] (`Cbor` or `Json`).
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
        CodecId::Rkyv | CodecId::Postcard => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Map a [`PortableServiceError`] to the most specific `c_abi_v1` status code.
pub(crate) fn portable_service_error_to_status(err: &PortableServiceError) -> u32 {
    match err {
        PortableServiceError::StaleGeneration
        | PortableServiceError::Unavailable { .. }
        | PortableServiceError::DuplicatePublication { .. }
        | PortableServiceError::StaleOccurrence { .. }
        | PortableServiceError::ExecutionDomainUnbound
        | PortableServiceError::ExecutionDomainBindingConflict
        | PortableServiceError::ExecutionDomainReentryUnsupported { .. } => STATUS_UNAVAILABLE,
        PortableServiceError::ContractMismatch { .. }
        | PortableServiceError::InvalidPacket(_)
        | PortableServiceError::CapabilityClaim(_) => STATUS_INVALID_ARG,
        PortableServiceError::Provider(_) | PortableServiceError::ProviderPanicked { .. } | _ => {
            STATUS_INTERNAL
        }
    }
}

/// Map a [`CodecServiceError`] to the most specific `c_abi_v1` status code.
pub(crate) fn codec_service_error_to_status(err: &CodecServiceError) -> u32 {
    match err {
        CodecServiceError::Negotiation(_) | CodecServiceError::ResponseCodecMismatch { .. } => {
            STATUS_CODEC_UNSUPPORTED
        }
        CodecServiceError::Service(inner) => portable_service_error_to_status(inner),
        CodecServiceError::MalformedEnvelope { .. } | CodecServiceError::EncodeFailed { .. } => {
            STATUS_INTERNAL
        }
    }
}

/// Decode response bytes in `codec` (`Cbor` or `Json`) into a JSON value for
/// uniform consumption by C and Core Wasm guests.
pub(crate) fn decode_codec_bytes_to_json(
    codec: CodecId,
    bytes: &[u8],
) -> Result<serde_json::Value, u32> {
    match codec {
        CodecId::Json => serde_json::from_slice(bytes).map_err(|_| STATUS_INTERNAL),
        CodecId::Cbor => decode_cbor_bounded(bytes).map_err(|_| STATUS_INTERNAL),
        CodecId::Rkyv | CodecId::Postcard => Err(STATUS_CODEC_UNSUPPORTED),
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
            let req: serde_json::Value =
                serde_json::from_slice(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            let service = req
                .get("service")
                .and_then(|v| v.as_str())
                .ok_or(STATUS_INVALID_ARG)?;
            authorize("service:provide", service)?;
            let codecs = parse_c_abi_codec_set(
                req.get("codecs")
                    .and_then(|v| v.as_array())
                    .map(|a| a.as_slice()),
            )?;
            register_service(service, codecs)?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_CALL_SERVICE => {
            let req: serde_json::Value =
                serde_json::from_slice(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            let service = req
                .get("service")
                .and_then(|v| v.as_str())
                .ok_or(STATUS_INVALID_ARG)?;
            authorize("service:call", service)?;
            let method = req
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("call")
                .to_owned();
            let payload_val = req
                .get("payload")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let explicit_codecs = req
                .get("codecs")
                .and_then(|v| v.as_array())
                .map(|a| a.as_slice());
            let filtered: Vec<CodecId> = parse_c_abi_codec_set(explicit_codecs)?
                .as_slice()
                .iter()
                .copied()
                .filter(|c| !matches!(c, CodecId::Rkyv | CodecId::Postcard))
                .collect();
            let preferred = if filtered.is_empty() {
                if explicit_codecs.is_some_and(|a| !a.is_empty()) {
                    return Err(STATUS_CODEC_UNSUPPORTED);
                }
                CodecSet::polyglot_default()
            } else {
                CodecSet::new(filtered)
            };

            let contract = default_portable_contract(service).map_err(|_| STATUS_INVALID_ARG)?;

            let svc_name = ServiceName::new(service);
            let bound = bind_codec_service(context, &svc_name, &contract, &preferred)
                .await
                .map_err(|err| codec_service_error_to_status(&err))?;
            let codec = bound.codec();
            let wire_payload = encode_json_value_for_codec(&payload_val, codec)?;
            let reply_bytes = bound
                .call_with_codec(codec, method, wire_payload)
                .await
                .map_err(|err| codec_service_error_to_status(&err))?;

            let decoded = decode_codec_bytes_to_json(codec, &reply_bytes)?;
            let envelope = serde_json::json!({
                "codec": codec.as_str(),
                "payload": decoded,
            });
            serde_json::to_vec(&envelope).map_err(|_| STATUS_INTERNAL)
        }
        OP_EMIT_EVENT => {
            let req: serde_json::Value =
                serde_json::from_slice(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            let event_name = req
                .get("event")
                .and_then(|v| v.as_str())
                .ok_or(STATUS_INVALID_ARG)?
                .to_owned();
            authorize("event:emit", &event_name)?;
            let payload_val = req
                .get("payload")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let payload_bytes =
                serde_json::to_vec(&payload_val).map_err(|_| STATUS_INVALID_ARG)?;
            let scope = context.scope().map_err(|_| STATUS_UNAVAILABLE)?;
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(CodecId::Json),
                bytes: WireBytes::Owned(Arc::new(payload_bytes)),
                origin_tag: None,
            };
            context
                .emit_wire(event_name, Routing::Scoped(scope), wire_payload)
                .await
                .map_err(|err| match err {
                    crate::ForeignWireDispatchError::StaleGeneration => STATUS_UNAVAILABLE,
                    crate::ForeignWireDispatchError::Dispatch(
                        DispatchError::WireCodecUnsupported { .. },
                    ) => STATUS_CODEC_UNSUPPORTED,
                    crate::ForeignWireDispatchError::Dispatch(_) => STATUS_INTERNAL,
                })?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_LOG => {
            let msg = std::str::from_utf8(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            // Wire OP_LOG into the Runtime's structured Logger (`AP-41`).
            context.logger().info(msg);
            Ok(Vec::new())
        }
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

struct NativeCAbiHostState {
    context: ForeignContext,
    library: Arc<LoadedCAbiLibrary>,
    retained: Arc<SyncMutex<Vec<cordis_core::service::MultiLaneServicePublication>>>,
    cancelled: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
    authority: Arc<PluginAuthority>,
    in_flight_calls: Arc<AtomicUsize>,
    in_flight_notify: Arc<tokio::sync::Notify>,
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
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host_ctx` is `thin->user_data` (standard C closure convention),
        // pointing to the `NativeCAbiHostState` constructed by `CAbiInstance::activate`.
        let _ = core::mem::size_of::<CordisHostContext>();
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
                if check_authority_capability(&authority, cap_name, scope) {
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
                    return Err(STATUS_UNAVAILABLE);
                }
                let lib_for_svc = Arc::clone(&lib);
                let in_flight_for_svc = Arc::clone(&state.in_flight_calls);
                let notify_for_svc = Arc::clone(&state.in_flight_notify);
                let svc_name_owned = service_name.to_owned();
                let contract =
                    default_portable_contract(service_name).map_err(|_| STATUS_INVALID_ARG)?;
                let publication = provide_codec_service(
                    &ctx,
                    ServiceName::from(service_name.to_owned()),
                    contract,
                    codecs,
                    move |request: CodecRequest| {
                        let lib_inner = Arc::clone(&lib_for_svc);
                        let in_flight_inner = Arc::clone(&in_flight_for_svc);
                        let notify_inner = Arc::clone(&notify_for_svc);
                        let svc_name = svc_name_owned.clone();
                        Box::pin(async move {
                            let req_codec = request.codec;
                            let req_payload = request.payload;
                            struct InFlightGuard {
                                count: Arc<AtomicUsize>,
                                notify: Arc<tokio::sync::Notify>,
                            }
                            impl Drop for InFlightGuard {
                                fn drop(&mut self) {
                                    if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
                                        self.notify.notify_waiters();
                                    }
                                }
                            }
                            in_flight_inner.fetch_add(1, Ordering::AcqRel);
                            let in_flight_guard = InFlightGuard {
                                count: in_flight_inner,
                                notify: notify_inner,
                            };
                            let out = tokio::task::spawn_blocking(move || {
                                let _guard = in_flight_guard;
                                let tag = req_codec.to_abi_byte();
                                let mut resp_ptr: *mut u8 = std::ptr::null_mut();
                                let mut resp_len: usize = 0;
                                let status = catch_unwind(AssertUnwindSafe(|| unsafe {
                                    (dispatch_fn)(
                                        ffi_bytes_ptr(svc_name.as_bytes()),
                                        svc_name.len(),
                                        tag,
                                        ffi_bytes_ptr(&req_payload),
                                        req_payload.len(),
                                        &mut resp_ptr,
                                        &mut resp_len,
                                    )
                                }))
                                .map_err(|_| PortableServiceFailure {
                                    code: "cordis/c-abi-trap".into(),
                                    message: "C service dispatch panicked".into(),
                                    receipt: None,
                                    status: None,
                                })?;

                                if status != STATUS_OK {
                                    return Err(PortableServiceFailure {
                                        code: "cordis/c-abi-error".into(),
                                        message: format!(
                                            "C service dispatch returned status {status}"
                                        ),
                                        receipt: None,
                                        status: None,
                                    });
                                }

                                if (resp_len > 0 && resp_ptr.is_null())
                                    || resp_len > MAX_PORTABLE_PAYLOAD_BYTES
                                {
                                    if !resp_ptr.is_null() {
                                        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                                            (lib_inner.free)(resp_ptr, resp_len);
                                        }));
                                    }
                                    return Err(PortableServiceFailure {
                                        code: "cordis/c-abi-invalid-response".into(),
                                        message: format!(
                                            "C service dispatch returned invalid buffer (ptr={resp_ptr:p}, len={resp_len})"
                                        ),
                                        receipt: None,
                                        status: None,
                                    });
                                }

                                let out = if resp_len == 0 {
                                    if !resp_ptr.is_null() {
                                        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                                            (lib_inner.free)(resp_ptr, 0);
                                        }));
                                    }
                                    Vec::new()
                                } else {
                                    let slice =
                                        unsafe { std::slice::from_raw_parts(resp_ptr, resp_len) };
                                    let copied = slice.to_vec();
                                    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                                        (lib_inner.free)(resp_ptr, resp_len);
                                    }));
                                    copied
                                };
                                Ok(out)
                            })
                            .await
                            .map_err(|err| PortableServiceFailure {
                                code: "cordis/c-abi-join".into(),
                                message: format!("C service dispatch task failed: {err}"),
                                receipt: None,
                                status: None,
                            })??;

                            Ok(CodecResponse {
                                codec: req_codec,
                                payload: out,
                            })
                        })
                    },
                )
                .map_err(|err| portable_service_error_to_status(&err))?;
                if state.cancelled.load(Ordering::Acquire) {
                    let _ = publication.remove();
                    return Err(STATUS_UNAVAILABLE);
                }
                pending_publication.0 = Some(publication);
                Ok(())
            },
        ))) {
            Ok(bytes) => bytes,
            Err(code) => return code,
        };

        let mut allocated_reply: Option<(*mut u8, usize)> = None;
        if !out_ptr.is_null() && !out_len.is_null() && !resp_bytes.is_empty() {
            let guest_buf = unsafe { (state.library.alloc)(resp_bytes.len()) };
            if guest_buf.is_null() {
                if let Some(publication) = pending_publication.0.take() {
                    let _ = publication.remove();
                }
                return STATUS_INTERNAL;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(resp_bytes.as_ptr(), guest_buf, resp_bytes.len());
            }
            allocated_reply = Some((guest_buf, resp_bytes.len()));
        }

        if let Some(publication) = pending_publication.0.take() {
            let mut guard = retained.lock();
            if state.cancelled.load(Ordering::Acquire) || guard.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                drop(guard);
                let _ = publication.remove();
                if let Some((ptr, len)) = allocated_reply {
                    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                        (state.library.free)(ptr, len);
                    }));
                }
                return STATUS_UNAVAILABLE;
            }
            guard.push(publication);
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
    }));

    result.unwrap_or(STATUS_INTERNAL)
}

/// Active Fiber generation instance backed by a native C `.so` library.
pub struct CAbiInstance {
    definition: CAbiDefinition,
    library: Arc<LoadedCAbiLibrary>,
    retained: Arc<SyncMutex<Vec<cordis_core::service::MultiLaneServicePublication>>>,
    live_instances: Arc<AtomicUsize>,
    in_flight_calls: Arc<AtomicUsize>,
    in_flight_notify: Arc<tokio::sync::Notify>,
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
        let library = Arc::clone(&self.library);
        let retained = Arc::clone(&self.retained);
        let config_bytes = self.definition.config_bytes.clone();
        let plugin_name = self.definition.name.clone();
        let authority = Arc::clone(&self.definition.authority);
        let in_flight_calls = Arc::clone(&self.in_flight_calls);
        let in_flight_notify = Arc::clone(&self.in_flight_notify);

        Box::pin(async move {
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .map_err(|err| CAbiLoadError::Trapped {
                    name: plugin_name.clone(),
                    detail: err.to_string(),
                })?;

            let cancelled = Arc::new(AtomicBool::new(false));
            // RAII rollback guard: on early return, error, panic, or async
            // cancellation, marks activation cancelled and withdraws every
            // retained service publication (`AP-41`, `AP-72`).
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
                in_flight_calls,
                in_flight_notify,
            });

            let status = match tokio::task::spawn_blocking(move || {
                let mut host_ctx = CordisHostContext {
                    host_call: native_c_abi_host_call,
                    user_data: (&*host_state as *const NativeCAbiHostState) as *mut c_void,
                };
                let res = catch_unwind(AssertUnwindSafe(|| unsafe {
                    (library.entry)(
                        (&mut host_ctx as *mut CordisHostContext) as *mut c_void,
                        ffi_bytes_ptr(&config_bytes),
                        config_bytes.len(),
                    )
                }));
                drop(host_state);
                res
            })
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(_)) | Err(_) => {
                    return Err(CAbiLoadError::Trapped {
                        name: plugin_name,
                        detail: "panic across C ABI entry".into(),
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
            loop {
                let notified = self.in_flight_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.in_flight_calls.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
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

    /// Stage and `dlopen` a C ABI dynamic library once, returning a shared
    /// [`Arc<LoadedCAbiLibrary>`] reusable across multiple [`CAbiDefinition::from_loaded`]
    /// instances (`DR2-C2` / `AP-38`).
    pub fn load_library(
        library_path: impl AsRef<Path>,
        stage_policy: StagePolicy,
        unload_policy: CAbiUnloadPolicy,
    ) -> Result<Arc<LoadedCAbiLibrary>, CAbiLoadError> {
        Self::load_library_with_runtime(library_path, stage_policy, unload_policy, None)
    }

    /// Stage and `dlopen` a C ABI dynamic library bound to an optional shared
    /// [`Arc<PreloadedRuntime>`] lease so the preloaded runtime stays mapped for
    /// the lifetime of the loaded library.
    pub fn load_library_with_runtime(
        library_path: impl AsRef<Path>,
        stage_policy: StagePolicy,
        unload_policy: CAbiUnloadPolicy,
        preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    ) -> Result<Arc<LoadedCAbiLibrary>, CAbiLoadError> {
        let library_path = library_path.as_ref();
        let (lib, staged_lease) =
            NativeLibraryLoader::load(library_path, stage_policy, preloaded_runtime.as_ref()).map_err(|e| {
                CAbiLoadError::LibraryOpen {
                    path: library_path.to_path_buf(),
                    message: e.to_string(),
                }
            })?;

        struct LoaderGuard {
            lib: Option<Library>,
            preloaded_runtime: Option<Arc<PreloadedRuntime>>,
            lease: Arc<StagedFileLease>,
            policy: CAbiUnloadPolicy,
        }
        impl Drop for LoaderGuard {
            fn drop(&mut self) {
                NativeLibraryLoader::finalize_drop(self.lib.take(), &self.lease, self.policy);
                if self.policy == CAbiUnloadPolicy::RetainMapping
                    && let Some(runtime) = self.preloaded_runtime.take()
                {
                    std::mem::forget(runtime);
                }
            }
        }
        let mut guard = LoaderGuard {
            lib: Some(lib),
            preloaded_runtime,
            lease: staged_lease,
            policy: unload_policy,
        };
        let lib_ref = guard.lib.as_ref().expect("library present");

        let alloc: CordisAllocFn = unsafe {
            *lib_ref
                .get::<CordisAllocFn>(SYMBOL_ALLOC.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: library_path.to_path_buf(),
                    symbol: SYMBOL_ALLOC,
                    message: e.to_string(),
                })?
        };
        let free: CordisFreeFn = unsafe {
            *lib_ref
                .get::<CordisFreeFn>(SYMBOL_FREE.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: library_path.to_path_buf(),
                    symbol: SYMBOL_FREE,
                    message: e.to_string(),
                })?
        };
        let entry: CordisPluginEntryFn = unsafe {
            *lib_ref
                .get::<CordisPluginEntryFn>(SYMBOL_ENTRY.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: library_path.to_path_buf(),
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

        let library = guard.lib.take();
        let preloaded_runtime = guard.preloaded_runtime.take();
        let staged_lease = Arc::clone(&guard.lease);
        Ok(Arc::new(LoadedCAbiLibrary {
            library,
            preloaded_runtime,
            staged_lease,
            unload_policy,
            alloc,
            free,
            entry,
            service_dispatch,
        }))
    }

    /// Validate a [`CAbiDefinition`] (verifying required symbols) and seal a
    /// [`PreparedPlugin`] ready for `root.spawn(...)`.
    pub fn prepare_plugin(
        &self,
        definition: CAbiDefinition,
    ) -> Result<PreparedPlugin, CAbiLoadError> {
        let plugin = self.plugin(definition.name.clone(), definition.inject.clone());
        let input = plugin.prepare(definition)?;
        Ok(PreparedPlugin::from_input(plugin, input))
    }

    /// Validate a [`CAbiDefinition`] and seal a [`PreparedChange`] ready for
    /// hot-reload `FiberHandle::update` / `era_swap`.
    pub fn prepare_change(
        &self,
        definition: CAbiDefinition,
    ) -> Result<PreparedChange, CAbiLoadError> {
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
        let library = match &config.preloaded_library {
            Some(existing) => Arc::clone(existing),
            None => Self::load_library_with_runtime(
                &config.library_path,
                config.stage_policy,
                config.unload_policy,
                config.preloaded_runtime.clone(),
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
                in_flight_calls: Arc::new(AtomicUsize::new(0)),
                in_flight_notify: Arc::new(tokio::sync::Notify::new()),
                live_instances,
            })
        })
    }
}
