//! Minimal `extern "C"` thin-waist native `.so` executor (`c_abi_v1`).
//!
//! Loads non-Rust native shared libraries (C, C++, Zig, Go c-shared, etc.)
//! implementing the 4-symbol thin-waist protocol (`cordis_alloc`,
//! `cordis_free`, `cordis_plugin_entry`, plus optional
//! `cordis_service_dispatch`) and bridges them into `cordis-core` as standard
//! Fibers using universal `CBOR`/`JSON` codec negotiation.

use std::any::Any;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_core::event::Routing;
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, ServiceName,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_plugin_abi::c_abi_v1::{
    CODEC_CBOR, CODEC_JSON, CODEC_RKYV, OP_CALL_SERVICE, OP_EMIT_EVENT, OP_LOG,
    OP_PROVIDE_SERVICE, STATUS_CODEC_UNSUPPORTED, STATUS_INTERNAL_ERROR, STATUS_INVALID_ARGUMENT,
    STATUS_OK, STATUS_UNAVAILABLE, SYMBOL_ALLOC, SYMBOL_ENTRY, SYMBOL_FREE,
    SYMBOL_SERVICE_DISPATCH,
};
use libloading::Library;
use parking_lot::Mutex as SyncMutex;
use thiserror::Error;

use crate::dual_lane::{
    CodecId, CodecRequest, CodecResponse, CodecServiceError, CodecSet, bind_codec_service,
    provide_codec_service,
};
use crate::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use crate::library_staging::{StagedLibrary, stage_dynamic_library};
use cordis_core::event::{DispatchError, OpaqueWirePayload, WireBytes};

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
    unsafe extern "C" fn(host_ctx: *mut c_void, cfg_ptr: *const u8, cfg_len: usize) -> i32;
/// Function signature for optional guest service dispatch `cordis_service_dispatch`.
pub type CordisServiceDispatchFn = unsafe extern "C" fn(
    svc_ptr: *const u8,
    svc_len: usize,
    codec: u8,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32;
/// Function signature for host callback `cordis_host_call`.
pub type CordisHostCallFn = unsafe extern "C" fn(
    host_ctx: *mut c_void,
    op: u32,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32;

/// C-compatible host context pointer passed as `host_ctx` to
/// `cordis_plugin_entry`.
///
/// C plugins cast `host_ctx` to `CordisHostContext*` and invoke
/// `ctx->host_call(host_ctx, op, req_ptr, req_len, &out_ptr, &out_len)`.
///
/// # Lifetime
/// `host_ctx` is strictly borrowed for the synchronous duration of
/// `cordis_plugin_entry` and becomes invalid as soon as `cordis_plugin_entry`
/// returns; guests must never store it for later use or invoke it from
/// background threads.
#[repr(C)]
pub struct CordisHostContext {
    /// Host callback entrypoint (`cordis_host_call`).
    pub host_call: CordisHostCallFn,
    /// Opaque host-owned state pointer.
    pub user_data: *mut c_void,
}

/// Unload policy for native C shared libraries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CAbiUnloadPolicy {
    /// Retain the OS mapping for process lifetime to avoid unsafe `dlclose`
    /// hazards.
    #[default]
    RetainMapping,
    /// Unload the `Library` handle when the last generation drops.
    UnloadOnDrop,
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
        status: i32,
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

/// Definition describing a native C ABI `.so` plugin to load into Cordis.
#[derive(Clone, Debug)]
pub struct CAbiDefinition {
    /// Logical plugin name.
    pub name: String,
    /// Path to the compiled C `.so` / `.dylib` / `.dll`.
    pub library_path: PathBuf,
    /// Optional serialized JSON config bytes passed to `cordis_plugin_entry`.
    pub config_bytes: Vec<u8>,
    /// Declared `cordis-core` Service injection dependencies.
    pub inject: InjectSpec,
    /// OS dynamic library unload policy.
    pub unload_policy: CAbiUnloadPolicy,
}

impl CAbiDefinition {
    /// Create a [`CAbiDefinition`] from a plugin name and shared library path.
    pub fn from_path(name: impl Into<String>, library_path: impl AsRef<Path>) -> Self {
        Self {
            name: name.into(),
            library_path: library_path.as_ref().to_path_buf(),
            config_bytes: Vec::new(),
            inject: InjectSpec::none(),
            unload_policy: CAbiUnloadPolicy::default(),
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

    /// Override the OS library unload policy.
    pub fn with_unload_policy(mut self, policy: CAbiUnloadPolicy) -> Self {
        self.unload_policy = policy;
        self
    }
}

struct LoadedCAbiLibrary {
    // Drop `_library` before `_staged` so `dlclose` completes before the
    // staged copy is removed under `UnloadOnDrop`.
    _library: Option<Library>,
    _staged: Option<StagedLibrary>,
    alloc: CordisAllocFn,
    free: CordisFreeFn,
    entry: CordisPluginEntryFn,
    service_dispatch: Option<CordisServiceDispatchFn>,
}

// SAFETY: Resolved C function pointers and `Library` stay valid while
// `LoadedCAbiLibrary` is held (or leaked under `RetainMapping`).
unsafe impl Send for LoadedCAbiLibrary {}
unsafe impl Sync for LoadedCAbiLibrary {}

/// Shared `c_abi_v1` codec tag conversion helper.
pub(crate) fn codec_id_to_c_tag(codec: CodecId) -> u8 {
    match codec {
        CodecId::Rkyv => CODEC_RKYV,
        CodecId::Cbor => CODEC_CBOR,
        CodecId::Json => CODEC_JSON,
        CodecId::Postcard => cordis_plugin_abi::c_abi_v1::CODEC_POSTCARD,
    }
}

/// Parse codec names from a `c_abi_v1` JSON registration descriptor.
pub(crate) fn parse_c_abi_codec_set(
    names: Option<&[serde_json::Value]>,
) -> Result<CodecSet, i32> {
    let Some(list) = names else {
        return Ok(CodecSet::polyglot_default());
    };
    if list.is_empty() {
        return Ok(CodecSet::polyglot_default());
    }
    let mut codecs = Vec::new();
    for item in list {
        if let Some(s) = item.as_str() {
            match s {
                "rkyv" => codecs.push(CodecId::Rkyv),
                "cbor" => codecs.push(CodecId::Cbor),
                "json" => codecs.push(CodecId::Json),
                "postcard" => codecs.push(CodecId::Postcard),
                _ => {}
            }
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
) -> Result<Vec<u8>, i32> {
    match codec {
        CodecId::Json => serde_json::to_vec(value).map_err(|_| STATUS_INVALID_ARGUMENT),
        CodecId::Cbor => {
            let mut out = Vec::new();
            ciborium::into_writer(value, &mut out).map_err(|_| STATUS_INVALID_ARGUMENT)?;
            Ok(out)
        }
        CodecId::Rkyv | CodecId::Postcard => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Map a [`PortableServiceError`] to the most specific `c_abi_v1` status code.
pub(crate) fn portable_service_error_to_status(err: &PortableServiceError) -> i32 {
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
        | PortableServiceError::CapabilityClaim(_) => STATUS_INVALID_ARGUMENT,
        PortableServiceError::Provider(_)
        | PortableServiceError::ProviderPanicked { .. }
        | _ => STATUS_INTERNAL_ERROR,
    }
}

/// Map a [`CodecServiceError`] to the most specific `c_abi_v1` status code.
pub(crate) fn codec_service_error_to_status(err: &CodecServiceError) -> i32 {
    match err {
        CodecServiceError::Negotiation(_) | CodecServiceError::ResponseCodecMismatch { .. } => {
            STATUS_CODEC_UNSUPPORTED
        }
        CodecServiceError::Service(inner) => portable_service_error_to_status(inner),
        CodecServiceError::MalformedEnvelope { .. } => STATUS_INTERNAL_ERROR,
    }
}

/// Decode response bytes in `codec` (`Cbor` or `Json`) into a JSON value for
/// uniform consumption by C and Core Wasm guests.
pub(crate) fn decode_codec_bytes_to_json(
    codec: CodecId,
    bytes: &[u8],
) -> Result<serde_json::Value, i32> {
    match codec {
        CodecId::Json => serde_json::from_slice(bytes).map_err(|_| STATUS_INTERNAL_ERROR),
        CodecId::Cbor => ciborium::from_reader(bytes).map_err(|_| STATUS_INTERNAL_ERROR),
        CodecId::Rkyv | CodecId::Postcard => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Shared host-side `c_abi_v1` operation dispatcher used by both native C
/// `.so` plugins and Core Wasm modules.
///
/// Async core dispatcher for `c_abi_v1` host ops (`OP_PROVIDE_SERVICE`,
/// `OP_CALL_SERVICE`, `OP_EMIT_EVENT`, `OP_LOG`), used directly by Core Wasm
/// `func_wrap_async` and via `Handle::block_on` on a `spawn_blocking` thread
/// for native C ABI plugins.
pub(crate) async fn dispatch_c_abi_host_op_async<F>(
    context: &ForeignContext,
    retained: &Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    op: u32,
    req_bytes: &[u8],
    register_service: F,
) -> Result<Vec<u8>, i32>
where
    F: FnOnce(&str, CodecSet) -> Result<(), i32>,
{
    match op {
        OP_PROVIDE_SERVICE => {
            let req: serde_json::Value =
                serde_json::from_slice(req_bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let service = req
                .get("service")
                .and_then(|v| v.as_str())
                .ok_or(STATUS_INVALID_ARGUMENT)?;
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
                serde_json::from_slice(req_bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let service = req
                .get("service")
                .and_then(|v| v.as_str())
                .ok_or(STATUS_INVALID_ARGUMENT)?;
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

            let contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                service,
                "1.0.0",
                [0u8; 32],
            )
            .map_err(|_| STATUS_INVALID_ARGUMENT)?;

            let svc_name = ServiceName::new(service.to_owned());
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
            serde_json::to_vec(&envelope).map_err(|_| STATUS_INTERNAL_ERROR)
        }
        OP_EMIT_EVENT => {
            let req: serde_json::Value =
                serde_json::from_slice(req_bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let event_name = req
                .get("event")
                .and_then(|v| v.as_str())
                .ok_or(STATUS_INVALID_ARGUMENT)?
                .to_owned();
            let payload_val = req
                .get("payload")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let payload_bytes =
                serde_json::to_vec(&payload_val).map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let scope = context.event_scope().map_err(|_| STATUS_UNAVAILABLE)?;
            let wire_payload = OpaqueWirePayload {
                codec: cordis_plugin_abi::c_abi_v1::CODEC_BIT_JSON,
                bytes: WireBytes::Shared(Arc::from(payload_bytes)),
                origin_tag: None,
            };
            context
                .emit_wire(event_name, Routing::Scoped(scope), wire_payload)
                .await
                .map_err(|err| match err {
                    crate::ForeignWireDispatchError::StaleGeneration => STATUS_UNAVAILABLE,
                    crate::ForeignWireDispatchError::Dispatch(
                        DispatchError::WireCodecUnsupported { .. },
                    ) => cordis_plugin_abi::c_abi_v1::STATUS_CODEC_UNSUPPORTED,
                    crate::ForeignWireDispatchError::Dispatch(_) => STATUS_INTERNAL_ERROR,
                })?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_LOG => {
            let msg = std::str::from_utf8(req_bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let _ = (msg, retained);
            Ok(Vec::new())
        }
        _ => Err(STATUS_INVALID_ARGUMENT),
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
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    cancelled: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
}

unsafe extern "C" fn native_c_abi_host_call(
    host_ctx: *mut c_void,
    op: u32,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    let host_ctx_typed = host_ctx as *const CordisHostContext;
    if host_ctx_typed.is_null() || !host_ctx_typed.is_aligned() {
        return STATUS_INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host_ctx` was constructed by `CAbiInstance::activate` and
        // remains alive for the duration of `cordis_plugin_entry`.
        let wrapper = unsafe { &*host_ctx_typed };
        let state_ptr = wrapper.user_data as *const NativeCAbiHostState;
        if state_ptr.is_null() || !state_ptr.is_aligned() {
            return STATUS_INVALID_ARGUMENT;
        }
        let state = unsafe { &*state_ptr };
        if state.cancelled.load(Ordering::Acquire) {
            return STATUS_UNAVAILABLE;
        }

        if out_ptr.is_null() != out_len.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        if !out_ptr.is_null() && (!out_ptr.is_aligned() || !out_len.is_aligned()) {
            return STATUS_INVALID_ARGUMENT;
        }
        let req_bytes: &[u8] = if req_len == 0 {
            &[]
        } else if req_ptr.is_null() || req_len > isize::MAX as usize {
            return STATUS_INVALID_ARGUMENT;
        } else {
            // SAFETY: Guest passed a valid buffer `(req_ptr, req_len)`.
            unsafe { std::slice::from_raw_parts(req_ptr, req_len) }
        };

        let ctx = state.context.clone();
        let lib = Arc::clone(&state.library);
        let retained = Arc::clone(&state.retained);
        // Hold any newly created `OP_PROVIDE_SERVICE` publication until the
        // reply buffer has been written back to the guest; if writing the reply
        // fails or activation is cancelled, dropping `pending_publication`
        // rolls back the service registration automatically.
        let mut pending_publication: Option<Box<dyn Any + Send + Sync>> = None;

        let resp_bytes = match state.runtime.block_on(dispatch_c_abi_host_op_async(
            &ctx,
            &retained,
            op,
            req_bytes,
            |service_name, codecs| {
                let Some(dispatch_fn) = lib.service_dispatch else {
                    return Err(STATUS_UNAVAILABLE);
                };
                let lib_for_svc = Arc::clone(&lib);
                let svc_name_owned = service_name.to_owned();
                let contract = PortableContract::new(
                    "cordis.portable",
                    "codec-v1",
                    service_name,
                    "1.0.0",
                    [0u8; 32],
                )
                .map_err(|_| STATUS_INVALID_ARGUMENT)?;
                let publication = provide_codec_service(
                    &ctx,
                    ServiceName::from(service_name.to_owned()),
                    contract,
                    codecs,
                    move |request: CodecRequest| {
                        let lib_inner = Arc::clone(&lib_for_svc);
                        let svc_name = svc_name_owned.clone();
                        Box::pin(async move {
                            let req_codec = request.codec;
                            let req_payload = request.payload;
                            let out = tokio::task::spawn_blocking(move || {
                                let tag = codec_id_to_c_tag(req_codec);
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
                                })?;

                                if status != STATUS_OK {
                                    return Err(PortableServiceFailure {
                                        code: "cordis/c-abi-error".into(),
                                        message: format!(
                                            "C service dispatch returned status {status}"
                                        ),
                                        receipt: None,
                                    });
                                }

                                if (resp_len > 0 && resp_ptr.is_null())
                                    || resp_len > isize::MAX as usize
                                {
                                    return Err(PortableServiceFailure {
                                        code: "cordis/c-abi-invalid-response".into(),
                                        message: format!(
                                            "C service dispatch returned invalid buffer (ptr={resp_ptr:p}, len={resp_len})"
                                        ),
                                        receipt: None,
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
                    drop(publication);
                    return Err(STATUS_UNAVAILABLE);
                }
                pending_publication = Some(Box::new(publication));
                Ok(())
            },
        )) {
            Ok(bytes) => bytes,
            Err(code) => return code,
        };

        let mut allocated_reply: Option<(*mut u8, usize)> = None;
        if !out_ptr.is_null() && !out_len.is_null() && !resp_bytes.is_empty() {
            let guest_buf = unsafe { (state.library.alloc)(resp_bytes.len()) };
            if guest_buf.is_null() {
                return STATUS_INTERNAL_ERROR;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(resp_bytes.as_ptr(), guest_buf, resp_bytes.len());
            }
            allocated_reply = Some((guest_buf, resp_bytes.len()));
        }

        if let Some(publication) = pending_publication.take() {
            let mut guard = retained.lock();
            if state.cancelled.load(Ordering::Acquire) {
                drop(guard);
                drop(publication);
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

    result.unwrap_or(STATUS_INTERNAL_ERROR)
}

/// Active Fiber generation instance backed by a native C `.so` library.
pub struct CAbiInstance {
    definition: CAbiDefinition,
    library: Arc<LoadedCAbiLibrary>,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    live_instances: Arc<AtomicUsize>,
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

        Box::pin(async move {
            context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );

            let cancelled = Arc::new(AtomicBool::new(false));
            struct CancelActivateGuard {
                cancelled: Arc<AtomicBool>,
                retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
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
                        drop(drained);
                    }
                }
            }
            let mut cancel_guard = CancelActivateGuard {
                cancelled: Arc::clone(&cancelled),
                retained: Arc::clone(&retained),
                armed: true,
            };

            let retained_for_err = Arc::clone(&retained);
            let runtime = tokio::runtime::Handle::current();
            let host_state = Box::new(NativeCAbiHostState {
                context,
                library: Arc::clone(&library),
                retained,
                cancelled: Arc::clone(&cancelled),
                runtime,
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
                    let drained = {
                        let mut guard = retained_for_err.lock();
                        cancelled.store(true, Ordering::Release);
                        std::mem::take(&mut *guard)
                    };
                    drop(drained);
                    cancel_guard.armed = false;
                    return Err(CAbiLoadError::Trapped {
                        name: plugin_name,
                        detail: "panic across C ABI entry".into(),
                    });
                }
            };

            if status != STATUS_OK {
                let drained = {
                    let mut guard = retained_for_err.lock();
                    cancelled.store(true, Ordering::Release);
                    std::mem::take(&mut *guard)
                };
                drop(drained);
                cancel_guard.armed = false;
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
            drop(drained);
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

    fn load_library(def: &CAbiDefinition) -> Result<Arc<LoadedCAbiLibrary>, CAbiLoadError> {
        let staged = stage_dynamic_library(&def.library_path).map_err(|e| {
            CAbiLoadError::LibraryOpen {
                path: def.library_path.clone(),
                message: e.to_string(),
            }
        })?;

        struct RetainOnErrorGuard {
            // Drop `lib` before `staged` so `dlclose` completes before the
            // staged copy is removed under `UnloadOnDrop`.
            lib: Option<Library>,
            staged: Option<StagedLibrary>,
            retain: bool,
        }
        impl Drop for RetainOnErrorGuard {
            fn drop(&mut self) {
                if self.retain {
                    if let Some(lib) = self.lib.take() {
                        std::mem::forget(lib);
                    }
                    if let Some(staged) = self.staged.as_mut() {
                        staged.retain_on_drop();
                    }
                }
            }
        }
        let lib = unsafe { Library::new(staged.path()) }.map_err(|e| {
            CAbiLoadError::LibraryOpen {
                path: def.library_path.clone(),
                message: e.to_string(),
            }
        })?;
        let mut lib_guard = RetainOnErrorGuard {
            lib: Some(lib),
            staged: Some(staged),
            retain: matches!(def.unload_policy, CAbiUnloadPolicy::RetainMapping),
        };
        let lib = lib_guard.lib.as_ref().expect("library present");

        let alloc: CordisAllocFn = unsafe {
            *lib.get::<CordisAllocFn>(SYMBOL_ALLOC.as_bytes()).map_err(|e| {
                CAbiLoadError::MissingSymbol {
                    path: def.library_path.clone(),
                    symbol: SYMBOL_ALLOC,
                    message: e.to_string(),
                }
            })?
        };
        let free: CordisFreeFn = unsafe {
            *lib.get::<CordisFreeFn>(SYMBOL_FREE.as_bytes()).map_err(|e| {
                CAbiLoadError::MissingSymbol {
                    path: def.library_path.clone(),
                    symbol: SYMBOL_FREE,
                    message: e.to_string(),
                }
            })?
        };
        let entry: CordisPluginEntryFn = unsafe {
            *lib.get::<CordisPluginEntryFn>(SYMBOL_ENTRY.as_bytes())
                .map_err(|e| CAbiLoadError::MissingSymbol {
                    path: def.library_path.clone(),
                    symbol: SYMBOL_ENTRY,
                    message: e.to_string(),
                })?
        };
        let service_dispatch: Option<CordisServiceDispatchFn> = unsafe {
            lib.get::<CordisServiceDispatchFn>(SYMBOL_SERVICE_DISPATCH.as_bytes())
                .ok()
                .map(|sym| *sym)
        };

        let lib = lib_guard.lib.take().expect("library present");
        let mut staged = lib_guard.staged.take().expect("staged library present");
        let (stored_lib, stored_staged) = match def.unload_policy {
            CAbiUnloadPolicy::RetainMapping => {
                std::mem::forget(lib);
                staged.retain_on_drop();
                (None, Some(staged))
            }
            CAbiUnloadPolicy::UnloadOnDrop => (Some(lib), Some(staged)),
        };

        Ok(Arc::new(LoadedCAbiLibrary {
            _library: stored_lib,
            _staged: stored_staged,
            alloc,
            free,
            entry,
            service_dispatch,
        }))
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
        let library = Self::load_library(&config)?;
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
                live_instances,
            })
        })
    }
}
