//! `stabby`-verified native Rust `cdylib` ABI (non-wasm targets).
//!
//! Uses RAII ownership wrappers ([`AbiOwnedPtr`], [`AbiAroundNext`],
//! [`AbiHostContext`]), unified [`AbiOutcome<T>`] / [`AbiFuture<T>`] return
//! protocols, `stabby::option::Option<u64>`, and [`AbiStr`] / [`AbiBytes`]
//! across all vtable entrypoints.

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

pub use stabby;
use stabby::option::Option as StabbyOption;
use stabby::vec::Vec as StabbyVec;

pub use crate::bytes::{ABI_BYTES_ALIGN, AbiBytes, AbiBytesVtable, AbiStr, ArchivedView};
pub use crate::future::{
    AbiFuture, FfiWaker, FfiWakerVtable, drop_panic_payload, normalize_and_drop_panic,
};
pub use crate::v1::{
    ABI_MAJOR, ABI_MINOR, AbiError, AbiOutcome, AbiPoll, AbiStatusCode, BoundaryLimits, CodecMask,
    ContractFingerprint, HostCapabilityContract, WireCodec,
};

/// Current `stabby` plugin ABI version (v3: single 16B RC slab `AbiBytes`,
/// unified `AbiOutcome<T>`/`AbiFuture<T>`, RAII `AbiOwnedPtr` vtable).
pub const ABI_VERSION: u32 = 3;

/// Plugin descriptor flag indicating the plugin was built against a shared
/// `std` runtime and passed the zero-TLS-destructor audit, allowing
/// `StabbyExecutor` to safely `dlclose` (`UnloadOnDrop`) after teardown.
pub const ABI_FLAG_SAFE_UNLOAD: u32 = 1 << 0;

/// Canonical exported symbol name checked via `StabbyLibrary::get_canaried`.
pub const ENTRY_SYMBOL: &[u8] = b"cordis_stabby_plugin_entry_v1";

/// RAII wrapper for a type-erased pointer transferred across the `stabby` FFI
/// boundary.
///
/// Automatically invokes `drop_fn(ptr)` inside `catch_unwind` on drop unless
/// explicitly consumed via [`Self::into_raw`], eliminating manual "ownership on
/// error" conventions.
#[stabby::stabby]
#[repr(C)]
pub struct AbiOwnedPtr {
    ptr: *mut c_void,
    drop_fn: Option<extern "C" fn(*mut c_void)>,
}

// SAFETY: `AbiOwnedPtr::new` requires `T: Send + 'static`.
unsafe impl Send for AbiOwnedPtr {}

impl AbiOwnedPtr {
    /// Returns a null [`AbiOwnedPtr`] with no destructor.
    #[must_use]
    pub const fn null() -> Self {
        Self {
            ptr: core::ptr::null_mut(),
            drop_fn: None,
        }
    }

    /// Boxes `value` into an RAII [`AbiOwnedPtr`].
    #[must_use]
    pub fn new<T: Send + 'static>(value: T) -> Self {
        extern "C" fn drop_boxed<T>(ptr: *mut c_void) {
            if ptr.is_null() {
                return;
            }
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: `ptr` was allocated by `Box::into_raw(Box::new(value))`.
                unsafe { drop(Box::from_raw(ptr as *mut T)) };
            })) {
                drop_panic_payload(payload);
            }
        }
        Self {
            ptr: Box::into_raw(Box::new(value)) as *mut c_void,
            drop_fn: Some(drop_boxed::<T>),
        }
    }

    /// Constructs an [`AbiOwnedPtr`] from raw parts.
    ///
    /// # Safety
    /// If `ptr` is non-null and `drop_fn` is `Some(f)`, calling `f(ptr)` must
    /// safely release `ptr` exactly once.
    #[must_use]
    pub const unsafe fn from_raw(
        ptr: *mut c_void,
        drop_fn: Option<extern "C" fn(*mut c_void)>,
    ) -> Self {
        Self { ptr, drop_fn }
    }

    /// Returns the raw pointer without transferring ownership.
    #[must_use]
    pub const fn as_ptr(&self) -> *mut c_void {
        self.ptr
    }

    /// Returns `true` if the inner pointer is null.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    /// Consumes `self` without running `drop_fn`, returning `(ptr, drop_fn)`.
    #[must_use]
    pub fn into_raw(mut self) -> (*mut c_void, Option<extern "C" fn(*mut c_void)>) {
        let ptr = core::mem::replace(&mut self.ptr, core::ptr::null_mut());
        let drop_fn = self.drop_fn.take();
        (ptr, drop_fn)
    }
}

impl Default for AbiOwnedPtr {
    fn default() -> Self {
        Self::null()
    }
}

impl Drop for AbiOwnedPtr {
    fn drop(&mut self) {
        let ptr = core::mem::replace(&mut self.ptr, core::ptr::null_mut());
        let drop_fn = self.drop_fn.take();
        if let Some(f) = drop_fn
            && !ptr.is_null()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| f(ptr)))
        {
            drop_panic_payload(payload);
        }
    }
}

/// Codec-tagged payload envelope passed across portable service, event, and
/// stream FFI calls.
#[stabby::stabby]
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiEnvelope {
    /// Wire codec used to encode `payload`.
    pub codec: WireCodec,
    /// Immutable 16-byte aligned payload bytes.
    pub payload: AbiBytes,
}

impl AbiEnvelope {
    /// Constructs a new [`AbiEnvelope`].
    #[must_use]
    pub const fn new(codec: WireCodec, payload: AbiBytes) -> Self {
        Self { codec, payload }
    }

    /// Ensures the payload buffer is host-owned (anti-`dlclose` UAF).
    #[must_use]
    pub fn ensure_host_owned(&self) -> Self {
        Self {
            codec: self.codec,
            payload: self.payload.ensure_host_owned(),
        }
    }
}

/// Continuation handle passed to `Around` event middleware callbacks.
///
/// Dropping `AbiAroundNext` without invoking it safely releases its host state
/// through [`AbiOwnedPtr`].
#[stabby::stabby]
#[repr(C)]
pub struct AbiAroundNext {
    ctx: AbiOwnedPtr,
    invoke_fn: Option<extern "C" fn(AbiOwnedPtr, WireCodec, AbiBytes) -> AbiFuture<AbiEnvelope>>,
}

impl AbiAroundNext {
    /// Returns an empty continuation (for non-`Around` event roles).
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            ctx: AbiOwnedPtr::null(),
            invoke_fn: None,
        }
    }

    /// Creates a live [`AbiAroundNext`] continuation.
    #[must_use]
    pub const fn new(
        ctx: AbiOwnedPtr,
        invoke_fn: extern "C" fn(AbiOwnedPtr, WireCodec, AbiBytes) -> AbiFuture<AbiEnvelope>,
    ) -> Self {
        Self {
            ctx,
            invoke_fn: Some(invoke_fn),
        }
    }

    /// Returns `true` if this continuation can be invoked.
    #[must_use]
    pub const fn is_present(&self) -> bool {
        self.invoke_fn.is_some()
    }

    /// Consumes and invokes the downstream middleware chain.
    #[must_use]
    pub fn call(mut self, codec: WireCodec, payload: AbiBytes) -> AbiFuture<AbiEnvelope> {
        let ctx = core::mem::take(&mut self.ctx);
        match self.invoke_fn.take() {
            Some(f) => f(ctx, codec, payload),
            None => AbiFuture::err(AbiError::invalid_arg("AbiAroundNext is empty")),
        }
    }
}

impl Default for AbiAroundNext {
    fn default() -> Self {
        Self::empty()
    }
}

/// Structural type report verified before leasing a zero-serialization
/// `NativeAbi` service endpoint across a `cdylib` boundary.
#[stabby::stabby]
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiTypeReport {
    /// Canonical type or service contract name.
    pub type_name: AbiStr,
    /// Deterministic structural schema fingerprint.
    pub fingerprint: ContractFingerprint,
    /// `size_of::<T>()` of the native endpoint struct.
    pub size: usize,
    /// `align_of::<T>()` of the native endpoint struct.
    pub align: usize,
}

/// RAII lease guarding a zero-serialization `NativeAbi` service endpoint.
#[stabby::stabby]
#[repr(C)]
pub struct AbiNativeServiceLease {
    endpoint_ptr: *mut c_void,
    lease: AbiOwnedPtr,
}

// SAFETY: Native service endpoints leased across the ABI must be `Send + Sync`.
unsafe impl Send for AbiNativeServiceLease {}
unsafe impl Sync for AbiNativeServiceLease {}

impl AbiNativeServiceLease {
    /// Constructs a new [`AbiNativeServiceLease`].
    ///
    /// # Safety
    /// `endpoint_ptr` must remain valid for as long as `lease` is alive.
    #[must_use]
    pub const unsafe fn new(endpoint_ptr: *mut c_void, lease: AbiOwnedPtr) -> Self {
        Self {
            endpoint_ptr,
            lease,
        }
    }

    /// Returns the leased endpoint pointer.
    #[must_use]
    pub const fn endpoint_ptr(&self) -> *const c_void {
        self.endpoint_ptr as *const c_void
    }

    /// Returns `true` if the lease is empty/null.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        self.endpoint_ptr.is_null()
    }
}

/// Single `(service_name, realm_handle)` override for `with_service_realms`.
#[stabby::stabby]
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiRealmMapping {
    /// Target service name.
    pub service_name: AbiStr,
    /// Host `ServiceRealm` handle.
    pub realm_handle: u64,
}

/// Pair of host-managed stream handles returned by `stream_open`.
#[stabby::stabby]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbiStreamPair {
    /// Sender handle.
    pub tx_handle: u64,
    /// Receiver handle.
    pub rx_handle: u64,
}

/// Static plugin descriptor exported by a `stabby` `cdylib` plugin.
///
/// Uses [`AbiStr`] and `stabby::vec::Vec<AbiStr>` uniformly (zero `StabbyString`).
#[stabby::stabby]
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiPluginDescriptor {
    /// Canonical plugin identifier/name.
    pub name: AbiStr,
    /// Plugin SemVer version string.
    pub version: AbiStr,
    /// Required/injected service dependency names.
    pub inject: StabbyVec<AbiStr>,
    /// JSON-serialized `PermissionEntitlements` manifest (or empty string).
    pub permissions: AbiStr,
    /// Relative locales directory path (or empty string).
    pub locales: AbiStr,
    /// Bitmask of `ABI_FLAG_*` plugin capabilities/guarantees.
    pub flags: u32,
}

/// Dispatch function for a `Portable` service lane registered via `provide_service`.
pub type PortableDispatchFn = extern "C" fn(
    state: *mut c_void,
    method: AbiStr,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope>;

/// Event callback function for `Observer`, `Responder`, `Mapper`, and `Around`
/// listeners.
pub type EventCallbackFn = extern "C" fn(
    state: *mut c_void,
    codec: WireCodec,
    payload: AbiBytes,
    next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>>;

/// Prefix-matched wire observer callback function.
pub type WirePrefixCallbackFn = extern "C" fn(
    state: *mut c_void,
    event_name: AbiStr,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<StabbyOption<AbiEnvelope>>;

/// Host-provided vtable passed to a `stabby` `cdylib` plugin via [`AbiHostContext`].
///
/// All fallible entrypoints return [`AbiOutcome<T>`] or [`AbiFuture<T>`], and
/// all guest-owned state pointers are passed via RAII [`AbiOwnedPtr`].
#[stabby::stabby]
#[repr(C)]
pub struct AbiHostVtable {
    /// Registers a synchronous cleanup hook on the active `Fiber` generation.
    pub register_effect: extern "C" fn(
        host_data: *mut c_void,
        cleanup: extern "C" fn(*mut c_void),
        state: AbiOwnedPtr,
    ) -> AbiOutcome<()>,

    /// Registers an asynchronous cleanup hook awaited during `Fiber` disposal.
    pub register_async_effect: extern "C" fn(
        host_data: *mut c_void,
        cleanup: extern "C" fn(*mut c_void) -> AbiFuture<()>,
        state: AbiOwnedPtr,
    ) -> AbiOutcome<()>,

    /// Submits an [`AbiFuture<()>`] to the host runtime under the active generation.
    pub spawn_task: extern "C" fn(host_data: *mut c_void, future: AbiFuture<()>) -> AbiOutcome<()>,

    /// Atomically publishes a service carrying an optional `NativeAbi` lane
    /// and/or an optional `Portable` lane, returning the host publication ID.
    pub provide_service: extern "C" fn(
        host_data: *mut c_void,
        name: AbiStr,
        contract_fingerprint: ContractFingerprint,
        native_type_report: StabbyOption<AbiTypeReport>,
        native_state: AbiOwnedPtr,
        portable_codec_mask: CodecMask,
        portable_state: AbiOwnedPtr,
        portable_dispatch: Option<PortableDispatchFn>,
    ) -> AbiOutcome<u64>,

    /// Idempotently withdraws a service previously published via `provide_service`.
    pub unpublish_service: extern "C" fn(host_data: *mut c_void, pub_id: u64) -> AbiOutcome<()>,

    /// Resolves a zero-serialization `NativeAbi` endpoint lease.
    pub lookup_native_service: extern "C" fn(
        host_data: *mut c_void,
        name: AbiStr,
        abi_report: AbiTypeReport,
    ) -> AbiOutcome<AbiNativeServiceLease>,

    /// Returns the O(1) supported [`CodecMask`] of a published `Portable` service.
    pub portable_service_codec_mask: extern "C" fn(host_data: *mut c_void, name: AbiStr) -> CodecMask,

    /// Calls a portable service using the negotiated codec.
    pub call_portable_service: extern "C" fn(
        host_data: *mut c_void,
        name: AbiStr,
        contract_fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: AbiStr,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope>,

    /// Registers an event listener (`role`: `c_abi_v1::ROLE_*`; `flags`: `c_abi_v1::LISTENER_FLAG_*`).
    pub register_event_listener: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        role: u8,
        flags: u8,
        codec_mask: CodecMask,
        state: AbiOwnedPtr,
        callback: EventCallbackFn,
    ) -> AbiOutcome<u64>,

    /// Unregisters an event listener previously registered by this plugin.
    pub unregister_event: extern "C" fn(host_data: *mut c_void, registration_id: u64) -> AbiOutcome<()>,

    /// Queries the event bucket's currently supported [`CodecMask`].
    pub event_codec_mask: extern "C" fn(host_data: *mut c_void, event_name: AbiStr) -> CodecMask,

    /// Registers a prefix-matched wire observer listener.
    pub on_wire_prefix: extern "C" fn(
        host_data: *mut c_void,
        prefix: AbiStr,
        flags: u8,
        codec_mask: CodecMask,
        state: AbiOwnedPtr,
        callback: WirePrefixCallbackFn,
    ) -> AbiOutcome<u64>,

    /// Emits a fire-and-forget codec-tagged event.
    pub emit_event: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<()>,

    /// Queries responder listeners for a codec-tagged event.
    pub query_event: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>>,

    /// Runs a waterfall pipeline (`Mapper` + `Around` listeners) for an event.
    pub waterfall_event: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<AbiEnvelope>,

    /// Allocates a new isolated `ServiceRealm` handle on the host runtime.
    pub new_service_realm: extern "C" fn(host_data: *mut c_void) -> AbiOutcome<u64>,

    /// Derives a child [`AbiHostContext`] with an isolated `ServiceRealm` for `name`.
    pub with_isolated_service:
        extern "C" fn(host_data: *mut c_void, name: AbiStr) -> AbiOutcome<*mut c_void>,

    /// Derives a child [`AbiHostContext`] bound to explicit `(service_name, realm_handle)` overrides.
    pub with_service_realms: extern "C" fn(
        host_data: *mut c_void,
        mappings: StabbyVec<AbiRealmMapping>,
    ) -> AbiOutcome<*mut c_void>,

    /// Returns a host handle representing this context's current `Scope`.
    pub scope: extern "C" fn(host_data: *mut c_void) -> AbiOutcome<u64>,

    /// Derives a child [`AbiHostContext`] with a fresh descendant `Scope`.
    pub with_child_scope: extern "C" fn(host_data: *mut c_void) -> AbiOutcome<*mut c_void>,

    /// Releases a host handle (`HANDLE_KIND_SERVICE_REALM` or `HANDLE_KIND_SCOPE`).
    pub drop_handle: extern "C" fn(host_data: *mut c_void, handle_kind: u8, handle_id: u64),

    /// Routes a structured log record (`level`: `0=ERROR, 1=WARN, 2=INFO, 3=DEBUG, 4=TRACE`).
    pub log: extern "C" fn(host_data: *mut c_void, level: u8, target: AbiStr, message: AbiStr),

    /// Clones the host context handle for async tasks.
    pub clone_host: extern "C" fn(host_data: *mut c_void) -> *mut c_void,

    /// Drops a cloned host context handle.
    pub drop_host: extern "C" fn(host_data: *mut c_void),

    /// Returns the active caller plugin ID if inside a caller-attributed call.
    pub caller_plugin_id: extern "C" fn(host_data: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>>,

    /// Returns `true` if the active caller holds `permission_id` (fail-closed).
    pub caller_has_permission:
        extern "C" fn(host_data: *mut c_void, permission_id: AbiStr) -> bool,

    /// Returns the plugin's scoped container directory path (`kind`: 0=Data, 1=Cache, 2=Tmp).
    pub container_dir: extern "C" fn(host_data: *mut c_void, kind: u8) -> AbiOutcome<AbiStr>,

    /// Opens a generation-bound, credit-flow-controlled stream pair.
    pub stream_open:
        extern "C" fn(host_data: *mut c_void, initial_credit: u32) -> AbiOutcome<AbiStreamPair>,

    /// Sends a codec-tagged frame on a host-managed stream sender handle.
    pub stream_send: extern "C" fn(
        host_data: *mut c_void,
        tx_handle: u64,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<()>,

    /// Receives the next codec-tagged frame from a stream receiver handle (`None` = EOF).
    pub stream_recv:
        extern "C" fn(host_data: *mut c_void, rx_handle: u64) -> AbiFuture<StabbyOption<AbiEnvelope>>,

    /// Grants additional producer credit to a stream receiver handle.
    pub stream_grant:
        extern "C" fn(host_data: *mut c_void, rx_handle: u64, credit: u32) -> AbiOutcome<()>,

    /// Closes a stream sender or receiver handle.
    pub stream_close: extern "C" fn(host_data: *mut c_void, handle: u64) -> AbiOutcome<()>,
}

/// RAII host context handle passed across the `stabby` boundary.
#[stabby::stabby]
#[repr(C)]
pub struct AbiHostContext {
    /// Opaque pointer to host-owned generation bridge state.
    host_data: *mut c_void,
    /// Pointer to static host vtable.
    vtable: *const AbiHostVtable,
}

// SAFETY: Host bridge state behind `host_data` is `Arc`-backed and thread-safe.
unsafe impl Send for AbiHostContext {}
unsafe impl Sync for AbiHostContext {}

impl AbiHostContext {
    /// Inert null host context handle (all operations fail closed).
    pub const NULL: Self = Self {
        host_data: core::ptr::null_mut(),
        vtable: core::ptr::null(),
    };

    /// Constructs a host context from verified raw bridge pointers.
    ///
    /// # Safety
    /// - If non-null, `vtable` must point to a valid `'static` [`AbiHostVtable`].
    /// - `host_data` must be a valid opaque pointer accepted by every function in `vtable`,
    ///   with ownership transferred to this [`AbiHostContext`] (released via `vtable.drop_host`).
    #[must_use]
    pub const unsafe fn from_raw_parts(
        host_data: *mut c_void,
        vtable: *const AbiHostVtable,
    ) -> Self {
        Self { host_data, vtable }
    }

    /// Returns the opaque host bridge pointer (read-only).
    #[must_use]
    pub const fn host_data(&self) -> *mut c_void {
        self.host_data
    }

    /// Returns the raw vtable pointer (read-only).
    #[must_use]
    pub const fn vtable(&self) -> *const AbiHostVtable {
        self.vtable
    }

    /// Returns a reference to the host vtable if this context is non-null.
    #[must_use]
    pub fn vtable_ref(&self) -> Option<&'static AbiHostVtable> {
        if self.is_null() {
            None
        } else {
            // SAFETY: Non-null `AbiHostContext` can only be constructed via
            // `unsafe fn from_raw_parts` with a valid `'static` `AbiHostVtable`.
            Some(unsafe { &*self.vtable })
        }
    }

    /// Returns `true` if either `host_data` or `vtable` is null.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        self.host_data.is_null() || self.vtable.is_null()
    }

    /// Derives a child [`AbiHostContext`] with an isolated `ServiceRealm` for `name`.
    #[must_use]
    pub fn with_isolated_service(&self, name: AbiStr) -> AbiOutcome<Self> {
        if self.is_null() {
            return AbiOutcome::Err(AbiError::invalid_arg("null AbiHostContext"));
        }
        // SAFETY: Non-null `vtable` points to a valid `'static` `AbiHostVtable`.
        let vtable = unsafe { &*self.vtable };
        (vtable.with_isolated_service)(self.host_data, name).map(|host_data| Self {
            host_data,
            vtable: self.vtable,
        })
    }

    /// Derives a child [`AbiHostContext`] bound to explicit `(service_name, realm_handle)` overrides.
    #[must_use]
    pub fn with_service_realms(&self, mappings: StabbyVec<AbiRealmMapping>) -> AbiOutcome<Self> {
        if self.is_null() {
            return AbiOutcome::Err(AbiError::invalid_arg("null AbiHostContext"));
        }
        // SAFETY: Non-null `vtable` points to a valid `'static` `AbiHostVtable`.
        let vtable = unsafe { &*self.vtable };
        (vtable.with_service_realms)(self.host_data, mappings).map(|host_data| Self {
            host_data,
            vtable: self.vtable,
        })
    }

    /// Derives a child [`AbiHostContext`] with a fresh descendant `Scope`.
    #[must_use]
    pub fn with_child_scope(&self) -> AbiOutcome<Self> {
        if self.is_null() {
            return AbiOutcome::Err(AbiError::invalid_arg("null AbiHostContext"));
        }
        // SAFETY: Non-null `vtable` points to a valid `'static` `AbiHostVtable`.
        let vtable = unsafe { &*self.vtable };
        (vtable.with_child_scope)(self.host_data).map(|host_data| Self {
            host_data,
            vtable: self.vtable,
        })
    }
}

impl Clone for AbiHostContext {
    fn clone(&self) -> Self {
        if self.is_null() {
            return Self::NULL;
        }
        // SAFETY: Non-null `vtable` points to a valid `'static` `AbiHostVtable`.
        let vtable = unsafe { &*self.vtable };
        let cloned = (vtable.clone_host)(self.host_data);
        Self {
            host_data: cloned,
            vtable: self.vtable,
        }
    }
}

impl Drop for AbiHostContext {
    fn drop(&mut self) {
        let host_data = core::mem::replace(&mut self.host_data, core::ptr::null_mut());
        let vtable_ptr = core::mem::replace(&mut self.vtable, core::ptr::null());
        if !host_data.is_null() && !vtable_ptr.is_null() {
            // SAFETY: Non-null `vtable_ptr` points to a valid `'static` `AbiHostVtable`.
            let vtable = unsafe { &*vtable_ptr };
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| (vtable.drop_host)(host_data))) {
                drop_panic_payload(payload);
            }
        }
    }
}

/// `stabby`-verified plugin entrypoint table returned by `cordis_stabby_plugin_entry_v1`.
#[stabby::stabby]
#[repr(C)]
pub struct StabbyPluginEntry {
    /// ABI version implemented by this plugin (`ABI_VERSION = 3`).
    pub abi_version: u32,
    /// Returns the plugin's static descriptor.
    pub descriptor: extern "C" fn() -> AbiPluginDescriptor,
    /// Activates the plugin asynchronously on the host context.
    pub apply: extern "C" fn(host: AbiHostContext, config_json: AbiBytes) -> AbiFuture<()>,
}
