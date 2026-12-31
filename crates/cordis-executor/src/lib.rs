#![recursion_limit = "256"]
//! Experimental language-neutral plugin executor seam.
//!
//! The crate is intentionally empty unless at least one executor feature
//! (`foreign-core` / `experimental-foreign` / `embedded-bun-core` /
//! `embedded-bun`) is enabled. Even then, a foreign plugin is only an adapter
//! over the ordinary [`cordis_core::Plugin`] and [`cordis_core::PreparedPlugin`]
//! lifecycle. No executor-owned runtime truth is introduced here.

#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "foreign-core")]
mod async_slot_mutex {
    use std::cell::UnsafeCell;
    use std::ops::{Deref, DerefMut};
    use std::sync::Arc;
    use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

    /// Single-permit async slot lock built on [`tokio::sync::Semaphore`] +
    /// [`UnsafeCell<T>`] so async critical sections across foreign lifecycle
    /// slots (`ForeignPlugin`, `LazyRuntimeDomain`, Wasm store slots) contain
    /// zero banned `std::sync::Mutex` or `tokio::sync::Mutex` instances.
    pub(crate) struct AsyncSlotMutex<T> {
        semaphore: Arc<Semaphore>,
        cell: UnsafeCell<T>,
    }

    // SAFETY: Access to `cell` is serialized by the single permit in `semaphore`.
    unsafe impl<T: Send> Send for AsyncSlotMutex<T> {}
    unsafe impl<T: Send> Sync for AsyncSlotMutex<T> {}

    impl<T> AsyncSlotMutex<T> {
        /// Creates a new unlocked `AsyncSlotMutex` wrapping `value`.
        #[inline]
        pub(crate) fn new(value: T) -> Self {
            Self {
                semaphore: Arc::new(Semaphore::new(1)),
                cell: UnsafeCell::new(value),
            }
        }

        /// Acquires the slot lock asynchronously, returning a borrowed RAII guard.
        pub(crate) async fn lock(&self) -> AsyncSlotMutexGuard<'_, T> {
            let permit = self
                .semaphore
                .acquire()
                .await
                .expect("AsyncSlotMutex semaphore is never closed");
            AsyncSlotMutexGuard {
                _permit: permit,
                data: self.cell.get(),
            }
        }

        /// Acquires an owned RAII guard for `Arc<AsyncSlotMutex<T>>`.
        pub(crate) async fn lock_owned(self: Arc<Self>) -> OwnedAsyncSlotMutexGuard<T> {
            let permit = Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .expect("AsyncSlotMutex semaphore is never closed");
            OwnedAsyncSlotMutexGuard {
                _permit: permit,
                owner: self,
            }
        }

        /// Attempts to acquire the slot lock without waiting.
        #[cfg(any(feature = "wasm-host", test))]
        pub(crate) fn try_lock(&self) -> Option<AsyncSlotMutexGuard<'_, T>> {
            let permit = self.semaphore.try_acquire().ok()?;
            Some(AsyncSlotMutexGuard {
                _permit: permit,
                data: self.cell.get(),
            })
        }

        /// Returns a mutable reference when holding exclusive `&mut self`.
        #[cfg(test)]
        #[inline]
        pub(crate) fn get_mut(&mut self) -> &mut T {
            self.cell.get_mut()
        }

        /// Consumes the lock and returns the inner value.
        #[cfg(test)]
        #[inline]
        pub(crate) fn into_inner(self) -> T {
            self.cell.into_inner()
        }
    }

    pub(crate) struct AsyncSlotMutexGuard<'a, T> {
        _permit: SemaphorePermit<'a>,
        data: *mut T,
    }

    // SAFETY: Guard holds the unique semaphore permit for `'a` and `T: Send`.
    unsafe impl<T: Send> Send for AsyncSlotMutexGuard<'_, T> {}
    unsafe impl<T: Sync> Sync for AsyncSlotMutexGuard<'_, T> {}

    impl<T> Deref for AsyncSlotMutexGuard<'_, T> {
        type Target = T;

        #[inline]
        fn deref(&self) -> &Self::Target {
            // SAFETY: Unique semaphore permit guarantees exclusive access.
            unsafe { &*self.data }
        }
    }

    impl<T> DerefMut for AsyncSlotMutexGuard<'_, T> {
        #[inline]
        fn deref_mut(&mut self) -> &mut Self::Target {
            // SAFETY: Unique semaphore permit guarantees exclusive mutable access.
            unsafe { &mut *self.data }
        }
    }

    pub(crate) struct OwnedAsyncSlotMutexGuard<T> {
        _permit: OwnedSemaphorePermit,
        owner: Arc<AsyncSlotMutex<T>>,
    }

    // SAFETY: Guard holds the unique owned semaphore permit and `T: Send`.
    unsafe impl<T: Send> Send for OwnedAsyncSlotMutexGuard<T> {}
    unsafe impl<T: Sync> Sync for OwnedAsyncSlotMutexGuard<T> {}

    impl<T> Deref for OwnedAsyncSlotMutexGuard<T> {
        type Target = T;

        #[inline]
        fn deref(&self) -> &Self::Target {
            // SAFETY: Unique owned semaphore permit guarantees exclusive access.
            unsafe { &*self.owner.cell.get() }
        }
    }

    impl<T> DerefMut for OwnedAsyncSlotMutexGuard<T> {
        #[inline]
        fn deref_mut(&mut self) -> &mut Self::Target {
            // SAFETY: Unique owned semaphore permit guarantees exclusive mutable access.
            unsafe { &mut *self.owner.cell.get() }
        }
    }
}

#[cfg(feature = "foreign-core")]
pub(crate) use async_slot_mutex::AsyncSlotMutex;

#[cfg(feature = "foreign-core")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod async_boundary;

#[cfg(feature = "foreign-core")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod dual_lane;

#[cfg(feature = "foreign-core")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
pub mod error_map;

#[cfg(feature = "foreign-core")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod foreign;

#[cfg(feature = "foreign-core")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod portable_native;

#[cfg(all(feature = "foreign-core", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod sandbox;

#[cfg(feature = "foreign-core")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod stream;

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod c_abi_executor;

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod library_staging;

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
pub mod runtime_store;

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod stabby_executor;

#[cfg(all(feature = "wasm-host", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod wasm_executor;

#[cfg(all(feature = "wasm-host", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
pub mod wasi_permissions;

#[cfg(feature = "foreign-core")]
pub use async_boundary::{
    BoundaryError, BoundaryPhase, GuestCancelFn, GuestPollFn, HostAsyncScope, HostDrivenFuture,
    HostTaskHandle, PanicSafeFuture, catch_boundary_panic, normalize_panic_payload,
};

#[cfg(feature = "foreign-core")]
pub use dual_lane::{
    BoundCodecService, CodecCacheTarget, CodecId, CodecNegotiationError, CodecRequest,
    CodecResponse, CodecServiceError, CodecSet, ExecutorCleanupError, NativeAbiContract,
    NativeAbiError, NativeAbiPublication, NativeAbiRef, NativeAbiTable, PortableCodecCache,
    bind_codec_service, provide_codec_service,
};

#[cfg(feature = "foreign-core")]
pub use foreign::{
    DomainLease, ExecutorFuture, ForeignChildSpawnError, ForeignChildSpawnOutcome, ForeignContext,
    ForeignEventRegistrationError, ForeignFiberProjection, ForeignGenerationHandle,
    ForeignHandleError, ForeignInstance, ForeignMixinError, ForeignMixinProjection,
    ForeignMixinRegistration, ForeignPlugin, ForeignPluginError,
    ForeignPortableEventRegistrationAttempt, ForeignPortableWaterfallProgress,
    ForeignPortableWaterfallSuspension, ForeignPortableWaterfallTail, ForeignWireDispatchError,
    LazyRuntimeDomain, PluginExecutor, PortableEventDispatchError,
    PortableWaterfallSuspensionError, PreparedForeignDefinition, RootServiceInitError,
    RuntimeDomain,
};

#[cfg(feature = "foreign-core")]
pub use portable_native::{
    NativePortableAdmittedCall, NativePortableCallError, NativePortableCallService,
    NativePortableCapability, NativePortableCapabilityCleanup, NativePortableCapabilityContextExt,
    NativePortableCapabilityEnvelope, NativePortableCapabilityEnvelopeAttachFailure,
    NativePortableCapabilityEnvelopeTakeFailure, NativePortableCapabilityError,
    NativePortableCapabilityIntoEnvelopeFailure, NativePortableCapabilityOwned,
    NativePortableCapabilityRef, NativePortableCapabilityTransfer,
    NativePortableCapabilityTransferFailure, NativePortableCodecError, NativePortableContextExt,
    NativePortableEnvelopeCallFailure, NativePortableEvent, NativePortableEventContextExt,
    NativePortableEventError, NativePortableNext, NativePortableService, NativePortableServiceRef,
    NativePortableStartedOperation, NativePortableStreamReceiver, NativePortableStreamSender,
    NativePortableTerminalReceipt,
};

#[cfg(feature = "foreign-core")]
pub use stream::{
    CordisStreamError, CordisStreamHub, CordisStreamLimits, CordisStreamRx, CordisStreamTx,
};

/// Experimental same-process Bun actor.
#[cfg(all(
    any(feature = "embedded-bun", feature = "embedded-bun-core"),
    target_os = "linux"
))]
pub mod embedded_bun;

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
pub use c_abi_executor::{
    CAbiDefinition, CAbiExecutor, CAbiInstance, CAbiLibrarySource, CAbiLoadError, CAbiPathSource,
    CordisAllocFn, CordisFreeFn, CordisHostCallFn, CordisHostContext, CordisPluginEntryFn,
    CordisServiceDispatchFn, LoadedCAbiLibrary, PreparedCAbiDefinition,
};

#[cfg(all(feature = "foreign-core", not(target_arch = "wasm32")))]
pub use sandbox::{
    CircuitBreaker, CircuitBreakerConfig, CircuitBreakerOpen, CircuitBreakerState, CircuitPermit,
    ExecutorMetrics, ExecutorMetricsSnapshot, WasmAllocationMode, WasmResourceLimits,
};

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
pub use library_staging::{
    NativeUnloadPolicy, StagePolicy, StagedFileLease, stage_dynamic_library_bytes_lease,
    stage_dynamic_library_lease,
};

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
pub use runtime_store::{
    AbiHashInputs, GcReport, PreloadedRuntime, RuntimeArchive, RuntimeCacheKey, RuntimeDeps,
    RuntimeFetcher, RuntimeStore, RuntimeStoreError, SdkMetaCrateEntry, SdkMetaManifest,
};

#[cfg(all(feature = "native-dlopen", not(target_arch = "wasm32")))]
pub use stabby_executor::{
    HostOwnedAbiBytes, StabbyBridgeHandle, StabbyDefinition, StabbyExecutor, StabbyInstance,
    StabbyLoadError, StabbyLoadOptions, install_native_bridge,
};

#[cfg(all(feature = "wasm-host", not(target_arch = "wasm32")))]
pub use cordis_bundle::WasmBundleExtension;
#[cfg(all(feature = "wasm-host", not(target_arch = "wasm32")))]
pub use wasm_executor::{
    CORDIS_WIT_PACKAGE, WasmArtifactKind, WasmComponentDefinition, WasmComponentInstance,
    WasmLoadError, WasmtimeExecutor, detect_wasm_artifact_kind,
};

#[cfg(all(feature = "wasm-host", not(target_arch = "wasm32")))]
pub use wasi_permissions::{
    PermissionedWasmStoreState, build_confined_wasi_ctx, check_wasi_socket_addr,
    check_wasm_outbound_connect, link_permissioned_host_imports,
};

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
pub(crate) mod test_harness;

#[cfg(all(test, feature = "foreign-core"))]
mod tests {
    use super::AsyncSlotMutex;
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context as TaskContext, Poll, Waker};
    use std::sync::Arc;

    #[test]
    fn miri_async_slot_mutex_exclusivity_and_async_waiter_handoff() {
        let mut slot = AsyncSlotMutex::new(10u64);
        *slot.get_mut() = 20;

        let slot = Arc::new(slot);
        let mut guard1 = slot.try_lock().expect("initial try_lock succeeds");
        assert!(slot.try_lock().is_none(), "second try_lock must contend");
        *guard1 += 5;

        let mut waiter = Box::pin(Arc::clone(&slot).lock_owned());
        let mut cx = TaskContext::from_waker(Waker::noop());
        assert!(matches!(Pin::new(&mut waiter).poll(&mut cx), Poll::Pending));

        drop(guard1);
        let mut owned_guard = match Pin::new(&mut waiter).poll(&mut cx) {
            Poll::Ready(g) => g,
            Poll::Pending => panic!("waiter must resolve once permit is released"),
        };
        assert_eq!(*owned_guard, 25);
        *owned_guard = 42;
        drop(owned_guard);

        let unwrapped = match Arc::try_unwrap(slot) {
            Ok(m) => m.into_inner(),
            Err(_) => panic!("unique Arc expected after guard drop"),
        };
        assert_eq!(unwrapped, 42);
    }
}
