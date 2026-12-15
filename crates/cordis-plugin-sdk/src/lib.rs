//! Cordis Plugin SDK (`cordis-plugin-sdk`).
//!
//! Provides a unified, target-clean plugin authoring experience across:
//! - Static in-process Rust plugins (`host-static` feature on non-`wasm32`)
//! - Native dynamic `cdylib` plugins (`stabby` v3 ABI on non-`wasm32`)
//! - Wasm Component plugins (`cordis:plugin@0.3.0` on `wasm32`, zero `tokio` /
//!   `cordis-core` / `parking_lot`)

#![deny(unsafe_op_in_unsafe_fn)]

use core::future::Future;
use core::pin::Pin;

pub mod config;
pub mod context;
pub mod entry;
pub mod error;
pub mod event;
pub mod ffi_transfer;
pub mod permissions;
pub mod portable_codec;
pub mod stream;
pub mod wasm_host;

/// Heap-allocated `Send` future type alias used across SDK traits and macros.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Top-level re-exports
// ---------------------------------------------------------------------------

pub use config::{JsonSchemaType, PluginConfig};
pub use context::{
    Context, CordisService, ScopeHandle, ServicePublicationHandle, ServiceRealmHandle, TaskHandle,
};
pub use entry::{CordisPluginEntry, WasmGuestPlugin};
pub use error::{ConfigError, EventError, PluginError, PluginResult, ServiceError};
pub use event::{Event, ListenerOptions, QueryOutcome, Routing, select_event_codec};
pub use ffi_transfer::{AbiSlice, AbiStreamRxHandle, CordisFfiTransfer, ServiceReturn};
pub use permissions::{
    CallerContext, ContainerDirKind, ContainerDirs, PermissionDefinition, PermissionEntitlements,
    PermissionId, PermissionLevel, PermissionRequirement, ScopedTlsFuture,
    current_caller_has_permission, current_caller_plugin_id, current_container_dirs,
    ensure_caller_has_permission, validate_custom_permission_id, validate_plugin_id,
    validate_relative_locales_path, with_caller_context, with_container_dirs,
};
pub use portable_codec::{
    PortableDispatch, PortableTransport, PortableTransportExt, WireResult, decode_portable,
    encode_portable,
};
pub use stream::{CordisStreamRx, CordisStreamTx, DisarmEffectOnDrop};
pub use wasm_host::{
    WasmCloseReason, WasmContextResource, WasmEventRole, WasmExecutor, WasmHostOps,
    WasmListenerFlags, WasmLogLevel, WasmPluginDescriptor, WasmPluginRuntime,
    WasmRegistrationOps, WasmRegistrationResource, WasmScopeOps, WasmScopeResource,
    WasmServiceRealmOps, WasmServiceRealmResource, WasmStreamRxOps, WasmStreamRxResource,
    WasmStreamTxOps, WasmStreamTxResource,
};

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub use event::{
    Listener, Next, around, mapper, mapper_sync, observer, observer_sync, responder, responder_sync,
};

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub use stream::NativeBoundedQueue;

pub use cordis_plugin_abi::bytes::{ABI_BYTES_ALIGN, AbiBytes, AbiStr, ArchivedView};
pub use cordis_plugin_abi::v1::{
    AbiError, AbiOutcome, AbiStatusCode, BoundaryLimits, CodecMask, ContractFingerprint, WireCodec,
};

pub use cordis_plugin_macros::{
    PluginConfig, cordis_data, cordis_plugin, cordis_require_permission, cordis_service,
};

// ---------------------------------------------------------------------------
// Private macro support (`if_host_static!` & re-exports)
// ---------------------------------------------------------------------------

/// Internal helper macro gating `host-static` code cleanly from proc-macros
/// without leaking feature names into user crates.
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
#[doc(hidden)]
#[macro_export]
macro_rules! __cordis_if_host_static {
    ($($tt:tt)*) => {
        $($tt)*
    };
}

/// No-op expansion of `__cordis_if_host_static!` when `host-static` is disabled
/// or targeting `wasm32`.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[doc(hidden)]
#[macro_export]
macro_rules! __cordis_if_host_static {
    ($($tt:tt)*) => {};
}

#[doc(hidden)]
pub mod __private {
    pub use crate::__cordis_if_host_static as if_host_static;
    pub use cordis_plugin_abi;
    pub use rkyv;
    pub use serde;
    pub use serde_json;
}

/// Convenient prelude for plugin authors.
pub mod prelude {
    pub use crate::{
        AbiBytes, AbiSlice, AbiStr, ArchivedView, BoxFuture, CodecMask, ConfigError, Context,
        ContractFingerprint, CordisFfiTransfer, CordisPluginEntry, CordisService, CordisStreamRx,
        CordisStreamTx, Event, EventError, JsonSchemaType, ListenerOptions, PluginConfig,
        PluginError, PluginResult, QueryOutcome, Routing, ScopeHandle, ServiceError,
        ServicePublicationHandle, ServiceRealmHandle, ServiceReturn, TaskHandle, WireCodec,
        cordis_data, cordis_plugin, cordis_require_permission, cordis_service, export_plugin,
    };

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub use crate::{
        Listener, Next, around, mapper, mapper_sync, observer, observer_sync, responder,
        responder_sync,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context as TaskContext, Poll};

    struct NeverReady;
    impl Future for NeverReady {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }

    #[test]
    fn wasm_executor_detects_pending_deadlock() {
        let exec = WasmExecutor::new();
        let err = exec.block_on(NeverReady).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/wasm-pending-deadlock"));
    }

    #[test]
    fn wasm_executor_drives_ready_and_spawned_tasks() {
        let exec = WasmExecutor::new();
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag2 = std::sync::Arc::clone(&flag);
        exec.spawn(Box::pin(async move {
            flag2.store(true, std::sync::atomic::Ordering::SeqCst);
        }));

        struct YieldOnce(bool);
        impl Future for YieldOnce {
            type Output = u32;
            fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                if !self.0 {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(42)
                }
            }
        }

        let res = exec.block_on(YieldOnce(false)).expect("should complete");
        assert_eq!(res, 42);
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn select_event_codec_fails_closed_on_empty_intersection() {
        let local = CodecMask::from_codec(WireCodec::Rkyv);
        let remote = CodecMask::from_codec(WireCodec::Json);
        assert_eq!(select_event_codec(local, remote), None);

        let shared = CodecMask::from_codec(WireCodec::Cbor)
            .union(CodecMask::from_codec(WireCodec::Json));
        assert_eq!(
            select_event_codec(shared, CodecMask::ALL),
            Some(WireCodec::Cbor)
        );
    }

    #[test]
    fn bounded_cbor_and_postcard_reject_oversized_payloads() {
        let oversized = AbiBytes::from_vec(vec![0u8; BoundaryLimits::DEFAULT.max_payload_bytes + 1]);
        let err = decode_portable::<Vec<u8>>(WireCodec::Cbor, &oversized).unwrap_err();
        assert_eq!(err.status_code(), AbiStatusCode::QuotaExceeded);

        let err2 = decode_portable::<Vec<u8>>(WireCodec::Postcard, &oversized).unwrap_err();
        assert_eq!(err2.status_code(), AbiStatusCode::QuotaExceeded);
    }

    #[test]
    fn disarm_effect_on_drop_disarms_flag() {
        let (guard, armed) = DisarmEffectOnDrop::new();
        assert!(armed.load(std::sync::atomic::Ordering::Acquire));
        drop(guard);
        assert!(!armed.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn abi_slice_roundtrip() {
        let data = [10u32, 20, 30];
        let slice = AbiSlice::from_slice(&data);
        assert_eq!(slice.len(), 3);
        assert!(!slice.is_empty());
        assert_eq!(slice.as_slice().unwrap(), &[10, 20, 30]);
    }

    #[test]
    fn service_return_error_mapping() {
        let ok_res: PluginResult<u32> = ServiceReturn::from_ok(7);
        assert_eq!(ok_res.unwrap(), 7);

        let err_res: PluginResult<u32> =
            ServiceReturn::from_err(PluginError::new("boom"));
        assert!(err_res.is_err());

        let svc_err: Result<u32, ServiceError> =
            ServiceReturn::from_err(PluginError::new("svc fail"));
        assert!(svc_err.unwrap_err().to_string().contains("svc fail"));
    }
}

/// Internal mutex abstraction: uses `parking_lot::Mutex` when compiled with
/// `host-static` on non-wasm32 targets, and falls back to `std::sync::Mutex`
/// (with poison recovery) in minimal `--no-default-features` / `wasm32` builds
/// where `parking_lot` is intentionally excluded from the dependency graph.
pub(crate) mod sync_lock {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) use parking_lot::Mutex as FastMutex;

    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    #[derive(Debug, Default)]
    pub(crate) struct FastMutex<T> {
        #[allow(clippy::disallowed_types)]
        inner: std::sync::Mutex<T>,
    }

    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    impl<T> FastMutex<T> {
        #[inline]
        pub(crate) const fn new(value: T) -> Self {
            #[allow(clippy::disallowed_types)]
            Self {
                inner: std::sync::Mutex::new(value),
            }
        }

        #[inline]
        #[allow(clippy::disallowed_types)]
        pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.inner.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}
