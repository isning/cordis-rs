//! # cordis-core
//!
//! The consumer-agnostic runtime foundation ported from upstream cordis
//! (TypeScript): typed event dispatch, effects, fibers and settlement,
//! scopes/isolate derivation, and the service/notification machinery that
//! drives them — over locked storage with snapshot-only reads (ADR 0010).
//!
//! ## Module map
//!
//! | upstream | cordis-core | notes |
//! |---|---|---|
//! | `events.ts` | [`event`] | named typed contracts, semantic listener roles, explicit `Routing` |
//! | `utils.ts` (disposables) | [`effect`] | LIFO cleanup lists, sync + async registration |
//! | `context.ts` | [`Context`] | cheap-clone Runtime view over orthogonal axes |
//! | Plugin preparation | [`plugin`] | typed preparation, sealing, and normalized dependency declarations |
//! | `fiber.ts` | [`FiberHandle`] and lifecycle types | private settle protocol, semantic public facade |
//! | `registry.ts` | private Registry implementation | Runtime residency machinery |
//! | `logger.ts` | [`logger`] | named channels, [`logger::Exporter`] fan-out, level routing |
//! | `reflect.ts` + `service.ts` | [`service`] | exact Service-slot publication, lookup, and dependency visibility |
//!
//! The dependency contract is fixed from day one (ADR 0002): no serde,
//! no serde_json, no tokio `time` — timer discipline lives in
//! cordis-timer, loader config in cordis-loader.
//!
//! [`Context::run`]: crate::Context::run

mod codec;
mod context;
pub mod effect;
#[cfg(feature = "experimental-foreign")]
pub mod effect_group;
mod events;
mod fiber;
pub mod logger;
#[cfg(feature = "internal-api")]
mod mixin;
pub mod observation;
pub mod plugin;
mod registry;
mod runtime;
pub mod service;
#[cfg(feature = "experimental-foreign")]
pub mod sync_dispatch;

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
mod capability;
mod contained;
mod deadline;
mod deps;
mod framework_task;
mod gated;
#[cfg(feature = "internal-api")]
mod harness;
mod update;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/support/harness.rs"]
mod raw_test_harness;

#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn ensure_core_test_singletons_warmed() {
    static WARMED: std::sync::Once = std::sync::Once::new();
    if WARMED.is_completed() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = raw_test_harness::FdLeakGuard::capture("core_singleton_warmup");
        WARMED.call_once(|| {
            let _ = crate::runtime::RuntimeBinding::shared_unattached().completion_handle();
        });
        std::panic::panic_any(());
    }));
}

#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn run_serialized_core_test(test_name: &'static str, run: impl FnOnce()) {
    test_harness::with_serialized_fd_guard(test_name, || {}, run);
}

#[cfg(test)]
pub(crate) fn test_barrier_wait(barrier: &std::sync::Barrier) {
    #[cfg(not(target_family = "wasm"))]
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(|| {
            barrier.wait();
        });
        return;
    }
    barrier.wait();
}

#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) mod test_harness {
    pub(crate) use crate::raw_test_harness::{
        CountingAlloc, DEFAULT_WATCHDOG_TIMEOUT_MS, SplitMix64, cordis_test,
        resolve_watchdog_timeout, run_watched_pass,
    };

    pub(crate) fn with_serialized_fd_guard<F>(
        test_name: &'static str,
        warmup: impl FnOnce(),
        run: F,
    ) where
        F: FnOnce(),
    {
        crate::ensure_core_test_singletons_warmed();
        crate::raw_test_harness::with_serialized_fd_guard(test_name, warmup, run);
    }
}

#[cfg(test)]
mod vocabulary_inventory;

/// Published-sibling implementation seams for semantic leaf crates.
///
/// This module exists only when the non-default `internal-api` Cargo feature is
/// enabled. Cargo feature unification can make it reachable to a downstream
/// crate that also depends on a Cordis sibling which enables that feature.
/// Reachability does not make it supported downstream API, and the application
/// facade deliberately does not re-export it. Compatibility for already-published
/// Cordis siblings is governed by `docs/compatibility-policy.md`.
#[cfg(feature = "internal-api")]
#[doc(hidden)]
pub mod __internal {

    pub use crate::fiber::{DependencyDiagnosis, TerminalCleanupFailure};

    /// Dispose the complete current non-root Fiber graph of `context`'s Runtime.
    pub async fn dispose_fiber_graph(
        context: &crate::Context,
    ) -> Result<(), crate::lifecycle::LifecycleRecursion> {
        context
            .dispose_fiber_graph_with_outcomes()
            .await
            .map(|_| ())
    }

    /// Dispose the current graph and collect failures across a preparatory drain.
    pub async fn dispose_fiber_graph_with_outcomes_after(
        context: &crate::Context,
        prepare: impl std::future::Future<Output = ()>,
    ) -> Result<
        Vec<(crate::FiberId, Vec<TerminalCleanupFailure>)>,
        crate::lifecycle::LifecycleRecursion,
    > {
        context
            .dispose_fiber_graph_with_outcomes_after(prepare)
            .await
    }

    /// Project exact dependency diagnostics for an executor adapter.
    pub fn pending_dependency_diagnostics(handle: &crate::FiberHandle) -> Vec<DependencyDiagnosis> {
        handle.pending_dependency_diagnostics()
    }

    /// Read the terminal Effect journal after disposal.
    pub fn terminal_cleanup_failures(handle: &crate::FiberHandle) -> Vec<TerminalCleanupFailure> {
        handle.terminal_cleanup_failures()
    }

    pub use crate::service::realm_projection::WeakServiceRealm;

    /// Create a cleanup that can join a resident child without retaining a
    /// disposed child's spawn Context in its parent's Effect journal.
    pub fn foreign_child_cleanup(
        child: &crate::FiberHandle,
    ) -> impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + 'static
    {
        let child = std::sync::Arc::downgrade(&child.fiber);
        move || {
            Box::pin(async move {
                if let Some(fiber) = child.upgrade() {
                    let _ = crate::FiberHandle { fiber }.dispose().await;
                }
            })
        }
    }

    /// Borrow the lifetime of an exact Service realm without extending it.
    pub fn downgrade_service_realm(realm: &crate::ServiceRealm) -> WeakServiceRealm {
        realm.downgrade()
    }

    pub use crate::fiber::admit_prepared_retaining_initial_failure;

    /// Observe the lifecycle publication sequence of one Fiber for graph settlement.
    #[doc(hidden)]
    pub fn state_publication_sequence(handle: &crate::FiberHandle) -> u64 {
        handle.state_publication_sequence()
    }

    /// Count committed explicit restarts on one exact Fiber.
    #[doc(hidden)]
    pub fn explicit_restart_count(handle: &crate::FiberHandle) -> u64 {
        handle
            .fiber
            .explicit_restart_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(feature = "experimental-foreign")]
    pub use crate::capability::{
        PortableAdmittedCall, PortableCallEnvelope, PortableCallRecovery,
        PortableCapabilityBorrowClaim, PortableCapabilityCleanup, PortableCapabilityEndpoint,
        PortableCapabilityEnvelope, PortableCapabilityEnvelopeAttachFailure,
        PortableCapabilityEnvelopeTakeFailure, PortableCapabilityError, PortableCapabilityFuture,
        PortableCapabilityIntoEnvelopeFailure, PortableCapabilityOccurrenceId,
        PortableCapabilityOwned, PortableCapabilityRef, PortableCapabilitySnapshot,
        PortableCapabilityTransfer, PortableCapabilityTransferFailure, PortableStartedOperation,
        PortableStreamReceiver, PortableStreamReceiverTransfer, PortableStreamSender,
        PortableStreamSenderTransfer, PortableTerminalClaim, PortableTerminalOutcome,
        PortableTerminalReceipt,
    };
    #[cfg(feature = "experimental-foreign")]
    pub use crate::context::PortableEventRegistrationAttempt;
    pub use crate::context::{
        ForeignContextCapability, ForeignFiberProjection, GenerationContext, RootServiceInitError,
        StaleForeignGeneration,
    };
    pub use crate::effect::CoalescedCallerDriven;
    pub use crate::runtime::{
        fetch_checked_add_one_i32, fetch_checked_add_one_u32, fetch_checked_add_one_u64,
        fetch_checked_add_one_usize, fetch_increment_below_usize, fetch_saturating_add_u64,
    };

    /// Resolve the non-ephemeral Tokio execution handle bound to `ctx`.
    pub fn execution_handle(ctx: &crate::Context) -> tokio::runtime::Handle {
        ctx.root.runtime.execution_handle()
    }

    /// Resolve the shared unattached non-ephemeral Tokio execution handle.
    pub fn shared_execution_handle() -> tokio::runtime::Handle {
        crate::runtime::RuntimeBinding::shared_unattached().execution_handle()
    }

    /// Start executor-owned cleanup on the framework completion runtime.
    #[cfg(feature = "experimental-foreign")]
    pub fn detach_executor_cleanup(work: impl std::future::Future<Output = ()> + Send + 'static) {
        crate::runtime::RuntimeBinding::shared_unattached().detach_cleanup(work);
    }

    /// Extract a UTF-8-bounded (`<= 4096` byte) diagnostic from a caught panic
    /// payload and destroy the payload under an isolated unwind boundary.
    pub fn consume_panic_payload(payload: Box<dyn std::any::Any + Send>) -> String {
        crate::contained::consume_panic_payload(payload, "non-string panic payload")
    }
    pub use crate::fiber::{RetainedSpawnOutcome, spawn_prepared_retaining_initial_failure};
    use crate::logger::Logger;
    pub use crate::mixin::{ForeignMixinError, ForeignMixinProjection, ForeignMixinRegistration};
    pub use crate::plugin::ForeignRegistryIdentity;
    #[cfg(feature = "experimental-foreign")]
    pub use crate::service::PortableCallReservation;
    #[cfg(feature = "experimental-foreign")]
    pub use crate::service::{
        PortableExecutionDomain, PortableFrameFuture, PortableFrameResult, PortableWireFrame,
        portable_endpoint,
    };
    use crate::{Context, FiberHandle, FiberId, FiberState, Plugin, PreparedChange};
    /// Allocate one opaque Registry grouping identity for a foreign callback.
    pub fn fresh_foreign_registry_identity() -> ForeignRegistryIdentity {
        crate::plugin::fresh_foreign_registry_identity()
    }

    /// Read one foreign Registry allocation in its authoritative insertion order.
    pub fn foreign_registry_fiber_ids<P: Plugin>(
        ctx: &Context,
        identity: ForeignRegistryIdentity,
    ) -> Vec<FiberId> {
        ctx.root
            .registry
            .snapshot_group(crate::registry::PluginKey::Foreign(
                std::any::TypeId::of::<P>(),
                identity,
            ))
            .into_iter()
            .map(|fiber| fiber.id().clone())
            .collect()
    }

    /// Resolve one foreign callback identity through this Runtime's alias graph.
    pub fn resolve_foreign_registry_identity(
        ctx: &Context,
        identity: ForeignRegistryIdentity,
    ) -> ForeignRegistryIdentity {
        ctx.root.registry.resolve_foreign_identity(identity)
    }

    /// Replace one Runtime-local foreign callback alias and return the exact
    /// source allocation that must be migrated.
    pub fn replace_foreign_registry_alias(
        ctx: &Context,
        source: ForeignRegistryIdentity,
        target: ForeignRegistryIdentity,
    ) -> ForeignRegistryIdentity {
        ctx.root.registry.replace_foreign_identity(source, target)
    }

    /// Report whether this Runtime's alias graph still retains an identity.
    pub fn foreign_registry_identity_referenced(
        ctx: &Context,
        identity: ForeignRegistryIdentity,
    ) -> bool {
        ctx.root.registry.foreign_identity_referenced(identity)
    }

    /// Atomically move one foreign Fiber into another callback allocation and
    /// replace its current generation through core's lifecycle owner.
    pub async fn replace_foreign_registry_identity(
        handle: &FiberHandle,
        change: PreparedChange,
        identity: ForeignRegistryIdentity,
    ) -> Result<FiberState, crate::lifecycle::UpdateError> {
        handle
            .replace_foreign_registry_identity(change, identity, None)
            .await
    }

    /// Add one exact executor-local dependency to a native injection specification.
    pub fn require_executor_local(
        spec: crate::InjectSpec,
        name: crate::service::ServiceName,
        contract: crate::service::ExecutorLocalContract,
    ) -> crate::InjectSpec {
        spec.require_executor_local(name, contract)
    }

    /// Replace a foreign allocation together with its executor-local requirements.
    pub async fn replace_foreign_registry_with_requirements(
        handle: &FiberHandle,
        change: PreparedChange,
        identity: ForeignRegistryIdentity,
        requirements: Vec<(
            crate::service::ServiceName,
            crate::service::ExecutorLocalContract,
        )>,
    ) -> Result<FiberState, crate::lifecycle::UpdateError> {
        let inject = requirements
            .into_iter()
            .fold(crate::InjectSpec::none(), |spec, (name, contract)| {
                spec.require_executor_local(name, contract)
            });
        handle
            .replace_foreign_registry_identity(change, identity, Some(inject))
            .await
    }

    /// Commit one deferred terminal claim without waiting on the Fiber whose
    /// current foreign callback may be making this request.
    pub fn request_foreign_dispose(handle: &FiberHandle) -> bool {
        handle.request_foreign_dispose()
    }

    /// Observe the real Fiber's synchronous terminal claim. This is a query,
    /// never a second disposal authority.
    pub fn foreign_dispose_claimed(handle: &FiberHandle) -> bool {
        handle.foreign_dispose_claimed()
    }

    /// Report completion of the exact terminal cleanup and Registry barrier.
    pub fn foreign_dispose_complete(handle: &FiberHandle) -> bool {
        handle.foreign_dispose_complete()
    }

    pub async fn wait_foreign_dispose_claimed(handle: &FiberHandle) {
        handle.wait_foreign_dispose_claimed().await;
    }

    pub async fn wait_foreign_generation_closing(capability: &ForeignContextCapability) {
        capability.wait_generation_closing().await;
    }

    /// Await the full cleanup, Disposed publication, and Registry unlink for a
    /// previously committed foreign terminal claim.
    pub async fn wait_foreign_dispose(handle: &FiberHandle) {
        handle.wait_foreign_dispose().await;
    }

    /// Recover a lifecycle handle at the native executor adapter boundary.
    /// Adapters expose only narrower guest operations backed by this handle.
    pub fn foreign_context_fiber_handle(ctx: &Context) -> FiberHandle {
        FiberHandle::new(ctx.fiber.clone())
    }

    /// Capture one opaque foreign Context capability for the exact generation
    /// selected by `ctx`.
    pub fn capture_foreign_context(
        ctx: &Context,
    ) -> Result<ForeignContextCapability, StaleForeignGeneration> {
        ForeignContextCapability::capture(ctx)
    }

    /// Detach runtime-agnostic framework work from caller polling. From a
    /// multi-thread runtime, progress stays on that executor and shutdown
    /// transfers pending work to Cordis's shared completion runtime; from a
    /// `current_thread` runtime or off-runtime it starts on the completion runtime.
    pub fn detach_completion(work: impl std::future::Future<Output = ()> + Send + 'static) {
        crate::runtime::RuntimeBinding::shared_unattached().detach(work);
    }

    /// Drive committed sibling work independently of caller polling while
    /// relaying an owner panic to the caller that still awaits it.
    pub async fn caller_driven_completion<T: Send + 'static>(
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> T {
        let output = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let published = output.clone();
        crate::effect::CallerDriven::new(
            crate::runtime::RuntimeBinding::shared_unattached(),
            None,
            async move {
                *published.lock() = Some(work.await);
            },
        )
        .await;
        output
            .lock()
            .take()
            .expect("caller-driven work returned without publishing output")
    }

    /// Finish one Loader rollback member, containing its potentially-last
    /// Plugin input destructor after the terminal barrier. A panicking Drop
    /// cannot prevent the Loader from attempting its remaining members.
    pub async fn rollback_fiber(handle: FiberHandle, runtime_logger: &Logger) {
        let logger = runtime_logger.for_fiber(handle.name());
        let _ = handle.dispose().await;
        crate::contained::contain("Loader rollback member destruction", Some(&logger), || {
            drop(handle)
        });
    }
}

/// Fiber identity, lifecycle control, and creation outcomes.
pub mod lifecycle {
    pub use crate::fiber::{
        EraSwapError, EraSwapFailure, FiberHandle, FiberId, FiberRole, FiberState,
        LifecycleOperation, LifecycleRecursion, PluginFailure, PluginFailureKind, ReadyError,
        RestartError, SpawnError, UpdateError, UpdateOutcome, WaitStateError,
    };
    pub use crate::update::{UpdateListener, UpdateNext};
}

pub use context::{Context, RootConfig};
/// Optional application-selected erasure convenience; framework failures use operation-specific families.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
/// Typed Event contracts, routing, listener roles, and dispatch errors.
pub mod event {
    pub use crate::events::{
        DispatchError, DispatchErrorKind, DispatchOutcomeKind, Event, EventOperation,
        InvalidWireCodecId, InvocationFailure, InvocationFailureKind, Listener, ListenerOptions,
        ListenerRegistration, ListenerRegistrationError, ListenerRegistrationErrorKind,
        ListenerRegistrationId, ListenerRole, Next, OpaqueWirePayload, ParallelFailures,
        QueryOutcome, Routing, Scope, StatefulCallback, WireBytes, WireCodecId, WireCodecMask,
        WireEvent, WireTranscoder, around, mapper, mapper_sync, observer, observer_sync, responder,
        responder_sync, with_state,
    };
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub use crate::events::{
        PortableAroundEndpoint, PortableAroundFailure, PortableAroundFuture, PortableEventContract,
        PortableEventContractError, PortableEventFailure, PortableNext, PortableNextError,
        PortableQueryEndpoint, PortableQueryFailure, PortableQueryFuture,
    };
}

pub use event::{Event, QueryOutcome, Routing, Scope};
pub use fiber::{FiberHandle, FiberId, FiberState, UpdateOutcome};
#[cfg(feature = "internal-api")]
#[doc(hidden)]
pub use harness::{
    HarnessCleanupFailure, HarnessDomainOutcome, HarnessDomainReceipt, HarnessGenerationIdentity,
    HarnessMember, HarnessMemberReceipt, HarnessShutdown, HarnessShutdownReceipt,
    HarnessTerminalClaim,
};
pub use logger::{Level, Logger};
pub use plugin::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
#[cfg(feature = "internal-api")]
#[doc(hidden)]
pub use plugin::{RuntimeDomainIdentity, RuntimeDomainRetirement, RuntimeDomainShutdown};
pub use service::{ConfigurableService, Service, ServiceRealm};
