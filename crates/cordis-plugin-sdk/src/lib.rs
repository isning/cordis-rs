//! Idiomatic, domain-agnostic Rust plugin SDK for Cordis.
//!
//! `cordis-plugin-sdk` lets plugin authors write ordinary Rust functions and
//! structs (`#[cordis_plugin]`, [`Context`], [`PluginConfig`]) without
//! touching low-level lifecycle boilerplate or modifying `cordis-core`.
//!
//! When built with `default` (`host-static`), plugins mount directly as
//! `cordis_core::Plugin` fibers with full static runtime integration. When
//! built with `--no-default-features --features cdylib-export`, the SDK
//! compiles as a thin `cdylib` target with zero `cordis-core`, zero
//! `tokio/rt`, zero `parking_lot_core`, and zero `Drop`-bearing TLS
//! destructors.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "host-static")]
use cordis_core::{Plugin, PreparedChange, PreparedPlugin};
#[cfg(feature = "host-static")]
use parking_lot::Mutex;
use thiserror::Error;
#[cfg(not(target_arch = "wasm32"))]
use tokio::sync::Notify;
use tokio::sync::oneshot;
#[cfg(feature = "host-static")]
use tokio::task::JoinHandle;

/// Typed Event contracts, listener role adapters, and Scope routing.
pub mod event {
    #[cfg(feature = "host-static")]
    pub use cordis_core::event::{
        DispatchError, Event, Listener, ListenerOptions, ListenerRegistration,
        ListenerRegistrationError, ListenerRole, Next, QueryOutcome, around, mapper, mapper_sync,
        observer, observer_sync, responder, responder_sync, with_state,
    };

    /// Backend-agnostic scope handle alias.
    pub type Scope = crate::SdkScope;

    /// Dispatch routing target for typed events across both static and `cdylib`
    /// backends.
    #[derive(Clone, Debug)]
    pub enum Routing {
        /// Dispatch to all matching listeners regardless of scope.
        Unscoped,
        /// Dispatch only to global listeners and listeners in ancestor scopes of
        /// the given [`Scope`].
        Scoped(Scope),
    }

    #[cfg(feature = "host-static")]
    impl From<cordis_core::event::Routing> for Routing {
        fn from(routing: cordis_core::event::Routing) -> Self {
            match routing {
                cordis_core::event::Routing::Unscoped => Self::Unscoped,
                cordis_core::event::Routing::Scoped(scope) => {
                    Self::Scoped(crate::SdkScope::from(scope))
                }
                _ => Self::Unscoped,
            }
        }
    }

    /// Typed event contract used across `cdylib` and portable boundaries when
    /// `host-static` (`cordis-core`) is disabled.
    #[cfg(not(feature = "host-static"))]
    pub trait Event: 'static {
        /// Canonical event channel name.
        const NAME: &'static str;
        /// Event input payload type.
        type Args: Send + 'static;
        /// Event output payload type.
        type Output: Send + 'static;
    }

    /// Listener registration options (`global`, `prepend`) for thin `cdylib`
    /// builds without `cordis-core`.
    #[cfg(not(feature = "host-static"))]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ListenerOptions {
        global: bool,
        prepend: bool,
        once: bool,
    }

    #[cfg(not(feature = "host-static"))]
    impl ListenerOptions {
        /// Creates default scoped, appended listener options.
        #[must_use]
        pub const fn new() -> Self {
            Self {
                global: false,
                prepend: false,
                once: false,
            }
        }

        /// Marks the listener as global (receives scoped events from any scope).
        #[must_use]
        pub const fn global(mut self) -> Self {
            self.global = true;
            self
        }

        /// Prepends the listener ahead of previously registered listeners.
        #[must_use]
        pub const fn prepend(mut self) -> Self {
            self.prepend = true;
            self
        }

        /// Marks the listener as one-shot (unregisters after its first invocation).
        #[must_use]
        pub const fn once(mut self) -> Self {
            self.once = true;
            self
        }

        /// Returns `true` if the listener is global.
        #[must_use]
        pub const fn is_global(self) -> bool {
            self.global
        }

        /// Returns `true` if the listener is prepended.
        #[must_use]
        pub const fn is_prepend(self) -> bool {
            self.prepend
        }

        /// Returns `true` if the listener is one-shot.
        #[must_use]
        pub const fn is_once(self) -> bool {
            self.once
        }
    }

    /// Outcome of a `query` event dispatch in thin `cdylib` builds.
    #[cfg(not(feature = "host-static"))]
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum QueryOutcome<T> {
        /// A responder produced an answer.
        Answer(T),
        /// No responder answered the query.
        Miss,
    }
}

pub use cordis_plugin_macros::{
    PluginConfig, cordis_data, cordis_plugin, cordis_require_permission, cordis_service,
};

pub mod permissions;
pub use permissions::{
    CallerContext, CallerPermissionCheck, ConfigFieldSchema, ContainerDirKind, ContainerDirs,
    LocalizedText, PermissionEntitlements, ScopedCopyTlsFuture, ScopedTlsFuture,
};

pub mod portable_codec;
pub mod stream;
#[cfg(target_arch = "wasm32")]
pub mod wasm_host;

pub use stream::{CordisStreamRx, CordisStreamTx, CordisStreamWireHandle};
pub use portable_codec::{
    AbiAlignedBytes16, AlignedBytes16, ArchivedView, CONFIG_CODECS, CordisPortableCodec,
    POLYGLOT_CODECS, PortableTransport, RUST_WASM_CODECS, WasmGuestDescriptor, WasmGuestPlugin,
    WireCodec, decode_cbor, decode_json, decode_multi, decode_postcard, decode_rkyv, encode_cbor,
    encode_json, encode_multi, encode_postcard, encode_rkyv, encode_rkyv_aligned, negotiate_codec,
};

/// Internal re-exports used by SDK procedural macro expansions.
#[doc(hidden)]
pub mod __private {
    pub use ciborium;
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::stream::{current_stream_consumer_context, with_stream_consumer_context};
    #[cfg(feature = "host-static")]
    pub use cordis_core;
    pub use cordis_plugin_abi;
    pub use rkyv;
    pub use serde;
    pub use serde_json;

    #[cfg(not(target_arch = "wasm32"))]
    pub use cordis_plugin_abi::stabby_v1::stabby;

    /// Returns the default `AbiPluginDescriptor::flags` bitmask for this build.
    ///
    /// Sets [`ABI_FLAG_SAFE_UNLOAD`](cordis_plugin_abi::stabby_v1::ABI_FLAG_SAFE_UNLOAD)
    /// when built with `--features shared-std` (shared `std` runtime + zero TLS
    /// destructors), and `0` otherwise.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub const fn default_abi_plugin_flags() -> u32 {
        if cfg!(feature = "shared-std") {
            cordis_plugin_abi::stabby_v1::ABI_FLAG_SAFE_UNLOAD
        } else {
            0
        }
    }

    /// Caller-side RAII slot for passing an owned `CordisFfiTransfer::Abi`
    /// value across a `#[cordis_service]` FFI trampoline.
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
                unsafe { self.slot.assume_init_drop() };
            }
        }
    }

    /// Autoref specialization probe used by `#[derive(PluginConfig)]`.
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
            let _host_keepalive = host.clone();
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

#[cfg(not(target_arch = "wasm32"))]
static ABI_ALIGNED_BYTES16_REPORT: AbiTypeReport = abi_report::struct_report(
    "AbiAlignedBytes16",
    "cordis_plugin_sdk",
    Some(&abi_report::field(
        "ptr",
        <*const u8 as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
        Some(&abi_report::field(
            "len",
            <usize as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
            Some(&abi_report::field(
                "owner",
                <*const core::ffi::c_void as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                Some(&abi_report::field(
                    "drop_fn",
                    <Option<extern "C" fn(*const core::ffi::c_void)> as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT,
                    None,
                )),
            )),
        )),
    )),
);

impl CordisFfiTransfer for AlignedBytes16 {
    type Abi = AbiAlignedBytes16;

    #[cfg(not(target_arch = "wasm32"))]
    const ABI_REPORT: &'static AbiTypeReport = &ABI_ALIGNED_BYTES16_REPORT;

    #[inline]
    fn into_abi(self) -> Self::Abi {
        self.into_ffi_abi()
    }

    #[inline]
    fn from_abi(abi: Self::Abi) -> Self {
        Self::from_ffi_abi(abi)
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
/// supporting direct static resolution (`Native`), zero-serialization
/// `ExecutorLocal` FFI bridging across `stabby` `cdylib` boundaries, and
/// optional `Portable` multi-codec transport (`#[cordis_service(portable)]`).
pub trait CordisServiceContract: Clone + Send + Sync + 'static {
    /// Canonical Cordis service slot name.
    const SERVICE_NAME: &'static str;

    /// Whether `#[cordis_service(portable)]` enabled the `Portable` wire lane
    /// for cross-language / Wasm / cross-toolchain interoperability.
    const PORTABLE_ENABLED: bool = false;

    /// Bitmask of supported portable codecs (`c_abi_v1::CODEC_BIT_*`), or `0`
    /// when [`Self::PORTABLE_ENABLED`] is `false`.
    const PORTABLE_CODEC_MASK: u8 = 0;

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
    /// `lease.endpoint_ptr` must have been produced by `into_native_endpoint`
    /// for a service with a compatible `ABI_REPORT` and must remain live while
    /// cloned.
    #[cfg(not(target_arch = "wasm32"))]
    unsafe fn from_native_endpoint(lease: cordis_plugin_abi::stabby_v1::AbiNativeServiceLease) -> Self;

    /// Reconstructs a typed service client backed by a `Portable` transport
    /// when [`Self::PORTABLE_ENABLED`] is `true`.
    fn from_portable_transport_contract(_transport: Arc<dyn PortableTransport>) -> Option<Self> {
        None
    }

    /// Dispatches a portable wire invocation for guest-side dispatch (such as
    /// `wasm32` `invoke-service` callbacks) when [`Self::PORTABLE_ENABLED`] is `true`.
    fn dispatch_portable_contract<'a>(
        &'a self,
        _method: &'a str,
        _codec: WireCodec,
        _payload: &'a [u8],
    ) -> Option<BoxFuture<'a, PluginResult<AlignedBytes16>>> {
        None
    }

    /// Converts this service handle into a raw `Portable` dispatch endpoint
    /// `(state, dispatch_fn, drop_fn)` when [`Self::PORTABLE_ENABLED`] is `true`.
    #[cfg(not(target_arch = "wasm32"))]
    fn into_portable_endpoint(
        self,
    ) -> Option<(
        *mut core::ffi::c_void,
        cordis_plugin_abi::stabby_v1::PortableDispatchFn,
        extern "C" fn(*mut core::ffi::c_void),
    )> {
        None
    }
}

/// Blanket trait uniting [`CordisServiceContract`] with `cordis_core::Service`
/// under `host-static`, and equating to [`CordisServiceContract`] in thin
/// `cdylib` builds.
#[cfg(feature = "host-static")]
pub trait CordisServiceBound: CordisServiceContract + cordis_core::Service {}
#[cfg(feature = "host-static")]
impl<T: CordisServiceContract + cordis_core::Service> CordisServiceBound for T {}

/// Blanket trait equating to [`CordisServiceContract`] in thin `cdylib` builds.
#[cfg(not(feature = "host-static"))]
pub trait CordisServiceBound: CordisServiceContract {}
#[cfg(not(feature = "host-static"))]
impl<T: CordisServiceContract> CordisServiceBound for T {}

/// Log severity level routed via [`Context::log`] to the host tracing/logging
/// subscriber.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LogLevel {
    /// Error severity (`0`).
    Error = 0,
    /// Warning severity (`1`).
    Warn = 1,
    /// Informational severity (`2`).
    Info = 2,
    /// Debug severity (`3`).
    Debug = 3,
    /// Trace severity (`4`).
    Trace = 4,
}

/// Backend-agnostic handle for an effect cleanup registered via
/// [`Context::effect`] or [`Context::effect_sync`].
pub struct SdkEffectRegistration {
    #[cfg(feature = "host-static")]
    core: Option<cordis_core::effect::EffectRegistration>,
}

impl SdkEffectRegistration {
    #[cfg(feature = "host-static")]
    fn from_core(reg: cordis_core::effect::EffectRegistration) -> Self {
        Self { core: Some(reg) }
    }

    fn host_owned() -> Self {
        Self {
            #[cfg(feature = "host-static")]
            core: None,
        }
    }

    /// Cancels this effect registration on static `Core` backends.
    pub fn cancel(self) {
        #[cfg(feature = "host-static")]
        if let Some(reg) = self.core {
            let _ = reg.disarm();
        }
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::effect::EffectRegistration> for SdkEffectRegistration {
    fn from(reg: cordis_core::effect::EffectRegistration) -> Self {
        Self::from_core(reg)
    }
}

/// Backend-agnostic error returned when registering an effect cleanup fails.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SdkEffectRegistrationError {
    /// The target plugin generation context is already disposed or inactive.
    #[error("plugin context is inactive or disposed")]
    InactiveContext,
    /// The host rejected effect registration with a diagnostic message.
    #[error("effect registration failed: {0}")]
    Host(String),
}

#[cfg(feature = "host-static")]
impl From<cordis_core::effect::EffectRegistrationError> for SdkEffectRegistrationError {
    fn from(err: cordis_core::effect::EffectRegistrationError) -> Self {
        match err {
            cordis_core::effect::EffectRegistrationError::InactiveContext => Self::InactiveContext,
            other => Self::Host(other.to_string()),
        }
    }
}

impl From<SdkEffectRegistrationError> for PluginError {
    fn from(err: SdkEffectRegistrationError) -> Self {
        Self::with_code("cordis/effect-registration", err.to_string())
    }
}

/// Backend-agnostic handle for a published service occurrence returned by
/// [`Context::provide`].
///
/// Calling [`ServicePublicationHandle::remove`] idempotently withdraws the
/// service across both static `Core` (`ServicePublication::remove`) and dynamic
/// `Stabby` (`AbiHostVtable::unpublish_service`) backends.
pub struct ServicePublicationHandle<S: CordisServiceBound> {
    inner: ServicePublicationInner<S>,
}

enum ServicePublicationInner<S: CordisServiceBound> {
    #[cfg(feature = "host-static")]
    Core(cordis_core::service::ServicePublication<S>),
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    CoreMultiLane {
        remove_fn: Option<Box<dyn FnOnce() -> Result<(), String> + Send + Sync>>,
        _marker: core::marker::PhantomData<fn() -> S>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        pub_id: u64,
        removed: AtomicBool,
        _marker: core::marker::PhantomData<fn() -> S>,
    },
    #[cfg(target_arch = "wasm32")]
    Wasm {
        pub_id: u64,
        callback_id: u32,
        removed: std::sync::atomic::AtomicBool,
        _marker: core::marker::PhantomData<fn() -> S>,
    },
}

impl<S: CordisServiceBound> ServicePublicationHandle<S> {
    #[cfg(feature = "host-static")]
    fn from_core(pub_: cordis_core::service::ServicePublication<S>) -> Self {
        Self {
            inner: ServicePublicationInner::Core(pub_),
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    fn from_core_multi_lane(
        remove_fn: Box<dyn FnOnce() -> Result<(), String> + Send + Sync>,
    ) -> Self {
        Self {
            inner: ServicePublicationInner::CoreMultiLane {
                remove_fn: Some(remove_fn),
                _marker: core::marker::PhantomData,
            },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn from_stabby(host: cordis_plugin_abi::stabby_v1::AbiHostContext, pub_id: u64) -> Self {
        Self {
            inner: ServicePublicationInner::Stabby {
                host,
                pub_id,
                removed: AtomicBool::new(false),
                _marker: core::marker::PhantomData,
            },
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn from_wasm(pub_id: u64, callback_id: u32) -> Self {
        Self {
            inner: ServicePublicationInner::Wasm {
                pub_id,
                callback_id,
                removed: std::sync::atomic::AtomicBool::new(false),
                _marker: core::marker::PhantomData,
            },
        }
    }

    /// Returns the host-assigned publication ID when backed by `Stabby`, or
    /// `None` on static `Core` backends.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn pub_id(&self) -> Option<u64> {
        match &self.inner {
            #[cfg(feature = "host-static")]
            ServicePublicationInner::Core(_) => None,
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ServicePublicationInner::CoreMultiLane { .. } => None,
            ServicePublicationInner::Stabby { pub_id, .. } => Some(*pub_id),
        }
    }

    /// Replaces the published service instance in place (static `Core` backend).
    #[cfg(feature = "host-static")]
    pub fn set(&self, service: Arc<S>) -> Result<(), ServiceError>
    where
        S: cordis_core::Service,
    {
        match &self.inner {
            ServicePublicationInner::Core(pub_) => {
                pub_.set(service)?;
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            ServicePublicationInner::CoreMultiLane { .. }
            | ServicePublicationInner::Stabby { .. } => Err(ServiceError::Bridge(
                "in-place service replacement is only supported on static Core publications"
                    .to_owned(),
            )),
            #[cfg(target_arch = "wasm32")]
            ServicePublicationInner::Wasm { .. } => Err(ServiceError::Bridge(
                "in-place service replacement is only supported on static Core publications"
                    .to_owned(),
            )),
        }
    }

    /// Idempotently withdraws this service publication from the runtime.
    pub fn remove(self) -> Result<(), ServiceError>
    where
        S: CordisServiceBound,
    {
        match self.inner {
            #[cfg(feature = "host-static")]
            ServicePublicationInner::Core(pub_) => {
                pub_.remove()?;
                Ok(())
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ServicePublicationInner::CoreMultiLane { mut remove_fn, .. } => {
                if let Some(f) = remove_fn.take() {
                    f().map_err(ServiceError::Bridge)?;
                }
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            ServicePublicationInner::Stabby {
                host,
                pub_id,
                removed,
                ..
            } => {
                if removed.swap(true, Ordering::AcqRel) {
                    return Ok(());
                }
                let Some(vtable) = (unsafe { host_vtable(&host) }) else {
                    return Err(ServiceError::Host {
                        status: cordis_plugin_abi::c_abi_v1::STATUS_INVALID_ARGUMENT,
                    });
                };
                match (vtable.unpublish_service)(host.host_data, pub_id) {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { message, .. } => {
                        Err(ServiceError::Bridge(message.as_str().to_owned()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(ServiceError::Bridge(diagnostic.as_str().to_owned()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            ServicePublicationInner::Wasm {
                pub_id,
                callback_id,
                removed,
                ..
            } => {
                if removed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    return Ok(());
                }
                match crate::wasm_host::unpublish_service(pub_id) {
                    Ok(()) => {
                        crate::wasm_host::unregister_service_callback(callback_id);
                        Ok(())
                    }
                    Err(e) => {
                        removed.store(false, std::sync::atomic::Ordering::Release);
                        Err(ServiceError::Bridge(e.to_string()))
                    }
                }
            }
        }
    }
}

/// Handle returned by [`Context::provide_dynamic_portable_service`] for
/// idempotently withdrawing a dynamically published `Portable` service.
pub struct DynamicServicePublicationHandle {
    remove_fn: Option<Box<dyn FnOnce() -> Result<(), ServiceError> + Send + Sync>>,
}

impl DynamicServicePublicationHandle {
    /// Idempotently withdraws this dynamic `Portable` service publication.
    pub fn remove(mut self) -> Result<(), ServiceError> {
        if let Some(f) = self.remove_fn.take() {
            f()?;
        }
        Ok(())
    }
}

#[cfg(feature = "host-static")]
impl<S: CordisServiceBound> From<cordis_core::service::ServicePublication<S>> for ServicePublicationHandle<S> {
    fn from(pub_: cordis_core::service::ServicePublication<S>) -> Self {
        Self::from_core(pub_)
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct StabbyHandleGuard {
    host: cordis_plugin_abi::stabby_v1::AbiHostContext,
    kind: u8,
    id: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for StabbyHandleGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StabbyHandleGuard")
            .field("kind", &self.kind)
            .field("id", &self.id)
            .finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for StabbyHandleGuard {
    fn drop(&mut self) {
        if self.id != 0
            && let Some(vtable) = unsafe { host_vtable(&self.host) }
        {
            (vtable.drop_handle)(self.host.host_data, self.kind, self.id);
        }
    }
}

/// Backend-agnostic handle for an isolated `ServiceRealm`.
///
/// On `Stabby` (`cdylib`) backends, dropping the last clone releases the host
/// handle via `AbiHostVtable::drop_handle(HANDLE_KIND_SERVICE_REALM, id)`.
#[derive(Clone, Debug)]
pub struct SdkServiceRealm {
    inner: SdkServiceRealmInner,
}

#[derive(Clone, Debug)]
enum SdkServiceRealmInner {
    #[cfg(feature = "host-static")]
    Core(cordis_core::ServiceRealm),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby(Arc<StabbyHandleGuard>),
    #[cfg(target_arch = "wasm32")]
    Wasm(Arc<crate::wasm_host::WasmHandleGuard>),
}

impl SdkServiceRealm {
    #[cfg(not(target_arch = "wasm32"))]
    fn from_stabby(host: cordis_plugin_abi::stabby_v1::AbiHostContext, id: u64) -> Self {
        Self {
            inner: SdkServiceRealmInner::Stabby(Arc::new(StabbyHandleGuard {
                host,
                kind: cordis_plugin_abi::c_abi_v1::HANDLE_KIND_SERVICE_REALM,
                id,
            })),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stabby_null() -> Self {
        Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL, 0)
    }

    #[cfg(target_arch = "wasm32")]
    fn from_wasm(id: u64) -> Self {
        Self {
            inner: SdkServiceRealmInner::Wasm(Arc::new(crate::wasm_host::WasmHandleGuard {
                kind: cordis_plugin_abi::c_abi_v1::HANDLE_KIND_SERVICE_REALM,
                id,
            })),
        }
    }

    /// Returns the host-assigned handle ID when backed by `Stabby` or `Wasm`,
    /// or `None` on static `Core` backends.
    #[must_use]
    pub fn handle_id(&self) -> Option<u64> {
        match &self.inner {
            #[cfg(feature = "host-static")]
            SdkServiceRealmInner::Core(_) => None,
            #[cfg(not(target_arch = "wasm32"))]
            SdkServiceRealmInner::Stabby(guard) => Some(guard.id),
            #[cfg(target_arch = "wasm32")]
            SdkServiceRealmInner::Wasm(guard) => Some(guard.id),
        }
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::ServiceRealm> for SdkServiceRealm {
    fn from(realm: cordis_core::ServiceRealm) -> Self {
        Self {
            inner: SdkServiceRealmInner::Core(realm),
        }
    }
}

/// Backend-agnostic error returned by [`Context::with_service_realms`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SdkRealmMappingError {
    /// Invalid or incompatible service realm mapping.
    #[error("invalid service realm mapping: {0}")]
    Invalid(String),
}

#[cfg(feature = "host-static")]
impl From<cordis_core::service::RealmMappingError> for SdkRealmMappingError {
    fn from(err: cordis_core::service::RealmMappingError) -> Self {
        Self::Invalid(err.to_string())
    }
}

impl From<SdkRealmMappingError> for PluginError {
    fn from(err: SdkRealmMappingError) -> Self {
        Self::with_code("cordis/realm-mapping", err.to_string())
    }
}

/// Backend-agnostic handle for an event routing `Scope`.
///
/// On `Stabby` (`cdylib`) backends, dropping the last clone releases the host
/// handle via `AbiHostVtable::drop_handle(HANDLE_KIND_SCOPE, id)`.
#[derive(Clone, Debug)]
pub struct SdkScope {
    inner: SdkScopeInner,
}

#[derive(Clone, Debug)]
enum SdkScopeInner {
    #[cfg(feature = "host-static")]
    Core(cordis_core::event::Scope),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby(Arc<StabbyHandleGuard>),
    #[cfg(target_arch = "wasm32")]
    Wasm(Arc<crate::wasm_host::WasmHandleGuard>),
}

impl SdkScope {
    #[cfg(not(target_arch = "wasm32"))]
    fn from_stabby(host: cordis_plugin_abi::stabby_v1::AbiHostContext, id: u64) -> Self {
        Self {
            inner: SdkScopeInner::Stabby(Arc::new(StabbyHandleGuard {
                host,
                kind: cordis_plugin_abi::c_abi_v1::HANDLE_KIND_SCOPE,
                id,
            })),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stabby_null() -> Self {
        Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL, 0)
    }

    #[cfg(target_arch = "wasm32")]
    fn from_wasm(id: u64) -> Self {
        Self {
            inner: SdkScopeInner::Wasm(Arc::new(crate::wasm_host::WasmHandleGuard {
                kind: cordis_plugin_abi::c_abi_v1::HANDLE_KIND_SCOPE,
                id,
            })),
        }
    }

    /// Returns the host-assigned handle ID when backed by `Stabby` or `Wasm`,
    /// or `None` on static `Core` backends.
    #[must_use]
    pub fn handle_id(&self) -> Option<u64> {
        match &self.inner {
            #[cfg(feature = "host-static")]
            SdkScopeInner::Core(_) => None,
            #[cfg(not(target_arch = "wasm32"))]
            SdkScopeInner::Stabby(guard) => Some(guard.id),
            #[cfg(target_arch = "wasm32")]
            SdkScopeInner::Wasm(guard) => Some(guard.id),
        }
    }

    #[cfg(feature = "host-static")]
    fn as_core(&self) -> Option<cordis_core::event::Scope> {
        match &self.inner {
            SdkScopeInner::Core(scope) => Some(scope.clone()),
            #[cfg(not(target_arch = "wasm32"))]
            SdkScopeInner::Stabby(_) => None,
            #[cfg(target_arch = "wasm32")]
            SdkScopeInner::Wasm(_) => None,
        }
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::Scope> for SdkScope {
    fn from(scope: cordis_core::event::Scope) -> Self {
        Self {
            inner: SdkScopeInner::Core(scope),
        }
    }
}

/// Backend-agnostic handle for a registered event listener.
pub struct SdkListenerRegistration {
    #[cfg(feature = "host-static")]
    core: Option<cordis_core::event::ListenerRegistration>,
}

impl SdkListenerRegistration {
    #[cfg(feature = "host-static")]
    fn from_core(reg: cordis_core::event::ListenerRegistration) -> Self {
        Self { core: Some(reg) }
    }

    /// Cancels the listener registration on static `Core` backends.
    pub fn cancel(self) {
        #[cfg(feature = "host-static")]
        if let Some(reg) = self.core {
            let _ = reg.remove();
        }
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::ListenerRegistration> for SdkListenerRegistration {
    fn from(reg: cordis_core::event::ListenerRegistration) -> Self {
        Self::from_core(reg)
    }
}

/// Backend-agnostic error returned when registering an event listener fails.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SdkListenerRegistrationError {
    /// Event listener registration failed.
    #[error("event listener registration failed: {0}")]
    Failed(String),
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::ListenerRegistrationError> for SdkListenerRegistrationError {
    fn from(err: cordis_core::event::ListenerRegistrationError) -> Self {
        Self::Failed(err.to_string())
    }
}

impl From<SdkListenerRegistrationError> for PluginError {
    fn from(err: SdkListenerRegistrationError) -> Self {
        Self::with_code("cordis/event-registration", err.to_string())
    }
}

/// Backend-agnostic error returned when event dispatch fails.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SdkDispatchError {
    /// Event dispatch failed.
    #[error("event dispatch failed: {0}")]
    Failed(String),
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::DispatchError> for SdkDispatchError {
    fn from(err: cordis_core::event::DispatchError) -> Self {
        Self::Failed(err.to_string())
    }
}

impl From<SdkDispatchError> for PluginError {
    fn from(err: SdkDispatchError) -> Self {
        Self::with_code("cordis/event-dispatch", err.to_string())
    }
}

/// Service publication or lookup failure surfaced on [`Context`].
#[derive(Debug, Error)]
pub enum ServiceError {
    /// Publishing a service into the current slot failed (static `Core`).
    #[cfg(feature = "host-static")]
    #[error(transparent)]
    Publish(#[from] cordis_core::service::ServicePublishError),
    /// Looking up a service in the current realm failed (static `Core`).
    #[cfg(feature = "host-static")]
    #[error(transparent)]
    Lookup(#[from] cordis_core::service::ServiceLookupError),
    /// Mutating or removing a published service failed (static `Core`).
    #[cfg(feature = "host-static")]
    #[error(transparent)]
    Control(#[from] cordis_core::service::ServiceControlError),
    /// Requested service is not currently published or available in this realm.
    #[error("service `{name}` is unavailable in the active realm")]
    Unavailable {
        /// Canonical service slot name.
        name: String,
    },
    /// Host FFI service operation failed with a non-OK ABI status code.
    #[error("host service operation failed with ABI status {status}")]
    Host {
        /// Numeric ABI status code returned by the host.
        status: i32,
    },
    /// Bridging or atomic multi-lane publication failed.
    #[error("service bridge failed: {0}")]
    Bridge(String),
}

impl From<ServiceError> for PluginError {
    fn from(err: ServiceError) -> Self {
        Self::with_code("cordis/service", err.to_string())
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::service::ServicePublishError> for PluginError {
    fn from(err: cordis_core::service::ServicePublishError) -> Self {
        Self::with_code("cordis/service-publish", err.to_string())
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::service::ServiceLookupError> for PluginError {
    fn from(err: cordis_core::service::ServiceLookupError) -> Self {
        Self::with_code("cordis/service-lookup", err.to_string())
    }
}

/// Dynamic client for invoking a `Portable` service by string name without a
/// compile-time Rust trait definition (e.g., polyglot or Wasm services).
#[derive(Clone)]
pub struct DynamicPortableClient {
    service_name: String,
    codec: WireCodec,
    transport: Arc<dyn PortableTransport>,
}

impl DynamicPortableClient {
    /// Wraps an explicit [`PortableTransport`] behind a dynamic client handle.
    #[must_use]
    pub fn from_transport(
        service_name: impl Into<String>,
        codec: WireCodec,
        transport: Arc<dyn PortableTransport>,
    ) -> Self {
        Self {
            service_name: service_name.into(),
            codec,
            transport,
        }
    }

    /// Returns the target service slot name.
    #[must_use]
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// Returns the negotiated wire codec for this client.
    #[must_use]
    pub const fn codec(&self) -> WireCodec {
        self.codec
    }

    /// Invokes `method` with a raw pre-encoded payload in [`Self::codec`].
    pub async fn call_raw(&self, method: &str, payload: &[u8]) -> PluginResult<Vec<u8>> {
        self.transport
            .invoke(method, AlignedBytes16::from_slice(payload))
            .await
            .map(|b| b.as_slice().to_vec())
    }

    /// Invokes `method` with a pre-encoded 16-byte-aligned payload in
    /// [`Self::codec`], returning the aligned response buffer with zero copy.
    pub async fn call_raw_aligned(
        &self,
        method: &str,
        payload: AlignedBytes16,
    ) -> PluginResult<AlignedBytes16> {
        self.transport.invoke(method, payload).await
    }

    /// Encodes `request`, invokes `method`, and decodes `Resp` using
    /// [`Self::codec`].
    pub async fn call<Req, Resp>(&self, method: &str, request: &Req) -> PluginResult<Resp>
    where
        Req: CordisPortableCodec,
        Resp: CordisPortableCodec,
    {
        let req_bytes = request.encode_wire(self.codec)?;
        let resp_bytes = self.call_raw_aligned(method, req_bytes).await?;
        Resp::decode_wire(self.codec, &resp_bytes)
    }

    /// Encodes `request`, invokes `method`, and returns a zero-copy
    /// [`ArchivedView<Resp>`] when [`Self::codec`] is [`WireCodec::Rkyv`].
    pub async fn call_archived<Req, Resp>(
        &self,
        method: &str,
        request: &Req,
    ) -> PluginResult<ArchivedView<Resp>>
    where
        Req: CordisPortableCodec,
        Resp: rkyv::Archive,
        Resp::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        >,
    {
        if self.codec != WireCodec::Rkyv {
            return Err(PluginError::with_code(
                "cordis/codec-unsupported",
                format!(
                    "DynamicPortableClient::call_archived requires WireCodec::Rkyv, got {:?}",
                    self.codec
                ),
            ));
        }
        let req_bytes = request.encode_wire(WireCodec::Rkyv)?;
        let resp_bytes = self.call_raw_aligned(method, req_bytes).await?;
        ArchivedView::access(resp_bytes)
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct StabbyPortableTransport {
    host: cordis_plugin_abi::stabby_v1::AbiHostContext,
    service_name: String,
    codec: WireCodec,
}

#[cfg(not(target_arch = "wasm32"))]
impl PortableTransport for StabbyPortableTransport {
    fn codec(&self) -> WireCodec {
        self.codec
    }

    fn invoke_sync(
        &self,
        method: &str,
        _payload: AlignedBytes16,
    ) -> Result<AlignedBytes16, PluginError> {
        Err(PluginError::with_code(
            "cordis/portable-sync-unsupported",
            format!(
                "portable service `{}.{method}` requires async invocation over stabby ABI",
                self.service_name
            ),
        ))
    }

    fn invoke<'a>(
        &'a self,
        method: &'a str,
        payload: AlignedBytes16,
    ) -> Pin<Box<dyn Future<Output = Result<AlignedBytes16, PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(vtable) = (unsafe { host_vtable(&self.host) }) else {
                return Err(PluginError::with_code(
                    "cordis/invalid-host",
                    "null host vtable",
                ));
            };
            let res = (vtable.call_portable_service)(
                self.host.host_data,
                self.service_name.as_ptr(),
                self.service_name.len(),
                self.codec.to_bit(),
                method.as_ptr(),
                method.len(),
                payload.as_ptr(),
                payload.len(),
            )
            .await;
            match res {
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { codec, payload } => {
                    if codec != self.codec.to_abi_tag() {
                        return Err(PluginError::with_code(
                            "cordis/codec-mismatch",
                            format!(
                                "portable service `{}.{method}` returned codec tag {codec}, expected {}",
                                self.service_name,
                                self.codec.to_abi_tag()
                            ),
                        ));
                    }
                    Ok(AlignedBytes16::from_abi_owned_bytes(payload))
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Err(PluginError::with_code(
                    "cordis/portable-miss",
                    format!(
                        "portable service `{}.{method}` returned miss",
                        self.service_name
                    ),
                )),
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                    Err(PluginError::with_code(code.as_str(), message.as_str()))
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                    Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                }
            }
        })
    }

    fn stream_context(&self) -> Option<Context> {
        Some(Context::from_stabby(self.host.clone()))
    }
}

#[cfg(target_arch = "wasm32")]
struct WasmPortableTransport {
    ctx_handle: Arc<crate::wasm_host::WasmContextHandle>,
    service_name: String,
    codec: WireCodec,
}

#[cfg(target_arch = "wasm32")]
impl PortableTransport for WasmPortableTransport {
    fn codec(&self) -> WireCodec {
        self.codec
    }

    fn invoke_sync(
        &self,
        method: &str,
        payload: AlignedBytes16,
    ) -> Result<AlignedBytes16, PluginError> {
        let ctx_id = self.ctx_handle.handle_id()?;
        let (resp_codec, bytes) = crate::wasm_host::call_service(
            ctx_id,
            &self.service_name,
            &self.service_name,
            self.codec,
            method,
            payload.as_slice(),
        )?;
        if resp_codec != self.codec {
            return Err(PluginError::with_code(
                "cordis/codec-mismatch",
                format!(
                    "portable service `{}.{method}` returned codec {resp_codec:?}, expected {:?}",
                    self.service_name, self.codec
                ),
            ));
        }
        Ok(AlignedBytes16::from_vec(bytes))
    }

    fn invoke<'a>(
        &'a self,
        method: &'a str,
        payload: AlignedBytes16,
    ) -> Pin<Box<dyn Future<Output = Result<AlignedBytes16, PluginError>> + Send + 'a>> {
        let res = self.invoke_sync(method, payload);
        Box::pin(async move { res })
    }

    fn stream_context(&self) -> Option<Context> {
        Some(Context {
            backend: ContextBackend::Wasm {
                ctx_handle: Arc::clone(&self.ctx_handle),
            },
        })
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
struct CoreBridgePortableTransport {
    ctx: cordis_core::Context,
    tasks: Arc<TaskScopeInner>,
    bridge: cordis_plugin_abi::core_bridge::NativeBridgeService,
    service_name: String,
    codec: WireCodec,
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl PortableTransport for CoreBridgePortableTransport {
    fn codec(&self) -> WireCodec {
        self.codec
    }

    fn invoke_sync(
        &self,
        method: &str,
        _payload: AlignedBytes16,
    ) -> Result<AlignedBytes16, PluginError> {
        Err(PluginError::with_code(
            "cordis/portable-sync-unsupported",
            format!(
                "portable service `{}.{method}` requires async invocation over native bridge",
                self.service_name
            ),
        ))
    }

    fn invoke<'a>(
        &'a self,
        method: &'a str,
        payload: AlignedBytes16,
    ) -> Pin<Box<dyn Future<Output = Result<AlignedBytes16, PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let res = self
                .bridge
                .ops()
                .call_portable(
                    &self.ctx,
                    &self.service_name,
                    self.codec.to_bit(),
                    method,
                    payload.as_slice().to_vec(),
                )
                .await;
            match res {
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { codec, payload } => {
                    if codec != self.codec.to_abi_tag() {
                        return Err(PluginError::with_code(
                            "cordis/codec-mismatch",
                            format!(
                                "portable service `{}.{method}` returned codec tag {codec}, expected {}",
                                self.service_name,
                                self.codec.to_abi_tag()
                            ),
                        ));
                    }
                    Ok(AlignedBytes16::from_abi_owned_bytes(payload))
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Err(PluginError::with_code(
                    "cordis/portable-miss",
                    format!(
                        "portable service `{}.{method}` returned miss",
                        self.service_name
                    ),
                )),
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                    Err(PluginError::with_code(code.as_str(), message.as_str()))
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                    Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                }
            }
        })
    }

    fn stream_context(&self) -> Option<Context> {
        Some(Context {
            backend: ContextBackend::Core {
                inner: self.ctx.clone(),
                tasks: Arc::clone(&self.tasks),
            },
        })
    }
}

/// Configuration validation error returned during plugin preparation before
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

/// Typed plugin configuration trait validated synchronously before lifecycle
/// admission.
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

#[cfg(feature = "host-static")]
impl From<cordis_core::effect::EffectRegistrationError> for PluginError {
    fn from(err: cordis_core::effect::EffectRegistrationError) -> Self {
        Self::with_code("cordis/effect-registration", err.to_string())
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::ListenerRegistrationError> for PluginError {
    fn from(err: cordis_core::event::ListenerRegistrationError) -> Self {
        Self::with_code("cordis/event-registration", err.to_string())
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::DispatchError> for PluginError {
    fn from(err: cordis_core::event::DispatchError) -> Self {
        Self::with_code("cordis/event-dispatch", err.to_string())
    }
}

#[cfg(feature = "host-static")]
impl From<cordis_core::event::InvocationFailure> for PluginError {
    fn from(err: cordis_core::event::InvocationFailure) -> Self {
        Self::with_code("cordis/event-invocation", err.to_string())
    }
}

/// Convenience result alias for plugin entrypoints.
pub type PluginResult<T = ()> = Result<T, PluginError>;

#[cfg(feature = "host-static")]
#[derive(Debug, Default)]
struct TaskScopeState {
    closing: bool,
    active_tasks: usize,
}

#[cfg(feature = "host-static")]
struct TaskScopeInner {
    state: Mutex<TaskScopeState>,
    cancel_notify: tokio::sync::Notify,
    drain_notify: tokio::sync::Notify,
}

#[cfg(feature = "host-static")]
impl TaskScopeInner {
    fn new() -> Self {
        Self {
            state: Mutex::new(TaskScopeState::default()),
            cancel_notify: tokio::sync::Notify::new(),
            drain_notify: tokio::sync::Notify::new(),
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

#[cfg(feature = "host-static")]
struct TaskGuard {
    inner: Option<Arc<TaskScopeInner>>,
}

#[cfg(feature = "host-static")]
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
    #[cfg(feature = "host-static")]
    join: Option<JoinHandle<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    stabby_abort: Option<(Arc<AtomicBool>, Arc<Notify>)>,
}

impl<T> TaskHandle<T> {
    /// Awaits the task result, returning `None` if the task was cancelled
    /// because the owning plugin generation disposed, updated, restarted, or
    /// was explicitly aborted via [`TaskHandle::abort`].
    pub async fn join(self) -> Option<T> {
        #[cfg(feature = "host-static")]
        if let Some(join) = self.join {
            let _ = join.await;
        }
        self.result_rx.await.ok().flatten()
    }

    /// Explicitly aborts the background task early.
    pub fn abort(&self) {
        #[cfg(feature = "host-static")]
        if let Some(join) = &self.join {
            join.abort();
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((flag, notify)) = &self.stabby_abort {
            flag.store(true, Ordering::Release);
            notify.notify_waiters();
        }
    }
}

#[derive(Clone)]
enum ContextBackend {
    #[cfg(feature = "host-static")]
    Core {
        inner: cordis_core::Context,
        tasks: Arc<TaskScopeInner>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby(cordis_plugin_abi::stabby_v1::AbiHostContext),
    #[cfg(target_arch = "wasm32")]
    Wasm {
        ctx_handle: Arc<crate::wasm_host::WasmContextHandle>,
    },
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
    #[cfg(feature = "host-static")]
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

    /// Creates a root Wasm Component execution context (`ctx_handle = 0`).
    #[cfg(target_arch = "wasm32")]
    pub fn from_wasm_root() -> Self {
        Self {
            backend: ContextBackend::Wasm {
                ctx_handle: Arc::new(crate::wasm_host::WasmContextHandle::root()),
            },
        }
    }

    #[cfg(feature = "host-static")]
    fn core_parts(&self) -> Option<(&cordis_core::Context, &Arc<TaskScopeInner>)> {
        match &self.backend {
            ContextBackend::Core { inner, tasks } => Some((inner, tasks)),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(_) => None,
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => None,
        }
    }

    /// Returns a reference to the underlying `cordis_core::Context` (static
    /// target).
    ///
    /// # Panics
    /// Panics if called on a dynamic `Stabby` (`cdylib`) backend context.
    #[cfg(feature = "host-static")]
    pub fn inner(&self) -> &cordis_core::Context {
        self.core_parts()
            .expect("Context::inner() requires a static Core backend")
            .0
    }

    /// Routes a structured log message to the host's tracing/logging subscriber.
    pub fn log(&self, level: LogLevel, target: &str, message: &str) {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { .. } => {
                let _ = (level, target, message);
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if let Some(vtable) = unsafe { host_vtable(host) } {
                    (vtable.log)(
                        host.host_data,
                        level as u8,
                        target.as_ptr(),
                        target.len(),
                        message.as_ptr(),
                        message.len(),
                    );
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => {
                // `cordis:plugin/host@0.2.0` has no WIT `log` import; no-op local fallback.
                let _ = (level, target, message);
            }
        }
    }

    /// Registers an asynchronous cleanup callback tied to this plugin
    /// generation (alias for [`Context::effect`]).
    pub fn on_dispose<F, Fut>(
        &self,
        cleanup: F,
    ) -> Result<SdkEffectRegistration, SdkEffectRegistrationError>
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
    ) -> Result<SdkEffectRegistration, SdkEffectRegistrationError>
    where
        F: FnOnce() + Send + 'static,
    {
        self.effect_sync(cleanup)
    }

    /// Returns the canonical plugin ID of the active service caller, if
    /// invoked inside a caller-attributed service call.
    pub fn caller_plugin_id(&self) -> Option<String> {
        match &self.backend {
            #[cfg(feature = "host-static")]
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
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => {
                // Non-WIT local fallback: read ambient caller TLS if bound, else fail-closed `None`.
                crate::permissions::current_caller_plugin_id()
            }
        }
    }

    /// Returns `true` if the active service caller has been granted
    /// `permission_id` (fail-closed outside caller-attributed calls).
    pub fn caller_has_permission(&self, permission_id: &str) -> bool {
        match &self.backend {
            #[cfg(feature = "host-static")]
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
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => {
                // Non-WIT local fallback: check ambient caller TLS (fail-closed `false`).
                crate::permissions::current_caller_has_permission(permission_id)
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
            #[cfg(feature = "host-static")]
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
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => {
                // Non-WIT local fallback: check ambient container dir TLS; otherwise fail closed.
                if let Some(dir) = crate::permissions::current_container_dir(kind) {
                    return Ok(dir);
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
    pub fn effect<F, Fut>(
        &self,
        cleanup: F,
    ) -> Result<SdkEffectRegistration, SdkEffectRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => inner
                .effect(move || async move {
                    cleanup().await;
                    Ok::<(), std::convert::Infallible>(())
                })
                .map(SdkEffectRegistration::from_core)
                .map_err(SdkEffectRegistrationError::from),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(SdkEffectRegistrationError::InactiveContext);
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
                    Ok(SdkEffectRegistration::host_owned())
                } else {
                    Err(SdkEffectRegistrationError::InactiveContext)
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                if ctx_handle.handle_id().is_err() {
                    return Err(SdkEffectRegistrationError::InactiveContext);
                }
                crate::wasm_host::register_cleanup(Box::new(move || Box::pin(cleanup())));
                Ok(SdkEffectRegistration::host_owned())
            }
        }
    }

    /// Registers a synchronous cleanup callback tied to this plugin generation.
    pub fn effect_sync<F>(
        &self,
        cleanup: F,
    ) -> Result<SdkEffectRegistration, SdkEffectRegistrationError>
    where
        F: FnOnce() + Send + 'static,
    {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => inner
                .effect_sync(move || {
                    cleanup();
                    Ok::<(), std::convert::Infallible>(())
                })
                .map(SdkEffectRegistration::from_core)
                .map_err(SdkEffectRegistrationError::from),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(SdkEffectRegistrationError::InactiveContext);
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
                let status = (vtable.register_effect)(
                    host.host_data,
                    run_cleanup::<F>,
                    raw,
                    drop_cleanup::<F>,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    Ok(SdkEffectRegistration::host_owned())
                } else {
                    Err(SdkEffectRegistrationError::InactiveContext)
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                if ctx_handle.handle_id().is_err() {
                    return Err(SdkEffectRegistrationError::InactiveContext);
                }
                crate::wasm_host::register_sync_cleanup(Box::new(cleanup));
                Ok(SdkEffectRegistration::host_owned())
            }
        }
    }

    /// Spawns a generation-owned background task on the host Tokio runtime.
    pub fn spawn_task<F, T>(&self, future: F) -> Option<TaskHandle<T>>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        match &self.backend {
            #[cfg(feature = "host-static")]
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
                let abort_flag = Arc::new(AtomicBool::new(false));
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
                    if task_abort_flag.load(Ordering::Acquire) {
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
                        #[cfg(feature = "host-static")]
                        join: None,
                        stabby_abort: Some((abort_flag, abort_notify)),
                    })
                } else {
                    None
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => {
                let _ = future;
                None
            }
        }
    }

    /// Opens a typed, credit-flow-controlled, generation-bound stream pair
    /// (`CordisStreamTx<T>`, `CordisStreamRx<T>`).
    ///
    /// - On same-process Static (`Core`) backends, items move directly through
    ///   an in-memory bounded credit queue with zero serialization.
    /// - Across `Stabby`, `Wasm`, or `Portable` boundaries, frames travel over
    ///   negotiated [`WireCodec`] + [`AlignedBytes16`] (raw byte passthrough
    ///   when `T = AlignedBytes16`).
    pub fn open_stream<T>(
        &self,
        initial_credit: usize,
    ) -> PluginResult<(CordisStreamTx<T>, CordisStreamRx<T>)>
    where
        T: CordisPortableCodec + Send + Sync + 'static,
    {
        crate::stream::open_stream_on_context(self, initial_credit)
    }

    /// Opens a typed, credit-flow-controlled, generation-bound stream pair with
    /// an explicit [`WireCodec`] for cross-ABI (`Stabby` / `Wasm`) transport.
    pub fn open_stream_with_codec<T>(
        &self,
        initial_credit: usize,
        codec: WireCodec,
    ) -> PluginResult<(CordisStreamTx<T>, CordisStreamRx<T>)>
    where
        T: CordisPortableCodec + Send + Sync + 'static,
    {
        crate::stream::open_stream_on_context_with_codec(self, initial_credit, codec)
    }

    /// Publishes a typed `#[cordis_service]` into this context's active service
    /// realm for the current generation.
    pub fn provide<S: CordisServiceBound>(
        &self,
        service: S,
    ) -> Result<ServicePublicationHandle<S>, ServiceError> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                #[cfg(not(target_arch = "wasm32"))]
                if let Ok(bridge) =
                    inner.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let bridged = service.clone();
                    let portable = if S::PORTABLE_ENABLED {
                        service
                            .clone()
                            .into_portable_endpoint()
                            .map(|(s, d, df)| (S::PORTABLE_CODEC_MASK, s, d, df))
                    } else {
                        None
                    };
                    let (ptr, drop_fn) = bridged.into_native_endpoint();
                    let remove_fn = bridge
                        .ops()
                        .provide_service_multi_lane(
                            inner,
                            S::SERVICE_NAME,
                            core::any::TypeId::of::<S>(),
                            Arc::new(service) as Arc<dyn core::any::Any + Send + Sync>,
                            S::ABI_REPORT,
                            ptr,
                            drop_fn,
                            portable,
                        )
                        .map_err(ServiceError::Bridge)?;
                    return Ok(ServicePublicationHandle::from_core_multi_lane(remove_fn));
                }
                let publication = inner.provide(Arc::new(service))?;
                Ok(ServicePublicationHandle::from_core(publication))
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(ServiceError::Host {
                        status: cordis_plugin_abi::c_abi_v1::STATUS_INVALID_ARGUMENT,
                    });
                };
                let portable_clone = if S::PORTABLE_ENABLED {
                    Some(service.clone())
                } else {
                    None
                };
                let build_endpoints = || {
                    let (native_ptr, native_drop) = service.into_native_endpoint();
                    let portable =
                        portable_clone.and_then(CordisServiceContract::into_portable_endpoint);
                    (native_ptr, native_drop, portable)
                };
                let (native_ptr, native_drop, portable) = if let Some(check) =
                    unsafe { crate::permissions::RawHostPermissionCheck::from_host(host) }
                {
                    crate::permissions::with_host_permission_check_sync(check, build_endpoints)
                } else {
                    build_endpoints()
                };
                let (portable_mask, portable_state, portable_dispatch, portable_drop) =
                    match portable {
                        Some((state, dispatch, drop_fn)) => (
                            S::PORTABLE_CODEC_MASK,
                            state,
                            Some(dispatch),
                            Some(drop_fn),
                        ),
                        None => (0u8, core::ptr::null_mut(), None, None),
                    };
                let res = (vtable.provide_service)(
                    host.host_data,
                    S::SERVICE_NAME.as_ptr(),
                    S::SERVICE_NAME.len(),
                    S::ABI_REPORT as *const AbiTypeReport,
                    native_ptr,
                    Some(native_drop),
                    portable_mask,
                    portable_state,
                    portable_dispatch,
                    portable_drop,
                );
                match res.status {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => {
                        Ok(ServicePublicationHandle::from_stabby(host.clone(), res.pub_id))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { message, .. } => {
                        Err(ServiceError::Bridge(message.as_str().to_owned()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(ServiceError::Bridge(diagnostic.as_str().to_owned()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let ctx_id = ctx_handle
                    .handle_id()
                    .map_err(|e| ServiceError::Bridge(e.to_string()))?;
                if !S::PORTABLE_ENABLED {
                    return Err(ServiceError::Bridge(format!(
                        "service `{}` must enable `#[cordis_service(portable)]` to be provided on wasm32",
                        S::SERVICE_NAME
                    )));
                }
                let mut codecs = Vec::new();
                if (S::PORTABLE_CODEC_MASK & cordis_plugin_abi::c_abi_v1::CODEC_BIT_RKYV) != 0 {
                    codecs.push(WireCodec::Rkyv);
                }
                if (S::PORTABLE_CODEC_MASK & cordis_plugin_abi::c_abi_v1::CODEC_BIT_POSTCARD) != 0 {
                    codecs.push(WireCodec::Postcard);
                }
                if (S::PORTABLE_CODEC_MASK & cordis_plugin_abi::c_abi_v1::CODEC_BIT_CBOR) != 0 {
                    codecs.push(WireCodec::Cbor);
                }
                if (S::PORTABLE_CODEC_MASK & cordis_plugin_abi::c_abi_v1::CODEC_BIT_JSON) != 0 {
                    codecs.push(WireCodec::Json);
                }
                if codecs.is_empty() {
                    codecs.extend_from_slice(&[
                        WireCodec::Rkyv,
                        WireCodec::Postcard,
                        WireCodec::Cbor,
                        WireCodec::Json,
                    ]);
                }
                let svc = Arc::new(service);
                let callback_id = crate::wasm_host::register_service_callback(Arc::new(
                    move |method, codec, payload| {
                        let svc = Arc::clone(&svc);
                        Box::pin(async move {
                            match svc.dispatch_portable_contract(&method, codec, &payload) {
                                Some(fut) => fut.await,
                                None => Err(PluginError::with_code(
                                    "cordis/portable-disabled",
                                    format!(
                                        "service `{}` does not support portable dispatch",
                                        S::SERVICE_NAME
                                    ),
                                )),
                            }
                        })
                    },
                ));
                match crate::wasm_host::provide_service(
                    ctx_id,
                    S::SERVICE_NAME,
                    S::SERVICE_NAME,
                    &codecs,
                    callback_id,
                ) {
                    Ok(pub_id) => Ok(ServicePublicationHandle::from_wasm(pub_id, callback_id)),
                    Err(e) => {
                        crate::wasm_host::unregister_service_callback(callback_id);
                        Err(ServiceError::Bridge(e.to_string()))
                    }
                }
            }
        }
    }

    /// Publishes a dynamically named `Portable` service (for generic bridges,
    /// proxies, and polyglot routers) without a compile-time Rust service trait.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn provide_dynamic_portable_service<F, Fut>(
        &self,
        service_name: &str,
        codec_mask: u8,
        handler: F,
    ) -> Result<DynamicServicePublicationHandle, ServiceError>
    where
        F: Fn(u8, String, AlignedBytes16) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<AlignedBytes16>> + Send + 'static,
    {
        type DynPortableHandler = Box<
            dyn Fn(
                    u8,
                    String,
                    AlignedBytes16,
                ) -> Pin<Box<dyn Future<Output = PluginResult<AlignedBytes16>> + Send>>
                + Send
                + Sync,
        >;

        struct DynPortableState {
            handler: DynPortableHandler,
            host_perm: Option<crate::permissions::OwnedHostPermissionCheck>,
        }

        extern "C" fn trampoline(
            state: *mut core::ffi::c_void,
            codec: u8,
            method_ptr: *const u8,
            method_len: usize,
            payload_ptr: *const u8,
            payload_len: usize,
        ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
            'static,
            cordis_plugin_abi::stabby_v1::AbiBytesResult,
        > {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if state.is_null() {
                    return cordis_plugin_abi::stabby_v1::into_bytes_future(async {
                        cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                            code: "cordis/invalid-state".into(),
                            message: "null dynamic portable service state".into(),
                        }
                    });
                }
                let method = if method_len == 0 {
                    String::new()
                } else if method_ptr.is_null() || method_len > isize::MAX as usize {
                    return cordis_plugin_abi::stabby_v1::into_bytes_future(async {
                        cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                            code: "cordis/invalid-argument".into(),
                            message: "invalid method pointer or length exceeds isize::MAX".into(),
                        }
                    });
                } else {
                    let bytes = unsafe { core::slice::from_raw_parts(method_ptr, method_len) };
                    match core::str::from_utf8(bytes) {
                        Ok(s) => s.to_owned(),
                        Err(e) => {
                            return cordis_plugin_abi::stabby_v1::into_bytes_future(async move {
                                cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                                    code: "cordis/invalid-utf8".into(),
                                    message: e.to_string().into(),
                                }
                            });
                        }
                    }
                };
                let payload = if payload_len == 0 {
                    AlignedBytes16::empty()
                } else if payload_ptr.is_null() || payload_len > isize::MAX as usize {
                    return cordis_plugin_abi::stabby_v1::into_bytes_future(async {
                        cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                            code: "cordis/invalid-argument".into(),
                            message: "invalid payload pointer or length exceeds isize::MAX".into(),
                        }
                    });
                } else if payload_len > crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES {
                    return cordis_plugin_abi::stabby_v1::into_bytes_future(async move {
                        cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                            code: "cordis/payload-too-large".into(),
                            message: format!(
                                "portable payload of {payload_len} bytes exceeds limit of {} bytes",
                                crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES
                            )
                            .into(),
                        }
                    });
                } else {
                    let bytes = unsafe { core::slice::from_raw_parts(payload_ptr, payload_len) };
                    AlignedBytes16::from_slice(bytes)
                };
                let state_ref = unsafe { &*(state as *const DynPortableState) };
                let call_perm = state_ref
                    .host_perm
                    .as_ref()
                    .and_then(crate::permissions::OwnedHostPermissionCheck::clone_owned);
                let fut = if let Some(ref perm) = call_perm {
                    crate::permissions::with_host_permission_check_sync(perm.raw(), || {
                        (state_ref.handler)(codec, method, payload)
                    })
                } else {
                    (state_ref.handler)(codec, method, payload)
                };
                let caught = crate::__private::CatchPanicFuture::new(fut);
                cordis_plugin_abi::stabby_v1::into_bytes_future(async move {
                    let _perm_guard = call_perm;
                    let run = async move {
                        match caught.await {
                            Ok(Ok(bytes)) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                                codec,
                                payload: bytes.into_abi_owned_bytes(),
                            },
                            Ok(Err(err)) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                                code: err.code.as_deref().unwrap_or("cordis/error").into(),
                                message: err.message.into(),
                            },
                            Err(diag) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked {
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
            })) {
                Ok(fut) => fut,
                Err(payload) => {
                    let diag = crate::__private::normalize_and_drop_panic(payload);
                    cordis_plugin_abi::stabby_v1::into_bytes_future(async move {
                        cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked {
                            diagnostic: diag.into(),
                        }
                    })
                }
            }
        }

        extern "C" fn drop_state(state: *mut core::ffi::c_void) {
            if !state.is_null() {
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                        drop(Box::from_raw(state as *mut DynPortableState));
                    }))
                {
                    crate::__private::drop_panic_payload(payload);
                }
            }
        }

        let host_perm = match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { .. } => None,
            ContextBackend::Stabby(host) => {
                unsafe { crate::permissions::RawHostPermissionCheck::from_host(host) }
                    .and_then(crate::permissions::OwnedHostPermissionCheck::from_raw)
            }
        };
        let boxed: DynPortableHandler = Box::new(move |codec, method, payload| {
            Box::pin(handler(codec, method, payload))
        });
        let raw_state = Box::into_raw(Box::new(DynPortableState {
            handler: boxed,
            host_perm,
        })) as *mut core::ffi::c_void;

        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let bridge = match inner
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    Ok(b) => b,
                    Err(e) => {
                        drop_state(raw_state);
                        return Err(ServiceError::Bridge(e.to_string()));
                    }
                };
                let remove_fn = bridge
                    .ops()
                    .provide_dynamic_portable(
                        inner,
                        service_name,
                        service_name,
                        codec_mask,
                        raw_state,
                        trampoline,
                        drop_state,
                    )
                    .map_err(ServiceError::Bridge)?;
                Ok(DynamicServicePublicationHandle {
                    remove_fn: Some(Box::new(move || remove_fn().map_err(ServiceError::Bridge))),
                })
            }
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    drop_state(raw_state);
                    return Err(ServiceError::Host {
                        status: cordis_plugin_abi::c_abi_v1::STATUS_INVALID_ARGUMENT,
                    });
                };
                let res = (vtable.provide_service)(
                    host.host_data,
                    service_name.as_ptr(),
                    service_name.len(),
                    core::ptr::null(),
                    core::ptr::null_mut(),
                    None,
                    codec_mask,
                    raw_state,
                    Some(trampoline),
                    Some(drop_state),
                );
                match res.status {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => {
                        let host_clone = host.clone();
                        let pub_id = res.pub_id;
                        Ok(DynamicServicePublicationHandle {
                            remove_fn: Some(Box::new(move || {
                                let Some(vt) = (unsafe { host_vtable(&host_clone) }) else {
                                    return Err(ServiceError::Host {
                                        status: cordis_plugin_abi::c_abi_v1::STATUS_INVALID_ARGUMENT,
                                    });
                                };
                                match (vt.unpublish_service)(host_clone.host_data, pub_id) {
                                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
                                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { message, .. } => {
                                        Err(ServiceError::Bridge(message.as_str().to_owned()))
                                    }
                                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked {
                                        diagnostic,
                                    } => Err(ServiceError::Bridge(diagnostic.as_str().to_owned())),
                                }
                            })),
                        })
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { message, .. } => {
                        Err(ServiceError::Bridge(message.as_str().to_owned()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(ServiceError::Bridge(diagnostic.as_str().to_owned()))
                    }
                }
            }
        }
    }

    /// Resolves a live service occurrence from this context's active service
    /// realm using 3-tier resolution (`Native -> ExecutorLocal -> Portable`).
    pub fn service<S: CordisServiceBound>(&self) -> Result<Arc<S>, ServiceError> {
        if let Some(svc) = self.try_service::<S>() {
            return Ok(svc);
        }
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => Ok(inner.try_service::<S>()?),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(_) => Err(ServiceError::Unavailable {
                name: S::SERVICE_NAME.to_owned(),
            }),
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => Err(ServiceError::Unavailable {
                name: S::SERVICE_NAME.to_owned(),
            }),
        }
    }

    /// Attempts to resolve a live service occurrence using 3-tier resolution:
    /// `Native -> ExecutorLocal -> Portable`.
    pub fn try_service<S: CordisServiceBound>(&self) -> Option<Arc<S>> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, tasks } => {
                #[cfg(target_arch = "wasm32")]
                let _ = tasks;
                if let Ok(svc) = inner.try_service::<S>() {
                    return Some(svc);
                }
                #[cfg(not(target_arch = "wasm32"))]
                if let Ok(bridge) =
                    inner.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    if let Ok(lease) =
                        bridge
                            .ops()
                            .lookup_native(inner, S::SERVICE_NAME, S::ABI_REPORT)
                        && !lease.endpoint_ptr.is_null()
                    {
                        return Some(crate::stream::with_stream_consumer_context(
                            Some(self.clone()),
                            || Arc::new(unsafe { S::from_native_endpoint(lease) }),
                        ));
                    }
                    if S::PORTABLE_ENABLED {
                        let mask = bridge
                            .ops()
                            .portable_service_codec_mask(inner, S::SERVICE_NAME)
                            & S::PORTABLE_CODEC_MASK;
                        if let Some(codec) = WireCodec::select_from_mask(mask) {
                            let transport: Arc<dyn PortableTransport> =
                                Arc::new(CoreBridgePortableTransport {
                                    ctx: inner.clone(),
                                    tasks: Arc::clone(tasks),
                                    bridge: (*bridge).clone(),
                                    service_name: S::SERVICE_NAME.to_owned(),
                                    codec,
                                });
                            if let Some(client) = S::from_portable_transport_contract(transport) {
                                return Some(Arc::new(client));
                            }
                        }
                    }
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
                    return Some(crate::stream::with_stream_consumer_context(
                        Some(self.clone()),
                        || Arc::new(unsafe { S::from_native_endpoint(out_lease) }),
                    ));
                }
                drop(out_lease);
                if S::PORTABLE_ENABLED {
                    let mask = (vtable.portable_service_codec_mask)(
                        host.host_data,
                        S::SERVICE_NAME.as_ptr(),
                        S::SERVICE_NAME.len(),
                    ) & S::PORTABLE_CODEC_MASK;
                    if let Some(codec) = WireCodec::select_from_mask(mask) {
                        let transport: Arc<dyn PortableTransport> =
                            Arc::new(StabbyPortableTransport {
                                host: host.clone(),
                                service_name: S::SERVICE_NAME.to_owned(),
                                codec,
                            });
                        if let Some(client) = S::from_portable_transport_contract(transport) {
                            return Some(Arc::new(client));
                        }
                    }
                }
                None
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                if !S::PORTABLE_ENABLED {
                    return None;
                }
                let ctx_id = ctx_handle.handle_id().ok()?;
                let consumer_codecs: Vec<WireCodec> = [
                    WireCodec::Rkyv,
                    WireCodec::Postcard,
                    WireCodec::Cbor,
                    WireCodec::Json,
                ]
                .into_iter()
                .filter(|c| (S::PORTABLE_CODEC_MASK & c.to_bit()) != 0)
                .collect();
                if consumer_codecs.is_empty() {
                    return None;
                }
                let codec = crate::wasm_host::negotiate_service_codec(
                    ctx_id,
                    S::SERVICE_NAME,
                    S::SERVICE_NAME,
                    &consumer_codecs,
                )
                .ok()?;
                let transport: Arc<dyn PortableTransport> = Arc::new(WasmPortableTransport {
                    ctx_handle: Arc::clone(ctx_handle),
                    service_name: S::SERVICE_NAME.to_owned(),
                    codec,
                });
                S::from_portable_transport_contract(transport).map(Arc::new)
            }
        }
    }

    /// Resolves a dynamic string-named `Portable` service client for calling
    /// polyglot or Wasm services without a compile-time Rust trait definition.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn try_dynamic_portable_service(&self, service_name: &str) -> Option<DynamicPortableClient> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, tasks } => {
                let bridge = inner
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .ok()?;
                let mask = bridge.ops().portable_service_codec_mask(inner, service_name);
                let codec = WireCodec::select_from_mask(mask)?;
                Some(DynamicPortableClient {
                    service_name: service_name.to_owned(),
                    codec,
                    transport: Arc::new(CoreBridgePortableTransport {
                        ctx: inner.clone(),
                        tasks: Arc::clone(tasks),
                        bridge: (*bridge).clone(),
                        service_name: service_name.to_owned(),
                        codec,
                    }),
                })
            }
            ContextBackend::Stabby(host) => {
                let vtable = unsafe { host_vtable(host) }?;
                let mask = (vtable.portable_service_codec_mask)(
                    host.host_data,
                    service_name.as_ptr(),
                    service_name.len(),
                );
                let codec = WireCodec::select_from_mask(mask)?;
                Some(DynamicPortableClient {
                    service_name: service_name.to_owned(),
                    codec,
                    transport: Arc::new(StabbyPortableTransport {
                        host: host.clone(),
                        service_name: service_name.to_owned(),
                        codec,
                    }),
                })
            }
        }
    }

    /// Allocates a new isolated [`SdkServiceRealm`] on the runtime.
    pub fn new_service_realm(&self) -> SdkServiceRealm {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => SdkServiceRealm::from(inner.new_service_realm()),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return SdkServiceRealm::stabby_null();
                };
                let res = (vtable.new_service_realm)(host.host_data);
                if matches!(res.status, cordis_plugin_abi::stabby_v1::AbiStatus::Ok)
                    && res.handle_id != 0
                {
                    SdkServiceRealm::from_stabby(host.clone(), res.handle_id)
                } else {
                    SdkServiceRealm::stabby_null()
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let id = ctx_handle
                    .handle_id()
                    .and_then(|_| crate::wasm_host::new_service_realm())
                    .unwrap_or(0);
                SdkServiceRealm::from_wasm(id)
            }
        }
    }

    /// Returns a derived context with an isolated realm for `service_name`.
    pub fn with_isolated_service(&self, service_name: &str) -> Self {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, tasks } => Self {
                backend: ContextBackend::Core {
                    inner: inner.with_isolated_service(service_name),
                    tasks: Arc::clone(tasks),
                },
            },
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL);
                };
                let res = (vtable.with_isolated_service)(
                    host.host_data,
                    service_name.as_ptr(),
                    service_name.len(),
                );
                if matches!(res.status, cordis_plugin_abi::stabby_v1::AbiStatus::Ok)
                    && !res.host_data.is_null()
                {
                    Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext {
                        host_data: res.host_data,
                        vtable: host.vtable,
                    })
                } else {
                    Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL)
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let handle = match ctx_handle
                    .handle_id()
                    .and_then(|id| crate::wasm_host::with_isolated_service(id, service_name))
                {
                    Ok(derived_id) => crate::wasm_host::WasmContextHandle::derived(derived_id),
                    Err(_) => crate::wasm_host::WasmContextHandle::invalid(),
                };
                Self {
                    backend: ContextBackend::Wasm {
                        ctx_handle: Arc::new(handle),
                    },
                }
            }
        }
    }

    /// Returns a derived context bound to explicit [`SdkServiceRealm`] overrides.
    pub fn with_service_realms<I, K, R>(
        &self,
        realms: I,
    ) -> Result<Self, SdkRealmMappingError>
    where
        I: IntoIterator<Item = (K, R)>,
        K: Into<String>,
        R: Into<SdkServiceRealm>,
    {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, tasks } => {
                let mut core_realms = Vec::new();
                for (k, r) in realms {
                    let sdk_realm: SdkServiceRealm = r.into();
                    match sdk_realm.inner {
                        SdkServiceRealmInner::Core(core_r) => core_realms.push((k.into(), core_r)),
                        #[cfg(not(target_arch = "wasm32"))]
                        SdkServiceRealmInner::Stabby(_) => {
                            return Err(SdkRealmMappingError::Invalid(
                                "cannot bind a Stabby ServiceRealm handle to a static Core context"
                                    .to_owned(),
                            ));
                        }
                        #[cfg(target_arch = "wasm32")]
                        SdkServiceRealmInner::Wasm(_) => {
                            return Err(SdkRealmMappingError::Invalid(
                                "cannot bind a Wasm ServiceRealm handle to a static Core context"
                                    .to_owned(),
                            ));
                        }
                    }
                }
                Ok(Self {
                    backend: ContextBackend::Core {
                        inner: inner.with_service_realms(core_realms)?,
                        tasks: Arc::clone(tasks),
                    },
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(SdkRealmMappingError::Invalid("null host vtable".to_owned()));
                };
                let owned: Vec<(String, SdkServiceRealm)> = realms
                    .into_iter()
                    .map(|(k, r)| (k.into(), r.into()))
                    .collect();
                let mut mappings = Vec::with_capacity(owned.len());
                for (name, realm) in &owned {
                    let Some(handle_id) = realm.handle_id() else {
                        return Err(SdkRealmMappingError::Invalid(
                            "cannot bind a static Core ServiceRealm to a Stabby context".to_owned(),
                        ));
                    };
                    if handle_id == 0 {
                        return Err(SdkRealmMappingError::Invalid(
                            "invalid null ServiceRealm handle".to_owned(),
                        ));
                    }
                    mappings.push(cordis_plugin_abi::stabby_v1::AbiRealmMapping {
                        name_ptr: name.as_ptr(),
                        name_len: name.len(),
                        realm_handle: handle_id,
                    });
                }
                let res = (vtable.with_service_realms)(
                    host.host_data,
                    mappings.as_ptr(),
                    mappings.len(),
                );
                match res.status {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok if !res.host_data.is_null() => {
                        Ok(Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext {
                            host_data: res.host_data,
                            vtable: host.vtable,
                        }))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Err(
                        SdkRealmMappingError::Invalid("host returned null derived context".to_owned()),
                    ),
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { message, .. } => {
                        Err(SdkRealmMappingError::Invalid(message.as_str().to_owned()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(SdkRealmMappingError::Invalid(diagnostic.as_str().to_owned()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let ctx_id = ctx_handle
                    .handle_id()
                    .map_err(|e| SdkRealmMappingError::Invalid(e.to_string()))?;
                let mut owned_realms = Vec::new();
                let mut pairs = Vec::new();
                for (k, r) in realms {
                    let sdk_realm: SdkServiceRealm = r.into();
                    let Some(id) = sdk_realm.handle_id() else {
                        return Err(SdkRealmMappingError::Invalid(
                            "cannot bind a non-Wasm ServiceRealm to a Wasm context".to_owned(),
                        ));
                    };
                    if id == 0 {
                        return Err(SdkRealmMappingError::Invalid(
                            "invalid null ServiceRealm handle".to_owned(),
                        ));
                    }
                    pairs.push((k.into(), id));
                    owned_realms.push(sdk_realm);
                }
                let derived_id = crate::wasm_host::with_service_realms(ctx_id, &pairs)
                    .map_err(|e| SdkRealmMappingError::Invalid(e.to_string()))?;
                drop(owned_realms);
                if derived_id == 0 {
                    return Err(SdkRealmMappingError::Invalid(
                        "host returned null derived context".to_owned(),
                    ));
                }
                Ok(Self {
                    backend: ContextBackend::Wasm {
                        ctx_handle: Arc::new(crate::wasm_host::WasmContextHandle::derived(
                            derived_id,
                        )),
                    },
                })
            }
        }
    }

    /// Returns this context's current [`SdkScope`].
    pub fn scope(&self) -> SdkScope {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => SdkScope::from(inner.scope()),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return SdkScope::stabby_null();
                };
                let res = (vtable.scope)(host.host_data);
                if matches!(res.status, cordis_plugin_abi::stabby_v1::AbiStatus::Ok)
                    && res.handle_id != 0
                {
                    SdkScope::from_stabby(host.clone(), res.handle_id)
                } else {
                    SdkScope::stabby_null()
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let id = ctx_handle
                    .handle_id()
                    .and_then(crate::wasm_host::scope)
                    .unwrap_or(0);
                SdkScope::from_wasm(id)
            }
        }
    }

    /// Derives a child [`Context`] with a fresh descendant [`SdkScope`].
    pub fn with_child_scope(&self) -> Self {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, tasks } => Self {
                backend: ContextBackend::Core {
                    inner: inner.with_child_scope(),
                    tasks: Arc::clone(tasks),
                },
            },
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL);
                };
                let res = (vtable.with_child_scope)(host.host_data);
                if matches!(res.status, cordis_plugin_abi::stabby_v1::AbiStatus::Ok)
                    && !res.host_data.is_null()
                {
                    Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext {
                        host_data: res.host_data,
                        vtable: host.vtable,
                    })
                } else {
                    Self::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL)
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let handle = match ctx_handle
                    .handle_id()
                    .and_then(crate::wasm_host::with_child_scope)
                {
                    Ok(derived_id) => crate::wasm_host::WasmContextHandle::derived(derived_id),
                    Err(_) => crate::wasm_host::WasmContextHandle::invalid(),
                };
                Self {
                    backend: ContextBackend::Wasm {
                        ctx_handle: Arc::new(handle),
                    },
                }
            }
        }
    }

    /// Registers a typed event listener (static `Core` backend).
    #[cfg(feature = "host-static")]
    pub fn on<E, L>(
        &self,
        listener: L,
    ) -> Result<SdkListenerRegistration, SdkListenerRegistrationError>
    where
        E: cordis_core::event::Event,
        L: cordis_core::event::Listener<E>,
    {
        let Some((inner, _)) = self.core_parts() else {
            return Err(SdkListenerRegistrationError::Failed(
                "Context::on requires a static Core backend; use on_observer/on_responder/on_mapper/on_around for cross-ABI events".to_owned(),
            ));
        };
        inner
            .on::<E, L>(listener)
            .map(SdkListenerRegistration::from_core)
            .map_err(SdkListenerRegistrationError::from)
    }

    /// Registers a typed event listener with explicit [`ListenerOptions`](event::ListenerOptions)
    /// (static `Core` backend).
    #[cfg(feature = "host-static")]
    pub fn on_with<E, L>(
        &self,
        listener: L,
        options: cordis_core::event::ListenerOptions,
    ) -> Result<SdkListenerRegistration, SdkListenerRegistrationError>
    where
        E: cordis_core::event::Event,
        L: cordis_core::event::Listener<E>,
    {
        let Some((inner, _)) = self.core_parts() else {
            return Err(SdkListenerRegistrationError::Failed(
                "Context::on_with requires a static Core backend; use on_observer/on_responder/on_mapper/on_around for cross-ABI events".to_owned(),
            ));
        };
        inner
            .on_with::<E, L>(listener, options)
            .map(SdkListenerRegistration::from_core)
            .map_err(SdkListenerRegistrationError::from)
    }

    /// Dispatches a notification event sequentially with explicit [`Routing`](event::Routing)
    /// (static `Core` backend).
    #[cfg(feature = "host-static")]
    pub async fn emit<E>(
        &self,
        routing: impl Into<event::Routing>,
        args: E::Args,
    ) -> Result<(), SdkDispatchError>
    where
        E: cordis_core::event::Event,
        E::Args: Clone,
    {
        let Some((inner, _)) = self.core_parts() else {
            return Err(SdkDispatchError::Failed(
                "Context::emit requires a static Core backend; use emit_event for cross-ABI events"
                    .to_owned(),
            ));
        };
        let core_routing = match routing.into() {
            event::Routing::Unscoped => cordis_core::event::Routing::Unscoped,
            event::Routing::Scoped(scope) => {
                let core_scope = scope.as_core().ok_or_else(|| {
                    SdkDispatchError::Failed(
                        "cannot route static Core emit with a Stabby SdkScope".to_owned(),
                    )
                })?;
                cordis_core::event::Routing::Scoped(core_scope)
            }
        };
        inner
            .emit::<E>(core_routing, args)
            .await
            .map_err(SdkDispatchError::from)
    }

    /// Dispatches a query event sequentially (static `Core` backend).
    #[cfg(feature = "host-static")]
    pub async fn query<E>(
        &self,
        routing: impl Into<event::Routing>,
        args: E::Args,
    ) -> Result<cordis_core::event::QueryOutcome<E::Output>, SdkDispatchError>
    where
        E: cordis_core::event::Event,
        E::Args: Clone,
    {
        let Some((inner, _)) = self.core_parts() else {
            return Err(SdkDispatchError::Failed(
                "Context::query requires a static Core backend; use query_event for cross-ABI events"
                    .to_owned(),
            ));
        };
        let core_routing = match routing.into() {
            event::Routing::Unscoped => cordis_core::event::Routing::Unscoped,
            event::Routing::Scoped(scope) => {
                let core_scope = scope.as_core().ok_or_else(|| {
                    SdkDispatchError::Failed(
                        "cannot route static Core query with a Stabby SdkScope".to_owned(),
                    )
                })?;
                cordis_core::event::Routing::Scoped(core_scope)
            }
        };
        inner
            .query::<E>(core_routing, args)
            .await
            .map_err(SdkDispatchError::from)
    }

    /// Dispatches a waterfall pipeline (`Mapper` + `Around` listeners) ending in
    /// `tail` (static `Core` backend).
    #[cfg(feature = "host-static")]
    pub async fn waterfall<E, F, Fut, Err>(
        &self,
        routing: impl Into<event::Routing>,
        args: E::Args,
        tail: F,
    ) -> Result<E::Output, SdkDispatchError>
    where
        E: cordis_core::event::Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: std::error::Error + Send + Sync + 'static,
    {
        let Some((inner, _)) = self.core_parts() else {
            return Err(SdkDispatchError::Failed(
                "Context::waterfall requires a static Core backend; use waterfall_event for cross-ABI events"
                    .to_owned(),
            ));
        };
        let core_routing = match routing.into() {
            event::Routing::Unscoped => cordis_core::event::Routing::Unscoped,
            event::Routing::Scoped(scope) => {
                let core_scope = scope.as_core().ok_or_else(|| {
                    SdkDispatchError::Failed(
                        "cannot route static Core waterfall with a Stabby SdkScope".to_owned(),
                    )
                })?;
                cordis_core::event::Routing::Scoped(core_scope)
            }
        };
        inner
            .waterfall::<E, F, Fut, Err>(core_routing, args, tail)
            .await
            .map_err(SdkDispatchError::from)
    }

    /// Registers a cross-boundary `Observer` event listener that works
    /// identically across static and `stabby` `cdylib` Fibers.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer<E, F, Fut>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::c_abi_v1::ROLE_OBSERVER,
            listener_options_flags(options),
            SERDE_EVENT_CODEC_MASK,
            move |codec: u8, payload: AlignedBytes16, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = decode_serde_event(codec, &payload)?;
                    handler(args).await?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec,
                        payload: cordis_plugin_abi::stabby_v1::AbiOwnedBytes::EMPTY,
                    })
                }
            },
        )
    }

    /// Registers a synchronous cross-boundary `Observer` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer_sync<E, F>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> PluginResult + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        self.on_observer::<E, _, _>(options, move |args| {
            let handler = Arc::clone(&handler);
            async move { handler(args) }
        })
    }

    /// Registers a zero-deserialization cross-boundary `Observer` listener that
    /// negotiates `CODEC_BIT_RKYV` and receives a bytecheck-validated
    /// [`ArchivedView<E::Args>`] directly over the 16-byte-aligned wire buffer.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer_archived<E, F, Fut>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: rkyv::Archive + Send + Sync + 'static,
        <E::Args as rkyv::Archive>::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        >,
        F: Fn(ArchivedView<E::Args>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult> + Send + 'static,
    {
        let handler = Arc::new(handler);
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let listener = cordis_core::event::observer(
                    move |_ctx: cordis_core::Context,
                          payload: cordis_core::event::OpaqueWirePayload| {
                        let handler = Arc::clone(&handler);
                        async move {
                            if payload.codec != cordis_plugin_abi::c_abi_v1::CODEC_BIT_RKYV {
                                return Err(PluginError::with_code(
                                    cordis_plugin_abi::c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                                    format!(
                                        "on_observer_archived requires CODEC_BIT_RKYV, got bitmask {}",
                                        payload.codec
                                    ),
                                ));
                            }
                            let aligned = AlignedBytes16::from_wire_bytes(payload.bytes);
                            let view = ArchivedView::<E::Args>::access(aligned)?;
                            handler(view).await
                        }
                    },
                );
                inner
                    .on_wire_with(
                        E::NAME,
                        cordis_plugin_abi::c_abi_v1::CODEC_BIT_RKYV,
                        listener,
                        options,
                    )
                    .map(|_| ())
                    .map_err(|e| PluginError::with_code("cordis/event-register", e.to_string()))
            }
            ContextBackend::Stabby(_) => self.register_bridged_event(
                E::NAME,
                cordis_plugin_abi::c_abi_v1::ROLE_OBSERVER,
                listener_options_flags(options),
                cordis_plugin_abi::c_abi_v1::CODEC_BIT_RKYV,
                move |codec: u8, payload: AlignedBytes16, _next| {
                    let handler = Arc::clone(&handler);
                    async move {
                        if codec != cordis_plugin_abi::c_abi_v1::CODEC_RKYV {
                            return Err(PluginError::with_code(
                                cordis_plugin_abi::c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                                format!(
                                    "on_observer_archived requires CODEC_RKYV, got tag {codec}"
                                ),
                            ));
                        }
                        let view = ArchivedView::<E::Args>::access(payload)?;
                        handler(view).await?;
                        Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                            codec,
                            payload: cordis_plugin_abi::stabby_v1::AbiOwnedBytes::EMPTY,
                        })
                    }
                },
            ),
        }
    }

    /// Registers a synchronous zero-deserialization `Observer` event listener
    /// receiving [`ArchivedView<E::Args>`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer_archived_sync<E, F>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: rkyv::Archive + Send + Sync + 'static,
        <E::Args as rkyv::Archive>::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        >,
        F: Fn(ArchivedView<E::Args>) -> PluginResult + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        self.on_observer_archived::<E, _, _>(options, move |view| {
            let handler = Arc::clone(&handler);
            async move { handler(view) }
        })
    }

    /// Registers a multi-codec `Observer` listener for `#[cordis_data]` /
    /// [`CordisPortableCodec`] event payloads, negotiating `CODEC_BIT_RKYV`
    /// alongside `POSTCARD`, `CBOR`, and `JSON`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer_portable<E, F, Fut>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: CordisPortableCodec + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::c_abi_v1::ROLE_OBSERVER,
            listener_options_flags(options),
            PORTABLE_EVENT_CODEC_MASK,
            move |codec: u8, payload: AlignedBytes16, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let wire_codec = WireCodec::from_abi_tag(codec).ok_or_else(|| {
                        PluginError::with_code(
                            cordis_plugin_abi::c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                            format!("unsupported portable event codec tag {codec}"),
                        )
                    })?;
                    let args: E::Args = E::Args::decode_wire(wire_codec, &payload)?;
                    handler(args).await?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec,
                        payload: cordis_plugin_abi::stabby_v1::AbiOwnedBytes::EMPTY,
                    })
                }
            },
        )
    }

    /// Registers a synchronous multi-codec `Observer` listener for
    /// `#[cordis_data]` / [`CordisPortableCodec`] event payloads.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_observer_portable_sync<E, F>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: CordisPortableCodec + Send + Sync + 'static,
        F: Fn(E::Args) -> PluginResult + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        self.on_observer_portable::<E, _, _>(options, move |args| {
            let handler = Arc::clone(&handler);
            async move { handler(args) }
        })
    }

    /// Registers a cross-boundary `Responder` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_responder<E, F, Fut>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        E::Output: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Option<E::Output>>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::c_abi_v1::ROLE_RESPONDER,
            listener_options_flags(options),
            SERDE_EVENT_CODEC_MASK,
            move |codec: u8, payload: AlignedBytes16, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = decode_serde_event(codec, &payload)?;
                    match handler(args).await? {
                        Some(out) => {
                            let bytes = encode_serde_event(codec, &out)?;
                            Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                                codec,
                                payload: cordis_plugin_abi::stabby_v1::AbiOwnedBytes::from_vec(bytes),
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
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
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
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<E::Args>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::c_abi_v1::ROLE_MAPPER,
            listener_options_flags(options),
            SERDE_EVENT_CODEC_MASK,
            move |codec: u8, payload: AlignedBytes16, _next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = decode_serde_event(codec, &payload)?;
                    let mapped = handler(args).await?;
                    let bytes = encode_serde_event(codec, &mapped)?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec,
                        payload: cordis_plugin_abi::stabby_v1::AbiOwnedBytes::from_vec(bytes),
                    })
                }
            },
        )
    }

    /// Registers a synchronous cross-boundary `Mapper` event listener.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_mapper_sync<E, F>(
        &self,
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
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
        options: event::ListenerOptions,
        handler: F,
    ) -> Result<(), PluginError>
    where
        E: event::Event,
        E::Args: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        E::Output: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        F: Fn(E::Args, SdkNext<E>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<E::Output>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_bridged_event(
            E::NAME,
            cordis_plugin_abi::c_abi_v1::ROLE_AROUND,
            listener_options_flags(options),
            SERDE_EVENT_CODEC_MASK,
            move |codec: u8, payload: AlignedBytes16, next| {
                let handler = Arc::clone(&handler);
                async move {
                    let args: E::Args = decode_serde_event(codec, &payload)?;
                    let sdk_next = next.ok_or_else(|| {
                        PluginError::with_code("cordis/event-around", "missing next continuation")
                    })?;
                    let out = handler(args, SdkNext::new(sdk_next, codec)).await?;
                    let bytes = encode_serde_event(codec, &out)?;
                    Ok(cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec,
                        payload: cordis_plugin_abi::stabby_v1::AbiOwnedBytes::from_vec(bytes),
                    })
                }
            },
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn query_event_codec_mask(&self, event_name: &str) -> u8 {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => inner
                .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                .map(|b| b.ops().event_codec_mask(inner, event_name))
                .unwrap_or_else(|_| inner.event_wire_codec_mask(event_name)),
            ContextBackend::Stabby(host) => unsafe { host_vtable(host) }
                .map(|vt| {
                    (vt.event_codec_mask)(host.host_data, event_name.as_ptr(), event_name.len())
                })
                .unwrap_or(0xFF),
        }
    }

    /// Emits a cross-boundary notification event (`Observer` listeners) with
    /// codec negotiation and a single `CBOR`/`JSON` fallback retry.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn emit_event<E>(&self, scoped: bool, args: E::Args) -> PluginResult
    where
        E: event::Event,
        E::Args: serde::Serialize + Send + Sync + 'static,
    {
        let initial_mask = self.query_event_codec_mask(E::NAME);
        let mut codec = select_serde_event_codec(initial_mask);
        let mut retried = false;

        loop {
            let payload = encode_serde_event(codec, &args)?;
            let status = match &self.backend {
                #[cfg(feature = "host-static")]
                ContextBackend::Core { inner, .. } => {
                    let bridge = inner
                        .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                        .map_err(|e| {
                            PluginError::with_code("cordis/bridge-missing", e.to_string())
                        })?;
                    bridge
                        .ops()
                        .emit_event(inner, E::NAME, scoped, codec, payload)
                        .await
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
                        codec,
                        payload.as_ptr(),
                        payload.len(),
                        0u8,
                        0u64,
                    )
                    .await
                }
            };
            match status {
                cordis_plugin_abi::stabby_v1::AbiStatus::Ok => return Ok(()),
                cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                    if !retried && is_codec_retry_error(code.as_str()) {
                        retried = true;
                        let refreshed = self.query_event_codec_mask(E::NAME);
                        codec = fallback_serde_event_codec(refreshed, codec);
                        continue;
                    }
                    return Err(PluginError::with_code(code.as_str(), message.as_str()));
                }
                cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                    return Err(PluginError::with_code("cordis/panic", diagnostic.as_str()));
                }
            }
        }
    }

    /// Emits a cross-boundary notification event for `#[cordis_data]` /
    /// [`CordisPortableCodec`] payloads, negotiating `CODEC_BIT_RKYV` first
    /// (zero realignment copy via [`AlignedBytes16`] on the static Core path)
    /// with automatic fallback to `POSTCARD`/`CBOR`/`JSON`.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn emit_event_portable<E>(&self, scoped: bool, args: E::Args) -> PluginResult
    where
        E: event::Event,
        E::Args: CordisPortableCodec + Send + Sync + 'static,
    {
        let initial_mask = self.query_event_codec_mask(E::NAME);
        let mut codec = select_portable_event_codec(initial_mask);
        let mut retried = false;

        loop {
            let wire_codec = WireCodec::from_abi_tag(codec).ok_or_else(|| {
                PluginError::with_code(
                    cordis_plugin_abi::c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                    format!("unsupported portable event codec tag {codec}"),
                )
            })?;
            let payload = args.encode_wire(wire_codec)?;
            match &self.backend {
                #[cfg(feature = "host-static")]
                ContextBackend::Core { inner, .. } => {
                    let routing = if scoped {
                        cordis_core::event::Routing::Scoped(inner.scope())
                    } else {
                        cordis_core::event::Routing::Unscoped
                    };
                    let wire_payload = cordis_core::event::OpaqueWirePayload {
                        codec: wire_codec.to_bit(),
                        bytes: payload.into_wire_bytes(),
                        origin_tag: None,
                    };
                    match inner.emit_wire(E::NAME, routing, wire_payload).await {
                        Ok(()) => return Ok(()),
                        Err(cordis_core::event::DispatchError::WireCodecUnsupported { .. })
                            if !retried =>
                        {
                            retried = true;
                            let refreshed = self.query_event_codec_mask(E::NAME);
                            codec = fallback_portable_event_codec(refreshed, codec);
                            continue;
                        }
                        Err(e) => {
                            return Err(PluginError::with_code(
                                "cordis/event-dispatch",
                                e.to_string(),
                            ));
                        }
                    }
                }
                ContextBackend::Stabby(host) => {
                    let Some(vtable) = (unsafe { host_vtable(host) }) else {
                        return Err(PluginError::with_code(
                            "cordis/invalid-host",
                            "null host vtable",
                        ));
                    };
                    let status = (vtable.emit_event)(
                        host.host_data,
                        E::NAME.as_ptr(),
                        E::NAME.len(),
                        u8::from(scoped),
                        codec,
                        payload.as_ptr(),
                        payload.len(),
                        0u8,
                        0u64,
                    )
                    .await;
                    match status {
                        cordis_plugin_abi::stabby_v1::AbiStatus::Ok => return Ok(()),
                        cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                            if !retried && is_codec_retry_error(code.as_str()) {
                                retried = true;
                                let refreshed = self.query_event_codec_mask(E::NAME);
                                codec = fallback_portable_event_codec(refreshed, codec);
                                continue;
                            }
                            return Err(PluginError::with_code(code.as_str(), message.as_str()));
                        }
                        cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                            return Err(PluginError::with_code(
                                "cordis/panic",
                                diagnostic.as_str(),
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Emits a pre-encoded 16-byte-aligned `rkyv` [`AlignedBytes16`] payload
    /// directly onto the wire lane (`CODEC_BIT_RKYV`) with zero realignment
    /// allocation or buffer copy on the static Core path.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn emit_event_aligned<E>(
        &self,
        scoped: bool,
        payload: AlignedBytes16,
    ) -> PluginResult
    where
        E: event::Event,
    {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let routing = if scoped {
                    cordis_core::event::Routing::Scoped(inner.scope())
                } else {
                    cordis_core::event::Routing::Unscoped
                };
                let wire_payload = cordis_core::event::OpaqueWirePayload {
                    codec: cordis_plugin_abi::c_abi_v1::CODEC_BIT_RKYV,
                    bytes: payload.into_wire_bytes(),
                    origin_tag: None,
                };
                inner
                    .emit_wire(E::NAME, routing, wire_payload)
                    .await
                    .map_err(|e| PluginError::with_code("cordis/event-dispatch", e.to_string()))
            }
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                match (vtable.emit_event)(
                    host.host_data,
                    E::NAME.as_ptr(),
                    E::NAME.len(),
                    u8::from(scoped),
                    cordis_plugin_abi::c_abi_v1::CODEC_RKYV,
                    payload.as_ptr(),
                    payload.len(),
                    0u8,
                    0u64,
                )
                .await
                {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
        }
    }

    /// Dispatches a cross-boundary query event (`Responder` listeners) with
    /// codec negotiation and a single `CBOR`/`JSON` fallback retry.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn query_event<E>(
        &self,
        scoped: bool,
        args: E::Args,
    ) -> PluginResult<event::QueryOutcome<E::Output>>
    where
        E: event::Event,
        E::Args: serde::Serialize + Send + Sync + 'static,
        E::Output: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let initial_mask = self.query_event_codec_mask(E::NAME);
        let mut codec = select_serde_event_codec(initial_mask);
        let mut retried = false;

        loop {
            let payload = encode_serde_event(codec, &args)?;
            let res = match &self.backend {
                #[cfg(feature = "host-static")]
                ContextBackend::Core { inner, .. } => {
                    let bridge = inner
                        .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                        .map_err(|e| {
                            PluginError::with_code("cordis/bridge-missing", e.to_string())
                        })?;
                    bridge
                        .ops()
                        .query_event(inner, E::NAME, scoped, codec, payload)
                        .await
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
                        codec,
                        payload.as_ptr(),
                        payload.len(),
                        0u8,
                        0u64,
                    )
                    .await
                }
            };
            match res {
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                    codec: resp_codec,
                    payload,
                } => {
                    let out: E::Output = decode_serde_event(resp_codec, payload.as_slice())?;
                    return Ok(event::QueryOutcome::Answer(out));
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => {
                    return Ok(event::QueryOutcome::Miss);
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                    if !retried && is_codec_retry_error(code.as_str()) {
                        retried = true;
                        let refreshed = self.query_event_codec_mask(E::NAME);
                        codec = fallback_serde_event_codec(refreshed, codec);
                        continue;
                    }
                    return Err(PluginError::with_code(code.as_str(), message.as_str()));
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                    return Err(PluginError::with_code("cordis/panic", diagnostic.as_str()));
                }
            }
        }
    }

    /// Dispatches a cross-boundary waterfall event (`Mapper` + `Around`
    /// listeners) with codec negotiation and a single `CBOR`/`JSON` fallback
    /// retry.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn waterfall_event<E>(&self, scoped: bool, args: E::Args) -> PluginResult<E::Output>
    where
        E: event::Event,
        E::Args: serde::Serialize + Send + Sync + 'static,
        E::Output: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let initial_mask = self.query_event_codec_mask(E::NAME);
        let mut codec = select_serde_event_codec(initial_mask);
        let mut retried = false;

        loop {
            let payload = encode_serde_event(codec, &args)?;
            let res = match &self.backend {
                #[cfg(feature = "host-static")]
                ContextBackend::Core { inner, .. } => {
                    let bridge = inner
                        .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                        .map_err(|e| {
                            PluginError::with_code("cordis/bridge-missing", e.to_string())
                        })?;
                    bridge
                        .ops()
                        .waterfall_event(inner, E::NAME, scoped, codec, payload)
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
                        codec,
                        payload.as_ptr(),
                        payload.len(),
                        0u8,
                        0u64,
                    )
                    .await
                }
            };
            match res {
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                    codec: resp_codec,
                    payload,
                } => {
                    let out: E::Output = decode_serde_event(resp_codec, payload.as_slice())?;
                    return Ok(out);
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => {
                    return Err(PluginError::with_code(
                        "cordis/event-miss",
                        "waterfall returned miss",
                    ));
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                    if !retried && is_codec_retry_error(code.as_str()) {
                        retried = true;
                        let refreshed = self.query_event_codec_mask(E::NAME);
                        codec = fallback_serde_event_codec(refreshed, codec);
                        continue;
                    }
                    return Err(PluginError::with_code(code.as_str(), message.as_str()));
                }
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                    return Err(PluginError::with_code("cordis/panic", diagnostic.as_str()));
                }
            }
        }
    }

    /// Subscribes to all wire events whose channel name starts with `prefix`,
    /// receiving the matched event name, wire codec bit, aligned payload, and
    /// optional `origin_tag` (for echo-loop prevention in bridges).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn on_wire_prefix_with<F, Fut>(
        &self,
        prefix: &str,
        options: event::ListenerOptions,
        codec_mask: u8,
        handler: F,
    ) -> PluginResult
    where
        F: Fn(String, u8, AlignedBytes16, Option<u64>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult> + Send + 'static,
    {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let handler = Arc::new(handler);
                inner
                    .on_wire_prefix_with(
                        prefix,
                        codec_mask,
                        move |_ctx, event_name, wire| {
                            let handler = Arc::clone(&handler);
                            let name = event_name.to_owned();
                            let codec = WireCodec::select_from_mask(wire.codec)
                                .map(WireCodec::to_abi_tag)
                                .unwrap_or(wire.codec);
                            let origin_tag = wire.origin_tag;
                            let aligned = AlignedBytes16::from_wire_bytes(wire.bytes);
                            async move {
                                (handler)(name, codec, aligned, origin_tag).await?;
                                Ok::<Option<cordis_core::event::OpaqueWirePayload>, PluginError>(
                                    None,
                                )
                            }
                        },
                        options,
                    )
                    .map(|_| ())
                    .map_err(|e| PluginError::with_code("cordis/event-register", e.to_string()))
            }
            ContextBackend::Stabby(host) => {
                type ErasedPrefixHandler = Box<
                    dyn Fn(
                            String,
                            u8,
                            AlignedBytes16,
                            Option<u64>,
                        ) -> Pin<Box<dyn Future<Output = PluginResult> + Send>>
                        + Send
                        + Sync,
                >;
                extern "C" fn trampoline(
                    state: *mut core::ffi::c_void,
                    name_ptr: *const u8,
                    name_len: usize,
                    codec: u8,
                    payload_ptr: *const u8,
                    payload_len: usize,
                    has_origin_tag: u8,
                    origin_tag: u64,
                ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
                    'static,
                    cordis_plugin_abi::stabby_v1::AbiStatus,
                > {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if state.is_null() {
                            return cordis_plugin_abi::stabby_v1::into_status_future(async {
                                cordis_plugin_abi::stabby_v1::AbiStatus::err(
                                    "cordis/invalid-state",
                                    "null wire prefix listener state",
                                )
                            });
                        }
                        let event_name = if name_len == 0 {
                            String::new()
                        } else if name_ptr.is_null() || name_len > isize::MAX as usize {
                            return cordis_plugin_abi::stabby_v1::into_status_future(async {
                                cordis_plugin_abi::stabby_v1::AbiStatus::err(
                                    "cordis/invalid-argument",
                                    "invalid event name pointer or length exceeds isize::MAX",
                                )
                            });
                        } else {
                            let bytes = unsafe { core::slice::from_raw_parts(name_ptr, name_len) };
                            match core::str::from_utf8(bytes) {
                                Ok(s) => s.to_owned(),
                                Err(e) => {
                                    return cordis_plugin_abi::stabby_v1::into_status_future(
                                        async move {
                                            cordis_plugin_abi::stabby_v1::AbiStatus::err(
                                                "cordis/invalid-utf8",
                                                e.to_string(),
                                            )
                                        },
                                    );
                                }
                            }
                        };
                        let payload = if payload_len == 0 {
                            AlignedBytes16::empty()
                        } else if payload_ptr.is_null() || payload_len > isize::MAX as usize {
                            return cordis_plugin_abi::stabby_v1::into_status_future(async {
                                cordis_plugin_abi::stabby_v1::AbiStatus::err(
                                    "cordis/invalid-argument",
                                    "invalid payload pointer or length exceeds isize::MAX",
                                )
                            });
                        } else if payload_len > crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES {
                            return cordis_plugin_abi::stabby_v1::into_status_future(async move {
                                cordis_plugin_abi::stabby_v1::AbiStatus::err(
                                    "cordis/payload-too-large",
                                    format!(
                                        "wire prefix event payload of {payload_len} bytes exceeds limit of {} bytes",
                                        crate::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES
                                    ),
                                )
                            });
                        } else {
                            let bytes =
                                unsafe { core::slice::from_raw_parts(payload_ptr, payload_len) };
                            AlignedBytes16::from_slice(bytes)
                        };
                        let tag = (has_origin_tag != 0).then_some(origin_tag);
                        let state_ref = unsafe { &*(state as *const PrefixListenerState) };
                        let call_perm = state_ref
                            .host_perm
                            .as_ref()
                            .and_then(crate::permissions::OwnedHostPermissionCheck::clone_owned);
                        let fut = if let Some(ref perm) = call_perm {
                            crate::permissions::with_host_permission_check_sync(perm.raw(), || {
                                (state_ref.handler)(event_name, codec, payload, tag)
                            })
                        } else {
                            (state_ref.handler)(event_name, codec, payload, tag)
                        };
                        let caught = crate::__private::CatchPanicFuture::new(fut);
                        cordis_plugin_abi::stabby_v1::into_status_future(async move {
                            let _perm_guard = call_perm;
                            let run = async move {
                                match caught.await {
                                    Ok(Ok(())) => cordis_plugin_abi::stabby_v1::AbiStatus::Ok,
                                    Ok(Err(err)) => cordis_plugin_abi::stabby_v1::AbiStatus::Err {
                                        code: err.code.as_deref().unwrap_or("cordis/error").into(),
                                        message: err.message.into(),
                                    },
                                    Err(diag) => {
                                        cordis_plugin_abi::stabby_v1::AbiStatus::panicked(diag)
                                    }
                                }
                            };
                            if let Some(ref perm) = _perm_guard {
                                crate::permissions::with_host_permission_check(perm.raw(), run).await
                            } else {
                                run.await
                            }
                        })
                    })) {
                        Ok(fut) => fut,
                        Err(payload) => {
                            let diag = crate::__private::normalize_and_drop_panic(payload);
                            cordis_plugin_abi::stabby_v1::into_status_future(async move {
                                cordis_plugin_abi::stabby_v1::AbiStatus::panicked(diag)
                            })
                        }
                    }
                }
                struct PrefixListenerState {
                    handler: ErasedPrefixHandler,
                    host_perm: Option<crate::permissions::OwnedHostPermissionCheck>,
                }
                extern "C" fn drop_state(state: *mut core::ffi::c_void) {
                    if !state.is_null() {
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                                drop(Box::from_raw(state as *mut PrefixListenerState));
                            }))
                        {
                            crate::__private::drop_panic_payload(payload);
                        }
                    }
                }
                let host_perm =
                    unsafe { crate::permissions::RawHostPermissionCheck::from_host(host) }
                        .and_then(crate::permissions::OwnedHostPermissionCheck::from_raw);
                let erased: ErasedPrefixHandler = Box::new(move |name, codec, payload, tag| {
                    Box::pin(handler(name, codec, payload, tag))
                });
                let raw_state = Box::into_raw(Box::new(PrefixListenerState {
                    handler: erased,
                    host_perm,
                })) as *mut core::ffi::c_void;
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    drop_state(raw_state);
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                let mut flags = 0u8;
                if options.is_global() {
                    flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_GLOBAL;
                }
                if options.is_prepend() {
                    flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_PREPEND;
                }
                if options.is_once() {
                    flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_ONCE;
                }
                let status = (vtable.on_wire_prefix)(
                    host.host_data,
                    prefix.as_ptr(),
                    prefix.len(),
                    flags,
                    codec_mask,
                    raw_state,
                    trampoline,
                    drop_state,
                );
                if status == cordis_plugin_abi::c_abi_v1::STATUS_OK {
                    Ok(())
                } else {
                    Err(PluginError::with_code(
                        "cordis/event-register",
                        format!("host rejected wire prefix listener (status {status})"),
                    ))
                }
            }
        }
    }

    /// Emits a raw wire event with an optional `origin_tag` for bridge echo-loop
    /// prevention.
    pub async fn emit_wire_tagged(
        &self,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AlignedBytes16,
        origin_tag: Option<u64>,
    ) -> PluginResult {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let routing = if scoped {
                    cordis_core::event::Routing::Scoped(inner.scope())
                } else {
                    cordis_core::event::Routing::Unscoped
                };
                let wire_payload = cordis_core::event::OpaqueWirePayload {
                    codec: codec.to_bit(),
                    bytes: payload.into_wire_bytes(),
                    origin_tag,
                };
                inner
                    .emit_wire(event_name, routing, wire_payload)
                    .await
                    .map_err(|e| PluginError::with_code("cordis/event-dispatch", e.to_string()))
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                match (vtable.emit_event)(
                    host.host_data,
                    event_name.as_ptr(),
                    event_name.len(),
                    u8::from(scoped),
                    codec.to_abi_tag(),
                    payload.as_ptr(),
                    payload.len(),
                    u8::from(origin_tag.is_some()),
                    origin_tag.unwrap_or(0),
                )
                .await
                {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let ctx_id = ctx_handle.handle_id()?;
                crate::wasm_host::emit_event(
                    ctx_id,
                    event_name,
                    scoped,
                    codec,
                    payload.as_slice(),
                    origin_tag,
                )
            }
        }
    }

    /// Queries a raw wire event with an optional `origin_tag` for bridge
    /// echo-loop prevention.
    pub async fn query_wire_tagged(
        &self,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AlignedBytes16,
        origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AlignedBytes16)>> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let routing = if scoped {
                    cordis_core::event::Routing::Scoped(inner.scope())
                } else {
                    cordis_core::event::Routing::Unscoped
                };
                let wire_payload = cordis_core::event::OpaqueWirePayload {
                    codec: codec.to_bit(),
                    bytes: payload.into_wire_bytes(),
                    origin_tag,
                };
                match inner
                    .query_wire(event_name, routing, wire_payload)
                    .await
                    .map_err(|e| PluginError::with_code("cordis/event-dispatch", e.to_string()))?
                {
                    cordis_core::event::QueryOutcome::Answer(out) => {
                        let out_codec = WireCodec::select_from_mask(out.codec).ok_or_else(|| {
                            PluginError::with_code(
                                "cordis/codec-unsupported",
                                format!("unsupported wire response codec mask {}", out.codec),
                            )
                        })?;
                        Ok(Some((
                            out_codec,
                            AlignedBytes16::from_wire_bytes(out.bytes),
                        )))
                    }
                    cordis_core::event::QueryOutcome::Miss => Ok(None),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                match (vtable.query_event)(
                    host.host_data,
                    event_name.as_ptr(),
                    event_name.len(),
                    u8::from(scoped),
                    codec.to_abi_tag(),
                    payload.as_ptr(),
                    payload.len(),
                    u8::from(origin_tag.is_some()),
                    origin_tag.unwrap_or(0),
                )
                .await
                {
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec: resp_codec,
                        payload,
                    } => {
                        let out_codec = WireCodec::from_abi_tag(resp_codec).ok_or_else(|| {
                            PluginError::with_code(
                                "cordis/codec-unsupported",
                                format!("unsupported wire response codec tag {resp_codec}"),
                            )
                        })?;
                        Ok(Some((
                            out_codec,
                            AlignedBytes16::from_abi_owned_bytes(payload),
                        )))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Ok(None),
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let ctx_id = ctx_handle.handle_id()?;
                let out = crate::wasm_host::query_event(
                    ctx_id,
                    event_name,
                    scoped,
                    codec,
                    payload.as_slice(),
                    origin_tag,
                )?;
                Ok(out.map(|(resp_codec, bytes)| (resp_codec, AlignedBytes16::from_vec(bytes))))
            }
        }
    }

    /// Dispatches a raw wire waterfall event with an optional `origin_tag` for
    /// bridge echo-loop prevention.
    pub async fn waterfall_wire_tagged(
        &self,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AlignedBytes16,
        origin_tag: Option<u64>,
    ) -> PluginResult<(WireCodec, AlignedBytes16)> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Core { inner, .. } => {
                let routing = if scoped {
                    cordis_core::event::Routing::Scoped(inner.scope())
                } else {
                    cordis_core::event::Routing::Unscoped
                };
                let wire_payload = cordis_core::event::OpaqueWirePayload {
                    codec: codec.to_bit(),
                    bytes: payload.into_wire_bytes(),
                    origin_tag,
                };
                let out = inner
                    .waterfall_wire(event_name, routing, wire_payload, |p| async move {
                        Ok::<_, std::convert::Infallible>(p)
                    })
                    .await
                    .map_err(|e| PluginError::with_code("cordis/event-dispatch", e.to_string()))?;
                let out_codec = WireCodec::select_from_mask(out.codec).ok_or_else(|| {
                    PluginError::with_code(
                        "cordis/codec-unsupported",
                        format!("unsupported wire response codec mask {}", out.codec),
                    )
                })?;
                Ok((out_codec, AlignedBytes16::from_wire_bytes(out.bytes)))
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let Some(vtable) = (unsafe { host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                match (vtable.waterfall_event)(
                    host.host_data,
                    event_name.as_ptr(),
                    event_name.len(),
                    u8::from(scoped),
                    codec.to_abi_tag(),
                    payload.as_ptr(),
                    payload.len(),
                    u8::from(origin_tag.is_some()),
                    origin_tag.unwrap_or(0),
                )
                .await
                {
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec: resp_codec,
                        payload,
                    } => {
                        let out_codec = WireCodec::from_abi_tag(resp_codec).ok_or_else(|| {
                            PluginError::with_code(
                                "cordis/codec-unsupported",
                                format!("unsupported wire response codec tag {resp_codec}"),
                            )
                        })?;
                        Ok((out_codec, AlignedBytes16::from_abi_owned_bytes(payload)))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Err(
                        PluginError::with_code("cordis/event-miss", "waterfall returned miss"),
                    ),
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                let ctx_id = ctx_handle.handle_id()?;
                let (resp_codec, bytes) = crate::wasm_host::waterfall_event(
                    ctx_id,
                    event_name,
                    scoped,
                    codec,
                    payload.as_slice(),
                    origin_tag,
                )?;
                Ok((resp_codec, AlignedBytes16::from_vec(bytes)))
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn register_bridged_event<F, Fut>(
        &self,
        event_name: &str,
        role: u8,
        flags: u8,
        codec_mask: u8,
        handler: F,
    ) -> Result<(), PluginError>
    where
        F: Fn(
                u8,
                AlignedBytes16,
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
                    u8,
                    AlignedBytes16,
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
            codec: u8,
            payload_ptr: *const u8,
            payload_len: usize,
            next_ctx: *mut core::ffi::c_void,
            next_fn: Option<
                extern "C" fn(
                    *mut core::ffi::c_void,
                    u8,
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
                    AlignedBytes16::empty()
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
                    AlignedBytes16::from_slice(unsafe {
                        std::slice::from_raw_parts(payload_ptr, payload_len)
                    })
                };
                let state_ref = unsafe { &*(state as *const BridgedEventState) };
                let call_perm = state_ref
                    .host_perm
                    .as_ref()
                    .and_then(crate::permissions::OwnedHostPermissionCheck::clone_owned);
                let fut = (state_ref.handler)(codec, payload, next);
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
            #[cfg(feature = "host-static")]
            ContextBackend::Core { .. } => None,
            ContextBackend::Stabby(host) => {
                unsafe { crate::permissions::RawHostPermissionCheck::from_host(host) }
                    .and_then(crate::permissions::OwnedHostPermissionCheck::from_raw)
            }
        };
        let erased: ErasedEventHandler =
            Box::new(move |codec, payload, next| Box::pin(handler(codec, payload, next)));
        let raw_state = Box::into_raw(Box::new(BridgedEventState {
            handler: erased,
            host_perm,
        })) as *mut core::ffi::c_void;

        match &self.backend {
            #[cfg(feature = "host-static")]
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
                if let Err(err) = bridge.ops().register_event(
                    inner,
                    event_name,
                    role,
                    flags,
                    codec_mask,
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
                let status = (vtable.register_event_listener)(
                    host.host_data,
                    event_name.as_ptr(),
                    event_name.len(),
                    role,
                    flags,
                    codec_mask,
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
const SERDE_EVENT_CODEC_MASK: u8 = cordis_plugin_abi::c_abi_v1::CODEC_BIT_POSTCARD
    | cordis_plugin_abi::c_abi_v1::CODEC_BIT_CBOR
    | cordis_plugin_abi::c_abi_v1::CODEC_BIT_JSON;

#[cfg(not(target_arch = "wasm32"))]
const PORTABLE_EVENT_CODEC_MASK: u8 = cordis_plugin_abi::c_abi_v1::CODEC_BIT_RKYV
    | cordis_plugin_abi::c_abi_v1::CODEC_BIT_POSTCARD
    | cordis_plugin_abi::c_abi_v1::CODEC_BIT_CBOR
    | cordis_plugin_abi::c_abi_v1::CODEC_BIT_JSON;

#[cfg(not(target_arch = "wasm32"))]
fn select_portable_event_codec(mask: u8) -> u8 {
    use cordis_plugin_abi::c_abi_v1;
    if mask & c_abi_v1::CODEC_BIT_RKYV != 0 {
        c_abi_v1::CODEC_RKYV
    } else if mask & c_abi_v1::CODEC_BIT_POSTCARD != 0 {
        c_abi_v1::CODEC_POSTCARD
    } else if mask & c_abi_v1::CODEC_BIT_CBOR != 0 {
        c_abi_v1::CODEC_CBOR
    } else {
        c_abi_v1::CODEC_JSON
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn fallback_portable_event_codec(refreshed_mask: u8, previous_codec: u8) -> u8 {
    use cordis_plugin_abi::c_abi_v1;
    if refreshed_mask & c_abi_v1::CODEC_BIT_RKYV != 0 && previous_codec != c_abi_v1::CODEC_RKYV {
        c_abi_v1::CODEC_RKYV
    } else if refreshed_mask & c_abi_v1::CODEC_BIT_POSTCARD != 0
        && previous_codec != c_abi_v1::CODEC_POSTCARD
    {
        c_abi_v1::CODEC_POSTCARD
    } else if refreshed_mask & c_abi_v1::CODEC_BIT_CBOR != 0
        && previous_codec != c_abi_v1::CODEC_CBOR
    {
        c_abi_v1::CODEC_CBOR
    } else {
        c_abi_v1::CODEC_JSON
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn select_serde_event_codec(mask: u8) -> u8 {
    use cordis_plugin_abi::c_abi_v1;
    if mask & c_abi_v1::CODEC_BIT_POSTCARD != 0 {
        c_abi_v1::CODEC_POSTCARD
    } else if mask & c_abi_v1::CODEC_BIT_CBOR != 0 {
        c_abi_v1::CODEC_CBOR
    } else {
        c_abi_v1::CODEC_JSON
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn fallback_serde_event_codec(refreshed_mask: u8, previous_codec: u8) -> u8 {
    use cordis_plugin_abi::c_abi_v1;
    if refreshed_mask & c_abi_v1::CODEC_BIT_POSTCARD != 0
        && previous_codec != c_abi_v1::CODEC_POSTCARD
    {
        c_abi_v1::CODEC_POSTCARD
    } else if refreshed_mask & c_abi_v1::CODEC_BIT_CBOR != 0
        && previous_codec != c_abi_v1::CODEC_CBOR
    {
        c_abi_v1::CODEC_CBOR
    } else {
        c_abi_v1::CODEC_JSON
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn is_codec_retry_error(code: &str) -> bool {
    code == cordis_plugin_abi::c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED
        || code == "cordis/codec-unsupported"
}

#[cfg(not(target_arch = "wasm32"))]
fn encode_serde_event<T: serde::Serialize>(codec: u8, value: &T) -> PluginResult<Vec<u8>> {
    use cordis_plugin_abi::c_abi_v1;
    match codec {
        c_abi_v1::CODEC_POSTCARD => crate::portable_codec::encode_postcard(value),
        c_abi_v1::CODEC_CBOR => crate::portable_codec::encode_cbor(value),
        c_abi_v1::CODEC_JSON => crate::portable_codec::encode_json(value),
        other => Err(PluginError::with_code(
            c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
            format!("unsupported serde event codec tag {other}"),
        )),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_serde_event<T: serde::de::DeserializeOwned>(codec: u8, bytes: &[u8]) -> PluginResult<T> {
    use cordis_plugin_abi::c_abi_v1;
    match codec {
        c_abi_v1::CODEC_POSTCARD => crate::portable_codec::decode_postcard(bytes),
        c_abi_v1::CODEC_CBOR => crate::portable_codec::decode_cbor(bytes),
        c_abi_v1::CODEC_JSON => crate::portable_codec::decode_json(bytes),
        other => Err(PluginError::with_code(
            c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
            format!("unsupported serde event codec tag {other}"),
        )),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn listener_options_flags(options: event::ListenerOptions) -> u8 {
    let mut flags = 0u8;
    if options.is_global() {
        flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_GLOBAL;
    }
    if options.is_prepend() {
        flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_PREPEND;
    }
    if options.is_once() {
        flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_ONCE;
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
        u8,
        *const u8,
        usize,
    ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
        'static,
        cordis_plugin_abi::stabby_v1::AbiBytesResult,
    >,
    drop_next: Option<extern "C" fn(*mut core::ffi::c_void)>,
}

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
pub struct SdkNext<E: event::Event> {
    raw: RawNextInvoker,
    codec: u8,
    _marker: core::marker::PhantomData<fn(E::Args) -> E::Output>,
}

#[cfg(not(target_arch = "wasm32"))]
impl<E: event::Event> SdkNext<E> {
    fn new(raw: RawNextInvoker, codec: u8) -> Self {
        Self {
            raw,
            codec,
            _marker: core::marker::PhantomData,
        }
    }

    /// Invokes the remainder of the waterfall pipeline with `args`.
    pub async fn call(mut self, args: E::Args) -> PluginResult<E::Output>
    where
        E::Args: serde::Serialize,
        E::Output: serde::de::DeserializeOwned,
    {
        let payload = encode_serde_event(self.codec, &args)?;
        let ctx = core::mem::replace(&mut self.raw.ctx, core::ptr::null_mut());
        self.raw.drop_next = None;
        let res = (self.raw.call)(ctx, self.codec, payload.as_ptr(), payload.len()).await;
        match res {
            cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { codec, payload } => {
                decode_serde_event(codec, payload.as_slice())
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
#[cfg(feature = "host-static")]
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

#[cfg(feature = "host-static")]
impl<P: Plugin + Sized> PluginExt for P {}

/// Common imports for authoring Cordis plugins.
pub mod prelude {
    pub use crate::event::{self, Event, ListenerOptions, QueryOutcome, Routing, Scope};
    #[cfg(feature = "host-static")]
    pub use crate::event::{
        Next, around, mapper, mapper_sync, observer, observer_sync, responder, responder_sync,
    };
    #[cfg(feature = "host-static")]
    pub use crate::PluginExt;
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::{DynamicPortableClient, SdkNext};
    pub use crate::{
        AlignedBytes16, ArchivedView, ConfigError, ContainerDirKind, Context, CordisData, CordisServiceContract,
        LocalizedText, LogLevel, PermissionEntitlements, PluginConfig, PluginError, PluginResult,
        SdkDispatchError, SdkEffectRegistration, SdkEffectRegistrationError,
        SdkListenerRegistration, SdkListenerRegistrationError, SdkRealmMappingError, SdkScope,
        SdkServiceRealm, ServiceError, ServicePublicationHandle, TaskHandle, cordis_data,
        cordis_plugin, cordis_require_permission, cordis_service,
    };
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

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

    #[test]
    fn aligned_bytes_16_and_rkyv_local_arena_roundtrip_invariant() {
        let payload = vec![
            "alpha".to_owned(),
            "beta-cordis-zero-tls".to_owned(),
            "gamma".to_owned(),
        ];
        let aligned = encode_rkyv_aligned(&payload).expect("local-arena rkyv encode");
        assert!(aligned.is_aligned_16());
        assert!(!aligned.is_empty());

        let abi_bytes = aligned.to_abi_owned_bytes();
        assert!(abi_bytes.is_aligned_16());
        assert_eq!(abi_bytes.as_slice(), aligned.as_slice());

        let decoded: Vec<String> = decode_rkyv(abi_bytes.as_slice()).expect("rkyv decode");
        assert_eq!(decoded, payload);

        #[cfg(feature = "host-static")]
        {
            let wire = cordis_core::event::WireBytes::Owned(aligned.clone().into_erased_arc());
            assert_eq!(wire.as_slice(), aligned.as_slice());
            assert!((wire.as_slice().as_ptr() as usize).is_multiple_of(16));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scoped_tls_future_isolates_concurrent_tasks_and_restores_nested_scopes() {
        struct PrefixPermChecker(&'static str);
        impl CallerPermissionCheck for PrefixPermChecker {
            fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool {
                caller_plugin_id.starts_with(self.0) && permission_id == "op:read"
            }
        }

        let mut handles = Vec::new();
        for idx in 0..32usize {
            let caller_id = format!("tenant.{idx}");
            let expected_data = std::path::PathBuf::from(format!("/sandbox/tenant-{idx}/data"));
            let dirs = ContainerDirs {
                data_dir: expected_data.clone(),
                cache_dir: std::path::PathBuf::from(format!("/sandbox/tenant-{idx}/cache")),
                tmp_dir: std::path::PathBuf::from(format!("/sandbox/tenant-{idx}/tmp")),
            };
            let caller = CallerContext {
                plugin_id: caller_id.clone(),
                checker: Arc::new(PrefixPermChecker("tenant.")),
            };
            handles.push(tokio::spawn(crate::permissions::with_caller_context(
                caller,
                crate::permissions::with_container_dirs(dirs, async move {
                    for _ in 0..8 {
                        assert_eq!(
                            crate::permissions::current_caller_plugin_id().as_deref(),
                            Some(caller_id.as_str())
                        );
                        assert!(crate::permissions::current_caller_has_permission("op:read"));
                        assert!(!crate::permissions::current_caller_has_permission("op:write"));
                        assert_eq!(
                            crate::permissions::current_container_dir(ContainerDirKind::Data),
                            Some(expected_data.clone())
                        );
                        tokio::task::yield_now().await;
                    }
                    let nested = CallerContext {
                        plugin_id: format!("nested.{idx}"),
                        checker: Arc::new(PrefixPermChecker("nested.")),
                    };
                    crate::permissions::with_caller_context(nested, async {
                        assert_eq!(
                            crate::permissions::current_caller_plugin_id().as_deref(),
                            Some(format!("nested.{idx}").as_str())
                        );
                        tokio::task::yield_now().await;
                    })
                    .await;
                    assert_eq!(
                        crate::permissions::current_caller_plugin_id().as_deref(),
                        Some(caller_id.as_str())
                    );
                }),
            )));
        }

        for h in handles {
            h.await.expect("concurrent scoped TLS task must succeed");
        }
        assert_eq!(crate::permissions::current_caller_plugin_id(), None);
        assert_eq!(
            crate::permissions::current_container_dir(ContainerDirKind::Data),
            None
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
        drop_fn.unwrap()(data);
        assert_eq!(DROPS.load(Ordering::SeqCst), before + 1);
    }

    fn make_mock_host_vtable() -> &'static cordis_plugin_abi::stabby_v1::AbiHostVtable {
        use cordis_plugin_abi::stabby_v1::{
            AbiBytesResult, AbiDerivedContextResult, AbiHandleResult, AbiHostVtable,
            AbiNativeServiceLease, AbiPubResult, AbiRealmMapping, AbiStatus, AbiTypeReport,
            EventCallbackFn, PortableDispatchFn, into_bytes_future, into_status_future,
            stabby::future::DynFuture,
        };
        use core::ffi::c_void;

        static NEXT_PUB_ID: AtomicU64 = AtomicU64::new(1);
        static NEXT_HANDLE_ID: AtomicU64 = AtomicU64::new(100);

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
        extern "C" fn noop_provide_service(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: *const AbiTypeReport,
            native_state: *mut c_void,
            native_drop: Option<extern "C" fn(*mut c_void)>,
            _: u8,
            portable_state: *mut c_void,
            _: Option<PortableDispatchFn>,
            portable_drop: Option<extern "C" fn(*mut c_void)>,
        ) -> AbiPubResult {
            if let Some(f) = native_drop {
                f(native_state);
            }
            if let Some(f) = portable_drop {
                f(portable_state);
            }
            AbiPubResult::ok(NEXT_PUB_ID.fetch_add(1, Ordering::SeqCst))
        }
        extern "C" fn noop_unpublish_service(_: *mut c_void, _: u64) -> AbiStatus {
            AbiStatus::Ok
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
        extern "C" fn noop_portable_mask(_: *mut c_void, _: *const u8, _: usize) -> u8 {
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
            _: u8,
            s: *mut c_void,
            _: EventCallbackFn,
            drop_s: extern "C" fn(*mut c_void),
        ) -> i32 {
            drop_s(s);
            0
        }
        extern "C" fn noop_event_codec_mask(_: *mut c_void, _: *const u8, _: usize) -> u8 {
            0xFF
        }
        extern "C" fn noop_on_wire_prefix(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            _: u8,
            s: *mut c_void,
            _: cordis_plugin_abi::stabby_v1::WirePrefixCallbackFn,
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
            _: u8,
            _: *const u8,
            _: usize,
            _: u8,
            _: u64,
        ) -> DynFuture<'static, AbiStatus> {
            into_status_future(async { AbiStatus::Ok })
        }
        extern "C" fn noop_query_or_waterfall(
            _: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            _: u8,
            _: *const u8,
            _: usize,
            _: u8,
            _: u64,
        ) -> DynFuture<'static, AbiBytesResult> {
            into_bytes_future(async { AbiBytesResult::Miss })
        }
        extern "C" fn noop_stream_open(
            _: *mut c_void,
            _: u32,
        ) -> cordis_plugin_abi::stabby_v1::AbiStreamPairResult {
            cordis_plugin_abi::stabby_v1::AbiStreamPairResult::err("cordis/unimplemented", "mock")
        }
        extern "C" fn noop_stream_send(
            _: *mut c_void,
            _: u64,
            _: u8,
            _: *const u8,
            _: usize,
        ) -> DynFuture<'static, AbiStatus> {
            into_status_future(async { AbiStatus::Ok })
        }
        extern "C" fn noop_stream_recv(
            _: *mut c_void,
            _: u64,
        ) -> DynFuture<'static, AbiBytesResult> {
            into_bytes_future(async { AbiBytesResult::Miss })
        }
        extern "C" fn noop_stream_grant(_: *mut c_void, _: u64, _: u32) -> AbiStatus {
            AbiStatus::Ok
        }
        extern "C" fn noop_stream_close(_: *mut c_void, _: u64) -> AbiStatus {
            AbiStatus::Ok
        }
        extern "C" fn mock_new_handle(_: *mut c_void) -> AbiHandleResult {
            AbiHandleResult::ok(NEXT_HANDLE_ID.fetch_add(1, Ordering::SeqCst))
        }
        extern "C" fn mock_with_isolated(
            data: *mut c_void,
            _: *const u8,
            _: usize,
        ) -> AbiDerivedContextResult {
            AbiDerivedContextResult::ok(mock_clone_host(data))
        }
        extern "C" fn mock_with_realms(
            data: *mut c_void,
            _: *const AbiRealmMapping,
            _: usize,
        ) -> AbiDerivedContextResult {
            AbiDerivedContextResult::ok(mock_clone_host(data))
        }
        extern "C" fn mock_with_child_scope(data: *mut c_void) -> AbiDerivedContextResult {
            AbiDerivedContextResult::ok(mock_clone_host(data))
        }
        extern "C" fn noop_drop_handle(_: *mut c_void, _: u8, _: u64) {}
        extern "C" fn noop_log(_: *mut c_void, _: u8, _: *const u8, _: usize, _: *const u8, _: usize) {}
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
            provide_service: noop_provide_service,
            unpublish_service: noop_unpublish_service,
            lookup_native_service: noop_lookup_native,
            portable_service_codec_mask: noop_portable_mask,
            call_portable_service: noop_call_portable,
            register_event_listener: noop_reg_event,
            on_wire_prefix: noop_on_wire_prefix,
            event_codec_mask: noop_event_codec_mask,
            emit_event: noop_emit_event,
            query_event: noop_query_or_waterfall,
            waterfall_event: noop_query_or_waterfall,
            stream_open: noop_stream_open,
            stream_send: noop_stream_send,
            stream_recv: noop_stream_recv,
            stream_grant: noop_stream_grant,
            stream_close: noop_stream_close,
            new_service_realm: mock_new_handle,
            with_isolated_service: mock_with_isolated,
            with_service_realms: mock_with_realms,
            scope: mock_new_handle,
            with_child_scope: mock_with_child_scope,
            drop_handle: noop_drop_handle,
            log: noop_log,
            clone_host: mock_clone_host,
            drop_host: mock_drop_host,
            caller_plugin_id: mock_caller_id,
            caller_has_permission: mock_caller_has_perm,
            container_dir: noop_container_dir,
        };
        &VTABLE
    }

    #[tokio::test]
    async fn stabby_handles_unpublish_scope_realm_and_codec_fallback_retry_invariants() {
        use cordis_plugin_abi::c_abi_v1;
        use cordis_plugin_abi::stabby_v1::{
            AbiDerivedContextResult, AbiHostContext, AbiHostVtable, AbiRealmMapping, AbiStatus,
            into_status_future, stabby::future::DynFuture,
        };
        use core::ffi::c_void;
        use std::sync::Mutex as StdMutex;

        struct TrackingHost {
            unpublished: StdMutex<Vec<u64>>,
            dropped_handles: StdMutex<Vec<(u8, u64)>>,
            emit_codecs: StdMutex<Vec<u8>>,
        }

        extern "C" fn track_unpublish(data: *mut c_void, pub_id: u64) -> AbiStatus {
            let h = unsafe { &*(data as *const Arc<TrackingHost>) };
            h.unpublished.lock().unwrap().push(pub_id);
            AbiStatus::Ok
        }
        extern "C" fn track_drop_handle(data: *mut c_void, kind: u8, id: u64) {
            let h = unsafe { &*(data as *const Arc<TrackingHost>) };
            h.dropped_handles.lock().unwrap().push((kind, id));
        }
        extern "C" fn dynamic_event_mask(data: *mut c_void, _: *const u8, _: usize) -> u8 {
            let h = unsafe { &*(data as *const Arc<TrackingHost>) };
            if h.emit_codecs.lock().unwrap().is_empty() {
                c_abi_v1::CODEC_BIT_POSTCARD | c_abi_v1::CODEC_BIT_JSON
            } else {
                c_abi_v1::CODEC_BIT_JSON
            }
        }
        extern "C" fn retry_emit_event(
            data: *mut c_void,
            _: *const u8,
            _: usize,
            _: u8,
            codec: u8,
            _: *const u8,
            _: usize,
            _: u8,
            _: u64,
        ) -> DynFuture<'static, AbiStatus> {
            let h = unsafe { &*(data as *const Arc<TrackingHost>) };
            let mut seen = h.emit_codecs.lock().unwrap();
            let first = seen.is_empty();
            seen.push(codec);
            drop(seen);
            if first {
                into_status_future(async {
                    AbiStatus::err(
                        c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                        "bucket narrowed concurrently",
                    )
                })
            } else {
                into_status_future(async { AbiStatus::Ok })
            }
        }
        extern "C" fn clone_tracking(data: *mut c_void) -> *mut c_void {
            let h = unsafe { &*(data as *const Arc<TrackingHost>) };
            Box::into_raw(Box::new(Arc::clone(h))) as *mut c_void
        }
        extern "C" fn drop_tracking(data: *mut c_void) {
            if !data.is_null() {
                unsafe { drop(Box::from_raw(data as *mut Arc<TrackingHost>)) };
            }
        }
        extern "C" fn track_with_realms(
            data: *mut c_void,
            _: *const AbiRealmMapping,
            _: usize,
        ) -> AbiDerivedContextResult {
            AbiDerivedContextResult::ok(clone_tracking(data))
        }

        let base = make_mock_host_vtable();
        let vtable = Box::leak(Box::new(AbiHostVtable {
            unpublish_service: track_unpublish,
            drop_handle: track_drop_handle,
            event_codec_mask: dynamic_event_mask,
            emit_event: retry_emit_event,
            with_service_realms: track_with_realms,
            clone_host: clone_tracking,
            drop_host: drop_tracking,
            ..*base
        }));

        let tracker = Arc::new(TrackingHost {
            unpublished: StdMutex::new(Vec::new()),
            dropped_handles: StdMutex::new(Vec::new()),
            emit_codecs: StdMutex::new(Vec::new()),
        });
        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(Arc::clone(&tracker))) as *mut c_void,
            vtable: vtable as *const AbiHostVtable,
        };
        let ctx = Context::from_stabby(host);

        let realm = ctx.new_service_realm();
        let realm_id = realm.handle_id().expect("stabby realm handle");
        assert_ne!(realm_id, 0);
        let child_ctx = ctx
            .with_service_realms([("demo.svc", realm.clone())])
            .expect("with_service_realms should succeed");
        let scope = child_ctx.scope();
        let scope_id = scope.handle_id().expect("stabby scope handle");
        assert_ne!(scope_id, 0);
        drop(realm);
        drop(scope);
        assert_eq!(
            *tracker.dropped_handles.lock().unwrap(),
            vec![
                (c_abi_v1::HANDLE_KIND_SERVICE_REALM, realm_id),
                (c_abi_v1::HANDLE_KIND_SCOPE, scope_id),
            ]
        );

        #[derive(Clone)]
        struct MockSvc;
        #[cfg(feature = "host-static")]
        impl cordis_core::Service for MockSvc {
            const NAME: &'static str = "test.stabby.unpublish";
        }
        impl CordisServiceContract for MockSvc {
            const SERVICE_NAME: &'static str = "test.stabby.unpublish";
            const ABI_REPORT: &'static AbiTypeReport =
                <u8 as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT;
            fn into_native_endpoint(self) -> (*mut c_void, extern "C" fn(*mut c_void)) {
                extern "C" fn noop_drop(_: *mut c_void) {}
                (core::ptr::null_mut(), noop_drop)
            }
            unsafe fn from_native_endpoint(
                _: cordis_plugin_abi::stabby_v1::AbiNativeServiceLease,
            ) -> Self {
                MockSvc
            }
        }
        let pub_handle = ctx.provide(MockSvc).expect("stabby provide");
        let pub_id = pub_handle.pub_id().expect("pub_id");
        pub_handle.remove().expect("unpublish_service");
        assert_eq!(*tracker.unpublished.lock().unwrap(), vec![pub_id]);

        struct TestEv;
        impl event::Event for TestEv {
            const NAME: &'static str = "test.event.codec_retry";
            type Args = String;
            type Output = ();
        }
        ctx.emit_event::<TestEv>(false, "hello".to_owned())
            .await
            .expect("single codec fallback retry should succeed");
        assert_eq!(
            *tracker.emit_codecs.lock().unwrap(),
            vec![c_abi_v1::CODEC_POSTCARD, c_abi_v1::CODEC_JSON]
        );
    }

    #[tokio::test]
    async fn catch_panic_future_contains_drop_panic_and_panicking_payload() {
        struct DropBomb;
        impl Drop for DropBomb {
            fn drop(&mut self) {
                panic!("drop bomb exploded");
            }
        }

        let pending_bomb = crate::__private::CatchPanicFuture::new(async {
            let _bomb = DropBomb;
            std::future::pending::<()>().await;
        });
        drop(pending_bomb);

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

        let host = AbiHostContext::NULL;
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
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn provide_on_stabby_scopes_host_permission_check_outside_apply() {
        use cordis_plugin_abi::stabby_v1::{AbiHostContext, AbiNativeServiceLease, AbiTypeReport};
        use core::ffi::c_void;
        use std::sync::Mutex as StdMutex;

        let drops = Arc::new(AtomicUsize::new(0));
        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(Arc::clone(&drops))) as *mut c_void,
            vtable: make_mock_host_vtable(),
        };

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

        #[derive(Clone)]
        struct CapturingSvc {
            captured: Arc<StdMutex<Option<crate::permissions::OwnedHostPermissionCheck>>>,
        }
        #[cfg(feature = "host-static")]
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
                *self.captured.lock().unwrap() = owned;
                (core::ptr::null_mut(), noop_drop)
            }
            unsafe fn from_native_endpoint(_: AbiNativeServiceLease) -> Self {
                unreachable!("not used in this test")
            }
        }

        let captured = Arc::new(StdMutex::new(None));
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
            .unwrap()
            .take()
            .expect("into_native_endpoint must capture OwnedHostPermissionCheck outside apply");
        crate::permissions::with_host_permission_check_sync(owned.raw(), || {
            assert!(crate::permissions::require_caller_permission("allowed:op").is_ok());
            assert!(crate::permissions::require_caller_permission("denied:op").is_err());
        });
        drop(owned);

        // 4 balanced drops: ctx, provide's scoped host clone, captured owned check,
        // and the returned ServicePublicationHandle's host clone.
        assert_eq!(drops.load(Ordering::SeqCst), 4);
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
            .spawn_task(async { std::future::pending::<u32>().await })
            .expect("spawn_task should succeed");
        handle.abort();
        assert_eq!(handle.join().await, None);
    }

    #[tokio::test]
    async fn stabby_spawn_task_contains_output_drop_panic_when_receiver_dropped() {
        use cordis_plugin_abi::stabby_v1::{
            AbiHostContext, AbiHostVtable, AbiStatus, stabby::future::DynFuture,
        };
        use core::ffi::c_void;
        use std::sync::Mutex as StdMutex;

        struct PanickingOutput;
        impl Drop for PanickingOutput {
            fn drop(&mut self) {
                panic!("spawn_task output drop exploded");
            }
        }

        struct CaptureHost {
            tx: StdMutex<Option<tokio::sync::oneshot::Sender<DynFuture<'static, AbiStatus>>>>,
        }

        extern "C" fn capture_spawn_task(
            data: *mut c_void,
            fut: DynFuture<'static, AbiStatus>,
        ) -> i32 {
            let host = unsafe { &*(data as *const CaptureHost) };
            if let Some(tx) = host.tx.lock().unwrap().take() {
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
            spawn_task: capture_spawn_task,
            drop_host: drop_capture_host,
            ..*base
        }));

        let (fut_tx, fut_rx) = tokio::sync::oneshot::channel();
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();

        let host = AbiHostContext {
            host_data: Box::into_raw(Box::new(CaptureHost {
                tx: StdMutex::new(Some(fut_tx)),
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

    #[cfg(feature = "host-static")]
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
            fn provide_service_multi_lane(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: core::any::TypeId,
                _: Arc<dyn std::any::Any + Send + Sync>,
                _: &AbiTypeReport,
                endpoint_ptr: *mut c_void,
                drop_fn: extern "C" fn(*mut c_void),
                portable: Option<(
                    u8,
                    *mut c_void,
                    cordis_plugin_abi::stabby_v1::PortableDispatchFn,
                    extern "C" fn(*mut c_void),
                )>,
            ) -> Result<Box<dyn FnOnce() -> Result<(), String> + Send + Sync>, String> {
                drop_fn(endpoint_ptr);
                if let Some((_, p_state, _, p_drop)) = portable {
                    p_drop(p_state);
                }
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
                _: u8,
                _: Vec<u8>,
            ) -> DynFuture<'static, AbiStatus> {
                into_status_future(async { AbiStatus::Ok })
            }
            fn query_event(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: bool,
                _: u8,
                _: Vec<u8>,
            ) -> DynFuture<'static, AbiBytesResult> {
                into_bytes_future(async { AbiBytesResult::Miss })
            }
            fn waterfall_event(
                &self,
                _: &cordis_core::Context,
                _: &str,
                _: bool,
                _: u8,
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
        assert!(sdk_ctx.try_service::<DummySvc>().is_none());
    }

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

        assert!(matches!(
            __private::run_stabby_prepare::<()>(core::ptr::null(), 0),
            AbiStatus::Ok
        ));

        let dummy_host = AbiHostContext::NULL;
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
        static DROP_CALLED: AtomicBool = AtomicBool::new(false);
        extern "C" fn track_drop_all(_ptr: *mut u64, _len: usize, _cap: usize) {
            DROP_CALLED.store(true, Ordering::SeqCst);
        }

        let misaligned = core::ptr::without_provenance_mut::<u64>(1);
        assert!(!misaligned.is_aligned());

        drop_abi_owned_vec_all::<u64>(misaligned, 1, 1);
        drop_abi_owned_vec_buf::<u64>(misaligned, 1);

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

    #[tokio::test]
    async fn stream_rx_from_abi_errors_gracefully_without_panicking() {
        // 1. Error status from host/provider -> errored CordisStreamRx, no panic
        let err_abi = cordis_plugin_abi::stabby_v1::AbiStreamPairResult::err(
            "cordis/test-stream-err",
            "simulated failure",
        );
        let mut rx = <CordisStreamRx<u32> as CordisFfiTransfer>::from_abi(err_abi);
        let first = rx.recv().await.expect_err("first recv should return stored error");
        assert_eq!(first.code.as_deref(), Some("cordis/test-stream-err"));
        assert!(rx.recv().await.unwrap().is_none(), "subsequent recv should yield EOF");

        // 2. Ok status with missing ambient consumer Context -> errored CordisStreamRx, no panic
        let ok_no_ctx = cordis_plugin_abi::stabby_v1::AbiStreamPairResult::ok(
            cordis_plugin_abi::c_abi_v1::CODEC_JSON as u64,
            42,
        );
        let mut rx2 = <CordisStreamRx<u32> as CordisFfiTransfer>::from_abi(ok_no_ctx);
        let err = rx2.recv().await.expect_err("missing consumer context must return error");
        assert_eq!(err.code.as_deref(), Some("cordis/stream-context-missing"));
    }

    #[cfg(feature = "host-static")]
    #[tokio::test]
    async fn stream_rx_closed_handle_rejects_into_wire_handle_and_aligned_bytes_zero_copy_roundtrip() {
        let core_ctx = cordis_core::Context::new();
        let sdk_ctx = Context::from_core(core_ctx);
        let (_tx, rx) = sdk_ctx.open_stream::<u32>(2).unwrap();
        rx.close().unwrap();
        let err = rx
            .into_wire_handle(WireCodec::Json)
            .expect_err("closed stream receiver must reject into_wire_handle");
        assert_eq!(err.code.as_deref(), Some("cordis/stream-closed"));

        let original = AlignedBytes16::from_slice(b"cordis-zero-copy-bytes");
        for codec in [
            WireCodec::Rkyv,
            WireCodec::Cbor,
            WireCodec::Json,
            WireCodec::Postcard,
        ] {
            let encoded = original.encode_wire(codec).unwrap();
            let decoded = AlignedBytes16::decode_wire_aligned(codec, encoded).unwrap();
            assert_eq!(decoded.as_slice(), original.as_slice());
        }
    }

    #[cfg(feature = "host-static")]
    #[tokio::test]
    async fn wire_prefix_normalizes_core_codec_tag_and_listener_flags_include_once() {
        let opts = event::ListenerOptions::default().global().prepend().once();
        let flags = listener_options_flags(opts);
        assert_ne!(flags & cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_GLOBAL, 0);
        assert_ne!(flags & cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_PREPEND, 0);
        assert_ne!(flags & cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_ONCE, 0);

        let core_ctx = cordis_core::Context::new();
        let sdk_ctx = Context::from_core(core_ctx);
        let seen_codecs = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
        let seen_clone = Arc::clone(&seen_codecs);
        sdk_ctx
            .on_wire_prefix_with(
                "review.codec.",
                event::ListenerOptions::default(),
                cordis_plugin_abi::c_abi_v1::CODEC_BIT_JSON
                    | cordis_plugin_abi::c_abi_v1::CODEC_BIT_POSTCARD,
                move |_name, codec, _payload, _tag| {
                    let seen = Arc::clone(&seen_clone);
                    async move {
                        seen.lock().push(codec);
                        Ok(())
                    }
                },
            )
            .unwrap();

        sdk_ctx
            .emit_wire_tagged(
                "review.codec.json",
                false,
                WireCodec::Json,
                AlignedBytes16::from_slice(b"{}"),
                None,
            )
            .await
            .unwrap();
        sdk_ctx
            .emit_wire_tagged(
                "review.codec.postcard",
                false,
                WireCodec::Postcard,
                AlignedBytes16::from_slice(&[1, 2]),
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            *seen_codecs.lock(),
            vec![
                cordis_plugin_abi::c_abi_v1::CODEC_JSON,
                cordis_plugin_abi::c_abi_v1::CODEC_POSTCARD,
            ]
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn fallback_portable_event_codec_selects_rkyv_when_refreshed_mask_is_rkyv_only() {
        use cordis_plugin_abi::c_abi_v1;
        assert_eq!(
            fallback_portable_event_codec(c_abi_v1::CODEC_BIT_RKYV, c_abi_v1::CODEC_POSTCARD),
            c_abi_v1::CODEC_RKYV
        );
        assert_eq!(
            fallback_portable_event_codec(
                c_abi_v1::CODEC_BIT_RKYV | c_abi_v1::CODEC_BIT_POSTCARD,
                c_abi_v1::CODEC_RKYV
            ),
            c_abi_v1::CODEC_POSTCARD
        );
        assert_eq!(
            fallback_serde_event_codec(c_abi_v1::CODEC_BIT_POSTCARD, c_abi_v1::CODEC_JSON),
            c_abi_v1::CODEC_POSTCARD
        );
        assert_eq!(
            fallback_serde_event_codec(
                c_abi_v1::CODEC_BIT_POSTCARD | c_abi_v1::CODEC_BIT_CBOR,
                c_abi_v1::CODEC_POSTCARD
            ),
            c_abi_v1::CODEC_CBOR
        );
    }

}
