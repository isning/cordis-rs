//! Event registration and dispatch over named contracts, semantic listener roles,
//! and explicit Scope routing.

use super::listener::{
    CallbackValue, ErasedAroundListener, ErasedListener, Listener, ListenerOptions,
    ListenerRegistration, NextFn,
};
use super::store::{EventContract, Hook, HookKind, HookSnap};
use super::types::{
    DispatchError, ErasedPayload, Event, EventName, EventOperation, InvocationFailure,
    ListenerRegistrationError, ListenerRegistrationId, ParallelFailures, QueryOutcome, Routing,
    panic_message,
};
use crate::context::{Context, Root};
use futures::{FutureExt, future::join_all};
use parking_lot::Mutex;
use std::error::Error;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

#[derive(Clone)]
struct ListenerObservationMeta {
    id: ListenerRegistrationId,
    event: EventName,
    contract_event: &'static str,
    role: super::ListenerRole,
    scope: crate::observation::ScopeId,
    options: ListenerOptions,
}

fn publish_listener_change(
    root: &Root,
    change: crate::observation::ListenerChange,
    meta: &ListenerObservationMeta,
) {
    root.observations.publish(
        crate::observation::RuntimeObservation::ListenerRegistration {
            change,
            listener: meta.id.clone(),
            event: meta.contract_event,
            #[cfg(feature = "experimental-foreign")]
            runtime_event: meta.event.semantic_name(),
            role: meta.role,
            scope: meta.scope.clone(),
            options: meta.options,
        },
    );
}

fn claim_hook<E: Event>(root: &Root, event: &EventName, hook: &HookSnap) -> bool {
    let (claimed, unregistered) = root.events.claim(event, &hook.id);
    if unregistered {
        let meta = ListenerObservationMeta {
            id: hook.id.clone(),
            event: event.clone(),
            contract_event: E::NAME,
            role: hook.kind.role(),
            scope: crate::observation::ScopeId::from_layer(
                &root.scope_membership,
                hook.scope.clone(),
            ),
            options: hook.options,
        };
        publish_listener_change(
            root,
            crate::observation::ListenerChange::Unregistered,
            &meta,
        );
    }
    claimed
}

fn drop_unclaimed_hooks(logger: &crate::logger::Logger, hooks: impl IntoIterator<Item = HookSnap>) {
    for hook in hooks {
        crate::contained::contain(
            "unclaimed event listener snapshot destruction",
            Some(logger),
            || drop(hook),
        );
    }
}

#[cfg(feature = "experimental-foreign")]
struct PortableDispatch {
    hooks: Vec<HookSnap>,
    wait: Option<crate::service::PortableWait>,
}

#[cfg(feature = "experimental-foreign")]
type AroundDomain = Arc<Mutex<Option<crate::service::PortableExecutionDomain>>>;

#[cfg(feature = "experimental-foreign")]
struct AroundDomainGuard {
    active: AroundDomain,
    previous: Option<crate::service::PortableExecutionDomain>,
}

#[cfg(feature = "experimental-foreign")]
impl AroundDomainGuard {
    fn enter(active: &AroundDomain, domain: crate::service::PortableExecutionDomain) -> Self {
        let previous = active.lock().replace(domain);
        Self {
            active: active.clone(),
            previous,
        }
    }
}

#[cfg(feature = "experimental-foreign")]
impl Drop for AroundDomainGuard {
    fn drop(&mut self) {
        *self.active.lock() = self.previous.take();
    }
}

#[derive(Default)]
struct UncalledWaterfallDiagnostics(Mutex<Option<Vec<String>>>);

impl UncalledWaterfallDiagnostics {
    fn begin(&self) {
        *self.0.lock() = Some(Vec::new());
    }

    fn finish(&self) -> Vec<String> {
        self.0
            .lock()
            .take()
            .expect("uncalled waterfall diagnostics collection started")
    }
}

// A Mapper failure owns its uncalled continuation. Its nested closures must
// not recursively drop multiple user callbacks under one unwind boundary.
// Other paths, including cancellation and an Around-owned Next, retain their
// ordinary Drop behavior.
struct WaterfallHook {
    hook: Option<HookSnap>,
    uncalled: Arc<UncalledWaterfallDiagnostics>,
}

impl WaterfallHook {
    fn take(&mut self) -> HookSnap {
        self.hook.take().expect("waterfall hook invoked once")
    }
}

impl Drop for WaterfallHook {
    fn drop(&mut self) {
        let Some(hook) = self.hook.take() else {
            return;
        };
        if self.uncalled.0.lock().is_some() {
            if let Err(panic) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(hook))) {
                // Consuming a user panic payload can run its destructor.
                let diagnostic = panic_message(panic);
                self.uncalled
                    .0
                    .lock()
                    .as_mut()
                    .expect("uncalled waterfall diagnostics collection remains active")
                    .push(diagnostic);
            }
        } else {
            drop(hook);
        }
    }
}

impl Context {
    fn register_hook<E: Event>(
        &self,
        event: EventName,
        contract: EventContract,
        kind: HookKind,
        options: ListenerOptions,
        generation: crate::gated::RegistrationGeneration,
    ) -> Result<ListenerRegistration, ListenerRegistrationError> {
        let fiber = self.fiber().clone();
        let store = self.root.events.clone();
        let id = super::types::fresh_listener_registration_id();
        let meta = ListenerObservationMeta {
            id: id.clone(),
            event: event.clone(),
            contract_event: E::NAME,
            role: kind.role(),
            scope: crate::observation::ScopeId::from_context(self),
            options,
        };
        let hook = Hook::new(self, kind, options, id.clone());
        #[cfg(feature = "experimental-foreign")]
        let hook = {
            let mut hook = hook;
            if let EventContract::Portable { .. } = &contract
                && let crate::gated::RegistrationGeneration::Exact(generation) = &generation
            {
                hook.portable_generation = Some(generation.clone());
            }
            hook
        };
        let mut publish = super::store::HookPublish {
            store: store.clone(),
            event: event.clone(),
            contract,
            hook: Some(hook),
        };
        let cleanup = listener_cleanup(self.root.clone(), store.clone(), meta.clone());
        // Test-only handoff before lifecycle admission. No framework lock has
        // been acquired, so a closing generation can win while this call is
        // deterministically paused.
        #[cfg(test)]
        super::store::reach_t106_probe(
            &store,
            super::store::T106ProbePoint::BeforeRegistration,
            &event,
        );
        let publication = crate::gated::push_gated_for(&fiber, generation, cleanup, &mut publish);
        let token = publication.map_err(|error| match error {
            crate::gated::GatedPublishError::PublishRefused => event.registration_mismatch(),
            crate::gated::GatedPublishError::InactiveContext => {
                ListenerRegistrationError::InactiveContext
            }
        })?;
        publish_listener_change(
            &self.root,
            crate::observation::ListenerChange::Registered,
            &meta,
        );
        // `push_gated_for` and observation publication have returned here;
        // neither the cleanup journal nor EventStore is locked while paused.
        #[cfg(test)]
        super::store::reach_t106_probe(
            &store,
            super::store::T106ProbePoint::AfterRegistration,
            &event,
        );
        let remove_store = store.clone();
        let remove_root = self.root.clone();
        let remove_meta = meta.clone();
        Ok(ListenerRegistration {
            remove: Arc::new(move |registration| {
                let removed = remove_store.remove(&event, registration);
                if removed {
                    publish_listener_change(
                        &remove_root,
                        crate::observation::ListenerChange::Unregistered,
                        &remove_meta,
                    );
                }
                removed
            }),
            id,
            cleanup: token,
            owner: Arc::downgrade(&fiber),
        })
    }

    fn publish_dispatch_completion<E: Event>(
        &self,
        _event: &EventName,
        operation: EventOperation,
        routing: crate::observation::ObservationRouting,
        outcome: super::DispatchOutcomeKind,
    ) {
        self.root
            .observations
            .publish(crate::observation::RuntimeObservation::DispatchCompleted {
                operation,
                event: E::NAME,
                #[cfg(feature = "experimental-foreign")]
                runtime_event: _event.semantic_name(),
                routing,
                outcome,
            });
    }

    fn register_listener<E, L>(
        &self,
        event: EventName,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        let kind = super::listener::into_hook::<E, L>(listener, self.clone());
        self.register_hook::<E>(
            event,
            EventContract::of::<E>(),
            kind,
            options,
            crate::gated::RegistrationGeneration::Current,
        )
    }

    /// Register one semantic listener with default options.
    pub fn on<E, L>(&self, listener: L) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.register_listener::<E, L>(
            EventName::from_static(E::NAME),
            listener,
            ListenerOptions::default(),
        )
    }

    /// Register one semantic listener with explicit options.
    pub fn on_with<E, L>(
        &self,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        self.register_listener::<E, L>(EventName::from_static(E::NAME), listener, options)
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn on_in_generation<E, L>(
        &self,
        listener: L,
        generation: &crate::fiber::GenerationId,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        L: Listener<E>,
    {
        let kind = super::listener::into_hook::<E, L>(listener, self.clone());
        self.register_hook::<E>(
            EventName::from_static(E::NAME),
            EventContract::of::<E>(),
            kind,
            ListenerOptions::default(),
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn on_dynamic_named_in_generation<E, P, PFut, PErr, A, AFut, AErr>(
        &self,
        event: String,
        plain: P,
        around_callback: A,
        options: ListenerOptions,
        generation: &crate::fiber::GenerationId,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event + 'static,
        P: Fn(Context, E::Args) -> PFut + Send + Sync + 'static,
        PFut: Future<Output = Result<Option<E::Output>, PErr>> + Send + 'static,
        PErr: Error + 'static,
        A: Fn(Context, E::Args, super::listener::Next<E>) -> AFut + Send + Sync + 'static,
        AFut: Future<Output = Result<E::Output, AErr>> + Send + 'static,
        AErr: Error + 'static,
    {
        let plain = match super::listener::into_hook::<E, _>(
            super::listener::responder(plain),
            self.clone(),
        ) {
            HookKind::Plain { callback, .. } => callback,
            _ => unreachable!("responder adapter always produces a plain hook"),
        };
        let around = match super::listener::into_hook::<E, _>(
            super::listener::around(around_callback),
            self.clone(),
        ) {
            HookKind::Around(callback) => callback,
            _ => unreachable!("around adapter always produces an around hook"),
        };
        self.register_hook::<E>(
            EventName::foreign::<E>(event),
            EventContract::of::<E>(),
            HookKind::Dynamic { plain, around },
            options,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    async fn invoke_portable_plain(
        endpoint: &dyn super::PortableQueryEndpoint,
        args: crate::service::ValuePacket,
    ) -> Result<Option<crate::service::ValuePacket>, InvocationFailure> {
        args.validate()
            .map_err(|error| super::PortableEventFailure {
                code: "invalid-packet".into(),
                message: error.to_string(),
            })
            .map_err(InvocationFailure::portable)?;
        match endpoint.invoke(args).await {
            Ok(output) => Ok(output),
            Err(super::PortableQueryFailure::Domain(error)) => {
                Err(InvocationFailure::portable(error))
            }
            Err(
                super::PortableQueryFailure::RuntimePanic(diagnostic)
                | super::PortableQueryFailure::ExecutorLifecycle(diagnostic),
            ) => Err(InvocationFailure::panic(diagnostic)),
        }
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn on_portable_query_in_generation(
        &self,
        contract: super::PortableEventContract,
        endpoint: Arc<dyn super::PortableQueryEndpoint>,
        options: ListenerOptions,
        generation: &crate::fiber::GenerationId,
    ) -> Result<ListenerRegistration, ListenerRegistrationError> {
        let callback =
            super::listener::responder(move |_context, args: crate::service::ValuePacket| {
                let endpoint = endpoint.clone();
                async move {
                    let output = Self::invoke_portable_plain(endpoint.as_ref(), args).await?;
                    if let Some(output) = &output {
                        output
                            .validate()
                            .map_err(|error| super::PortableEventFailure {
                                code: "invalid-packet".into(),
                                message: error.to_string(),
                            })
                            .map_err(InvocationFailure::portable)?;
                    }
                    Ok::<_, InvocationFailure>(output)
                }
            });
        let kind =
            super::listener::into_hook::<super::PortablePacketEvent, _>(callback, self.clone());
        self.register_hook::<super::PortablePacketEvent>(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            kind,
            options,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn on_portable_mapper_in_generation(
        &self,
        contract: super::PortableEventContract,
        endpoint: Arc<dyn super::PortableQueryEndpoint>,
        options: ListenerOptions,
        generation: &crate::fiber::GenerationId,
    ) -> Result<ListenerRegistration, ListenerRegistrationError> {
        let callback = super::listener::mapper::<super::PortablePacketEvent, _>(
            move |_context, args: crate::service::ValuePacket| {
                let endpoint = endpoint.clone();
                async move {
                    let output = Self::invoke_portable_plain(endpoint.as_ref(), args).await?;
                    if let Some(output) = &output {
                        output
                            .validate()
                            .map_err(|error| super::PortableEventFailure {
                                code: "invalid-packet".into(),
                                message: error.to_string(),
                            })
                            .map_err(InvocationFailure::portable)?;
                    }
                    output.ok_or_else(|| {
                        InvocationFailure::returned("portable Mapper returned no arguments".into())
                    })
                }
            },
        );
        let kind =
            super::listener::into_hook::<super::PortablePacketEvent, _>(callback, self.clone());
        self.register_hook::<super::PortablePacketEvent>(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            kind,
            options,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn on_portable_observer_in_generation(
        &self,
        contract: super::PortableEventContract,
        endpoint: Arc<dyn super::PortableQueryEndpoint>,
        options: ListenerOptions,
        generation: &crate::fiber::GenerationId,
    ) -> Result<ListenerRegistration, ListenerRegistrationError> {
        let callback =
            super::listener::observer(move |_context, args: crate::service::ValuePacket| {
                let endpoint = endpoint.clone();
                async move {
                    Self::invoke_portable_plain(endpoint.as_ref(), args).await?;
                    Ok::<_, InvocationFailure>(())
                }
            });
        let kind =
            super::listener::into_hook::<super::PortablePacketEvent, _>(callback, self.clone());
        self.register_hook::<super::PortablePacketEvent>(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            kind,
            options,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn on_portable_around_in_generation(
        &self,
        contract: super::PortableEventContract,
        endpoint: Arc<dyn super::PortableAroundEndpoint>,
        options: ListenerOptions,
        generation: &crate::fiber::GenerationId,
    ) -> Result<ListenerRegistration, ListenerRegistrationError> {
        let callback = super::listener::around(
            move |_context,
                  args: crate::service::ValuePacket,
                  next: super::listener::Next<super::PortablePacketEvent>| {
                let endpoint = endpoint.clone();
                async move {
                    args.validate().map_err(|error| {
                        InvocationFailure::portable(super::PortableEventFailure {
                            code: "invalid-packet".into(),
                            message: error.to_string(),
                        })
                    })?;
                    let output = match endpoint.invoke(args, super::PortableNext::new(next)).await {
                        Ok(output) => output,
                        Err(super::PortableAroundFailure::Domain(error)) => {
                            return Err(InvocationFailure::portable(error));
                        }
                        Err(super::PortableAroundFailure::Invocation(error)) => return Err(error),
                        Err(
                            super::PortableAroundFailure::RuntimePanic(diagnostic)
                            | super::PortableAroundFailure::ExecutorLifecycle(diagnostic),
                        ) => {
                            return Err(InvocationFailure::panic(diagnostic));
                        }
                    };
                    output.validate().map_err(|error| {
                        InvocationFailure::portable(super::PortableEventFailure {
                            code: "invalid-packet".into(),
                            message: error.to_string(),
                        })
                    })?;
                    Ok::<_, InvocationFailure>(output)
                }
            },
        );
        let kind =
            super::listener::into_hook::<super::PortablePacketEvent, _>(callback, self.clone());
        self.register_hook::<super::PortablePacketEvent>(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            kind,
            options,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    fn preflight<E: Event>(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
    ) -> Result<Vec<HookSnap>, DispatchError> {
        if let Routing::Scoped(scope) = routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return Err(DispatchError::ForeignScope);
        }
        self.root
            .events
            .preflight(event, &EventContract::of::<E>(), routing, operation, None)
    }

    #[cfg(feature = "internal-api")]
    fn preflight_generation<E: Event>(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
        selection: Option<&[super::ListenerRegistrationId]>,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<Vec<HookSnap>, DispatchError>, crate::context::StaleForeignGeneration> {
        if let Routing::Scoped(scope) = routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return Ok(Err(DispatchError::ForeignScope));
        }
        self.fiber
            .commit_generation_operation(generation, || {
                self.root.events.preflight(
                    event,
                    &EventContract::of::<E>(),
                    routing,
                    operation,
                    selection,
                )
            })
            .map_err(|_| crate::context::StaleForeignGeneration)
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    fn preflight_portable_generation(
        &self,
        contract: &super::PortableEventContract,
        routing: &Routing,
        operation: EventOperation,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<PortableDispatch, DispatchError>, crate::context::StaleForeignGeneration>
    {
        if let Routing::Scoped(scope) = routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return Ok(Err(DispatchError::ForeignScope));
        }
        let event = EventName::dynamic(contract.name().to_owned());
        let event_contract =
            EventContract::portable(contract.args().clone(), contract.output().clone());
        self.fiber
            .commit_generation_operation(generation, || {
                let hooks = self.root.events.preflight(
                    &event,
                    &event_contract,
                    routing,
                    operation,
                    None,
                )?;
                let wait = generation
                    .portable_domain()
                    .map(|caller| {
                        self.root.capabilities.wait_graph.reserve(
                            caller,
                            hooks.iter().filter_map(|hook| {
                                hook.portable_generation
                                    .as_ref()
                                    .and_then(crate::fiber::GenerationId::portable_domain)
                                    .cloned()
                            }),
                        )
                    })
                    .transpose();
                Ok((hooks, wait))
            })
            .map_err(|_| crate::context::StaleForeignGeneration)
            .map(|result| {
                result.and_then(|(hooks, wait)| match wait {
                    Ok(wait) => Ok(PortableDispatch { hooks, wait }),
                    Err(()) => {
                        drop_unclaimed_hooks(&self.logger(), hooks);
                        Err(DispatchError::PortableExecutionDomainReentry)
                    }
                })
            })
    }

    fn drop_uncalled_waterfall_tail<T>(&self, tail: T) {
        let logger = self.logger();
        crate::contained::contain("uncalled waterfall tail destruction", Some(&logger), || {
            drop(tail)
        });
    }

    async fn invoke_plain(
        callback: ErasedListener,
        payload: ErasedPayload,
    ) -> Result<CallbackValue, InvocationFailure> {
        Self::invoke_and_drop_callback(callback, |callback| callback(payload)).await
    }

    async fn invoke_and_drop_callback<C, F, V>(
        callback: C,
        construct: impl FnOnce(&C) -> F,
    ) -> Result<V, InvocationFailure>
    where
        F: Future<Output = Result<V, InvocationFailure>>,
    {
        let outcome = match std::panic::catch_unwind(AssertUnwindSafe(|| construct(&callback))) {
            Ok(future) => AssertUnwindSafe(future)
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| Err(InvocationFailure::panic(panic_message(panic)))),
            Err(panic) => Err(InvocationFailure::panic(panic_message(panic))),
        };
        Self::drop_callback_contained(callback, outcome)
    }

    fn drop_callback_contained<T, V>(
        callback: T,
        outcome: Result<V, InvocationFailure>,
    ) -> Result<V, InvocationFailure> {
        match std::panic::catch_unwind(AssertUnwindSafe(|| drop(callback))) {
            Ok(()) => outcome,
            Err(panic) => {
                let mut diagnostic = panic_message(panic);
                match outcome {
                    Ok(value) => {
                        // Callback destruction has already failed this invocation.
                        // Its successful output cannot be delivered; discard a
                        // user-owned value under a separate unwind boundary.
                        if let Err(secondary) =
                            std::panic::catch_unwind(AssertUnwindSafe(|| drop(value)))
                        {
                            diagnostic.push_str("; listener output destruction panicked: ");
                            diagnostic.push_str(&panic_message(secondary));
                        }
                        Err(InvocationFailure::panic(diagnostic))
                    }
                    Err(mut failure) => {
                        failure
                            .diagnostic
                            .push_str("; listener destruction panicked: ");
                        failure.diagnostic.push_str(&diagnostic);
                        Err(failure)
                    }
                }
            }
        }
    }

    async fn invoke_listener(
        callback: ErasedListener,
        payload: ErasedPayload,
        registration: ListenerRegistrationId,
    ) -> Result<CallbackValue, InvocationFailure> {
        Self::invoke_plain(callback, payload)
            .await
            .map_err(|failure| failure.correlate(registration))
    }

    async fn invoke_around(
        callback: ErasedAroundListener,
        payload: ErasedPayload,
        next: NextFn,
    ) -> Result<ErasedPayload, InvocationFailure> {
        Self::invoke_and_drop_callback(callback, |callback| callback(payload, next)).await
    }

    /// Deliver an ordered notification using explicit routing.
    async fn emit_inner<E>(
        &self,
        event: &EventName,
        hooks: Vec<HookSnap>,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let mut hooks = hooks.into_iter();
        let logger = self.logger();
        while let Some(hook) = hooks.next() {
            if !claim_hook::<E>(&self.root, event, &hook) {
                drop_unclaimed_hooks(&logger, std::iter::once(hook));
                continue;
            }
            let registration = hook.id;
            let callback = match hook.kind {
                HookKind::Plain { callback, .. } => callback,
                #[cfg(feature = "experimental-foreign")]
                HookKind::Dynamic { plain, .. } => plain,
                HookKind::Around(_) => unreachable!("preflight excludes Around from emit"),
            };
            if let Err(failure) =
                Self::invoke_listener(callback, Box::new(args.clone()), registration).await
            {
                drop_unclaimed_hooks(&logger, hooks);
                return Err(DispatchError::Invocation(failure));
            }
        }
        Ok(())
    }

    /// Deliver a parallel notification using explicit routing.
    async fn emit_parallel_inner<E>(
        &self,
        event: &EventName,
        hooks: Vec<HookSnap>,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let logger = self.logger();
        let mut claimed = Vec::new();
        for hook in hooks {
            if claim_hook::<E>(&self.root, event, &hook) {
                claimed.push(hook);
            } else {
                drop_unclaimed_hooks(&logger, std::iter::once(hook));
            }
        }

        let invocations = claimed.into_iter().map(|hook| {
            let registration = hook.id;
            let callback = match hook.kind {
                HookKind::Plain { callback, .. } => callback,
                #[cfg(feature = "experimental-foreign")]
                HookKind::Dynamic { plain, .. } => plain,
                HookKind::Around(_) => {
                    unreachable!("preflight excludes Around from emit_parallel")
                }
            };
            Self::invoke_listener(callback, Box::new(args.clone()), registration)
        });
        let failures = join_all(invocations)
            .await
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(DispatchError::Parallel(ParallelFailures::new(failures)))
        }
    }

    /// Query selected Observer/Responder registrations for the first answer.
    async fn query_inner<E>(
        &self,
        event: &EventName,
        hooks: Vec<HookSnap>,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let mut hooks = hooks.into_iter();
        let logger = self.logger();
        while let Some(hook) = hooks.next() {
            if !claim_hook::<E>(&self.root, event, &hook) {
                drop_unclaimed_hooks(&logger, std::iter::once(hook));
                continue;
            }
            let registration = hook.id;
            let (callback, role) = match hook.kind {
                HookKind::Plain { callback, role } => (callback, role),
                #[cfg(feature = "experimental-foreign")]
                HookKind::Dynamic { plain, .. } => (plain, super::ListenerRole::Responder),
                HookKind::Around(_) => unreachable!("preflight excludes Around from query"),
            };
            let value =
                match Self::invoke_listener(callback, Box::new(args.clone()), registration).await {
                    Ok(value) => value,
                    Err(failure) => {
                        drop_unclaimed_hooks(&logger, hooks);
                        return Err(DispatchError::Invocation(failure));
                    }
                };
            match (role, value) {
                (super::ListenerRole::Observer, CallbackValue::Observer) => {}
                (super::ListenerRole::Responder, CallbackValue::Responder(None)) => {}
                (super::ListenerRole::Responder, CallbackValue::Responder(Some(output))) => {
                    let output = *output
                        .downcast::<E::Output>()
                        .expect("Event contract guarantees Responder output type");
                    drop_unclaimed_hooks(&logger, hooks);
                    return Ok(QueryOutcome::Answer(output));
                }
                _ => unreachable!("semantic adapter role determines callback value"),
            }
        }
        Ok(QueryOutcome::Miss)
    }

    /// Run an owned Mapper/Around waterfall using explicit routing.
    async fn waterfall_inner<E, F, Fut, Err>(
        &self,
        event: &EventName,
        hooks: Vec<HookSnap>,
        args: E::Args,
        tail: F,
        map_tail_error: fn(Err) -> InvocationFailure,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let tail = NextFn(Box::new(move |payload| {
            let args = *payload
                .downcast::<E::Args>()
                .expect("Event contract guarantees waterfall tail Args type");
            let future = std::panic::catch_unwind(AssertUnwindSafe(|| tail(args)))
                .map_err(|panic| InvocationFailure::panic(panic_message(panic)));
            Box::pin(async move {
                let future = future?;
                let result = AssertUnwindSafe(future)
                    .catch_unwind()
                    .await
                    .map_err(|panic| InvocationFailure::panic(panic_message(panic)))?;
                match result {
                    Ok(output) => Ok(Box::new(output) as ErasedPayload),
                    Err(error) => {
                        std::panic::catch_unwind(AssertUnwindSafe(|| map_tail_error(error)))
                            .map_err(|panic| InvocationFailure::panic(panic_message(panic)))
                            .and_then(Err)
                    }
                }
            })
        }));

        #[cfg(feature = "experimental-foreign")]
        let active_around: Option<AroundDomain> = hooks
            .iter()
            .any(|hook| hook.portable_generation.is_some())
            .then(|| Arc::new(Mutex::new(None)));
        let uncalled = Arc::new(UncalledWaterfallDiagnostics::default());
        let mut next = tail;
        for hook in hooks.into_iter().rev() {
            #[cfg(feature = "experimental-foreign")]
            let active_around = active_around.clone();
            let downstream = next;
            let root = self.root.clone();
            let event = event.clone();
            let logger = self.logger();
            let mut hook = WaterfallHook {
                hook: Some(hook),
                uncalled: uncalled.clone(),
            };
            let uncalled = uncalled.clone();
            next = NextFn(Box::new(move |payload| {
                Box::pin(async move {
                    let hook = hook.take();
                    #[cfg(feature = "experimental-foreign")]
                    let target = hook
                        .portable_generation
                        .as_ref()
                        .and_then(crate::fiber::GenerationId::portable_domain);
                    #[cfg(feature = "experimental-foreign")]
                    let _wait = if let (Some(target), Some(active)) = (target, &active_around) {
                        let caller = active.lock().clone();
                        match caller
                            .as_ref()
                            .map(|caller| {
                                root.capabilities
                                    .wait_graph
                                    .reserve(caller, [target.clone()])
                            })
                            .transpose()
                        {
                            Ok(wait) => wait,
                            Err(()) => {
                                let error =
                                    InvocationFailure::portable(super::PortableEventFailure {
                                        code: "execution-domain-reentry-unsupported".into(),
                                        message: DispatchError::PortableExecutionDomainReentry
                                            .to_string(),
                                    })
                                    .correlate(hook.id.clone());
                                drop_unclaimed_hooks(&logger, std::iter::once(hook));
                                return Err(error);
                            }
                        }
                    } else {
                        None
                    };
                    if !claim_hook::<E>(&root, &event, &hook) {
                        drop_unclaimed_hooks(&logger, std::iter::once(hook));
                        return downstream.call(payload).await;
                    }
                    let registration = hook.id.clone();
                    match hook.kind {
                        HookKind::Plain { callback, role } => {
                            debug_assert_eq!(role, super::ListenerRole::Mapper);
                            match Context::invoke_plain(callback, payload)
                                .await
                                .map_err(|failure| failure.correlate(registration))
                            {
                                Ok(CallbackValue::Mapper(mapped)) => downstream.call(mapped).await,
                                Ok(_) => unreachable!("Mapper adapter returns a mapped payload"),
                                Err(mut failure) => {
                                    // A failed Mapper leaves the continuation uncalled.
                                    // Contain each listener snapshot separately, then
                                    // catch destruction of the remaining tail.
                                    uncalled.begin();
                                    let tail_panic =
                                        std::panic::catch_unwind(AssertUnwindSafe(|| {
                                            drop(downstream)
                                        }))
                                        .err();
                                    for diagnostic in uncalled
                                        .finish()
                                        .into_iter()
                                        .chain(tail_panic.map(panic_message))
                                    {
                                        failure.diagnostic.push_str(
                                            "; uncalled waterfall continuation destruction panicked: ",
                                        );
                                        failure.diagnostic.push_str(&diagnostic);
                                    }
                                    Err(failure)
                                }
                            }
                        }
                        HookKind::Around(callback) => {
                            #[cfg(feature = "experimental-foreign")]
                            let _around_domain =
                                active_around.as_ref().zip(target).map(|(active, target)| {
                                    AroundDomainGuard::enter(active, target.clone())
                                });
                            Context::invoke_around(callback, payload, downstream)
                                .await
                                .map_err(|failure| failure.correlate(registration))
                        }
                        #[cfg(feature = "experimental-foreign")]
                        HookKind::Dynamic { around, .. } => {
                            Context::invoke_around(around, payload, downstream)
                                .await
                                .map_err(|failure| failure.correlate(registration))
                        }
                    }
                })
            }));
        }

        let output = next
            .call(Box::new(args))
            .await
            .map_err(DispatchError::Invocation)?;
        Ok(*output
            .downcast::<E::Output>()
            .expect("Event contract guarantees waterfall output type"))
    }

    /// Deliver an ordered notification using explicit routing.
    pub async fn emit<E>(&self, routing: Routing, args: E::Args) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.emit_with_name::<E>(EventName::from_static(E::NAME), routing, args)
            .await
    }

    async fn emit_with_name<E>(
        &self,
        event: EventName,
        routing: Routing,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let result = match self.preflight::<E>(&event, &routing, EventOperation::Emit) {
            Ok(hooks) => self.emit_inner::<E>(&event, hooks, args).await,
            Err(error) => Err(error),
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::Emit,
            observed_routing,
            if result.is_ok() {
                super::DispatchOutcomeKind::Completed
            } else {
                super::DispatchOutcomeKind::Failed
            },
        );
        result
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn named_emit_candidate<E: Event>(
        &self,
        event: String,
        epoch: Option<u32>,
        index: usize,
        generation: &crate::fiber::GenerationId,
    ) -> Result<
        Option<(u32, usize, super::ListenerRegistrationId)>,
        crate::context::StaleForeignGeneration,
    > {
        self.fiber
            .commit_generation_operation(generation, || {
                self.root.events.emit_candidate(
                    &EventName::foreign::<E>(event),
                    &EventContract::of::<E>(),
                    epoch,
                    index,
                )
            })
            .map_err(|_| crate::context::StaleForeignGeneration)
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn named_listener_is_registered<E: Event>(
        &self,
        event: String,
        listener: &super::ListenerRegistrationId,
        generation: &crate::fiber::GenerationId,
    ) -> Result<bool, crate::context::StaleForeignGeneration> {
        let name = EventName::foreign::<E>(event);
        self.fiber
            .commit_generation_operation(generation, || {
                self.root
                    .events
                    .contains_listener(&name, &EventContract::of::<E>(), listener)
            })
            .map_err(|_| crate::context::StaleForeignGeneration)
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) async fn emit_named_in_generation<E>(
        &self,
        event: String,
        args: E::Args,
        selected: Option<&[super::ListenerRegistrationId]>,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<(), DispatchError>, crate::context::StaleForeignGeneration>
    where
        E: Event,
        E::Args: Clone,
    {
        let event = EventName::foreign::<E>(event);
        let routing = Routing::Unscoped;
        #[cfg(test)]
        if selected.is_some() {
            super::store::reach_t106_probe(
                &self.root.events,
                super::store::T106ProbePoint::BeforeFilteredEmit,
                &event,
            );
        }
        let hooks = self.preflight_generation::<E>(
            &event,
            &routing,
            EventOperation::Emit,
            selected,
            generation,
        )?;
        let result = match hooks {
            Ok(hooks) => self.emit_inner::<E>(&event, hooks, args).await,
            Err(error) => Err(error),
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::Emit,
            crate::observation::ObservationRouting::from_routing(&routing),
            if result.is_ok() {
                super::DispatchOutcomeKind::Completed
            } else {
                super::DispatchOutcomeKind::Failed
            },
        );
        Ok(result)
    }

    /// Deliver a parallel notification using explicit routing.
    pub async fn emit_parallel<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.emit_parallel_with_name::<E>(EventName::from_static(E::NAME), routing, args)
            .await
    }

    async fn emit_parallel_with_name<E>(
        &self,
        event: EventName,
        routing: Routing,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let result = match self.preflight::<E>(&event, &routing, EventOperation::EmitParallel) {
            Ok(hooks) => self.emit_parallel_inner::<E>(&event, hooks, args).await,
            Err(error) => Err(error),
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::EmitParallel,
            observed_routing,
            if result.is_ok() {
                super::DispatchOutcomeKind::Completed
            } else {
                super::DispatchOutcomeKind::Failed
            },
        );
        result
    }

    /// Query selected Observer/Responder registrations for the first answer.
    pub async fn query<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        self.query_with_name::<E>(EventName::from_static(E::NAME), routing, args)
            .await
    }

    async fn query_with_name<E>(
        &self,
        event: EventName,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let result = match self.preflight::<E>(&event, &routing, EventOperation::Query) {
            Ok(hooks) => self.query_inner::<E>(&event, hooks, args).await,
            Err(error) => Err(error),
        };
        let outcome = match &result {
            Ok(QueryOutcome::Answer(_)) => super::DispatchOutcomeKind::Answered,
            Ok(QueryOutcome::Miss) => super::DispatchOutcomeKind::Missed,
            Err(_) => super::DispatchOutcomeKind::Failed,
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::Query,
            observed_routing,
            outcome,
        );
        result
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn query_in_generation<E>(
        &self,
        event: EventName,
        routing: Routing,
        args: E::Args,
        generation: &crate::fiber::GenerationId,
    ) -> Result<
        Result<QueryOutcome<E::Output>, DispatchError>,
        crate::context::StaleForeignGeneration,
    >
    where
        E: Event,
        E::Args: Clone,
    {
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let hooks = self.preflight_generation::<E>(
            &event,
            &routing,
            EventOperation::Query,
            None,
            generation,
        )?;
        let result = match hooks {
            Ok(hooks) => self.query_inner::<E>(&event, hooks, args).await,
            Err(error) => Err(error),
        };
        let outcome = match &result {
            Ok(QueryOutcome::Answer(_)) => super::DispatchOutcomeKind::Answered,
            Ok(QueryOutcome::Miss) => super::DispatchOutcomeKind::Missed,
            Err(_) => super::DispatchOutcomeKind::Failed,
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::Query,
            observed_routing,
            outcome,
        );
        Ok(result)
    }

    /// Run an owned Mapper/Around waterfall using explicit routing.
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
        Err: Error + 'static,
    {
        self.waterfall_with_name::<E, F, Fut, Err>(
            EventName::from_static(E::NAME),
            routing,
            args,
            tail,
        )
        .await
    }

    async fn waterfall_with_name<E, F, Fut, Err>(
        &self,
        event: EventName,
        routing: Routing,
        args: E::Args,
        tail: F,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let result = match self.preflight::<E>(&event, &routing, EventOperation::Waterfall) {
            Ok(hooks) => {
                self.waterfall_inner::<E, F, Fut, Err>(&event, hooks, args, tail, |error| {
                    InvocationFailure::returned(error.to_string())
                })
                .await
            }
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                Err(error)
            }
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::Waterfall,
            observed_routing,
            if result.is_ok() {
                super::DispatchOutcomeKind::Completed
            } else {
                super::DispatchOutcomeKind::Failed
            },
        );
        result
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn waterfall_in_generation<E, F, Fut, Err>(
        &self,
        event: EventName,
        routing: Routing,
        args: E::Args,
        tail: F,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<E::Output, DispatchError>, crate::context::StaleForeignGeneration>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let hooks = match self.preflight_generation::<E>(
            &event,
            &routing,
            EventOperation::Waterfall,
            None,
            generation,
        ) {
            Ok(hooks) => hooks,
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                return Err(error);
            }
        };
        let result = match hooks {
            Ok(hooks) => {
                self.waterfall_inner::<E, F, Fut, Err>(&event, hooks, args, tail, |error| {
                    InvocationFailure::returned(error.to_string())
                })
                .await
            }
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                Err(error)
            }
        };
        self.publish_dispatch_completion::<E>(
            &event,
            EventOperation::Waterfall,
            observed_routing,
            if result.is_ok() {
                super::DispatchOutcomeKind::Completed
            } else {
                super::DispatchOutcomeKind::Failed
            },
        );
        Ok(result)
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) async fn query_portable_in_generation(
        &self,
        contract: super::PortableEventContract,
        routing: Routing,
        args: crate::service::ValuePacket,
        generation: &crate::fiber::GenerationId,
    ) -> Result<
        Result<QueryOutcome<crate::service::ValuePacket>, DispatchError>,
        crate::context::StaleForeignGeneration,
    > {
        if let Err(error) = args.validate() {
            return Ok(Err(DispatchError::InvalidPortablePacket {
                diagnostic: error.to_string(),
            }));
        }
        let event = EventName::dynamic(contract.name().to_owned());
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let hooks = self.preflight_portable_generation(
            &contract,
            &routing,
            EventOperation::Query,
            generation,
        )?;
        let result = match hooks {
            Ok(PortableDispatch { hooks, wait: _wait }) => {
                self.query_inner::<super::PortablePacketEvent>(&event, hooks, args)
                    .await
            }
            Err(error) => Err(error),
        };
        let outcome = match &result {
            Ok(QueryOutcome::Answer(_)) => super::DispatchOutcomeKind::Answered,
            Ok(QueryOutcome::Miss) => super::DispatchOutcomeKind::Missed,
            Err(_) => super::DispatchOutcomeKind::Failed,
        };
        self.publish_dispatch_completion::<super::PortablePacketEvent>(
            &event,
            EventOperation::Query,
            observed_routing,
            outcome,
        );
        Ok(result)
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) async fn waterfall_portable_in_generation<F, Fut>(
        &self,
        contract: super::PortableEventContract,
        routing: Routing,
        args: crate::service::ValuePacket,
        tail: F,
        generation: &crate::fiber::GenerationId,
    ) -> Result<
        Result<crate::service::ValuePacket, DispatchError>,
        crate::context::StaleForeignGeneration,
    >
    where
        F: FnOnce(crate::service::ValuePacket) -> Fut + Send + 'static,
        Fut: Future<Output = Result<crate::service::ValuePacket, super::PortableAroundFailure>>
            + Send
            + 'static,
    {
        if let Err(error) = args.validate() {
            self.drop_uncalled_waterfall_tail(tail);
            return Ok(Err(DispatchError::InvalidPortablePacket {
                diagnostic: error.to_string(),
            }));
        }
        let event = EventName::dynamic(contract.name().to_owned());
        let observed_routing = crate::observation::ObservationRouting::from_routing(&routing);
        let hooks = match self.preflight_portable_generation(
            &contract,
            &routing,
            EventOperation::Waterfall,
            generation,
        ) {
            Ok(hooks) => hooks,
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                return Err(error);
            }
        };
        let result = match hooks {
            Ok(PortableDispatch { hooks, wait: _wait }) => {
                self.waterfall_inner::<super::PortablePacketEvent, _, _, _>(
                    &event,
                    hooks,
                    args,
                    tail,
                    |failure| match failure {
                        super::PortableAroundFailure::Domain(failure) => {
                            InvocationFailure::portable(failure)
                        }
                        super::PortableAroundFailure::Invocation(failure) => failure,
                        super::PortableAroundFailure::RuntimePanic(diagnostic) => {
                            InvocationFailure::panic(diagnostic)
                        }
                        super::PortableAroundFailure::ExecutorLifecycle(diagnostic) => {
                            InvocationFailure::panic(diagnostic)
                        }
                    },
                )
                .await
            }
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                Err(error)
            }
        };
        self.publish_dispatch_completion::<super::PortablePacketEvent>(
            &event,
            EventOperation::Waterfall,
            observed_routing,
            if result.is_ok() {
                super::DispatchOutcomeKind::Completed
            } else {
                super::DispatchOutcomeKind::Failed
            },
        );
        Ok(result)
    }

    /// Run a waterfall whose mandatory tail performs one query with the same routing.
    ///
    /// The resolver receives the complete query result, including dispatch failure,
    /// and its own failure is treated as framework-tail failure by the surrounding
    /// waterfall.
    pub async fn waterfall_query<E, Q, R, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        resolver: R,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        Q: Event<Args = E::Args, Output = E::Output>,
        E::Args: Clone,
        R: FnOnce(Result<QueryOutcome<E::Output>, DispatchError>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let query_ctx = self.clone();
        let query_routing = routing.clone();
        self.waterfall::<E, _, _, Err>(routing, args, move |query_args| async move {
            let query = query_ctx.query::<Q>(query_routing, query_args).await;
            resolver(query).await
        })
        .await
    }
}

fn listener_cleanup(
    root: Arc<Root>,
    store: Arc<super::store::EventStore>,
    meta: ListenerObservationMeta,
) -> crate::effect::Cleanup {
    crate::effect::sync_cleanup(move || {
        if store.remove(&meta.event, &meta.id) {
            publish_listener_change(
                &root,
                crate::observation::ListenerChange::Unregistered,
                &meta,
            );
        }
    })
}

#[cfg(test)]
mod t106_overlap_tests {
    use super::super::store::{T106ProbePoint, install_t106_probe};
    use crate::event::{Event, ListenerRegistrationError, Routing, observer_sync};
    use crate::{Context, Plugin, PreparedPlugin};
    use parking_lot::Mutex;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct T106Event;

    impl Event for T106Event {
        const NAME: &'static str = "cordis/t106-overlap";
        type Args = ();
        type Output = ();
    }

    struct CaptureContext(Arc<Mutex<Option<Context>>>);

    impl Plugin for CaptureContext {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, ctx: Context, _input: &()) -> Result<(), Infallible> {
            self.0.lock().replace(ctx);
            Ok(())
        }
    }

    struct DropCount(Arc<AtomicUsize>);

    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn fixture() -> (Context, crate::FiberHandle, Context) {
        let root = Context::new();
        let captured = Arc::new(Mutex::new(None));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureContext(captured.clone()),
                (),
            ))
            .await
            .unwrap();
        let child = captured.lock().take().expect("plugin captured its Context");
        (root, fiber, child)
    }

    #[cfg(feature = "experimental-foreign")]
    #[tokio::test]
    async fn stale_portable_waterfall_contains_uncalled_tail_destruction() {
        use crate::event::PortableEventContract;
        use crate::service::{PortableContract, PortableValueNode, ValuePacket};

        struct PanicOnDrop;

        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("uncalled portable tail dropped");
            }
        }

        let (_root, fiber, child) = fixture().await;
        let stale = child.fiber().capture_generation().unwrap();
        let capability = crate::context::ForeignContextCapability::capture(&child).unwrap();
        fiber.restart().await.unwrap();
        let packet =
            PortableContract::new("cordis.test", "event", "packet", "1.0.0", [0; 32]).unwrap();
        let contract =
            PortableEventContract::new("stale-waterfall", packet.clone(), packet).unwrap();
        let capture = PanicOnDrop;
        let result = child
            .waterfall_portable_in_generation(
                contract.clone(),
                Routing::Unscoped,
                ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                },
                move |_| {
                    drop(capture);
                    async { unreachable!("a stale generation must not run the tail") }
                },
                &stale,
            )
            .await;
        assert!(result.is_err());

        let capture = PanicOnDrop;
        let result = capability
            .waterfall_portable(
                contract,
                Routing::Unscoped,
                ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                },
                move |_| {
                    drop(capture);
                    async { unreachable!("a stale capability must not run the tail") }
                },
            )
            .await;
        assert!(result.is_err());

        let capture = PanicOnDrop;
        let result = capability
            .waterfall_named::<T106Event, _, _, Infallible>(
                "stale-waterfall".to_owned(),
                Routing::Unscoped,
                (),
                move |()| {
                    drop(capture);
                    async { unreachable!("a stale capability must not run the tail") }
                },
            )
            .await;
        assert!(result.is_err());
    }

    #[cfg(all(feature = "experimental-foreign", feature = "internal-api"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn filtered_emit_refuses_replaced_generation_at_admission() {
        use crate::event::ListenerOptions;

        let (root, fiber, child) = fixture().await;
        let event = "cordis/t106-filtered-overlap";
        let generation = child.fiber().capture_generation().unwrap();
        let register = |generation: &crate::fiber::GenerationId| {
            child
                .on_dynamic_named_in_generation::<T106Event, _, _, _, _, _, _>(
                    event.into(),
                    |_, ()| async { Ok::<_, Infallible>(None) },
                    |_, (), _| async { Ok::<_, Infallible>(()) },
                    ListenerOptions::default(),
                    generation,
                )
                .unwrap()
        };
        let old = register(&generation);
        let (_, _, selected) = child
            .named_emit_candidate::<T106Event>(event.into(), None, 0, &generation)
            .unwrap()
            .unwrap();
        assert_eq!(selected, old.correlation_id());

        let mut probe =
            install_t106_probe(&root.root.events, T106ProbePoint::BeforeFilteredEmit, event);
        let emit = {
            let child = child.clone();
            tokio::spawn(async move {
                child
                    .emit_named_in_generation::<T106Event>(
                        event.into(),
                        (),
                        Some(&[selected]),
                        &generation,
                    )
                    .await
            })
        };
        probe.entered().await;
        fiber.restart().await.unwrap();
        let replacement_generation = child.fiber().capture_generation().unwrap();
        let replacement = register(&replacement_generation);
        probe.release();
        assert!(emit.await.unwrap().is_err());
        let (_, _, current) = child
            .named_emit_candidate::<T106Event>(event.into(), None, 0, &replacement_generation)
            .unwrap()
            .unwrap();
        assert_eq!(current, replacement.correlation_id());
    }

    fn register(
        ctx: &Context,
        hits: Arc<AtomicUsize>,
        drops: Arc<AtomicUsize>,
    ) -> Result<crate::event::ListenerRegistration, ListenerRegistrationError> {
        let capture = DropCount(drops);
        ctx.on::<T106Event, _>(observer_sync(move |_, _| {
            let _capture = &capture;
            hits.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        }))
    }

    async fn assert_no_callback(root: &Context, hits: &AtomicUsize) {
        root.emit::<T106Event>(Routing::Unscoped, ()).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    fn assert_fiber_absent(root: &Context, id: &crate::FiberId) {
        assert!(
            root.root
                .registry
                .snapshot_fibers()
                .iter()
                .all(|fiber| fiber.id() != id),
            "disposed T106 fixture Fiber remained resident"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn removal_and_cleanup_overlap_at_the_committed_store_boundary() {
        // Manual removal has committed in EventStore but still owns the Hook
        // when generation cleanup concurrently drains its journal entry.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let registration = register(&child, hits.clone(), drops.clone()).unwrap();
        let fiber_id = fiber.id();
        let mut probe = install_t106_probe(
            &root.root.events,
            T106ProbePoint::AfterRemoval,
            T106Event::NAME,
        );
        let removal = tokio::task::spawn_blocking(move || registration.remove());
        probe.entered().await;
        let disposal = tokio::spawn(async move { fiber.dispose().await });
        disposal.await.unwrap().unwrap();
        assert_fiber_absent(&root, &fiber_id);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "paused remover still owns Hook"
        );
        probe.release();
        assert!(removal.await.unwrap());
        drop(probe);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_no_callback(&root, &hits).await;
        println!("T106 overlap manual-remove-paused cleanup-observed");

        // Generation cleanup has committed removal but still owns the Hook;
        // manual removal overlaps and must observe the exact occurrence gone.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let registration = register(&child, hits.clone(), drops.clone()).unwrap();
        let fiber_id = fiber.id();
        let mut probe = install_t106_probe(
            &root.root.events,
            T106ProbePoint::AfterRemoval,
            T106Event::NAME,
        );
        let disposal = tokio::spawn(async move { fiber.dispose().await });
        probe.entered().await;
        assert!(!registration.remove());
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "paused cleanup still owns Hook"
        );
        probe.release();
        disposal.await.unwrap().unwrap();
        assert_fiber_absent(&root, &fiber_id);
        drop(probe);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_no_callback(&root, &hits).await;
        println!("T106 overlap cleanup-paused manual-remove-refused");
        println!("T106 overlap removal terminal cleanup=1 stale_callbacks=0 owned_fibers=0");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn registration_and_close_overlap_around_gated_admission() {
        // Registration fully commits, then pauses outside all framework locks.
        // Closing the generation concurrently must drain that occurrence before
        // the caller receives its registration control.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut probe = install_t106_probe(
            &root.root.events,
            T106ProbePoint::AfterRegistration,
            T106Event::NAME,
        );
        let fiber_id = fiber.id();
        let registration = {
            let child = child.clone();
            let hits = hits.clone();
            let drops = drops.clone();
            tokio::task::spawn_blocking(move || register(&child, hits, drops))
        };
        probe.entered().await;
        let disposal = tokio::spawn(async move { fiber.dispose().await });
        disposal.await.unwrap().unwrap();
        assert_fiber_absent(&root, &fiber_id);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        probe.release();
        let registration = registration.await.unwrap().unwrap();
        drop(probe);
        assert!(!registration.remove());
        assert_no_callback(&root, &hits).await;
        println!("T106 overlap registration-committed close-observed");

        // Registration pauses before gated admission. Closing wins while the
        // caller remains live; resumption must refuse without publication.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut probe = install_t106_probe(
            &root.root.events,
            T106ProbePoint::BeforeRegistration,
            T106Event::NAME,
        );
        let (_unrelated_root, unrelated_fiber, unrelated_child) = fixture().await;
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                register(&unrelated_child, Arc::default(), Arc::default())
            }),
        )
        .await
        .expect("another Runtime's registration must not enter this probe")
        .unwrap()
        .unwrap();
        unrelated_fiber.dispose().await.unwrap();
        let fiber_id = fiber.id();
        let registration = {
            let child = child.clone();
            let hits = hits.clone();
            let drops = drops.clone();
            tokio::task::spawn_blocking(move || register(&child, hits, drops))
        };
        probe.entered().await;
        let disposal = tokio::spawn(async move { fiber.dispose().await });
        disposal.await.unwrap().unwrap();
        assert_fiber_absent(&root, &fiber_id);
        probe.release();
        assert!(matches!(
            registration.await.unwrap(),
            Err(ListenerRegistrationError::InactiveContext)
        ));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_no_callback(&root, &hits).await;
        println!("T106 overlap close-committed registration-refused");
        println!("T106 overlap registration terminal cleanup=1 stale_callbacks=0 owned_fibers=0");
    }
}
