#![recursion_limit = "256"]
//! Zero-VM foreign plugin lifecycle, dual-lane codec bridge, stream queues,
//! caller authority, resource limits, and staged temporary file leases.

mod async_slot_mutex {
    use std::cell::UnsafeCell;
    use std::ops::{Deref, DerefMut};
    use std::sync::Arc;
    use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

    /// Single-permit async slot lock built on [`tokio::sync::Semaphore`] +
    /// [`UnsafeCell<T>`] so async critical sections across foreign lifecycle
    /// slots (`ForeignPlugin`, `LazyRuntimeDomain`, Wasm store slots) contain
    /// zero banned `std::sync::Mutex` or `tokio::sync::Mutex` instances.
    pub struct AsyncSlotMutex<T> {
        semaphore: Arc<Semaphore>,
        cell: UnsafeCell<T>,
    }

    // SAFETY: Access to `cell` is serialized by the single permit in `semaphore`.
    unsafe impl<T: Send> Send for AsyncSlotMutex<T> {}
    unsafe impl<T: Send> Sync for AsyncSlotMutex<T> {}

    impl<T> AsyncSlotMutex<T> {
        /// Creates a new unlocked `AsyncSlotMutex` wrapping `value`.
        #[inline]
        pub fn new(value: T) -> Self {
            Self {
                semaphore: Arc::new(Semaphore::new(1)),
                cell: UnsafeCell::new(value),
            }
        }

        /// Acquires the slot lock asynchronously, returning a borrowed RAII guard.
        pub async fn lock(&self) -> AsyncSlotMutexGuard<'_, T> {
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
        pub async fn lock_owned(self: Arc<Self>) -> OwnedAsyncSlotMutexGuard<T> {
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
        pub fn try_lock(&self) -> Option<AsyncSlotMutexGuard<'_, T>> {
            let permit = self.semaphore.try_acquire().ok()?;
            Some(AsyncSlotMutexGuard {
                _permit: permit,
                data: self.cell.get(),
            })
        }
    }

    pub struct AsyncSlotMutexGuard<'a, T> {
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

    pub struct OwnedAsyncSlotMutexGuard<T> {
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

pub use async_slot_mutex::{AsyncSlotMutex, AsyncSlotMutexGuard, OwnedAsyncSlotMutexGuard};

/// Panic-contained async FFI boundary and task draining primitives.
pub mod async_boundary;
pub mod authority;
pub mod dual_lane;
pub mod error_map;
/// Language-neutral `ForeignPlugin`, `ForeignContext`, and generation handle protocol.
pub mod foreign;
/// Typed native bindings over `cordis-core` portable services, events, and capabilities.
pub mod portable_native;
/// Resource quota definitions, circuit breakers, and executor metrics.
pub mod sandbox;
/// RAII temporary file lease for single-copy dynamic artifact staging.
pub mod staged_lease;
pub mod stream;

pub use async_boundary::{
    BoundaryError, BoundaryPhase, GuestCancelFn, GuestPollFn, HostAsyncScope, HostDrivenFuture,
    HostTaskHandle, PanicSafeFuture, catch_boundary_panic, normalize_panic_payload,
};

pub use authority::{
    DescriptorPermissionError, HostCallerGuard, ScopedHostCallerFuture,
    check_domain_authority_capability, check_scoped_authority_capability,
    current_host_caller_authority, default_restricted_authority,
    enter_host_caller_authority, validate_descriptor_permissions_json,
    with_host_caller_authority,
};

pub use dual_lane::{
    BoundCodecService, CodecCacheTarget, CodecId, CodecNegotiationError, CodecRequest,
    CodecResponse, CodecServiceError, CodecSet, ExecutorCleanupError,
    MAX_EVENT_PAYLOAD_BYTES, MAX_HOST_HANDLES_PER_PLUGIN, MAX_PORTABLE_PAYLOAD_BYTES,
    MultiLanePublicationGuard, NativeAbiContract, NativeAbiError, NativeAbiPublication,
    NativeAbiRef, NativeAbiTable, PortableCodecCache, bind_codec_service,
    default_portable_contract, listener_options_from_flags, provide_codec_service,
};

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

pub use sandbox::{
    CallLatencyGuard, CircuitBreaker, CircuitBreakerConfig, CircuitBreakerOpen,
    CircuitBreakerState, CircuitPermit, ExecutorMetrics, ExecutorMetricsSnapshot,
    WasmAllocationMode, WasmResourceLimits,
};

pub use staged_lease::{StagedFileLease, stage_bytes_to_temp_file};

pub use stream::{
    CordisStreamError, CordisStreamHub, CordisStreamLimits, CordisStreamRx, CordisStreamTx,
    CoreStreamAnchor, HostStreamRegistry, RxTransferState, WireFrame,
};

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
pub(crate) mod test_harness;
