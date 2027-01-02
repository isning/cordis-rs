//! `stabby`-verified native Rust `cdylib` ABI v4 (non-wasm targets).
//!
//! Uses RAII ownership wrappers ([`AbiOwnedPtr`], [`AbiAroundNext`],
//! [`AbiHostContext`]), unified [`AbiOutcome<T>`] / [`AbiFuture<T>`] return
//! protocols, explicit `stabby::option::Option<T>` (zero empty-string or zero
//! sentinels), closed lane specs ([`AbiProvideServiceRequest`]), and
//! [`AbiStr`] / [`AbiBytes`] across all vtable entrypoints.

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

pub use stabby;
use stabby::option::Option as StabbyOption;
use stabby::vec::Vec as StabbyVec;

pub use crate::bytes::{ABI_BYTES_ALIGN, AbiBytes, AbiBytesVtable, AbiStr, ArchivedView};
pub use crate::ffi_util::{drop_panic_payload, normalize_and_drop_panic};
pub use crate::future::{AbiFuture, FfiWaker, FfiWakerVtable};
pub use crate::v1::{
    AbiContainerDirKind, AbiError, AbiHandleKind, AbiOutcome, AbiPoll, AbiStatusCode,
    BoundaryLimits, CodecMask, ContractFingerprint, LogLevel, MAX_STREAM_CREDIT, WireCodec,
};

/// Current `stabby` plugin ABI version (`v4`: explicit `ENTRY_REPORT_SYMBOL` +
/// `ENTRY_SYMBOL`, closed `AbiProvideServiceRequest`, `StabbyOption<AbiStr>`
/// descriptor fields, typed `AbiHandleKind`/`AbiContainerDirKind`/`LogLevel`,
/// `target_scope: StabbyOption<u64>`, stream transfer, and portable catalog
/// observation).
pub const ABI_VERSION: u32 = 4;

/// Canonical string form of [`ABI_VERSION`].
pub const STABBY_ABI_VERSION_STR: &str = "4";

/// Plugin descriptor flag indicating the plugin was built against a shared
/// `std` runtime and passed the zero-TLS-destructor audit, allowing
/// `StabbyExecutor` to safely `dlclose` (`UnloadOnDrop`) after teardown.
pub const ABI_FLAG_SAFE_UNLOAD: u32 = 1 << 0;

/// Version-neutral exported entrypoint symbol name checked after
/// [`ENTRY_REPORT_SYMBOL`] layout validation.
pub const ENTRY_SYMBOL: &[u8] = b"cordis_stabby_plugin_entry";

/// Version-neutral exported `stabby::abi::report::TypeReport` symbol name
/// validated via [`is_type_report_compatible`] **before** calling
/// [`ENTRY_SYMBOL`].
pub const ENTRY_REPORT_SYMBOL: &[u8] = b"cordis_stabby_plugin_entry_type_report";

/// Exported [`ENTRY_SYMBOL`] function signature.
pub type PluginEntryFn = extern "C" fn(u32) -> AbiOutcome<StabbyPluginEntry>;

/// Exported [`ENTRY_REPORT_SYMBOL`] function signature returning the guest's
/// compile-time [`stabby::abi::report::TypeReport`] for [`PluginEntryFn`].
pub type PluginEntryReportFn = extern "C" fn() -> &'static stabby::abi::report::TypeReport;

/// Verifies full structural ABI layout compatibility between the host's
/// expected [`stabby::abi::report::TypeReport`] and a guest's exported report.
///
/// Combines recursive `TypeReport::is_compatible` traversal with full-field
/// `stabby::abi::report::gen_id` equality so trailing-field mismatches cannot
/// slip past `Iterator::zip` truncation.
#[must_use]
pub fn is_type_report_compatible(
    expected: &stabby::abi::report::TypeReport,
    found: &stabby::abi::report::TypeReport,
) -> bool {
    expected.is_compatible(found)
        && found.is_compatible(expected)
        && stabby::abi::report::gen_id(expected) == stabby::abi::report::gen_id(found)
}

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
    /// Deterministic non-zero structural schema fingerprint.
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

/// Closed optional `NativeAbi` lane descriptor bundled inside
/// [`AbiProvideServiceRequest`].
#[stabby::stabby]
#[repr(C)]
pub struct AbiNativeServiceLane {
    /// Structural layout and fingerprint report verified on lookup.
    pub type_report: AbiTypeReport,
    /// Non-null RAII-owned native endpoint pointer.
    pub state: AbiOwnedPtr,
}

/// Dispatch function for a `Portable` service lane registered via
/// [`AbiHostVtable::provide_service`].
pub type PortableDispatchFn = extern "C" fn(
    state: *mut c_void,
    method: AbiStr,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope>;

/// Closed optional `Portable` lane descriptor bundled inside
/// [`AbiProvideServiceRequest`].
#[stabby::stabby]
#[repr(C)]
pub struct AbiPortableServiceLane {
    /// Optional non-zero structural schema fingerprint (`None` for dynamic services).
    pub contract_fingerprint: StabbyOption<ContractFingerprint>,
    /// Supported portable wire codecs (must be non-empty).
    pub codec_mask: CodecMask,
    /// Non-null RAII-owned portable dispatch state.
    pub state: AbiOwnedPtr,
    /// Non-null portable dispatch function pointer.
    pub dispatch: PortableDispatchFn,
}

/// Closed multi-lane service publication request passed to
/// [`AbiHostVtable::provide_service`], structurally preventing half-populated
/// lane argument combinations.
#[stabby::stabby]
#[repr(C)]
pub struct AbiProvideServiceRequest {
    /// Canonical service contract name.
    pub name: AbiStr,
    /// Optional zero-serialization `NativeAbi` lane.
    pub native_lane: StabbyOption<AbiNativeServiceLane>,
    /// Optional codec-negotiated `Portable` lane.
    pub portable_lane: StabbyOption<AbiPortableServiceLane>,
}

/// Visible portable service entry returned by
/// [`AbiHostVtable::list_portable_services`] and delivered to
/// [`PortableServiceObserverFn`].
#[stabby::stabby]
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiPortableServiceEntry {
    /// Canonical service contract name.
    pub name: AbiStr,
    /// Supported wire codecs advertised by the currently visible publication.
    pub codec_mask: CodecMask,
    /// Optional non-zero schema fingerprint advertised by the provider.
    pub contract_fingerprint: StabbyOption<ContractFingerprint>,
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
/// Uses explicit `StabbyOption<AbiStr>` for optional `permissions` and
/// `locales` so `Some("")` is rejected deterministically during validation
/// rather than conflated with "unset".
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
    /// Optional JSON-serialized `PermissionEntitlements` / declared permissions array.
    pub permissions: StabbyOption<AbiStr>,
    /// Optional relative locales directory path.
    pub locales: StabbyOption<AbiStr>,
    /// Bitmask of `ABI_FLAG_*` plugin capabilities/guarantees.
    pub flags: u32,
}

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

/// Callback function invoked when a portable service's visibility or advertised
/// descriptor changes in the observer context's effective `ServiceRealm`.
///
/// `entry` is `Some` when the portable service becomes visible or updates in
/// place, and `None` when withdrawn or hidden.
pub type PortableServiceObserverFn = extern "C" fn(
    state: *mut c_void,
    service_name: AbiStr,
    entry: StabbyOption<AbiPortableServiceEntry>,
) -> AbiFuture<()>;

/// Host-provided vtable passed to a `stabby` `cdylib` plugin via [`AbiHostContext`].
///
/// All fallible entrypoints return [`AbiOutcome<T>`] or [`AbiFuture<T>`], and
/// all guest-owned state pointers are passed via RAII [`AbiOwnedPtr`].
#[stabby::stabby]
#[repr(C)]
pub struct AbiHostVtable {
    /// Returns the host Fiber generation identifier backing this context (`0` if invalid).
    pub generation: extern "C" fn(host_data: *mut c_void) -> u64,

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
    pub provide_service:
        extern "C" fn(host_data: *mut c_void, request: AbiProvideServiceRequest) -> AbiOutcome<u64>,

    /// Idempotently withdraws a service previously published via `provide_service`.
    pub unpublish_service: extern "C" fn(host_data: *mut c_void, pub_id: u64) -> AbiOutcome<()>,

    /// Resolves a zero-serialization `NativeAbi` endpoint lease.
    pub lookup_native_service: extern "C" fn(
        host_data: *mut c_void,
        name: AbiStr,
        abi_report: AbiTypeReport,
    ) -> AbiOutcome<AbiNativeServiceLease>,

    /// Returns the O(1) supported [`CodecMask`] of a published `Portable` service.
    pub portable_service_codec_mask:
        extern "C" fn(host_data: *mut c_void, name: AbiStr) -> AbiOutcome<CodecMask>,

    /// Calls a portable service using the negotiated codec.
    pub call_portable_service: extern "C" fn(
        host_data: *mut c_void,
        name: AbiStr,
        contract_fingerprint: StabbyOption<ContractFingerprint>,
        codec: WireCodec,
        method: AbiStr,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope>,

    /// Lists currently visible portable services in the caller's effective
    /// `ServiceRealm` permitted by `service:call:<name>`.
    pub list_portable_services:
        extern "C" fn(host_data: *mut c_void) -> AbiOutcome<StabbyVec<AbiPortableServiceEntry>>,

    /// Subscribes to portable service visibility changes in the caller's
    /// effective `ServiceRealm`, returning an observer registration ID.
    pub observe_portable_services: extern "C" fn(
        host_data: *mut c_void,
        state: AbiOwnedPtr,
        callback: PortableServiceObserverFn,
    ) -> AbiOutcome<u64>,

    /// Unregisters a portable service observer owned by this Fiber generation.
    pub unregister_portable_observer:
        extern "C" fn(host_data: *mut c_void, observer_id: u64) -> AbiOutcome<()>,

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

    /// Unregisters an event listener previously registered by this Fiber generation.
    pub unregister_event:
        extern "C" fn(host_data: *mut c_void, registration_id: u64) -> AbiOutcome<()>,

    /// Queries the event bucket's currently supported [`CodecMask`] for
    /// `target_scope` (`None` = `Routing::Unscoped`, `Some(handle)` = `Routing::Scoped`),
    /// returning [`CodecMask::EMPTY`] fail-closed if the generation or scope is invalid.
    pub event_codec_mask: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        target_scope: StabbyOption<u64>,
    ) -> CodecMask,

    /// Registers a prefix-matched wire observer listener.
    pub on_wire_prefix: extern "C" fn(
        host_data: *mut c_void,
        prefix: AbiStr,
        flags: u8,
        codec_mask: CodecMask,
        state: AbiOwnedPtr,
        callback: WirePrefixCallbackFn,
    ) -> AbiOutcome<u64>,

    /// Emits a fire-and-forget codec-tagged event (`target_scope`: `None` = unscoped, `Some(id)` = scoped).
    pub emit_event: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        target_scope: StabbyOption<u64>,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<()>,

    /// Queries responder listeners for a codec-tagged event.
    pub query_event: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        target_scope: StabbyOption<u64>,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>>,

    /// Runs a waterfall pipeline (`Mapper` + `Around` listeners) for an event.
    pub waterfall_event: extern "C" fn(
        host_data: *mut c_void,
        event_name: AbiStr,
        target_scope: StabbyOption<u64>,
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

    /// Releases a typed host handle ([`AbiHandleKind::ServiceRealm`] or [`AbiHandleKind::Scope`]).
    pub drop_handle:
        extern "C" fn(host_data: *mut c_void, handle_kind: AbiHandleKind, handle_id: u64),

    /// Routes a structured log record using typed [`LogLevel`].
    pub log:
        extern "C" fn(host_data: *mut c_void, level: LogLevel, target: AbiStr, message: AbiStr),

    /// Clones the host context handle for async tasks.
    pub clone_host: extern "C" fn(host_data: *mut c_void) -> *mut c_void,

    /// Drops a cloned host context handle.
    pub drop_host: extern "C" fn(host_data: *mut c_void),

    /// Returns the active caller plugin ID if inside a caller-attributed call.
    pub caller_plugin_id: extern "C" fn(host_data: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>>,

    /// Returns `true` if the active caller holds `permission_id` (fail-closed).
    pub caller_has_permission: extern "C" fn(host_data: *mut c_void, permission_id: AbiStr) -> bool,

    /// Returns the plugin's scoped container directory path for typed [`AbiContainerDirKind`].
    pub container_dir:
        extern "C" fn(host_data: *mut c_void, kind: AbiContainerDirKind) -> AbiOutcome<AbiStr>,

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
    pub stream_recv: extern "C" fn(
        host_data: *mut c_void,
        rx_handle: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>>,

    /// Grants additional producer credit to a stream receiver handle.
    pub stream_grant:
        extern "C" fn(host_data: *mut c_void, rx_handle: u64, credit: u32) -> AbiOutcome<()>,

    /// Closes a stream sender or receiver handle.
    pub stream_close: extern "C" fn(host_data: *mut c_void, handle: u64) -> AbiOutcome<()>,

    /// Rotates `rx_handle` from `Owned(caller_fiber)` into `InTransit { token }`,
    /// returning the single-use `transfer_token` guarded by `StreamRxTransferGuard`.
    pub stream_prepare_export_rx:
        extern "C" fn(host_data: *mut c_void, rx_handle: u64) -> AbiOutcome<u64>,

    /// Claims an `InTransit` `rx_handle` matching `transfer_token` into the
    /// receiving Fiber generation.
    pub stream_claim_rx: extern "C" fn(
        host_data: *mut c_void,
        rx_handle: u64,
        transfer_token: u64,
    ) -> AbiOutcome<()>,

    /// Rolls back and closes an `InTransit` `rx_handle` if `transfer_token` has
    /// not yet been claimed by the peer.
    pub stream_close_if_unclaimed: extern "C" fn(
        host_data: *mut c_void,
        rx_handle: u64,
        transfer_token: u64,
    ) -> AbiOutcome<()>,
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

impl core::fmt::Debug for AbiHostContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AbiHostContext")
            .field("is_null", &self.is_null())
            .finish()
    }
}

impl AbiHostContext {
    /// Inert null host context handle (all operations fail closed with
    /// [`AbiStatusCode::Unavailable`]).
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

    /// Returns the host Fiber generation identifier backing this context, or
    /// `Err(AbiError::unavailable)` when null.
    pub fn generation(&self) -> AbiOutcome<u64> {
        let Some(vtable) = self.vtable_ref() else {
            return AbiOutcome::Err(AbiError::unavailable("null AbiHostContext"));
        };
        AbiOutcome::Ok((vtable.generation)(self.host_data))
    }

    /// Derives a child [`AbiHostContext`] with an isolated `ServiceRealm` for `name`.
    #[must_use]
    pub fn with_isolated_service(&self, name: AbiStr) -> AbiOutcome<Self> {
        let Some(vtable) = self.vtable_ref() else {
            return AbiOutcome::Err(AbiError::unavailable("null AbiHostContext"));
        };
        (vtable.with_isolated_service)(self.host_data, name).map(|host_data| Self {
            host_data,
            vtable: self.vtable,
        })
    }

    /// Derives a child [`AbiHostContext`] bound to explicit `(service_name, realm_handle)` overrides.
    #[must_use]
    pub fn with_service_realms(&self, mappings: StabbyVec<AbiRealmMapping>) -> AbiOutcome<Self> {
        let Some(vtable) = self.vtable_ref() else {
            return AbiOutcome::Err(AbiError::unavailable("null AbiHostContext"));
        };
        (vtable.with_service_realms)(self.host_data, mappings).map(|host_data| Self {
            host_data,
            vtable: self.vtable,
        })
    }

    /// Derives a child [`AbiHostContext`] with a fresh descendant `Scope`.
    #[must_use]
    pub fn with_child_scope(&self) -> AbiOutcome<Self> {
        let Some(vtable) = self.vtable_ref() else {
            return AbiOutcome::Err(AbiError::unavailable("null AbiHostContext"));
        };
        (vtable.with_child_scope)(self.host_data).map(|host_data| Self {
            host_data,
            vtable: self.vtable,
        })
    }
}

impl Clone for AbiHostContext {
    fn clone(&self) -> Self {
        let Some(vtable) = self.vtable_ref() else {
            return Self::NULL;
        };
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

/// `stabby`-verified plugin entrypoint table returned by [`ENTRY_SYMBOL`].
#[stabby::stabby]
#[repr(C)]
pub struct StabbyPluginEntry {
    /// ABI version implemented by this plugin (`ABI_VERSION = 4`).
    pub abi_version: u32,
    /// Returns the plugin's static descriptor (or `AbiOutcome::Err` if panicking/invalid).
    pub descriptor: extern "C" fn() -> AbiOutcome<AbiPluginDescriptor>,
    /// Activates the plugin asynchronously on the host context.
    pub apply: extern "C" fn(host: AbiHostContext, config_json: AbiBytes) -> AbiFuture<()>,
}

#[cfg(test)]
mod tests;
