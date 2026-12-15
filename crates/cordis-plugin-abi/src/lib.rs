//! Stable FFI ABI contracts shared between `cordis-executor` and
//! `cordis-plugin-sdk`.
//!
//! `cordis-core` never depends on this crate. It defines two thin, versioned
//! binary contracts:
//!
//! 1. [`stabby_v1`] (non-wasm): `stabby`-checked Rust-to-Rust `cdylib` ABI
//!    with runtime layout canary verification, host-driven `DynFuture` async
//!    execution, zero-serialization `NativeAbi` service handles, atomic
//!    multi-lane publication, lease-guarded `AbiOwnedBytes`, and panic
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

    /// Codec capability bit for `rkyv`.
    pub const CODEC_BIT_RKYV: u8 = 1 << 0;
    /// Codec capability bit for `CBOR`.
    pub const CODEC_BIT_CBOR: u8 = 1 << 1;
    /// Codec capability bit for `JSON`.
    pub const CODEC_BIT_JSON: u8 = 1 << 2;
    /// Codec capability bit for `postcard`.
    pub const CODEC_BIT_POSTCARD: u8 = 1 << 3;
    /// Bitmask for all four Rust-supported portable codecs.
    pub const CODEC_MASK_ALL_RUST: u8 =
        CODEC_BIT_RKYV | CODEC_BIT_CBOR | CODEC_BIT_JSON | CODEC_BIT_POSTCARD;
    /// Bitmask for universal polyglot codecs (`CBOR | JSON`).
    pub const CODEC_MASK_POLYGLOT: u8 = CODEC_BIT_CBOR | CODEC_BIT_JSON;

    /// Converts a wire codec tag (`CODEC_*`) to its single-bit capability mask (`CODEC_BIT_*`).
    #[must_use]
    pub const fn codec_to_bit(codec: u8) -> u8 {
        match codec {
            CODEC_RKYV => CODEC_BIT_RKYV,
            CODEC_CBOR => CODEC_BIT_CBOR,
            CODEC_JSON => CODEC_BIT_JSON,
            CODEC_POSTCARD => CODEC_BIT_POSTCARD,
            _ => 0,
        }
    }

    /// Role constant for `Observer` event listeners.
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
    /// Listener flag bit for single-fire (`once`) listeners.
    pub const LISTENER_FLAG_ONCE: u8 = 1 << 2;

    /// Handle kind tag for `ServiceRealm` handles in `AbiHostVtable::drop_handle`.
    pub const HANDLE_KIND_SERVICE_REALM: u8 = 1;
    /// Handle kind tag for `Scope` handles in `AbiHostVtable::drop_handle`.
    pub const HANDLE_KIND_SCOPE: u8 = 2;
    /// Handle kind tag for derived `Context` handles in WIT `host::drop-handle`.
    pub const HANDLE_KIND_DERIVED_CONTEXT: u8 = 3;
    /// Handle kind tag for stream sender handles.
    pub const HANDLE_KIND_STREAM_TX: u8 = 4;
    /// Handle kind tag for stream receiver handles.
    pub const HANDLE_KIND_STREAM_RX: u8 = 5;

    /// Canonical error code returned when an event bucket's codec mask narrowed
    /// concurrently between `event_codec_mask` and dispatch (triggering a single
    /// `CBOR`/`JSON` fallback retry in the SDK).
    pub const ERR_CODE_EVENT_CODEC_CHANGED: &str = "cordis/event-codec-changed";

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

/// `stabby`-verified native Rust `cdylib` ABI.
#[cfg(not(target_arch = "wasm32"))]
pub mod stabby_v1 {
    use core::ffi::c_void;
    use core::future::Future;
    use core::ops::Deref;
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

    /// Safely drops a panic payload across an FFI boundary, leaking any
    /// secondary panic payload to prevent abort-on-double-panic across FFI.
    pub fn drop_panic_payload(payload: Box<dyn std::any::Any + Send>) {
        if let Err(secondary) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
        {
            std::mem::forget(secondary);
        }
    }

    /// Extracts a diagnostic string from a panic payload and safely drops the
    /// payload without risking a double-panic unwind across FFI.
    pub fn normalize_and_drop_panic(payload: Box<dyn std::any::Any + Send>) -> String {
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
        inner: core::mem::MaybeUninit<F>,
        active: bool,
    }

    // SAFETY: `SyncFuture` exposes no `&self` access to the inner future;
    // polling requires `&mut self`, so `F: Send` is sufficient for `Sync`.
    unsafe impl<F: Send> Sync for SyncFuture<F> {}

    impl<F> SyncFuture<F> {
        fn new(future: F) -> Self {
            Self {
                inner: core::mem::MaybeUninit::new(future),
                active: true,
            }
        }

        fn drop_inner_safely(&mut self) {
            if self.active {
                // Clear `active` before dropping in place so a panicking
                // `F::drop` cannot cause a double-drop on subsequent Drop.
                self.active = false;
                let ptr = self.inner.as_mut_ptr();
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                        core::ptr::drop_in_place(ptr);
                    }))
                {
                    drop_panic_payload(payload);
                }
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

        fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            // SAFETY: `SyncFuture` structurally pins `inner` and never moves
            // `F` out; `drop_inner_safely` drops `F` strictly in place.
            let this = unsafe { self.get_unchecked_mut() };
            if !this.active {
                return Poll::Pending;
            }
            let inner = unsafe { Pin::new_unchecked(this.inner.assume_init_mut()) };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.poll(cx))) {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(val)) => {
                    this.drop_inner_safely();
                    Poll::Ready(val)
                }
                Err(payload) => {
                    let diag = normalize_and_drop_panic(payload);
                    this.drop_inner_safely();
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
        StabbyBox::new(SyncFuture::new(future)).into()
    }

    /// Converts any ordinary `Send + 'static` Rust future resolving to
    /// [`AbiBytesResult`] into an FFI-safe `stabby` [`DynFuture`].
    pub fn into_bytes_future<F>(future: F) -> DynFuture<'static, AbiBytesResult>
    where
        F: Future<Output = AbiBytesResult> + Send + 'static,
    {
        StabbyBox::new(SyncFuture::new(future)).into()
    }

    /// Re-exported `stabby` structural ABI type report used for zero-hash
    /// native service contract verification across `cdylib` boundaries.
    pub use stabby::abi::report::TypeReport as AbiTypeReport;

    /// Current `stabby` plugin ABI version (bumped in Phase 2A for `AbiOwnedBytes`,
    /// `AbiPluginDescriptor::flags`, atomic `provide_service`, event codec
    /// negotiation, and cross-ABI `Scope`/`ServiceRealm` handles).
    pub const ABI_VERSION: u32 = 2;

    /// Plugin descriptor flag indicating the plugin was built against a shared
    /// `std` runtime and passed the zero-TLS-destructor audit, allowing
    /// `StabbyExecutor` to safely `dlclose` (`UnloadOnDrop`) after teardown.
    pub const ABI_FLAG_SAFE_UNLOAD: u32 = 1 << 0;

    /// Canonical exported symbol name checked via `StabbyLibrary::get_canaried`.
    pub const ENTRY_SYMBOL: &[u8] = b"cordis_stabby_plugin_entry_v1";

    /// Allocator-affine, alignment-preserving owned byte buffer transferred
    /// across FFI boundaries without copying.
    ///
    /// # Cross-Allocator Rule
    /// Consumers MUST access the buffer strictly as an immutable slice via
    /// [`AbiOwnedBytes::as_slice`] and MUST NEVER reconstruct a `Vec<u8>` from
    /// its raw parts across FFI. Memory is always released by invoking
    /// `drop_fn(ptr, len, cap, align)` on the allocator that created it.
    #[stabby::stabby]
    #[repr(C)]
    pub struct AbiOwnedBytes {
        /// Pointer to the start of the byte buffer (may be null/dangling when `len == 0`).
        pub ptr: *mut u8,
        /// Number of initialized bytes in the buffer.
        pub len: usize,
        /// Allocated capacity in bytes.
        pub cap: usize,
        /// Allocation alignment in bytes (e.g., `1` for `Vec<u8>`, `16` for `AlignedVec<16>`).
        pub align: usize,
        /// Originating allocator's destructor; `None` for empty or static buffers.
        pub drop_fn: Option<extern "C" fn(ptr: *mut u8, len: usize, cap: usize, align: usize)>,
    }

    // SAFETY: `AbiOwnedBytes` uniquely owns its backing allocation (or borrows
    // an immutable `'static` / empty slice) and frees it through `drop_fn`.
    unsafe impl Send for AbiOwnedBytes {}
    // SAFETY: `AbiOwnedBytes` exposes only immutable `&[u8]` access.
    unsafe impl Sync for AbiOwnedBytes {}

    extern "C" fn drop_std_vec_bytes(ptr: *mut u8, len: usize, cap: usize, _align: usize) {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !ptr.is_null() && cap > 0 && len <= cap && cap <= isize::MAX as usize {
                // SAFETY: Allocated by `Vec<u8>` in this allocator with `(ptr, len, cap)`.
                unsafe {
                    drop(Vec::from_raw_parts(ptr, len, cap));
                }
            }
        })) {
            drop_panic_payload(payload);
        }
    }

    extern "C" fn drop_aligned_layout_bytes(ptr: *mut u8, _len: usize, cap: usize, align: usize) {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !ptr.is_null()
                && cap > 0
                && align.is_power_of_two()
                && let Ok(layout) = std::alloc::Layout::from_size_align(cap, align)
            {
                // SAFETY: Allocated via `std::alloc::alloc(layout)` in this allocator.
                unsafe {
                    std::alloc::dealloc(ptr, layout);
                }
            }
        })) {
            drop_panic_payload(payload);
        }
    }

    impl AbiOwnedBytes {
        /// An empty zero-allocation `AbiOwnedBytes`.
        pub const EMPTY: Self = Self {
            ptr: core::ptr::null_mut(),
            len: 0,
            cap: 0,
            align: 1,
            drop_fn: None,
        };

        /// Wraps a `Vec<u8>` without copying, attaching this allocator's drop function.
        #[must_use]
        pub fn from_vec(vec: Vec<u8>) -> Self {
            if vec.capacity() == 0 {
                return Self::EMPTY;
            }
            let mut vec = core::mem::ManuallyDrop::new(vec);
            Self {
                ptr: vec.as_mut_ptr(),
                len: vec.len(),
                cap: vec.capacity(),
                align: core::mem::align_of::<u8>(),
                drop_fn: Some(drop_std_vec_bytes),
            }
        }

        /// Copies `slice` into a newly allocated `AbiOwnedBytes`.
        #[must_use]
        pub fn from_slice(slice: &[u8]) -> Self {
            if slice.is_empty() {
                Self::EMPTY
            } else {
                Self::from_vec(slice.to_vec())
            }
        }

        /// Copies `slice` into a newly allocated 16-byte-aligned `AbiOwnedBytes`
        /// suitable for zero-copy `rkyv::access`.
        #[must_use]
        pub fn from_slice_aligned_16(slice: &[u8]) -> Self {
            if slice.is_empty() {
                return Self {
                    ptr: core::ptr::null_mut(),
                    len: 0,
                    cap: 0,
                    align: 16,
                    drop_fn: None,
                };
            }
            let cap = slice.len();
            let layout =
                std::alloc::Layout::from_size_align(cap, 16).expect("valid 16-byte layout");
            // SAFETY: `cap > 0` and `16` is a valid power-of-two alignment.
            let ptr = unsafe { std::alloc::alloc(layout) };
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            // SAFETY: `ptr` points to `cap` writable bytes; `slice` is `cap` readable bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(slice.as_ptr(), ptr, cap);
            }
            Self {
                ptr,
                len: cap,
                cap,
                align: 16,
                drop_fn: Some(drop_aligned_layout_bytes),
            }
        }

        /// Constructs an `AbiOwnedBytes` from raw allocation parts and a custom destructor.
        ///
        /// # Safety
        /// - If `len > 0`, `ptr` must be valid for reads of `len` bytes and aligned to `align`.
        /// - `drop_fn` (when `Some`) must safely release `(ptr, len, cap, align)` when dropped.
        #[must_use]
        pub unsafe fn from_raw_parts(
            ptr: *mut u8,
            len: usize,
            cap: usize,
            align: usize,
            drop_fn: Option<extern "C" fn(ptr: *mut u8, len: usize, cap: usize, align: usize)>,
        ) -> Self {
            Self {
                ptr,
                len,
                cap,
                align,
                drop_fn,
            }
        }

        /// Returns the buffer contents as an immutable byte slice.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> &[u8] {
            if self.len == 0 || self.ptr.is_null() || self.len > isize::MAX as usize {
                &[]
            } else {
                // SAFETY: Non-null pointer valid for `self.len` immutable bytes until `Drop`.
                unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
            }
        }

        /// Returns the byte length of the buffer.
        #[inline]
        #[must_use]
        pub fn len(&self) -> usize {
            self.as_slice().len()
        }

        /// Returns `true` if the buffer is empty.
        #[inline]
        #[must_use]
        pub fn is_empty(&self) -> bool {
            self.len() == 0
        }

        /// Returns `true` if the buffer pointer is 16-byte aligned (or empty),
        /// enabling zero-copy `rkyv` validation without realignment.
        #[inline]
        #[must_use]
        pub fn is_aligned_16(&self) -> bool {
            self.len == 0 || (!self.ptr.is_null() && (self.ptr as usize).is_multiple_of(16))
        }

        /// Creates an explicit deep copy owned by the current allocator,
        /// preserving 16-byte alignment when the source was 16-byte aligned.
        #[must_use]
        pub fn deep_copy(&self) -> Self {
            if self.align >= 16 || self.is_aligned_16() && !self.is_empty() {
                Self::from_slice_aligned_16(self.as_slice())
            } else {
                Self::from_slice(self.as_slice())
            }
        }
    }

    impl Default for AbiOwnedBytes {
        fn default() -> Self {
            Self::EMPTY
        }
    }

    impl AsRef<[u8]> for AbiOwnedBytes {
        #[inline]
        fn as_ref(&self) -> &[u8] {
            self.as_slice()
        }
    }

    impl Deref for AbiOwnedBytes {
        type Target = [u8];

        #[inline]
        fn deref(&self) -> &Self::Target {
            self.as_slice()
        }
    }

    impl PartialEq for AbiOwnedBytes {
        fn eq(&self, other: &Self) -> bool {
            self.as_slice() == other.as_slice()
        }
    }

    impl Eq for AbiOwnedBytes {}

    impl core::fmt::Debug for AbiOwnedBytes {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("AbiOwnedBytes")
                .field("len", &self.len)
                .field("cap", &self.cap)
                .field("align", &self.align)
                .field("aligned_16", &self.is_aligned_16())
                .finish()
        }
    }

    impl From<Vec<u8>> for AbiOwnedBytes {
        fn from(value: Vec<u8>) -> Self {
            Self::from_vec(value)
        }
    }

    impl From<&[u8]> for AbiOwnedBytes {
        fn from(value: &[u8]) -> Self {
            Self::from_slice(value)
        }
    }

    impl Drop for AbiOwnedBytes {
        fn drop(&mut self) {
            let ptr = core::mem::replace(&mut self.ptr, core::ptr::null_mut());
            let len = core::mem::replace(&mut self.len, 0);
            let cap = core::mem::replace(&mut self.cap, 0);
            let align = self.align;
            if let Some(drop_fn) = self.drop_fn.take()
                && !ptr.is_null()
            {
                drop_fn(ptr, len, cap, align);
            }
        }
    }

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

    /// Outcome returned by atomic multi-lane `AbiHostVtable::provide_service`.
    #[stabby::stabby]
    #[repr(C)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AbiPubResult {
        /// Host-assigned publication identifier used with `unpublish_service` (`0` on error).
        pub pub_id: u64,
        /// Structured publication status.
        pub status: AbiStatus,
    }

    impl AbiPubResult {
        /// Constructs a successful publication result.
        #[must_use]
        pub fn ok(pub_id: u64) -> Self {
            Self {
                pub_id,
                status: AbiStatus::Ok,
            }
        }

        /// Constructs an error publication result.
        #[must_use]
        pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                pub_id: 0,
                status: AbiStatus::err(code, message),
            }
        }
    }

    /// Outcome returned by `new_service_realm` and `scope` on [`AbiHostVtable`].
    #[stabby::stabby]
    #[repr(C)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AbiHandleResult {
        /// Generation-scoped host handle ID (`0` on error).
        pub handle_id: u64,
        /// Structured status.
        pub status: AbiStatus,
    }

    impl AbiHandleResult {
        /// Constructs a successful handle result.
        #[must_use]
        pub fn ok(handle_id: u64) -> Self {
            Self {
                handle_id,
                status: AbiStatus::Ok,
            }
        }

        /// Constructs an error handle result.
        #[must_use]
        pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                handle_id: 0,
                status: AbiStatus::err(code, message),
            }
        }
    }

    /// Outcome returned by `stream_open` on [`AbiHostVtable`].
    #[stabby::stabby]
    #[repr(C)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AbiStreamPairResult {
        /// Host-assigned stream sender handle (`0` on error).
        pub tx_handle: u64,
        /// Host-assigned stream receiver handle (`0` on error).
        pub rx_handle: u64,
        /// Structured status.
        pub status: AbiStatus,
    }

    impl AbiStreamPairResult {
        /// Constructs a successful stream pair result.
        #[must_use]
        pub fn ok(tx_handle: u64, rx_handle: u64) -> Self {
            Self {
                tx_handle,
                rx_handle,
                status: AbiStatus::Ok,
            }
        }

        /// Constructs an error stream pair result.
        #[must_use]
        pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                tx_handle: 0,
                rx_handle: 0,
                status: AbiStatus::err(code, message),
            }
        }
    }

    /// Outcome returned by derived-context vtable methods (`with_isolated_service`,
    /// `with_service_realms`, `with_child_scope`).
    #[stabby::stabby]
    #[repr(C)]
    #[derive(Debug)]
    pub struct AbiDerivedContextResult {
        /// Newly derived host context `host_data` pointer (paired with the
        /// caller's existing `vtable`; null on error).
        pub host_data: *mut c_void,
        /// Structured status.
        pub status: AbiStatus,
    }

    // SAFETY: `host_data` is an `Arc`-backed `Send + Sync` host bridge handle.
    unsafe impl Send for AbiDerivedContextResult {}
    unsafe impl Sync for AbiDerivedContextResult {}

    impl AbiDerivedContextResult {
        /// Constructs a successful derived context result.
        #[must_use]
        pub fn ok(host_data: *mut c_void) -> Self {
            Self {
                host_data,
                status: AbiStatus::Ok,
            }
        }

        /// Constructs an error derived context result.
        #[must_use]
        pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                host_data: core::ptr::null_mut(),
                status: AbiStatus::err(code, message),
            }
        }
    }

    /// Single `(service_name, realm_handle)` mapping entry passed to
    /// [`AbiHostVtable::with_service_realms`].
    #[stabby::stabby]
    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub struct AbiRealmMapping {
        /// UTF-8 pointer to the service slot name.
        pub name_ptr: *const u8,
        /// Byte length of the service slot name.
        pub name_len: usize,
        /// Host-assigned `ServiceRealm` handle ID from `new_service_realm`.
        pub realm_handle: u64,
    }

    /// Outcome returning raw bytes across the `stabby` boundary (for portable
    /// service calls or event queries).
    #[stabby::stabby]
    #[repr(C, u8)]
    #[derive(Debug, PartialEq, Eq)]
    pub enum AbiBytesResult {
        /// Operation succeeded with an encoded payload and selected codec byte.
        Ok {
            /// Selected codec tag (`c_abi_v1::CODEC_*`).
            codec: u8,
            /// Allocator-affine owned response bytes.
            payload: AbiOwnedBytes,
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

    impl AbiBytesResult {
        /// Explicit deep-copy helper replacing `#[derive(Clone)]` because
        /// [`AbiOwnedBytes`] is move-only and allocator-affine.
        #[must_use]
        pub fn deep_copy(&self) -> Self {
            match self {
                Self::Ok { codec, payload } => Self::Ok {
                    codec: *codec,
                    payload: payload.deep_copy(),
                },
                Self::Miss => Self::Miss,
                Self::Err { code, message } => Self::Err {
                    code: code.clone(),
                    message: message.clone(),
                },
                Self::Panicked { diagnostic } => Self::Panicked {
                    diagnostic: diagnostic.clone(),
                },
            }
        }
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
    /// `next_fn(next_ctx, codec, ...)` consumes `next_ctx`; if the callback
    /// drops the continuation without calling `next_fn` (or returns early /
    /// panics), it MUST invoke `drop_next(next_ctx)` when `drop_next` is `Some`
    /// and `!next_ctx.is_null()` so host continuation state is never leaked.
    pub type EventCallbackFn = extern "C" fn(
        state: *mut c_void,
        codec: u8,
        payload_ptr: *const u8,
        payload_len: usize,
        next_ctx: *mut c_void,
        next_fn: Option<
            extern "C" fn(*mut c_void, u8, *const u8, usize) -> DynFuture<'static, AbiBytesResult>,
        >,
        drop_next: Option<extern "C" fn(*mut c_void)>,
    ) -> DynFuture<'static, AbiBytesResult>;

    /// Async callback invoked by the host when a prefix-matched wire event fires.
    pub type WirePrefixCallbackFn = extern "C" fn(
        state: *mut c_void,
        event_name_ptr: *const u8,
        event_name_len: usize,
        codec: u8,
        payload_ptr: *const u8,
        payload_len: usize,
        has_origin_tag: u8,
        origin_tag: u64,
    ) -> DynFuture<'static, AbiStatus>;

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
    /// `register_async_effect`, `provide_service`, `register_event_listener`),
    /// ownership of the guest pointer(s) transfers **unconditionally** to the
    /// host on call. If registration fails, the host MUST invoke the destructor(s)
    /// before returning; the caller MUST NOT drop the pointer(s) after invoking
    /// the vtable method.
    #[stabby::stabby]
    #[repr(C)]
    pub struct AbiHostVtable {
        /// Registers a synchronous cleanup hook on the active `Fiber` generation.
        pub register_effect: extern "C" fn(
            host_data: *mut c_void,
            cleanup: extern "C" fn(*mut c_void),
            cleanup_data: *mut c_void,
            drop_data: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Registers an asynchronous cleanup hook awaited during `Fiber` disposal.
        pub register_async_effect: extern "C" fn(
            host_data: *mut c_void,
            cleanup: extern "C" fn(*mut c_void) -> DynFuture<'static, AbiStatus>,
            cleanup_data: *mut c_void,
            drop_data: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Submits a host-driven `DynFuture` to the host Tokio runtime under
        /// the active `Fiber` generation's `HostAsyncScope`.
        pub spawn_task: extern "C" fn(
            host_data: *mut c_void,
            future: DynFuture<'static, AbiStatus>,
        ) -> i32,

        /// Atomically publishes a service carrying an optional `ExecutorLocal` /
        /// `NativeAbi` lane AND an optional `Portable` lane under a single
        /// `ServiceOccurrenceId` and host `pub_id`.
        ///
        /// # Ownership
        /// Ownership of `native_state` (when non-null) and `portable_state`
        /// (when non-null) transfers unconditionally to the host, which invokes
        /// `native_drop_fn` / `portable_drop_fn` on error or upon unpublish/disposal.
        pub provide_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
            native_type_report: *const AbiTypeReport,
            native_state: *mut c_void,
            native_drop_fn: Option<extern "C" fn(*mut c_void)>,
            portable_codec_mask: u8,
            portable_state: *mut c_void,
            portable_dispatch: Option<PortableDispatchFn>,
            portable_drop_fn: Option<extern "C" fn(*mut c_void)>,
        ) -> AbiPubResult,

        /// Idempotently withdraws a service previously published via `provide_service`.
        pub unpublish_service: extern "C" fn(host_data: *mut c_void, pub_id: u64) -> AbiStatus,

        /// Resolves a zero-serialization `NativeAbi` endpoint lease for
        /// `name` + its `stabby` structural [`AbiTypeReport`].
        pub lookup_native_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
            abi_report: *const AbiTypeReport,
            out_lease: *mut AbiNativeServiceLease,
        ) -> i32,

        /// Returns the `O(1)` supported codec bitmask (`CODEC_BIT_*`) of a
        /// published `Portable` service in the active realm, or `0` if absent.
        pub portable_service_codec_mask: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
        ) -> u8,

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
        /// 2=Mapper, 3=Around; `flags`: bit 0 = global, bit 1 = prepend,
        /// bit 2 = once; `codec_mask`: supported `CODEC_BIT_*` bitmask).
        pub register_event_listener: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            role: u8,
            flags: u8,
            codec_mask: u8,
            state: *mut c_void,
            callback: EventCallbackFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Queries `cordis-core::EventStore::wire_codec_mask` directly for the
        /// bucket's currently supported wire codec bitmask (`0xFF` when no wire
        /// listeners are registered).
        pub event_codec_mask: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
        ) -> u8,

        /// Registers a prefix-matched wire observer listener (`flags`: bit 0 = global,
        /// bit 1 = prepend, bit 2 = once; `codec_mask`: supported `CODEC_BIT_*` bitmask).
        pub on_wire_prefix: extern "C" fn(
            host_data: *mut c_void,
            prefix_ptr: *const u8,
            prefix_len: usize,
            flags: u8,
            codec_mask: u8,
            state: *mut c_void,
            callback: WirePrefixCallbackFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> i32,

        /// Emits a codec-tagged event (`scoped`: 0=Unscoped, 1=Scoped to
        /// current context scope; `codec`: `c_abi_v1::CODEC_*`;
        /// `has_origin_tag`: 0=None, 1=Some(`origin_tag`)).
        pub emit_event: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            scoped: u8,
            codec: u8,
            payload_ptr: *const u8,
            payload_len: usize,
            has_origin_tag: u8,
            origin_tag: u64,
        ) -> DynFuture<'static, AbiStatus>,

        /// Queries a codec-tagged event (`scoped`: 0=Unscoped, 1=Scoped;
        /// `has_origin_tag`: 0=None, 1=Some(`origin_tag`)).
        pub query_event: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            scoped: u8,
            codec: u8,
            payload_ptr: *const u8,
            payload_len: usize,
            has_origin_tag: u8,
            origin_tag: u64,
        ) -> DynFuture<'static, AbiBytesResult>,

        /// Runs a codec-tagged waterfall event (`scoped`: 0=Unscoped, 1=Scoped;
        /// `has_origin_tag`: 0=None, 1=Some(`origin_tag`)).
        pub waterfall_event: extern "C" fn(
            host_data: *mut c_void,
            event_ptr: *const u8,
            event_len: usize,
            scoped: u8,
            codec: u8,
            payload_ptr: *const u8,
            payload_len: usize,
            has_origin_tag: u8,
            origin_tag: u64,
        ) -> DynFuture<'static, AbiBytesResult>,

        /// Allocates a new isolated `ServiceRealm` handle on the host runtime.
        pub new_service_realm: extern "C" fn(host_data: *mut c_void) -> AbiHandleResult,

        /// Derives a child context with an isolated `ServiceRealm` for `name`.
        pub with_isolated_service: extern "C" fn(
            host_data: *mut c_void,
            name_ptr: *const u8,
            name_len: usize,
        ) -> AbiDerivedContextResult,

        /// Derives a child context bound to explicit `(service_name, realm_handle)` overrides.
        pub with_service_realms: extern "C" fn(
            host_data: *mut c_void,
            mappings_ptr: *const AbiRealmMapping,
            mappings_len: usize,
        ) -> AbiDerivedContextResult,

        /// Returns a host handle representing this context's current `Scope`.
        pub scope: extern "C" fn(host_data: *mut c_void) -> AbiHandleResult,

        /// Derives a child context with a fresh descendant `Scope`.
        pub with_child_scope: extern "C" fn(host_data: *mut c_void) -> AbiDerivedContextResult,

        /// Releases a host handle (`HANDLE_KIND_SERVICE_REALM` or `HANDLE_KIND_SCOPE`).
        pub drop_handle: extern "C" fn(host_data: *mut c_void, handle_kind: u8, handle_id: u64),

        /// Routes a structured log record to the host's tracing/logging subscriber.
        /// `level`: `0=ERROR, 1=WARN, 2=INFO, 3=DEBUG, 4=TRACE`.
        pub log: extern "C" fn(
            host_data: *mut c_void,
            level: u8,
            target_ptr: *const u8,
            target_len: usize,
            msg_ptr: *const u8,
            msg_len: usize,
        ),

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

        /// Opens a generation-bound, credit-flow-controlled stream pair on the host runtime.
        pub stream_open: extern "C" fn(
            host_data: *mut c_void,
            initial_credit: u32,
        ) -> AbiStreamPairResult,

        /// Sends a codec-tagged frame on a host-managed stream sender handle.
        pub stream_send: extern "C" fn(
            host_data: *mut c_void,
            tx_handle: u64,
            codec: u8,
            payload_ptr: *const u8,
            payload_len: usize,
        ) -> DynFuture<'static, AbiStatus>,

        /// Receives the next codec-tagged frame from a host-managed stream receiver handle (`Miss` = EOF).
        pub stream_recv: extern "C" fn(
            host_data: *mut c_void,
            rx_handle: u64,
        ) -> DynFuture<'static, AbiBytesResult>,

        /// Grants additional producer credit to a host-managed stream receiver handle.
        pub stream_grant: extern "C" fn(
            host_data: *mut c_void,
            rx_handle: u64,
            credit: u32,
        ) -> AbiStatus,

        /// Closes a host-managed stream sender or receiver handle.
        pub stream_close: extern "C" fn(
            host_data: *mut c_void,
            handle: u64,
        ) -> AbiStatus,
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

    impl AbiHostContext {
        /// Inert null host context handle (all operations fail closed).
        pub const NULL: Self = Self {
            host_data: core::ptr::null_mut(),
            vtable: core::ptr::null(),
        };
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
        /// Capability/lifecycle flags (e.g. [`ABI_FLAG_SAFE_UNLOAD`]).
        pub flags: u32,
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

        const OWNED_WAKER_VTABLE: core::task::RawWakerVTable = {
            use core::task::{RawWaker, RawWakerVTable};

            unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
                let w = unsafe { &*(ptr as *const FfiWaker) };
                let cloned = Box::new((w.clone_fn)(w.data));
                RawWaker::new(
                    Box::into_raw(cloned) as *const (),
                    &FfiWaker::OWNED_WAKER_VTABLE,
                )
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

            RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop)
        };

        const BORROWED_WAKER_VTABLE: core::task::RawWakerVTable = {
            use core::task::{RawWaker, RawWakerVTable};

            unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
                let w = unsafe { &*(ptr as *const FfiWaker) };
                let cloned = Box::new((w.clone_fn)(w.data));
                RawWaker::new(
                    Box::into_raw(cloned) as *const (),
                    &FfiWaker::OWNED_WAKER_VTABLE,
                )
            }
            unsafe fn raw_wake(ptr: *const ()) {
                let w = unsafe { &*(ptr as *const FfiWaker) };
                (w.wake_fn)(w.data);
            }
            unsafe fn raw_wake_by_ref(ptr: *const ()) {
                let w = unsafe { &*(ptr as *const FfiWaker) };
                (w.wake_fn)(w.data);
            }
            unsafe fn raw_drop(_ptr: *const ()) {}

            RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop)
        };

        /// Wraps a standard `std::task::Waker` into an FFI-safe `FfiWaker`.
        pub fn from_waker(waker: &core::task::Waker) -> Self {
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
                wake_fn: Self::wake_waker,
                clone_fn: Self::clone_waker,
                drop_fn: drop_waker,
            }
        }

        /// Creates a stack-borrowed `FfiWaker` referencing `waker` without
        /// heap allocation or `Waker::clone()`. Any clone promotes via
        /// `clone_waker` to an owned `FfiWaker::from_waker`.
        ///
        /// # Safety
        /// `waker` must remain alive for the entire synchronous duration in
        /// which the returned `FfiWaker` is polled.
        unsafe fn from_waker_borrowed(waker: &core::task::Waker) -> Self {
            extern "C" fn noop_drop(_: *const c_void) {}
            Self {
                data: (waker as *const core::task::Waker).cast::<c_void>(),
                wake_fn: Self::wake_waker,
                clone_fn: Self::clone_waker,
                drop_fn: noop_drop,
            }
        }

        /// Borrows `self` as a `ManuallyDrop<Waker>` without heap allocation.
        /// Clones created from the returned waker promote to an owned
        /// `Box<FfiWaker>` backed by `OWNED_WAKER_VTABLE`.
        fn as_borrowed_waker(&self) -> core::mem::ManuallyDrop<core::task::Waker> {
            use core::task::{RawWaker, Waker};
            let raw = RawWaker::new(
                (self as *const FfiWaker).cast::<()>(),
                &Self::BORROWED_WAKER_VTABLE,
            );
            // SAFETY: `BORROWED_WAKER_VTABLE` never frees `self`, promotes clones
            // to owned `OWNED_WAKER_VTABLE` wakers, and `ManuallyDrop` ensures
            // callers only borrow `&Waker` while `self` is alive on the stack.
            core::mem::ManuallyDrop::new(unsafe { Waker::from_raw(raw) })
        }

        /// Converts this `FfiWaker` back into a standard `std::task::Waker`.
        pub fn into_waker(self) -> core::task::Waker {
            use core::task::{RawWaker, Waker};

            let boxed = Box::new(self);
            let raw = RawWaker::new(
                Box::into_raw(boxed) as *const (),
                &Self::OWNED_WAKER_VTABLE,
            );
            // SAFETY: `OWNED_WAKER_VTABLE` properly clones, wakes, and drops the boxed `FfiWaker`.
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
            // SAFETY: `F: 'static` satisfies the lifetime invariant unconditionally.
            unsafe { Self::new_unchecked_lifetime(future) }
        }

        /// Single-box FFI future constructor allowing non-`'static` futures
        /// when the caller guarantees all borrowed references outlive the
        /// returned `FfiFuture`.
        #[doc(hidden)]
        pub unsafe fn new_unchecked_lifetime<'a, F>(future: F) -> Self
        where
            F: Future<Output = T> + Send + 'a,
        {
            extern "C" fn poll_impl<F, T>(
                state: *mut c_void,
                waker: FfiWaker,
                out: *mut core::mem::MaybeUninit<T>,
            ) -> u8
            where
                F: Future<Output = T>,
            {
                if state.is_null() || out.is_null() {
                    return 2;
                }
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let waker = waker;
                    // SAFETY: `state` was created by `Box::into_raw(Box::new(future))`
                    // and is never moved before `drop_impl` drops it in place.
                    let fut = unsafe { Pin::new_unchecked(&mut *(state as *mut F)) };
                    let task_waker = waker.as_borrowed_waker();
                    let mut cx = TaskContext::from_waker(&task_waker);
                    match fut.poll(&mut cx) {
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
                        drop_panic_payload(payload);
                        2
                    }
                }
            }

            extern "C" fn drop_impl<F>(state: *mut c_void) {
                if !state.is_null()
                    && let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                            drop(Box::from_raw(state as *mut F));
                        }))
                {
                    drop_panic_payload(payload);
                }
            }

            let boxed = Box::new(future);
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
            // SAFETY: `ffi_waker` is only used synchronously during `(self.poll_fn)(...)`
            // while `cx.waker()` stays alive; any clone promotes to an owned `FfiWaker`.
            let ffi_waker = unsafe { FfiWaker::from_waker_borrowed(cx.waker()) };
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
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        #[test]
        fn abi_owned_bytes_alignment_slice_and_custom_drop_invariant() {
            // 1. 16-byte aligned allocation preserves alignment and content.
            let data = b"cordis-aligned-16-payload-bytes!";
            let aligned = AbiOwnedBytes::from_slice_aligned_16(data);
            assert!(aligned.is_aligned_16());
            assert_eq!(aligned.align, 16);
            assert_eq!(aligned.as_slice(), data);
            assert_eq!(aligned.len(), data.len());
            assert!(!aligned.is_empty());

            // 2. Deep copy preserves content and alignment independently.
            let copied = aligned.deep_copy();
            assert_eq!(copied, aligned);
            assert!(copied.is_aligned_16());
            assert_ne!(copied.ptr, aligned.ptr);

            // 3. Custom drop_fn is invoked exactly once with exact (ptr, len, cap, align).
            static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);
            static LAST_ALIGN: AtomicUsize = AtomicUsize::new(0);
            extern "C" fn custom_drop(ptr: *mut u8, _len: usize, cap: usize, align: usize) {
                DROP_COUNT.fetch_add(1, Ordering::SeqCst);
                LAST_ALIGN.store(align, Ordering::SeqCst);
                let layout = std::alloc::Layout::from_size_align(cap, align).unwrap();
                unsafe { std::alloc::dealloc(ptr, layout) };
            }
            let layout = std::alloc::Layout::from_size_align(32, 16).unwrap();
            let raw_ptr = unsafe { std::alloc::alloc_zeroed(layout) };
            let custom = unsafe { AbiOwnedBytes::from_raw_parts(raw_ptr, 12, 32, 16, Some(custom_drop)) };
            assert!(custom.is_aligned_16());
            assert_eq!(custom.as_slice().len(), 12);
            let before = DROP_COUNT.load(Ordering::SeqCst);
            drop(custom);
            assert_eq!(DROP_COUNT.load(Ordering::SeqCst), before + 1);
            assert_eq!(LAST_ALIGN.load(Ordering::SeqCst), 16);
        }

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
            let mut fut: SyncFuture<core::future::Ready<AbiStatus>> = SyncFuture {
                inner: core::mem::MaybeUninit::uninit(),
                active: false,
            };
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

        struct CountingWakerStats {
            clones: AtomicUsize,
            wakes: AtomicUsize,
            drops: AtomicUsize,
        }

        fn make_counting_waker(stats: Arc<CountingWakerStats>) -> core::task::Waker {
            use core::task::{RawWaker, RawWakerVTable, Waker};

            unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
                let stats = unsafe { &*(ptr as *const CountingWakerStats) };
                stats.clones.fetch_add(1, Ordering::SeqCst);
                unsafe { Arc::increment_strong_count(ptr as *const CountingWakerStats) };
                RawWaker::new(ptr, &VTABLE)
            }
            unsafe fn raw_wake(ptr: *const ()) {
                let stats = unsafe { Arc::from_raw(ptr as *const CountingWakerStats) };
                stats.wakes.fetch_add(1, Ordering::SeqCst);
                stats.drops.fetch_add(1, Ordering::SeqCst);
            }
            unsafe fn raw_wake_by_ref(ptr: *const ()) {
                let stats = unsafe { &*(ptr as *const CountingWakerStats) };
                stats.wakes.fetch_add(1, Ordering::SeqCst);
            }
            unsafe fn raw_drop(ptr: *const ()) {
                let stats = unsafe { Arc::from_raw(ptr as *const CountingWakerStats) };
                stats.drops.fetch_add(1, Ordering::SeqCst);
            }

            static VTABLE: RawWakerVTable =
                RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop);

            let raw = RawWaker::new(Arc::into_raw(stats) as *const (), &VTABLE);
            unsafe { Waker::from_raw(raw) }
        }

        #[test]
        fn ffi_future_ready_poll_does_not_clone_waker() {
            let stats = Arc::new(CountingWakerStats {
                clones: AtomicUsize::new(0),
                wakes: AtomicUsize::new(0),
                drops: AtomicUsize::new(0),
            });
            let waker = make_counting_waker(Arc::clone(&stats));
            let mut cx = TaskContext::from_waker(&waker);
            let mut fut = FfiFuture::new(core::future::ready(42u32));

            assert_eq!(Pin::new(&mut fut).poll(&mut cx), Poll::Ready(42));
            assert_eq!(stats.clones.load(Ordering::SeqCst), 0);
            assert_eq!(stats.wakes.load(Ordering::SeqCst), 0);
            drop(waker);
            assert_eq!(stats.drops.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn ffi_future_pending_cloned_waker_outlives_borrowed_poll() {
            struct StoreWakerOnce {
                stored: Arc<std::sync::Mutex<Option<core::task::Waker>>>,
                polled: bool,
            }
            impl Future for StoreWakerOnce {
                type Output = u32;
                fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<u32> {
                    if !self.polled {
                        self.polled = true;
                        *self.stored.lock().unwrap() = Some(cx.waker().clone());
                        Poll::Pending
                    } else {
                        Poll::Ready(99)
                    }
                }
            }

            let stats = Arc::new(CountingWakerStats {
                clones: AtomicUsize::new(0),
                wakes: AtomicUsize::new(0),
                drops: AtomicUsize::new(0),
            });
            let stored = Arc::new(std::sync::Mutex::new(None));
            let mut fut = FfiFuture::new(StoreWakerOnce {
                stored: Arc::clone(&stored),
                polled: false,
            });

            {
                let stack_waker = make_counting_waker(Arc::clone(&stats));
                let mut cx = TaskContext::from_waker(&stack_waker);
                assert_eq!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending);
            }
            // `stack_waker` is now dropped; waking the stored clone must still
            // safely wake the original underlying waker without UAF.
            let cloned_waker = stored.lock().unwrap().take().expect("waker was stored");
            assert_eq!(stats.clones.load(Ordering::SeqCst), 1);
            assert_eq!(stats.wakes.load(Ordering::SeqCst), 0);
            cloned_waker.wake();
            assert_eq!(stats.wakes.load(Ordering::SeqCst), 1);

            let second_waker = make_counting_waker(Arc::clone(&stats));
            let mut cx2 = TaskContext::from_waker(&second_waker);
            assert_eq!(Pin::new(&mut fut).poll(&mut cx2), Poll::Ready(99));
            drop(second_waker);
            // 2 initial wakers + 1 promoted clone = 3 drops total.
            assert_eq!(stats.drops.load(Ordering::SeqCst), 3);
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
        AbiBytesResult, AbiStatus, AbiTypeReport, EventCallbackFn, PortableDispatchFn,
        stabby::future::DynFuture,
    };

    /// Type-erased wire stream receiver registered by a static Rust plugin into
    /// the host stream registry so `Stabby`/`Wasm`/`Portable` consumers can read
    /// directly from a native bounded credit queue with zero extra buffering.
    pub trait WireStreamRxOps: Send + Sync + 'static {
        /// Receive the next frame encoded with `preferred_codec` (`AbiBytesResult::Miss` = EOF).
        fn recv_wire(&self, preferred_codec: u8) -> DynFuture<'static, AbiBytesResult>;
        /// Grant additional producer credit.
        fn grant(&self, credit: u32) -> Result<(), String>;
        /// Close the receiving half of the stream.
        fn close(&self) -> Result<(), String>;
    }

    pub use crate::c_abi_v1::{
        LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE, LISTENER_FLAG_PREPEND, ROLE_AROUND, ROLE_MAPPER,
        ROLE_OBSERVER, ROLE_RESPONDER,
    };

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

        /// Atomically publishes a static Rust `Native` lane together with an
        /// `ExecutorLocal` (`NativeAbi`) lane and optional `Portable` lane into
        /// one `ServiceSlot` under a single `ServiceOccurrenceId`.
        ///
        /// Returns an optional unpublish closure that withdraws all lanes atomically.
        #[allow(clippy::too_many_arguments, clippy::type_complexity)]
        fn provide_service_multi_lane(
            &self,
            _ctx: &cordis_core::Context,
            _name: &str,
            _native_type_id: std::any::TypeId,
            _native_value: Arc<dyn std::any::Any + Send + Sync>,
            _abi_report: &AbiTypeReport,
            endpoint_ptr: *mut c_void,
            drop_fn: extern "C" fn(*mut c_void),
            portable: Option<(
                u8,
                *mut c_void,
                PortableDispatchFn,
                extern "C" fn(*mut c_void),
            )>,
        ) -> Result<Box<dyn FnOnce() -> Result<(), String> + Send + Sync>, String> {
            drop_fn(endpoint_ptr);
            if let Some((_, p_state, _, p_drop)) = portable {
                p_drop(p_state);
            }
            Err("multi-lane service bridge not implemented".to_owned())
        }

        /// Optionally publishes a `Portable` lane alongside a static service.
        #[allow(clippy::too_many_arguments)]
        fn provide_portable(
            &self,
            _ctx: &cordis_core::Context,
            _name: &str,
            _codec_mask: u8,
            state: *mut c_void,
            _dispatch: PortableDispatchFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> Result<(), String> {
            drop_fn(state);
            Err("portable lane bridge not implemented".to_owned())
        }

        /// Resolves a zero-serialization `NativeAbi` endpoint lease from the
        /// caller context's active `ServiceRealm`.
        fn lookup_native(
            &self,
            ctx: &cordis_core::Context,
            name: &str,
            abi_report: &AbiTypeReport,
        ) -> Result<crate::stabby_v1::AbiNativeServiceLease, String>;

        /// Returns the `O(1)` codec bitmask of a published portable service, or `0` if absent.
        fn portable_service_codec_mask(&self, _ctx: &cordis_core::Context, _name: &str) -> u8 {
            0
        }

        /// Calls a portable service in the caller context's active `ServiceRealm`.
        fn call_portable(
            &self,
            _ctx: &cordis_core::Context,
            _name: &str,
            _codec_mask: u8,
            _method: &str,
            _payload: Vec<u8>,
        ) -> DynFuture<'static, AbiBytesResult> {
            crate::stabby_v1::into_bytes_future(async {
                AbiBytesResult::Err {
                    code: "cordis/portable-unavailable".to_owned().into(),
                    message: "portable service bridge not implemented".to_owned().into(),
                }
            })
        }

        /// Registers a bridged event listener tied to `ctx`'s generation and `Scope`.
        #[allow(clippy::too_many_arguments)]
        fn register_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            role: u8,
            flags: u8,
            codec_mask: u8,
            state: *mut c_void,
            callback: EventCallbackFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> Result<(), String>;

        /// Reads `EventStore::wire_codec_mask` directly for `event_name`.
        fn event_codec_mask(&self, _ctx: &cordis_core::Context, _event_name: &str) -> u8 {
            0xFF
        }

        /// Dispatches a bridged notification event (`Observer` listeners).
        fn emit_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            scoped: bool,
            codec: u8,
            payload: Vec<u8>,
        ) -> DynFuture<'static, AbiStatus>;

        /// Dispatches a bridged query event (`Responder` listeners).
        fn query_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            scoped: bool,
            codec: u8,
            payload: Vec<u8>,
        ) -> DynFuture<'static, AbiBytesResult>;

        /// Dispatches a bridged waterfall pipeline (`Mapper` + `Around` listeners).
        fn waterfall_event(
            &self,
            ctx: &cordis_core::Context,
            event_name: &str,
            scoped: bool,
            codec: u8,
            payload: Vec<u8>,
        ) -> DynFuture<'static, AbiBytesResult>;

        /// Publishes a dynamic `Portable`-only service and returns an unpublish handle closure.
        #[allow(clippy::too_many_arguments, clippy::type_complexity)]
        fn provide_dynamic_portable(
            &self,
            _ctx: &cordis_core::Context,
            _name: &str,
            _contract_id: &str,
            _codec_mask: u8,
            state: *mut c_void,
            _dispatch: PortableDispatchFn,
            drop_fn: extern "C" fn(*mut c_void),
        ) -> Result<Box<dyn FnOnce() -> Result<(), String> + Send + Sync>, String> {
            drop_fn(state);
            Err("dynamic portable service bridge not implemented".to_owned())
        }

        /// Anchors a static plugin's native stream to `ctx`'s Fiber generation
        /// via `cordis-core`'s portable capability stream ledger so provider
        /// disposal/restart deterministically runs `on_close` and zeroes
        /// `PortableCapabilitySnapshot.streams`.
        fn anchor_native_stream(
            &self,
            _ctx: &cordis_core::Context,
            _initial_credit: u32,
            _on_close: Box<dyn FnOnce() + Send + Sync>,
        ) -> Result<Box<dyn std::any::Any + Send + Sync>, String> {
            Err("native stream anchor not implemented".to_owned())
        }

        /// Registers a static plugin's `WireStreamRxOps` into the host stream
        /// registry bound to `ctx`'s Fiber generation, returning a transferable `rx_handle`.
        fn register_native_stream_rx(
            &self,
            _ctx: &cordis_core::Context,
            _rx: Arc<dyn WireStreamRxOps>,
            _preferred_codec: u8,
        ) -> Result<u64, String> {
            Err("native stream registration not implemented".to_owned())
        }

        /// Receives a frame from a host-managed `rx_handle` (e.g. opened by Stabby/Wasm).
        fn stream_recv(
            &self,
            _ctx: &cordis_core::Context,
            _rx_handle: u64,
        ) -> DynFuture<'static, AbiBytesResult> {
            crate::stabby_v1::into_bytes_future(async {
                AbiBytesResult::Err {
                    code: "cordis/stream-unavailable".to_owned().into(),
                    message: "host stream bridge not implemented".to_owned().into(),
                }
            })
        }

        /// Grants credit to a host-managed `rx_handle`.
        fn stream_grant(
            &self,
            _ctx: &cordis_core::Context,
            _rx_handle: u64,
            _credit: u32,
        ) -> Result<(), String> {
            Err("host stream bridge not implemented".to_owned())
        }

        /// Closes a host-managed stream handle (`tx_handle` or `rx_handle`).
        fn stream_close(&self, _ctx: &cordis_core::Context, _handle: u64) -> Result<(), String> {
            Err("host stream bridge not implemented".to_owned())
        }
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
