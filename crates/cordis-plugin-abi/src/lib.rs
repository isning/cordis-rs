//! Stable FFI ABI contracts shared between `cordis-executor` and
//! `cordis-plugin-sdk`.
//!
//! `cordis-core` never depends on this crate. It defines two thin, versioned
//! binary contracts:
//!
//! 1. [`stabby_v1`] (non-wasm): `stabby`-checked Rust-to-Rust `cdylib` ABI
//!    with runtime layout canary verification, host-driven `DynFuture` async
//!    execution, zero-serialization `NativeAbi` service handles, and panic
//!    containment.
//! 2. [`c_abi_v1`] (all targets, including `wasm32` and C shared libraries):
//!    minimal `extern "C"` thin-waist protocol (`cordis_alloc`, `cordis_free`,
//!    `cordis_plugin_entry`, `cordis_host_call`) using universal `CBOR`/`JSON`
//!    codec negotiation.

/// Minimal `extern "C"` thin-waist protocol constants shared by native C `.so`
/// plugins and traditional C-symbol Core Wasm modules.
pub mod v1;

/// Thin C ABI v1 constants shared with `include/cordis_abi.h` and Core Wasm.
pub mod c_abi_v1 {
    /// Exported allocator symbol name: `extern "C" fn(len: usize) -> *mut u8`.
    pub const SYMBOL_ALLOC: &str = "cordis_alloc";
    /// Exported deallocator symbol name: `extern "C" fn(ptr: *mut u8, len: usize)`.
    pub const SYMBOL_FREE: &str = "cordis_free";
    /// Exported plugin entry symbol name:
    /// `extern "C" fn(host_ctx: *mut c_void, cfg_ptr: *const u8, cfg_len: usize) -> i32`.
    pub const SYMBOL_ENTRY: &str = "cordis_plugin_entry";
    /// Imported/callback host dispatch symbol name.
    ///
    /// - **Core Wasm import** (5 arguments, implicit host store context):
    ///   `extern "C" fn(op: u32, req_ptr: *const u8, req_len: usize, out_ptr: *mut *mut u8, out_len: *mut usize) -> i32`.
    /// - **Native C ABI callback** (`cordis_thin_host_call_fn`, 6 arguments with leading `host_ctx`):
    ///   `extern "C" fn(host_ctx: *mut c_void, op: u32, req_ptr: *const u8, req_len: usize, out_ptr: *mut *mut u8, out_len: *mut usize) -> i32`.
    pub const SYMBOL_HOST_CALL: &str = "cordis_host_call";
    /// Exported service dispatch symbol name for C/Core-Wasm plugins that
    /// provide portable services:
    /// `extern "C" fn(svc_ptr: *const u8, svc_len: usize, codec: u8, req_ptr: *const u8, req_len: usize, out_ptr: *mut *mut u8, out_len: *mut usize) -> i32`.
    pub const SYMBOL_SERVICE_DISPATCH: &str = "cordis_service_dispatch";

    /// Host call opcode: register a portable service name + supported codec bitmask.
    pub const OP_PROVIDE_SERVICE: u32 = 1;
    /// Host call opcode: invoke a portable service with negotiated codec bytes.
    pub const OP_CALL_SERVICE: u32 = 2;
    /// Host call opcode: emit an event payload.
    pub const OP_EMIT_EVENT: u32 = 3;
    /// Host call opcode: register an event observer callback.
    pub const OP_ON_EVENT: u32 = 4;
    /// Host call opcode: log / record diagnostic message.
    pub const OP_LOG: u32 = 5;
    /// Open a bounded cross-boundary stream pair.
    pub const OP_STREAM_OPEN: u32 = 6;
    /// Send a chunk on a bounded cross-boundary stream.
    pub const OP_STREAM_SEND: u32 = 7;
    /// Receive a chunk from a bounded cross-boundary stream.
    pub const OP_STREAM_RECV: u32 = 8;
    /// Close or abort a bounded cross-boundary stream handle.
    pub const OP_STREAM_CLOSE: u32 = 9;
    /// Query whether the host-stamped direct caller holds a custom permission.
    pub const OP_CALLER_HAS_PERMISSION: u32 = 10;
    /// Query a dedicated per-plugin sandbox container directory path.
    pub const OP_CONTAINER_DIR: u32 = 11;

    /// Codec tag byte for `rkyv`.
    pub const CODEC_RKYV: u8 = 1;
    /// Codec tag byte for `CBOR`.
    pub const CODEC_CBOR: u8 = 2;
    /// Codec tag byte for `JSON`.
    pub const CODEC_JSON: u8 = 3;
    /// Compact universal binary wire codec (`postcard`).
    pub const CODEC_POSTCARD: u8 = 4;

    /// Status code indicating success.
    pub const STATUS_OK: i32 = 0;
    /// Status code indicating a malformed request or buffer.
    pub const STATUS_INVALID_ARGUMENT: i32 = -1;
    /// Status code indicating an unavailable service or stale generation.
    pub const STATUS_UNAVAILABLE: i32 = -2;
    /// Status code indicating codec negotiation failure.
    pub const STATUS_CODEC_UNSUPPORTED: i32 = -3;
    /// Status code indicating an internal guest/host failure.
    pub const STATUS_INTERNAL_ERROR: i32 = -4;
}

/// `stabby`-verified native Rust `cdylib` ABI v1.
#[cfg(not(target_arch = "wasm32"))]
pub mod stabby_v1 {
    use core::ffi::c_void;
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context as TaskContext, Poll};

    pub use stabby;
    use stabby::boxed::Box as StabbyBox;
    use stabby::future::DynFuture;
    use stabby::string::String as StabbyString;
    use stabby::vec::Vec as StabbyVec;

    trait PanicOutcome {
        fn from_panic(diagnostic: String) -> Self;
    }

    impl PanicOutcome for AbiStatus {
        fn from_panic(diagnostic: String) -> Self {
            Self::panicked(diagnostic)
        }
    }

    impl PanicOutcome for AbiBytesResult {
        fn from_panic(diagnostic: String) -> Self {
            Self::Panicked {
                diagnostic: StabbyString::from(diagnostic),
            }
        }
    }

    fn drop_panic_payload(payload: Box<dyn std::any::Any + Send>) {
        if let Err(secondary) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
        {
            std::mem::forget(secondary);
        }
    }

    fn normalize_and_drop_panic(payload: Box<dyn std::any::Any + Send>) -> String {
        let msg = if let Some(msg) = payload.downcast_ref::<&str>() {
            (*msg).to_owned()
        } else if let Some(msg) = payload.downcast_ref::<String>() {
            msg.clone()
        } else {
            "non-string panic payload".to_owned()
        };
        drop_panic_payload(payload);
        msg
    }

    struct SyncFuture<F> {
        inner: Option<Pin<Box<F>>>,
    }

    // SAFETY: `SyncFuture` exposes no `&self` access to the inner future;
    // polling requires `&mut self`, so `F: Send` is sufficient for `Sync`.
    unsafe impl<F: Send> Sync for SyncFuture<F> {}

    impl<F> SyncFuture<F> {
        fn drop_inner_safely(&mut self) {
            if let Some(inner) = self.inner.take()
                && let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(inner)))
            {
                drop_panic_payload(payload);
            }
        }
    }

    impl<F> Drop for SyncFuture<F> {
        fn drop(&mut self) {
            self.drop_inner_safely();
        }
    }

    impl<F> Future for SyncFuture<F>
    where
        F: Future,
        F::Output: PanicOutcome,
    {
        type Output = F::Output;

        fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            let Some(inner) = self.inner.as_mut() else {
                return Poll::Pending;
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                inner.as_mut().poll(cx)
            })) {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(val)) => {
                    self.drop_inner_safely();
                    Poll::Ready(val)
                }
                Err(payload) => {
                    let diag = normalize_and_drop_panic(payload);
                    self.drop_inner_safely();
                    Poll::Ready(F::Output::from_panic(diag))
                }
            }
        }
    }

    /// Converts any ordinary `Send + 'static` Rust future resolving to
    /// [`AbiStatus`] into an FFI-safe `stabby` [`DynFuture`].
    pub fn into_status_future<F>(future: F) -> DynFuture<'static, AbiStatus>
    where
        F: Future<Output = AbiStatus> + Send + 'static,
    {
        StabbyBox::new(SyncFuture {
            inner: Some(Box::pin(future)),
        })
        .into()
    }

    /// Converts any ordinary `Send + 'static` Rust future resolving to
    /// [`AbiBytesResult`] into an FFI-safe `stabby` [`DynFuture`].
    pub fn into_bytes_future<F>(future: F) -> DynFuture<'static, AbiBytesResult>
    where
        F: Future<Output = AbiBytesResult> + Send + 'static,
    {
        StabbyBox::new(SyncFuture {
            inner: Some(Box::pin(future)),
        })
        .into()
    }

    /// Re-exported `stabby` structural ABI type report used for zero-hash
    /// native service contract verification across `cdylib` boundaries.
    pub use stabby::abi::report::TypeReport as AbiTypeReport;

    /// Current `stabby` plugin ABI version.
    pub const ABI_VERSION: u32 = 1;

    /// Canonical exported symbol name checked via `StabbyLibrary::get_canaried`.
    pub const ENTRY_SYMBOL: &[u8] = b"cordis_stabby_plugin_entry_v1";

    /// Outcome returned across the `stabby` boundary from `apply`, tasks, or
    /// host callbacks.
    ///
    /// Uses `#[repr(C, u8)]` for native Rust `match` ergonomics while remaining
    /// `stabby::IStable`.
    #[stabby::stabby]
    #[repr(C, u8)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum AbiStatus {
        /// Operation succeeded.
        Ok,
        /// Operation returned a structured domain/lifecycle error.
        Err {
            /// Machine-readable error code.
            code: StabbyString,
            /// Human-readable error message.
            message: StabbyString,
        },
        /// Operation panicked inside the `cdylib` and was caught at the FFI
        /// boundary without unwinding.
        Panicked {
            /// Normalized panic payload message.
            diagnostic: StabbyString,
        },
    }

    impl AbiStatus {
        /// Constructs an `AbiStatus::Err`.
        pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self::Err {
                code: StabbyString::from(code.into()),
                message: StabbyString::from(message.into()),
            }
        }

        /// Constructs an `AbiStatus::Panicked`.
        pub fn panicked(diagnostic: impl Into<String>) -> Self {
            Self::Panicked {
                diagnostic: StabbyString::from(diagnostic.into()),
            }
        }
    }

    /// Outcome returning raw bytes across the `stabby` boundary (for portable
    /// service calls or event queries).
    #[stabby::stabby]
    #[repr(C, u8)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum AbiBytesResult {
        /// Operation succeeded with an encoded payload and selected codec byte.
        Ok {
            /// Selected codec tag (`c_abi_v1::CODEC_*`).
            codec: u8,
            /// Encoded response bytes.
            payload: StabbyVec<u8>,
        },
        /// Query produced no answer (`QueryOutcome::Miss`).
        Miss,
        /// Operation failed with a structured error.
        Err {
            /// Machine-readable error code.
            code: StabbyString,
            /// Human-readable error message.
            message: StabbyString,
        },
        /// Operation panicked inside the `cdylib`.
        Panicked {
            /// Normalized panic payload message.
            diagnostic: StabbyString,
        },
    }

    /// Type-erased callback registered by a `cdylib` for portable service
    /// dispatch.
    pub type PortableDispatchFn = extern "C" fn(
        state: *mut c_void,
        codec: u8,
        method_ptr: *const u8,
        method_len: usize,
        payload_ptr: *const u8,
        payload_len: usize,
    ) -> DynFuture<'static, AbiBytesResult>;

    /// Type-erased callback registered by a `cdylib` for event handling
    /// (`Observer` = 0, `Responder` = 1, `Mapper` = 2, `Around` = 3).
    ///
    /// For `Around` listeners, the host passes `(next_ctx, next_fn, drop_next)`.
    /// Ownership of `next_ctx` transfers to the callback: invoking
    /// `next_fn(next_ctx, ...)` consumes `next_ctx`; if the callback drops the
    /// continuation without calling `next_fn` (or returns early / panics), it
    /// MUST invoke `drop_next(next_ctx)` when `drop_next` is `Some` and
    /// `!next_ctx.is_null()` so host continuation state is never leaked.
    pub type EventCallbackFn = extern "C" fn(
        state: *mut c_void,
        payload_ptr: *const u8,
        payload_len: usize,
        next_ctx: *mut c_void,
        next_fn: Option<
            extern "C" fn(*mut c_void, *const u8, usize) -> DynFuture<'static, AbiBytesResult>,
        >,
        drop_next: Option<extern "C" fn(*mut c_void)>,
    ) -> DynFuture<'static, AbiBytesResult>;

    /// Owned FFI lease returned by `lookup_native_service` / `lookup_native`.
    ///
    /// Keeps the provider's `RawNativeEndpoint` and `StabbyLoadedLibrary` alive
    /// across lookup and for the entire lifetime of the consumer's FFI client.
    ///
    /// Dropping an `AbiNativeServiceLease` automatically releases `lease_data`
    /// via `drop_lease`. Use [`AbiNativeServiceLease::into_parts`] to transfer
    /// ownership into an FFI client without triggering a double-drop.
    #[stabby::stabby]
    #[repr(C)]
    #[derive(Debug)]
    pub struct AbiNativeServiceLease {
        /// Raw pointer to the provider's `#[repr(C)]` native endpoint descriptor.
        pub endpoint_ptr: *mut c_void,
        /// Opaque host-owned keepalive handle (`Arc` raw pointer).
        pub lease_data: *mut c_void,
        /// Releases `lease_data` strictly after the consumer drops its endpoint data.
        pub drop_lease: Option<extern "C" fn(*mut c_void)>,
    }

    // SAFETY: The opaque `lease_data` handle is an `Arc` of `Send + Sync` host state.
    unsafe impl Send for AbiNativeServiceLease {}
    // SAFETY: See above.
    unsafe impl Sync for AbiNativeServiceLease {}

    impl AbiNativeServiceLease {
        /// Empty null lease for out-parameter initialization.
        pub const EMPTY: Self = Self {
            endpoint_ptr: core::ptr::null_mut(),
            lease_data: core::ptr::null_mut(),
            drop_lease: None,
        };

        /// Transfers ownership of the lease components without running [`Drop`],
        /// returning `(endpoint_ptr, lease_data, drop_lease)`.
        pub fn into_parts(
            self,
        ) -> (
            *const c_void,
            *mut c_void,
            Option<extern "C" fn(*mut c_void)>,
        ) {
            let this = core::mem::ManuallyDrop::new(self);
            (
                this.endpoint_ptr as *const c_void,
                this.lease_data,
                this.drop_lease,
            )
        }
    }

    impl Drop for AbiNativeServiceLease {
        fn drop(&mut self) {
            let lease_data = core::mem::replace(&mut self.lease_data, core::ptr::null_mut());
            let drop_lease = self.drop_lease.take();
            self.endpoint_ptr = core::ptr::null_mut();
            if let Some(f) = drop_lease
                && !lease_data.is_null()
            {
                f(lease_data);
            }
        }
    }

    /// Host-provided function table passed to a `cdylib` during `apply`.
    ///
    /// # Uniform Ownership-on-Error Invariant
    ///
    /// Whenever a registration method accepts a guest-owned pointer paired with
    /// a `drop_fn` / `drop_data` destructor (`register_effect`,
    /// `register_async_effect`, `provide_native_service`,
    /// `provide_portable_service`, `register_event_listener`), ownership of the
    /// guest pointer transfers **unconditionally** to the host on call. If
    /// registration fails (returns a non-`STATUS_OK` code), the host MUST
    /// invoke the destructor before returning; the caller MUST NOT drop the
    /// pointer after invoking the vtable method.
    #[stabby::stabby]
    #[repr(C)]
    pub struct AbiHostVtable {
        /// Registers a synchronous cleanup hook on the active `Fiber` generation.
        ///
        /// # Ownership
        /// Ownership of `cleanup_data` transfers unconditionally to the host.
        /// On success, the host invokes `cleanup(cleanup_data)` during `Fiber`
        /// disposal and then invokes `drop_data(cleanup_data)`. On error
        /// (non-`STATUS_OK`), the host invokes `drop_data(cleanup_data)` without
        /// running `cleanup`; the caller must not drop `cleanup_data`.
        pub register_effect: extern "C" fn(
            host_data: *mut c_void,
            cleanup: extern "C" fn(*mut c_void),
            cleanup_data: *mut c_void,
            drop_data: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Registers an asynchronous cleanup hook awaited during `Fiber` disposal.
        ///
        /// # Ownership
        /// Ownership of `cleanup_data` transfers unconditionally to the host.
        /// On success, the host awaits `cleanup(cleanup_data)` during `Fiber`
        /// disposal and then invokes `drop_data(cleanup_data)`. On error
        /// (non-`STATUS_OK`), the host invokes `drop_data(cleanup_data)` before
        /// returning; the caller must not drop `cleanup_data`.
        pub register_async_effect: extern "C" fn(
            host_data: *mut c_void,
            cleanup: extern "C" fn(*mut c_void) -> DynFuture<'static, AbiStatus>,
            cleanup_data: *mut c_void,
            drop_data: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Submits a host-driven `DynFuture` to the host Tokio runtime under
        /// the active `Fiber` generation's `HostAsyncScope`.
        ///
        /// # Ownership
        /// Ownership of `future` transfers unconditionally to the host, which
        /// drops it on completion, cancellation, or registration error.
        pub spawn_task: extern "C" fn(
            host_data: *mut c_void,
            future: DynFuture<'static, AbiStatus>,
        ) -> i32,

        /// Publishes a zero-serialization `NativeAbi` endpoint pointer under
        /// `name` + its `stabby` structural [`AbiTypeReport`].
        ///
        /// # Ownership
        /// Ownership of `endpoint_ptr` transfers unconditionally to the host.
        /// On error (non-`STATUS_OK`) or upon service withdrawal/disposal, the
        /// host invokes `drop_fn(endpoint_ptr)`; the caller must not drop
        /// `endpoint_ptr` after calling this method.
        pub provide_native_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
            abi_report: *const AbiTypeReport,
            endpoint_ptr: *mut c_void,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Resolves a zero-serialization `NativeAbi` endpoint lease for
        /// `name` + its `stabby` structural [`AbiTypeReport`].
        ///
        /// # Ownership
        /// `out_lease` is a **write-only** out-parameter: the host overwrites
        /// `*out_lease` without running `Drop` on any prior value, so callers
        /// must initialize it to [`AbiNativeServiceLease::EMPTY`] (or drop any
        /// previous lease) before passing or reusing the slot.
        ///
        /// On `STATUS_OK`, writes an owned [`AbiNativeServiceLease`] into
        /// `out_lease`; the caller owns the lease and releases it via [`Drop`]
        /// or [`AbiNativeServiceLease::into_parts`]. On error, `out_lease` is
        /// left empty (or any written lease is owned by the caller).
        pub lookup_native_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
            abi_report: *const AbiTypeReport,
            out_lease: *mut AbiNativeServiceLease,
        ) -> i32,

        /// Publishes a multi-codec portable service handler.
        ///
        /// # Ownership
        /// Ownership of `state` transfers unconditionally to the host. On error
        /// (non-`STATUS_OK`) or upon service withdrawal/disposal, the host
        /// invokes `drop_fn(state)`; the caller must not drop `state`.
        pub provide_portable_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
            codec_mask: u8,
            state: *mut c_void,
            dispatch: PortableDispatchFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Calls a portable service using the negotiated codec.
        pub call_portable_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
            codec_mask: u8,
            method_ptr: *const u8,
            method_len: usize,
            payload_ptr: *const u8,
            payload_len: usize,
        ) -> DynFuture<'static, AbiBytesResult>,

        /// Registers an event listener (`role`: 0=Observer, 1=Responder,
        /// 2=Mapper, 3=Around; `flags`: bit 0 = global, bit 1 = prepend).
        ///
        /// # Ownership
        /// Ownership of `state` transfers unconditionally to the host. On error
        /// (non-`STATUS_OK`) or upon listener disposal, the host invokes
        /// `drop_fn(state)`; the caller must not drop `state`.
        pub register_event_listener: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            role: u8,
            flags: u8,
            state: *mut c_void,
            callback: EventCallbackFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Emits a JSON/CBOR-encoded event (`scoped`: 0=Unscoped, 1=Scoped to
        /// current context scope).
        pub emit_event: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            scoped: u8,
            payload_ptr: *const u8,
            payload_len: usize,
        ) -> DynFuture<'static, AbiStatus>,

        /// Queries an event (`scoped`: 0=Unscoped, 1=Scoped).
        pub query_event: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            scoped: u8,
            payload_ptr: *const u8,
            payload_len: usize,
        ) -> DynFuture<'static, AbiBytesResult>,

        /// Runs a waterfall event (`scoped`: 0=Unscoped, 1=Scoped).
        pub waterfall_event: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            scoped: u8,
            payload_ptr: *const u8,
            payload_len: usize,
        ) -> DynFuture<'static, AbiBytesResult>,

        /// Clones the host context handle for async tasks.
        pub clone_host: extern "C" fn(host_data: *mut c_void) -> *mut c_void,

        /// Drops a cloned host context handle.
        pub drop_host: extern "C" fn(host_data: *mut c_void),

        /// Returns the active caller plugin ID (UTF-8) if inside a caller-attributed call.
        pub caller_plugin_id: extern "C" fn(host_data: *mut c_void) -> AbiBytesResult,

        /// Returns `1` if the active caller holds `perm`, `0` otherwise (fail-closed).
        pub caller_has_permission: extern "C" fn(
            host_data: *mut c_void,
            perm_ptr: *const u8,
            perm_len: usize,
        ) -> i32,

        /// Returns the plugin's scoped container directory path (`kind`: 0=Data, 1=Cache, 2=Tmp).
        pub container_dir: extern "C" fn(host_data: *mut c_void, kind: u8) -> AbiBytesResult,
    }

    /// Opaque host context handle passed across the `stabby` boundary.
    ///
    /// # Safety
    /// Whenever `host_data` and `vtable` are both non-null, `vtable` must point
    /// to a valid `'static` [`AbiHostVtable`] and `host_data` must be a live
    /// host-owned handle compatible with that vtable's `clone_host`/`drop_host`
    /// entrypoints, because [`Clone`] and [`Drop`] dereference `vtable`.
    #[stabby::stabby]
    #[repr(C)]
    pub struct AbiHostContext {
        /// Opaque pointer to host-owned generation bridge state.
        pub host_data: *mut c_void,
        /// Pointer to static host vtable.
        pub vtable: *const AbiHostVtable,
    }

    // SAFETY: `AbiHostContext` points to an `Arc`-backed `Send + Sync` host
    // bridge and a `'static` vtable.
    unsafe impl Send for AbiHostContext {}
    unsafe impl Sync for AbiHostContext {}

    impl Clone for AbiHostContext {
        fn clone(&self) -> Self {
            if self.host_data.is_null() || self.vtable.is_null() {
                return Self {
                    host_data: core::ptr::null_mut(),
                    vtable: self.vtable,
                };
            }
            let host_data = unsafe { ((*self.vtable).clone_host)(self.host_data) };
            Self {
                host_data,
                vtable: self.vtable,
            }
        }
    }

    impl Drop for AbiHostContext {
        fn drop(&mut self) {
            if !self.host_data.is_null() && !self.vtable.is_null() {
                unsafe { ((*self.vtable).drop_host)(self.host_data) };
            }
        }
    }

    /// Descriptor returned by a `cdylib`'s `#[stabby::export(canaries)]`
    /// entrypoint symbol [`ENTRY_SYMBOL`].
    #[stabby::stabby]
    #[repr(C)]
    pub struct AbiPluginDescriptor {
        /// Must equal [`ABI_VERSION`].
        pub abi_version: u32,
        /// Diagnostic plugin name.
        pub name: StabbyString,
        /// Required service slot names declared via `inject = [...]`.
        pub inject: StabbyVec<StabbyString>,
        /// Synchronous pre-admission config validator (JSON bytes).
        pub prepare: extern "C" fn(cfg_ptr: *const u8, cfg_len: usize) -> AbiStatus,
        /// Host-driven async `apply` returning a `DynFuture`.
        pub apply: extern "C" fn(
            host: AbiHostContext,
            cfg_ptr: *const u8,
            cfg_len: usize,
        ) -> DynFuture<'static, AbiStatus>,
    }

    /// Entrypoint function signature loaded via `StabbyLibrary::get_canaried`.
    pub type PluginEntryFn = extern "C" fn() -> AbiPluginDescriptor;

    /// Stable `#[repr(C)]` waker handle passed across zero-serialization
    /// `#[cordis_service]` async method boundaries.
    #[repr(C)]
    pub struct FfiWaker {
        data: *const c_void,
        wake_fn: extern "C" fn(*const c_void),
        clone_fn: extern "C" fn(*const c_void) -> FfiWaker,
        drop_fn: extern "C" fn(*const c_void),
    }

    // SAFETY: `FfiWaker` wraps a `Send + Sync` `std::task::Waker`.
    unsafe impl Send for FfiWaker {}
    unsafe impl Sync for FfiWaker {}

    impl FfiWaker {
        /// Returns a safe no-op `FfiWaker` used as a panic/null fallback.
        fn noop() -> Self {
            extern "C" fn noop_wake(_: *const c_void) {}
            extern "C" fn noop_clone(_: *const c_void) -> FfiWaker {
                FfiWaker::noop()
            }
            extern "C" fn noop_drop(_: *const c_void) {}
            Self {
                data: core::ptr::null(),
                wake_fn: noop_wake,
                clone_fn: noop_clone,
                drop_fn: noop_drop,
            }
        }

        /// Wraps a standard `std::task::Waker` into an FFI-safe `FfiWaker`.
        pub fn from_waker(waker: &core::task::Waker) -> Self {
            fn drop_panic_payload(payload: Box<dyn std::any::Any + Send>) {
                if let Err(secondary) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
                {
                    core::mem::forget(secondary);
                }
            }
            extern "C" fn wake_waker(data: *const c_void) {
                if data.is_null() {
                    return;
                }
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let w = unsafe { &*(data as *const core::task::Waker) };
                    w.wake_by_ref();
                })) {
                    drop_panic_payload(payload);
                }
            }
            extern "C" fn clone_waker(data: *const c_void) -> FfiWaker {
                if data.is_null() {
                    return FfiWaker::noop();
                }
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let w = unsafe { &*(data as *const core::task::Waker) };
                    FfiWaker::from_waker(w)
                })) {
                    Ok(w) => w,
                    Err(payload) => {
                        drop_panic_payload(payload);
                        FfiWaker::noop()
                    }
                }
            }
            extern "C" fn drop_waker(data: *const c_void) {
                if data.is_null() {
                    return;
                }
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                    drop(Box::from_raw(data as *mut core::task::Waker));
                })) {
                    drop_panic_payload(payload);
                }
            }
            let boxed = Box::new(waker.clone());
            Self {
                data: Box::into_raw(boxed) as *const c_void,
                wake_fn: wake_waker,
                clone_fn: clone_waker,
                drop_fn: drop_waker,
            }
        }

        /// Converts this `FfiWaker` back into a standard `std::task::Waker`.
        pub fn into_waker(self) -> core::task::Waker {
            use core::task::{RawWaker, RawWakerVTable, Waker};

            unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
                let w = unsafe { &*(ptr as *const FfiWaker) };
                let cloned = Box::new((w.clone_fn)(w.data));
                RawWaker::new(Box::into_raw(cloned) as *const (), &VTABLE)
            }
            unsafe fn raw_wake(ptr: *const ()) {
                let w = unsafe { Box::from_raw(ptr as *mut FfiWaker) };
                (w.wake_fn)(w.data);
            }
            unsafe fn raw_wake_by_ref(ptr: *const ()) {
                let w = unsafe { &*(ptr as *const FfiWaker) };
                (w.wake_fn)(w.data);
            }
            unsafe fn raw_drop(ptr: *const ()) {
                unsafe {
                    drop(Box::from_raw(ptr as *mut FfiWaker));
                }
            }

            static VTABLE: RawWakerVTable =
                RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop);

            let boxed = Box::new(self);
            let raw = RawWaker::new(Box::into_raw(boxed) as *const (), &VTABLE);
            // SAFETY: `VTABLE` properly clones, wakes, and drops the boxed `FfiWaker`.
            unsafe { Waker::from_raw(raw) }
        }
    }

    impl Drop for FfiWaker {
        fn drop(&mut self) {
            if !self.data.is_null() {
                (self.drop_fn)(self.data);
                self.data = core::ptr::null();
            }
        }
    }

    /// Zero-serialization `#[repr(C)]` host-driven future for `#[cordis_service]`
    /// `async fn` methods across `cdylib` boundaries.
    #[repr(C)]
    pub struct FfiFuture<T> {
        state: *mut c_void,
        poll_fn: extern "C" fn(
            state: *mut c_void,
            waker: FfiWaker,
            out: *mut core::mem::MaybeUninit<T>,
        ) -> u8,
        drop_fn: extern "C" fn(state: *mut c_void),
    }

    // SAFETY: `FfiFuture<T>` only wraps `Send` futures.
    unsafe impl<T> Send for FfiFuture<T> {}
    impl<T> Unpin for FfiFuture<T> {}

    impl<T: 'static> FfiFuture<T> {
        /// Boxes any `Send + 'static` Rust future into an FFI-safe `FfiFuture<T>`.
        pub fn new<F>(future: F) -> Self
        where
            F: Future<Output = T> + Send + 'static,
        {
            extern "C" fn poll_impl<F, T>(
                state: *mut c_void,
                waker: FfiWaker,
                out: *mut core::mem::MaybeUninit<T>,
            ) -> u8
            where
                F: Future<Output = T> + Send + 'static,
            {
                if state.is_null() || out.is_null() {
                    return 2;
                }
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let fut = unsafe { &mut *(state as *mut Pin<Box<F>>) };
                    let std_waker = waker.into_waker();
                    let mut cx = TaskContext::from_waker(&std_waker);
                    match fut.as_mut().poll(&mut cx) {
                        Poll::Pending => 0u8,
                        Poll::Ready(val) => {
                            unsafe {
                                (*out).write(val);
                            }
                            1u8
                        }
                    }
                })) {
                    Ok(code) => code,
                    Err(payload) => {
                        if let Err(secondary) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
                        {
                            core::mem::forget(secondary);
                        }
                        2
                    }
                }
            }

            extern "C" fn drop_impl<F>(state: *mut c_void) {
                if !state.is_null()
                    && let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                            drop(Box::from_raw(state as *mut Pin<Box<F>>));
                        }))
                    && let Err(secondary) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
                {
                    core::mem::forget(secondary);
                }
            }

            let boxed = Box::new(Box::pin(future));
            Self {
                state: Box::into_raw(boxed) as *mut c_void,
                poll_fn: poll_impl::<F, T>,
                drop_fn: drop_impl::<F>,
            }
        }
    }

    impl<T> Future for FfiFuture<T> {
        type Output = T;

        fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            assert!(
                !self.state.is_null(),
                "FfiFuture polled after completion or panic"
            );
            let ffi_waker = FfiWaker::from_waker(cx.waker());
            let mut out = core::mem::MaybeUninit::<T>::uninit();
            let ready = (self.poll_fn)(self.state, ffi_waker, &mut out);
            match ready {
                0 => Poll::Pending,
                1 => {
                    let state = self.state;
                    self.state = core::ptr::null_mut();
                    (self.drop_fn)(state);
                    Poll::Ready(unsafe { out.assume_init() })
                }
                _ => {
                    let state = self.state;
                    self.state = core::ptr::null_mut();
                    (self.drop_fn)(state);
                    panic!("FfiFuture panicked inside FFI poll boundary");
                }
            }
        }
    }

    impl<T> Drop for FfiFuture<T> {
        fn drop(&mut self) {
            if !self.state.is_null() {
                (self.drop_fn)(self.state);
                self.state = core::ptr::null_mut();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct PanickingDropFuture {
            dropped: Arc<AtomicBool>,
        }

        impl Future for PanickingDropFuture {
            type Output = AbiStatus;

            fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                Poll::Ready(AbiStatus::Ok)
            }
        }

        impl Drop for PanickingDropFuture {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
                panic!("pre-first-poll drop panic");
            }
        }

        struct DoublePanicPayload;

        impl Drop for DoublePanicPayload {
            fn drop(&mut self) {
                panic!("secondary panic while dropping panic payload");
            }
        }

        struct DoublePanickingDropFuture {
            dropped: Arc<AtomicBool>,
        }

        impl Future for DoublePanickingDropFuture {
            type Output = AbiBytesResult;

            fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                Poll::Ready(AbiBytesResult::Miss)
            }
        }

        impl Drop for DoublePanickingDropFuture {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
                std::panic::panic_any(DoublePanicPayload);
            }
        }

        #[test]
        fn sync_future_contains_pre_first_poll_drop_panic() {
            let dropped = Arc::new(AtomicBool::new(false));
            let dyn_fut = into_status_future(PanickingDropFuture {
                dropped: Arc::clone(&dropped),
            });
            drop(dyn_fut);
            assert!(dropped.load(Ordering::SeqCst));
        }

        #[test]
        fn sync_future_contains_double_panic_on_pre_first_poll_drop() {
            let dropped = Arc::new(AtomicBool::new(false));
            let dyn_fut = into_bytes_future(DoublePanickingDropFuture {
                dropped: Arc::clone(&dropped),
            });
            drop(dyn_fut);
            assert!(dropped.load(Ordering::SeqCst));
        }

        #[test]
        fn sync_future_poll_after_none_returns_pending() {
            let mut fut: SyncFuture<core::future::Ready<AbiStatus>> = SyncFuture { inner: None };
            let waker = core::task::Waker::noop();
            let mut cx = TaskContext::from_waker(waker);
            assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        }

        struct DoublePanickingPollFuture<T> {
            dropped: Arc<AtomicBool>,
            _marker: core::marker::PhantomData<T>,
        }

        impl<T> Future for DoublePanickingPollFuture<T> {
            type Output = T;

            fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                std::panic::panic_any(DoublePanicPayload);
            }
        }

        impl<T> Drop for DoublePanickingPollFuture<T> {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
                std::panic::panic_any(DoublePanicPayload);
            }
        }

        #[test]
        fn into_status_future_catches_poll_panic() {
            let mut dyn_fut = into_status_future(async {
                panic!("status poll exploded");
            });
            let waker = core::task::Waker::noop();
            let mut cx = TaskContext::from_waker(waker);
            match Pin::new(&mut dyn_fut).poll(&mut cx) {
                Poll::Ready(AbiStatus::Panicked { diagnostic }) => {
                    assert_eq!(diagnostic.as_str(), "status poll exploded");
                }
                other => panic!("expected Poll::Ready(AbiStatus::Panicked), got {other:?}"),
            }
        }

        #[test]
        fn into_bytes_future_catches_poll_panic() {
            let mut dyn_fut = into_bytes_future(async {
                panic!("bytes poll exploded");
            });
            let waker = core::task::Waker::noop();
            let mut cx = TaskContext::from_waker(waker);
            match Pin::new(&mut dyn_fut).poll(&mut cx) {
                Poll::Ready(AbiBytesResult::Panicked { diagnostic }) => {
                    assert_eq!(diagnostic.as_str(), "bytes poll exploded");
                }
                other => panic!("expected Poll::Ready(AbiBytesResult::Panicked), got {other:?}"),
            }
        }

        #[test]
        fn into_status_and_bytes_futures_catch_double_panic_on_poll() {
            let waker = core::task::Waker::noop();
            let mut cx = TaskContext::from_waker(waker);

            let status_dropped = Arc::new(AtomicBool::new(false));
            let mut status_fut = into_status_future(DoublePanickingPollFuture::<AbiStatus> {
                dropped: Arc::clone(&status_dropped),
                _marker: core::marker::PhantomData,
            });
            match Pin::new(&mut status_fut).poll(&mut cx) {
                Poll::Ready(AbiStatus::Panicked { diagnostic }) => {
                    assert_eq!(diagnostic.as_str(), "non-string panic payload");
                }
                other => panic!("expected Poll::Ready(AbiStatus::Panicked), got {other:?}"),
            }
            assert!(status_dropped.load(Ordering::SeqCst));

            let bytes_dropped = Arc::new(AtomicBool::new(false));
            let mut bytes_fut = into_bytes_future(DoublePanickingPollFuture::<AbiBytesResult> {
                dropped: Arc::clone(&bytes_dropped),
                _marker: core::marker::PhantomData,
            });
            match Pin::new(&mut bytes_fut).poll(&mut cx) {
                Poll::Ready(AbiBytesResult::Panicked { diagnostic }) => {
                    assert_eq!(diagnostic.as_str(), "non-string panic payload");
                }
                other => panic!("expected Poll::Ready(AbiBytesResult::Panicked), got {other:?}"),
            }
            assert!(bytes_dropped.load(Ordering::SeqCst));
        }
    }
}

/// Optional `cordis_core::Service` bridge shared by `cordis-executor` and
/// `cordis-plugin-sdk` so static Rust plugins and `stabby` `cdylib` plugins
/// share `NativeAbi` services and Scoped Events inside one `Runtime` without
/// modifying `cordis-core`.
#[cfg(all(feature = "core-bridge", not(target_arch = "wasm32")))]
pub mod core_bridge {
    use core::ffi::c_void;
    use std::sync::Arc;

    use crate::stabby_v1::{
        AbiBytesResult, AbiStatus, AbiTypeReport, EventCallbackFn, stabby::future::DynFuture,
    };

    /// Role constants for bridged event listeners.
    pub const ROLE_OBSERVER: u8 = 0;
    /// Role constant for `Responder` event listeners.
    pub const ROLE_RESPONDER: u8 = 1;
    /// Role constant for `Mapper` event listeners.
    pub const ROLE_MAPPER: u8 = 2;
    /// Role constant for `Around` event listeners.
    pub const ROLE_AROUND: u8 = 3;
    /// Listener flag bit for global listeners.
    pub const LISTENER_FLAG_GLOBAL: u8 = 1 << 0;
    /// Listener flag bit for prepended listeners.
    pub const LISTENER_FLAG_PREPEND: u8 = 1 << 1;

    /// Runtime bridge operations implemented by `cordis-executor` and consumed
    /// transparently by `cordis-plugin-sdk`.
    pub trait NativeBridgeOps: Send + Sync + 'static {
        /// Publishes a zero-serialization `NativeAbi` endpoint into the caller
        /// context's active `ServiceRealm`.
        #[allow(clippy::too_many_arguments)]
        fn provide_native(
            &self,
            ctx: &cordis_core::Context,
            name: &str,
            abi_report: &AbiTypeReport,
            endpoint_ptr: *mut c_void,
            drop_fn: extern "C" fn(*mut c_void),
            library_keepalive: Option<Arc<dyn std::any::Any + Send + Sync>>,
        ) -> Result<(), String>;

        /// Resolves a zero-serialization `NativeAbi` endpoint lease from the
        /// caller context's active `ServiceRealm`.
        fn lookup_native(
            &self,
            ctx: &cordis_core::Context,
            name: &str,
            abi_report: &AbiTypeReport,
        ) -> Result<crate::stabby_v1::AbiNativeServiceLease, String>;

        /// Registers a bridged event listener tied to `ctx`'s generation and `Scope`.
        #[allow(clippy::too_many_arguments)]
        fn register_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            role: u8,
            flags: u8,
            state: *mut c_void,
            callback: EventCallbackFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> Result<(), String>;

        /// Dispatches a bridged notification event (`Observer` listeners).
        fn emit_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            scoped: bool,
            payload: Vec<u8>,
        ) -> DynFuture<'static, AbiStatus>;

        /// Dispatches a bridged query event (`Responder` listeners).
        fn query_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            scoped: bool,
            payload: Vec<u8>,
        ) -> DynFuture<'static, AbiBytesResult>;

        /// Dispatches a bridged waterfall pipeline (`Mapper` + `Around` listeners).
        fn waterfall_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            scoped: bool,
            payload: Vec<u8>,
        ) -> DynFuture<'static, AbiBytesResult>;
    }

    /// Core `Service` installed on a `cordis_core::Context` root by
    /// `cordis-executor` to unify static and `cdylib` plugins in one `Runtime`.
    #[derive(Clone)]
    pub struct NativeBridgeService {
        ops: Arc<dyn NativeBridgeOps>,
    }

    impl NativeBridgeService {
        /// Wraps a `NativeBridgeOps` implementation into a `cordis_core::Service`.
        pub fn new(ops: Arc<dyn NativeBridgeOps>) -> Self {
            Self { ops }
        }

        /// Returns the underlying bridge operations.
        pub fn ops(&self) -> &Arc<dyn NativeBridgeOps> {
            &self.ops
        }
    }

    impl cordis_core::Service for NativeBridgeService {
        const NAME: &'static str = "__cordis/native_bridge";
    }
}
