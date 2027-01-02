//! Event registration and dispatch over named contracts, semantic listener roles,
//! and explicit Scope routing.

use super::listener::{
    CallbackValue, ChainError, Listener, ListenerOptions, ListenerRegistration, NextFn,
};
use super::store::{
    ClaimedUnregistration, EventContract, HookEntry, HookKind, HookLane, HookSlice, PreflightLane,
    PreflightQuery, PreflightSnapshot,
};
use super::types::{
    DispatchError, ErasedPayload, Event, EventName, EventOperation, InvocationFailure,
    ListenerRegistrationError, ListenerRegistrationId, OpaqueWirePayload, ParallelFailures,
    QueryOutcome, Routing, WireEvent, WireTranscoder, panic_message,
};
use crate::context::{Context, Root};
use futures::{FutureExt, future::join_all};
use parking_lot::Mutex;
use std::error::Error;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Weak};

#[derive(Clone)]
struct ListenerObservationMeta {
    id: ListenerRegistrationId,
    event: EventName,
    role: super::ListenerRole,
    scope: crate::observation::ScopeId,
    options: ListenerOptions,
}

fn publish_listener_change(
    observations: &crate::observation::ObservationHub,
    change: crate::observation::ListenerChange,
    meta: &ListenerObservationMeta,
) {
    if !observations.has_observers() {
        return;
    }
    observations.publish(
        crate::observation::RuntimeObservation::ListenerRegistration {
            change,
            listener: meta.id.clone(),
            event: meta.event.semantic_name(),
            role: meta.role,
            scope: meta.scope.clone(),
            options: meta.options,
        },
    );
}

fn claim_entry(root: &Root, event: &EventName, entry: &HookEntry) -> bool {
    let (claimed, unregistration) = root.events.claim_entry(event, entry);
    if !matches!(unregistration, ClaimedUnregistration::None) && root.observations.has_observers() {
        let obs_event = match unregistration {
            ClaimedUnregistration::WirePrefix(prefix) => EventName::dynamic(prefix.into_string()),
            ClaimedUnregistration::Exact => event.clone(),
            ClaimedUnregistration::None => unreachable!(),
        };
        let meta = ListenerObservationMeta {
            id: entry.id.clone(),
            event: obs_event,
            role: entry.lane.role(),
            scope: crate::observation::ScopeId::from_layer(
                &root.scope_membership,
                entry.scope.clone(),
            ),
            options: entry.options,
        };
        publish_listener_change(
            &root.observations,
            crate::observation::ListenerChange::Unregistered,
            &meta,
        );
    }
    claimed
}

fn drop_unclaimed_entries(
    logger: &crate::logger::Logger,
    hooks: impl IntoIterator<Item = Arc<HookEntry>>,
) {
    for hook in hooks {
        crate::contained::contain(
            "unclaimed event listener snapshot destruction",
            Some(logger),
            || drop(hook),
        );
    }
}

fn drop_hook_slice(context: &Context, mut hooks: HookSlice) {
    if let Some(slice) = Arc::get_mut(&mut hooks) {
        let mut logger = None;
        for slot in slice {
            if let Some(entry) = slot.take() {
                let log = logger.get_or_insert_with(|| context.logger());
                crate::contained::contain(
                    "unclaimed event listener snapshot destruction",
                    Some(log),
                    || drop(entry),
                );
            }
        }
    }
}

#[inline]
fn take_or_clone_entry(hooks: &mut HookSlice, idx: usize) -> Arc<HookEntry> {
    if let Some(slice) = Arc::get_mut(hooks) {
        slice[idx]
            .take()
            .expect("hook entry slot consumed at most once")
    } else {
        hooks[idx]
            .as_ref()
            .expect("hook entry slot present")
            .clone()
    }
}

#[cfg(feature = "experimental-foreign")]
struct PortableDispatch {
    snapshot: PreflightSnapshot,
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
    hook: Option<Arc<HookEntry>>,
    uncalled: Arc<UncalledWaterfallDiagnostics>,
}

impl WaterfallHook {
    fn take(&mut self) -> Arc<HookEntry> {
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

fn drop_uncalled_downstream<T>(
    uncalled: &UncalledWaterfallDiagnostics,
    downstream: T,
    failure: Option<&mut InvocationFailure>,
) {
    uncalled.begin();
    let tail_panic = std::panic::catch_unwind(AssertUnwindSafe(|| drop(downstream))).err();
    let diagnostics = uncalled.finish();
    if let Some(failure) = failure {
        for diagnostic in diagnostics.into_iter().chain(tail_panic.map(panic_message)) {
            failure
                .diagnostic
                .push_str("; uncalled waterfall continuation destruction panicked: ");
            failure.diagnostic.push_str(&diagnostic);
        }
    }
}

fn classify_completed_or_failed<T>(
    result: &Result<T, DispatchError>,
) -> super::DispatchOutcomeKind {
    if result.is_ok() {
        super::DispatchOutcomeKind::Completed
    } else {
        super::DispatchOutcomeKind::Failed
    }
}

fn classify_query_outcome<T>(
    result: &Result<QueryOutcome<T>, DispatchError>,
) -> super::DispatchOutcomeKind {
    match result {
        Ok(QueryOutcome::Answer(_)) => super::DispatchOutcomeKind::Answered,
        Ok(QueryOutcome::Miss) => super::DispatchOutcomeKind::Missed,
        Err(_) => super::DispatchOutcomeKind::Failed,
    }
}

/// Active payload carrier lane during mixed-lane (`Native` <-> `Wire`) waterfall execution.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CarrierLane {
    Native,
    Wire,
}

struct CarrierPayload {
    lane: CarrierLane,
    payload: ErasedPayload,
    origin_tag: Option<u64>,
}

type CarrierFuture = Pin<Box<dyn Future<Output = Result<CarrierPayload, DispatchError>> + Send>>;
type CarrierNext = Box<dyn FnOnce(CarrierPayload) -> CarrierFuture + Send>;

#[derive(Clone, Copy)]
enum LaneSelect {
    Native,
    Wire,
}

impl LaneSelect {
    fn kind(self, lane: &HookLane) -> Option<&HookKind> {
        match self {
            Self::Native => lane.native_kind(),
            Self::Wire => lane.wire_kind(),
        }
    }
}

#[derive(Clone, Copy)]
struct MixedEntryTarget<'a> {
    event: &'a EventName,
    routing: &'a Routing,
}

#[derive(Clone, Copy)]
struct WaterfallPlan<'a> {
    event: &'a EventName,
    routing: &'a Routing,
    lane_select: LaneSelect,
}

struct AdmittedWaterfallStep<Q> {
    hook: Arc<HookEntry>,
    exec_lane: CarrierLane,
    lane_select: LaneSelect,
    exec_payload: Q,
    #[cfg(feature = "experimental-foreign")]
    target_domain: Option<crate::service::PortableExecutionDomain>,
    #[cfg(feature = "experimental-foreign")]
    wait_guard: Option<crate::service::PortableWait>,
}

enum WaterfallAdmission<P, Q> {
    Admitted(AdmittedWaterfallStep<Q>),
    Skipped(P),
}

struct WaterfallHookCtx<'a> {
    root: &'a Root,
    event: &'a EventName,
    logger: &'a crate::logger::Logger,
    #[cfg(feature = "experimental-foreign")]
    active_around: &'a Option<AroundDomain>,
}

fn live_tail_wire_mask(
    tail: &[Option<Arc<HookEntry>>],
    routing: &Routing,
) -> crate::codec::WireCodecMask {
    let mut mask = crate::codec::WireCodecMask::ALL;
    for entry in tail.iter().flatten() {
        if entry.is_eligible(routing)
            && entry.live.load(std::sync::atomic::Ordering::Acquire)
            && let HookLane::WireOnly { codec_mask, .. } = &entry.lane
        {
            mask = mask.intersection(*codec_mask);
        }
    }
    mask
}

fn live_waterfall_wire_tail_mask(
    tail: &[(Weak<HookEntry>, crate::codec::WireCodecMask)],
) -> crate::codec::WireCodecMask {
    let mut mask = crate::codec::WireCodecMask::ALL;
    for (weak, codec_mask) in tail {
        if weak
            .upgrade()
            .is_some_and(|h| h.live.load(std::sync::atomic::Ordering::Acquire))
        {
            mask = mask.intersection(*codec_mask);
        }
    }
    mask
}

fn admit_waterfall_hook<P, Q>(
    ctx: WaterfallHookCtx<'_>,
    hook: Arc<HookEntry>,
    input: P,
    convert: impl FnOnce(
        &HookEntry,
        P,
    ) -> Result<(CarrierLane, LaneSelect, P, Option<Q>), DispatchError>,
    unwrap_same: impl FnOnce(P) -> Q,
) -> Result<WaterfallAdmission<P, Q>, DispatchError> {
    if !hook.live.load(std::sync::atomic::Ordering::Acquire) {
        drop_unclaimed_entries(ctx.logger, std::iter::once(hook));
        return Ok(WaterfallAdmission::Skipped(input));
    }
    let (exec_lane, lane_select, input, converted) = match convert(&hook, input) {
        Ok(res) => res,
        Err(err) => {
            drop_unclaimed_entries(ctx.logger, std::iter::once(hook));
            return Err(err);
        }
    };
    #[cfg(feature = "experimental-foreign")]
    let target_domain = hook
        .portable_generation
        .as_ref()
        .and_then(crate::fiber::GenerationId::portable_domain)
        .cloned();
    #[cfg(feature = "experimental-foreign")]
    let wait_guard = if let (Some(target), Some(active)) = (&target_domain, ctx.active_around) {
        let caller = active.lock().clone();
        match caller
            .as_ref()
            .map(|caller| {
                ctx.root
                    .capabilities
                    .wait_graph
                    .reserve(caller, [target.clone()])
            })
            .transpose()
        {
            Ok(wait) => wait,
            Err(()) => {
                let error = InvocationFailure::portable(super::PortableEventFailure {
                    code: "execution-domain-reentry-unsupported".into(),
                    message: DispatchError::PortableExecutionDomainReentry.to_string(),
                })
                .correlate(hook.id.clone());
                drop(converted);
                drop_unclaimed_entries(ctx.logger, std::iter::once(hook));
                return Err(DispatchError::Invocation(error));
            }
        }
    } else {
        None
    };
    if !claim_entry(ctx.root, ctx.event, &hook) {
        #[cfg(feature = "experimental-foreign")]
        drop(wait_guard);
        drop(converted);
        drop_unclaimed_entries(ctx.logger, std::iter::once(hook));
        return Ok(WaterfallAdmission::Skipped(input));
    }
    let exec_payload = match converted {
        Some(payload) => {
            drop(input);
            payload
        }
        None => unwrap_same(input),
    };
    Ok(WaterfallAdmission::Admitted(AdmittedWaterfallStep {
        hook,
        exec_lane,
        lane_select,
        exec_payload,
        #[cfg(feature = "experimental-foreign")]
        target_domain,
        #[cfg(feature = "experimental-foreign")]
        wait_guard,
    }))
}

impl Context {
    /// Return the atomic bitwise-AND wire codec mask across all eligible live
    /// `WireOnly` and `Dual` listeners registered for `(event, routing)`
    /// (defaulting to `0xFF` when no wire-capable listeners are present, or
    /// `WireCodecMask::EMPTY` when `routing` carries a foreign [`crate::Scope`]).
    pub fn event_wire_codec_mask(
        &self,
        event: &str,
        routing: &Routing,
    ) -> crate::codec::WireCodecMask {
        if let Routing::Scoped(scope) = routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return crate::codec::WireCodecMask::EMPTY;
        }
        self.root.events.wire_codec_mask_by_str(event, routing)
    }

    /// Zero-allocation variant of [`Self::event_wire_codec_mask`] for static
    /// typed Event contracts.
    pub fn wire_codec_mask<E: Event>(&self, routing: &Routing) -> crate::codec::WireCodecMask {
        self.event_wire_codec_mask(E::NAME, routing)
    }

    fn register_hook(
        &self,
        event: EventName,
        contract: EventContract,
        lane: HookLane,
        options: ListenerOptions,
        generation: crate::gated::RegistrationGeneration,
    ) -> Result<ListenerRegistration, ListenerRegistrationError> {
        let fiber = self.fiber().clone();
        let store = self.root.events.clone();
        let id = super::types::fresh_listener_registration_id();
        let meta = ListenerObservationMeta {
            id: id.clone(),
            event: event.clone(),
            role: lane.role(),
            scope: crate::observation::ScopeId::from_context(self),
            options,
        };
        let hook = HookEntry::new(self, lane, options, id.clone());
        let once_disposable = hook.once_disposable.clone();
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
        let cleanup = listener_cleanup(self.root.observations.clone(), store.clone(), meta.clone());
        // Test-only handoff before lifecycle admission. No framework lock has
        // been acquired, so a closing generation can win while this call is
        // deterministically paused.
        #[cfg(test)]
        super::store::reach_overlap_probe(
            &store,
            super::store::OverlapProbePoint::BeforeRegistration,
            &event,
        );
        let publication = crate::gated::push_gated_for(&fiber, generation, cleanup, &mut publish);
        let (token, ()) = publication.map_err(|error| match error {
            crate::gated::GatedPublishError::PublishRefused(_) => event.registration_mismatch(),
            crate::gated::GatedPublishError::InactiveContext => {
                ListenerRegistrationError::InactiveContext
            }
        })?;
        if let Some(slot) = once_disposable {
            slot.arm(&fiber, token);
        }
        publish_listener_change(
            &self.root.observations,
            crate::observation::ListenerChange::Registered,
            &meta,
        );
        // `push_gated_for` and observation publication have returned here;
        // neither the cleanup journal nor EventStore is locked while paused.
        #[cfg(test)]
        super::store::reach_overlap_probe(
            &store,
            super::store::OverlapProbePoint::AfterRegistration,
            &event,
        );
        let remove_store = store.clone();
        let remove_observations = self.root.observations.clone();
        let remove_meta = meta.clone();
        Ok(ListenerRegistration {
            remove: Arc::new(move |registration| {
                let removed = remove_store.remove(&event, registration);
                if removed {
                    publish_listener_change(
                        &remove_observations,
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

    fn publish_dispatch_completion(
        &self,
        event: &EventName,
        operation: EventOperation,
        routing: &Routing,
        outcome: super::DispatchOutcomeKind,
    ) {
        if !self.root.observations.has_observers() {
            return;
        }
        self.root
            .observations
            .publish(crate::observation::RuntimeObservation::DispatchCompleted {
                operation,
                event: event.semantic_name(),
                routing: crate::observation::ObservationRouting::from_routing(routing),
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
        self.register_hook(
            event,
            EventContract::of::<E>(),
            HookLane::NativeOnly(kind),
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

    /// Register a single wire-only listener (`HookLane::WireOnly`) on `event`
    /// with an opaque `codec_mask`.
    pub fn on_wire_with<L>(
        &self,
        event: impl Into<String>,
        codec_mask: crate::codec::WireCodecMask,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        L: Listener<WireEvent>,
    {
        self.on_wire_with_in_generation(
            event,
            codec_mask,
            listener,
            options,
            crate::gated::RegistrationGeneration::Current,
        )
    }

    pub(crate) fn on_wire_with_in_generation<L>(
        &self,
        event: impl Into<String>,
        codec_mask: crate::codec::WireCodecMask,
        listener: L,
        options: ListenerOptions,
        generation: crate::gated::RegistrationGeneration,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        L: Listener<WireEvent>,
    {
        let hook = super::listener::into_hook::<WireEvent, L>(listener, self.clone());
        self.register_hook(
            EventName::dynamic(event.into()),
            EventContract::Wire,
            HookLane::WireOnly { hook, codec_mask },
            options,
            generation,
        )
    }

    /// Register a prefix-matched wire-only listener (`HookKind::WirePrefix`)
    /// with an opaque `codec_mask`.
    ///
    /// The callback receives the registering [`Context`], the exact matched
    /// event name (`&str`), and the incoming [`OpaqueWirePayload`] (preserving
    /// `origin_tag`). Returning `Ok(Some(payload))` answers `query_wire` or
    /// transforms `waterfall_wire`; returning `Ok(None)` passes through.
    pub fn on_wire_prefix_with<F, Fut, Err>(
        &self,
        prefix: impl Into<String>,
        codec_mask: crate::codec::WireCodecMask,
        listener: F,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        F: Fn(Context, &str, OpaqueWirePayload) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<OpaqueWirePayload>, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        self.on_wire_prefix_with_in_generation(
            prefix,
            codec_mask,
            listener,
            options,
            crate::gated::RegistrationGeneration::Current,
        )
    }

    pub(crate) fn on_wire_prefix_with_in_generation<F, Fut, Err>(
        &self,
        prefix: impl Into<String>,
        codec_mask: crate::codec::WireCodecMask,
        listener: F,
        options: ListenerOptions,
        generation: crate::gated::RegistrationGeneration,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        F: Fn(Context, &str, OpaqueWirePayload) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<OpaqueWirePayload>, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let prefix = prefix.into();
        let registration = self.axes();
        let callback: super::store::ErasedPrefixWireListener =
            Arc::new(move |root, event_name, payload| {
                let fut = listener(registration.bind(root), event_name, payload);
                Box::pin(async move {
                    fut.await
                        .map(|value| {
                            CallbackValue::Responder(value.map(|v| Box::new(v) as ErasedPayload))
                        })
                        .map_err(super::listener::normalize_returned)
                })
            });
        let lane = HookLane::WireOnly {
            hook: HookKind::WirePrefix { callback },
            codec_mask,
        };
        let fiber = self.fiber().clone();
        let store = self.root.events.clone();
        let id = super::types::fresh_listener_registration_id();
        let meta = ListenerObservationMeta {
            id: id.clone(),
            event: EventName::dynamic(prefix.clone()),
            role: lane.role(),
            scope: crate::observation::ScopeId::from_context(self),
            options,
        };
        let hook = HookEntry::new(self, lane, options, id.clone());
        let once_disposable = hook.once_disposable.clone();
        let mut publish = super::store::HookPrefixPublish {
            store: store.clone(),
            prefix,
            hook: Some(hook),
        };
        let cleanup =
            prefix_listener_cleanup(self.root.observations.clone(), store.clone(), meta.clone());
        let publication = crate::gated::push_gated_for(&fiber, generation, cleanup, &mut publish);
        let (token, ()) = publication.map_err(|error| match error {
            crate::gated::GatedPublishError::PublishRefused(_) => {
                unreachable!("prefix wire hook registration does not conflict with contracts")
            }
            crate::gated::GatedPublishError::InactiveContext => {
                ListenerRegistrationError::InactiveContext
            }
        })?;
        if let Some(slot) = once_disposable {
            slot.arm(&fiber, token);
        }
        publish_listener_change(
            &self.root.observations,
            crate::observation::ListenerChange::Registered,
            &meta,
        );
        let remove_store = store;
        let remove_observations = self.root.observations.clone();
        let remove_meta = meta;
        Ok(ListenerRegistration {
            remove: Arc::new(move |registration| {
                let removed = remove_store.remove_prefix(registration);
                if removed {
                    publish_listener_change(
                        &remove_observations,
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

    /// Register a single dual-lane listener (`HookLane::Dual`) that participates
    /// in both native `E` dispatches (zero serialization) and wire-originated
    /// dispatches under one `ListenerRegistrationId`, one `once` claim, and one
    /// observation record.
    pub fn on_dual_with<E, LN, LW>(
        &self,
        native: LN,
        wire: LW,
        codec_mask: crate::codec::WireCodecMask,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        E: Event,
        LN: Listener<E>,
        LW: Listener<WireEvent>,
    {
        let native_kind = super::listener::into_hook::<E, LN>(native, self.clone());
        let wire_kind = super::listener::into_hook::<WireEvent, LW>(wire, self.clone());
        if native_kind.role() != wire_kind.role() {
            return Err(ListenerRegistrationError::DualRoleMismatch {
                native: native_kind.role(),
                wire: wire_kind.role(),
            });
        }
        self.register_hook(
            EventName::from_static(E::NAME),
            EventContract::dual::<E>(),
            HookLane::Dual {
                native: native_kind,
                wire: wire_kind,
                codec_mask,
            },
            options,
            crate::gated::RegistrationGeneration::Current,
        )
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
        self.register_hook(
            EventName::from_static(E::NAME),
            EventContract::of::<E>(),
            HookLane::NativeOnly(kind),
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
        self.register_hook(
            EventName::foreign::<E>(event),
            EventContract::of::<E>(),
            HookLane::NativeOnly(HookKind::Dynamic { plain, around }),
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
        self.register_hook(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            HookLane::NativeOnly(kind),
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
        self.register_hook(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            HookLane::NativeOnly(kind),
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
        self.register_hook(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            HookLane::NativeOnly(kind),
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
        self.register_hook(
            EventName::dynamic(contract.name().to_owned()),
            EventContract::portable(contract.args().clone(), contract.output().clone()),
            HookLane::NativeOnly(kind),
            options,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
        )
    }

    fn preflight_core(
        &self,
        query: PreflightQuery<'_>,
    ) -> Result<PreflightSnapshot, DispatchError> {
        if let Routing::Scoped(scope) = query.routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return Err(DispatchError::ForeignScope);
        }
        self.root.events.preflight(query)
    }

    #[cfg(feature = "internal-api")]
    fn preflight_core_in_generation<T>(
        &self,
        query: PreflightQuery<'_>,
        generation: &crate::fiber::GenerationId,
        finalize: impl FnOnce(PreflightSnapshot) -> Result<T, DispatchError>,
    ) -> Result<Result<T, DispatchError>, crate::context::StaleForeignGeneration> {
        if let Routing::Scoped(scope) = query.routing
            && !scope.belongs_to(&self.root.scope_membership)
        {
            return Ok(Err(DispatchError::ForeignScope));
        }
        self.fiber
            .commit_generation_operation(generation, || {
                let snapshot = self.root.events.preflight(query)?;
                finalize(snapshot)
            })
            .map_err(|_| crate::context::StaleForeignGeneration)
    }

    fn preflight<E: Event>(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
    ) -> Result<PreflightSnapshot, DispatchError> {
        self.preflight_core(PreflightQuery {
            event,
            contract: &EventContract::of::<E>(),
            routing,
            operation,
            selection: None,
            lane: PreflightLane::NativeOnly,
        })
    }

    fn preflight_mixed<E: Event>(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
    ) -> Result<PreflightSnapshot, DispatchError> {
        self.preflight_core(PreflightQuery {
            event,
            contract: &EventContract::of::<E>(),
            routing,
            operation,
            selection: None,
            lane: PreflightLane::Mixed,
        })
    }

    fn preflight_wire(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
        incoming_codec_bit: crate::codec::WireCodecId,
    ) -> Result<PreflightSnapshot, DispatchError> {
        self.preflight_core(PreflightQuery {
            event,
            contract: &EventContract::Wire,
            routing,
            operation,
            selection: None,
            lane: PreflightLane::Wire(incoming_codec_bit),
        })
    }

    #[cfg(feature = "internal-api")]
    fn preflight_generation<E: Event>(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
        selection: Option<&[super::ListenerRegistrationId]>,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<PreflightSnapshot, DispatchError>, crate::context::StaleForeignGeneration>
    {
        self.preflight_core_in_generation(
            PreflightQuery {
                event,
                contract: &EventContract::of::<E>(),
                routing,
                operation,
                selection,
                lane: PreflightLane::NativeOnly,
            },
            generation,
            Ok,
        )
    }

    #[cfg(feature = "internal-api")]
    fn preflight_wire_generation(
        &self,
        event: &EventName,
        routing: &Routing,
        operation: EventOperation,
        incoming_codec_bit: crate::codec::WireCodecId,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<PreflightSnapshot, DispatchError>, crate::context::StaleForeignGeneration>
    {
        self.preflight_core_in_generation(
            PreflightQuery {
                event,
                contract: &EventContract::Wire,
                routing,
                operation,
                selection: None,
                lane: PreflightLane::Wire(incoming_codec_bit),
            },
            generation,
            Ok,
        )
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
        let event = EventName::dynamic(contract.name().to_owned());
        let event_contract =
            EventContract::portable(contract.args().clone(), contract.output().clone());
        let reserved = self.preflight_core_in_generation(
            PreflightQuery {
                event: &event,
                contract: &event_contract,
                routing,
                operation,
                selection: None,
                lane: PreflightLane::NativeOnly,
            },
            generation,
            |snapshot| {
                let wait = generation
                    .portable_domain()
                    .map(|caller| {
                        self.root.capabilities.wait_graph.reserve(
                            caller,
                            snapshot.hooks.iter().flatten().filter_map(|hook| {
                                if !hook.is_eligible(routing) {
                                    return None;
                                }
                                hook.portable_generation
                                    .as_ref()
                                    .and_then(crate::fiber::GenerationId::portable_domain)
                                    .cloned()
                            }),
                        )
                    })
                    .transpose();
                Ok((snapshot, wait))
            },
        )?;
        Ok(reserved.and_then(|(snapshot, wait)| match wait {
            Ok(wait) => Ok(PortableDispatch { snapshot, wait }),
            Err(()) => {
                drop_hook_slice(self, snapshot.hooks);
                Err(DispatchError::PortableExecutionDomainReentry)
            }
        }))
    }

    async fn run_dispatched<S, T, Fut>(
        &self,
        event: &EventName,
        operation: EventOperation,
        routing: &Routing,
        preflight: Result<S, DispatchError>,
        classify: fn(&Result<T, DispatchError>) -> super::DispatchOutcomeKind,
        run: impl FnOnce(S) -> Fut,
    ) -> Result<T, DispatchError>
    where
        Fut: Future<Output = Result<T, DispatchError>>,
    {
        let result = match preflight {
            Ok(snapshot) => run(snapshot).await,
            Err(error) => Err(error),
        };
        self.publish_dispatch_completion(event, operation, routing, classify(&result));
        result
    }

    async fn run_waterfall_dispatched<S, T, Tail, Fut>(
        &self,
        event: &EventName,
        routing: &Routing,
        preflight: Result<S, DispatchError>,
        tail: Tail,
        run: impl FnOnce(S, Tail) -> Fut,
    ) -> Result<T, DispatchError>
    where
        Fut: Future<Output = Result<T, DispatchError>>,
    {
        let result = match preflight {
            Ok(snapshot) => run(snapshot, tail).await,
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                Err(error)
            }
        };
        self.publish_dispatch_completion(
            event,
            EventOperation::Waterfall,
            routing,
            classify_completed_or_failed(&result),
        );
        result
    }

    fn drop_uncalled_waterfall_tail<T>(&self, tail: T) {
        let logger = self.logger();
        crate::contained::contain("uncalled waterfall tail destruction", Some(&logger), || {
            drop(tail)
        });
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

    async fn invoke_entry_plain(
        root: &Arc<Root>,
        entry: Arc<HookEntry>,
        lane_select: LaneSelect,
        event_name: &str,
        payload: ErasedPayload,
    ) -> Result<CallbackValue, InvocationFailure> {
        let registration = entry.id.clone();
        Self::invoke_and_drop_callback(entry, |entry| {
            let kind = lane_select
                .kind(&entry.lane)
                .expect("selected lane must be present on HookEntry");
            match kind {
                HookKind::Plain { callback, .. } => callback(root, payload),
                HookKind::WirePrefix { callback } => {
                    let wire = *payload
                        .downcast::<OpaqueWirePayload>()
                        .expect("WirePrefix hook receives OpaqueWirePayload");
                    callback(root, event_name, wire)
                }
                #[cfg(feature = "experimental-foreign")]
                HookKind::Dynamic { plain, .. } => plain(root, payload),
                HookKind::Around(_) => unreachable!("preflight excludes Around from plain invoke"),
            }
        })
        .await
        .map_err(|failure| failure.correlate(registration))
    }

    async fn invoke_entry_around(
        root: &Arc<Root>,
        entry: Arc<HookEntry>,
        lane_select: LaneSelect,
        payload: ErasedPayload,
        next: NextFn,
    ) -> Result<ErasedPayload, ChainError> {
        let registration = entry.id.clone();
        let entry = std::panic::AssertUnwindSafe(entry);
        let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let kind = lane_select
                .kind(&entry.lane)
                .expect("selected lane must be present on HookEntry");
            match kind {
                HookKind::Around(callback) => callback(root, payload, next),
                #[cfg(feature = "experimental-foreign")]
                HookKind::Dynamic { around, .. } => around(root, payload, next),
                HookKind::Plain { .. } | HookKind::WirePrefix { .. } => {
                    unreachable!("plain or prefix hook cannot enter invoke_entry_around")
                }
            }
        })) {
            Ok(future) => match std::panic::AssertUnwindSafe(future).catch_unwind().await {
                Ok(result) => result,
                Err(panic) => Err(ChainError::Invocation(InvocationFailure::panic(
                    panic_message(panic),
                ))),
            },
            Err(panic) => Err(ChainError::Invocation(InvocationFailure::panic(
                panic_message(panic),
            ))),
        };
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(entry);
        })) {
            Ok(()) => outcome,
            Err(panic) => {
                let mut diagnostic = panic_message(panic);
                match outcome {
                    Ok(value) => {
                        if let Err(secondary) =
                            std::panic::catch_unwind(AssertUnwindSafe(|| drop(value)))
                        {
                            diagnostic.push_str("; listener output destruction panicked: ");
                            diagnostic.push_str(&panic_message(secondary));
                        }
                        Err(ChainError::Invocation(InvocationFailure::panic(diagnostic)))
                    }
                    Err(ChainError::Invocation(mut failure)) => {
                        failure
                            .diagnostic
                            .push_str("; listener destruction panicked: ");
                        failure.diagnostic.push_str(&diagnostic);
                        Err(ChainError::Invocation(failure))
                    }
                    Err(ChainError::Dispatch(dispatch)) => Err(ChainError::Dispatch(dispatch)),
                }
            }
        };
        result.map_err(|err| match err {
            ChainError::Invocation(failure) => {
                ChainError::Invocation(failure.correlate(registration))
            }
            ChainError::Dispatch(dispatch) => ChainError::Dispatch(dispatch),
        })
    }

    async fn dispatch_query_entry(
        root: &Arc<Root>,
        entry: Arc<HookEntry>,
        lane_select: LaneSelect,
        event_name: &str,
        payload: ErasedPayload,
    ) -> Result<Option<ErasedPayload>, InvocationFailure> {
        let role = match lane_select
            .kind(&entry.lane)
            .expect("selected lane must be present on HookEntry")
        {
            HookKind::Plain { role, .. } => *role,
            HookKind::WirePrefix { .. } => super::ListenerRole::Responder,
            #[cfg(feature = "experimental-foreign")]
            HookKind::Dynamic { .. } => super::ListenerRole::Responder,
            HookKind::Around(_) => unreachable!("preflight excludes Around from query"),
        };
        let value = Self::invoke_entry_plain(root, entry, lane_select, event_name, payload).await?;
        match (role, value) {
            (super::ListenerRole::Observer, CallbackValue::Observer) => Ok(None),
            (super::ListenerRole::Responder, CallbackValue::Responder(None)) => Ok(None),
            (super::ListenerRole::Responder, CallbackValue::Responder(Some(output))) => {
                Ok(Some(output))
            }
            _ => unreachable!("semantic adapter role determines callback value"),
        }
    }

    fn prepare_mixed_entry<E, Enc, EncErr>(
        &self,
        target: MixedEntryTarget<'_>,
        hooks: &mut HookSlice,
        idx: usize,
        args: Option<&E::Args>,
        encoder: &mut Option<Enc>,
        encoded_wire: &mut Option<OpaqueWirePayload>,
    ) -> Result<Option<Arc<HookEntry>>, DispatchError>
    where
        E: Event,
        Enc: FnOnce(&E::Args) -> Result<OpaqueWirePayload, EncErr>,
        EncErr: Error + 'static,
    {
        let Some(entry_ref) = hooks[idx].as_ref() else {
            return Ok(None);
        };
        if !entry_ref.is_eligible(target.routing)
            || !entry_ref.live.load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(None);
        }
        if matches!(entry_ref.lane, HookLane::WireOnly { .. }) && encoded_wire.is_none() {
            let enc = encoder.take().expect("lazy wire encoder runs at most once");
            let args = args.expect("args retained before lazy wire encode");
            let payload = std::panic::catch_unwind(AssertUnwindSafe(|| enc(args)))
                .map_err(|panic| {
                    DispatchError::Invocation(InvocationFailure::panic(panic_message(panic)))
                })?
                .map_err(|err| {
                    let failure = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        InvocationFailure::returned(err.to_string())
                    }))
                    .unwrap_or_else(|panic| InvocationFailure::panic(panic_message(panic)));
                    DispatchError::Invocation(failure)
                })?;
            let required_mask = live_tail_wire_mask(&hooks[idx..], target.routing);
            if !required_mask.contains(payload.codec) {
                return Err(DispatchError::WireCodecUnsupported {
                    incoming_codec: payload.codec,
                    bucket_codec_mask: required_mask,
                });
            }
            *encoded_wire = Some(payload);
        }
        if !claim_entry(&self.root, target.event, entry_ref) {
            return Ok(None);
        }
        Ok(Some(take_or_clone_entry(hooks, idx)))
    }

    /// Deliver an ordered notification using explicit routing (single lane).
    async fn emit_inner<E>(
        &self,
        event: &EventName,
        mut hooks: HookSlice,
        routing: &Routing,
        selected_indices: Option<Box<[usize]>>,
        lane_select: LaneSelect,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let selected_indices = selected_indices.as_deref();
        let len = selected_indices.map_or(hooks.len(), <[usize]>::len);
        let last_eligible_pos = (0..len).rev().find(|&pos| {
            let idx = selected_indices.map_or(pos, |v| v[pos]);
            hooks[idx].as_ref().is_some_and(|entry| {
                entry.is_eligible(routing)
                    && lane_select.kind(&entry.lane).is_some()
                    && entry.live.load(std::sync::atomic::Ordering::Acquire)
            })
        });
        let mut args = Some(args);

        for pos in 0..len {
            let idx = selected_indices.map_or(pos, |v| v[pos]);
            let Some(entry_ref) = hooks[idx].as_ref() else {
                continue;
            };
            if !entry_ref.is_eligible(routing) {
                continue;
            }
            if lane_select.kind(&entry_ref.lane).is_none() {
                continue;
            }
            if !claim_entry(&self.root, event, entry_ref) {
                continue;
            }
            let entry = if selected_indices.is_some_and(|v| v[pos + 1..].contains(&idx)) {
                hooks[idx]
                    .as_ref()
                    .expect("hook entry slot present")
                    .clone()
            } else {
                take_or_clone_entry(&mut hooks, idx)
            };
            let payload = if Some(pos) == last_eligible_pos {
                args.take().expect("args moved on final listener")
            } else {
                args.as_ref()
                    .expect("args available before final listener")
                    .clone()
            };
            if let Err(failure) = Self::invoke_entry_plain(
                &self.root,
                entry,
                lane_select,
                event.as_str(),
                Box::new(payload),
            )
            .await
            {
                drop_hook_slice(self, hooks);
                return Err(DispatchError::Invocation(failure));
            }
        }
        drop_hook_slice(self, hooks);
        Ok(())
    }

    /// Deliver a parallel notification using explicit routing (single lane).
    async fn emit_parallel_inner<E>(
        &self,
        event: &EventName,
        mut hooks: HookSlice,
        routing: &Routing,
        lane_select: LaneSelect,
        args: E::Args,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let mut claimed = Vec::new();
        for idx in 0..hooks.len() {
            let Some(entry_ref) = hooks[idx].as_ref() else {
                continue;
            };
            if !entry_ref.is_eligible(routing) {
                continue;
            }
            if lane_select.kind(&entry_ref.lane).is_none() {
                continue;
            }
            if claim_entry(&self.root, event, entry_ref) {
                claimed.push(take_or_clone_entry(&mut hooks, idx));
            }
        }
        drop_hook_slice(self, hooks);

        let claimed_len = claimed.len();
        let mut args = Some(args);
        let invocations = claimed.into_iter().enumerate().map(|(idx, entry)| {
            let payload = if idx + 1 == claimed_len {
                args.take().expect("args moved on final parallel listener")
            } else {
                args.as_ref()
                    .expect("args available before final parallel listener")
                    .clone()
            };
            Self::invoke_entry_plain(
                &self.root,
                entry,
                lane_select,
                event.as_str(),
                Box::new(payload),
            )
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

    /// Query selected Observer/Responder registrations for the first answer (single lane).
    async fn query_inner<E>(
        &self,
        event: &EventName,
        mut hooks: HookSlice,
        routing: &Routing,
        lane_select: LaneSelect,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
    {
        let len = hooks.len();
        let last_eligible_idx = (0..len).rev().find(|&idx| {
            hooks[idx].as_ref().is_some_and(|entry| {
                entry.is_eligible(routing)
                    && lane_select.kind(&entry.lane).is_some()
                    && entry.live.load(std::sync::atomic::Ordering::Acquire)
            })
        });
        let mut args = Some(args);
        for idx in 0..len {
            let Some(entry_ref) = hooks[idx].as_ref() else {
                continue;
            };
            if !entry_ref.is_eligible(routing) {
                continue;
            }
            if lane_select.kind(&entry_ref.lane).is_none() {
                continue;
            }
            if !claim_entry(&self.root, event, entry_ref) {
                continue;
            }
            let entry = take_or_clone_entry(&mut hooks, idx);
            let payload = if Some(idx) == last_eligible_idx {
                args.take().expect("args moved on final query listener")
            } else {
                args.as_ref()
                    .expect("args available before final query listener")
                    .clone()
            };
            match Self::dispatch_query_entry(
                &self.root,
                entry,
                lane_select,
                event.as_str(),
                Box::new(payload),
            )
            .await
            {
                Ok(None) => {}
                Ok(Some(output)) => {
                    let output = *output
                        .downcast::<E::Output>()
                        .expect("Event contract guarantees Responder output type");
                    drop_hook_slice(self, hooks);
                    return Ok(QueryOutcome::Answer(output));
                }
                Err(failure) => {
                    drop_hook_slice(self, hooks);
                    return Err(DispatchError::Invocation(failure));
                }
            }
        }
        drop_hook_slice(self, hooks);
        Ok(QueryOutcome::Miss)
    }

    /// Run an owned Mapper/Around waterfall using explicit routing (single lane).
    async fn waterfall_inner<E, F, Fut, Err>(
        &self,
        plan: WaterfallPlan<'_>,
        mut hooks: HookSlice,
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
        let event = plan.event;
        let routing = plan.routing;
        let lane_select = plan.lane_select;
        let home_lane = match lane_select {
            LaneSelect::Native => CarrierLane::Native,
            LaneSelect::Wire => CarrierLane::Wire,
        };
        let tail = NextFn(Box::new(move |payload| {
            let args = *payload
                .downcast::<E::Args>()
                .expect("Event contract guarantees waterfall tail Args type");
            let future =
                std::panic::catch_unwind(AssertUnwindSafe(|| tail(args))).map_err(|panic| {
                    ChainError::Invocation(InvocationFailure::panic(panic_message(panic)))
                });
            Box::pin(async move {
                let future = future?;
                let result = AssertUnwindSafe(future)
                    .catch_unwind()
                    .await
                    .map_err(|panic| {
                        ChainError::Invocation(InvocationFailure::panic(panic_message(panic)))
                    })?;
                match result {
                    Ok(output) => Ok(Box::new(output) as ErasedPayload),
                    Err(error) => {
                        std::panic::catch_unwind(AssertUnwindSafe(|| map_tail_error(error)))
                            .map_err(|panic| {
                                ChainError::Invocation(InvocationFailure::panic(panic_message(
                                    panic,
                                )))
                            })
                            .and_then(|failure| Err(ChainError::Invocation(failure)))
                    }
                }
            })
        }));

        let mut eligible = Vec::new();
        for idx in 0..hooks.len() {
            let Some(entry_ref) = hooks[idx].as_ref() else {
                continue;
            };
            if !entry_ref.is_eligible(routing) || lane_select.kind(&entry_ref.lane).is_none() {
                continue;
            }
            eligible.push(take_or_clone_entry(&mut hooks, idx));
        }
        drop_hook_slice(self, hooks);

        #[cfg(feature = "experimental-foreign")]
        let active_around: Option<AroundDomain> = eligible
            .iter()
            .any(|hook| hook.portable_generation.is_some())
            .then(|| Arc::new(Mutex::new(None)));
        let uncalled = Arc::new(UncalledWaterfallDiagnostics::default());
        let mut next = tail;
        for hook in eligible.into_iter().rev() {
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
                    let admitted = match admit_waterfall_hook(
                        WaterfallHookCtx {
                            root: &root,
                            event: &event,
                            logger: &logger,
                            #[cfg(feature = "experimental-foreign")]
                            active_around: &active_around,
                        },
                        hook,
                        payload,
                        |_, p| Ok((home_lane, lane_select, p, None)),
                        std::convert::identity,
                    ) {
                        Ok(WaterfallAdmission::Admitted(step)) => step,
                        Ok(WaterfallAdmission::Skipped(payload)) => {
                            return downstream.call(payload).await;
                        }
                        Err(DispatchError::Invocation(mut failure)) => {
                            drop_uncalled_downstream(&uncalled, downstream, Some(&mut failure));
                            return Err(ChainError::Invocation(failure));
                        }
                        Err(err) => {
                            drop_uncalled_downstream(&uncalled, downstream, None);
                            return Err(ChainError::Dispatch(err));
                        }
                    };
                    let AdmittedWaterfallStep {
                        hook,
                        exec_lane: _,
                        lane_select,
                        exec_payload: payload,
                        #[cfg(feature = "experimental-foreign")]
                            target_domain: target,
                        #[cfg(feature = "experimental-foreign")]
                        wait_guard,
                    } = admitted;
                    let is_wire_prefix = matches!(
                        lane_select.kind(&hook.lane).unwrap(),
                        HookKind::WirePrefix { .. }
                    );
                    let is_mapper = matches!(
                        lane_select.kind(&hook.lane).unwrap(),
                        HookKind::Plain { .. }
                    );
                    if is_wire_prefix || is_mapper {
                        let fallback_payload = if is_wire_prefix {
                            Some(
                                payload
                                    .downcast_ref::<OpaqueWirePayload>()
                                    .expect("WirePrefix waterfall hook receives OpaqueWirePayload")
                                    .clone(),
                            )
                        } else {
                            debug_assert_eq!(hook.lane.role(), super::ListenerRole::Mapper);
                            None
                        };
                        let plain_result = Context::invoke_entry_plain(
                            &root,
                            hook,
                            lane_select,
                            event.as_str(),
                            payload,
                        )
                        .await;
                        #[cfg(feature = "experimental-foreign")]
                        drop(wait_guard);
                        match plain_result {
                            Ok(CallbackValue::Mapper(mapped)) => downstream.call(mapped).await,
                            Ok(CallbackValue::Responder(Some(mapped))) if is_wire_prefix => {
                                downstream.call(mapped).await
                            }
                            Ok(CallbackValue::Responder(None)) if is_wire_prefix => {
                                downstream
                                    .call(Box::new(
                                        fallback_payload.expect("WirePrefix fallback payload"),
                                    ))
                                    .await
                            }
                            Ok(_) => {
                                unreachable!("Mapper/WirePrefix adapter returns a mapped payload")
                            }
                            Err(mut failure) => {
                                drop_uncalled_downstream(&uncalled, downstream, Some(&mut failure));
                                Err(ChainError::Invocation(failure))
                            }
                        }
                    } else {
                        #[cfg(feature = "experimental-foreign")]
                        let _around_domain =
                            active_around
                                .as_ref()
                                .zip(target.as_ref())
                                .map(|(active, target)| {
                                    AroundDomainGuard::enter(active, target.clone())
                                });
                        Context::invoke_entry_around(&root, hook, lane_select, payload, downstream)
                            .await
                    }
                })
            }));
        }

        let output = next
            .call(Box::new(args))
            .await
            .map_err(DispatchError::from)?;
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

    /// Deliver an ordered native notification across mixed `NativeOnly`, `Dual`,
    /// and `WireOnly` listeners.
    ///
    /// - `NativeOnly` and `Dual` listeners receive `&E::Args` (cloned) directly
    ///   with **zero serialization**.
    /// - `encode_args` is invoked lazily at most once **only when the bucket
    ///   contains a live `WireOnly` listener** (`wire_only_hook_count > 0`).
    pub async fn emit_with_wire_codec<E, Enc, EncErr>(
        &self,
        routing: Routing,
        args: E::Args,
        encode_args: Enc,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
        Enc: FnOnce(&E::Args) -> Result<OpaqueWirePayload, EncErr>,
        EncErr: Error + 'static,
    {
        let event = EventName::from_static(E::NAME);
        let preflight = self.preflight_mixed::<E>(&event, &routing, EventOperation::Emit);
        self.run_dispatched(
            &event,
            EventOperation::Emit,
            &routing,
            preflight,
            classify_completed_or_failed,
            |snapshot| {
                let event_ref = &event;
                let routing_ref = &routing;
                async move {
                    if snapshot.wire_only_hook_count == 0 {
                        // Fast path: 0 serialization even when Dual listeners are present.
                        self.emit_inner::<E>(
                            event_ref,
                            snapshot.hooks,
                            routing_ref,
                            None,
                            LaneSelect::Native,
                            args,
                        )
                        .await
                    } else {
                        self.emit_mixed_inner::<E, Enc, EncErr>(
                            event_ref,
                            snapshot.hooks,
                            routing_ref,
                            args,
                            encode_args,
                        )
                        .await
                    }
                }
            },
        )
        .await
    }

    async fn emit_mixed_inner<E, Enc, EncErr>(
        &self,
        event: &EventName,
        mut hooks: HookSlice,
        routing: &Routing,
        args: E::Args,
        encode_args: Enc,
    ) -> Result<(), DispatchError>
    where
        E: Event,
        E::Args: Clone,
        Enc: FnOnce(&E::Args) -> Result<OpaqueWirePayload, EncErr>,
        EncErr: Error + 'static,
    {
        let len = hooks.len();
        let mut args = Some(args);
        let mut encoder = Some(encode_args);
        let mut encoded_wire: Option<OpaqueWirePayload> = None;

        // Pre-validate all eligible live WireOnly hooks before running any earlier
        // Native/Dual hook or claiming any `.once()` hook, and precompute the last
        // eligible Native/Dual and WireOnly indices for zero-extra-clone delivery.
        let mut required_wire_mask = crate::codec::WireCodecMask::ALL;
        let mut last_native_idx = None;
        let mut last_wire_idx = None;
        for (idx, slot) in hooks.iter().enumerate() {
            let entry = slot
                .as_ref()
                .expect("preflight snapshot slots are populated before dispatch");
            if !entry.is_eligible(routing) || !entry.live.load(std::sync::atomic::Ordering::Acquire)
            {
                continue;
            }
            match &entry.lane {
                HookLane::NativeOnly(_) | HookLane::Dual { .. } => {
                    last_native_idx = Some(idx);
                }
                HookLane::WireOnly { codec_mask, .. } => {
                    last_wire_idx = Some(idx);
                    required_wire_mask = required_wire_mask.intersection(*codec_mask);
                }
            }
        }
        if last_wire_idx.is_some() {
            let enc = encoder.take().expect("lazy wire encoder runs at most once");
            let payload = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                enc(args
                    .as_ref()
                    .expect("args available before preflight encode"))
            })) {
                Ok(Ok(payload)) => payload,
                Ok(Err(err)) => {
                    drop_hook_slice(self, hooks);
                    let failure = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        InvocationFailure::returned(err.to_string())
                    }))
                    .unwrap_or_else(|panic| InvocationFailure::panic(panic_message(panic)));
                    return Err(DispatchError::Invocation(failure));
                }
                Err(panic) => {
                    drop_hook_slice(self, hooks);
                    return Err(DispatchError::Invocation(InvocationFailure::panic(
                        panic_message(panic),
                    )));
                }
            };
            if !required_wire_mask.contains(payload.codec) {
                let incoming_codec = payload.codec;
                drop_hook_slice(self, hooks);
                return Err(DispatchError::WireCodecUnsupported {
                    incoming_codec,
                    bucket_codec_mask: required_wire_mask,
                });
            }
            encoded_wire = Some(payload);
        }

        let target = MixedEntryTarget { event, routing };
        for idx in 0..len {
            let entry = match self.prepare_mixed_entry::<E, Enc, EncErr>(
                target,
                &mut hooks,
                idx,
                args.as_ref(),
                &mut encoder,
                &mut encoded_wire,
            ) {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(error) => {
                    drop_hook_slice(self, hooks);
                    return Err(error);
                }
            };
            let outcome = match &entry.lane {
                HookLane::NativeOnly(_) | HookLane::Dual { .. } => {
                    let payload = if Some(idx) == last_native_idx {
                        args.take().expect("args moved on final mixed listener")
                    } else {
                        args.as_ref()
                            .expect("args available before final mixed listener")
                            .clone()
                    };
                    Self::invoke_entry_plain(
                        &self.root,
                        entry,
                        LaneSelect::Native,
                        event.as_str(),
                        Box::new(payload),
                    )
                    .await
                }
                HookLane::WireOnly { .. } => {
                    let wire = if Some(idx) == last_wire_idx {
                        encoded_wire.take().expect("wire payload encoded")
                    } else {
                        encoded_wire.as_ref().expect("wire payload encoded").clone()
                    };
                    Self::invoke_entry_plain(
                        &self.root,
                        entry,
                        LaneSelect::Wire,
                        event.as_str(),
                        Box::new(wire),
                    )
                    .await
                }
            };
            if let Err(failure) = outcome {
                drop_hook_slice(self, hooks);
                return Err(DispatchError::Invocation(failure));
            }
        }
        drop_hook_slice(self, hooks);
        Ok(())
    }

    /// Deliver an ordered wire-originated notification to `WireOnly` and
    /// `Dual::wire` listeners (skipping `NativeOnly` listeners).
    ///
    /// Atomically validates `(bucket_wire_codec_mask & payload.codec) != 0`
    /// under `EventStore::preflight()`, returning
    /// [`DispatchError::WireCodecUnsupported`] on mismatch.
    pub async fn emit_wire(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: OpaqueWirePayload,
    ) -> Result<(), DispatchError> {
        let event = EventName::dynamic(event.into());
        let preflight = self.preflight_wire(&event, &routing, EventOperation::Emit, payload.codec);
        self.run_dispatched(
            &event,
            EventOperation::Emit,
            &routing,
            preflight,
            classify_completed_or_failed,
            |snapshot| {
                self.emit_inner::<WireEvent>(
                    &event,
                    snapshot.hooks,
                    &routing,
                    snapshot.selected_indices,
                    LaneSelect::Wire,
                    payload,
                )
            },
        )
        .await
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn emit_wire_in_generation(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: OpaqueWirePayload,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<(), DispatchError>, crate::context::StaleForeignGeneration> {
        let event = EventName::dynamic(event.into());
        let snapshot = self.preflight_wire_generation(
            &event,
            &routing,
            EventOperation::Emit,
            payload.codec,
            generation,
        )?;
        Ok(self
            .run_dispatched(
                &event,
                EventOperation::Emit,
                &routing,
                snapshot,
                classify_completed_or_failed,
                |snapshot| {
                    self.emit_inner::<WireEvent>(
                        &event,
                        snapshot.hooks,
                        &routing,
                        snapshot.selected_indices,
                        LaneSelect::Wire,
                        payload,
                    )
                },
            )
            .await)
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
        let preflight = self.preflight::<E>(&event, &routing, EventOperation::Emit);
        self.run_dispatched(
            &event,
            EventOperation::Emit,
            &routing,
            preflight,
            classify_completed_or_failed,
            |snapshot| {
                self.emit_inner::<E>(
                    &event,
                    snapshot.hooks,
                    &routing,
                    snapshot.selected_indices,
                    LaneSelect::Native,
                    args,
                )
            },
        )
        .await
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn named_emit_candidate<E: Event>(
        &self,
        event: String,
        epoch: Option<std::num::NonZeroU32>,
        index: usize,
        generation: &crate::fiber::GenerationId,
    ) -> Result<
        Option<(std::num::NonZeroU32, usize, super::ListenerRegistrationId)>,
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
            super::store::reach_overlap_probe(
                &self.root.events,
                super::store::OverlapProbePoint::BeforeFilteredEmit,
                &event,
            );
        }
        let snapshot = self.preflight_generation::<E>(
            &event,
            &routing,
            EventOperation::Emit,
            selected,
            generation,
        )?;
        Ok(self
            .run_dispatched(
                &event,
                EventOperation::Emit,
                &routing,
                snapshot,
                classify_completed_or_failed,
                |snapshot| {
                    self.emit_inner::<E>(
                        &event,
                        snapshot.hooks,
                        &routing,
                        snapshot.selected_indices,
                        LaneSelect::Native,
                        args,
                    )
                },
            )
            .await)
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
        let preflight = self.preflight::<E>(&event, &routing, EventOperation::EmitParallel);
        self.run_dispatched(
            &event,
            EventOperation::EmitParallel,
            &routing,
            preflight,
            classify_completed_or_failed,
            |snapshot| {
                self.emit_parallel_inner::<E>(
                    &event,
                    snapshot.hooks,
                    &routing,
                    LaneSelect::Native,
                    args,
                )
            },
        )
        .await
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

    /// Query mixed `NativeOnly`, `Dual`, and `WireOnly` listeners for the first
    /// answer.
    ///
    /// - `NativeOnly` and `Dual` responders execute natively with zero
    ///   serialization.
    /// - `encode_args` is called lazily at most once only if a `WireOnly`
    ///   listener is reached, and `decode_output` is called only if a
    ///   `WireOnly` responder supplies the winning answer.
    pub async fn query_with_wire_codec<E, Enc, EncErr, Dec, DecErr>(
        &self,
        routing: Routing,
        args: E::Args,
        encode_args: Enc,
        decode_output: Dec,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
        Enc: FnOnce(&E::Args) -> Result<OpaqueWirePayload, EncErr>,
        EncErr: Error + 'static,
        Dec: FnOnce(OpaqueWirePayload) -> Result<E::Output, DecErr>,
        DecErr: Error + 'static,
    {
        let event = EventName::from_static(E::NAME);
        let preflight = self.preflight_mixed::<E>(&event, &routing, EventOperation::Query);
        self.run_dispatched(
            &event,
            EventOperation::Query,
            &routing,
            preflight,
            classify_query_outcome,
            |snapshot| {
                let event_ref = &event;
                let routing_ref = &routing;
                async move {
                    if snapshot.wire_only_hook_count == 0 {
                        self.query_inner::<E>(
                            event_ref,
                            snapshot.hooks,
                            routing_ref,
                            LaneSelect::Native,
                            args,
                        )
                        .await
                    } else {
                        self.query_mixed_inner::<E, Enc, EncErr, Dec, DecErr>(
                            event_ref,
                            snapshot.hooks,
                            routing_ref,
                            args,
                            encode_args,
                            decode_output,
                        )
                        .await
                    }
                }
            },
        )
        .await
    }

    async fn query_mixed_inner<E, Enc, EncErr, Dec, DecErr>(
        &self,
        event: &EventName,
        mut hooks: HookSlice,
        routing: &Routing,
        args: E::Args,
        encode_args: Enc,
        decode_output: Dec,
    ) -> Result<QueryOutcome<E::Output>, DispatchError>
    where
        E: Event,
        E::Args: Clone,
        Enc: FnOnce(&E::Args) -> Result<OpaqueWirePayload, EncErr>,
        EncErr: Error + 'static,
        Dec: FnOnce(OpaqueWirePayload) -> Result<E::Output, DecErr>,
        DecErr: Error + 'static,
    {
        let len = hooks.len();
        let mut last_native_idx = None;
        let mut last_wire_idx = None;
        let mut wire_after_last_native = false;
        for (idx, slot) in hooks.iter().enumerate() {
            let entry = slot
                .as_ref()
                .expect("preflight snapshot slots are populated before dispatch");
            if !entry.is_eligible(routing) || !entry.live.load(std::sync::atomic::Ordering::Acquire)
            {
                continue;
            }
            match &entry.lane {
                HookLane::NativeOnly(_) | HookLane::Dual { .. } => {
                    last_native_idx = Some(idx);
                    wire_after_last_native = false;
                }
                HookLane::WireOnly { .. } => {
                    last_wire_idx = Some(idx);
                    wire_after_last_native = true;
                }
            }
        }
        let mut args = Some(args);
        let mut encoder = Some(encode_args);
        let mut encoded_wire: Option<OpaqueWirePayload> = None;

        let target = MixedEntryTarget { event, routing };
        for idx in 0..len {
            let entry = match self.prepare_mixed_entry::<E, Enc, EncErr>(
                target,
                &mut hooks,
                idx,
                args.as_ref(),
                &mut encoder,
                &mut encoded_wire,
            ) {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(error) => {
                    drop_hook_slice(self, hooks);
                    return Err(error);
                }
            };
            match &entry.lane {
                HookLane::NativeOnly(_) | HookLane::Dual { .. } => {
                    let payload = if Some(idx) == last_native_idx
                        && (encoded_wire.is_some() || !wire_after_last_native)
                    {
                        args.take().expect("args moved on final mixed query")
                    } else {
                        args.as_ref()
                            .expect("args available before final mixed query")
                            .clone()
                    };
                    match Self::dispatch_query_entry(
                        &self.root,
                        entry,
                        LaneSelect::Native,
                        event.as_str(),
                        Box::new(payload),
                    )
                    .await
                    {
                        Ok(None) => {}
                        Ok(Some(output)) => {
                            let output = *output
                                .downcast::<E::Output>()
                                .expect("Event contract guarantees Responder output type");
                            drop_hook_slice(self, hooks);
                            return Ok(QueryOutcome::Answer(output));
                        }
                        Err(failure) => {
                            drop_hook_slice(self, hooks);
                            return Err(DispatchError::Invocation(failure));
                        }
                    }
                }
                HookLane::WireOnly { .. } => {
                    let wire = if Some(idx) == last_wire_idx {
                        encoded_wire.take().expect("wire payload encoded")
                    } else {
                        encoded_wire.as_ref().expect("wire payload encoded").clone()
                    };
                    let registration = entry.id.clone();
                    match Self::dispatch_query_entry(
                        &self.root,
                        entry,
                        LaneSelect::Wire,
                        event.as_str(),
                        Box::new(wire),
                    )
                    .await
                    {
                        Ok(None) => {}
                        Ok(Some(output)) => {
                            let wire_output = *output
                                .downcast::<OpaqueWirePayload>()
                                .expect("WireEvent guarantees Responder output type");
                            drop_hook_slice(self, hooks);
                            return match std::panic::catch_unwind(AssertUnwindSafe(|| {
                                decode_output(wire_output)
                            })) {
                                Ok(Ok(decoded)) => Ok(QueryOutcome::Answer(decoded)),
                                Ok(Err(err)) => {
                                    let failure =
                                        std::panic::catch_unwind(AssertUnwindSafe(|| {
                                            InvocationFailure::returned(err.to_string())
                                        }))
                                        .unwrap_or_else(|panic| {
                                            InvocationFailure::panic(panic_message(panic))
                                        })
                                        .correlate(registration);
                                    Err(DispatchError::Invocation(failure))
                                }
                                Err(panic) => Err(DispatchError::Invocation(
                                    InvocationFailure::panic(panic_message(panic))
                                        .correlate(registration),
                                )),
                            };
                        }
                        Err(failure) => {
                            drop_hook_slice(self, hooks);
                            return Err(DispatchError::Invocation(failure));
                        }
                    }
                }
            }
        }
        drop_hook_slice(self, hooks);
        Ok(QueryOutcome::Miss)
    }

    /// Query `WireOnly` and `Dual::wire` responders with an incoming wire
    /// payload (skipping `NativeOnly` listeners).
    pub async fn query_wire(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: OpaqueWirePayload,
    ) -> Result<QueryOutcome<OpaqueWirePayload>, DispatchError> {
        let event = EventName::dynamic(event.into());
        let preflight = self.preflight_wire(&event, &routing, EventOperation::Query, payload.codec);
        self.run_dispatched(
            &event,
            EventOperation::Query,
            &routing,
            preflight,
            classify_query_outcome,
            |snapshot| {
                self.query_inner::<WireEvent>(
                    &event,
                    snapshot.hooks,
                    &routing,
                    LaneSelect::Wire,
                    payload,
                )
            },
        )
        .await
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn query_wire_in_generation(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: OpaqueWirePayload,
        generation: &crate::fiber::GenerationId,
    ) -> Result<
        Result<QueryOutcome<OpaqueWirePayload>, DispatchError>,
        crate::context::StaleForeignGeneration,
    > {
        let event = EventName::dynamic(event.into());
        let snapshot = self.preflight_wire_generation(
            &event,
            &routing,
            EventOperation::Query,
            payload.codec,
            generation,
        )?;
        Ok(self
            .run_dispatched(
                &event,
                EventOperation::Query,
                &routing,
                snapshot,
                classify_query_outcome,
                |snapshot| {
                    self.query_inner::<WireEvent>(
                        &event,
                        snapshot.hooks,
                        &routing,
                        LaneSelect::Wire,
                        payload,
                    )
                },
            )
            .await)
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
        let preflight = self.preflight::<E>(&event, &routing, EventOperation::Query);
        self.run_dispatched(
            &event,
            EventOperation::Query,
            &routing,
            preflight,
            classify_query_outcome,
            |snapshot| {
                self.query_inner::<E>(&event, snapshot.hooks, &routing, LaneSelect::Native, args)
            },
        )
        .await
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
        let snapshot = self.preflight_generation::<E>(
            &event,
            &routing,
            EventOperation::Query,
            None,
            generation,
        )?;
        Ok(self
            .run_dispatched(
                &event,
                EventOperation::Query,
                &routing,
                snapshot,
                classify_query_outcome,
                |snapshot| {
                    self.query_inner::<E>(
                        &event,
                        snapshot.hooks,
                        &routing,
                        LaneSelect::Native,
                        args,
                    )
                },
            )
            .await)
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

    /// Run a mixed-lane (`NativeOnly` / `Dual` / `WireOnly`) waterfall chain.
    ///
    /// `Dual` hooks execute in the current carrier lane with zero transcoding.
    /// `transcoder` closures run lazily only at actual lane transitions
    /// (`Native -> WireOnly` / `WireOnly -> NativeOnly` / `Around` return
    /// boundary mismatch), guaranteeing zero transcoding on homogeneous chains.
    pub async fn waterfall_with_wire_codec<E, F, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        transcoder: WireTranscoder<E::Args, E::Output>,
        tail: F,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let event = EventName::from_static(E::NAME);
        let preflight = self.preflight_mixed::<E>(&event, &routing, EventOperation::Waterfall);
        self.run_waterfall_dispatched(&event, &routing, preflight, tail, |snapshot, tail| {
            let event_ref = &event;
            let routing_ref = &routing;
            async move {
                if snapshot.wire_only_hook_count == 0 {
                    // Homogeneous Native/Dual chain: zero transcoding.
                    self.waterfall_inner::<E, F, Fut, Err>(
                        WaterfallPlan {
                            event: event_ref,
                            routing: routing_ref,
                            lane_select: LaneSelect::Native,
                        },
                        snapshot.hooks,
                        args,
                        tail,
                        |error| InvocationFailure::returned(error.to_string()),
                    )
                    .await
                } else {
                    self.waterfall_mixed_inner::<E, F, Fut, Err>(
                        event_ref,
                        snapshot.hooks,
                        routing_ref,
                        args,
                        transcoder,
                        tail,
                    )
                    .await
                }
            }
        })
        .await
    }

    async fn waterfall_mixed_inner<E, F, Fut, Err>(
        &self,
        event: &EventName,
        mut hooks: HookSlice,
        routing: &Routing,
        args: E::Args,
        transcoder: WireTranscoder<E::Args, E::Output>,
        tail: F,
    ) -> Result<E::Output, DispatchError>
    where
        E: Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let tail_transcoder = transcoder.clone();
        let tail_next: CarrierNext = Box::new(move |carrier| {
            Box::pin(async move {
                let native_args: E::Args = match carrier.lane {
                    CarrierLane::Native => *carrier
                        .payload
                        .downcast::<E::Args>()
                        .expect("Native carrier carries E::Args"),
                    CarrierLane::Wire => {
                        let wire = *carrier
                            .payload
                            .downcast::<OpaqueWirePayload>()
                            .expect("Wire carrier carries OpaqueWirePayload");
                        std::panic::catch_unwind(AssertUnwindSafe(|| {
                            (tail_transcoder.decode_args)(wire)
                        }))
                        .map_err(|panic| {
                            DispatchError::Invocation(InvocationFailure::panic(panic_message(
                                panic,
                            )))
                        })?
                        .map_err(DispatchError::Invocation)?
                    }
                };
                let future = std::panic::catch_unwind(AssertUnwindSafe(|| tail(native_args)))
                    .map_err(|panic| {
                        DispatchError::Invocation(InvocationFailure::panic(panic_message(panic)))
                    })?;
                let result = AssertUnwindSafe(future)
                    .catch_unwind()
                    .await
                    .map_err(|panic| {
                        DispatchError::Invocation(InvocationFailure::panic(panic_message(panic)))
                    })?;
                match result {
                    Ok(output) => Ok(CarrierPayload {
                        lane: CarrierLane::Native,
                        payload: Box::new(output) as ErasedPayload,
                        origin_tag: carrier.origin_tag,
                    }),
                    Err(error) => std::panic::catch_unwind(AssertUnwindSafe(|| {
                        InvocationFailure::returned(error.to_string())
                    }))
                    .map_err(|panic| {
                        DispatchError::Invocation(InvocationFailure::panic(panic_message(panic)))
                    })
                    .and_then(|f| Err(DispatchError::Invocation(f))),
                }
            })
        });

        let mut eligible: Vec<(Option<usize>, Arc<HookEntry>)> = Vec::new();
        let mut wire_only_slots: Vec<(Weak<HookEntry>, crate::codec::WireCodecMask)> = Vec::new();
        for idx in 0..hooks.len() {
            let Some(entry_ref) = hooks[idx].as_ref() else {
                continue;
            };
            if !entry_ref.is_eligible(routing) {
                continue;
            }
            let entry = take_or_clone_entry(&mut hooks, idx);
            let wire_ord = if let HookLane::WireOnly { codec_mask, .. } = &entry.lane {
                let ord = wire_only_slots.len();
                wire_only_slots.push((Arc::downgrade(&entry), *codec_mask));
                Some(ord)
            } else {
                None
            };
            eligible.push((wire_ord, entry));
        }
        drop_hook_slice(self, hooks);

        let wire_tail: Arc<[(Weak<HookEntry>, crate::codec::WireCodecMask)]> =
            Arc::from(wire_only_slots);
        #[cfg(feature = "experimental-foreign")]
        let active_around: Option<AroundDomain> = eligible
            .iter()
            .any(|(_, hook)| hook.portable_generation.is_some())
            .then(|| Arc::new(Mutex::new(None)));

        let uncalled = Arc::new(UncalledWaterfallDiagnostics::default());
        let mut next: CarrierNext = tail_next;

        for (wire_ord, hook) in eligible.into_iter().rev() {
            #[cfg(feature = "experimental-foreign")]
            let active_around = active_around.clone();
            let wire_tail = wire_tail.clone();
            let downstream = next;
            let root = self.root.clone();
            let event = event.clone();
            let logger = self.logger();
            let step_transcoder = transcoder.clone();
            let mut hook = WaterfallHook {
                hook: Some(hook),
                uncalled: uncalled.clone(),
            };
            let uncalled = uncalled.clone();
            next = Box::new(move |carrier| {
                Box::pin(async move {
                    let hook = hook.take();
                    let carrier_origin_tag = if carrier.lane == CarrierLane::Wire {
                        carrier
                            .payload
                            .downcast_ref::<OpaqueWirePayload>()
                            .map_or(carrier.origin_tag, |w| w.origin_tag.or(carrier.origin_tag))
                    } else {
                        carrier.origin_tag
                    };
                    let admitted = match admit_waterfall_hook(
                        WaterfallHookCtx {
                            root: &root,
                            event: &event,
                            logger: &logger,
                            #[cfg(feature = "experimental-foreign")]
                            active_around: &active_around,
                        },
                        hook,
                        carrier,
                        |hook_ref, carrier| {
                            let (exec_lane, lane_select, wire_codec_mask) = match &hook_ref.lane {
                                HookLane::NativeOnly(_) => {
                                    (CarrierLane::Native, LaneSelect::Native, None)
                                }
                                HookLane::WireOnly { codec_mask, .. } => {
                                    (CarrierLane::Wire, LaneSelect::Wire, Some(*codec_mask))
                                }
                                HookLane::Dual { codec_mask, .. } => match carrier.lane {
                                    CarrierLane::Native => {
                                        (CarrierLane::Native, LaneSelect::Native, None)
                                    }
                                    CarrierLane::Wire => {
                                        let incoming_codec = carrier
                                            .payload
                                            .downcast_ref::<OpaqueWirePayload>()
                                            .expect("Wire lane carries OpaqueWirePayload")
                                            .codec;
                                        if codec_mask.contains(incoming_codec) {
                                            (CarrierLane::Wire, LaneSelect::Wire, Some(*codec_mask))
                                        } else {
                                            (CarrierLane::Native, LaneSelect::Native, None)
                                        }
                                    }
                                },
                            };
                            if let Some(bucket_codec_mask) = wire_codec_mask {
                                match carrier.lane {
                                    CarrierLane::Wire => {
                                        let incoming_codec = carrier
                                            .payload
                                            .downcast_ref::<OpaqueWirePayload>()
                                            .expect("Wire lane carries OpaqueWirePayload")
                                            .codec;
                                        if !bucket_codec_mask.contains(incoming_codec) {
                                            return Err(DispatchError::WireCodecUnsupported {
                                                incoming_codec,
                                                bucket_codec_mask,
                                            });
                                        }
                                        Ok((exec_lane, lane_select, carrier, None))
                                    }
                                    CarrierLane::Native => {
                                        let native = carrier
                                            .payload
                                            .downcast_ref::<E::Args>()
                                            .expect("Native carrier carries E::Args");
                                        let mut wire =
                                            match std::panic::catch_unwind(AssertUnwindSafe(|| {
                                                (step_transcoder.encode_args)(native)
                                            })) {
                                                Ok(Ok(wire)) => wire,
                                                Err(panic) => {
                                                    return Err(DispatchError::Invocation(
                                                        InvocationFailure::panic(panic_message(
                                                            panic,
                                                        ))
                                                        .correlate(hook_ref.id.clone()),
                                                    ));
                                                }
                                                Ok(Err(f)) => {
                                                    return Err(DispatchError::Invocation(
                                                        f.correlate(hook_ref.id.clone()),
                                                    ));
                                                }
                                            };
                                        if wire.origin_tag.is_none() {
                                            wire.origin_tag = carrier_origin_tag;
                                        }
                                        let required_mask = match wire_ord {
                                            Some(ord) => {
                                                live_waterfall_wire_tail_mask(&wire_tail[ord..])
                                            }
                                            None => bucket_codec_mask,
                                        };
                                        let incoming_codec = wire.codec;
                                        if !required_mask.contains(incoming_codec) {
                                            return Err(DispatchError::WireCodecUnsupported {
                                                incoming_codec,
                                                bucket_codec_mask: required_mask,
                                            });
                                        }
                                        Ok((
                                            exec_lane,
                                            lane_select,
                                            carrier,
                                            Some(Box::new(wire) as ErasedPayload),
                                        ))
                                    }
                                }
                            } else {
                                match carrier.lane {
                                    CarrierLane::Native => {
                                        Ok((exec_lane, lane_select, carrier, None))
                                    }
                                    CarrierLane::Wire => {
                                        let wire = carrier
                                            .payload
                                            .downcast_ref::<OpaqueWirePayload>()
                                            .expect("Wire carrier carries OpaqueWirePayload")
                                            .clone();
                                        let native =
                                            match std::panic::catch_unwind(AssertUnwindSafe(|| {
                                                (step_transcoder.decode_args)(wire)
                                            })) {
                                                Ok(Ok(native)) => native,
                                                Err(panic) => {
                                                    return Err(DispatchError::Invocation(
                                                        InvocationFailure::panic(panic_message(
                                                            panic,
                                                        ))
                                                        .correlate(hook_ref.id.clone()),
                                                    ));
                                                }
                                                Ok(Err(f)) => {
                                                    return Err(DispatchError::Invocation(
                                                        f.correlate(hook_ref.id.clone()),
                                                    ));
                                                }
                                            };
                                        Ok((
                                            exec_lane,
                                            lane_select,
                                            carrier,
                                            Some(Box::new(native) as ErasedPayload),
                                        ))
                                    }
                                }
                            }
                        },
                        |carrier| carrier.payload,
                    ) {
                        Ok(WaterfallAdmission::Admitted(step)) => step,
                        Ok(WaterfallAdmission::Skipped(carrier)) => {
                            return downstream(carrier).await;
                        }
                        Err(DispatchError::Invocation(mut failure)) => {
                            drop_uncalled_downstream(&uncalled, downstream, Some(&mut failure));
                            return Err(DispatchError::Invocation(failure));
                        }
                        Err(err) => {
                            drop_uncalled_downstream(&uncalled, downstream, None);
                            return Err(err);
                        }
                    };

                    let AdmittedWaterfallStep {
                        hook,
                        exec_lane,
                        lane_select,
                        exec_payload,
                        #[cfg(feature = "experimental-foreign")]
                            target_domain: target,
                        #[cfg(feature = "experimental-foreign")]
                        wait_guard,
                    } = admitted;

                    let is_wire_prefix = matches!(
                        lane_select.kind(&hook.lane).unwrap(),
                        HookKind::WirePrefix { .. }
                    );
                    let is_mapper = matches!(
                        lane_select.kind(&hook.lane).unwrap(),
                        HookKind::Plain { .. }
                    );
                    if is_wire_prefix || is_mapper {
                        let fallback_payload = if is_wire_prefix {
                            Some(
                                exec_payload
                                    .downcast_ref::<OpaqueWirePayload>()
                                    .expect("WirePrefix waterfall hook receives OpaqueWirePayload")
                                    .clone(),
                            )
                        } else {
                            debug_assert_eq!(hook.lane.role(), super::ListenerRole::Mapper);
                            None
                        };
                        let plain_result = Context::invoke_entry_plain(
                            &root,
                            hook,
                            lane_select,
                            event.as_str(),
                            exec_payload,
                        )
                        .await;
                        #[cfg(feature = "experimental-foreign")]
                        drop(wait_guard);
                        match plain_result {
                            Ok(CallbackValue::Mapper(mapped)) => {
                                downstream(CarrierPayload {
                                    lane: exec_lane,
                                    payload: mapped,
                                    origin_tag: carrier_origin_tag,
                                })
                                .await
                            }
                            Ok(CallbackValue::Responder(Some(mapped))) if is_wire_prefix => {
                                downstream(CarrierPayload {
                                    lane: exec_lane,
                                    payload: mapped,
                                    origin_tag: carrier_origin_tag,
                                })
                                .await
                            }
                            Ok(CallbackValue::Responder(None)) if is_wire_prefix => {
                                downstream(CarrierPayload {
                                    lane: exec_lane,
                                    payload: Box::new(
                                        fallback_payload.expect("WirePrefix fallback payload"),
                                    ),
                                    origin_tag: carrier_origin_tag,
                                })
                                .await
                            }
                            Ok(_) => {
                                unreachable!("Mapper/WirePrefix adapter returns a mapped payload")
                            }
                            Err(mut failure) => {
                                drop_uncalled_downstream(&uncalled, downstream, Some(&mut failure));
                                Err(DispatchError::Invocation(failure))
                            }
                        }
                    } else {
                        #[cfg(feature = "experimental-foreign")]
                        let _around_domain =
                            active_around
                                .as_ref()
                                .zip(target.as_ref())
                                .map(|(active, target)| {
                                    AroundDomainGuard::enter(active, target.clone())
                                });
                        let registration = hook.id.clone();
                        let out = Context::invoke_entry_around(
                            &root,
                            hook,
                            lane_select,
                            exec_payload,
                            NextFn(Box::new({
                                let out_transcoder = step_transcoder.clone();
                                move |next_args| {
                                    Box::pin(async move {
                                        let down_out = downstream(CarrierPayload {
                                            lane: exec_lane,
                                            payload: next_args,
                                            origin_tag: carrier_origin_tag,
                                        })
                                        .await
                                        .map_err(ChainError::from)?;
                                        // Lazily transcode output ONLY on lane mismatch returning to Around.
                                        match (down_out.lane, exec_lane) {
                                            (CarrierLane::Native, CarrierLane::Native)
                                            | (CarrierLane::Wire, CarrierLane::Wire) => {
                                                Ok(down_out.payload)
                                            }
                                            (CarrierLane::Native, CarrierLane::Wire) => {
                                                let native = *down_out
                                                    .payload
                                                    .downcast::<E::Output>()
                                                    .expect("Native carrier carries E::Output");
                                                let wire =
                                                    std::panic::catch_unwind(AssertUnwindSafe(
                                                        || (out_transcoder.encode_output)(&native),
                                                    ))
                                                    .map_err(|panic| {
                                                        ChainError::Invocation(
                                                            InvocationFailure::panic(
                                                                panic_message(panic),
                                                            )
                                                            .correlate(registration.clone()),
                                                        )
                                                    })?
                                                    .map_err(|f| {
                                                        ChainError::Invocation(
                                                            f.correlate(registration),
                                                        )
                                                    })?;
                                                Ok(Box::new(wire) as ErasedPayload)
                                            }
                                            (CarrierLane::Wire, CarrierLane::Native) => {
                                                let wire = *down_out
                                                    .payload
                                                    .downcast::<OpaqueWirePayload>()
                                                    .expect(
                                                        "Wire carrier carries OpaqueWirePayload",
                                                    );
                                                let native =
                                                    std::panic::catch_unwind(AssertUnwindSafe(
                                                        || (out_transcoder.decode_output)(wire),
                                                    ))
                                                    .map_err(|panic| {
                                                        ChainError::Invocation(
                                                            InvocationFailure::panic(
                                                                panic_message(panic),
                                                            )
                                                            .correlate(registration.clone()),
                                                        )
                                                    })?
                                                    .map_err(|f| {
                                                        ChainError::Invocation(
                                                            f.correlate(registration),
                                                        )
                                                    })?;
                                                Ok(Box::new(native) as ErasedPayload)
                                            }
                                        }
                                    })
                                }
                            })),
                        )
                        .await
                        .map_err(DispatchError::from)?;
                        Ok(CarrierPayload {
                            lane: exec_lane,
                            payload: out,
                            origin_tag: carrier_origin_tag,
                        })
                    }
                })
            });
        }

        let final_out = next(CarrierPayload {
            lane: CarrierLane::Native,
            payload: Box::new(args),
            origin_tag: None,
        })
        .await?;

        match final_out.lane {
            CarrierLane::Native => Ok(*final_out
                .payload
                .downcast::<E::Output>()
                .expect("Native carrier guarantees waterfall output type")),
            CarrierLane::Wire => {
                let wire = *final_out
                    .payload
                    .downcast::<OpaqueWirePayload>()
                    .expect("Wire carrier guarantees OpaqueWirePayload output");
                std::panic::catch_unwind(AssertUnwindSafe(|| (transcoder.decode_output)(wire)))
                    .map_err(|panic| {
                        DispatchError::Invocation(InvocationFailure::panic(panic_message(panic)))
                    })?
                    .map_err(DispatchError::Invocation)
            }
        }
    }

    /// Run a wire-originated waterfall over `WireOnly` and `Dual::wire` hooks
    /// (skipping `NativeOnly` hooks).
    pub async fn waterfall_wire<F, Fut, Err>(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: OpaqueWirePayload,
        tail: F,
    ) -> Result<OpaqueWirePayload, DispatchError>
    where
        F: FnOnce(OpaqueWirePayload) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OpaqueWirePayload, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let event = EventName::dynamic(event.into());
        let preflight =
            self.preflight_wire(&event, &routing, EventOperation::Waterfall, payload.codec);
        self.run_waterfall_dispatched(&event, &routing, preflight, tail, |snapshot, tail| {
            self.waterfall_inner::<WireEvent, F, Fut, Err>(
                WaterfallPlan {
                    event: &event,
                    routing: &routing,
                    lane_select: LaneSelect::Wire,
                },
                snapshot.hooks,
                payload,
                tail,
                |error| InvocationFailure::returned(error.to_string()),
            )
        })
        .await
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn waterfall_wire_in_generation<F, Fut, Err>(
        &self,
        event: impl Into<String>,
        routing: Routing,
        payload: OpaqueWirePayload,
        tail: F,
        generation: &crate::fiber::GenerationId,
    ) -> Result<Result<OpaqueWirePayload, DispatchError>, crate::context::StaleForeignGeneration>
    where
        F: FnOnce(OpaqueWirePayload) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OpaqueWirePayload, Err>> + Send + 'static,
        Err: Error + 'static,
    {
        let event = EventName::dynamic(event.into());
        let snapshot = match self.preflight_wire_generation(
            &event,
            &routing,
            EventOperation::Waterfall,
            payload.codec,
            generation,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                return Err(error);
            }
        };
        Ok(self
            .run_waterfall_dispatched(&event, &routing, snapshot, tail, |snapshot, tail| {
                self.waterfall_inner::<WireEvent, F, Fut, Err>(
                    WaterfallPlan {
                        event: &event,
                        routing: &routing,
                        lane_select: LaneSelect::Wire,
                    },
                    snapshot.hooks,
                    payload,
                    tail,
                    |error| InvocationFailure::returned(error.to_string()),
                )
            })
            .await)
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
        let preflight = self.preflight::<E>(&event, &routing, EventOperation::Waterfall);
        self.run_waterfall_dispatched(&event, &routing, preflight, tail, |snapshot, tail| {
            self.waterfall_inner::<E, F, Fut, Err>(
                WaterfallPlan {
                    event: &event,
                    routing: &routing,
                    lane_select: LaneSelect::Native,
                },
                snapshot.hooks,
                args,
                tail,
                |error| InvocationFailure::returned(error.to_string()),
            )
        })
        .await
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
        let snapshot = match self.preflight_generation::<E>(
            &event,
            &routing,
            EventOperation::Waterfall,
            None,
            generation,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.drop_uncalled_waterfall_tail(tail);
                return Err(error);
            }
        };
        Ok(self
            .run_waterfall_dispatched(&event, &routing, snapshot, tail, |snapshot, tail| {
                self.waterfall_inner::<E, F, Fut, Err>(
                    WaterfallPlan {
                        event: &event,
                        routing: &routing,
                        lane_select: LaneSelect::Native,
                    },
                    snapshot.hooks,
                    args,
                    tail,
                    |error| InvocationFailure::returned(error.to_string()),
                )
            })
            .await)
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
        let hooks = self.preflight_portable_generation(
            &contract,
            &routing,
            EventOperation::Query,
            generation,
        )?;
        Ok(self
            .run_dispatched(
                &event,
                EventOperation::Query,
                &routing,
                hooks,
                classify_query_outcome,
                |PortableDispatch {
                     snapshot,
                     wait: _wait,
                 }| {
                    let event_ref = &event;
                    let routing_ref = &routing;
                    async move {
                        let _keep_wait = _wait;
                        self.query_inner::<super::PortablePacketEvent>(
                            event_ref,
                            snapshot.hooks,
                            routing_ref,
                            LaneSelect::Native,
                            args,
                        )
                        .await
                    }
                },
            )
            .await)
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
        Ok(self
            .run_waterfall_dispatched(
                &event,
                &routing,
                hooks,
                tail,
                |PortableDispatch {
                     snapshot,
                     wait: _wait,
                 },
                 tail| {
                    let event_ref = &event;
                    let routing_ref = &routing;
                    async move {
                        let _keep_wait = _wait;
                        self.waterfall_inner::<super::PortablePacketEvent, _, _, _>(
                            WaterfallPlan {
                                event: event_ref,
                                routing: routing_ref,
                                lane_select: LaneSelect::Native,
                            },
                            snapshot.hooks,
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
                },
            )
            .await)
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
    observations: Arc<crate::observation::ObservationHub>,
    store: Arc<super::store::EventStore>,
    meta: ListenerObservationMeta,
) -> crate::effect::Cleanup {
    crate::effect::sync_cleanup(move || {
        if store.remove(&meta.event, &meta.id) {
            publish_listener_change(
                &observations,
                crate::observation::ListenerChange::Unregistered,
                &meta,
            );
        }
    })
}

fn prefix_listener_cleanup(
    observations: Arc<crate::observation::ObservationHub>,
    store: Arc<super::store::EventStore>,
    meta: ListenerObservationMeta,
) -> crate::effect::Cleanup {
    crate::effect::sync_cleanup(move || {
        if store.remove_prefix(&meta.id) {
            publish_listener_change(
                &observations,
                crate::observation::ListenerChange::Unregistered,
                &meta,
            );
        }
    })
}

#[cfg(test)]
mod listener_overlap_tests {
    use super::super::store::{OverlapProbePoint, install_overlap_probe};
    use crate::event::{Event, ListenerRegistrationError, Routing, observer_sync};
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use crate::{Context, Plugin, PreparedPlugin};
    use parking_lot::Mutex;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct T106Event;

    impl Event for T106Event {
        const NAME: &'static str = "cordis/listener-overlap";
        type Args = ();
        type Output = ();
    }

    struct CaptureContext(Mutex<Option<tokio::sync::oneshot::Sender<Context>>>);

    impl Plugin for CaptureContext {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, ctx: Context, _input: &()) -> Result<(), Infallible> {
            if let Some(tx) = self.0.lock().take() {
                let _ = tx.send(ctx);
            }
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
        let (tx, rx) = tokio::sync::oneshot::channel();
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureContext(Mutex::new(Some(tx))),
                (),
            ))
            .await
            .unwrap();
        let child = rx.await.expect("plugin captured its Context");
        (root, fiber, child)
    }

    crate::test_harness::cordis_test! {
        #[cfg(feature = "experimental-foreign")]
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

            let _ = contract;
            assert!(capability.enter().is_err());
            fiber.dispose().await.unwrap();
    }
        }

    crate::test_harness::cordis_test! {
        #[cfg(all(feature = "experimental-foreign", feature = "internal-api"))]
        async fn filtered_emit_refuses_replaced_generation_at_admission() {
            use crate::event::ListenerOptions;

            let (root, fiber, child) = fixture().await;
            let event = "cordis/filtered-overlap";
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
                install_overlap_probe(&root.root.events, OverlapProbePoint::BeforeFilteredEmit, event);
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
            fiber.dispose().await.unwrap();
    }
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
            "disposed fixture Fiber remained resident"
        );
    }

    crate::test_harness::cordis_test! {
    async fn removal_and_cleanup_overlap_at_the_committed_store_boundary() {
        // Manual removal has committed in EventStore but still owns the Hook
        // when generation cleanup concurrently drains its journal entry.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let registration = register(&child, hits.clone(), drops.clone()).unwrap();
        let fiber_id = fiber.id();
        let mut probe = install_overlap_probe(
            &root.root.events,
            OverlapProbePoint::AfterRemoval,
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
        println!("overlap manual-remove-paused cleanup-observed");

        // Generation cleanup has committed removal but still owns the Hook;
        // manual removal overlaps and must observe the exact occurrence gone.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let registration = register(&child, hits.clone(), drops.clone()).unwrap();
        let fiber_id = fiber.id();
        let mut probe = install_overlap_probe(
            &root.root.events,
            OverlapProbePoint::AfterRemoval,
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
        println!("overlap cleanup-paused manual-remove-refused");
        println!("overlap removal terminal cleanup=1 stale_callbacks=0 owned_fibers=0");
    }
    }

    crate::test_harness::cordis_test! {
    async fn registration_and_close_overlap_around_gated_admission() {
        // Registration fully commits, then pauses outside all framework locks.
        // Closing the generation concurrently must drain that occurrence before
        // the caller receives its registration control.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut probe = install_overlap_probe(
            &root.root.events,
            OverlapProbePoint::AfterRegistration,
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
        println!("overlap registration-committed close-observed");

        // Registration pauses before gated admission. Closing wins while the
        // caller remains live; resumption must refuse without publication.
        let (root, fiber, child) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut probe = install_overlap_probe(
            &root.root.events,
            OverlapProbePoint::BeforeRegistration,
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
        println!("overlap close-committed registration-refused");
        println!("overlap registration terminal cleanup=1 stale_callbacks=0 owned_fibers=0");
    }
    }

    #[test]
    fn stale_snapshot_entries_are_skipped_by_parallel_emit_and_mixed_query() {
        use super::{EventName, LaneSelect};
        use crate::codec::{WireCodecId, WireCodecMask};
        use crate::event::{
            EventOperation, ListenerOptions, OpaqueWirePayload, QueryOutcome, WireBytes,
            observer_sync, responder_sync,
        };
        use futures::FutureExt;

        struct CountedArgs(u32, Arc<AtomicUsize>);
        impl Clone for CountedArgs {
            fn clone(&self) -> Self {
                self.1.fetch_add(1, Ordering::SeqCst);
                Self(self.0, Arc::clone(&self.1))
            }
        }

        struct StaleSnapEmit;
        impl Event for StaleSnapEmit {
            const NAME: &'static str = "dispatch/stale-snap-emit";
            type Args = CountedArgs;
            type Output = ();
        }

        struct StaleSnapQuery;
        impl Event for StaleSnapQuery {
            const NAME: &'static str = "dispatch/stale-snap-query";
            type Args = CountedArgs;
            type Output = u32;
        }

        let make_wire = |v: u32| OpaqueWirePayload {
            codec: WireCodecId::from_bit(0x01).unwrap(),
            bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
            origin_tag: None,
        };

        // 1. Stale snapshot entry in `emit_parallel_inner` + `query_mixed_inner` (empty result).
        let ctx = Context::new();
        let event_emit = EventName::from_static(T106Event::NAME);
        let reg_emit = ctx
            .on_with::<T106Event, _>(
                observer_sync(|_, ()| -> Result<(), Infallible> {
                    panic!("unregistered snapshot entry must not execute")
                }),
                ListenerOptions::default(),
            )
            .unwrap();
        let emit_snap = ctx
            .preflight::<T106Event>(&event_emit, &Routing::Unscoped, EventOperation::Emit)
            .unwrap();
        assert!(reg_emit.remove());
        ctx.emit_parallel_inner::<T106Event>(
            &event_emit,
            emit_snap.hooks,
            &Routing::Unscoped,
            LaneSelect::Native,
            (),
        )
        .now_or_never()
        .expect("sync completion")
        .unwrap();

        let event_q = EventName::from_static(StaleSnapQuery::NAME);
        let reg_q = ctx
            .on_wire_with(
                StaleSnapQuery::NAME,
                WireCodecMask::from_bits(0x01),
                responder_sync(
                    |_, _: OpaqueWirePayload| -> Result<Option<OpaqueWirePayload>, Infallible> {
                        panic!("unregistered snapshot responder must not execute")
                    },
                ),
                ListenerOptions::default(),
            )
            .unwrap();
        let q_snap = ctx
            .preflight_mixed::<StaleSnapQuery>(&event_q, &Routing::Unscoped, EventOperation::Query)
            .unwrap();
        assert!(reg_q.remove());
        let clones0 = Arc::new(AtomicUsize::new(0));
        let out = ctx
            .query_mixed_inner::<StaleSnapQuery, _, Infallible, _, Infallible>(
                &event_q,
                q_snap.hooks,
                &Routing::Unscoped,
                CountedArgs(7, Arc::clone(&clones0)),
                |a| Ok(make_wire(a.0)),
                |_| Ok(0),
            )
            .now_or_never()
            .expect("sync completion")
            .unwrap();
        assert_eq!(out, QueryOutcome::Miss);
        assert_eq!(clones0.load(Ordering::SeqCst), 0);

        // 2. Zero-extra-clone move into final live eligible listener when trailing hooks are
        //    foreign-lane, sibling-ineligible, or stale in `emit_inner` and `query_inner`.
        let child_a = ctx.with_child_scope();
        let child_b = ctx.with_child_scope();
        let scoped_a = Routing::Scoped(child_a.scope());
        let event_se = EventName::from_static(StaleSnapEmit::NAME);

        let e_live = ctx
            .on::<StaleSnapEmit, _>(observer_sync(|_, _: CountedArgs| Ok::<_, Infallible>(())))
            .unwrap();
        let e_sib = child_b
            .on::<StaleSnapEmit, _>(observer_sync(|_, _: CountedArgs| Ok::<_, Infallible>(())))
            .unwrap();
        let e_wire = ctx
            .on_wire_with(
                StaleSnapEmit::NAME,
                WireCodecMask::from_bits(0x01),
                observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
                ListenerOptions::default(),
            )
            .unwrap();
        let e_dead = ctx
            .on::<StaleSnapEmit, _>(observer_sync(|_, _: CountedArgs| Ok::<_, Infallible>(())))
            .unwrap();
        let se_snap = ctx
            .preflight::<StaleSnapEmit>(&event_se, &scoped_a, EventOperation::Emit)
            .unwrap();
        let me_snap = ctx
            .preflight_mixed::<StaleSnapEmit>(&event_se, &scoped_a, EventOperation::Emit)
            .unwrap();
        assert!(e_dead.remove() && e_wire.remove());
        let clones_se = Arc::new(AtomicUsize::new(0));
        ctx.emit_inner::<StaleSnapEmit>(
            &event_se,
            se_snap.hooks,
            &scoped_a,
            None,
            LaneSelect::Native,
            CountedArgs(3, Arc::clone(&clones_se)),
        )
        .now_or_never()
        .expect("sync completion")
        .unwrap();
        assert_eq!(clones_se.load(Ordering::SeqCst), 0);

        let clones_me = Arc::new(AtomicUsize::new(0));
        ctx.emit_mixed_inner::<StaleSnapEmit, _, Infallible>(
            &event_se,
            me_snap.hooks,
            &scoped_a,
            CountedArgs(3, Arc::clone(&clones_me)),
            |a| Ok(make_wire(a.0)),
        )
        .now_or_never()
        .expect("sync completion")
        .unwrap();
        assert_eq!(clones_me.load(Ordering::SeqCst), 0);
        assert!(e_live.remove() && e_sib.remove());

        // `query_inner` with 2 live eligible responders (clones == 1) vs 1 live + trailing
        // sibling/wire/stale (clones == 0).
        let q_miss = ctx
            .on::<StaleSnapQuery, _>(responder_sync(|_, _: CountedArgs| {
                Ok::<_, Infallible>(None)
            }))
            .unwrap();
        let q_ans = ctx
            .on::<StaleSnapQuery, _>(responder_sync(|_, a: CountedArgs| {
                Ok::<_, Infallible>(Some(a.0 + 1))
            }))
            .unwrap();
        let clones_q2 = Arc::new(AtomicUsize::new(0));
        let ans2 = ctx
            .query::<StaleSnapQuery>(Routing::Unscoped, CountedArgs(9, Arc::clone(&clones_q2)))
            .now_or_never()
            .expect("sync completion")
            .unwrap();
        assert_eq!(ans2, QueryOutcome::Answer(10));
        assert_eq!(clones_q2.load(Ordering::SeqCst), 1);
        assert!(q_miss.remove());

        let q_sib = child_b
            .on::<StaleSnapQuery, _>(responder_sync(|_, _: CountedArgs| {
                Ok::<_, Infallible>(Some(0))
            }))
            .unwrap();
        let q_wire = ctx
            .on_wire_with(
                StaleSnapQuery::NAME,
                WireCodecMask::from_bits(0x01),
                responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                ListenerOptions::default(),
            )
            .unwrap();
        let q_dead = ctx
            .on::<StaleSnapQuery, _>(responder_sync(|_, _: CountedArgs| {
                Ok::<_, Infallible>(Some(0))
            }))
            .unwrap();
        let sq_snap = ctx
            .preflight::<StaleSnapQuery>(&event_q, &scoped_a, EventOperation::Query)
            .unwrap();
        let mq_snap = ctx
            .preflight_mixed::<StaleSnapQuery>(&event_q, &scoped_a, EventOperation::Query)
            .unwrap();
        assert!(q_dead.remove());
        let clones_sq = Arc::new(AtomicUsize::new(0));
        let ans_sq = ctx
            .query_inner::<StaleSnapQuery>(
                &event_q,
                sq_snap.hooks,
                &scoped_a,
                LaneSelect::Native,
                CountedArgs(4, Arc::clone(&clones_sq)),
            )
            .now_or_never()
            .expect("sync completion")
            .unwrap();
        assert_eq!(ans_sq, QueryOutcome::Answer(5));
        assert_eq!(clones_sq.load(Ordering::SeqCst), 0);

        // `query_mixed_inner`: [LiveNative(Answer), SiblingNative, Wire(unused), DeadNative]
        // plus `[Wire(Miss), LiveNative(Answer)]` (0 clones).
        assert!(q_wire.remove());
        let clones_mq = Arc::new(AtomicUsize::new(0));
        let ans_mq = ctx
            .query_mixed_inner::<StaleSnapQuery, _, Infallible, _, Infallible>(
                &event_q,
                mq_snap.hooks,
                &scoped_a,
                CountedArgs(6, Arc::clone(&clones_mq)),
                |a| Ok(make_wire(a.0)),
                |_| Ok(0),
            )
            .now_or_never()
            .expect("sync completion")
            .unwrap();
        assert_eq!(ans_mq, QueryOutcome::Answer(7));
        assert_eq!(clones_mq.load(Ordering::SeqCst), 0);
        assert!(q_ans.remove() && q_sib.remove());

        let w_lead = ctx
            .on_wire_with(
                StaleSnapQuery::NAME,
                WireCodecMask::from_bits(0x01),
                responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                ListenerOptions::default(),
            )
            .unwrap();
        let n_tail = ctx
            .on::<StaleSnapQuery, _>(responder_sync(|_, a: CountedArgs| {
                Ok::<_, Infallible>(Some(a.0 * 2))
            }))
            .unwrap();
        let clones_wn = Arc::new(AtomicUsize::new(0));
        let ans_wn = ctx
            .query_with_wire_codec::<StaleSnapQuery, _, Infallible, _, Infallible>(
                Routing::Unscoped,
                CountedArgs(8, Arc::clone(&clones_wn)),
                |a| Ok(make_wire(a.0)),
                |_| Ok(0),
            )
            .now_or_never()
            .expect("sync completion")
            .unwrap();
        assert_eq!(ans_wn, QueryOutcome::Answer(16));
        assert_eq!(clones_wn.load(Ordering::SeqCst), 0);
        assert!(w_lead.remove() && n_tail.remove());
    }

    #[test]
    fn selected_emit_takes_final_occurrence_before_trailing_listener() {
        use super::{EventName, LaneSelect};
        use crate::event::{EventOperation, ListenerOptions, observer_sync};
        use futures::FutureExt;

        struct SelectedEmitProbe;
        impl Event for SelectedEmitProbe {
            const NAME: &'static str = "dispatch/selected-emit-probe";
            type Args = u32;
            type Output = ();
        }

        let ctx = Context::new();
        let event = EventName::from_static(SelectedEmitProbe::NAME);
        let r0_hold = Arc::new(());
        let r0_weak = Arc::downgrade(&r0_hold);
        let _r0 = ctx
            .on_with::<SelectedEmitProbe, _>(
                observer_sync(move |_, _: u32| {
                    let _keep = &r0_hold;
                    Ok::<_, Infallible>(())
                }),
                ListenerOptions::default().once(),
            )
            .unwrap();
        assert_eq!(r0_weak.strong_count(), 1);
        let tail_hits = Arc::new(AtomicUsize::new(0));
        let tail_hits_cb = Arc::clone(&tail_hits);
        let r_tail = ctx
            .on::<SelectedEmitProbe, _>(observer_sync(move |_, _: u32| {
                assert_eq!(
                    r0_weak.strong_count(),
                    0,
                    "once entry at pos 1 must be taken from snapshot before trailing listener runs"
                );
                tail_hits_cb.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }))
            .unwrap();
        let r_lead = ctx
            .on::<SelectedEmitProbe, _>(observer_sync(|_, _: u32| Ok::<_, Infallible>(())))
            .unwrap();

        let snapshot = ctx
            .preflight::<SelectedEmitProbe>(&event, &Routing::Unscoped, EventOperation::Emit)
            .unwrap();
        ctx.emit_inner::<SelectedEmitProbe>(
            &event,
            snapshot.hooks,
            &Routing::Unscoped,
            Some(Box::from([2usize, 0usize, 1usize])),
            LaneSelect::Native,
            7,
        )
        .now_or_never()
        .expect("sync selected emit")
        .unwrap();

        assert_eq!(tail_hits.load(Ordering::SeqCst), 1);
        assert!(r_tail.remove() && r_lead.remove());
    }
}
