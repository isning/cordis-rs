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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wasm_executor_cross_thread_waker_wake() {
        let exec = WasmExecutor::new();
        let spawned_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawned_done_clone = std::sync::Arc::clone(&spawned_done);

        struct CrossThreadWake(bool);
        impl Future for CrossThreadWake {
            type Output = u32;
            fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                if !self.0 {
                    self.0 = true;
                    let waker = cx.waker().clone();
                    // Wake from a separate OS thread to verify Send+Sync soundness.
                    std::thread::spawn(move || waker.wake())
                        .join()
                        .expect("waker thread panicked");
                    Poll::Pending
                } else {
                    Poll::Ready(99)
                }
            }
        }

        exec.spawn(Box::pin(async move {
            let v = CrossThreadWake(false).await;
            assert_eq!(v, 99);
            spawned_done_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        }));

        struct WaitSpawned {
            done: std::sync::Arc<std::sync::atomic::AtomicBool>,
            root_step: CrossThreadWake,
        }
        impl Future for WaitSpawned {
            type Output = u32;
            fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                if !self.done.load(std::sync::atomic::Ordering::SeqCst) {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Pin::new(&mut self.root_step).poll(cx)
            }
        }

        let out = exec
            .block_on(WaitSpawned {
                done: std::sync::Arc::clone(&spawned_done),
                root_step: CrossThreadWake(false),
            })
            .expect("should complete");
        assert_eq!(out, 99);
        assert!(spawned_done.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stabby_apply_trampoline_catches_prepare_panic() {
        struct PanickingPreparePlugin;
        impl CordisPluginEntry for PanickingPreparePlugin {
            const NAME: &'static str = "test.panicking.prepare";
            const VERSION: &'static str = "0.1.0";
            type Config = ();

            fn prepare(_config: Self::Config) -> Result<Self::Config, ConfigError> {
                panic!("boom inside prepare");
            }

            fn apply(
                _ctx: Context,
                _prepared: Self::Config,
            ) -> BoxFuture<'static, PluginResult<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let entry = match crate::entry::make_stabby_entry::<PanickingPreparePlugin>(
            cordis_plugin_abi::stabby_v1::ABI_VERSION,
        ) {
            cordis_plugin_abi::v1::AbiOutcome::Ok(e) => e,
            _ => panic!("expected Ok entry"),
        };
        let fut = (entry.apply)(
            cordis_plugin_abi::stabby_v1::AbiHostContext {
                host_data: core::ptr::null_mut(),
                vtable: core::ptr::null(),
            },
            AbiBytes::from_slice(b"null"),
        );
        let exec = WasmExecutor::new();
        let outcome = exec.block_on(fut).expect("future should resolve");
        match outcome {
            cordis_plugin_abi::v1::AbiOutcome::Panicked(msg) => {
                assert!(msg.as_str().contains("boom inside prepare"));
            }
            other => panic!("expected AbiOutcome::Panicked, got {other:?}"),
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    #[test]
    fn cordis_stream_rx_drop_wakes_blocked_sender() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let queue = NativeBoundedQueue::<u32>::new(
                core::num::NonZeroU32::new(1).unwrap(),
            );
            let tx = CordisStreamTx::from_native(std::sync::Arc::clone(&queue), None);
            let rx = CordisStreamRx::from_native(queue);

            // Fill the single credit slot so the next send blocks waiting for credit/close.
            tx.send(1).await.expect("first send fits in credit");

            let send_task = tokio::spawn(async move { tx.send(2).await });
            tokio::task::yield_now().await;

            // Dropping `rx` must close the queue and wake the blocked sender.
            drop(rx);

            let res = tokio::time::timeout(std::time::Duration::from_secs(2), send_task)
                .await
                .expect("sender did not wake when CordisStreamRx was dropped")
                .expect("sender task panicked");
            assert!(res.is_err(), "blocked send should fail once rx is dropped");
        });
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
