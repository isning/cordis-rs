//! The experimental foreign-Plugin adapter.

#[cfg(feature = "experimental-foreign")]
use cordis_core::__internal::PortableEventRegistrationAttempt;
use cordis_core::__internal::{
    ForeignContextCapability, RetainedSpawnOutcome, capture_foreign_context, detach_completion,
    foreign_context_fiber_handle, foreign_dispose_claimed, request_foreign_dispose,
    wait_foreign_dispose, wait_foreign_dispose_claimed, wait_foreign_generation_closing,
};
pub use cordis_core::__internal::{ForeignMixinError, ForeignMixinRegistration};
#[cfg(feature = "experimental-foreign")]
use cordis_core::__internal::{
    PortableCapabilityCleanup, PortableCapabilityEndpoint, PortableCapabilityError,
    PortableCapabilityOwned, PortableCapabilityRef, PortableCapabilitySnapshot,
    PortableCapabilityTransfer, PortableCapabilityTransferFailure,
};
use cordis_core::effect::{CleanupResult, EffectRegistration, EffectRegistrationError};
use cordis_core::effect_group::{EffectGroup, EffectGroupStrategy};
use cordis_core::event::{
    Event, Listener, ListenerOptions, ListenerRegistration, ListenerRegistrationError, Next,
    QueryOutcome, Routing,
};
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServicePublication, ExecutorLocalServiceRef, ExecutorLocalSetError,
    ExecutorLocalValue, ServiceName, ServicePublication, ServicePublishError,
};
#[cfg(feature = "experimental-foreign")]
use cordis_core::service::{
    PortableContract, PortableServiceEndpoint, PortableServiceError, PortableServicePublication,
    PortableServiceRef,
};
use cordis_core::{
    Context, FiberHandle, FiberId, FiberState, InjectSpec, Plugin, PreparedPlugin, Service,
    lifecycle::SpawnError,
};
use std::borrow::Cow;
use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;

/// An owned, `Send` future crossing the executor boundary.
pub type ExecutorFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The context capability passed to one foreign instance activation.
///
/// It exposes exact-generation validation and narrowly scoped constructors for
/// core-owned lifecycle resources. The executor cannot recover Cordis's
/// Registry, Service/Event stores, Effect journal, or a reusable native
/// [`Context`].
#[derive(Clone)]
pub struct ForeignContext {
    capability: ForeignContextCapability,
    fiber_handle: FiberHandle,
}

impl ForeignContext {
    #[doc(hidden)]
    pub fn capability(&self) -> &ForeignContextCapability {
        &self.capability
    }

    /// Return a `Logger` bound to this foreign Fiber's runtime.
    /// Lazily resolves or initializes a Runtime-scoped root `Service` attached
    /// to this foreign context's Root `Context`.
    pub(crate) fn root_service_or_init<S: cordis_core::Service>(
        &self,
        init: impl FnOnce() -> Arc<S>,
    ) -> Result<Arc<S>, cordis_core::service::ServiceLookupError> {
        self.capability
            .get_or_init_root_service(init)
            .map_err(|_| cordis_core::service::ServiceLookupError::Unavailable { service: S::NAME })?
    }

    /// Returns the scoped logger for this foreign plugin context.
    pub fn logger(&self) -> cordis_core::Logger {
        self.capability.logger()
    }

    /// Issue one raw generated portable capability through Core.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn issue_portable_capability(
        &self,
        contract: PortableContract,
        endpoint: Arc<dyn PortableCapabilityEndpoint>,
    ) -> Result<PortableCapabilityOwned, PortableCapabilityError> {
        self.capability
            .issue_portable_capability(contract, endpoint)
    }

    /// Issue one raw generated portable capability with exact adapter cleanup.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn issue_portable_capability_with_cleanup(
        &self,
        contract: PortableContract,
        endpoint: Arc<dyn PortableCapabilityEndpoint>,
        cleanup: PortableCapabilityCleanup,
    ) -> Result<PortableCapabilityOwned, PortableCapabilityError> {
        self.capability
            .issue_portable_capability_with_cleanup(contract, endpoint, cleanup)
    }

    /// Borrow one exact portable capability for this generation.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn borrow_portable_capability(
        &self,
        owned: &PortableCapabilityOwned,
    ) -> Result<PortableCapabilityRef, PortableCapabilityError> {
        owned.borrow(&self.capability)
    }

    /// Commit one staged move into this exact executor generation.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the intact transfer for rollback."
    )]
    pub fn accept_portable_capability_transfer(
        &self,
        transfer: PortableCapabilityTransfer,
        contract: &PortableContract,
    ) -> Result<
        (cordis_core::service::ValuePacket, PortableCapabilityOwned),
        PortableCapabilityTransferFailure,
    > {
        transfer.commit(&self.capability, contract)
    }

    /// Observe coherent Runtime capability accounting for acceptance evidence.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn portable_capability_snapshot(
        &self,
    ) -> Result<PortableCapabilitySnapshot, PortableCapabilityError> {
        self.capability.portable_capability_snapshot()
    }

    /// Await one retained Core stream-waiter checkpoint for this Runtime.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub async fn wait_portable_capability_checkpoint(
        &self,
        waiting_senders: usize,
        waiting_receivers: usize,
    ) -> Result<PortableCapabilitySnapshot, PortableCapabilityError> {
        self.capability
            .wait_for_portable_stream_waiters(waiting_senders, waiting_receivers)
            .await
    }

    /// Publish one generated portable Service endpoint through Core.
    #[cfg(feature = "experimental-foreign")]
    pub fn provide_portable(
        &self,
        name: ServiceName,
        contract: PortableContract,
        endpoint: Arc<dyn PortableServiceEndpoint>,
    ) -> Result<PortableServicePublication, PortableServiceError> {
        self.capability.provide_portable(name, contract, endpoint)
    }

    /// Resolve one exact portable Service occurrence through Core.
    #[cfg(feature = "experimental-foreign")]
    pub fn try_portable(
        &self,
        name: &ServiceName,
        contract: &PortableContract,
    ) -> Result<PortableServiceRef, PortableServiceError> {
        self.capability.try_portable(name, contract)
    }

    /// Bind this fresh Context to its executor's semantic execution domain.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn bind_portable_execution_domain(
        &self,
        domain: cordis_core::__internal::PortableExecutionDomain,
    ) -> bool {
        self.capability.bind_portable_execution_domain(domain)
    }

    /// Register one generated portable query listener through Core.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_query(
        &self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableQueryEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.portable_event_registration_attempt()?
            .on_query(contract, endpoint, options)
    }

    /// Register one generated portable observer listener through Core.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_observer(
        &self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableQueryEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.portable_event_registration_attempt()?
            .on_observer(contract, endpoint, options)
    }

    /// Register one generated portable mapper listener through Core.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_mapper(
        &self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableQueryEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.portable_event_registration_attempt()?
            .on_mapper(contract, endpoint, options)
    }

    /// Capture the exact generation for a later portable listener registration attempt.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn portable_event_registration_attempt(
        &self,
    ) -> Result<ForeignPortableEventRegistrationAttempt, ForeignEventRegistrationError> {
        let gen_ctx = self.capability.enter().map_err(|_| ForeignEventRegistrationError::StaleGeneration)?;
        Ok(ForeignPortableEventRegistrationAttempt { inner: gen_ctx.portable_event_registration_attempt() })
    }

    /// Register one generated portable Around listener through Core.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_around(
        &self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableAroundEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.portable_event_registration_attempt()?
            .on_around(contract, endpoint, options)
    }

    /// Query one generated portable Event through Core.
    #[cfg(feature = "experimental-foreign")]
    pub async fn query_portable(
        &self,
        contract: cordis_core::event::PortableEventContract,
        routing: Routing,
        args: cordis_core::service::ValuePacket,
    ) -> Result<QueryOutcome<cordis_core::service::ValuePacket>, PortableEventDispatchError> {
        self.capability
            .enter()
            .map_err(|_| PortableEventDispatchError::StaleGeneration)?
            .query_portable(contract, routing, args)
            .await
            .map_err(|_| PortableEventDispatchError::StaleGeneration)?
            .map_err(PortableEventDispatchError::Dispatch)
    }

    /// Run one generated portable waterfall through Core.
    #[cfg(feature = "experimental-foreign")]
    pub async fn waterfall_portable<F, Fut>(
        &self,
        contract: cordis_core::event::PortableEventContract,
        routing: Routing,
        args: cordis_core::service::ValuePacket,
        tail: F,
    ) -> Result<cordis_core::service::ValuePacket, PortableEventDispatchError>
    where
        F: FnOnce(cordis_core::service::ValuePacket) -> Fut + Send + 'static,
        Fut: Future<
                Output = Result<
                    cordis_core::service::ValuePacket,
                    cordis_core::event::PortableAroundFailure,
                >,
            > + Send
            + 'static,
    {
        self.capability
            .enter()
            .map_err(|_| PortableEventDispatchError::StaleGeneration)?
            .waterfall_portable(contract, routing, args, tail)
            .await
            .map_err(|_| PortableEventDispatchError::StaleGeneration)?
            .map_err(PortableEventDispatchError::Dispatch)
    }

    /// Begin one portable waterfall whose guest tail is resumed by a later
    /// executor turn on the same generation-owned instance.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn suspend_portable_waterfall(
        &self,
        contract: cordis_core::event::PortableEventContract,
        routing: Routing,
        args: cordis_core::service::ValuePacket,
    ) -> Result<ForeignPortableWaterfallSuspension, PortableWaterfallSuspensionError> {
        let generation = self.generation_handle();
        generation
            .validate()
            .map_err(|_| PortableWaterfallSuspensionError::StaleGeneration)?;
        let (tail_request, tail_request_rx) = tokio::sync::oneshot::channel();
        let (tail_result, tail_result_rx) = tokio::sync::oneshot::channel();
        let capability = self.capability.clone();
        let (final_result, final_result_rx) = tokio::sync::oneshot::channel();
        let owner = Arc::new(ForeignPortableTaskOwner::default());
        let cleanup_owner = Arc::clone(&owner);
        let cleanup = self
            .effect(move || async move { cleanup_owner.cancel_and_wait().await })
            .map_err(|_| PortableWaterfallSuspensionError::StaleGeneration)?;
        owner.install(cleanup);
        let started = owner.start(async move {
            let result = async {
                capability
                    .enter()
                    .map_err(|_| PortableWaterfallSuspensionError::StaleGeneration)?
                    .waterfall_portable(contract, routing, args, move |args| async move {
                        let cancelled = || cordis_core::event::PortableEventFailure {
                            code: "cordis/executor-suspension-cancelled".into(),
                            message: "portable waterfall suspension was cancelled".into(),
                        };
                        if tail_request.send(args).is_err() {
                            return Err(cordis_core::event::PortableAroundFailure::Domain(
                                cancelled(),
                            ));
                        }
                        match tail_result_rx
                            .await
                            .unwrap_or_else(|_| PortableWaterfallTailOutcome::Failure(cancelled()))
                        {
                            PortableWaterfallTailOutcome::Success(output) => Ok(output),
                            PortableWaterfallTailOutcome::Failure(error) => {
                                Err(cordis_core::event::PortableAroundFailure::Domain(error))
                            }
                            PortableWaterfallTailOutcome::Invocation(error) => {
                                Err(cordis_core::event::PortableAroundFailure::Invocation(error))
                            }
                            PortableWaterfallTailOutcome::Panic(diagnostic) => Err(
                                cordis_core::event::PortableAroundFailure::RuntimePanic(diagnostic),
                            ),
                        }
                    })
                    .await
                    .map_err(|_| PortableWaterfallSuspensionError::StaleGeneration)?
                    .map_err(PortableWaterfallSuspensionError::Dispatch)
            }
            .await;
            let _ = final_result.send(result);
        });
        if !started {
            return Err(PortableWaterfallSuspensionError::StaleGeneration);
        }
        Ok(ForeignPortableWaterfallSuspension {
            generation,
            tail_request: Some(tail_request_rx),
            tail_result: Some(tail_result),
            final_result: final_result_rx,
            owner,
        })
    }

    pub(crate) fn try_new(context: Context) -> Result<Self, ForeignHandleError> {
        let fiber_handle = foreign_context_fiber_handle(&context);
        let capability =
            capture_foreign_context(&context).map_err(|_| ForeignHandleError::StaleGeneration)?;
        Ok(Self {
            capability,
            fiber_handle,
        })
    }

    #[cfg(test)]
    pub(crate) fn new(context: Context) -> Self {
        Self::try_new(context)
            .expect("ForeignPlugin captures Context while its apply generation is open")
    }

    /// Validate that this Context still belongs to its exact open generation.
    ///
    /// Restart, dependency-driven re-apply, failed apply, era replacement, and
    /// disposal permanently stale this capability. It never follows the same
    /// Fiber into a later generation. Success is a point-in-time preflight;
    /// future complete operations must revalidate inside their core-owned
    /// transaction.
    pub fn validate(&self) -> Result<(), ForeignHandleError> {
        self.capability
            .validate()
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Create a generation guard for an executor-local opaque handle.
    ///
    /// Service occurrences, callbacks, and resources can embed this guard
    /// without creating an executor-owned lifecycle or occurrence ledger.
    /// This method does not itself publish a Service or allocate a resource.
    pub fn generation_handle(&self) -> ForeignGenerationHandle {
        ForeignGenerationHandle {
            capability: self.capability.clone(),
        }
    }

    /// Publish a typed Service through the authoritative core store and this
    /// capability's exact generation.
    pub fn provide<S: Service>(
        &self,
        value: Arc<S>,
    ) -> Result<ServicePublication<S>, ForeignHandleError> {
        self.capability
            .provide_typed(value)
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error: ServicePublishError| ForeignHandleError::Core(error.to_string()))
    }

    /// Resolve a typed Service through the authoritative core store.
    pub fn try_service<S: Service>(&self) -> Result<Arc<S>, ForeignHandleError> {
        self.capability
            .try_typed_service::<S>()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Register a typed Event listener on the authoritative core EventStore.
    pub fn on<E, L>(&self, listener: L) -> Result<ListenerRegistration, ForeignHandleError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .on::<E, L>(listener)
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Query the authoritative EventStore through this exact generation.
    #[doc(hidden)]
    pub async fn query<E>(
        &self,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, ForeignHandleError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .query::<E>(Routing::Unscoped, args)
            .await
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Project this exact generation's Event scope for routed dispatch.
    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn event_scope(&self) -> Result<cordis_core::event::Scope, ForeignHandleError> {
        self.capability
            .enter()
            .map(|g| g.event_scope())
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }
    /// Run an identity-tailed waterfall through this exact generation with
    /// explicit routing.
    pub(crate) async fn waterfall_identity_routed<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<E::Output, ForeignHandleError>
    where
        E: Event,
        E::Args: Send + 'static,
        E::Output: From<E::Args>,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .waterfall_identity::<E>(routing, args)
            .await
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Run an identity-tailed waterfall through this exact generation.
    #[doc(hidden)]
    pub async fn waterfall_identity<E>(
        &self,
        args: E::Args,
    ) -> Result<E::Output, ForeignHandleError>
    where
        E: Event,
        E::Args: Send + 'static,
        E::Output: From<E::Args>,
    {
        self.waterfall_identity_routed::<E>(Routing::Unscoped, args)
            .await
    }

    /// Register one runtime-named operation-polymorphic Event listener.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn on_dynamic_named<E, P, PFut, PErr, A, AFut, AErr>(
        &self,
        event: String,
        plain: P,
        around: A,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignHandleError>
    where
        E: Event + 'static,
        P: Fn(Context, E::Args) -> PFut + Send + Sync + 'static,
        PFut: Future<Output = Result<Option<E::Output>, PErr>> + Send + 'static,
        PErr: Error + 'static,
        A: Fn(Context, E::Args, Next<E>) -> AFut + Send + Sync + 'static,
        AFut: Future<Output = Result<E::Output, AErr>> + Send + 'static,
        AErr: Error + 'static,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .on_dynamic_named::<E, _, _, _, _, _, _>(event, plain, around, options)
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Read one live listener position and its list identity for foreign receiver routing.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn named_emit_candidate<E: Event>(
        &self,
        event: String,
        epoch: Option<std::num::NonZeroU32>,
        index: usize,
    ) -> Result<
        Option<(
            std::num::NonZeroU32,
            usize,
            cordis_core::event::ListenerRegistrationId,
        )>,
        ForeignHandleError,
    >
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .named_emit_candidate::<E>(event, epoch, index)
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Test whether one exact listener is still registered for a named Event.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn named_listener_is_registered<E: Event>(
        &self,
        event: String,
        listener: &cordis_core::event::ListenerRegistrationId,
    ) -> Result<bool, ForeignHandleError> {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .named_listener_is_registered::<E>(event, listener)
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Deliver a runtime-named notification through the authoritative EventStore.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub async fn emit_named<E>(
        &self,
        event: String,
        args: E::Args,
    ) -> Result<(), ForeignHandleError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.emit_named_filtered::<E>(event, args, None).await
    }

    /// Deliver a notification in the order selected by foreign receiver routing.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub async fn emit_named_filtered<E>(
        &self,
        event: String,
        args: E::Args,
        selected: Option<&[cordis_core::event::ListenerRegistrationId]>,
    ) -> Result<(), ForeignHandleError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .emit_named_filtered::<E>(event, args, selected)
            .await
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Query one runtime-named Event through the authoritative EventStore.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub async fn query_named<E>(
        &self,
        event: String,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, ForeignHandleError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .query_named::<E>(event, routing, args)
            .await
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Run one runtime-named waterfall through the authoritative EventStore.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub async fn waterfall_named<E, F, Fut, Err>(
        &self,
        event: String,
        routing: Routing,
        args: E::Args,
        tail: F,
    ) -> Result<E::Output, ForeignHandleError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .waterfall_named::<E, F, Fut, Err>(event, routing, args, tail)
            .await
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Register one synchronous cleanup on this exact generation.
    pub fn effect_sync<F, R>(&self, cleanup: F) -> Result<EffectRegistration, ForeignHandleError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: CleanupResult,
    {
        self.capability
            .effect_sync(cleanup)
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Register one asynchronous cleanup on this captured exact generation.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn effect<F, Fut, R>(&self, cleanup: F) -> Result<EffectRegistration, ForeignHandleError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send,
        R: CleanupResult,
    {
        self.capability
            .effect(cleanup)
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Dispose and join only this exact generation through core lifecycle ownership.
    #[doc(hidden)]
    pub async fn dispose_generation(&self) -> bool {
        self.capability.dispose_generation().await.is_ok()
    }

    /// Create one core-owned cleanup group for this exact activation.
    ///
    /// The executor may retain only the returned group's opaque child claim
    /// tokens and engine-local callback identities. Ordering, automatic
    /// rollback, restart and disposal remain owned by the Fiber generation.
    pub fn effect_group(
        &self,
        strategy: EffectGroupStrategy,
    ) -> Result<EffectGroup, EffectRegistrationError> {
        self.capability.effect_group(strategy)
    }

    /// Snapshot read-only metadata from the exact core-owned Fiber generation.
    pub fn fiber_projection(&self) -> Result<ForeignFiberProjection, ForeignHandleError> {
        self.capability
            .enter()
            .map(|g| g.fiber_projection())
            .map(|projection| ForeignFiberProjection {
                name: projection.name().to_owned(),
                state: projection.state(),
                fiber_id: projection.fiber_id().clone(),
                root_fiber_id: projection.root_fiber_id().clone(),
            })
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Read the authoritative insertion order of one foreign callback group.
    #[doc(hidden)]
    pub fn registry_fiber_ids<P: Plugin>(
        &self,
        identity: cordis_core::__internal::ForeignRegistryIdentity,
    ) -> Vec<FiberId> {
        self.capability.registry_fiber_ids::<P>(identity)
    }

    /// Resolve one callback identity through the owning Runtime's Registry.
    #[doc(hidden)]
    pub fn resolve_registry_identity(
        &self,
        identity: cordis_core::__internal::ForeignRegistryIdentity,
    ) -> cordis_core::__internal::ForeignRegistryIdentity {
        self.capability.resolve_registry_identity(identity)
    }

    /// Commit one Runtime-local callback replacement alias.
    #[doc(hidden)]
    pub fn replace_registry_alias(
        &self,
        source: cordis_core::__internal::ForeignRegistryIdentity,
        target: cordis_core::__internal::ForeignRegistryIdentity,
    ) -> Result<
        cordis_core::__internal::ForeignRegistryIdentity,
        cordis_core::__internal::StaleForeignGeneration,
    > {
        self.capability.replace_registry_alias(source, target)
    }

    /// Report whether this Runtime's alias graph retains an identity.
    #[doc(hidden)]
    pub fn registry_identity_referenced(
        &self,
        identity: cordis_core::__internal::ForeignRegistryIdentity,
    ) -> bool {
        self.capability.registry_identity_referenced(identity)
    }

    /// Ask core to synchronously claim this Context's Fiber for terminal
    /// disposal. The foreign executor receives only the claim outcome.
    #[doc(hidden)]
    pub fn request_dispose(&self) -> bool {
        request_foreign_dispose(&self.fiber_handle)
    }

    /// Observe the core-owned terminal claim without gaining a second claim
    /// authority.
    #[doc(hidden)]
    pub fn dispose_claimed(&self) -> bool {
        foreign_dispose_claimed(&self.fiber_handle)
    }

    /// Report completion of this Fiber's terminal cleanup and Registry barrier.
    #[doc(hidden)]
    pub fn dispose_complete(&self) -> bool {
        cordis_core::__internal::foreign_dispose_complete(&self.fiber_handle)
    }

    /// Await the exact Core terminal-claim commit without polling.
    #[doc(hidden)]
    pub async fn wait_dispose_claimed(&self) {
        wait_foreign_dispose_claimed(&self.fiber_handle).await;
    }

    /// Await either exact-generation replacement or terminal disposal commit.
    #[doc(hidden)]
    pub async fn wait_generation_closing(&self) {
        wait_foreign_generation_closing(&self.capability).await;
    }

    /// Await core's complete terminal barrier for this Context's Fiber.
    #[doc(hidden)]
    pub async fn wait_dispose(&self) {
        wait_foreign_dispose(&self.fiber_handle).await;
    }

    /// Read the current state of the real Fiber selected by this Context.
    #[doc(hidden)]
    pub fn lifecycle_state(&self) -> FiberState {
        self.fiber_handle.state()
    }

    /// Copy the real Fiber's opaque correlation identity.
    #[doc(hidden)]
    pub fn lifecycle_id(&self) -> FiberId {
        self.fiber_handle.id()
    }

    /// Bind one fresh compatibility-domain value identity to this exact
    /// generation and executor-local contract.
    pub fn bind_executor_local_value(
        &self,
        contract: ExecutorLocalContract,
    ) -> Result<ExecutorLocalValue, ForeignHandleError> {
        self.capability
            .bind_executor_local_value(contract)
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Explicitly wrap an existing compatibility-domain identity for this
    /// generation. The previous wrapper remains bound to its old generation.
    pub fn rebind_executor_local_value(
        &self,
        previous: &ExecutorLocalValue,
    ) -> Result<ExecutorLocalValue, ForeignHandleError> {
        self.capability
            .rebind_executor_local_value(previous)
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Publish one executor-local opaque value through core's authoritative
    /// ServiceStore using this Context's exact realm and generation.
    pub fn provide_executor_local(
        &self,
        name: ServiceName,
        contract: ExecutorLocalContract,
        value: ExecutorLocalValue,
    ) -> Result<ExecutorLocalServicePublication, ExecutorLocalPublishError> {
        self.capability
            .provide_executor_local(name, contract, value)
    }

    /// Replace this generation's current executor-local Service value while
    /// retaining the core-owned occurrence identity.
    pub fn set_executor_local(
        &self,
        name: ServiceName,
        contract: ExecutorLocalContract,
        value: ExecutorLocalValue,
    ) -> Result<ExecutorLocalValue, ExecutorLocalSetError> {
        self.capability.set_executor_local(name, contract, value)
    }

    /// Resolve one exact executor-local Service occurrence through core.
    pub fn try_executor_local(
        &self,
        name: &ServiceName,
        contract: &ExecutorLocalContract,
    ) -> Result<ExecutorLocalServiceRef, ExecutorLocalLookupError> {
        self.capability.try_executor_local(name, contract)
    }

    /// Register one Runtime-local mixin projection through this exact generation.
    pub fn register_mixin(
        &self,
        source: String,
        entries: Vec<(String, String)>,
    ) -> Result<ForeignMixinRegistration, ForeignMixinError> {
        self.capability.register_mixin(source, entries)
    }

    /// Resolve one mixin target through this Context's core-owned Runtime store.
    pub fn resolve_mixin(
        &self,
        target: &str,
    ) -> Result<Option<ForeignMixinProjection>, ForeignHandleError> {
        self.capability
            .resolve_mixin(target)
            .map(|projection| {
                projection.map(|projection| ForeignMixinProjection {
                    source: projection.source().to_owned(),
                    key: projection.key().to_owned(),
                })
            })
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }

    /// Allocate an opaque realm in this foreign Context's Core runtime.
    #[doc(hidden)]
    pub fn new_service_realm(&self) -> cordis_core::ServiceRealm {
        self.capability.enter().expect("active foreign generation").new_service_realm()
    }

    /// Admit a child and attach it to this generation before returning to the
    /// guest. Initial settlement belongs to Core and can suspend on guest work.
    #[doc(hidden)]
    /// Atomically publish multiple lanes (`Native`, `ExecutorLocal`, `Portable`)
    /// under one `ServiceSlot` and `ServiceOccurrenceId`.
    pub(crate) fn provide_multi_lane(
        &self,
        name: ServiceName,
        payload: cordis_core::service::MultiLanePayload,
    ) -> Result<
        cordis_core::service::MultiLaneServicePublication,
        cordis_core::service::MultiLanePublishError,
    > {
        self.capability.provide_multi_lane(name, payload)
    }
    /// Read `EventStore::wire_codec_mask` directly for `event` (single source of truth).
    pub fn event_wire_codec_mask(
        &self,
        event: &str,
        routing: &cordis_core::event::Routing,
    ) -> cordis_core::event::WireCodecMask {
        self.capability.event_wire_codec_mask(event, routing)
    }

    /// Register a wire-only listener directly into Core's per-`EventName` mixed bucket.
    pub fn on_wire_with<L>(
        &self,
        event: impl Into<String>,
        codec_mask: cordis_core::event::WireCodecMask,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignHandleError>
    where
        L: Listener<cordis_core::event::WireEvent>,
    {
        let event = event.into();
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .on_wire_with(&event, codec_mask, listener, options)
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Register a prefix-matched wire listener directly into Core's prefix bucket.
    pub fn on_wire_prefix_with<F, Fut, Err>(
        &self,
        prefix: impl Into<String>,
        codec_mask: cordis_core::event::WireCodecMask,
        listener: F,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignHandleError>
    where
        F: Fn(cordis_core::Context, &str, cordis_core::event::OpaqueWirePayload) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<
                Output = Result<Option<cordis_core::event::OpaqueWirePayload>, Err>,
            > + Send
            + 'static,
        Err: std::error::Error + 'static,
    {
        let prefix = prefix.into();
        self.capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .on_wire_prefix_with(&prefix, codec_mask, listener, options)
            .map_err(|error| ForeignHandleError::Core(error.to_string()))
    }

    /// Dispatch a wire-encoded notification event directly into Core's per-`EventName` mixed bucket.
    pub async fn emit_wire(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: cordis_core::event::OpaqueWirePayload,
    ) -> Result<(), ForeignWireDispatchError> {
        let event = event.into();
        self.capability
            .enter()
            .map_err(|_| ForeignWireDispatchError::StaleGeneration)?
            .emit_wire(&event, routing, payload)
            .await
            .map_err(|_| ForeignWireDispatchError::StaleGeneration)?
            .map_err(ForeignWireDispatchError::Dispatch)
    }

    /// Dispatch a wire-encoded query event directly into Core's per-`EventName` mixed bucket.
    pub async fn query_wire(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: cordis_core::event::OpaqueWirePayload,
    ) -> Result<QueryOutcome<cordis_core::event::OpaqueWirePayload>, ForeignWireDispatchError> {
        let event = event.into();
        self.capability
            .enter()
            .map_err(|_| ForeignWireDispatchError::StaleGeneration)?
            .query_wire(&event, routing, payload)
            .await
            .map_err(|_| ForeignWireDispatchError::StaleGeneration)?
            .map_err(ForeignWireDispatchError::Dispatch)
    }

    /// Dispatch a wire-encoded waterfall event directly into Core's per-`EventName` mixed bucket.
    pub async fn waterfall_wire<F, Fut, Err>(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: cordis_core::event::OpaqueWirePayload,
        tail: F,
    ) -> Result<cordis_core::event::OpaqueWirePayload, ForeignWireDispatchError>
    where
        F: FnOnce(cordis_core::event::OpaqueWirePayload) -> Fut + Send + 'static,
        Fut: Future<Output = Result<cordis_core::event::OpaqueWirePayload, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let event = event.into();
        self.capability
            .enter()
            .map_err(|_| ForeignWireDispatchError::StaleGeneration)?
            .waterfall_wire(&event, routing, payload, tail)
            .await
            .map_err(|_| ForeignWireDispatchError::StaleGeneration)?
            .map_err(ForeignWireDispatchError::Dispatch)
    }

    /// Generation-checked `ServiceRealm` allocation via C4's `ForeignContextCapability`.
    pub fn new_service_realm_checked(
        &self,
    ) -> Result<cordis_core::ServiceRealm, ForeignHandleError> {
        Ok(self
            .capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .new_service_realm())
    }

    /// Generation-checked child context derivation with an isolated `ServiceRealm` for `name`.
    pub fn with_isolated_service(&self, name: ServiceName) -> Result<Self, ForeignHandleError> {
        let capability = self
            .capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .with_isolated_service(name);
        Ok(Self {
            capability,
            fiber_handle: self.fiber_handle.clone(),
        })
    }

    /// Generation-checked child context derivation mapping explicit `(ServiceName, ServiceRealm)` pairs.
    pub fn with_service_realms(
        &self,
        realms: Vec<(ServiceName, cordis_core::ServiceRealm)>,
    ) -> Result<Result<Self, cordis_core::service::RealmMappingError>, ForeignHandleError> {
        let gen_ctx = self
            .capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?;
        match gen_ctx.with_service_realms(realms) {
            Ok(capability) => Ok(Ok(Self {
                capability,
                fiber_handle: self.fiber_handle.clone(),
            })),
            Err(err) => Ok(Err(err)),
        }
    }

    /// Generation-checked `Scope` projection via C4's `ForeignContextCapability`.
    pub fn scope(&self) -> Result<cordis_core::event::Scope, ForeignHandleError> {
        Ok(self
            .capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .scope())
    }

    /// Generation-checked child context derivation with a fresh descendant `Scope`.
    pub fn with_child_scope(&self) -> Result<Self, ForeignHandleError> {
        let capability = self
            .capability
            .enter()
            .map_err(|_| ForeignHandleError::StaleGeneration)?
            .with_child_scope();
        Ok(Self {
            capability,
            fiber_handle: self.fiber_handle.clone(),
        })
    }

    /// Admit a child and attach it to this generation before returning to the
    /// guest. Initial settlement belongs to Core and can suspend on guest work.
    #[doc(hidden)]
    pub async fn admit_child(
        &self,
        prepared: PreparedPlugin,
        owner: EffectGroup,
        realms: Vec<(String, cordis_core::ServiceRealm)>,
    ) -> Result<FiberHandle, ForeignChildSpawnError> {
        self.capability
            .admit_child(prepared, realms, &owner)
            .await
            .map_err(ForeignChildSpawnError::Spawn)
    }

    /// Spawn one real child Fiber and bind its terminal disposal to this
    /// foreign generation's core-owned Effect journal.
    pub async fn spawn_child(
        &self,
        prepared: PreparedPlugin,
    ) -> Result<ForeignChildSpawnOutcome, ForeignChildSpawnError> {
        let outcome = self
            .capability
            .spawn_child(prepared)
            .await
            .map_err(ForeignChildSpawnError::Spawn)?;
        Ok(match outcome {
            RetainedSpawnOutcome::Ready(handle) => ForeignChildSpawnOutcome::Ready(handle),
            RetainedSpawnOutcome::Failed { handle, failure } => {
                ForeignChildSpawnOutcome::Failed { handle, failure }
            }
        })
    }
}

/// One executor-owned suspension of an authoritative Core waterfall.
#[cfg(feature = "experimental-foreign")]
#[doc(hidden)]
pub struct ForeignPortableWaterfallSuspension {
    generation: ForeignGenerationHandle,
    tail_request: Option<tokio::sync::oneshot::Receiver<cordis_core::service::ValuePacket>>,
    tail_result: Option<tokio::sync::oneshot::Sender<PortableWaterfallTailOutcome>>,
    final_result: tokio::sync::oneshot::Receiver<
        Result<cordis_core::service::ValuePacket, PortableWaterfallSuspensionError>,
    >,
    owner: Arc<ForeignPortableTaskOwner>,
}

/// First outcome of a portable waterfall with a guest tail.
#[cfg(feature = "experimental-foreign")]
#[doc(hidden)]
pub enum ForeignPortableWaterfallProgress {
    /// The Core chain reached its invocation-owned guest tail.
    Tail(ForeignPortableWaterfallTail),
    /// A listener returned directly before the chain reached the tail.
    Complete(cordis_core::service::ValuePacket),
}

impl ForeignPortableWaterfallSuspension {
    /// Drive Core until it requests the invocation-owned guest tail.
    pub async fn suspend(
        self,
    ) -> Result<ForeignPortableWaterfallTail, PortableWaterfallSuspensionError> {
        match self.drive().await? {
            ForeignPortableWaterfallProgress::Tail(tail) => Ok(tail),
            ForeignPortableWaterfallProgress::Complete(_) => {
                Err(PortableWaterfallSuspensionError::TailNotRequested)
            }
        }
    }

    /// Drive Core until it requests the guest tail or completes directly.
    #[doc(hidden)]
    pub async fn drive(
        mut self,
    ) -> Result<ForeignPortableWaterfallProgress, PortableWaterfallSuspensionError> {
        let request = self
            .tail_request
            .take()
            .expect("suspension is consumed once");
        let result = tokio::select! {
            biased;
            result = &mut self.final_result => result,
            request = request => {
                if let Ok(args) = request {
                    return Ok(ForeignPortableWaterfallProgress::Tail(
                        ForeignPortableWaterfallTail { args, suspension: self },
                    ));
                }
                // A short-circuiting listener drops the unused tail closure.
                // The authoritative result can arrive just after that drop.
                (&mut self.final_result).await
            }
        };
        self.owner.wait().await;
        result
            .unwrap_or(Err(PortableWaterfallSuspensionError::StaleGeneration))
            .map(ForeignPortableWaterfallProgress::Complete)
    }

    async fn tail_channel_failure(&self) -> PortableWaterfallSuspensionError {
        self.owner.cancel_and_wait().await;
        PortableWaterfallSuspensionError::TailNotRequested
    }

    async fn send_tail_outcome(
        &mut self,
        outcome: PortableWaterfallTailOutcome,
    ) -> Result<(), PortableWaterfallSuspensionError> {
        let sender = self.tail_result.take().expect("tail resumes once");
        if sender.send(outcome).is_err() {
            return Err(self.tail_channel_failure().await);
        }
        Ok(())
    }

    fn cancel_on_drop(&mut self) {
        self.owner.cancel();
    }
}

impl Drop for ForeignPortableWaterfallSuspension {
    fn drop(&mut self) {
        self.cancel_on_drop();
    }
}

/// One invocation-owned guest-tail request. Consuming it is the only resume path.
#[cfg(feature = "experimental-foreign")]
#[doc(hidden)]
pub struct ForeignPortableWaterfallTail {
    args: cordis_core::service::ValuePacket,
    suspension: ForeignPortableWaterfallSuspension,
}

#[cfg(feature = "experimental-foreign")]
enum PortableWaterfallTailOutcome {
    Success(cordis_core::service::ValuePacket),
    Failure(cordis_core::event::PortableEventFailure),
    Invocation(cordis_core::event::InvocationFailure),
    Panic(String),
}

impl ForeignPortableWaterfallTail {
    /// Packet produced by the innermost Around listener.
    pub fn args(&self) -> &cordis_core::service::ValuePacket {
        &self.args
    }

    /// Resume the exact suspended invocation with one guest-tail outcome.
    pub async fn resume(
        self,
        outcome: Result<
            cordis_core::service::ValuePacket,
            cordis_core::event::PortableEventFailure,
        >,
    ) -> Result<cordis_core::service::ValuePacket, PortableWaterfallSuspensionError> {
        self.resume_outcome(match outcome {
            Ok(output) => PortableWaterfallTailOutcome::Success(output),
            Err(error) => PortableWaterfallTailOutcome::Failure(error),
        })
        .await
    }

    /// Resume the exact invocation with a structured guest panic.
    #[doc(hidden)]
    pub async fn resume_panic(
        self,
        diagnostic: String,
    ) -> Result<cordis_core::service::ValuePacket, PortableWaterfallSuspensionError> {
        self.resume_outcome(PortableWaterfallTailOutcome::Panic(diagnostic))
            .await
    }

    /// Resume with the exact downstream Core invocation failure.
    pub async fn resume_invocation(
        self,
        failure: cordis_core::event::InvocationFailure,
    ) -> Result<cordis_core::service::ValuePacket, PortableWaterfallSuspensionError> {
        self.resume_outcome(PortableWaterfallTailOutcome::Invocation(failure))
            .await
    }

    async fn resume_outcome(
        mut self,
        outcome: PortableWaterfallTailOutcome,
    ) -> Result<cordis_core::service::ValuePacket, PortableWaterfallSuspensionError> {
        self.suspension
            .generation
            .validate()
            .map_err(|_| PortableWaterfallSuspensionError::StaleGeneration)?;
        self.suspension.send_tail_outcome(outcome).await?;
        let result = (&mut self.suspension.final_result)
            .await
            .unwrap_or(Err(PortableWaterfallSuspensionError::StaleGeneration));
        self.suspension.owner.wait().await;
        result
    }
}

#[cfg(feature = "experimental-foreign")]
struct ForeignPortableTaskOwner {
    state: Mutex<ForeignPortableTaskState>,
    cancelled: tokio::sync::watch::Sender<bool>,
    done: tokio::sync::watch::Sender<bool>,
}

#[cfg(feature = "experimental-foreign")]
#[derive(Default)]
struct ForeignPortableTaskState {
    cancelled: bool,
    started: bool,
    done: bool,
    cleanup: Option<EffectRegistration>,
}

#[cfg(feature = "experimental-foreign")]
impl Default for ForeignPortableTaskOwner {
    fn default() -> Self {
        let (cancelled, _) = tokio::sync::watch::channel(false);
        let (done, _) = tokio::sync::watch::channel(false);
        Self {
            state: Mutex::new(ForeignPortableTaskState::default()),
            cancelled,
            done,
        }
    }
}

#[cfg(feature = "experimental-foreign")]
impl ForeignPortableTaskOwner {
    fn install(&self, cleanup: EffectRegistration) {
        let previous = self.state.lock().cleanup.replace(cleanup);
        assert!(previous.is_none(), "portable task cleanup installed once");
    }

    fn start(self: &Arc<Self>, future: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut state = self.state.lock();
        if state.cancelled {
            return false;
        }
        state.started = true;
        let owner = Arc::clone(self);
        detach_completion(async move {
            struct FinishOnDrop<'a>(&'a ForeignPortableTaskOwner);

            impl Drop for FinishOnDrop<'_> {
                fn drop(&mut self) {
                    self.0.finish();
                }
            }

            let _finish = FinishOnDrop(&owner);
            let cancelled = owner.cancelled();
            tokio::select! {
                biased;
                _ = cancelled => {}
                _ = future => {}
            }
        });
        true
    }

    fn cancel(&self) {
        self.state.lock().cancelled = true;
        self.cancelled.send_replace(true);
    }

    async fn cancelled(&self) {
        let mut cancelled = self.cancelled.subscribe();
        while !*cancelled.borrow_and_update() {
            if cancelled.changed().await.is_err() {
                return;
            }
        }
    }

    async fn cancel_and_wait(&self) {
        self.cancel();
        self.wait().await;
    }

    fn finish(&self) {
        let mut state = self.state.lock();
        state.done = true;
        let cleanup = state.cleanup.take();

        // Publish the retained receipt before releasing terminal ownership, while
        // keeping waiters behind the owner-state lock until disarm completes.
        // This prevents either the generation barrier or a completion waiter
        // from observing an intermediate state.
        self.done.send_replace(true);
        if let Some(cleanup) = cleanup {
            let _ = cleanup.disarm();
        }
    }

    async fn wait(&self) {
        let mut done = self.done.subscribe();
        while !*done.borrow_and_update() {
            let started = self.state.lock().started;
            if !started || done.changed().await.is_err() {
                return;
            }
        }
        // `finish` holds this lock across receipt publication and journal
        // disarm, so observing completion cannot return early.
        drop(self.state.lock());
    }
}

/// Failure to suspend or resume one exact-generation portable waterfall.
#[cfg(feature = "experimental-foreign")]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PortableWaterfallSuspensionError {
    /// The issuing generation closed before the operation committed or resumed.
    #[error("foreign handle generation is stale")]
    StaleGeneration,
    /// Core rejected or failed the authoritative waterfall.
    #[error(transparent)]
    Dispatch(#[from] cordis_core::event::DispatchError),
    /// The authoritative waterfall ended without requesting its mandatory tail.
    #[error("portable waterfall ended without requesting its guest tail")]
    TailNotRequested,
}

#[cfg(all(test, feature = "experimental-foreign"))]
mod portable_waterfall_task_tests {
    use super::{
        ForeignContext, ForeignPortableTaskOwner, ForeignPortableWaterfallSuspension,
        ForeignPortableWaterfallTail, PortableWaterfallSuspensionError,
    };
    use cordis_core::Context;
    use cordis_core::service::{PortableValueNode, ValuePacket};
    use parking_lot::{Condvar, Mutex};
    use std::future::pending;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Barrier;

    struct BlockingTaskDrop {
        entered: Arc<AtomicBool>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Drop for BlockingTaskDrop {
        fn drop(&mut self) {
            self.entered.store(true, Ordering::SeqCst);
            let (released, wake) = &*self.release;
            let mut released = released.lock();
            while !*released {
                wake.wait(&mut released);
            }
        }
    }

    fn unit_packet() -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        }
    }

    fn install_cleanup(context: &ForeignContext, owner: &Arc<ForeignPortableTaskOwner>) {
        let cleanup_owner = Arc::clone(owner);
        let cleanup = context
            .effect(move || async move { cleanup_owner.cancel_and_wait().await })
            .unwrap();
        owner.install(cleanup);
    }

    async fn start_blocked_supervisor<T: Send + 'static>(
        owner: &Arc<ForeignPortableTaskOwner>,
        retained: T,
        entered: Arc<AtomicBool>,
        release: Arc<(Mutex<bool>, Condvar)>,
    ) {
        let (ready, started) = tokio::sync::oneshot::channel();
        assert!(owner.start(async move {
            let _retained = retained;
            let _blocking_drop = BlockingTaskDrop { entered, release };
            ready.send(()).unwrap();
            pending::<()>().await;
        }));
        started.await.unwrap();
    }

    fn release_blocked_supervisor(release: &Arc<(Mutex<bool>, Condvar)>) {
        let (released, wake) = &**release;
        *released.lock() = true;
        wake.notify_all();
    }

    #[tokio::test]
    async fn supervisor_panic_still_completes_and_disarms_retirement() {
        let context = ForeignContext::new(Context::new());
        let owner = Arc::new(ForeignPortableTaskOwner::default());
        install_cleanup(&context, &owner);
        assert!(owner.start(async { panic!("supervisor panic before completion") }));

        tokio::time::timeout(std::time::Duration::from_secs(2), owner.wait())
            .await
            .expect("a panicking supervisor must not strand the cleanup barrier");
        assert!(owner.state.lock().done);
        assert!(owner.state.lock().cleanup.is_none());
    }

    #[tokio::test]
    async fn published_result_does_not_count_as_joined_task_completion() {
        let owner = Arc::new(ForeignPortableTaskOwner::default());
        let (published, observed) = tokio::sync::oneshot::channel();
        let finish = Arc::new(Barrier::new(2));
        assert!(owner.start({
            let finish = finish.clone();
            async move {
                let _ = published.send(());
                finish.wait().await;
            }
        }));
        observed.await.unwrap();

        let join = tokio::spawn({
            let owner = owner.clone();
            async move { owner.wait().await }
        });
        tokio::task::yield_now().await;
        assert!(
            !join.is_finished(),
            "result publication must not release ownership"
        );
        finish.wait().await;
        join.await.unwrap();
        assert!(owner.state.lock().done);
    }

    #[tokio::test]
    async fn cancelling_one_completion_waiter_does_not_abandon_framework_owned_work() {
        let owner = Arc::new(ForeignPortableTaskOwner::default());
        let (published, observed) = tokio::sync::oneshot::channel();
        let finish = Arc::new(Barrier::new(2));
        assert!(owner.start({
            let finish = finish.clone();
            async move {
                let _ = published.send(());
                finish.wait().await;
            }
        }));
        observed.await.unwrap();

        let abandoned_waiter = tokio::spawn({
            let owner = owner.clone();
            async move { owner.wait().await }
        });
        tokio::task::yield_now().await;
        abandoned_waiter.abort();
        assert!(abandoned_waiter.await.unwrap_err().is_cancelled());

        let replacement_waiter = tokio::spawn({
            let owner = owner.clone();
            async move { owner.wait().await }
        });
        tokio::task::yield_now().await;
        assert!(
            !replacement_waiter.is_finished(),
            "caller cancellation must not detach framework-owned work"
        );
        finish.wait().await;
        replacement_waiter.await.unwrap();
        assert!(owner.state.lock().done);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closed_tail_request_waits_for_framework_completion_before_returning() {
        let context = ForeignContext::new(Context::new());
        let owner = Arc::new(ForeignPortableTaskOwner::default());
        install_cleanup(&context, &owner);
        let (tail_request, tail_request_rx) = tokio::sync::oneshot::channel();
        drop(tail_request);
        let (tail_result, _tail_result_rx) = tokio::sync::oneshot::channel();
        let (final_result, final_result_rx) = tokio::sync::oneshot::channel();
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        assert!(owner.start({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            async move {
                let _blocking_drop = BlockingTaskDrop { entered, release };
                // Closing only the tail does not cancel Core. Model a
                // short-circuiting listener publishing its authoritative result.
                final_result.send(Ok(unit_packet())).unwrap();
            }
        }));
        let suspension = ForeignPortableWaterfallSuspension {
            generation: context.generation_handle(),
            tail_request: Some(tail_request_rx),
            tail_result: Some(tail_result),
            final_result: final_result_rx,
            owner: Arc::clone(&owner),
        };

        let caller = tokio::spawn(suspension.suspend());
        while !entered.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        let finished_before_release = caller.is_finished();
        release_blocked_supervisor(&release);
        assert!(
            !finished_before_release,
            "closed tail request returned before framework completion"
        );
        let error = match caller.await.unwrap() {
            Ok(_) => panic!("closed tail request unexpectedly produced a tail"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            PortableWaterfallSuspensionError::TailNotRequested
        ));
        assert!(owner.state.lock().done);
        assert!(owner.state.lock().cleanup.is_none());
        context.validate().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_tail_send_waits_for_framework_completion_before_returning() {
        let context = ForeignContext::new(Context::new());
        let owner = Arc::new(ForeignPortableTaskOwner::default());
        install_cleanup(&context, &owner);
        let (_tail_request, tail_request_rx) = tokio::sync::oneshot::channel();
        let (tail_result, tail_result_rx) = tokio::sync::oneshot::channel();
        drop(tail_result_rx);
        let (final_result, final_result_rx) = tokio::sync::oneshot::channel();
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        start_blocked_supervisor(
            &owner,
            final_result,
            Arc::clone(&entered),
            Arc::clone(&release),
        )
        .await;
        let suspension = ForeignPortableWaterfallSuspension {
            generation: context.generation_handle(),
            tail_request: Some(tail_request_rx),
            tail_result: Some(tail_result),
            final_result: final_result_rx,
            owner: Arc::clone(&owner),
        };
        let tail = ForeignPortableWaterfallTail {
            args: unit_packet(),
            suspension,
        };

        let caller = tokio::spawn(tail.resume(Ok(unit_packet())));
        while !entered.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        assert!(
            !caller.is_finished(),
            "failed tail send returned before framework completion"
        );
        release_blocked_supervisor(&release);
        let error = caller.await.unwrap().unwrap_err();
        assert!(matches!(
            error,
            PortableWaterfallSuspensionError::TailNotRequested
        ));
        assert!(owner.state.lock().done);
        assert!(owner.state.lock().cleanup.is_none());
        context.validate().unwrap();
    }

    #[tokio::test]
    async fn cancellation_publish_between_state_check_and_await_is_observed() {
        let owner = ForeignPortableTaskOwner::default();
        let mut cancellation = owner.cancelled.subscribe();
        assert!(!*cancellation.borrow_and_update());
        owner.cancel();
        cancellation.changed().await.unwrap();
        assert!(*cancellation.borrow_and_update());
    }

    #[tokio::test]
    async fn completion_publish_between_state_check_and_await_is_observed() {
        let owner = ForeignPortableTaskOwner::default();
        let mut completion = owner.done.subscribe();
        assert!(!*completion.borrow_and_update());
        owner.done.send_replace(true);
        completion.changed().await.unwrap();
        assert!(*completion.borrow_and_update());
    }
}

/// Captured exact-generation snapshot for one portable Event registration attempt.
#[cfg(feature = "experimental-foreign")]
#[doc(hidden)]
pub struct ForeignPortableEventRegistrationAttempt {
    inner: PortableEventRegistrationAttempt,
}

#[cfg(feature = "experimental-foreign")]
impl ForeignPortableEventRegistrationAttempt {
    /// Attempt one query-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_query(
        self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableQueryEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.inner
            .on_query(contract, endpoint, options)
            .map_err(ForeignEventRegistrationError::Registration)
    }

    /// Attempt one observer-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_observer(
        self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableQueryEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.inner
            .on_observer(contract, endpoint, options)
            .map_err(ForeignEventRegistrationError::Registration)
    }

    /// Attempt one mapper-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_mapper(
        self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableQueryEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.inner
            .on_mapper(contract, endpoint, options)
            .map_err(ForeignEventRegistrationError::Registration)
    }

    /// Attempt one Around-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_around(
        self,
        contract: cordis_core::event::PortableEventContract,
        endpoint: Arc<dyn cordis_core::event::PortableAroundEndpoint>,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ForeignEventRegistrationError> {
        self.inner
            .on_around(contract, endpoint, options)
            .map_err(ForeignEventRegistrationError::Registration)
    }
}

/// Immutable source projection resolved by core for one foreign Context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignMixinProjection {
    source: String,
    key: String,
}

impl ForeignMixinProjection {
    /// Service name whose current occurrence supplies this projection.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Property read from the resolved source Service value.
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Result of exact-profile child admission through the real core Registry.
pub enum ForeignChildSpawnOutcome {
    /// The child reached live quiescence.
    Ready(FiberHandle),
    /// The first apply failed and the real Failed Fiber remains resident.
    Failed {
        /// Core-owned lifecycle handle.
        handle: FiberHandle,
        /// Framework-normalized failure retained for diagnostics.
        failure: cordis_core::lifecycle::PluginFailure,
    },
}

/// Non-authoritative metadata copied from one exact core-owned Fiber generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignFiberProjection {
    name: String,
    state: FiberState,
    fiber_id: FiberId,
    root_fiber_id: FiberId,
}

impl ForeignFiberProjection {
    /// Display name resolved by the real core Fiber.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current lifecycle state published by the real core Fiber.
    pub fn state(&self) -> FiberState {
        self.state
    }

    /// Correlation-only identity of the selected real Fiber.
    pub fn fiber_id(&self) -> &FiberId {
        &self.fiber_id
    }

    /// Correlation-only identity of the Runtime's permanent root Fiber.
    pub fn root_fiber_id(&self) -> &FiberId {
        &self.root_fiber_id
    }
}

/// Failure to create or generation-own one foreign child Fiber.
#[derive(Debug)]
#[non_exhaustive]
pub enum ForeignChildSpawnError {
    /// The issuing parent generation already closed.
    StaleGeneration,
    /// Core lifecycle admission or initial settlement failed.
    Spawn(SpawnError),
    /// The parent generation closed before child ownership committed.
    Ownership(EffectRegistrationError),
}

impl std::fmt::Display for ForeignChildSpawnError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleGeneration => formatter.write_str("foreign parent generation is stale"),
            Self::Spawn(error) => write!(formatter, "foreign child spawn failed: {error}"),
            Self::Ownership(error) => write!(formatter, "foreign child ownership failed: {error}"),
        }
    }
}

impl Error for ForeignChildSpawnError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::StaleGeneration => None,
            Self::Spawn(error) => Some(error),
            Self::Ownership(error) => Some(error),
        }
    }
}

/// Failure to use an executor-side handle through its issuing generation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ForeignHandleError {
    /// The issuing generation is closed, replaced, failed, or disposed.
    StaleGeneration,
    /// Core rejected a semantic operation while the generation was current.
    Core(String),
}

/// Structured error returned by wire-event dispatch on a [`ForeignContext`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ForeignWireDispatchError {
    /// The issuing executor generation is no longer active.
    StaleGeneration,
    /// Core rejected or failed event dispatch (e.g. `DispatchError::WireCodecUnsupported`).
    Dispatch(cordis_core::event::DispatchError),
}

impl std::fmt::Display for ForeignWireDispatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleGeneration => formatter.write_str("foreign handle generation is stale"),
            Self::Dispatch(error) => error.fmt(formatter),
        }
    }
}

impl Error for ForeignWireDispatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::StaleGeneration => None,
            Self::Dispatch(error) => Some(error),
        }
    }
}

/// Structured refusal to register one portable Event listener.
#[derive(Debug)]
#[non_exhaustive]
pub enum ForeignEventRegistrationError {
    /// The issuing executor generation was already stale before Core admission.
    StaleGeneration,
    /// Core refused the listener with its original registration classification.
    Registration(ListenerRegistrationError),
}

impl std::fmt::Display for ForeignEventRegistrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleGeneration => formatter.write_str("foreign handle generation is stale"),
            Self::Registration(error) => error.fmt(formatter),
        }
    }
}

impl Error for ForeignEventRegistrationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::StaleGeneration => None,
            Self::Registration(error) => Some(error),
        }
    }
}

impl std::fmt::Display for ForeignHandleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleGeneration => formatter.write_str("foreign handle generation is stale"),
            Self::Core(error) => write!(formatter, "Cordis operation failed: {error}"),
        }
    }
}

impl Error for ForeignHandleError {}

/// Compatibility name for failures returned by semantic foreign Context
/// operations.
pub type ForeignContextError = ForeignHandleError;

/// Structured failure from a portable Event operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PortableEventDispatchError {
    /// The issuing plugin generation no longer admits operations.
    #[error("foreign handle generation is stale")]
    StaleGeneration,
    /// Core's authoritative EventStore rejected or failed the dispatch.
    #[error(transparent)]
    Dispatch(#[from] cordis_core::event::DispatchError),
}

/// Opaque guard binding one executor-local handle to an exact Fiber generation.
///
/// It carries no Service, callback, or resource storage and grants no native
/// [`Context`] access. Concrete executor wrappers retain their own local value
/// identity and pass this guard to future core-owned semantic operations. The
/// standalone validation below does not reserve authority across a later call.
#[derive(Clone)]
pub struct ForeignGenerationHandle {
    capability: ForeignContextCapability,
}

impl ForeignGenerationHandle {
    /// Validate that the exact issuing generation still admits use at this
    /// point in time.
    pub fn validate(&self) -> Result<(), ForeignHandleError> {
        self.capability
            .validate()
            .map_err(|_| ForeignHandleError::StaleGeneration)
    }
}

/// One executor-prepared definition sealed as an ordinary Plugin input.
///
/// Only [`Plugin::prepare`] on [`ForeignPlugin`] creates this wrapper. Cordis treats it as
/// an opaque, typed [`Plugin::Input`] and does not interpret engine or package
/// details.
pub struct PreparedForeignDefinition<D> {
    definition: D,
}

impl<D: Clone> Clone for PreparedForeignDefinition<D> {
    fn clone(&self) -> Self {
        Self {
            definition: self.definition.clone(),
        }
    }
}

impl<D> PreparedForeignDefinition<D> {
    /// Borrow executor-prepared metadata needed to finish constructing the
    /// ordinary core plugin declaration before spawning it.
    pub fn executor_definition(&self) -> &D {
        &self.definition
    }
}

/// One live executor allocation owned by a Cordis Fiber generation.
pub trait ForeignInstance: Send + 'static {
    /// Executor-specific activation and close failure.
    type Error: Error + Send + 'static;

    /// Activate this instance for the current Fiber generation.
    ///
    /// The instance remains owned by the adapter across this call. Terminal
    /// close is registered before activation starts, so rollback and ordinary
    /// disposal share the existing Cordis Effect drain.
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>>;

    /// Reach terminal executor cleanup for this instance.
    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>>;

    /// Close from the owning generation's Effect drain.
    ///
    /// Executors with a domain retirement receipt must allow this cleanup to
    /// complete before that receipt, since retirement can await the drain.
    #[doc(hidden)]
    fn close_for_generation(self) -> ExecutorFuture<'static, Result<(), Self::Error>>
    where
        Self: Sized,
    {
        self.close()
    }
}

/// Language-neutral preparation and instance-allocation boundary.
pub trait PluginExecutor: Send + Sync + 'static {
    /// Source configuration accepted before lifecycle admission.
    type Config;
    /// Semantically complete executor definition retained by Cordis.
    type Definition: Clone + Send + 'static;
    /// One fresh guest allocation.
    type Instance: ForeignInstance<Error = Self::Error>;
    /// Executor preparation, allocation, activation, or close failure.
    type Error: Error + Send + 'static;

    /// Validate and prepare source configuration synchronously.
    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error>;

    /// Allocate one fresh instance for one Fiber generation.
    ///
    /// Until this future returns `Ready(Ok(instance))`, the executor retains
    /// terminal ownership of every partially allocated resource. Dropping the
    /// future is a cancellation request: it must release such resources and
    /// must not publish guest capabilities. Cordis can register
    /// [`ForeignInstance::close`] only after the instance is delivered.
    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>>;

    /// Shared retirement authority cloned by every definition for this domain.
    #[cfg(feature = "experimental-foreign")]
    fn runtime_domain(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        None
    }
}

/// Failure at the foreign Plugin's lifecycle boundary.
#[derive(Debug)]
#[non_exhaustive]
pub enum ForeignPluginError<E> {
    /// The executor failed to allocate a fresh instance.
    Instantiate(E),
    /// Cordis refused the instance's terminal-close ownership registration.
    CloseRegistration(EffectRegistrationError),
    /// An unadmitted instance failed to close after Core refused ownership.
    UnadmittedClose(E),
    /// The allocated instance failed activation.
    Activate(E),
}

impl<E: Error> std::fmt::Display for ForeignPluginError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instantiate(error) => {
                write!(formatter, "foreign instance allocation failed: {error}")
            }
            Self::CloseRegistration(error) => {
                write!(formatter, "foreign close registration failed: {error}")
            }
            Self::UnadmittedClose(error) => {
                write!(
                    formatter,
                    "foreign instance rollback after refused ownership failed: {error}"
                )
            }
            Self::Activate(error) => {
                write!(formatter, "foreign instance activation failed: {error}")
            }
        }
    }
}

impl<E: Error + 'static> Error for ForeignPluginError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Instantiate(error) | Self::UnadmittedClose(error) | Self::Activate(error) => {
                Some(error)
            }
            Self::CloseRegistration(error) => Some(error),
        }
    }
}

/// An ordinary Cordis Plugin adapter for one foreign executor.
pub struct ForeignPlugin<E: PluginExecutor> {
    name: String,
    executor: Arc<E>,
    inject: InjectSpec,
}

impl<E: PluginExecutor> ForeignPlugin<E> {
    /// Construct an adapter with no required Services.
    pub fn new(name: impl Into<String>, executor: Arc<E>) -> Self {
        Self {
            name: name.into(),
            executor,
            inject: InjectSpec::none(),
        }
    }

    /// Declare the core-owned Service dependencies for the foreign Fiber.
    #[must_use]
    pub fn with_inject(mut self, inject: InjectSpec) -> Self {
        self.inject = inject;
        self
    }
}

impl<E: PluginExecutor> Plugin for ForeignPlugin<E> {
    type Config = E::Config;
    type Input = PreparedForeignDefinition<E::Definition>;
    type PrepareError = E::Error;
    type ApplyError = ForeignPluginError<E::Error>;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.name)
    }

    fn inject(&self) -> InjectSpec {
        self.inject.clone()
    }

    #[cfg(feature = "experimental-foreign")]
    fn runtime_domain_shutdown(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        self.executor.runtime_domain()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        self.executor
            .prepare(config)
            .map(|definition| PreparedForeignDefinition { definition })
    }

    fn apply(
        &self,
        context: Context,
        input: &Self::Input,
    ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
        let executor = self.executor.clone();
        let definition = input.definition.clone();
        async move {
            let capability = capture_foreign_context(&context).map_err(|_| {
                ForeignPluginError::CloseRegistration(EffectRegistrationError::InactiveContext)
            })?;
            let fiber_handle = foreign_context_fiber_handle(&context);
            let instance = executor
                .instantiate(definition)
                .await
                .map_err(ForeignPluginError::Instantiate)?;
            // Held across `.await` during foreign instance activation and cleanup.
            #[allow(clippy::disallowed_types)]
            let slot = Arc::new(tokio::sync::Mutex::new(Some(instance)));
            // Acquire the exclusive activation guard BEFORE registering the
            // Core cleanup effect so cancellation or panic during `activate`
            // releases `guard` automatically and leaves `Some(instance)` intact
            // for Core's cleanup barrier to await and propagate `close_for_generation`.
            let mut guard = slot.clone().lock_owned().await;
            let close_owner = slot.clone();

            let registration = capability
                .effect(move || async move {
                    let instance = {
                        let mut state = close_owner.lock().await;
                        state.take()
                    };
                    match instance {
                        Some(instance) => instance.close_for_generation().await,
                        None => Ok(()),
                    }
                })
                .unwrap_or(Err(EffectRegistrationError::InactiveContext));
            if let Err(error) = registration {
                let unadmitted = guard.take().expect("no effect claimed the allocation");
                drop(guard);
                unadmitted
                    .close_for_generation()
                    .await
                    .map_err(ForeignPluginError::UnadmittedClose)?;
                return Err(ForeignPluginError::CloseRegistration(error));
            }

            let result = guard
                .as_mut()
                .expect("foreign instance remains populated while activation guard is held")
                .activate(ForeignContext {
                    capability,
                    fiber_handle,
                })
                .await
                .map_err(ForeignPluginError::Activate);
            drop(guard);
            result
        }
    }
}

/// Trait for lazily started foreign runtime domains (such as Embedded Bun).
pub trait RuntimeDomain: Send + Sync + 'static {
    /// Error returned if starting the runtime domain fails.
    type Error: Error + Send + Sync + 'static;

    /// Start the runtime domain asynchronously without blocking Tokio worker threads.
    fn start_async() -> ExecutorFuture<'static, Result<Self, Self::Error>>
    where
        Self: Sized;

    /// Optional Core shutdown hook for graceful teardown ordering.
    fn shutdown_hook(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        None
    }
}

struct LazyDomainState<D> {
    domain: Option<Arc<D>>,
}

/// Lazily initialized singleton runtime domain container (`AP-36`).
///
/// Zero runtime domains are started until the first [`DomainLease`] is acquired.
pub struct LazyRuntimeDomain<D: RuntimeDomain> {
    // Held across `.await` while starting the lazy runtime domain once.
    #[allow(clippy::disallowed_types)]
    state: Arc<tokio::sync::Mutex<LazyDomainState<D>>>,
    started: Arc<std::sync::atomic::AtomicBool>,
    leases: Arc<std::sync::atomic::AtomicUsize>,
}

impl<D: RuntimeDomain> Default for LazyRuntimeDomain<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: RuntimeDomain> LazyRuntimeDomain<D> {
    /// Create an unstarted lazy runtime domain container.
    #[must_use]
    #[allow(clippy::disallowed_types)]
    pub fn new() -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(LazyDomainState { domain: None })),
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            leases: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Return whether an underlying runtime domain instance is currently active.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.started.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Return the number of live [`DomainLease`] guards pinning this domain.
    #[must_use]
    pub fn active_leases(&self) -> usize {
        self.leases.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Acquire an RAII [`DomainLease`], starting the runtime domain asynchronously
    /// on first use.
    pub async fn acquire(&self) -> Result<DomainLease<D>, D::Error> {
        let mut guard = self.state.lock().await;
        let domain = if let Some(existing) = &guard.domain {
            Arc::clone(existing)
        } else {
            let started = Arc::new(D::start_async().await?);
            guard.domain = Some(Arc::clone(&started));
            self.started
                .store(true, std::sync::atomic::Ordering::Release);
            started
        };
        self.leases
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(DomainLease {
            domain,
            leases: Arc::clone(&self.leases),
        })
    }

    /// Detach and return the underlying domain if zero leases are active.
    pub async fn take_if_idle(&self) -> Option<Arc<D>> {
        let mut guard = self.state.lock().await;
        if self.leases.load(std::sync::atomic::Ordering::Acquire) == 0 {
            let taken = guard.domain.take();
            if taken.is_some() {
                self.started
                    .store(false, std::sync::atomic::Ordering::Release);
            }
            taken
        } else {
            None
        }
    }
}

/// RAII lease keeping a lazily initialized [`RuntimeDomain`] pinned while active.
pub struct DomainLease<D: RuntimeDomain> {
    domain: Arc<D>,
    leases: Arc<std::sync::atomic::AtomicUsize>,
}

impl<D: RuntimeDomain> DomainLease<D> {
    /// Access the underlying shared `Arc<D>`.
    #[must_use]
    pub fn domain(&self) -> &Arc<D> {
        &self.domain
    }
}

impl<D: RuntimeDomain> std::ops::Deref for DomainLease<D> {
    type Target = D;

    fn deref(&self) -> &Self::Target {
        &self.domain
    }
}

impl<D: RuntimeDomain> Drop for DomainLease<D> {
    fn drop(&mut self) {
        self.leases
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}
