//! Idiomatic, domain-agnostic Rust plugin SDK for Cordis.
//!
//! `cordis-plugin-sdk` lets plugin authors write ordinary Rust functions and
//! structs (`#[cordis_plugin]`, [`Context`], [`PluginConfig`]) without
//! touching low-level lifecycle boilerplate or modifying `cordis-core`.
//!
//! In this static lifecycle foundation, plugins mount directly as real
//! `cordis_core::Plugin` fibers with typed pre-admission config validation,
//! generation-owned `effect` cleanups, and automatically cancelled and drained
//! background tasks.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use cordis_core::effect::{EffectRegistration, EffectRegistrationError};
use cordis_core::event::{
    DispatchError, Event, Listener, ListenerOptions, ListenerRegistration,
    ListenerRegistrationError, QueryOutcome, Routing, Scope,
};
use cordis_core::service::{ServiceLookupError, ServicePublication, ServicePublishError};
use cordis_core::{Plugin, PreparedChange, PreparedPlugin, Service, ServiceRealm};

/// Typed Event contracts, listener role adapters, and Scope routing re-exported
/// for ergonomic plugin authoring.
pub mod event {
    pub use cordis_core::event::{
        DispatchError, Event, Listener, ListenerOptions, ListenerRegistration,
        ListenerRegistrationError, ListenerRole, Next, QueryOutcome, Routing, Scope, around,
        mapper, mapper_sync, observer, observer_sync, responder, responder_sync, with_state,
    };
}
use parking_lot::Mutex;
use thiserror::Error;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

pub use cordis_plugin_macros::{
    PluginConfig, cordis_data, cordis_plugin, cordis_require_permission, cordis_service,
};

pub mod permissions;
pub use permissions::{
    CallerContext, CallerPermissionCheck, ConfigFieldSchema, ContainerDirKind, ContainerDirs,
    LocalizedText, PermissionEntitlements,
};

pub mod portable_codec;
pub use portable_codec::{
    CONFIG_CODECS, CordisPortableCodec, POLYGLOT_CODECS, PortableTransport, RUST_WASM_CODECS,
    WasmGuestDescriptor,
    WasmGuestPlugin, WireCodec, decode_cbor, decode_json, decode_postcard, encode_postcard, decode_multi, decode_rkyv, encode_cbor,
    encode_json, encode_multi, encode_rkyv, negotiate_codec,
};

/// Internal re-exports used by SDK procedural macro expansions.
#[doc(hidden)]
pub mod __private {
    pub use ciborium;
    pub use cordis_core;
    pub use cordis_plugin_abi;
    pub use rkyv;
    pub use serde;
    pub use serde_json;

    #[cfg(not(target_arch = "wasm32"))]
    pub use cordis_plugin_abi::stabby_v1::stabby;

    /// Caller-side RAII slot for passing an owned `CordisFfiTransfer::Abi`
    /// value across a `#[cordis_service]` FFI trampoline.
    ///
    /// If a panic unwinds while preparing subsequent arguments before the
    /// callee is invoked, [`Drop`] destroys the stored value instead of
    /// leaking it. Calling [`FfiArgSlot::take_ptr`] disarms the guard right as
    /// ownership transfers to the callee.
    pub struct FfiArgSlot<T> {
        slot: core::mem::MaybeUninit<T>,
        armed: bool,
    }

    impl<T> FfiArgSlot<T> {
        /// Initializes an armed argument slot holding `value`.
        #[inline]
        pub fn new(value: T) -> Self {
            Self {
                slot: core::mem::MaybeUninit::new(value),
                armed: true,
            }
        }

        /// Disarms the drop guard and returns a mutable pointer to the inner
        /// `MaybeUninit<T>` slot for transfer into an `extern "C"` trampoline.
        #[inline]
        pub fn take_ptr(&mut self) -> *mut core::mem::MaybeUninit<T> {
            self.armed = false;
            &mut self.slot as *mut core::mem::MaybeUninit<T>
        }
    }

    impl<T> Drop for FfiArgSlot<T> {
        fn drop(&mut self) {
            if self.armed {
                self.armed = false;
                // SAFETY: `self.slot` was initialized in `new` and `take_ptr` was never called.
                unsafe { self.slot.assume_init_drop() };
            }
        }
    }

    /// Autoref specialization probe used by `#[derive(PluginConfig)]` to
    /// delegate to [`crate::ConfigFieldSchema`] when implemented and fall back
    /// to `{}` for opaque runtime handles (such as `Arc<T>`).
    pub struct ConfigFieldSchemaProbe<T: ?Sized>(core::marker::PhantomData<fn() -> T>);

    impl<T: ?Sized> ConfigFieldSchemaProbe<T> {
        /// Creates a new zero-sized schema probe for `T`.
        #[inline]
        pub const fn new() -> Self {
            Self(core::marker::PhantomData)
        }
    }

    impl<T: ?Sized> Default for ConfigFieldSchemaProbe<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Fallback trait for types that do not implement [`crate::ConfigFieldSchema`].
    pub trait ConfigFieldSchemaFallback {
        /// Emits an unconstrained JSON Schema object `{}`.
        fn field_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }

        /// Treats unknown field types as required unless annotated with `#[serde(default)]`.
        fn is_required(&self) -> bool {
            true
        }
    }

    impl<T: ?Sized> ConfigFieldSchemaFallback for &ConfigFieldSchemaProbe<T> {}

    /// Specialized trait preferred via autoref resolution when `T: ConfigFieldSchema`.
    pub trait ConfigFieldSchemaDirect {
        /// Delegates to `<T as ConfigFieldSchema>::field_schema()`.
        fn field_schema(&self) -> serde_json::Value;
        /// Delegates to `<T as ConfigFieldSchema>::is_required()`.
        fn is_required(&self) -> bool;
    }

    impl<T: crate::ConfigFieldSchema> ConfigFieldSchemaDirect for ConfigFieldSchemaProbe<T> {
        fn field_schema(&self) -> serde_json::Value {
            <T as crate::ConfigFieldSchema>::field_schema()
        }

        fn is_required(&self) -> bool {
            <T as crate::ConfigFieldSchema>::is_required()
        }
    }

    /// Normalizes a panic payload into a string diagnostic at the FFI boundary.
    pub fn normalize_panic(payload: &(dyn std::any::Any + Send)) -> String {
        if let Some(msg) = payload.downcast_ref::<&str>() {
            (*msg).to_owned()
        } else if let Some(msg) = payload.downcast_ref::<String>() {
            msg.clone()
        } else {
            "non-string panic payload".to_owned()
        }
    }

    /// Drops a caught panic payload inside `catch_unwind` so a panicking `Drop`
    /// implementation on the payload cannot unwind across an FFI boundary.
    pub fn drop_panic_payload(payload: Box<dyn std::any::Any + Send>) {
        if let Err(secondary) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
        {
            std::mem::forget(secondary);
        }
    }

    /// Normalizes a panic payload into a string diagnostic and safely drops the
    /// payload inside `catch_unwind`.
    pub fn normalize_and_drop_panic(payload: Box<dyn std::any::Any + Send>) -> String {
        let msg = normalize_panic(payload.as_ref());
        drop_panic_payload(payload);
        msg
    }

    /// Runs `PluginConfig::validate` on JSON bytes behind a panic-containment
    /// boundary for `stabby` `cdylib` exports.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn run_stabby_prepare<C>(
        cfg_ptr: *const u8,
        cfg_len: usize,
    ) -> cordis_plugin_abi::stabby_v1::AbiStatus
    where
        C: crate::PluginConfig + serde::de::DeserializeOwned,
    {
        use cordis_plugin_abi::stabby_v1::AbiStatus;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if cfg_len > isize::MAX as usize {
                return AbiStatus::err(
                    "cordis/config-invalid",
                    "plugin config length exceeds isize::MAX",
                );
            }
            if cfg_len > 0 && cfg_ptr.is_null() {
                return AbiStatus::err(
                    "cordis/config-invalid",
                    "null config pointer with non-zero length",
                );
            }
            let bytes = if cfg_len == 0 {
                b"null"
            } else {
                unsafe { std::slice::from_raw_parts(cfg_ptr, cfg_len) }
            };
            let cfg: C = match crate::portable_codec::decode_json(bytes) {
                Ok(c) => c,
                Err(err) => {
                    return AbiStatus::err(
                        "cordis/config-deserialize",
                        format!("failed to deserialize plugin config: {err}"),
                    );
                }
            };
            match cfg.validate() {
                Ok(()) => AbiStatus::Ok,
                Err(err) => AbiStatus::err("cordis/config-invalid", err.to_string()),
            }
        }));
        match result {
            Ok(status) => status,
            Err(payload) => AbiStatus::panicked(normalize_and_drop_panic(payload)),
        }
    }

    /// Runs a plugin's async `apply` body over a `stabby` `AbiHostContext`
    /// returning a host-driven `DynFuture` with full FFI panic containment.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn run_stabby_apply<C, F, Fut>(
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        cfg_ptr: *const u8,
        cfg_len: usize,
        apply_fn: F,
    ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
        'static,
        cordis_plugin_abi::stabby_v1::AbiStatus,
    >
    where
        C: crate::PluginConfig + serde::de::DeserializeOwned,
        F: FnOnce(crate::Context, C) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = crate::PluginResult> + Send + 'static,
    {
        use cordis_plugin_abi::stabby_v1::{AbiStatus, into_status_future};
        let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if cfg_len > isize::MAX as usize {
                return Err(AbiStatus::err(
                    "cordis/config-invalid",
                    "plugin config length exceeds isize::MAX",
                ));
            }
            if cfg_len > 0 && cfg_ptr.is_null() {
                return Err(AbiStatus::err(
                    "cordis/config-invalid",
                    "null config pointer with non-zero length",
                ));
            }
            if cfg_len > crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES {
                return Err(AbiStatus::err(
                    "cordis/payload-too-large",
                    format!(
                        "plugin config payload of {cfg_len} bytes exceeds limit of {} bytes",
                        crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES
                    ),
                ));
            }
            let bytes = if cfg_len == 0 {
                b"null".to_vec()
            } else {
                unsafe { std::slice::from_raw_parts(cfg_ptr, cfg_len) }.to_vec()
            };
            Ok(bytes)
        }));
        let bytes = match setup {
            Ok(Ok(b)) => b,
            Ok(Err(status)) => return into_status_future(async move { status }),
            Err(payload) => {
                let msg = normalize_and_drop_panic(payload);
                return into_status_future(async move { AbiStatus::panicked(msg) });
            }
        };

        let outer = CatchPanicFuture::new(async move {
            let cfg: C = match crate::portable_codec::decode_json(&bytes) {
                Ok(c) => c,
                Err(err) => {
                    return AbiStatus::err(
                        "cordis/config-deserialize",
                        format!("failed to deserialize plugin config: {err}"),
                    );
                }
            };
            if let Err(err) = cfg.validate() {
                return AbiStatus::err(
                    "cordis/config-invalid",
                    format!("plugin config validation failed: {err}"),
                );
            }
            // Keep a cloned `AbiHostContext` alive for the entire duration of
            // `with_host_permission_check` so `host.host_data` cannot be freed
            // even if `apply_fn` drops its `Context` early.
            let _host_keepalive = host.clone();
            // SAFETY: `_host_keepalive` is a live host context from the host
            // bridge and remains alive until after `body` completes.
            let raw_perm_check =
                unsafe { crate::permissions::RawHostPermissionCheck::from_host(&_host_keepalive) };
            let body = async move {
                let sdk_ctx = crate::Context::from_stabby(host);
                match apply_fn(sdk_ctx, cfg).await {
                    Ok(()) => AbiStatus::Ok,
                    Err(err) => AbiStatus::err(
                        err.code.unwrap_or_else(|| "cordis/plugin-error".to_owned()),
                        err.message,
                    ),
                }
            };
            let status = if let Some(check) = raw_perm_check {
                crate::permissions::with_host_permission_check(check, body).await
            } else {
                body.await
            };
            drop(_host_keepalive);
            status
        });

        into_status_future(async move {
            match outer.await {
                Ok(status) => status,
                Err(diagnostic) => AbiStatus::panicked(diagnostic),
            }
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Future adapter that catches panics during `Future::poll` and `Drop` so
    /// panics never unwind across `extern "C"` boundaries.
    pub struct CatchPanicFuture<F>(Option<std::pin::Pin<Box<F>>>);

    #[cfg(not(target_arch = "wasm32"))]
    impl<F> CatchPanicFuture<F> {
        /// Wraps `fut` in a panic-catching future adapter.
        pub fn new(fut: F) -> Self {
            Self(Some(Box::pin(fut)))
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl<F> Drop for CatchPanicFuture<F> {
        fn drop(&mut self) {
            if let Some(fut) = self.0.take()
                && let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(fut)))
            {
                drop_panic_payload(payload);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl<F: std::future::Future> std::future::Future for CatchPanicFuture<F> {
        type Output = Result<F::Output, String>;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let Some(fut) = self.0.as_mut() else {
                return std::task::Poll::Ready(Err(
                    "CatchPanicFuture polled after completion or panic".to_owned(),
                ));
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.as_mut().poll(cx)))
            {
                Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                Ok(std::task::Poll::Ready(val)) => {
                    if let Some(done) = self.0.take()
                        && let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(done)))
                    {
                        drop_panic_payload(payload);
                    }
                    std::task::Poll::Ready(Ok(val))
                }
                Err(payload) => {
                    let msg = normalize_and_drop_panic(payload);
                    if let Some(panicked) = self.0.take()
                        && let Err(drop_payload) = std::panic::catch_unwind(
                            std::panic::AssertUnwindSafe(|| drop(panicked)),
                        )
                    {
                        drop_panic_payload(drop_payload);
                    }
                    std::task::Poll::Ready(Err(msg))
                }
            }
        }
    }
}

/// Heap-allocated `Send` future alias used by generated `#[cordis_service]`
/// object-safe dispatch tables.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Marker trait implemented by `#[cordis_data]` DTOs.
pub trait CordisData:
    Clone + std::fmt::Debug + serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static
{
    /// Canonical schema name for this DTO.
    const SCHEMA_NAME: &'static str;
}

#[cfg(not(target_arch = "wasm32"))]
pub use cordis_plugin_abi::stabby_v1::AbiTypeReport;

/// Const helpers for constructing `stabby::abi::report::TypeReport` descriptors
/// in `#[cordis_data]` and `#[cordis_service]` expansions without custom hashes.
#[cfg(not(target_arch = "wasm32"))]
pub mod abi_report {
    pub use cordis_plugin_abi::stabby_v1::stabby::abi::report::{FieldReport, TyTy, TypeReport};
    use cordis_plugin_abi::stabby_v1::stabby::abi::{IStable, StableLike};
    use cordis_plugin_abi::stabby_v1::stabby::str::Str;

    /// Constructs a `FieldReport` node in a `const` context.
    #[must_use]
    pub const fn field(
        name: &'static str,
        ty: &'static TypeReport,
        next: Option<&'static FieldReport>,
    ) -> FieldReport {
        FieldReport {
            name: Str::new(name),
            ty,
            next_field: StableLike::new(next),
        }
    }

    /// Constructs a struct `TypeReport` in a `const` context.
    #[must_use]
    pub const fn struct_report(
        name: &'static str,
        module: &'static str,
        fields: Option<&'static FieldReport>,
    ) -> TypeReport {
        TypeReport {
            name: Str::new(name),
            module: Str::new(module),
            fields: StableLike::new(fields),
            tyty: TyTy::Struct,
            version: 1,
        }
    }

    /// Constructs a `#[repr(C, u8)]` enum `TypeReport` in a `const` context.
    #[must_use]
    pub const fn enum_report(
        name: &'static str,
        module: &'static str,
        fields: Option<&'static FieldReport>,
    ) -> TypeReport {
        TypeReport {
            name: Str::new(name),
            module: Str::new(module),
            fields: StableLike::new(fields),
            tyty: TyTy::Enum(Str::new("C, u8")),
            version: 1,
        }
    }

    /// Structural ABI report for a borrowed UTF-8 `&str` (`*const u8` + `usize`).
    pub static BORROWED_STR: TypeReport = struct_report(
        "BorrowedStr",
        "cordis_plugin_sdk",
        Some(&field(
            "ptr",
            <*const u8 as IStable>::REPORT,
            Some(&field("len", <usize as IStable>::REPORT, None)),
        )),
    );

    /// Structural ABI report for a borrowed `&[u8]` (`*const u8` + `usize`).
    pub static BORROWED_BYTES: TypeReport = struct_report(
        "BorrowedBytes",
        "cordis_plugin_sdk",
        Some(&field(
            "ptr",
            <*const u8 as IStable>::REPORT,
            Some(&field("len", <usize as IStable>::REPORT, None)),
        )),
    );
}

/// Zero-serialization `#[repr(C)]` ABI transfer adapter used by
/// `#[cordis_service]` vtables so ordinary Rust types (`String`, `Option<T>`,
/// `Result<T, E>`, `PluginError`, primitives, and `#[cordis_data]` types) pass
/// safely across independently compiled `cdylib` boundaries with guaranteed
/// layout stability.
pub trait CordisFfiTransfer: Sized + Send + 'static {
    /// `#[repr(C)]` / `#[repr(C, u8)]` layout-stable wire representation.
    type Abi: Send + 'static;

    /// Structural `stabby` layout report for [`Self::Abi`].
    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport;

    /// Converts a Rust value into its `#[repr(C)]` ABI representation.
    fn into_abi(self) -> Self::Abi;

    /// Reconstructs the Rust value from its `#[repr(C)]` ABI representation.
    fn from_abi(abi: Self::Abi) -> Self;
}

/// `#[repr(C)]` ABI-stable owned UTF-8 string with allocator-affine drop
/// function so strings transferred across independently compiled `cdylib`
/// boundaries are always freed by the allocator that created them.
#[repr(C)]
pub struct AbiOwnedString {
    ptr: *mut u8,
    len: usize,
    cap: usize,
    drop_fn: extern "C" fn(*mut u8, usize, usize),
}

// SAFETY: Owns a heap UTF-8 buffer equivalent to `std::string::String` paired
// with its originating allocator's `drop_fn`.
unsafe impl Send for AbiOwnedString {}
unsafe impl Sync for AbiOwnedString {}

extern "C" fn drop_abi_owned_string(ptr: *mut u8, len: usize, cap: usize) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !ptr.is_null() && cap > 0 && len <= cap && cap <= isize::MAX as usize {
            unsafe {
                drop(String::from_raw_parts(ptr, len, cap));
            }
        }
    })) {
        crate::__private::drop_panic_payload(payload);
    }
}

impl Drop for AbiOwnedString {
    fn drop(&mut self) {
        if !self.ptr.is_null()
            && self.cap > 0
            && self.len <= self.cap
            && self.cap <= isize::MAX as usize
        {
            (self.drop_fn)(self.ptr, self.len, self.cap);
            self.ptr = core::ptr::null_mut();
            self.len = 0;
            self.cap = 0;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
static ABI_OWNED_STRING_REPORT: AbiTypeReport = abi_report::struct_report(
    "AbiOwnedString",
    "cordis_plugin_sdk",
    Some(&abi_report::field(
        "ptr",
        <*mut u8 as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
        Some(&abi_report::field(
            "len",
            <usize as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
            Some(&abi_report::field(
                "cap",
                <usize as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                Some(&abi_report::field(
                    "drop_fn",
                    <extern "C" fn(*mut u8, usize, usize) as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                    None,
                )),
            )),
        )),
    )),
);

impl CordisFfiTransfer for String {
    type Abi = AbiOwnedString;

    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport = &ABI_OWNED_STRING_REPORT;

    fn into_abi(self) -> Self::Abi {
        let mut s = core::mem::ManuallyDrop::new(self);
        AbiOwnedString {
            ptr: s.as_mut_ptr(),
            len: s.len(),
            cap: s.capacity(),
            drop_fn: drop_abi_owned_string,
        }
    }

    fn from_abi(abi: Self::Abi) -> Self {
        let out = if abi.ptr.is_null()
            || abi.len == 0
            || abi.len > abi.cap
            || abi.cap > isize::MAX as usize
        {
            String::new()
        } else {
            let bytes = unsafe { core::slice::from_raw_parts(abi.ptr, abi.len) };
            String::from_utf8_lossy(bytes).into_owned()
        };
        drop(abi);
        out
    }
}

/// `#[repr(C)]` ABI-stable owned vector with allocator-affine drop functions
/// so vectors transferred across independently compiled `cdylib` boundaries
/// are always freed by the allocator that created them.
#[repr(C)]
pub struct AbiOwnedVec<T> {
    ptr: *mut T,
    len: usize,
    cap: usize,
    drop_all_fn: extern "C" fn(*mut T, usize, usize),
    drop_buf_fn: extern "C" fn(*mut T, usize),
}

// SAFETY: Owns a heap `Vec<T>` paired with its originating allocator's drop
// functions.
unsafe impl<T: Send> Send for AbiOwnedVec<T> {}
unsafe impl<T: Sync> Sync for AbiOwnedVec<T> {}

extern "C" fn drop_abi_owned_vec_all<T>(ptr: *mut T, len: usize, cap: usize) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let valid_cap = core::mem::size_of::<T>() == 0
            || cap
                .checked_mul(core::mem::size_of::<T>())
                .is_some_and(|n| n <= isize::MAX as usize);
        if !ptr.is_null() && ptr.is_aligned() && cap > 0 && len <= cap && valid_cap {
            unsafe {
                drop(Vec::from_raw_parts(ptr, len, cap));
            }
        }
    })) {
        crate::__private::drop_panic_payload(payload);
    }
}

extern "C" fn drop_abi_owned_vec_buf<T>(ptr: *mut T, cap: usize) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let valid_cap = core::mem::size_of::<T>() == 0
            || cap
                .checked_mul(core::mem::size_of::<T>())
                .is_some_and(|n| n <= isize::MAX as usize);
        if !ptr.is_null() && ptr.is_aligned() && cap > 0 && valid_cap {
            unsafe {
                // `len = 0` frees only the backing allocation without dropping
                // elements that were already moved out by `from_abi`.
                drop(Vec::from_raw_parts(ptr, 0, cap));
            }
        }
    })) {
        crate::__private::drop_panic_payload(payload);
    }
}

impl<T> Drop for AbiOwnedVec<T> {
    fn drop(&mut self) {
        let valid_cap = core::mem::size_of::<T>() == 0
            || self
                .cap
                .checked_mul(core::mem::size_of::<T>())
                .is_some_and(|n| n <= isize::MAX as usize);
        if !self.ptr.is_null()
            && self.ptr.is_aligned()
            && self.cap > 0
            && self.len <= self.cap
            && valid_cap
        {
            (self.drop_all_fn)(self.ptr, self.len, self.cap);
            self.ptr = core::ptr::null_mut();
            self.len = 0;
            self.cap = 0;
        }
    }
}

impl<T: CordisFfiTransfer> CordisFfiTransfer for Vec<T> {
    type Abi = AbiOwnedVec<T::Abi>;

    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport = &const {
        abi_report::struct_report(
            "AbiOwnedVec",
            "cordis_plugin_sdk",
            Some(&const {
                abi_report::field(
                    "elem",
                    T::ABI_REPORT,
                    Some(&const {
                        abi_report::field(
                            "len",
                            <usize as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                            Some(&const {
                                abi_report::field(
                                    "cap",
                                    <usize as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                                    Some(&const {
                                        abi_report::field(
                                            "drop_all_fn",
                                            <extern "C" fn(*mut core::ffi::c_void, usize, usize) as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                                            Some(&const {
                                                abi_report::field(
                                                    "drop_buf_fn",
                                                    <extern "C" fn(*mut core::ffi::c_void, usize) as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                                                    None,
                                                )
                                            }),
                                        )
                                    }),
                                )
                            }),
                        )
                    }),
                )
            }),
        )
    };

    fn into_abi(self) -> Self::Abi {
        let converted: Vec<T::Abi> = self.into_iter().map(T::into_abi).collect();
        let mut v = core::mem::ManuallyDrop::new(converted);
        AbiOwnedVec {
            ptr: v.as_mut_ptr(),
            len: v.len(),
            cap: v.capacity(),
            drop_all_fn: drop_abi_owned_vec_all::<T::Abi>,
            drop_buf_fn: drop_abi_owned_vec_buf::<T::Abi>,
        }
    }

    fn from_abi(abi: Self::Abi) -> Self {
        let abi = core::mem::ManuallyDrop::new(abi);
        let valid_cap = core::mem::size_of::<T::Abi>() == 0
            || abi
                .cap
                .checked_mul(core::mem::size_of::<T::Abi>())
                .is_some_and(|n| n <= isize::MAX as usize);
        if abi.ptr.is_null()
            || !abi.ptr.is_aligned()
            || abi.len > abi.cap
            || !valid_cap
        {
            return Vec::new();
        }
        struct VecUnwindGuard<U> {
            ptr: *mut U,
            len: usize,
            cap: usize,
            read_so_far: usize,
            drop_buf_fn: extern "C" fn(*mut U, usize),
        }
        impl<U> Drop for VecUnwindGuard<U> {
            fn drop(&mut self) {
                for idx in self.read_so_far..self.len {
                    unsafe { core::ptr::drop_in_place(self.ptr.add(idx)) };
                }
                if self.cap > 0 {
                    (self.drop_buf_fn)(self.ptr, self.cap);
                }
            }
        }
        let mut guard = VecUnwindGuard {
            ptr: abi.ptr,
            len: abi.len,
            cap: abi.cap,
            read_so_far: 0,
            drop_buf_fn: abi.drop_buf_fn,
        };
        let mut out = Vec::with_capacity(abi.len);
        for i in 0..abi.len {
            let elem = unsafe { core::ptr::read(abi.ptr.add(i)) };
            guard.read_so_far = i + 1;
            out.push(T::from_abi(elem));
        }
        drop(guard);
        out
    }
}

/// `#[repr(C, u8)]` ABI-stable `Option<T>`.
#[repr(C, u8)]
pub enum AbiOption<T> {
    /// Absent value.
    None,
    /// Present value.
    Some(T),
}

impl<T: CordisFfiTransfer> CordisFfiTransfer for Option<T> {
    type Abi = AbiOption<T::Abi>;

    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport = &const {
        abi_report::enum_report(
            "AbiOption",
            "cordis_plugin_sdk",
            Some(&const { abi_report::field("Some", T::ABI_REPORT, None) }),
        )
    };

    fn into_abi(self) -> Self::Abi {
        match self {
            Some(v) => AbiOption::Some(v.into_abi()),
            None => AbiOption::None,
        }
    }

    fn from_abi(abi: Self::Abi) -> Self {
        match abi {
            AbiOption::Some(v) => Some(T::from_abi(v)),
            AbiOption::None => None,
        }
    }
}

/// `#[repr(C, u8)]` ABI-stable `Result<T, E>`.
#[repr(C, u8)]
pub enum AbiResult<T, E> {
    /// Success value.
    Ok(T),
    /// Error value.
    Err(E),
}

impl<T: CordisFfiTransfer, E: CordisFfiTransfer> CordisFfiTransfer for Result<T, E> {
    type Abi = AbiResult<T::Abi, E::Abi>;

    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport = &const {
        abi_report::enum_report(
            "AbiResult",
            "cordis_plugin_sdk",
            Some(&const {
                abi_report::field(
                    "Ok",
                    T::ABI_REPORT,
                    Some(&const { abi_report::field("Err", E::ABI_REPORT, None) }),
                )
            }),
        )
    };

    fn into_abi(self) -> Self::Abi {
        match self {
            Ok(v) => AbiResult::Ok(v.into_abi()),
            Err(e) => AbiResult::Err(e.into_abi()),
        }
    }

    fn from_abi(abi: Self::Abi) -> Self {
        match abi {
            AbiResult::Ok(v) => Ok(T::from_abi(v)),
            AbiResult::Err(e) => Err(E::from_abi(e)),
        }
    }
}

/// `#[repr(C)]` ABI-stable [`PluginError`].
#[repr(C)]
pub struct AbiPluginError {
    code: AbiOption<AbiOwnedString>,
    message: AbiOwnedString,
}

#[cfg(not(target_arch = "wasm32"))]
static ABI_PLUGIN_ERROR_REPORT: AbiTypeReport = abi_report::struct_report(
    "AbiPluginError",
    "cordis_plugin_sdk",
    Some(&abi_report::field(
        "code",
        <Option<String> as CordisFfiTransfer>::ABI_REPORT,
        Some(&abi_report::field(
            "message",
            <String as CordisFfiTransfer>::ABI_REPORT,
            None,
        )),
    )),
);

impl CordisFfiTransfer for PluginError {
    type Abi = AbiPluginError;

    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport = &ABI_PLUGIN_ERROR_REPORT;

    fn into_abi(self) -> Self::Abi {
        AbiPluginError {
            code: self.code.into_abi(),
            message: self.message.into_abi(),
        }
    }

    fn from_abi(abi: Self::Abi) -> Self {
        PluginError {
            code: Option::<String>::from_abi(abi.code),
            message: String::from_abi(abi.message),
        }
    }
}

macro_rules! impl_identity_ffi_transfer {
    ($($ty:ty),* $(,)?) => {
        $(
            impl CordisFfiTransfer for $ty {
                type Abi = Self;
                #[cfg(not(target_arch = "wasm32"))]
                const ABI_REPORT: &'static AbiTypeReport =
                    <Self as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT;
                #[inline]
                fn into_abi(self) -> Self::Abi { self }
                #[inline]
                fn from_abi(abi: Self::Abi) -> Self { abi }
            }
        )*
    };
}

impl_identity_ffi_transfer!(
    (),
    bool,
    i8,
    i16,
    i32,
    i64,
    isize,
    u8,
    u16,
    u32,
    u64,
    usize,
    f32,
    f64,
);

/// Marker trait implemented by `#[cordis_service]` generated service wrappers,
/// supporting both direct static resolution and zero-serialization FFI bridging
/// across `stabby` `cdylib` boundaries.
pub trait CordisServiceContract: Service + Clone + Send + Sync + 'static {
    /// Canonical Cordis service slot name.
    const SERVICE_NAME: &'static str;

    /// Structural `stabby` layout report describing this service's native ABI
    /// vtable and every argument/return DTO layout.
    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport;

    /// Converts this service handle into a raw zero-serialization FFI endpoint
    /// pointer and destructor for publication into the host `NativeAbiTable`.
    #[cfg(not(target_arch = "wasm32"))]
    fn into_native_endpoint(
        self,
    ) -> (
        *mut core::ffi::c_void,
        extern "C" fn(*mut core::ffi::c_void),
    );

    /// Reconstructs a zero-serialization service client from a raw FFI endpoint
    /// pointer obtained from the host `NativeAbiTable`.
    ///
    /// # Safety
    /// `ptr` must have been produced by `into_native_endpoint` for a service
    /// with a compatible `ABI_REPORT` and must remain live while cloned.
    #[cfg(not(target_arch = "wasm32"))]
    unsafe fn from_native_endpoint(lease: cordis_plugin_abi::stabby_v1::AbiNativeServiceLease) -> Self;
}

/// Service publication or lookup failure surfaced on [`Context`].
#[derive(Debug, Error)]
pub enum ServiceError {
    /// Publishing a service into the current slot failed.
    #[error(transparent)]
    Publish(#[from] ServicePublishError),
    /// Looking up a service in the current realm failed.
    #[error(transparent)]
    Lookup(#[from] ServiceLookupError),
    /// Host FFI service operation failed with a non-OK ABI status code.
    #[error("host service operation failed with ABI status {status}")]
    Host {
        /// Numeric ABI status code returned by the host.
        status: i32,
    },
    /// Bridging a statically published service into the native ABI table failed.
    #[error("native service bridge failed: {0}")]
    Bridge(String),
}

impl From<ServiceError> for PluginError {
    fn from(err: ServiceError) -> Self {
        Self::with_code("cordis/service", err.to_string())
    }
}

impl From<ServicePublishError> for PluginError {
    fn from(err: ServicePublishError) -> Self {
        Self::with_code("cordis/service-publish", err.to_string())
    }
}

impl From<ServiceLookupError> for PluginError {
    fn from(err: ServiceLookupError) -> Self {
        Self::with_code("cordis/service-lookup", err.to_string())
    }
}

/// Configuration validation error returned during [`Plugin::prepare`] before
/// any runtime or lifecycle state is admitted.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// A configuration field failed validation.
    #[error("invalid config field `{field}`: {message}")]
    Field {
        /// Name of the invalid field.
        field: String,
        /// Reason validation failed.
        message: String,
    },
    /// General configuration validation failure.
    #[error("invalid plugin config: {0}")]
    Invalid(String),
}

impl ConfigError {
    /// Creates a general configuration validation error.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    /// Creates a field-specific configuration validation error.
    pub fn field(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Field {
            field: field.into(),
            message: message.into(),
        }
    }
}

/// Typed plugin configuration trait validated synchronously during
/// [`Plugin::prepare`] before lifecycle admission.
pub trait PluginConfig: Clone + Send + Sync + 'static {
    /// Validates the configuration before the plugin enters lifecycle
    /// admission. The default implementation accepts all values.
    fn validate(&self) -> Result<(), ConfigError> {
        Ok(())
    }

    /// Returns a JSON Schema Draft 2020-12 descriptor for this configuration
    /// type. Derived automatically by `#[derive(PluginConfig)]`.
    fn json_schema() -> serde_json::Value {
        serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
        })
    }
}

impl PluginConfig for () {
    fn json_schema() -> serde_json::Value {
        serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "null",
        })
    }
}
impl PluginConfig for serde_json::Value {}

/// Structured runtime error returned by a plugin's `apply` function.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct PluginError {
    /// Optional machine-readable error code.
    pub code: Option<String>,
    /// Human-readable error message.
    pub message: String,
}

impl PluginError {
    /// Creates a plugin error with a human-readable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    /// Creates a plugin error with both a machine-readable code and a message.
    pub fn with_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            message: message.into(),
        }
    }

    /// Creates a structured permission-denied error (`cordis/permission-denied`).
    pub fn permission_denied(
        permission_id: impl AsRef<str>,
        message: impl Into<String>,
    ) -> Self {
        let msg = message.into();
        let detail = if msg.is_empty() {
            format!("permission denied: {}", permission_id.as_ref())
        } else {
            msg
        };
        Self::with_code("cordis/permission-denied", detail)
    }
}

impl From<String> for PluginError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for PluginError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl From<ConfigError> for PluginError {
    fn from(err: ConfigError) -> Self {
        Self::with_code("cordis/config-invalid", err.to_string())
    }
}

impl From<std::io::Error> for PluginError {
    fn from(err: std::io::Error) -> Self {
        Self::with_code("cordis/io", err.to_string())
    }
}

impl From<EffectRegistrationError> for PluginError {
    fn from(err: EffectRegistrationError) -> Self {
        Self::with_code("cordis/effect-registration", err.to_string())
    }
}

impl From<ListenerRegistrationError> for PluginError {
    fn from(err: ListenerRegistrationError) -> Self {
        Self::with_code("cordis/event-registration", err.to_string())
    }
}

impl From<DispatchError> for PluginError {
    fn from(err: DispatchError) -> Self {
        Self::with_code("cordis/event-dispatch", err.to_string())
    }
}

impl From<cordis_core::event::InvocationFailure> for PluginError {
    fn from(err: cordis_core::event::InvocationFailure) -> Self {
        Self::with_code("cordis/event-invocation", err.to_string())
    }
}

/// Convenience result alias for plugin entrypoints.
pub type PluginResult<T = ()> = Result<T, PluginError>;

#[derive(Debug, Default)]
struct TaskScopeState {
    closing: bool,
    active_tasks: usize,
}

struct TaskScopeInner {
    state: Mutex<TaskScopeState>,
    cancel_notify: Notify,
    drain_notify: Notify,
}

impl TaskScopeInner {
    fn new() -> Self {
        Self {
            state: Mutex::new(TaskScopeState::default()),
            cancel_notify: Notify::new(),
            drain_notify: Notify::new(),
        }
    }

    fn try_enter(self: &Arc<Self>) -> Option<TaskGuard> {
        let mut state = self.state.lock();
        if state.closing {
            return None;
        }
        state.active_tasks += 1;
        Some(TaskGuard {
            inner: Some(Arc::clone(self)),
        })
    }

    async fn close_and_drain(&self) {
        {
            let mut state = self.state.lock();
            state.closing = true;
        }
        self.cancel_notify.notify_waiters();

        loop {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().active_tasks == 0 {
                break;
            }
            notified.await;
        }
    }
}

struct TaskGuard {
    inner: Option<Arc<TaskScopeInner>>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let drained = {
                let mut state = inner.state.lock();
                state.active_tasks = state.active_tasks.saturating_sub(1);
                state.active_tasks == 0
            };
            if drained {
                inner.drain_notify.notify_waiters();
            }
        }
    }
}

/// Handle to a generation-owned background task spawned via
/// [`Context::spawn_task`].
pub struct TaskHandle<T> {
    result_rx: oneshot::Receiver<Option<T>>,
    join: Option<JoinHandle<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    stabby_abort: Option<(Arc<std::sync::atomic::AtomicBool>, Arc<Notify>)>,
}

impl<T> TaskHandle<T> {
    /// Awaits the task result, returning `None` if the task was cancelled
    /// because the owning plugin generation disposed, updated, restarted, or
    /// was explicitly aborted via [`TaskHandle::abort`].
    pub async fn join(self) -> Option<T> {
        if let Some(join) = self.join {
            let _ = join.await;
        }
        self.result_rx.await.ok().flatten()
    }

    /// Explicitly aborts the background task early.
    ///
    /// On the static `Core` backend this aborts the underlying Tokio
    /// `JoinHandle`. On the dynamic `Stabby` (`cdylib`) backend this signals
    /// cooperative cancellation so the host-spawned future drops at its next
    /// poll point and [`TaskHandle::join`] resolves to `None`.
    pub fn abort(&self) {
        if let Some(join) = &self.join {
            join.abort();
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((flag, notify)) = &self.stabby_abort {
            flag.store(true, std::sync::atomic::Ordering::Release);
            notify.notify_waiters();
        }
    }
}

#[derive(Clone)]
enum ContextBackend {
    Core {
        inner: cordis_core::Context,
        tasks: Arc<TaskScopeInner>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby(cordis_plugin_abi::stabby_v1::AbiHostContext),
}

/// Unified Cordis plugin execution context.
///
/// Wraps either a real `cordis_core::Context` generation (static build) or an
/// FFI-safe host bridge (`stabby` `cdylib` build) so identical plugin code
/// runs across static and dynamic targets without modification.
#[derive(Clone)]
pub struct Context {
    backend: ContextBackend,
}

impl Context {
    /// Wraps a `cordis_core::Context` and attaches a generation-owned task
    /// drain effect to it.
    pub fn from_core(inner: cordis_core::Context) -> Self {
        let tasks = Arc::new(TaskScopeInner::new());
        let drain_tasks = Arc::clone(&tasks);
        if inner
            .effect(move || async move {
                drain_tasks.close_and_drain().await;
                Ok::<(), std::convert::Infallible>(())
            })
            .is_err()
        {
            tasks.state.lock().closing = true;
        }
        Self {
            backend: ContextBackend::Core { inner, tasks },
        }
    }

    /// Wraps an FFI-safe `stabby` [`AbiHostContext`](cordis_plugin_abi::stabby_v1::AbiHostContext)
    /// provided by `StabbyExecutor`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_stabby(host: cordis_plugin_abi::stabby_v1::AbiHostContext) -> Self {
        Self {
            backend: ContextBackend::Stabby(host),
        }
    }

    fn core_parts(&self) -> (&cordis_core::Context, &Arc<TaskScopeInner>) {
        match &self.backend {
            ContextBackend::Core { inner, tasks } => (inner, tasks),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(_) => {
                panic!("this operation requires a static core Context backend")
            }
        }
    }

    /// Returns a reference to the underlying `cordis_core::Context` (static
    /// target).
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn inner(&self) -> &cordis_core::Context {
        self.core_parts().0
    }

    /// Registers an asynchronous cleanup callback tied to this plugin
    /// generation (alias for [`Context::effect`], aligned with JS Cordis
    /// `ctx.on('dispose', ...)`).
    pub fn on_dispose<F, Fut>(
        &self,
        cleanup: F,
    ) -> Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.effect(cleanup)
    }

    /// Registers a synchronous cleanup callback tied to this plugin generation
    /// (alias for [`Context::effect_sync`]).
    pub fn on_dispose_sync<F>(
        &self,
        cleanup: F,
    ) -> Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() + Send + 'static,
    {
        self.effect_sync(cleanup)
    }

    /// Returns the canonical plugin ID of the active service caller, if
    /// invoked inside a caller-attributed service call.
    pub fn caller_plugin_id(&self) -> Option<String> {
        match &self.backend {
            ContextBackend::Core { .. } => crate::permissions::current_caller_plugin_id(),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let vtable = unsafe { host_vtable(host) }?;
                match (vtable.caller_plugin_id)(host.host_data) {
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } => {
                        String::from_utf8(payload.as_slice().to_vec())
                            .ok()
                            .filter(|id| !id.is_empty())
                    }
                    _ => None,
                }
            }
        }
    }

    /// Returns `true` if the active service caller has been granted
    /// `permission_id` (Android-style third-party permission check).
    ///
    /// Fails closed (`false`) if called outside a caller-attributed context.
    pub fn caller_has_permission(&self, permission_id: &str) -> bool {
        match &self.backend {
            ContextBackend::Core { .. } => {
                crate::permissions::current_caller_has_permission(permission_id)
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return false;
                };
                (vtable.caller_has_permission)(
                    host.host_data,
                    permission_id.as_ptr(),
                    permission_id.len(),
                ) == 1
            }
        }
    }

    /// Asserts that the active service caller holds `permission_id`, returning
    /// a `cordis/permission-denied` [`PluginError`] otherwise.
    pub fn require_caller_permission(&self, permission_id: &str) -> PluginResult {
        if self.caller_has_permission(permission_id) {
            Ok(())
        } else {
            let caller = self
                .caller_plugin_id()
                .unwrap_or_else(|| "<anonymous>".to_owned());
            Err(PluginError::permission_denied(
                permission_id,
                format!("caller `{caller}` lacks required permission `{permission_id}`"),
            ))
        }
    }

    fn container_dir_path(
        &self,
        kind: ContainerDirKind,
        perm_id: &str,
        label: &str,
    ) -> PluginResult<std::path::PathBuf> {
        match &self.backend {
            ContextBackend::Core { .. } => {
                if let Some(dir) = crate::permissions::current_container_dir(kind) {
                    return Ok(dir);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if let Some(vtable) = unsafe { host_vtable(host) } {
                    let kind_tag = match kind {
                        ContainerDirKind::Data => 0u8,
                        ContainerDirKind::Cache => 1u8,
                        ContainerDirKind::Tmp => 2u8,
                    };
                    if let cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } =
                        (vtable.container_dir)(host.host_data, kind_tag)
                        && let Ok(s) = std::str::from_utf8(payload.as_slice())
                        && !s.is_empty()
                    {
                        return Ok(std::path::PathBuf::from(s));
                    }
                }
            }
        }
        Err(PluginError::permission_denied(
            perm_id,
            format!("scoped container {label} is not mounted for this plugin context"),
        ))
    }

    /// Returns the plugin's scoped persistent data directory (`data_dir`).
    pub fn data_dir(&self) -> PluginResult<std::path::PathBuf> {
        self.container_dir_path(ContainerDirKind::Data, "fs:data_dir", "data_dir")
    }

    /// Returns the plugin's scoped regenerable cache directory (`cache_dir`).
    pub fn cache_dir(&self) -> PluginResult<std::path::PathBuf> {
        self.container_dir_path(ContainerDirKind::Cache, "fs:cache_dir", "cache_dir")
    }

    /// Returns the plugin's scoped ephemeral temporary directory (`tmp_dir`).
    pub fn tmp_dir(&self) -> PluginResult<std::path::PathBuf> {
        self.container_dir_path(ContainerDirKind::Tmp, "fs:tmp_dir", "tmp_dir")
    }

    /// Registers an asynchronous cleanup callback tied to this plugin
    /// generation.
    ///
    /// Under the `Stabby` (`cdylib`) backend, teardown ownership lives in the
    /// host `Fiber` generation's effect journal; the returned
    /// [`EffectRegistration`] is a detached placeholder handle (calling
    /// `.cancel()` on it does not unregister the host-owned effect, which runs
    /// deterministically when the generation disposes).
    pub fn effect<F, Fut>(&self, cleanup: F) -> Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        match &self.backend {
            ContextBackend::Core { inner, .. } => inner.effect(move || async move {
                cleanup().await;
                Ok::<(), std::convert::Infallible>(())
            }),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(EffectRegistrationError::InactiveContext);
                };
                extern "C" fn run_async_cleanup<F, Fut>(
                    data: *mut core::ffi::c_void,
                ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
                    'static,
                    cordis_plugin_abi::stabby_v1::AbiStatus,
                >
                where
                    F: FnOnce() -> Fut + Send + 'static,
                    Fut: Future<Output = ()> + Send + 'static,
                {
                    use cordis_plugin_abi::stabby_v1::{AbiStatus, into_status_future};
                    let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if data.is_null() {
                            return None;
                        }
                        let slot = unsafe { &mut *(data as *mut Option<F>) };
                        slot.take().map(|f| f())
                    }));
                    match setup {
                        Ok(Some(fut)) => {
                            let caught = crate::__private::CatchPanicFuture::new(fut);
                            into_status_future(async move {
                                match caught.await {
                                    Ok(()) => AbiStatus::Ok,
                                    Err(diag) => AbiStatus::panicked(diag),
                                }
                            })
                        }
                        Ok(None) => into_status_future(async { AbiStatus::Ok }),
                        Err(payload) => {
                            let diag = crate::__private::normalize_and_drop_panic(payload);
                            into_status_future(async move { AbiStatus::panicked(diag) })
                        }
                    }
                }
                extern "C" fn drop_async_cleanup<F>(data: *mut core::ffi::c_void) {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !data.is_null() {
                                unsafe { drop(Box::from_raw(data as *mut Option<F>)) };
                            }
                        }))
                    {
                        crate::__private::drop_panic_payload(payload);
                    }
                }
                let raw = Box::into_raw(Box::new(Some(cleanup))) as *mut core::ffi::c_void;
                let status = (vtable.register_async_effect)(
                    host.host_data,
                    run_async_cleanup::<F, Fut>,
                    raw,
                    drop_async_cleanup::<F>,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    Ok(cordis_core::Context::new()
                        .effect_sync(|| Ok::<(), std::convert::Infallible>(()))
                        .expect("fresh root context accepts effect"))
                } else {
                    Err(EffectRegistrationError::InactiveContext)
                }
            }
        }
    }

    /// Registers a synchronous cleanup callback tied to this plugin generation.
    ///
    /// Under the `Stabby` (`cdylib`) backend, teardown ownership lives in the
    /// host `Fiber` generation's effect journal; the returned
    /// [`EffectRegistration`] is a detached placeholder handle (calling
    /// `.cancel()` on it does not unregister the host-owned effect, which runs
    /// deterministically when the generation disposes).
    pub fn effect_sync<F>(&self, cleanup: F) -> Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() + Send + 'static,
    {
        match &self.backend {
            ContextBackend::Core { inner, .. } => inner.effect_sync(move || {
                cleanup();
                Ok::<(), std::convert::Infallible>(())
            }),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(EffectRegistrationError::InactiveContext);
                };
                extern "C" fn run_cleanup<F: FnOnce() + Send + 'static>(
                    data: *mut core::ffi::c_void,
                ) {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !data.is_null() {
                                let slot = unsafe { &mut *(data as *mut Option<F>) };
                                if let Some(f) = slot.take() {
                                    f();
                                }
                            }
                        }))
                    {
                        crate::__private::drop_panic_payload(payload);
                    }
                }
                extern "C" fn drop_cleanup<F>(data: *mut core::ffi::c_void) {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !data.is_null() {
                                unsafe { drop(Box::from_raw(data as *mut Option<F>)) };
                            }
                        }))
                    {
                        crate::__private::drop_panic_payload(payload);
                    }
                }
                let raw = Box::into_raw(Box::new(Some(cleanup))) as *mut core::ffi::c_void;
                // Ownership of `raw` transfers unconditionally into
                // `register_effect` (the host invokes `drop_cleanup(raw)` on
                // error or after running `run_cleanup`), so we must NOT drop
                // `raw` here on non-OK status.
                let status = (vtable.register_effect)(
                    host.host_data,
                    run_cleanup::<F>,
                    raw,
                    drop_cleanup::<F>,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    // Return a lightweight no-op handle; teardown ownership lives
                    // in the host Fiber generation's Effect journal.
                    Ok(cordis_core::Context::new()
                        .effect_sync(|| Ok::<(), std::convert::Infallible>(()))
                        .expect("fresh root context accepts effect"))
                } else {
                    Err(EffectRegistrationError::InactiveContext)
                }
            }
        }
    }

    /// Spawns a generation-owned background task on the host Tokio runtime.
    ///
    /// When the plugin generation disposes, restarts, updates, or era-swaps,
    /// the task is deterministically cancelled and dropped before teardown
    /// completes.
    pub fn spawn_task<F, T>(&self, future: F) -> Option<TaskHandle<T>>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        match &self.backend {
            ContextBackend::Core { tasks, .. } => {
                let guard = tasks.try_enter()?;
                let scope = Arc::clone(tasks);
                let (tx, rx) = oneshot::channel();

                let join = tokio::spawn(async move {
                    let _guard = guard;
                    let cancelled = scope.cancel_notify.notified();
                    tokio::pin!(cancelled);
                    cancelled.as_mut().enable();
                    if scope.state.lock().closing {
                        let _ = tx.send(None);
                        return;
                    }
                    let out = tokio::select! {
                        biased;
                        _ = &mut cancelled => None,
                        val = future => Some(val),
                    };
                    let _ = tx.send(out);
                });

                Some(TaskHandle {
                    result_rx: rx,
                    join: Some(join),
                    #[cfg(not(target_arch = "wasm32"))]
                    stabby_abort: None,
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let vtable = unsafe { host_vtable(host) }?;
                let (tx, rx) = oneshot::channel();
                let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let abort_notify = Arc::new(Notify::new());
                let task_abort_flag = Arc::clone(&abort_flag);
                let task_abort_notify = Arc::clone(&abort_notify);
                let caught = crate::__private::CatchPanicFuture::new(async move {
                    let val = future.await;
                    let _ = tx.send(Some(val));
                });
                let dyn_fut = cordis_plugin_abi::stabby_v1::into_status_future(async move {
                    let cancelled = task_abort_notify.notified();
                    tokio::pin!(cancelled);
                    cancelled.as_mut().enable();
                    if task_abort_flag.load(std::sync::atomic::Ordering::Acquire) {
                        return cordis_plugin_abi::stabby_v1::AbiStatus::Ok;
                    }
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => cordis_plugin_abi::stabby_v1::AbiStatus::Ok,
                        res = caught => match res {
                            Ok(()) => cordis_plugin_abi::stabby_v1::AbiStatus::Ok,
                            Err(diag) => cordis_plugin_abi::stabby_v1::AbiStatus::panicked(diag),
                        }
                    }
                });
                let status = (vtable.spawn_task)(host.host_data, dyn_fut);
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    Some(TaskHandle {
                        result_rx: rx,
                        join: None,
                        stabby_abort: Some((abort_flag, abort_notify)),
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Publishes a typed `#[cordis_service]` into this context's active service
    /// realm for the current generation.
    ///
    /// Automatically bridges into the `NativeAbi` zero-serialization lane when
    /// running under `StabbyExecutor` or when `install_native_bridge` is
    /// mounted on the runtime, enabling seamless static ↔ `.so` ↔ `.so`
    /// interop.
    ///
    /// Under the `Stabby` (`cdylib`) backend, publication ownership lives in
    /// the host `Fiber` generation's service journal; the returned
    /// [`ServicePublication`] is a detached placeholder handle (calling
    /// `.remove()` or `.set()` on it does not mutate the host-owned service
    /// slot, which is deterministically withdrawn when the generation disposes).
    pub fn provide<S: CordisServiceContract>(
        &self,
        service: S,
    ) -> Result<ServicePublication<S>, ServiceError> {
        match &self.backend {
            ContextBackend::Core { inner, .. } => {
                #[cfg(not(target_arch = "wasm32"))]
                let bridged = service.clone();
                let publication = inner.provide(Arc::new(service))?;
                #[cfg(not(target_arch = "wasm32"))]
                if let Ok(bridge) =
                    inner.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let (ptr, drop_fn) = bridged.into_native_endpoint();
                    // `provide_native` takes ownership of `(ptr, drop_fn)` and
                    // drops it on error.
                    if let Err(err) = bridge.ops().provide_native(
                        inner,
                        S::SERVICE_NAME,
                        S::ABI_REPORT,
                        ptr,
                        drop_fn,
                        None,
                    ) {
                        let _ = publication.remove();
                        return Err(ServiceError::Bridge(err));
                    }
                }
                Ok(publication)
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let dummy = service.clone();
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(ServiceError::Host {
                        status: cordis_plugin_abi::c_abi_v1::STATUS_INVALID_ARGUMENT,
                    });
                };
                let (ptr, drop_fn) = if let Some(check) =
                    unsafe { crate::permissions::RawHostPermissionCheck::from_host(host) }
                {
                    crate::permissions::with_host_permission_check_sync(check, || {
                        service.into_native_endpoint()
                    })
                } else {
                    service.into_native_endpoint()
                };
                // Ownership of `(ptr, drop_fn)` transfers unconditionally into
                // `provide_native_service` (which invokes `drop_fn(ptr)` on failure).
                let status = (vtable.provide_native_service)(
                    host.host_data,
                    S::SERVICE_NAME.as_ptr(),
                    S::SERVICE_NAME.len(),
                    S::ABI_REPORT as *const AbiTypeReport,
                    ptr,
                    drop_fn,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    Ok(cordis_core::Context::new()
                        .provide(Arc::new(dummy))
                        .expect("fresh root context accepts publication"))
                } else {
                    Err(ServiceError::Host { status })
                }
            }
        }
    }

    /// Resolves a live service occurrence from this context's active service
    /// realm, failing deterministically if unavailable or stale.
    pub fn service<S: CordisServiceContract>(&self) -> Result<Arc<S>, ServiceError> {
        match &self.backend {
            ContextBackend::Core { inner, .. } => {
                if let Some(svc) = self.try_service::<S>() {
                    Ok(svc)
                } else {
                    Ok(inner.try_service::<S>()?)
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(ServiceError::Host {
                        status: cordis_plugin_abi::c_abi_v1::STATUS_INVALID_ARGUMENT,
                    });
                };
                let mut out_lease = cordis_plugin_abi::stabby_v1::AbiNativeServiceLease::EMPTY;
                let status = (vtable.lookup_native_service)(
                    host.host_data,
                    S::SERVICE_NAME.as_ptr(),
                    S::SERVICE_NAME.len(),
                    S::ABI_REPORT as *const AbiTypeReport,
                    &mut out_lease,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    if !out_lease.endpoint_ptr.is_null() {
                        Ok(Arc::new(unsafe { S::from_native_endpoint(out_lease) }))
                    } else {
                        Err(ServiceError::Host {
                            status: cordis_plugin_abi::c_abi_v1::STATUS_INTERNAL_ERROR,
                        })
                    }
                } else if status == cordis_plugin_abi::c_abi_v1::STATUS_UNAVAILABLE {
                    match cordis_core::Context::new().try_service::<S>() {
                        Err(err) => Err(ServiceError::Lookup(err)),
                        Ok(_) => unreachable!("fresh root context lacks service"),
                    }
                } else {
                    Err(ServiceError::Host { status })
                }
            }
        }
    }

    /// Attempts to resolve a live service occurrence, returning `None` if
    /// unavailable.
    pub fn try_service<S: CordisServiceContract>(&self) -> Option<Arc<S>> {
        match &self.backend {
            ContextBackend::Core { inner, .. } => {
                if let Ok(svc) = inner.try_service::<S>() {
                    return Some(svc);
                }
                #[cfg(not(target_arch = "wasm32"))]
                if let Ok(bridge) =
                    inner.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    && let Ok(lease) =
                        bridge
                            .ops()
                            .lookup_native(inner, S::SERVICE_NAME, S::ABI_REPORT)
                    && !lease.endpoint_ptr.is_null()
                {
                    return Some(Arc::new(unsafe { S::from_native_endpoint(lease) }));
                }
                None
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let vtable = unsafe { host_vtable(host) }?;
                let mut out_lease = cordis_plugin_abi::stabby_v1::AbiNativeServiceLease::EMPTY;
                let status = (vtable.lookup_native_service)(
                    host.host_data,
                    S::SERVICE_NAME.as_ptr(),
                    S::SERVICE_NAME.len(),
                    S::ABI_REPORT as *const AbiTypeReport,
                    &mut out_lease,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK && !out_lease.endpoint_ptr.is_null() {
                    Some(Arc::new(unsafe { S::from_native_endpoint(out_lease) }))
                } else {
                    // `out_lease` implements `Drop` and releases any host lease handle automatically.
                    None
                }
            }
        }
    }

    /// Allocates a new isolated [`ServiceRealm`] on the runtime.
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn new_service_realm(&self) -> ServiceRealm {
        self.core_parts().0.new_service_realm()
    }

    /// Returns a derived context with an isolated realm for `service_name`.
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn with_isolated_service(&self, service_name: &str) -> Self {
        let (inner, tasks) = self.core_parts();
        Self {
            backend: ContextBackend::Core {
                inner: inner.with_isolated_service(service_name),
                tasks: Arc::clone(tasks),
            },
        }
    }

    /// Returns a derived context bound to explicit `ServiceRealm` overrides.
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn with_service_realms<I, K>(
        &self,
        realms: I,
    ) -> Result<Self, cordis_core::service::RealmMappingError>
    where
        I: IntoIterator<Item = (K, ServiceRealm)>,
        K: Into<String>,
    {
        let (inner, tasks) = self.core_parts();
        Ok(Self {
            backend: ContextBackend::Core {
                inner: inner.with_service_realms(realms)?,
                tasks: Arc::clone(tasks),
            },
        })
    }

    /// Returns this context's current [`Scope`].
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn scope(&self) -> Scope {
        self.core_parts().0.scope()
    }

    /// Derives a child [`Context`] with a fresh descendant [`Scope`].
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn with_child_scope(&self) -> Self {
        let (inner, tasks) = self.core_parts();
        Self {
            backend: ContextBackend::Core {
                inner: inner.with_child_scope(),
                tasks: Arc::clone(tasks),
            },
        }
    }

    /// Registers a typed event listener (`observer`, `responder`, `mapper`, or
    /// `around`) owned by this plugin generation.
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn on<E, L>(&self, listener: L) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.core_parts().0.on::<E, L>(listener)
    }

    /// Registers a typed event listener with explicit [`ListenerOptions`] (for
    /// example, `.global()` or `.prepend()`).
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub fn on_with<E, L>(
        &self,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.core_parts().0.on_with::<E, L>(listener, options)
    }

    /// Dispatches a notification event sequentially with explicit [`Routing`].
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub async fn emit<E>(&self, routing: Routing, args: E::Args) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.core_parts().0.emit::<E>(routing, args).await
    }

    /// Dispatches a query event sequentially, returning the first [`QueryOutcome::Answer`].
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub async fn query<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.core_parts().0.query::<E>(routing, args).await
    }

    /// Dispatches a waterfall pipeline (`Mapper` + `Around` listeners) ending in `tail`.
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    pub async fn waterfall<E, F, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        tail: F,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: std::error::Error + Send + Sync + 'static,
    {
        self.core_parts().0.waterfall::<E, F, Fut, Err>(routing, args, tail).await
    }

    /// Registers a cross-boundary `Observer` event listener that works
    /// identically across static and `stabby` `cdylib` Fibers.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer<E, F, Fut>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::core_bridge::ROLE_OBSERVER,
            listener_options_flags(options),
            move |payload: Vec<u8>, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = crate::portable_codec::decode_json(&payload).map_err(|e| {
                        PluginError::with_code("cordis/event-decode", e.message)
                    })?;
                    handler(args).await?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec: cordis_plugin_abi::c_abi_v1::CODEC_JSON,
                        payload: (&[][..]).into(),
                    })
                }
            },
        )
    }

    /// Registers a synchronous cross-boundary `Observer` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer_sync<E, F>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> PluginResult + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        self.on_observer::<E, _, _>(options, move |args| {
            let handler = Arc::clone(&handler);
            async move { handler(args) }
        })
    }

    /// Registers a cross-boundary `Responder` event listener that works
    /// identically across static and `stabby` `cdylib` Fibers.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_responder<E, F, Fut>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        E::Output: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Option<E::Output>>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::core_bridge::ROLE_RESPONDER,
            listener_options_flags(options),
            move |payload: Vec<u8>, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = crate::portable_codec::decode_json(&payload).map_err(|e| {
                        PluginError::with_code("cordis/event-decode", e.message)
                    })?;
                    match handler(args).await? {
                        Some(out) => {
                            let bytes = serde_json::to_vec(&out).map_err(|e| {
                                PluginError::with_code("cordis/event-encode", e.to_string())
                            })?;
                            Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                                codec: cordis_plugin_abi::c_abi_v1::CODEC_JSON,
                                payload: bytes.as_slice().into(),
                            })
                        }
                        None => Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss),
                    }
                }
            },
        )
    }

    /// Registers a synchronous cross-boundary `Responder` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_responder_sync<E, F>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        E::Output: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> PluginResult<Option<E::Output>> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        self.on_responder::<E, _, _>(options, move |args| {
            let handler = Arc::clone(&handler);
            async move { handler(args) }
        })
    }

    /// Registers a cross-boundary `Mapper` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_mapper<E, F, Fut>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<E::Args>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::core_bridge::ROLE_MAPPER,
            listener_options_flags(options),
            move |payload: Vec<u8>, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = crate::portable_codec::decode_json(&payload).map_err(|e| {
                        PluginError::with_code("cordis/event-decode", e.message)
                    })?;
                    let mapped = handler(args).await?;
                    let bytes = serde_json::to_vec(&mapped).map_err(|e| {
                        PluginError::with_code("cordis/event-encode", e.to_string())
                    })?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec: cordis_plugin_abi::c_abi_v1::CODEC_JSON,
                        payload: bytes.as_slice().into(),
                    })
                }
            },
        )
    }

    /// Registers a synchronous cross-boundary `Mapper` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_mapper_sync<E, F>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> PluginResult<E::Args> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        self.on_mapper::<E, _, _>(options, move |args| {
            let handler = Arc::clone(&handler);
            async move { handler(args) }
        })
    }

    /// Registers a cross-boundary `Around` event listener with single-use
    /// [`SdkNext`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_around<E, F, Fut>(
        &self,
        options: ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        E::Output: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args, SdkNext<E>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<E::Output>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::core_bridge::ROLE_AROUND,
            listener_options_flags(options),
            move |payload: Vec<u8>, next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = crate::portable_codec::decode_json(&payload).map_err(|e| {
                        PluginError::with_code("cordis/event-decode", e.message)
                    })?;
                    let sdk_next = next.ok_or_else(|| {
                        PluginError::with_code("cordis/event-around", "missing next continuation")
                    })?;
                    let out = handler(args, SdkNext::new(sdk_next)).await?;
                    let bytes = serde_json::to_vec(&out).map_err(|e| {
                        PluginError::with_code("cordis/event-encode", e.to_string())
                    })?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec: cordis_plugin_abi::c_abi_v1::CODEC_JSON,
                        payload: bytes.as_slice().into(),
                    })
                }
            },
        )
    }

    /// Emits a cross-boundary notification event (`Observer` listeners) across
    /// both static and `stabby` `cdylib` Fibers.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn emit_event<E>(&self, scoped: bool, args: E::Args) -> PluginResult
    where
        E: Event,
        E::Args: serde::Serialize + Send + Sync + 'static,
    {
        let payload = serde_json::to_vec(&args)
            .map_err(|e| PluginError::with_code("cordis/event-encode", e.to_string()))?;
        let status = match &self.backend {
            ContextBackend::Core { inner, .. } => {
                let bridge = inner
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| PluginError::with_code("cordis/bridge-missing", e.to_string()))?;
                bridge.ops().emit_event(inner, E::NAME, scoped, payload).await
            }
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                (vtable.emit_event)(
                    host.host_data,
                    E::NAME.as_ptr(),
                    E::NAME.len(),
                    u8::from(scoped),
                    payload.as_ptr(),
                    payload.len(),
                )
                .await
            }
        };
        match status {
            cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
            cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                Err(PluginError::with_code(code.as_str(), message.as_str()))
            }
            cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
            }
        }
    }

    /// Dispatches a cross-boundary query event (`Responder` listeners) across
    /// both static and `stabby` `cdylib` Fibers.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn query_event<E>(
        &self,
        scoped: bool,
        args: E::Args,
    ) -> PluginResult<QueryOutcome<E::Output>>
    where
        E: Event,
        E::Args: serde::Serialize + Send + Sync + 'static,
        E::Output: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let payload = serde_json::to_vec(&args)
            .map_err(|e| PluginError::with_code("cordis/event-encode", e.to_string()))?;
        let res = match &self.backend {
            ContextBackend::Core { inner, .. } => {
                let bridge = inner
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| PluginError::with_code("cordis/bridge-missing", e.to_string()))?;
                bridge.ops().query_event(inner, E::NAME, scoped, payload).await
            }
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                (vtable.query_event)(
                    host.host_data,
                    E::NAME.as_ptr(),
                    E::NAME.len(),
                    u8::from(scoped),
                    payload.as_ptr(),
                    payload.len(),
                )
                .await
            }
        };
        match res {
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } => {
                let out: E::Output = crate::portable_codec::decode_json(payload.as_slice())
                    .map_err(|e| PluginError::with_code("cordis/event-decode", e.message))?;
                Ok(QueryOutcome::Answer(out))
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Ok(QueryOutcome::Miss),
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                Err(PluginError::with_code(code.as_str(), message.as_str()))
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
            }
        }
    }

    /// Dispatches a cross-boundary waterfall event (`Mapper` + `Around`
    /// listeners) across both static and `stabby` `cdylib` Fibers.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn waterfall_event<E>(&self, scoped: bool, args: E::Args) -> PluginResult<E::Output>
    where
        E: Event,
        E::Args: serde::Serialize + Send + Sync + 'static,
        E::Output: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let payload = serde_json::to_vec(&args)
            .map_err(|e| PluginError::with_code("cordis/event-encode", e.to_string()))?;
        let res = match &self.backend {
            ContextBackend::Core { inner, .. } => {
                let bridge = inner
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| PluginError::with_code("cordis/bridge-missing", e.to_string()))?;
                bridge
                    .ops()
                    .waterfall_event(inner, E::NAME, scoped, payload)
                    .await
            }
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                (vtable.waterfall_event)(
                    host.host_data,
                    E::NAME.as_ptr(),
                    E::NAME.len(),
                    u8::from(scoped),
                    payload.as_ptr(),
                    payload.len(),
                )
                .await
            }
        };
        match res {
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } => {
                let out: E::Output = crate::portable_codec::decode_json(payload.as_slice())
                    .map_err(|e| PluginError::with_code("cordis/event-decode", e.message))?;
                Ok(out)
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => {
                Err(PluginError::with_code("cordis/event-miss", "waterfall returned miss"))
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                Err(PluginError::with_code(code.as_str(), message.as_str()))
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn register_bridged_event<F, Fut>(
        &self,
        event_name: &str,
        role: u8,
        flags: u8,
        handler: F,
    ) -> Result<(), PluginError>
    where
        F: Fn(
                Vec<u8>,
                Option<RawNextInvoker>,
            ) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = PluginResult<cordis_plugin_abi::stabby_v1::AbiBytesResult>>
            + Send
            + 'static,
    {
        type ErasedEventHandler = Box<
            dyn Fn(
                    Vec<u8>,
                    Option<RawNextInvoker>,
                ) -> Pin<
                    Box<
                        dyn Future<
                                Output = PluginResult<cordis_plugin_abi::stabby_v1::AbiBytesResult>,
                            > + Send,
                    >,
                > + Send
                + Sync,
        >;

        struct BridgedEventState {
            handler: ErasedEventHandler,
            host_perm: Option<crate::permissions::OwnedHostPermissionCheck>,
        }

        extern "C" fn trampoline(
            state: *mut core::ffi::c_void,
            payload_ptr: *const u8,
            payload_len: usize,
            next_ctx: *mut core::ffi::c_void,
            next_fn: Option<
                extern "C" fn(
                    *mut core::ffi::c_void,
                    *const u8,
                    usize,
                ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
                    'static,
                    cordis_plugin_abi::stabby_v1::AbiBytesResult,
                >,
            >,
            drop_next: Option<extern "C" fn(*mut core::ffi::c_void)>,
        ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
            'static,
            cordis_plugin_abi::stabby_v1::AbiBytesResult,
        > {
            use cordis_plugin_abi::stabby_v1::{AbiBytesResult, into_bytes_future};
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Take ownership of `next_ctx` immediately so any early error
                // or panic drops it cleanly via `drop_next`.
                let next = match next_fn {
                    Some(f) => Some(RawNextInvoker {
                        ctx: next_ctx,
                        call: f,
                        drop_next,
                    }),
                    None => {
                        if let Some(f) = drop_next
                            && !next_ctx.is_null()
                        {
                            f(next_ctx);
                        }
                        None
                    }
                };
                if state.is_null() {
                    return into_bytes_future(async {
                        AbiBytesResult::Err {
                            code: "cordis/event-handler".to_owned().into(),
                            message: "null event handler state".to_owned().into(),
                        }
                    });
                }
                let payload = if payload_len == 0 {
                    Vec::new()
                } else if payload_ptr.is_null() || payload_len > isize::MAX as usize {
                    return into_bytes_future(async {
                        AbiBytesResult::Err {
                            code: "cordis/invalid-slice".to_owned().into(),
                            message: "invalid event payload slice".to_owned().into(),
                        }
                    });
                } else if payload_len > crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES {
                    return into_bytes_future(async move {
                        AbiBytesResult::Err {
                            code: "cordis/payload-too-large".to_owned().into(),
                            message: format!(
                                "event payload of {payload_len} bytes exceeds limit of {} bytes",
                                crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES
                            )
                            .into(),
                        }
                    });
                } else {
                    unsafe { std::slice::from_raw_parts(payload_ptr, payload_len) }.to_vec()
                };
                let state_ref = unsafe { &*(state as *const BridgedEventState) };
                let call_perm = state_ref
                    .host_perm
                    .as_ref()
                    .and_then(crate::permissions::OwnedHostPermissionCheck::clone_owned);
                let fut = (state_ref.handler)(payload, next);
                let caught = crate::__private::CatchPanicFuture::new(fut);
                into_bytes_future(async move {
                    let _perm_guard = call_perm;
                    let run = async move {
                        match caught.await {
                            Ok(Ok(res)) => res,
                            Ok(Err(err)) => AbiBytesResult::Err {
                                code: err
                                    .code
                                    .unwrap_or_else(|| "cordis/event-handler".to_owned())
                                    .into(),
                                message: err.message.into(),
                            },
                            Err(diag) => AbiBytesResult::Panicked {
                                diagnostic: diag.into(),
                            },
                        }
                    };
                    if let Some(ref perm) = _perm_guard {
                        crate::permissions::with_host_permission_check(perm.raw(), run).await
                    } else {
                        run.await
                    }
                })
            }))
            .unwrap_or_else(|payload| {
                let diag = crate::__private::normalize_and_drop_panic(payload);
                into_bytes_future(async move {
                    AbiBytesResult::Panicked {
                        diagnostic: diag.into(),
                    }
                })
            })
        }

        extern "C" fn drop_handler(state: *mut core::ffi::c_void) {
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if !state.is_null() {
                    unsafe { drop(Box::from_raw(state as *mut BridgedEventState)) };
                }
            })) {
                crate::__private::drop_panic_payload(payload);
            }
        }

        let host_perm = match &self.backend {
            ContextBackend::Core { .. } => None,
            ContextBackend::Stabby(host) => {
                unsafe { crate::permissions::RawHostPermissionCheck::from_host(host) }
                    .and_then(crate::permissions::OwnedHostPermissionCheck::from_raw)
            }
        };
        let erased: ErasedEventHandler =
            Box::new(move |payload, next| Box::pin(handler(payload, next)));
        let raw_state = Box::into_raw(Box::new(BridgedEventState {
            handler: erased,
            host_perm,
        })) as *mut core::ffi::c_void;

        match &self.backend {
            ContextBackend::Core { inner, .. } => {
                let bridge = match inner
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    Ok(b) => b,
                    Err(e) => {
                        drop_handler(raw_state);
                        return Err(PluginError::with_code("cordis/bridge-missing", e.to_string()));
                    }
                };
                // Ownership of `raw_state` transfers unconditionally into
                // `register_event` (which invokes `drop_handler` on failure).
                if let Err(err) = bridge.ops().register_event(
                    inner,
                    event_name,
                    role,
                    flags,
                    raw_state,
                    trampoline,
                    drop_handler,
                ) {
                    return Err(PluginError::with_code("cordis/event-register", err));
                }
                Ok(())
            }
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    drop_handler(raw_state);
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                // Ownership of `raw_state` transfers unconditionally into
                // `register_event_listener` (which invokes `drop_handler` on failure).
                let status = (vtable.register_event_listener)(
                    host.host_data,
                    event_name.as_ptr(),
                    event_name.len(),
                    role,
                    flags,
                    raw_state,
                    trampoline,
                    drop_handler,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    Ok(())
                } else {
                    Err(PluginError::with_code(
                        "cordis/event-register",
                        format!("host rejected event listener registration (status {status})"),
                    ))
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn listener_options_flags(options: ListenerOptions) -> u8 {
    let mut flags = 0u8;
    if options.is_global() {
        flags |= cordis_plugin_abi::core_bridge::LISTENER_FLAG_GLOBAL;
    }
    if options.is_prepend() {
        flags |= cordis_plugin_abi::core_bridge::LISTENER_FLAG_PREPEND;
    }
    flags
}

#[cfg(not(target_arch = "wasm32"))]
unsafe fn host_vtable(
    host: &cordis_plugin_abi::stabby_v1::AbiHostContext,
) -> Option<&cordis_plugin_abi::stabby_v1::AbiHostVtable> {
    if host.vtable.is_null() {
        None
    } else {
        Some(unsafe { &*host.vtable })
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct RawNextInvoker {
    ctx: *mut core::ffi::c_void,
    call: extern "C" fn(
        *mut core::ffi::c_void,
        *const u8,
        usize,
    ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
        'static,
        cordis_plugin_abi::stabby_v1::AbiBytesResult,
    >,
    drop_next: Option<extern "C" fn(*mut core::ffi::c_void)>,
}

// SAFETY: `ctx` is an owned single-use continuation pointer transferred from
// the host `BridgedWireEvent` `Around` dispatcher.
#[cfg(not(target_arch = "wasm32"))]
unsafe impl Send for RawNextInvoker {}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RawNextInvoker {
    fn drop(&mut self) {
        let ctx = core::mem::replace(&mut self.ctx, core::ptr::null_mut());
        let drop_next = self.drop_next.take();
        if let Some(f) = drop_next
            && !ctx.is_null()
        {
            f(ctx);
        }
    }
}

/// Single-use continuation handle passed to cross-boundary `Around` event
/// listeners registered via [`Context::on_around`].
#[cfg(not(target_arch = "wasm32"))]
pub struct SdkNext<E: Event> {
    raw: RawNextInvoker,
    _marker: core::marker::PhantomData<fn(E::Args) -> E::Output>,
}

#[cfg(not(target_arch = "wasm32"))]
impl<E: Event> SdkNext<E> {
    fn new(raw: RawNextInvoker) -> Self {
        Self {
            raw,
            _marker: core::marker::PhantomData,
        }
    }

    /// Invokes the remainder of the waterfall pipeline with `args`.
    pub async fn call(mut self, args: E::Args) -> PluginResult<E::Output>
    where
        E::Args: serde::Serialize,
        E::Output: serde::de::DeserializeOwned,
    {
        let payload = serde_json::to_vec(&args)
            .map_err(|e| PluginError::with_code("cordis/event-encode", e.to_string()))?;
        let ctx = core::mem::replace(&mut self.raw.ctx, core::ptr::null_mut());
        self.raw.drop_next = None;
        let res = (self.raw.call)(ctx, payload.as_ptr(), payload.len()).await;
        match res {
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } => {
                crate::portable_codec::decode_json(payload.as_slice())
                    .map_err(|e| PluginError::with_code("cordis/event-decode", e.message))
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Err(PluginError::with_code(
                "cordis/event-miss",
                "waterfall continuation returned miss",
            )),
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                Err(PluginError::with_code(code.as_str(), message.as_str()))
            }
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
            }
        }
    }
}

/// Ergonomic preparation helpers for any `cordis_core::Plugin` (including
/// plugins generated by `#[cordis_plugin]`).
pub trait PluginExt: Plugin + Sized {
    /// Validates `config` synchronously and seals a [`PreparedPlugin`] ready
    /// for `root.spawn(...)`.
    fn prepare_plugin(self, config: Self::Config) -> Result<PreparedPlugin, Self::PrepareError> {
        let input = self.prepare(config)?;
        Ok(PreparedPlugin::from_input(self, input))
    }

    /// Validates `config` synchronously and seals a [`PreparedChange`] ready
    /// for `FiberHandle::update(...)` or `FiberHandle::era_swap(...)`.
    fn prepare_change(&self, config: Self::Config) -> Result<PreparedChange, Self::PrepareError> {
        let input = self.prepare(config)?;
        Ok(PreparedChange::from_input::<Self>(input))
    }
}

impl<P: Plugin + Sized> PluginExt for P {}

/// Common imports for authoring Cordis plugins.
pub mod prelude {
    pub use crate::event::{
        self, Event, ListenerOptions, Next, QueryOutcome, Routing, Scope, around, mapper,
        mapper_sync, observer, observer_sync, responder, responder_sync,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::SdkNext;
    pub use crate::{
        ConfigError, ContainerDirKind, Context, CordisData, CordisServiceContract, LocalizedText,
        PermissionEntitlements, PluginConfig, PluginError, PluginExt, PluginResult, ServiceError,
        TaskHandle, cordis_data, cordis_plugin, cordis_require_permission, cordis_service,
    };
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn cordis_ffi_transfer_round_trips_core_types() {
        let s = "hello cordis".to_owned();
        assert_eq!(String::from_abi(s.clone().into_abi()), s);

        let empty = String::new();
        assert_eq!(String::from_abi(empty.clone().into_abi()), empty);

        let opt_some: Option<String> = Some("present".to_owned());
        assert_eq!(Option::<String>::from_abi(opt_some.clone().into_abi()), opt_some);

        let opt_none: Option<String> = None;
        assert_eq!(Option::<String>::from_abi(opt_none.clone().into_abi()), opt_none);

        let vec_val = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert_eq!(Vec::<String>::from_abi(vec_val.clone().into_abi()), vec_val);

        let ok_res: Result<u64, PluginError> = Ok(99);
        assert_eq!(
            Result::<u64, PluginError>::from_abi(ok_res.clone().into_abi()),
            ok_res
        );

        let err_res: Result<u64, PluginError> =
            Err(PluginError::with_code("cordis/test", "failure"));
        assert_eq!(
            Result::<u64, PluginError>::from_abi(err_res.clone().into_abi()),
            err_res
        );
    }

    #[tokio::test]
    async fn ffi_future_resolves_and_drops_cleanly() {
        use cordis_plugin_abi::stabby_v1::FfiFuture;

        let ready = FfiFuture::new(async { 123u32 });
        assert_eq!(ready.await, 123);

        let pending_then_ready = FfiFuture::new(async {
            tokio::task::yield_now().await;
            "done".to_owned()
        });
        assert_eq!(pending_then_ready.await, "done");

        // Dropping an unpolled FfiFuture must run the inner future's destructor.
        let drops = Arc::new(AtomicUsize::new(0));
        struct DropCounter(Arc<AtomicUsize>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let guard = DropCounter(Arc::clone(&drops));
        let unpolled = FfiFuture::new(async move {
            let _g = guard;
            tokio::task::yield_now().await;
        });
        drop(unpolled);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn abi_native_service_lease_drop_and_into_parts() {
        use cordis_plugin_abi::stabby_v1::AbiNativeServiceLease;

        static DROPS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn count_drop(ptr: *mut core::ffi::c_void) {
            if !ptr.is_null() {
                let boxed = unsafe { Box::from_raw(ptr as *mut usize) };
                DROPS.fetch_add(*boxed, Ordering::SeqCst);
            }
        }

        // Dropping a populated lease invokes `drop_lease` exactly once.
        let before = DROPS.load(Ordering::SeqCst);
        {
            let lease = AbiNativeServiceLease {
                endpoint_ptr: 0x10 as *mut core::ffi::c_void,
                lease_data: Box::into_raw(Box::new(1usize)) as *mut core::ffi::c_void,
                drop_lease: Some(count_drop),
            };
            drop(lease);
        }
        assert_eq!(DROPS.load(Ordering::SeqCst), before + 1);

        // `into_parts` transfers ownership without running `Drop`.
        let before = DROPS.load(Ordering::SeqCst);
        let raw_data = Box::into_raw(Box::new(1usize)) as *mut core::ffi::c_void;
        let lease = AbiNativeServiceLease {
            endpoint_ptr: 0x20 as *mut core::ffi::c_void,
            lease_data: raw_data,
            drop_lease: Some(count_drop),
        };
        let (ep, data, drop_fn) = lease.into_parts();
        assert_eq!(ep, 0x20 as *const core::ffi::c_void);
        assert_eq!(data, raw_data);
        assert!(drop_fn.is_some());
        assert_eq!(DROPS.load(Ordering::SeqCst), before);
        // Manually invoke returned destructor once to avoid leaking in ASan/LSan.
        drop_fn.unwrap()(data);
        assert_eq!(DROPS.load(Ordering::SeqCst), before + 1);
    }

    fn make_mock_host_vtable() -> &'static cordis_plugin_abi::stabby_v1::AbiHostVtable {
        use cordis_plugin_abi::stabby_v1::{
            AbiBytesResult, AbiHostVtable, AbiNativeServiceLease, AbiStatus, AbiTypeReport,
            EventCallbackFn, PortableDispatchFn, into_bytes_future, into_status_future,
            stabby::future::DynFuture,
        };
        use core::ffi::c_void;

        extern "C" fn noop_reg_eff(
            _: *mut c_void,
            _: extern "C" fn(*mut c_void),
            d: *mut c_void,
            drop_d: extern "C" fn(*mut c_void),
        ) -> i32 {
            drop_d(d);
            0
        }
        extern "C" fn noop_reg_async_eff(
            _: *mut c_void,
            _: extern "C" fn(*mut c_void) -> DynFuture<'static, AbiStatus>,
            d: *mut c_void,
            drop_d: extern "C" fn(*mut c_void),
        ) -> i32 {
            drop_d(d);
            0
        }
        extern "C" fn mock_spawn_task(
            _: *mut c_void,
            fut: DynFuture<'static, AbiStatus>,
        ) -> i32 {
            tokio::spawn(async move {
                let _ = fut.await;
            });
            cordis_plugin_abi::c_abi_v1::STATUS_OK
        }
        extern "C" fn noop_provide_native(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: *const AbiTypeReport,
            p: *mut c_void,
            drop_p: extern "C" fn(*mut c_void),
        ) -> i32 {
            drop_p(p);
            0
        }
        extern "C" fn noop_lookup_native(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: *const AbiTypeReport,
            _: *mut AbiNativeServiceLease,
        ) -> i32 {
            -2
        }
        extern "C" fn noop_provide_portable(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            s: *mut c_void,
            _: PortableDispatchFn,
            drop_s: extern "C" fn(*mut c_void),
        ) -> i32 {
            drop_s(s);
            0
        }
        extern "C" fn noop_call_portable(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            _: *const u8,
            _: usize,
            _: *const u8,
            _: usize,
        ) -> DynFuture<'static, AbiBytesResult> {
            into_bytes_future(async { AbiBytesResult::Miss })
        }
        extern "C" fn noop_reg_event(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            _: u8,
            s: *mut c_void,
            _: EventCallbackFn,
            drop_s: extern "C" fn(*mut c_void),
        ) -> i32 {
            drop_s(s);
            0
        }
        extern "C" fn noop_emit_event(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            _: *const u8,
            _: usize,
        ) -> DynFuture<'static, AbiStatus> {
            into_status_future(async { AbiStatus::Ok })
        }
        extern "C" fn noop_query_or_waterfall(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            _: *const u8,
            _: usize,
        ) -> DynFuture<'static, AbiBytesResult> {
            into_bytes_future(async { AbiBytesResult::Miss })
        }
        extern "C" fn mock_clone_host(data: *mut c_void) -> *mut c_void {
            if data.is_null() {
                return core::ptr::null_mut();
            }
            let counter = unsafe { &*(data as *const Arc<AtomicUsize>) };
            Box::into_raw(Box::new(Arc::clone(counter))) as *mut c_void
        }
        extern "C" fn mock_drop_host(data: *mut c_void) {
            if !data.is_null() {
                let counter = unsafe { Box::from_raw(data as *mut Arc<AtomicUsize>) };
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }
        extern "C" fn mock_caller_id(_: *mut c_void) -> AbiBytesResult {
            AbiBytesResult::Ok {
                codec: 0,
                payload: b"plugin.cdylib.caller".as_slice().into(),
            }
        }
        extern "C" fn mock_caller_has_perm(
            _: *mut c_void,
            ptr: *const u8,
            len: usize,
        ) -> i32 {
            let perm = unsafe { core::slice::from_raw_parts(ptr, len) };
            i32::from(perm == b"allowed:op")
        }
        extern "C" fn noop_container_dir(_: *mut c_void, _: u8) -> AbiBytesResult {
            AbiBytesResult::Miss
        }

        static VTABLE: AbiHostVtable = AbiHostVtable {
            register_effect: noop_reg_eff,
            register_async_effect: noop_reg_async_eff,
            spawn_task: mock_spawn_task,
            provide_native_service: noop_provide_native,
            lookup_native_service: noop_lookup_native,
            provide_portable_service: noop_provide_portable,
            call_portable_service: noop_call_portable,
            register_event_listener: noop_reg_event,
            emit_event: noop_emit_event,
            query_event: noop_query_or_waterfall,
            waterfall_event: noop_query_or_waterfall,
            clone_host: mock_clone_host,
            drop_host: mock_drop_host,
            caller_plugin_id: mock_caller_id,
            caller_has_permission: mock_caller_has_perm,
            container_dir: noop_container_dir,
        };
        &VTABLE
    }

    #[tokio::test]
    async fn catch_panic_future_contains_drop_panic_and_panicking_payload() {
        struct DropBomb;
        impl Drop for DropBomb {
            fn drop(&mut self) {
                panic!("drop bomb exploded");
            }
        }

        // Dropping a pending CatchPanicFuture whose inner future panics on Drop must not unwind.
        let pending_bomb = crate::__private::CatchPanicFuture::new(async {
            let _bomb = DropBomb;
            std::future::pending::<()>().await;
        });
        drop(pending_bomb);

        // Panicking with a payload whose own Drop panics must not abort or unwind.
        struct PanickingPayload;
        impl Drop for PanickingPayload {
            fn drop(&mut self) {
                panic!("payload drop panic");
            }
        }
        let res = crate::__private::CatchPanicFuture::new(async {
            std::panic::panic_any(PanickingPayload);
        })
        .await;
        assert_eq!(res, Err("non-string panic payload".to_owned()));
    }

    #[tokio::test]
    async fn run_stabby_apply_catches_validate_panic() {
        use cordis_plugin_abi::stabby_v1::{AbiHostContext, AbiStatus};

        #[derive(Clone, serde::Deserialize)]
        struct PanickingConfig;
        impl PluginConfig for PanickingConfig {
            fn validate(&self) -> Result<(), ConfigError> {
                panic!("validate exploded");
            }
        }

        let host = AbiHostContext {
            host_data: core::ptr::null_mut(),
            vtable: core::ptr::null(),
        };
        let status = crate::__private::run_stabby_apply::<PanickingConfig, _, _>(
            host,
            core::ptr::null(),
            0,
            |_ctx, _cfg| async { Ok(()) },
        )
        .await;
        match status {
            AbiStatus::Panicked { diagnostic } => {
                assert!(diagnostic.as_str().contains("validate exploded"));
            }
            other => panic!("expected AbiStatus::Panicked, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn raw_host_permission_check_safety_and_cdylib_caller_id() {
        use cordis_plugin_abi::stabby_v1::AbiHostContext;

        extern "C" fn deny_all(_: *mut core::ffi::c_void, _: *const u8, _: usize) -> i32 {
            0
        }
        // Without clone_host/drop_host, OwnedHostPermissionCheck::capture_current returns None.
        let bare = unsafe {
            crate::permissions::RawHostPermissionCheck::new(
                core::ptr::dangling_mut::<core::ffi::c_void>(),
                deny_all,
            )
        };
        crate::permissions::with_host_permission_check(bare, async {
            assert!(crate::permissions::OwnedHostPermissionCheck::capture_current().is_none());
        })
        .await;

        // With AbiHostContext, require_caller_permission propagates the real caller plugin ID.
        let drops = Arc::new(AtomicUsize::new(0));
        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(Arc::clone(&drops))) as *mut core::ffi::c_void,
            vtable: make_mock_host_vtable(),
        };
        let raw = unsafe { crate::permissions::RawHostPermissionCheck::from_host(&host) }
            .expect("from_host should succeed");
        crate::permissions::with_host_permission_check(raw, async {
            assert_eq!(
                crate::permissions::current_caller_plugin_id().as_deref(),
                Some("plugin.cdylib.caller")
            );
            assert!(crate::permissions::require_caller_permission("allowed:op").is_ok());
            let err = crate::permissions::require_caller_permission("denied:op").unwrap_err();
            assert_eq!(err.code.as_deref(), Some("cordis/permission-denied"));
            assert!(
                err.message.contains("plugin.cdylib.caller"),
                "expected real caller ID in error, got: {}",
                err.message
            );
            let owned = crate::permissions::OwnedHostPermissionCheck::capture_current()
                .expect("capture_current should succeed with clone_host/drop_host");
            drop(owned);
        })
        .await;
        drop(host);
        // Both the owned clone and the original host handle must have been dropped.
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn provide_on_stabby_scopes_host_permission_check_outside_apply() {
        use cordis_plugin_abi::stabby_v1::{AbiHostContext, AbiNativeServiceLease, AbiTypeReport};
        use core::ffi::c_void;
        use parking_lot::Mutex;

        let drops = Arc::new(AtomicUsize::new(0));
        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(Arc::clone(&drops))) as *mut c_void,
            vtable: make_mock_host_vtable(),
        };

        // 1. Direct sync scoping via `with_host_permission_check_sync` outside `run_stabby_apply`.
        let raw = unsafe { crate::permissions::RawHostPermissionCheck::from_host(&host) }
            .expect("from_host should succeed");
        let sync_owned = crate::permissions::with_host_permission_check_sync(raw, || {
            assert_eq!(
                crate::permissions::current_caller_plugin_id().as_deref(),
                Some("plugin.cdylib.caller")
            );
            crate::permissions::OwnedHostPermissionCheck::capture_current()
        })
        .expect("capture_current should succeed inside with_host_permission_check_sync");
        drop(sync_owned);

        // 2. `Context::provide` on `ContextBackend::Stabby` called from a spawned task
        //    outside `run_stabby_apply` must scope the host permission checker around
        //    `into_native_endpoint()`.
        #[derive(Clone)]
        struct CapturingSvc {
            captured: Arc<Mutex<Option<crate::permissions::OwnedHostPermissionCheck>>>,
        }
        impl cordis_core::Service for CapturingSvc {
            const NAME: &'static str = "test.stabby.capture_perm";
        }
        impl CordisServiceContract for CapturingSvc {
            const SERVICE_NAME: &'static str = "test.stabby.capture_perm";
            const ABI_REPORT: &'static AbiTypeReport =
                <u8 as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT;
            fn into_native_endpoint(self) -> (*mut c_void, extern "C" fn(*mut c_void)) {
                extern "C" fn noop_drop(_: *mut c_void) {}
                let owned = crate::permissions::OwnedHostPermissionCheck::capture_current();
                *self.captured.lock() = owned;
                (core::ptr::null_mut(), noop_drop)
            }
            unsafe fn from_native_endpoint(_: AbiNativeServiceLease) -> Self {
                unreachable!("not used in this test")
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let ctx = Context::from_stabby(host);
        let svc = CapturingSvc {
            captured: Arc::clone(&captured),
        };
        tokio::spawn(async move {
            let _pub = ctx.provide(svc).expect("stabby provide should succeed");
        })
        .await
        .expect("spawned task should complete");

        let owned = captured
            .lock()
            .take()
            .expect("into_native_endpoint must capture OwnedHostPermissionCheck outside apply");
        crate::permissions::with_host_permission_check_sync(owned.raw(), || {
            assert!(crate::permissions::require_caller_permission("allowed:op").is_ok());
            assert!(crate::permissions::require_caller_permission("denied:op").is_err());
        });
        drop(owned);

        // Drops: 1 (sync_owned) + 1 (ctx's host dropped in spawned task) + 1 (owned) = 3.
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn stabby_task_handle_abort_cancels_host_spawned_task() {
        use cordis_plugin_abi::stabby_v1::AbiHostContext;

        let drops = Arc::new(AtomicUsize::new(0));
        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(Arc::clone(&drops))) as *mut core::ffi::c_void,
            vtable: make_mock_host_vtable(),
        };
        let ctx = Context::from_stabby(host);
        let handle = ctx
            .spawn_task(async {
                std::future::pending::<u32>().await
            })
            .expect("spawn_task should succeed");
        handle.abort();
        assert_eq!(handle.join().await, None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn stabby_spawn_task_contains_output_drop_panic_when_receiver_dropped() {
        use cordis_plugin_abi::stabby_v1::{
            AbiHostContext, AbiHostVtable, AbiStatus, stabby::future::DynFuture,
        };
        use core::ffi::c_void;
        use parking_lot::Mutex;

        struct PanickingOutput;
        impl Drop for PanickingOutput {
            fn drop(&mut self) {
                panic!("spawn_task output drop exploded");
            }
        }

        struct CaptureHost {
            tx: Mutex<Option<tokio::sync::oneshot::Sender<DynFuture<'static, AbiStatus>>>>,
        }

        extern "C" fn capture_spawn_task(
            data: *mut c_void,
            fut: DynFuture<'static, AbiStatus>,
        ) -> i32 {
            let host = unsafe { &*(data as *const CaptureHost) };
            if let Some(tx) = host.tx.lock().take() {
                let _ = tx.send(fut);
            }
            cordis_plugin_abi::c_abi_v1::STATUS_OK
        }

        extern "C" fn drop_capture_host(data: *mut c_void) {
            if !data.is_null() {
                let _ = unsafe { Box::from_raw(data as *mut CaptureHost) };
            }
        }

        let base = make_mock_host_vtable();
        let vtable = Box::leak(Box::new(AbiHostVtable {
            register_effect: base.register_effect,
            register_async_effect: base.register_async_effect,
            spawn_task: capture_spawn_task,
            provide_native_service: base.provide_native_service,
            lookup_native_service: base.lookup_native_service,
            provide_portable_service: base.provide_portable_service,
            call_portable_service: base.call_portable_service,
            register_event_listener: base.register_event_listener,
            emit_event: base.emit_event,
            query_event: base.query_event,
            waterfall_event: base.waterfall_event,
            clone_host: base.clone_host,
            drop_host: drop_capture_host,
            caller_plugin_id: base.caller_plugin_id,
            caller_has_permission: base.caller_has_permission,
            container_dir: base.container_dir,
        }));

        let (fut_tx, fut_rx) = tokio::sync::oneshot::channel();
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();

        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(CaptureHost {
                tx: Mutex::new(Some(fut_tx)),
            })) as *mut c_void,
            vtable: vtable as *const AbiHostVtable,
        };
        let ctx = Context::from_stabby(host);
        let handle = ctx
            .spawn_task(async move {
                let _ = gate_rx.await;
                PanickingOutput
            })
            .expect("spawn_task should succeed");

        // Drop the TaskHandle before the task finishes so `tx.send(Some(val))` fails
        // and drops `PanickingOutput` inside the task.
        drop(handle);
        let _ = gate_tx.send(());

        let dyn_fut = fut_rx.await.expect("captured spawned future");
        match dyn_fut.await {
            AbiStatus::Panicked { diagnostic } => {
                assert!(
                    diagnostic
                        .as_str()
                        .contains("spawn_task output drop exploded"),
                    "unexpected diagnostic: {}",
                    diagnostic.as_str()
                );
            }
            other => panic!("expected AbiStatus::Panicked, got {other:?}"),
        }
    }

    #[test]
    fn provide_propagates_native_bridge_error_and_rolls_back() {
        use cordis_plugin_abi::core_bridge::{NativeBridgeOps, NativeBridgeService};
        use cordis_plugin_abi::stabby_v1::{
            AbiBytesResult, AbiNativeServiceLease, AbiStatus, AbiTypeReport, EventCallbackFn,
            into_bytes_future, into_status_future, stabby::future::DynFuture,
        };
        use core::ffi::c_void;

        struct FailingBridge;
        impl NativeBridgeOps for FailingBridge {
            fn provide_native(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: &AbiTypeReport,
                endpoint_ptr: *mut c_void,
                drop_fn: extern "C" fn(*mut c_void),
                _: Option<Arc<dyn std::any::Any + Send + Sync>>,
            ) -> Result<(), String> {
                drop_fn(endpoint_ptr);
                Err("simulated native bridge conflict".to_owned())
            }
            fn lookup_native(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: &AbiTypeReport,
            ) -> Result<AbiNativeServiceLease, String> {
                Err("unimplemented".to_owned())
            }
            fn register_event(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: u8,
                _: u8,
                state: *mut c_void,
                _: EventCallbackFn,
                drop_fn: extern "C" fn(*mut c_void),
            ) -> Result<(), String> {
                drop_fn(state);
                Ok(())
            }
            fn emit_event(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: bool,
                _: Vec<u8>,
            ) -> DynFuture<'static, AbiStatus> {
                into_status_future(async { AbiStatus::Ok })
            }
            fn query_event(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: bool,
                _: Vec<u8>,
            ) -> DynFuture<'static, AbiBytesResult> {
                into_bytes_future(async { AbiBytesResult::Miss })
            }
            fn waterfall_event(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: bool,
                _: Vec<u8>,
            ) -> DynFuture<'static, AbiBytesResult> {
                into_bytes_future(async { AbiBytesResult::Miss })
            }
        }

        #[derive(Clone)]
        struct DummySvc;
        impl cordis_core::Service for DummySvc {
            const NAME: &'static str = "test.dummy.bridge_fail";
        }
        impl CordisServiceContract for DummySvc {
            const SERVICE_NAME: &'static str = "test.dummy.bridge_fail";
            const ABI_REPORT: &'static AbiTypeReport =
                <u8 as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT;
            fn into_native_endpoint(self) -> (*mut c_void, extern "C" fn(*mut c_void)) {
                extern "C" fn noop_drop(_: *mut c_void) {}
                (core::ptr::null_mut(), noop_drop)
            }
            unsafe fn from_native_endpoint(_: AbiNativeServiceLease) -> Self {
                DummySvc
            }
        }

        let core_ctx = cordis_core::Context::new();
        let _bridge_pub = core_ctx
            .provide(Arc::new(NativeBridgeService::new(Arc::new(FailingBridge))))
            .expect("install failing bridge");
        let sdk_ctx = Context::from_core(core_ctx);

        let err = match sdk_ctx.provide(DummySvc) {
            Ok(_) => panic!("expected bridge error"),
            Err(err) => err,
        };
        assert!(
            matches!(err, ServiceError::Bridge(ref msg) if msg.contains("simulated native bridge conflict")),
            "unexpected error: {err:?}"
        );
        // Static publication must have been rolled back when bridging failed.
        assert!(sdk_ctx.try_service::<DummySvc>().is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn stabby_prepare_and_apply_reject_null_ptr_with_nonzero_len() {
        use cordis_plugin_abi::stabby_v1::{AbiHostContext, AbiStatus};

        #[derive(Clone, serde::Deserialize)]
        struct EmptyCfg;
        impl PluginConfig for EmptyCfg {}

        let prep = __private::run_stabby_prepare::<EmptyCfg>(core::ptr::null(), 8);
        match prep {
            AbiStatus::Err { code, message } => {
                assert_eq!(code.as_str(), "cordis/config-invalid");
                assert!(
                    message.as_str().contains("null config pointer with non-zero length"),
                    "unexpected message: {}",
                    message.as_str()
                );
            }
            other => panic!("expected config-invalid error, got {other:?}"),
        }

        // Zero length with null pointer still treats config as `null`.
        assert!(matches!(
            __private::run_stabby_prepare::<()>(core::ptr::null(), 0),
            AbiStatus::Ok
        ));

        let dummy_host = AbiHostContext {
            host_data: core::ptr::null_mut(),
            vtable: core::ptr::null(),
        };
        let apply_fut = __private::run_stabby_apply::<EmptyCfg, _, _>(
            dummy_host,
            core::ptr::null(),
            16,
            |_ctx, _cfg| async { Ok(()) },
        );
        let apply_status = apply_fut.await;
        match apply_status {
            AbiStatus::Err { code, message } => {
                assert_eq!(code.as_str(), "cordis/config-invalid");
                assert!(
                    message.as_str().contains("null config pointer with non-zero length"),
                    "unexpected message: {}",
                    message.as_str()
                );
            }
            other => panic!("expected config-invalid error, got {other:?}"),
        }
    }

    #[test]
    fn abi_owned_vec_misaligned_pointer_drop_is_safe_noop() {
        use std::sync::atomic::{AtomicBool, Ordering};

        static DROP_CALLED: AtomicBool = AtomicBool::new(false);
        extern "C" fn track_drop_all(_ptr: *mut u64, _len: usize, _cap: usize) {
            DROP_CALLED.store(true, Ordering::SeqCst);
        }

        let misaligned = core::ptr::without_provenance_mut::<u64>(1);
        assert!(!misaligned.is_aligned());

        // Direct drop helpers must ignore misaligned pointers without calling Vec::from_raw_parts.
        drop_abi_owned_vec_all::<u64>(misaligned, 1, 1);
        drop_abi_owned_vec_buf::<u64>(misaligned, 1);

        // Dropping an AbiOwnedVec with a misaligned pointer must not invoke drop_all_fn or UB.
        DROP_CALLED.store(false, Ordering::SeqCst);
        let bad_vec = AbiOwnedVec {
            ptr: misaligned,
            len: 1,
            cap: 1,
            drop_all_fn: track_drop_all,
            drop_buf_fn: drop_abi_owned_vec_buf::<u64>,
        };
        drop(bad_vec);
        assert!(!DROP_CALLED.load(Ordering::SeqCst));
    }
}
