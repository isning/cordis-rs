//! Read-only Runtime snapshots and immutable committed transition records.
//!
//! A snapshot is a flat current-state projection, not Registry topology, a
//! globally linearizable instant, durable history, replay, lookup, or control.
//! The two collections are unordered and need not be referentially closed.

use crate::event::{
    DispatchOutcomeKind, EventOperation, ListenerOptions, ListenerRegistrationId, ListenerRole,
    Routing,
};
use crate::fiber::{FiberId, FiberRole, FiberState};
use crate::service::{ServiceOccurrenceId, ServiceRealm};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Opaque Runtime-local correlation identity for one Service publication.
#[derive(Clone)]
pub struct ServicePublicationId(pub(crate) ServiceOccurrenceId);

impl PartialEq for ServicePublicationId {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for ServicePublicationId {}
impl Hash for ServicePublicationId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}
impl std::fmt::Debug for ServicePublicationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServicePublicationId(..)")
    }
}

/// Opaque Runtime-local correlation identity for one Event Scope position.
#[derive(Clone)]
pub struct ScopeId {
    membership: Arc<crate::context::ScopeMembership>,
    layer: Option<Arc<crate::context::ScopeNode>>,
}

impl ScopeId {
    pub(crate) fn from_scope(scope: &crate::context::Scope) -> Self {
        Self {
            membership: scope.membership.clone(),
            layer: scope.layer.clone(),
        }
    }
    pub(crate) fn from_context(ctx: &crate::Context) -> Self {
        Self {
            membership: ctx.root.scope_membership.clone(),
            layer: ctx.scope.clone(),
        }
    }
    pub(crate) fn from_layer(
        membership: &Arc<crate::context::ScopeMembership>,
        layer: Option<Arc<crate::context::ScopeNode>>,
    ) -> Self {
        Self {
            membership: membership.clone(),
            layer,
        }
    }
}
impl PartialEq for ScopeId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.membership, &other.membership)
            && match (&self.layer, &other.layer) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}
impl Eq for ScopeId {}
impl Hash for ScopeId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.membership), state);
        match &self.layer {
            Some(layer) => std::ptr::hash(Arc::as_ptr(layer), state),
            None => 0usize.hash(state),
        }
    }
}
impl std::fmt::Debug for ScopeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScopeId(..)")
    }
}

/// Correlation-only projection of one dispatch's routing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ObservationRouting {
    /// Every Scope is eligible.
    Unscoped,
    /// Eligibility is rooted at one opaque Scope position.
    Scoped(ScopeId),
}
impl ObservationRouting {
    pub(crate) fn from_routing(routing: &Routing) -> Self {
        match routing {
            Routing::Unscoped => Self::Unscoped,
            Routing::Scoped(scope) => Self::Scoped(ScopeId::from_scope(scope)),
        }
    }
}

/// Fiber residency transition kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidencyChange {
    /// One ordinary Fiber became Registry-resident.
    Admitted,
    /// One ordinary Fiber completed exact Registry unlink.
    Removed,
}

/// Listener occurrence transition kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerChange {
    /// One exact listener occurrence committed registration.
    Registered,
    /// One exact listener occurrence committed unregistration.
    Unregistered,
}

/// One immutable committed Runtime transition record.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RuntimeObservation {
    /// One ordinary Fiber entered or left Runtime residency.
    #[non_exhaustive]
    FiberResidency {
        /// Whether the occurrence was admitted or removed.
        change: ResidencyChange,
        /// Self-contained Fiber facts captured at the residency boundary.
        fiber: FiberSnapshot,
    },
    /// One Fiber lifecycle state transitioned.
    #[non_exhaustive]
    FiberState {
        /// Opaque Fiber correlation identity.
        fiber: FiberId,
        /// State before the committed transition.
        previous: FiberState,
        /// State after the committed transition.
        current: FiberState,
    },
    /// Visibility of one exact Service slot changed.
    #[non_exhaustive]
    ServiceVisibility {
        /// Service contract name.
        service: String,
        /// Exact Runtime-local Service realm.
        realm: ServiceRealm,
        /// Previously visible exact publication, if any.
        previous: Option<ServicePublicationId>,
        /// Currently visible exact publication, if any.
        current: Option<ServicePublicationId>,
        /// Published Portable contract and supported wire codec bitmask when
        /// the currently visible occurrence exposes a Portable lane.
        #[cfg(feature = "experimental-foreign")]
        #[doc(hidden)]
        portable: Option<(
            crate::service::PortableContract,
            crate::codec::WireCodecMask,
        )>,
    },
    /// One exact Event listener occurrence registered or unregistered.
    #[non_exhaustive]
    ListenerRegistration {
        /// Registration or unregistration transition.
        change: ListenerChange,
        /// Opaque exact listener occurrence identity.
        listener: ListenerRegistrationId,
        /// Semantic Event contract name.
        event: String,
        /// Semantic listener role.
        role: ListenerRole,
        /// Opaque registration Scope correlation identity.
        scope: ScopeId,
        /// Immutable registration options.
        options: ListenerOptions,
    },
    /// One primitive Event dispatch completed.
    #[non_exhaustive]
    DispatchCompleted {
        /// Primitive dispatch operation.
        operation: EventOperation,
        /// Semantic Event contract name.
        event: String,
        /// Correlation-only routing projection.
        routing: ObservationRouting,
        /// Semantic completion outcome.
        outcome: DispatchOutcomeKind,
    },
}

impl RuntimeObservation {
    /// Returns the published Portable contract and supported wire codec bitmask
    /// when this is a [`RuntimeObservation::ServiceVisibility`] transition whose
    /// currently visible occurrence exposes a Portable lane.
    #[cfg(feature = "experimental-foreign")]
    pub fn portable_descriptor(
        &self,
    ) -> Option<(
        &crate::service::PortableContract,
        crate::codec::WireCodecMask,
    )> {
        match self {
            Self::ServiceVisibility { portable, .. } => {
                portable.as_ref().map(|(contract, mask)| (contract, *mask))
            }
            _ => None,
        }
    }
}

pub(crate) type ObservationCallback = Arc<
    dyn Fn(
            crate::Context,
            RuntimeObservation,
        ) -> crate::effect::BoxFuture<std::result::Result<(), String>>
        + Send
        + Sync,
>;
#[derive(Clone)]
struct RegisteredObserver {
    id: u64,
    root: std::sync::Weak<crate::context::Root>,
    axes: crate::context::ContextAxes,
    callback: ObservationCallback,
}

fn release_observer_snapshot(mut snapshot: Arc<Vec<RegisteredObserver>>) {
    if let Some(entries) = Arc::get_mut(&mut snapshot) {
        for entry in entries.drain(..) {
            crate::contained::contain("runtime observer drop", None, || drop(entry.callback));
        }
    }
}

pub(crate) mod runtime_observer_sealed {
    use super::ObservationCallback;

    pub trait Sealed: Send + Sync + 'static {
        fn into_callback(self) -> ObservationCallback;
    }
}

/// Sealed capability accepted by [`crate::Context::observe_runtime`].
///
/// Runtime observers receive the registering [`crate::Context`] for attribution
/// and one immutable committed [`RuntimeObservation`]. Delivery is detached,
/// Runtime-wide, unscoped, parallel, attempt-all, and best-effort.
pub trait RuntimeObserver: runtime_observer_sealed::Sealed {}
impl<T> RuntimeObserver for T where T: runtime_observer_sealed::Sealed {}

pub(crate) struct ObservationHub {
    /// Private cleanup-key space only; never a delivery-order authority.
    next_id: AtomicU64,
    observer_count: AtomicUsize,
    observers: parking_lot::Mutex<Arc<Vec<RegisteredObserver>>>,
    runtime: Arc<crate::runtime::RuntimeBinding>,
    #[cfg(test)]
    records: parking_lot::Mutex<Vec<RuntimeObservation>>,
}

impl ObservationHub {
    pub(crate) fn new(runtime: Arc<crate::runtime::RuntimeBinding>) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            observer_count: AtomicUsize::new(0),
            observers: parking_lot::Mutex::new(Arc::new(Vec::new())),
            runtime,
            #[cfg(test)]
            records: parking_lot::Mutex::new(Vec::new()),
        }
    }
}

struct ObserverPublish<'a> {
    hub: &'a ObservationHub,
    id: u64,
    root: std::sync::Weak<crate::context::Root>,
    axes: crate::context::ContextAxes,
    callback: Option<ObservationCallback>,
    previous: Option<Arc<Vec<RegisteredObserver>>>,
}
impl crate::gated::PublishStep for ObserverPublish<'_> {
    type Output = ();
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        let mut guard = self.hub.observers.lock();
        debug_assert!(
            guard.iter().all(|entry| entry.id != self.id),
            "observer identities are fresh and never reused"
        );
        let mut next = Vec::with_capacity(guard.len() + 1);
        next.extend(guard.iter().cloned());
        next.push(RegisteredObserver {
            id: self.id,
            root: self.root.clone(),
            axes: self.axes.clone(),
            callback: self.callback.take().expect("observer publish runs once"),
        });
        self.previous = Some(std::mem::replace(&mut *guard, Arc::new(next)));
        self.hub.observer_count.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

impl ObservationHub {
    pub(crate) fn register<O>(
        self: &Arc<Self>,
        ctx: &crate::Context,
        observer: O,
    ) -> std::result::Result<(), crate::effect::EffectRegistrationError>
    where
        O: RuntimeObserver,
    {
        self.register_for(ctx, crate::gated::RegistrationGeneration::Current, observer)
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn register_in_generation<O>(
        self: &Arc<Self>,
        ctx: &crate::Context,
        generation: &crate::fiber::GenerationId,
        observer: O,
    ) -> std::result::Result<(), crate::effect::EffectRegistrationError>
    where
        O: RuntimeObserver,
    {
        self.register_for(
            ctx,
            crate::gated::RegistrationGeneration::Exact(generation.clone()),
            observer,
        )
    }

    fn register_for<O>(
        self: &Arc<Self>,
        ctx: &crate::Context,
        generation: crate::gated::RegistrationGeneration,
        observer: O,
    ) -> std::result::Result<(), crate::effect::EffectRegistrationError>
    where
        O: RuntimeObserver,
    {
        let id = crate::runtime::fetch_checked_add_one_u64(&self.next_id, Ordering::Relaxed)
            .expect("Runtime observer identity space exhausted");
        let callback = runtime_observer_sealed::Sealed::into_callback(observer);
        let hub = self.clone();
        let cleanup = crate::effect::sync_cleanup(move || {
            hub.remove(id);
        });
        let mut publish = ObserverPublish {
            hub: self,
            id,
            root: Arc::downgrade(&ctx.root),
            axes: ctx.axes(),
            callback: Some(callback),
            previous: None,
        };
        crate::gated::push_gated_for(ctx.fiber(), generation, cleanup, &mut publish)
            .map_err(|_| crate::effect::EffectRegistrationError::InactiveContext)?;
        release_observer_snapshot(
            publish
                .previous
                .take()
                .expect("successful gated publish populates previous snapshot"),
        );
        Ok(())
    }

    #[inline]
    pub(crate) fn has_observers(&self) -> bool {
        #[cfg(test)]
        {
            true
        }
        #[cfg(not(test))]
        {
            self.observer_count.load(Ordering::Relaxed) > 0
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn active_observer_count(&self) -> usize {
        self.observer_count.load(Ordering::Acquire)
    }

    fn remove(&self, id: u64) {
        let previous = {
            let mut guard = self.observers.lock();
            let index = guard
                .iter()
                .position(|entry| entry.id == id)
                .expect("armed cleanup owns one live observer entry");
            let mut next = Vec::with_capacity(guard.len() - 1);
            for (i, entry) in guard.iter().enumerate() {
                if i != index {
                    next.push(entry.clone());
                }
            }
            let previous = std::mem::replace(&mut *guard, Arc::new(next));
            self.observer_count.fetch_sub(1, Ordering::Release);
            previous
        };
        // The callback may be the last Arc retaining arbitrary observer captures.
        // Destroy it outside observer bookkeeping synchronization under panic containment.
        release_observer_snapshot(previous);
    }

    pub(crate) fn publish(&self, record: RuntimeObservation) {
        #[cfg(test)]
        self.records.lock().push(record.clone());

        if self.observer_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let snapshot = Arc::clone(&*self.observers.lock());
        for entry in snapshot.iter() {
            let Some(root) = entry.root.upgrade() else {
                continue;
            };
            let ctx = entry.axes.bind(&root);
            let callback = Arc::clone(&entry.callback);
            let record = record.clone();
            // The callback context was reconstructed from weak Root + axes;
            // publication owns no source-operation completion dependency.
            self.runtime.spawn_observation(async move {
                let outcome = crate::contained::catch_contained(async move {
                    let result = callback(ctx, record).await;
                    drop(callback);
                    result
                })
                .await;
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => crate::contained::report_text(
                        None,
                        format!("cordis: runtime observer failed: {error}"),
                    ),
                    Err(payload) => crate::contained::report_text(
                        None,
                        format!("cordis: runtime observer panicked: {payload}"),
                    ),
                }
            });
        }
        release_observer_snapshot(snapshot);
    }

    #[cfg(test)]
    pub(crate) fn take(&self) -> Vec<RuntimeObservation> {
        std::mem::take(&mut *self.records.lock())
    }
}

/// A flat read-only projection of one Runtime's current semantic state.
#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    pub(crate) fibers: Vec<FiberSnapshot>,
    pub(crate) services: Vec<ServiceSnapshot>,
}

impl RuntimeSnapshot {
    /// Current root plus Registry-resident ordinary Fibers, in no semantic order.
    pub fn fibers(&self) -> &[FiberSnapshot] {
        &self.fibers
    }
    /// Current occupied Service publication occurrences, in no semantic order.
    pub fn services(&self) -> &[ServiceSnapshot] {
        &self.services
    }
}

/// One self-consistent Fiber record in a Runtime snapshot.
#[derive(Debug, Clone)]
pub struct FiberSnapshot {
    pub(crate) id: FiberId,
    pub(crate) role: FiberRole,
    pub(crate) name: String,
    pub(crate) state: FiberState,
    pub(crate) missing_services: Vec<String>,
}

impl FiberSnapshot {
    /// Opaque correlation identity only; it grants no lookup or control power.
    pub fn id(&self) -> &FiberId {
        &self.id
    }
    /// Root versus ordinary Runtime role.
    pub fn role(&self) -> FiberRole {
        self.role
    }
    /// Display name of the Fiber.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Lifecycle state captured for this record.
    pub fn state(&self) -> FiberState {
        self.state
    }
    /// Missing Service names for this captured Pending record.
    pub fn missing_services(&self) -> &[String] {
        &self.missing_services
    }
}

/// Internal representation of [`ServiceSnapshot`].
#[derive(Clone)]
pub(crate) struct ServiceSnapshotInner {
    pub(crate) id: ServicePublicationId,
    pub(crate) service: String,
    pub(crate) realm: ServiceRealm,
    pub(crate) provider: FiberId,
    pub(crate) visible: bool,
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable: Option<(
        crate::service::PortableContract,
        crate::codec::WireCodecMask,
    )>,
}

/// One current occupied Service publication occurrence.
#[derive(Clone)]
pub struct ServiceSnapshot {
    pub(crate) inner: ServiceSnapshotInner,
}

impl std::fmt::Debug for ServiceSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("ServiceSnapshot");
        s.field("id", &self.inner.id)
            .field("service", &self.inner.service)
            .field("realm", &self.inner.realm)
            .field("provider", &self.inner.provider)
            .field("visible", &self.inner.visible);
        #[cfg(feature = "experimental-foreign")]
        s.field("portable", &self.inner.portable);
        s.finish()
    }
}

impl ServiceSnapshot {
    /// Opaque correlation identity only; it grants no mutation authority.
    pub fn id(&self) -> &ServicePublicationId {
        &self.inner.id
    }
    /// Service contract name.
    pub fn service(&self) -> &str {
        &self.inner.service
    }
    /// Exact Runtime-local Service realm.
    pub fn realm(&self) -> &ServiceRealm {
        &self.inner.realm
    }
    /// Opaque provider Fiber correlation identity.
    pub fn provider(&self) -> &FiberId {
        &self.inner.provider
    }
    /// Whether the occupied occurrence is currently lookup-visible.
    pub fn visible(&self) -> bool {
        self.inner.visible
    }
    /// Returns the published Portable contract and supported wire codec bitmask
    /// if this service occurrence exposes a Portable lane.
    #[cfg(feature = "experimental-foreign")]
    pub fn portable_descriptor(
        &self,
    ) -> Option<(
        &crate::service::PortableContract,
        crate::codec::WireCodecMask,
    )> {
        self.inner
            .portable
            .as_ref()
            .map(|(contract, mask)| (contract, *mask))
    }
}

pub(crate) fn fiber_snapshot(
    root: &crate::context::Root,
    fiber: &crate::fiber::Fiber,
) -> FiberSnapshot {
    let (state, missing_services) = loop {
        let state = fiber.state();
        let missing_services = if state == FiberState::Pending && fiber.is_alive() {
            fiber.missing_from(root)
        } else {
            Vec::new()
        };
        if fiber.state() == state {
            break (state, missing_services);
        }
    };
    FiberSnapshot {
        id: fiber.id().clone(),
        role: FiberRole::Ordinary,
        name: fiber.name.clone(),
        state,
        missing_services,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Context;
    use crate::fiber::Fiber;
    use crate::registry::PluginKey;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;

    #[test]
    fn disposed_record_remains_visible_until_exact_residency_unlink() {
        let ctx = Context::new();
        let fiber = Fiber::new("disposed-before-unlink");
        let id = fiber.id().clone();
        ctx.root
            .registry
            .attach_fiber(PluginKey::Anonymous(41), fiber.clone());

        // Issue 29 fixes the terminal order as Disposed before exact unlink.
        // Reproduce the Issue-41 state/residency relation without timing assumptions;
        // Issue 29 independently proves this state is published before unlink.
        fiber.set_state(FiberState::Disposed);

        let snapshot = ctx.runtime_snapshot();
        let record = snapshot
            .fibers()
            .iter()
            .find(|record| record.id() == &id)
            .unwrap();
        assert_eq!(record.role(), FiberRole::Ordinary);
        assert_eq!(record.state(), FiberState::Disposed);
        assert!(record.missing_services().is_empty());

        fiber.release_residency();
        assert!(
            ctx.runtime_snapshot()
                .fibers()
                .iter()
                .all(|record| record.id() != &id)
        );
    }

    #[derive(Debug)]
    struct ProbeService;
    impl crate::Service for ProbeService {
        const NAME: &'static str = "issue42/probe-service";
    }

    struct LoadingPublisher {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl crate::Plugin for LoadingPublisher {
        type Config = ();
        type Input = ();
        type PrepareError = std::convert::Infallible;
        type ApplyError = std::convert::Infallible;
        fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Self::ApplyError> {
            let _publication = ctx.provide(Arc::new(ProbeService)).unwrap();
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    async fn loading_install_is_not_visibility_but_active_and_unlink_are_committed_records() {
        let ctx = Context::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn({
            let ctx = ctx.clone();
            let entered = entered.clone();
            let release = release.clone();
            async move {
                ctx.spawn(crate::PreparedPlugin::from_input(
                    LoadingPublisher { entered, release },
                    (),
                ))
                .await
                .unwrap()
            }
        });
        entered.notified().await;
        let loading = ctx.root.observations.take();
        assert!(loading.iter().any(|r| matches!(
            r,
            RuntimeObservation::FiberResidency {
                change: ResidencyChange::Admitted,
                ..
            }
        )));
        assert!(loading.iter().any(|r| matches!(
            r,
            RuntimeObservation::FiberState {
                previous: FiberState::Pending,
                current: FiberState::Loading,
                ..
            }
        )));
        assert!(
            !loading
                .iter()
                .any(|r| matches!(r, RuntimeObservation::ServiceVisibility { .. })),
            "Loading occupation alone is not Service visibility"
        );

        release.notify_one();
        let fiber_handle = task.await.unwrap();
        let active = ctx.root.observations.take();
        assert!(active.iter().any(|r| matches!(
            r,
            RuntimeObservation::ServiceVisibility {
                previous: None,
                current: Some(_),
                ..
            }
        )));
        assert!(active.iter().any(|r| matches!(
            r,
            RuntimeObservation::FiberState {
                previous: FiberState::Loading,
                current: FiberState::Active,
                ..
            }
        )));

        fiber_handle.dispose().await.unwrap();
        let disposed = ctx.root.observations.take();
        assert!(disposed.iter().any(|r| matches!(
            r,
            RuntimeObservation::ServiceVisibility {
                previous: Some(_),
                current: None,
                ..
            }
        )));
        assert_eq!(
            disposed
                .iter()
                .filter(|r| matches!(
                    r,
                    RuntimeObservation::FiberResidency {
                        change: ResidencyChange::Removed,
                        ..
                    }
                ))
                .count(),
            1
        );
    }
    }

    struct Ping;
    impl crate::Event for Ping {
        const NAME: &'static str = "issue42/ping";
        type Args = u32;
        type Output = ();
    }
    struct Ask;
    impl crate::Event for Ask {
        const NAME: &'static str = "issue42/ask";
        type Args = u32;
        type Output = u32;
    }
    struct Flow;
    impl crate::Event for Flow {
        const NAME: &'static str = "issue42/flow";
        type Args = u32;
        type Output = u32;
    }

    crate::test_harness::cordis_test! {
    async fn exact_listener_and_primitive_completion_use_semantic_vocabulary() {
        use crate::event::{ListenerOptions, observer_sync, responder_sync};
        let ctx = Context::new();
        let _once = ctx
            .on_with::<Ping, _>(
                observer_sync(|_, _| Ok::<_, std::convert::Infallible>(())),
                ListenerOptions::default().once(),
            )
            .unwrap();
        let _answer = ctx
            .on::<Ask, _>(responder_sync(|_, value| {
                Ok::<_, std::convert::Infallible>(Some(value + 1))
            }))
            .unwrap();
        ctx.root.observations.take();

        ctx.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
        let emitted = ctx.root.observations.take();
        assert!(emitted.iter().any(|r| matches!(r,
            RuntimeObservation::ListenerRegistration { change: ListenerChange::Unregistered, role: ListenerRole::Observer, options, .. }
                if options.is_once())));
        assert!(emitted.iter().any(|r| matches!(
            r,
            RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Emit,
                outcome: DispatchOutcomeKind::Completed,
                ..
            }
        )));

        assert_eq!(
            ctx.query::<Ask>(Routing::Unscoped, 4).await.unwrap(),
            crate::QueryOutcome::Answer(5)
        );
        let answered = ctx.root.observations.take();
        assert!(answered.iter().any(|r| matches!(
            r,
            RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Query,
                outcome: DispatchOutcomeKind::Answered,
                ..
            }
        )));

        let result = ctx
            .waterfall_query::<Flow, Ask, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                7,
                |query| async move {
                    match query {
                        Ok(crate::QueryOutcome::Answer(value)) => Ok(value),
                        _ => Ok(0),
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(result, 8);
        let derived = ctx.root.observations.take();
        let operations = derived
            .iter()
            .filter_map(|record| match record {
                RuntimeObservation::DispatchCompleted { operation, .. } => Some(*operation),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            operations,
            vec![EventOperation::Query, EventOperation::Waterfall]
        );
    }
    }

    struct Plain;
    impl crate::Plugin for Plain {
        type Config = ();
        type Input = ();
        type PrepareError = std::convert::Infallible;
        type ApplyError = std::convert::Infallible;
        fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
            Ok(())
        }
        async fn apply(&self, _: Context, _: &()) -> Result<(), Self::ApplyError> {
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    enum ObserverFailure {
        None,
        Error,
        Panic,
    }

    async fn lifecycle_publication_ledger(mode: ObserverFailure) -> Vec<String> {
        use crate::event::observer;

        let ctx = Context::new();
        let mut entered = None;
        if !matches!(mode, ObserverFailure::None) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let tx = Arc::new(parking_lot::Mutex::new(Some(tx)));
            ctx.observe_runtime(observer(move |_, _| {
                let tx = tx.clone();
                async move {
                    if let Some(tx) = tx.lock().take() {
                        let _ = tx.send(());
                    }
                    match mode {
                        ObserverFailure::Error => {
                            Err::<(), _>(std::io::Error::other("observer error"))
                        }
                        ObserverFailure::Panic => panic!("observer panic"),
                        ObserverFailure::None => unreachable!(),
                    }
                }
            }))
            .unwrap();
            entered = Some(rx);
        }
        // Listener registration is outside the source Fiber lifecycle ledger.
        ctx.root.observations.take();
        let fiber = ctx
            .spawn(crate::PreparedPlugin::from_input(Plain, ()))
            .await
            .unwrap();
        fiber.dispose().await.unwrap();
        if let Some(entered) = entered {
            tokio::time::timeout(std::time::Duration::from_secs(5), entered)
                .await
                .expect("failing observer must actually enter")
                .expect("observer entry sender must remain live");
        }
        assert!(
            ctx.runtime_snapshot()
                .fibers()
                .iter()
                .all(|record| record.role() != FiberRole::Ordinary),
            "source Fiber must leave residency"
        );
        ctx.root
            .observations
            .take()
            .into_iter()
            .filter_map(|record| match record {
                RuntimeObservation::FiberResidency { change, fiber } => {
                    Some(format!("residency:{change:?}:{:?}", fiber.state()))
                }
                RuntimeObservation::FiberState {
                    previous, current, ..
                } => Some(format!("state:{previous:?}->{current:?}")),
                _ => None,
            })
            .collect()
    }

    crate::test_harness::cordis_test! {
    async fn observer_failures_preserve_exact_lifecycle_publication_ledger() {
        let baseline = lifecycle_publication_ledger(ObserverFailure::None).await;
        assert!(
            !baseline.is_empty(),
            "publication ledger must be discriminating"
        );
        assert_eq!(
            lifecycle_publication_ledger(ObserverFailure::Error).await,
            baseline,
            "observer errors cannot alter source lifecycle publications"
        );
        assert_eq!(
            lifecycle_publication_ledger(ObserverFailure::Panic).await,
            baseline,
            "observer panics cannot alter source lifecycle publications"
        );
    }
    }

    crate::test_harness::cordis_test! {
        async fn restart_preserves_residency_while_era_swap_replaces_it_and_manual_withdraw_is_exact() {
            let ctx = Context::new();
            let fiber_handle = ctx
                .spawn(crate::PreparedPlugin::from_input(Plain, ()))
                .await
                .unwrap();
            ctx.root.observations.take();

            fiber_handle.restart().await.unwrap();
            let restarted = ctx.root.observations.take();
            assert!(
                !restarted
                    .iter()
                    .any(|r| matches!(r, RuntimeObservation::FiberResidency { .. })),
                "same-Fiber restart is not a residency transition"
            );

            let old = fiber_handle.id();
            let successor = fiber_handle
                .era_swap(crate::PreparedChange::from_input::<Plain>(()))
                .await
                .unwrap();
            let replaced = ctx.root.observations.take();
            assert!(replaced.iter().any(|r| matches!(r,
                RuntimeObservation::FiberResidency { change: ResidencyChange::Removed, fiber } if fiber.id() == &old)));
            assert!(replaced.iter().any(|r| matches!(r,
                RuntimeObservation::FiberResidency { change: ResidencyChange::Admitted, fiber } if fiber.id() == &successor.id())));

            let publication = ctx.provide(Arc::new(ProbeService)).unwrap();
            let published = ctx.root.observations.take();
            assert!(published.iter().any(|r| matches!(
                r,
                RuntimeObservation::ServiceVisibility {
                    previous: None,
                    current: Some(_),
                    ..
                }
            )));
            publication.remove().unwrap();
            let withdrawn = ctx.root.observations.take();
            assert!(withdrawn.iter().any(|r| matches!(
                r,
                RuntimeObservation::ServiceVisibility {
                    previous: Some(_),
                    current: None,
                    ..
                }
            )));
            let _ = ctx.dispose_fiber_graph_with_outcomes().await;
    }
        }

    crate::test_harness::cordis_test! {
    async fn all_primitive_operations_report_semantic_outcomes() {
        use crate::event::observer_sync;
        let ctx = Context::new();

        ctx.emit_parallel::<Ping>(Routing::Unscoped, 1)
            .await
            .unwrap();
        assert!(ctx.root.observations.take().iter().any(|r| matches!(
            r,
            RuntimeObservation::DispatchCompleted {
                operation: EventOperation::EmitParallel,
                outcome: DispatchOutcomeKind::Completed,
                ..
            }
        )));

        assert_eq!(
            ctx.query::<Ask>(Routing::Unscoped, 1).await.unwrap(),
            crate::QueryOutcome::Miss
        );
        assert!(ctx.root.observations.take().iter().any(|r| matches!(
            r,
            RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Query,
                outcome: DispatchOutcomeKind::Missed,
                ..
            }
        )));

        let _failing = ctx
            .on::<Ping, _>(observer_sync(|_, _| {
                Err::<(), _>(std::io::Error::other("boom"))
            }))
            .unwrap();
        ctx.root.observations.take();
        assert!(
            ctx.emit_parallel::<Ping>(Routing::Unscoped, 2)
                .await
                .is_err()
        );
        assert!(ctx.root.observations.take().iter().any(|r| matches!(
            r,
            RuntimeObservation::DispatchCompleted {
                operation: EventOperation::EmitParallel,
                outcome: DispatchOutcomeKind::Failed,
                ..
            }
        )));

        let failed = ctx
            .waterfall::<Flow, _, _, std::io::Error>(Routing::Unscoped, 3, |_| async {
                Err(std::io::Error::other("tail failed"))
            })
            .await;
        assert!(failed.is_err());
        assert!(ctx.root.observations.take().iter().any(|r| matches!(
            r,
            RuntimeObservation::DispatchCompleted {
                operation: EventOperation::Waterfall,
                outcome: DispatchOutcomeKind::Failed,
                ..
            }
        )));
    }
    }

    struct ObserverPlugin;
    impl crate::Plugin for ObserverPlugin {
        type Config = ();
        type Input = ();
        type PrepareError = std::convert::Infallible;
        type ApplyError = std::convert::Infallible;
        fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Self::ApplyError> {
            ctx.observe_runtime(crate::event::observer_sync(|_, _| {
                Ok::<_, std::convert::Infallible>(())
            }))
            .unwrap();
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    async fn observer_count_tracks_lifecycle_and_short_circuits_lock_when_zero() {
        let ctx = Context::new();
        assert_eq!(ctx.root.observations.active_observer_count(), 0);

        // With zero observers, publish() must short-circuit without acquiring
        // the `observers` Mutex (holding the lock proves no lock acquisition occurs).
        {
            let _held = ctx.root.observations.observers.lock();
            ctx.root
                .observations
                .publish(RuntimeObservation::DispatchCompleted {
                    operation: EventOperation::Emit,
                    event: "zero-observer-fast-path".to_owned(),
                    routing: ObservationRouting::Unscoped,
                    outcome: DispatchOutcomeKind::Completed,
                });
        }

        let first = ctx
            .spawn(crate::PreparedPlugin::from_input(ObserverPlugin, ()))
            .await
            .unwrap();
        assert_eq!(ctx.root.observations.active_observer_count(), 1);

        let second = ctx
            .spawn(crate::PreparedPlugin::from_input(ObserverPlugin, ()))
            .await
            .unwrap();
        assert_eq!(ctx.root.observations.active_observer_count(), 2);

        first.dispose().await.unwrap();
        assert_eq!(ctx.root.observations.active_observer_count(), 1);

        second.dispose().await.unwrap();
        assert_eq!(ctx.root.observations.active_observer_count(), 0);

        // Short-circuit is restored once all observers are disposed.
        {
            let _held = ctx.root.observations.observers.lock();
            ctx.root
                .observations
                .publish(RuntimeObservation::DispatchCompleted {
                    operation: EventOperation::Emit,
                    event: "zero-observer-restored".to_owned(),
                    routing: ObservationRouting::Unscoped,
                    outcome: DispatchOutcomeKind::Completed,
                });
        }
    }
    }

    #[test]
    fn release_observer_snapshot_contains_panicking_capture_drop() {
        struct DropBomb(bool);
        impl Drop for DropBomb {
            fn drop(&mut self) {
                if self.0 {
                    panic!("unshared-observer-capture-drop-panic");
                }
            }
        }

        let ctx = Context::new();
        let bomb = DropBomb(true);
        ctx.observe_runtime(crate::event::observer_sync(move |_, _| {
            let _hold = &bomb;
            Ok::<_, std::convert::Infallible>(())
        }))
        .unwrap();
        assert_eq!(ctx.root.observations.active_observer_count(), 1);

        // Removing the sole registered observer without any in-flight `publish`
        // task makes `previous` the exclusive `Arc` owner (`strong_count == 1`),
        // verifying `release_observer_snapshot` contains `Drop` panics out-of-lock.
        crate::contained::quiet_hook(|| {
            ctx.root.observations.remove(0);
        });
        assert_eq!(ctx.root.observations.active_observer_count(), 0);

        let (orphaned_hub, weak_root) = {
            let ephemeral = Context::new();
            ephemeral
                .observe_runtime(crate::event::observer_sync(|_, _| {
                    Ok::<_, std::convert::Infallible>(())
                }))
                .unwrap();
            (
                ephemeral.root.observations.clone(),
                Arc::downgrade(&ephemeral.root),
            )
        };
        assert_eq!(weak_root.strong_count(), 0);
        orphaned_hub.publish(RuntimeObservation::DispatchCompleted {
            operation: EventOperation::Emit,
            event: "dropped-root-skip".to_owned(),
            routing: ObservationRouting::Unscoped,
            outcome: DispatchOutcomeKind::Completed,
        });
    }
}
