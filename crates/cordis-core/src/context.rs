//! [`Context`] — a cheap immutable view into one Runtime.
//!
//! Behavior is determined only by the shared Runtime, current Fiber, and the
//! three semantic axes carried by the view: isolate, Scope, and intercept.
//! There is no generic Context ancestry or hierarchy for another subsystem to
//! inspect. Each primitive derivation changes only its named axis.
//!
//! - `root: Arc<Root>` — shared Runtime state;
//! - `fiber` — the current Fiber that owns registrations through this view;
//! - `isolate` — the Service-to-realm position;
//! - `scope` — the rooted Event-reachability position;
//! - `intercept` — the ordered Service-configuration position.
//!
//! Cloning copies those positions exactly. Private persistence structures inside
//! an individual axis are representation only and grant no cross-axis meaning.
//!
//! [`fiber`]: crate::fiber
//!
//! Listeners receive a [`Context`] as their first parameter — the
//! registration-time context, cloned per invocation (ADR 0009) — so a
//! listener never needs to capture one.

use crate::events::EventStore;
use crate::fiber::Fiber;
#[cfg(feature = "internal-api")]
use crate::fiber::{FiberState, GenerationId};
use crate::registry::Registry;
use crate::service::ServiceStore;
use std::collections::{HashMap, HashSet};
#[cfg(feature = "experimental-foreign")]
use std::error::Error;
#[cfg(feature = "experimental-foreign")]
use std::future::Future;
use std::sync::Arc;
#[cfg(feature = "internal-api")]
use std::sync::Weak;
use std::sync::atomic::{AtomicU64, Ordering};

/// Private storage key behind an opaque [`crate::ServiceRealm`].
///
/// Keys are allocated from the owning Runtime's counter. `0` is its default
/// realm and allocated realm keys start at 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RealmKey(u64);

impl RealmKey {
    /// The Runtime-local default realm storage key.
    pub(crate) const DEFAULT: Self = Self(0);
}

/// Runtime-local counter for private Service-realm storage keys.
///
/// Each [`Context::new`] owns a fresh counter. Allocated realm keys start at 1;
/// `0` remains the default realm sentinel.
#[derive(Debug, Default)]
pub(crate) struct SnCounters {
    /// Private storage keys for allocated Service realms.
    realm: AtomicU64,
}

impl SnCounters {
    /// Allocated realm keys start at 1 because the default realm uses 0.
    pub(crate) fn next_realm_key(&self) -> RealmKey {
        let previous = crate::runtime::fetch_checked_add_one_u64(&self.realm, Ordering::Relaxed)
            .expect("Service realm identity space exhausted");
        RealmKey(previous + 1)
    }
}

/// Per-runtime state shared by every context handle of one runtime.
#[doc(hidden)]
pub struct Root {
    /// Serializes complete-roster terminal reservation with ordinary Fiber
    /// terminal/replacement claims. It is never held across user code or await.
    pub(crate) harness_terminal_gate: parking_lot::Mutex<()>,
    /// The runtime-wide hook storage (mirrors upstream `EventsService`).
    /// Per-Runtime completion and observation executor binding.
    pub(crate) runtime: Arc<crate::runtime::RuntimeBinding>,
    pub(crate) events: Arc<EventStore>,
    pub(crate) observations: Arc<crate::observation::ObservationHub>,
    pub(crate) updates: Arc<crate::update::UpdateStore>,
    /// Plugin runtimes: where spawned fibers are registered (residency).
    pub(crate) registry: Registry,
    /// Optional reverse acceleration for Fiber-owned exact dependency edges.
    /// Correctness falls back to Registry-resident Fiber authority.
    pub(crate) deps: crate::deps::DependencyIndex,
    /// Service slots SemanticTargets are reconstructed from.
    pub(crate) services: Arc<ServiceStore>,
    #[cfg(feature = "experimental-foreign")]
    pub(crate) capabilities: Arc<crate::capability::PortableCapabilityLedger>,
    #[cfg(feature = "internal-api")]
    pub(crate) mixins: crate::mixin::MixinStore,
    /// The runtime-wide logging state: sequence counters and the
    /// exporter list every [`Context::logger`](crate::Context::logger)
    /// channel feeds (mirrors upstream `LoggerService`).
    pub(crate) logger: Arc<crate::logger::LoggerService>,
    /// Unforgeable membership identity shared by every realm from this Runtime.
    pub(crate) realm_membership: Arc<crate::service::RealmMembership>,
    #[cfg(feature = "internal-api")]
    pub(crate) service_drain_waits: crate::service::DrainWaitGraph,
    /// Opaque Runtime membership carried by public Event Scope capabilities.
    pub(crate) scope_membership: Arc<ScopeMembership>,
    /// The runtime's id space.
    pub(crate) sn: SnCounters,
    /// The ever-active root fiber: backs root-context registrations so they
    /// live for the runtime's lifetime (mirrors upstream's permanently
    /// ACTIVE root fiber, `fiber.ts:200-212`).
    pub(crate) root_fiber: Arc<Fiber>,
}

impl Drop for Root {
    fn drop(&mut self) {
        let unrun = std::mem::take(&mut *self.root_fiber.disposables.lock());
        drop(unrun);
    }
}

impl Root {
    pub(crate) fn dependents_for_edges(&self, edges: &[(String, RealmKey)]) -> Vec<Arc<Fiber>> {
        self.dependents_for_edges_with_retention(edges).0
    }

    pub(crate) fn dependents_for_edges_with_retention(
        &self,
        edges: &[(String, RealmKey)],
    ) -> (Vec<Arc<Fiber>>, Vec<Arc<Fiber>>) {
        if let Some(indexed) = self.deps.dependents_of(edges) {
            return (indexed, Vec::new());
        }

        let retained_snapshot = self.registry.snapshot_fibers();
        let requested = edges
            .iter()
            .map(|(service, realm)| (service.as_str(), *realm))
            .collect::<HashSet<_>>();
        let affected = retained_snapshot
            .iter()
            .filter(|fiber| {
                fiber.is_alive()
                    && fiber
                        .dependency_edges()
                        .iter()
                        .any(|edge| requested.contains(&(edge.service.as_str(), edge.realm)))
            })
            .cloned()
            .collect();
        (affected, retained_snapshot)
    }
}

/// Configuration for creating a Cordis Runtime via [`Context::with_config`].
#[derive(Debug, Default, Clone)]
pub struct RootConfig {
    pub(crate) runtime: Option<tokio::runtime::Handle>,
}

impl RootConfig {
    /// Create a default configuration (captures a multi-thread Tokio runtime if
    /// present, otherwise lazily spawns a single-worker fallback runtime when
    /// needed).
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind this Runtime's completion, cleanup, and observation tasks to an
    /// explicit Tokio [`tokio::runtime::Handle`] instead of lazily spawning an
    /// internal fallback worker thread.
    pub fn with_runtime(mut self, handle: tokio::runtime::Handle) -> Self {
        self.runtime = Some(handle);
        self
    }
}

/// A handle onto one cordis runtime: listener registration, dispatch,
/// effects, services, and plugin spawn.
///
/// Cheap to clone. All clones of one Runtime view share Runtime state while
/// preserving the same current Fiber and semantic axis positions.
#[derive(Clone)]
pub struct Context {
    pub(crate) root: Arc<Root>,
    /// The fiber this handle registers through. Always set: `new()`/`root`
    /// carry the root fiber, plugin apply contexts carry the plugin's
    /// fiber.
    pub(crate) fiber: Arc<Fiber>,
    /// Isolate shadowing layers; `None` selects the default Service realm.
    pub(crate) isolate: Option<Arc<IsolateLayer>>,
    /// This handle's position in the Scope chain; `None` is the root Scope.
    /// `Routing::Scoped` filters delivery by reachability on this chain.
    pub(crate) scope: Option<Arc<ScopeNode>>,
    /// Ordered intercept position; `None` = no intercepts declared. Matching
    /// Service layers are folded outer-to-inner by `resolve_config`.
    pub(crate) intercept: Option<Arc<InterceptLayer>>,
}

/// Root-free semantic axes of a [`Context`], stored inside Runtime-owned tables
/// (`EventStore`, `UpdateStore`, `ObservationHub`) so internal
/// registrations never form a self-retaining `Arc<Root>` cycle.
#[doc(hidden)]
#[derive(Clone)]
pub struct ContextAxes {
    pub(crate) fiber: Arc<Fiber>,
    pub(crate) isolate: Option<Arc<IsolateLayer>>,
    pub(crate) scope: Option<Arc<ScopeNode>>,
    pub(crate) intercept: Option<Arc<InterceptLayer>>,
}

impl Context {
    #[inline]
    pub(crate) fn axes(&self) -> ContextAxes {
        ContextAxes {
            fiber: self.fiber.clone(),
            isolate: self.isolate.clone(),
            scope: self.scope.clone(),
            intercept: self.intercept.clone(),
        }
    }
}

impl ContextAxes {
    #[inline]
    pub(crate) fn bind(&self, root: &Arc<Root>) -> Context {
        Context {
            root: root.clone(),
            fiber: self.fiber.clone(),
            isolate: self.isolate.clone(),
            scope: self.scope.clone(),
            intercept: self.intercept.clone(),
        }
    }
}

/// Opaque core-owned projection of one foreign Context generation.
///
/// The capability retains the Runtime and the three immutable Context axes,
/// but only a weak reference to its exact Fiber allocation and an unforgeable
/// generation identity. Published sibling crates can validate it through the
/// internal seam; they cannot recover a native [`Context`], Root, or Store.
#[doc(hidden)]
#[derive(Clone)]
#[cfg(feature = "internal-api")]
pub struct ForeignContextCapability(Arc<ForeignContextState>);

/// One exact-generation snapshot used for a portable Event registration attempt.
#[doc(hidden)]
#[cfg(feature = "experimental-foreign")]
pub struct PortableEventRegistrationAttempt {
    context: Context,
    generation: GenerationId,
}

#[cfg(feature = "experimental-foreign")]
impl PortableEventRegistrationAttempt {
    /// Attempt one query-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_query(
        self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableQueryEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.context
            .on_portable_query_in_generation(contract, endpoint, options, &self.generation)
    }

    /// Attempt one observer-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_observer(
        self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableQueryEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.context.on_portable_observer_in_generation(
            contract,
            endpoint,
            options,
            &self.generation,
        )
    }

    /// Attempt one mapper-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_mapper(
        self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableQueryEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.context
            .on_portable_mapper_in_generation(contract, endpoint, options, &self.generation)
    }

    /// Attempt one Around-listener commit against the captured generation.
    #[doc(hidden)]
    pub fn on_around(
        self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableAroundEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.context
            .on_portable_around_in_generation(contract, endpoint, options, &self.generation)
    }
}

#[cfg(feature = "internal-api")]
struct ForeignContextState {
    root: Arc<Root>,
    fiber: Weak<Fiber>,
    generation: GenerationId,
    isolate: Option<Arc<IsolateLayer>>,
    scope: Option<Arc<ScopeNode>>,
    intercept: Option<Arc<InterceptLayer>>,
}

/// The exact generation carried by a foreign Context is no longer admitted.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(feature = "internal-api")]
pub struct StaleForeignGeneration;

/// Failure returned when resolving or lazily initializing a Runtime-scoped root
/// service from a [`ForeignContextCapability`].
#[doc(hidden)]
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[cfg(feature = "internal-api")]
pub enum RootServiceInitError {
    /// The caller's foreign Fiber generation is no longer active.
    #[error("foreign handle generation is stale")]
    StaleGeneration,
    /// Publishing the newly constructed root service failed with a non-duplicate error.
    #[error(transparent)]
    Publish(#[from] crate::service::ServicePublishError),
    /// Resolving the root service after publication failed.
    #[error(transparent)]
    Lookup(#[from] crate::service::ServiceLookupError),
}

/// Read-only metadata projected from the exact core-owned Fiber generation.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(feature = "internal-api")]
pub struct ForeignFiberProjection {
    name: String,
    state: FiberState,
    fiber_id: crate::FiberId,
    root_fiber_id: crate::FiberId,
}

#[cfg(feature = "internal-api")]
impl ForeignFiberProjection {
    /// Display name resolved from the real core Fiber.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current lifecycle state published by the real core Fiber.
    pub fn state(&self) -> FiberState {
        self.state
    }

    /// Correlation-only identity of the selected real Fiber.
    pub fn fiber_id(&self) -> &crate::FiberId {
        &self.fiber_id
    }

    /// Correlation-only identity of this Context's Runtime root Fiber.
    ///
    /// Executors may use it to preserve one guest-side root projection per
    /// core Runtime. It grants no lookup or lifecycle authority.
    pub fn root_fiber_id(&self) -> &crate::FiberId {
        &self.root_fiber_id
    }
}

#[cfg(feature = "internal-api")]
impl ForeignContextCapability {
    pub(crate) fn runtime_binding(&self) -> Arc<crate::runtime::RuntimeBinding> {
        self.0.root.runtime.clone()
    }

    pub(crate) async fn wait_generation_closing(&self) {
        let Some(fiber) = self.0.fiber.upgrade() else {
            return;
        };
        crate::FiberHandle::new(fiber)
            .wait_foreign_generation_closing(&self.0.generation)
            .await;
    }

    pub(crate) fn panic_report(
        &self,
        operation: &'static str,
        context: String,
    ) -> Option<crate::framework_task::PanicReport> {
        let (semantic, _) = self.semantic_context().ok()?;
        Some(crate::framework_task::PanicReport {
            logger: semantic
                .root
                .logger
                .logger_for_fiber(&semantic.fiber().name),
            operation,
            context,
        })
    }
    pub(crate) fn capture(context: &Context) -> Result<Self, StaleForeignGeneration> {
        let generation = context
            .fiber
            .capture_generation()
            .map_err(|_| StaleForeignGeneration)?;
        Ok(Self(Arc::new(ForeignContextState {
            root: context.root.clone(),
            fiber: Arc::downgrade(&context.fiber),
            generation,
            isolate: context.isolate.clone(),
            scope: context.scope.clone(),
            intercept: context.intercept.clone(),
        })))
    }

    /// Bind the one executor-owned portable execution domain before guest use.
    #[cfg(feature = "experimental-foreign")]
    pub fn bind_portable_execution_domain(
        &self,
        domain: crate::service::PortableExecutionDomain,
    ) -> Result<(), crate::capability::PortableCapabilityError> {
        self.0
            .fiber
            .upgrade()
            .ok_or(crate::capability::PortableCapabilityError::StaleGeneration)?
            .bind_portable_execution_domain(&self.0.generation, domain)
    }

    /// Initialize native execution or verify an existing reentrant binding.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn ensure_reentrant_execution_domain(
        &self,
    ) -> Result<(), crate::capability::PortableCapabilityError> {
        if self.ensure_portable_execution_domain()?.is_reentrant() {
            Ok(())
        } else {
            Err(crate::capability::PortableCapabilityError::ExecutionDomainBindingConflict)
        }
    }

    /// Initialize a native default for an unbound generation, preserving any executor binding.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    pub fn ensure_portable_execution_domain(
        &self,
    ) -> Result<crate::service::PortableExecutionDomain, crate::capability::PortableCapabilityError>
    {
        self.0
            .fiber
            .upgrade()
            .ok_or(crate::capability::PortableCapabilityError::StaleGeneration)?
            .ensure_portable_execution_domain(&self.0.generation)
            .map_err(|_| crate::capability::PortableCapabilityError::StaleGeneration)
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn portable_execution_domain(
        &self,
    ) -> Result<crate::service::PortableExecutionDomain, crate::service::PortableServiceError> {
        self.0
            .fiber
            .upgrade()
            .ok_or(crate::service::PortableServiceError::StaleGeneration)?
            .portable_execution_domain(&self.0.generation)
            .map_err(|_| crate::service::PortableServiceError::StaleGeneration)?
            .ok_or(crate::service::PortableServiceError::ExecutionDomainUnbound)
    }

    /// Check whether this exact Fiber generation still admits foreign use.
    ///
    /// This is a point-in-time preflight, not an authority reservation. A
    /// later complete semantic operation must accept this capability and
    /// revalidate it at that operation's own commit boundary.
    pub fn validate(&self) -> Result<(), StaleForeignGeneration> {
        let fiber = self.0.fiber.upgrade().ok_or(StaleForeignGeneration)?;
        fiber
            .admits_generation(&self.0.generation)
            .then_some(())
            .ok_or(StaleForeignGeneration)
    }

    pub(crate) fn semantic_context(
        &self,
    ) -> Result<(Context, GenerationId), StaleForeignGeneration> {
        let (fiber, generation) = self.generation_parts()?;
        Ok((
            Context {
                root: self.0.root.clone(),
                fiber,
                isolate: self.0.isolate.clone(),
                scope: self.0.scope.clone(),
                intercept: self.0.intercept.clone(),
            },
            generation,
        ))
    }

    pub(crate) fn generation_parts(
        &self,
    ) -> Result<(Arc<Fiber>, GenerationId), StaleForeignGeneration> {
        let fiber = self.0.fiber.upgrade().ok_or(StaleForeignGeneration)?;
        if !fiber.admits_generation(&self.0.generation) {
            return Err(StaleForeignGeneration);
        }
        Ok((fiber, self.0.generation.clone()))
    }

    /// Enter this exact admitted Fiber generation, returning a [`GenerationContext`]
    /// view for generation-pinned event, scope, realm, and lifecycle operations.
    pub fn enter(&self) -> Result<GenerationContext<'_>, StaleForeignGeneration> {
        let (context, generation) = self.semantic_context()?;
        Ok(GenerationContext {
            context,
            generation,
            capability: self,
        })
    }

    /// Read the authoritative `WireCodecMask` for `event` and `routing` on this Runtime.
    #[doc(hidden)]
    pub fn event_wire_codec_mask(
        &self,
        event: &str,
        routing: &crate::event::Routing,
    ) -> crate::event::WireCodecMask {
        if self.validate().is_err() {
            return crate::event::WireCodecMask::EMPTY;
        }
        if let crate::event::Routing::Scoped(scope) = routing
            && !scope.belongs_to(&self.0.root.scope_membership)
        {
            return crate::event::WireCodecMask::EMPTY;
        }
        self.0.root.events.wire_codec_mask_by_str(event, routing)
    }

    /// Return a `Logger` bound to this Runtime.
    #[doc(hidden)]
    pub fn logger(&self) -> crate::Logger {
        match self.0.fiber.upgrade() {
            Some(fiber) => self.0.root.logger.logger_for_fiber(&fiber.name),
            None => self.0.root.logger.logger_for_fiber("foreign"),
        }
    }

    /// Read the authoritative insertion order of one foreign callback group.
    #[doc(hidden)]
    pub fn registry_fiber_ids<P: crate::Plugin>(
        &self,
        identity: crate::plugin::ForeignRegistryIdentity,
    ) -> Vec<crate::FiberId> {
        self.0
            .root
            .registry
            .snapshot_group(crate::registry::PluginKey::Foreign(
                std::any::TypeId::of::<P>(),
                identity,
            ))
            .into_iter()
            .map(|fiber| fiber.id().clone())
            .collect()
    }

    /// Resolve one callback identity through the owning Runtime's Registry.
    #[doc(hidden)]
    pub fn resolve_registry_identity(
        &self,
        identity: crate::plugin::ForeignRegistryIdentity,
    ) -> crate::plugin::ForeignRegistryIdentity {
        self.0.root.registry.resolve_foreign_identity(identity)
    }

    /// Commit one Runtime-local callback replacement alias atomically within
    /// this capability's exact Fiber generation gate.
    #[doc(hidden)]
    pub fn replace_registry_alias(
        &self,
        source: crate::plugin::ForeignRegistryIdentity,
        target: crate::plugin::ForeignRegistryIdentity,
    ) -> Result<crate::plugin::ForeignRegistryIdentity, StaleForeignGeneration> {
        let fiber = self.0.fiber.upgrade().ok_or(StaleForeignGeneration)?;
        fiber
            .commit_generation_operation(&self.0.generation, || {
                self.0
                    .root
                    .registry
                    .replace_foreign_identity(source, target)
            })
            .map_err(|_| StaleForeignGeneration)
    }

    /// Resolve or lazily initialize one Runtime-scoped root service after
    /// validating this capability's exact Fiber generation.
    #[doc(hidden)]
    pub fn get_or_init_root_service<S: crate::Service>(
        &self,
        init: impl FnOnce() -> Arc<S>,
    ) -> Result<Arc<S>, RootServiceInitError> {
        self.validate()
            .map_err(|_| RootServiceInitError::StaleGeneration)?;
        let root_ctx = Context {
            root: self.0.root.clone(),
            fiber: self.0.root.root_fiber.clone(),
            isolate: None,
            scope: None,
            intercept: None,
        };
        if let Ok(existing) = root_ctx.try_service::<S>() {
            return Ok(existing);
        }
        let instance = init();
        // Atomically gate root-service publication on both this capability's
        // exact generation and `root_fiber` under their mutation gates so a
        // concurrent generation close cannot publish from a stale generation.
        let caller_fiber = self
            .0
            .fiber
            .upgrade()
            .ok_or(RootServiceInitError::StaleGeneration)?;
        let publish = root_ctx
            .provide_with_caller_gate(&caller_fiber, &self.0.generation, instance)
            .map_err(|_| RootServiceInitError::StaleGeneration)?;
        match publish {
            Ok(publication) => {
                publication.detach_root_lifetime();
                root_ctx
                    .try_service::<S>()
                    .map_err(RootServiceInitError::Lookup)
            }
            Err(crate::service::ServicePublishError::DuplicatePublication { .. }) => root_ctx
                .try_service::<S>()
                .map_err(RootServiceInitError::Lookup),
            Err(other) => Err(RootServiceInitError::Publish(other)),
        }
    }

    #[doc(hidden)]
    pub fn registry_identity_referenced(
        &self,
        identity: crate::plugin::ForeignRegistryIdentity,
    ) -> bool {
        self.0.root.registry.foreign_identity_referenced(identity)
    }

    /// Dispose and join only the exact generation captured by this capability.
    #[doc(hidden)]
    pub async fn dispose_generation(&self) -> Result<(), StaleForeignGeneration> {
        let fiber = self.0.fiber.upgrade().ok_or(StaleForeignGeneration)?;
        fiber
            .dispose_foreign_generation(&self.0.generation)
            .await
            .map_err(|()| StaleForeignGeneration)
    }

    pub(crate) fn root(&self) -> &Arc<Root> {
        &self.0.root
    }

    pub(crate) fn isolate_key(&self, name: &str) -> RealmKey {
        self.0
            .isolate
            .as_deref()
            .and_then(|layer| layer.lookup(name))
            .unwrap_or(RealmKey::DEFAULT)
    }

    pub(crate) fn service_parts(
        &self,
        name: &str,
    ) -> Result<(Arc<Root>, Arc<Fiber>, GenerationId, RealmKey), StaleForeignGeneration> {
        let (fiber, generation) = self.generation_parts()?;
        let key = self.isolate_key(name);
        Ok((self.0.root.clone(), fiber, generation, key))
    }

    pub(crate) fn runtime_parts(
        &self,
    ) -> Result<(Arc<Root>, Arc<Fiber>, GenerationId), StaleForeignGeneration> {
        let (fiber, generation) = self.generation_parts()?;
        Ok((self.0.root.clone(), fiber, generation))
    }
}

/// Live generation-pinned view obtained via [`ForeignContextCapability::enter`].
///
/// Holds a validated [`Context`] and its pinned `GenerationId` so event,
/// scope, realm, and fiber-projection operations run against that exact apply
/// generation without duplicating `Context` methods onto [`ForeignContextCapability`].
#[cfg(feature = "internal-api")]
pub struct GenerationContext<'a> {
    context: Context,
    generation: GenerationId,
    capability: &'a ForeignContextCapability,
}

#[cfg(feature = "internal-api")]
impl<'a> GenerationContext<'a> {
    /// Register a typed listener through this exact generation and Context axes.
    pub fn on<E, L>(
        &self,
        listener: L,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError>
    where
        E: crate::event::Event,
        L: crate::event::Listener<E>,
    {
        self.context
            .on_in_generation::<E, L>(listener, &self.generation)
    }

    /// Register a wire-only listener through this exact generation and Context axes.
    pub fn on_wire_with<L>(
        &self,
        event: &str,
        codec_mask: crate::event::WireCodecMask,
        listener: L,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError>
    where
        L: crate::event::Listener<crate::event::WireEvent>,
    {
        self.context.on_wire_with_in_generation(
            event,
            codec_mask,
            listener,
            options,
            crate::gated::RegistrationGeneration::Exact(self.generation.clone()),
        )
    }

    /// Register a prefix-matched wire-only listener through this exact generation and Context axes.
    pub fn on_wire_prefix_with<F, Fut, Err>(
        &self,
        prefix: &str,
        codec_mask: crate::event::WireCodecMask,
        listener: F,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError>
    where
        F: Fn(Context, &str, crate::event::OpaqueWirePayload) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Option<crate::event::OpaqueWirePayload>, Err>>
            + Send
            + 'static,
        Err: std::error::Error + 'static,
    {
        self.context.on_wire_prefix_with_in_generation(
            prefix,
            codec_mask,
            listener,
            options,
            crate::gated::RegistrationGeneration::Exact(self.generation.clone()),
        )
    }

    /// Dispatch a wire-encoded notification through this exact generation.
    pub async fn emit_wire(
        &self,
        event: &str,
        routing: crate::event::Routing,
        payload: crate::event::OpaqueWirePayload,
    ) -> Result<Result<(), crate::event::DispatchError>, StaleForeignGeneration> {
        self.context
            .emit_wire_in_generation(event, routing, payload, &self.generation)
            .await
    }

    /// Dispatch a wire-encoded query through this exact generation.
    pub async fn query_wire(
        &self,
        event: &str,
        routing: crate::event::Routing,
        payload: crate::event::OpaqueWirePayload,
    ) -> Result<
        Result<
            crate::event::QueryOutcome<crate::event::OpaqueWirePayload>,
            crate::event::DispatchError,
        >,
        StaleForeignGeneration,
    > {
        self.context
            .query_wire_in_generation(event, routing, payload, &self.generation)
            .await
    }

    /// Dispatch a wire-encoded waterfall through this exact generation.
    pub async fn waterfall_wire<F, Fut, Err>(
        &self,
        event: &str,
        routing: crate::event::Routing,
        payload: crate::event::OpaqueWirePayload,
        tail: F,
    ) -> Result<
        Result<crate::event::OpaqueWirePayload, crate::event::DispatchError>,
        StaleForeignGeneration,
    >
    where
        F: FnOnce(crate::event::OpaqueWirePayload) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<crate::event::OpaqueWirePayload, Err>>
            + Send
            + 'static,
        Err: std::error::Error + 'static,
    {
        self.context
            .waterfall_wire_in_generation(event, routing, payload, tail, &self.generation)
            .await
    }

    /// Query the authoritative EventStore through this exact generation.
    pub async fn query<E>(
        &self,
        routing: crate::event::Routing,
        args: E::Args,
    ) -> Result<
        Result<crate::event::QueryOutcome<E::Output>, crate::event::DispatchError>,
        StaleForeignGeneration,
    >
    where
        E: crate::event::Event,
        E::Args: Clone,
    {
        self.context
            .query_in_generation::<E>(
                crate::events::EventName::from_static(E::NAME),
                routing,
                args,
                &self.generation,
            )
            .await
    }

    /// Run an identity-tailed waterfall through the authoritative EventStore.
    pub async fn waterfall_identity<E>(
        &self,
        routing: crate::event::Routing,
        args: E::Args,
    ) -> Result<Result<E::Output, crate::event::DispatchError>, StaleForeignGeneration>
    where
        E: crate::event::Event,
        E::Args: Send + 'static,
        E::Output: From<E::Args>,
    {
        self.context
            .waterfall_in_generation::<E, _, _, std::convert::Infallible>(
                crate::events::EventName::from_static(E::NAME),
                routing,
                args,
                |packet| async move { Ok(packet.into()) },
                &self.generation,
            )
            .await
    }

    /// Register an operation-polymorphic listener through this exact generation.
    #[cfg(feature = "experimental-foreign")]
    #[allow(clippy::type_complexity)]
    pub fn on_dynamic_named<E, P, PFut, PErr, A, AFut, AErr>(
        &self,
        event: String,
        plain: P,
        around: A,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError>
    where
        E: crate::event::Event + 'static,
        P: Fn(Context, E::Args) -> PFut + Send + Sync + 'static,
        PFut: Future<Output = Result<Option<E::Output>, PErr>> + Send + 'static,
        PErr: Error + 'static,
        A: Fn(Context, E::Args, crate::event::Next<E>) -> AFut + Send + Sync + 'static,
        AFut: Future<Output = Result<E::Output, AErr>> + Send + 'static,
        AErr: Error + 'static,
    {
        self.context
            .on_dynamic_named_in_generation::<E, _, _, _, _, _, _>(
                event,
                plain,
                around,
                options,
                &self.generation,
            )
    }

    /// Read one live listener position and its list identity for foreign receiver routing.
    #[cfg(feature = "experimental-foreign")]
    pub fn named_emit_candidate<E: crate::event::Event>(
        &self,
        event: String,
        epoch: Option<std::num::NonZeroU32>,
        index: usize,
    ) -> Result<
        Option<(
            std::num::NonZeroU32,
            usize,
            crate::event::ListenerRegistrationId,
        )>,
        StaleForeignGeneration,
    > {
        self.context
            .named_emit_candidate::<E>(event, epoch, index, &self.generation)
    }

    /// Test whether one exact listener is still registered for a named Event.
    #[cfg(feature = "experimental-foreign")]
    pub fn named_listener_is_registered<E: crate::event::Event>(
        &self,
        event: String,
        listener: &crate::event::ListenerRegistrationId,
    ) -> Result<bool, StaleForeignGeneration> {
        self.context
            .named_listener_is_registered::<E>(event, listener, &self.generation)
    }

    /// Deliver a notification in the order selected by foreign receiver routing.
    #[cfg(feature = "experimental-foreign")]
    pub async fn emit_named<E>(
        &self,
        event: String,
        args: E::Args,
        selected: Option<&[crate::event::ListenerRegistrationId]>,
    ) -> Result<Result<(), crate::event::DispatchError>, StaleForeignGeneration>
    where
        E: crate::event::Event,
        E::Args: Clone,
    {
        self.context
            .emit_named_in_generation::<E>(event, args, selected, &self.generation)
            .await
    }

    /// Allocate one fresh opaque Service realm in this Runtime.
    pub fn new_service_realm(&self) -> crate::ServiceRealm {
        crate::ServiceRealm::new(
            self.capability.0.root.realm_membership.clone(),
            self.capability.0.root.sn.next_realm_key(),
        )
    }

    /// Derive a [`ForeignContextCapability`] where `name` resolves to one fresh
    /// private Service realm, preserving the exact generation.
    pub fn with_isolated_service(
        &self,
        name: crate::service::ServiceName,
    ) -> ForeignContextCapability {
        let mut map = HashMap::with_capacity(1);
        map.insert(
            name.as_str().to_owned(),
            crate::ServiceRealm::new(
                self.capability.0.root.realm_membership.clone(),
                self.capability.0.root.sn.next_realm_key(),
            ),
        );
        ForeignContextCapability(Arc::new(ForeignContextState {
            root: self.capability.0.root.clone(),
            fiber: self.capability.0.fiber.clone(),
            generation: self.generation.clone(),
            isolate: Some(Arc::new(IsolateLayer {
                map,
                outer: self.capability.0.isolate.clone(),
            })),
            scope: self.capability.0.scope.clone(),
            intercept: self.capability.0.intercept.clone(),
        }))
    }

    /// Derive a [`ForeignContextCapability`] mapping several Service names into
    /// exact realms in one atomic isolate layer, preserving the exact generation.
    pub fn with_service_realms(
        &self,
        realms: Vec<(crate::service::ServiceName, crate::ServiceRealm)>,
    ) -> Result<ForeignContextCapability, crate::service::RealmMappingError> {
        let mut names = HashSet::with_capacity(realms.len());
        for (name, _) in &realms {
            if !names.insert(name.as_str()) {
                return Err(crate::service::RealmMappingError::DuplicateService {
                    service: name.as_str().to_owned(),
                });
            }
        }
        for (name, realm) in &realms {
            if !realm.belongs_to(&self.capability.0.root.realm_membership) {
                return Err(crate::service::RealmMappingError::ForeignRealm {
                    service: name.as_str().to_owned(),
                });
            }
        }
        let map = realms
            .into_iter()
            .map(|(name, realm)| (name.as_str().to_owned(), realm))
            .collect();
        Ok(ForeignContextCapability(Arc::new(ForeignContextState {
            root: self.capability.0.root.clone(),
            fiber: self.capability.0.fiber.clone(),
            generation: self.generation.clone(),
            isolate: Some(Arc::new(IsolateLayer {
                map,
                outer: self.capability.0.isolate.clone(),
            })),
            scope: self.capability.0.scope.clone(),
            intercept: self.capability.0.intercept.clone(),
        })))
    }

    /// Project this exact generation's opaque Runtime-local Event [`Scope`].
    pub fn scope(&self) -> Scope {
        Scope {
            membership: self.capability.0.root.scope_membership.clone(),
            layer: self.capability.0.scope.clone(),
        }
    }

    /// Derive one child Event [`Scope`] on this capability, preserving the exact generation.
    pub fn with_child_scope(&self) -> ForeignContextCapability {
        ForeignContextCapability(Arc::new(ForeignContextState {
            root: self.capability.0.root.clone(),
            fiber: self.capability.0.fiber.clone(),
            generation: self.generation.clone(),
            isolate: self.capability.0.isolate.clone(),
            scope: Some(ScopeNode::derive(self.capability.0.scope.as_ref())),
            intercept: self.capability.0.intercept.clone(),
        }))
    }

    /// Capture one exact-generation portable Event registration snapshot.
    #[cfg(feature = "experimental-foreign")]
    pub fn portable_event_registration_attempt(&self) -> PortableEventRegistrationAttempt {
        PortableEventRegistrationAttempt {
            context: self.context.clone(),
            generation: self.generation.clone(),
        }
    }

    /// Register one generated portable query listener in this exact generation.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_query(
        &self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableQueryEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.portable_event_registration_attempt()
            .on_query(contract, endpoint, options)
    }

    /// Register one generated portable observer listener in this exact generation.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_observer(
        &self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableQueryEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.portable_event_registration_attempt()
            .on_observer(contract, endpoint, options)
    }

    /// Register one generated portable mapper listener in this exact generation.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_mapper(
        &self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableQueryEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.portable_event_registration_attempt()
            .on_mapper(contract, endpoint, options)
    }

    /// Register one generated portable Around listener in this exact generation.
    #[cfg(feature = "experimental-foreign")]
    pub fn on_portable_around(
        &self,
        contract: crate::event::PortableEventContract,
        endpoint: Arc<dyn crate::event::PortableAroundEndpoint>,
        options: crate::event::ListenerOptions,
    ) -> Result<crate::event::ListenerRegistration, crate::event::ListenerRegistrationError> {
        self.portable_event_registration_attempt()
            .on_around(contract, endpoint, options)
    }

    /// Query one generated portable Event in this exact generation.
    #[cfg(feature = "experimental-foreign")]
    pub async fn query_portable(
        &self,
        contract: crate::event::PortableEventContract,
        routing: crate::event::Routing,
        args: crate::service::ValuePacket,
    ) -> Result<
        Result<
            crate::event::QueryOutcome<crate::service::ValuePacket>,
            crate::event::DispatchError,
        >,
        StaleForeignGeneration,
    > {
        self.context
            .query_portable_in_generation(contract, routing, args, &self.generation)
            .await
    }

    /// Run one generated portable waterfall in this exact generation.
    #[cfg(feature = "experimental-foreign")]
    pub async fn waterfall_portable<F, Fut>(
        &self,
        contract: crate::event::PortableEventContract,
        routing: crate::event::Routing,
        args: crate::service::ValuePacket,
        tail: F,
    ) -> Result<
        Result<crate::service::ValuePacket, crate::event::DispatchError>,
        StaleForeignGeneration,
    >
    where
        F: FnOnce(crate::service::ValuePacket) -> Fut + Send + 'static,
        Fut: Future<
                Output = Result<crate::service::ValuePacket, crate::event::PortableAroundFailure>,
            > + Send
            + 'static,
    {
        self.context
            .waterfall_portable_in_generation(contract, routing, args, tail, &self.generation)
            .await
    }

    /// Snapshot non-authoritative metadata from the exact admitted generation.
    pub fn fiber_projection(&self) -> ForeignFiberProjection {
        ForeignFiberProjection {
            name: self.context.fiber.name.clone(),
            state: self.context.fiber.state(),
            fiber_id: self.context.fiber.id().clone(),
            root_fiber_id: self.capability.0.root.root_fiber.id().clone(),
        }
    }

    /// Returns the opaque non-zero correlation token for this exact generation.
    pub fn generation_token(&self) -> u64 {
        self.generation.as_token()
    }

    /// Captures a read-only [`crate::observation::RuntimeSnapshot`] through this generation.
    pub fn runtime_snapshot(&self) -> crate::observation::RuntimeSnapshot {
        self.context.runtime_snapshot()
    }

    /// Projects the effective [`crate::ServiceRealm`] selected for `name` by this view.
    #[cfg(feature = "experimental-foreign")]
    pub fn effective_service_realm(&self, name: &str) -> crate::ServiceRealm {
        self.context.effective_service_realm(name)
    }

    /// Registers a runtime observer bound to this exact generation's lifecycle.
    pub fn observe_runtime<O>(
        &self,
        observer: O,
    ) -> Result<(), crate::effect::EffectRegistrationError>
    where
        O: crate::observation::RuntimeObserver,
    {
        self.context
            .observe_runtime_in_generation(observer, &self.generation)
    }
}

impl Context {
    /// Select `fiber` as the current Fiber while preserving all three semantic
    /// axes exactly. Effects, listeners, and services registered through the
    /// result attach to that Fiber's current open generation.
    pub(crate) fn with_fiber(&self, fiber: Arc<Fiber>) -> Context {
        Context {
            root: self.root.clone(),
            fiber,
            isolate: self.isolate.clone(),
            scope: self.scope.clone(),
            intercept: self.intercept.clone(),
        }
    }

    /// Create a fresh runtime and its root context.
    ///
    /// Every [`Context`] derived from this one shares the same hook store,
    /// services, and registry — a listener registered through any handle of
    /// the runtime dispatches through all of them. Registrations made on
    /// the returned handle itself attach to the permanently active root Fiber.
    /// The view selects the Runtime's default Service realm, root Scope, and
    /// empty intercept position.
    #[allow(
        clippy::new_without_default,
        reason = "v3 requires explicit Runtime construction and removes Context::default"
    )]
    pub fn new() -> Self {
        Self::with_config(RootConfig::default())
    }

    /// Create a fresh runtime and its root context with explicit configuration.
    pub fn with_config(config: RootConfig) -> Self {
        let runtime = crate::runtime::RuntimeBinding::new(config.runtime);
        let sn = SnCounters::default();
        let root_fiber = Fiber::root(runtime.clone());
        let root = Arc::new(Root {
            harness_terminal_gate: parking_lot::Mutex::new(()),
            observations: Arc::new(crate::observation::ObservationHub::new(runtime.clone())),
            runtime,
            events: Arc::new(EventStore::new()),
            updates: Arc::new(crate::update::UpdateStore::new()),
            registry: Registry::new(),
            deps: crate::deps::DependencyIndex::new(),
            services: Arc::new(ServiceStore::new()),
            #[cfg(feature = "experimental-foreign")]
            capabilities: Arc::new(crate::capability::PortableCapabilityLedger::default()),
            #[cfg(feature = "internal-api")]
            mixins: crate::mixin::MixinStore::new(),
            logger: Arc::new(crate::logger::LoggerService::new()),
            realm_membership: Arc::new(crate::service::RealmMembership::new()),
            #[cfg(feature = "internal-api")]
            service_drain_waits: crate::service::DrainWaitGraph::default(),
            scope_membership: Arc::new(ScopeMembership),
            sn,
            root_fiber,
        });
        Self {
            fiber: root.root_fiber.clone(),
            isolate: None,
            scope: None,
            intercept: None,
            root,
        }
    }

    /// The Runtime's root Context: a live handle at the root Scope, carrying
    /// the default isolate/intercept positions and permanently active root Fiber
    /// — registrations through it live for the runtime's lifetime
    /// (mirrors upstream `ctx.root`, `context.ts:40`).
    ///
    /// Dropping the returned value is almost always a bug — derive and use
    /// it. Reachable from any derived view, this is how an isolated Context
    /// returns to the default Service realm.
    #[must_use = "a derived context that is dropped has no effect"]
    pub fn root(&self) -> Self {
        Self {
            root: self.root.clone(),
            fiber: self.root.root_fiber.clone(),
            isolate: None,
            scope: None,
            intercept: None,
        }
    }

    /// Subscribe to immutable postcommit Runtime observations.
    /// Delivery is detached, Runtime-wide, unscoped, parallel, attempt-all, and best-effort.
    pub fn observe_runtime<O>(
        &self,
        observer: O,
    ) -> std::result::Result<(), crate::effect::EffectRegistrationError>
    where
        O: crate::observation::RuntimeObserver,
    {
        self.root.observations.register(self, observer)
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn observe_runtime_in_generation<O>(
        &self,
        observer: O,
        generation: &crate::fiber::GenerationId,
    ) -> std::result::Result<(), crate::effect::EffectRegistrationError>
    where
        O: crate::observation::RuntimeObserver,
    {
        self.root
            .observations
            .register_in_generation(self, generation, observer)
    }

    /// Capture a flat read-only projection of this Runtime's current state.
    ///
    /// Records are individually self-consistent, but the Fiber and Service
    /// collections are unordered, are not one globally linearizable instant,
    /// and need not be referentially closed. The snapshot is current-state
    /// diagnostics only: it provides no history, replay, lookup, or control.
    pub fn runtime_snapshot(&self) -> crate::observation::RuntimeSnapshot {
        use crate::fiber::{FiberRole, FiberState};
        use crate::observation::{FiberSnapshot, RuntimeSnapshot, ServiceSnapshot};

        let mut fibers = Vec::new();
        fibers.push(FiberSnapshot {
            id: self.root.root_fiber.id().clone(),
            role: FiberRole::Root,
            name: self.root.root_fiber.name.clone(),
            state: FiberState::Active,
            missing_services: Vec::new(),
        });
        fibers.extend(
            self.root
                .registry
                .snapshot_fibers()
                .into_iter()
                .map(|fiber| crate::observation::fiber_snapshot(&self.root, &fiber)),
        );

        let services = self
            .root
            .services
            .snapshot_occurrences()
            .into_iter()
            .map(|record| ServiceSnapshot {
                inner: crate::observation::ServiceSnapshotInner {
                    id: crate::observation::ServicePublicationId(record.id),
                    service: record.service,
                    realm: crate::ServiceRealm::new(
                        self.root.realm_membership.clone(),
                        record.realm,
                    ),
                    provider: record.provider,
                    visible: record.visible,
                    #[cfg(feature = "experimental-foreign")]
                    portable: record.portable,
                },
            })
            .collect();

        RuntimeSnapshot { fibers, services }
    }

    /// The fiber this handle registers through (crate-internal callers
    /// only; consumers observe fibers through [`FiberHandle`](crate::FiberHandle)).
    pub(crate) fn fiber(&self) -> &Arc<Fiber> {
        &self.fiber
    }

    /// Resolve the exact storage key selected by this view's isolate position.
    /// The nearest explicit mapping wins; an unmapped name selects the Runtime's
    /// default realm. No Context, Scope, or lifecycle ancestry participates.
    pub(crate) fn isolate_key(&self, name: &str) -> RealmKey {
        self.isolate
            .as_deref()
            .and_then(|layer| layer.lookup(name))
            .unwrap_or(RealmKey::DEFAULT)
    }

    /// Allocate one fresh opaque Service realm in this Context's Runtime.
    ///
    /// A realm is only a placement identity. It carries no Service name,
    /// hierarchy, fallback rule, Event reachability, or textual rendezvous
    /// policy. Use [`Context::with_service_realms`] to map Service names to
    /// allocated realms.
    pub fn new_service_realm(&self) -> crate::ServiceRealm {
        crate::ServiceRealm::new(
            self.root.realm_membership.clone(),
            self.root.sn.next_realm_key(),
        )
    }

    /// Project the exact Service realm currently selected for `name` by this Context's isolate axis.
    #[cfg(feature = "experimental-foreign")]
    pub fn effective_service_realm(&self, name: &str) -> crate::ServiceRealm {
        crate::ServiceRealm::new(self.root.realm_membership.clone(), self.isolate_key(name))
    }

    /// Derive a Context where the Service literally named `name` resolves to
    /// one fresh private realm — the day-one successor of upstream
    /// `ctx.isolate(name)` (`context.ts:65-69`; the rename is ADR 0008).
    ///
    /// **`name` is a Service name, not a realm label.** It selects which
    /// Service the derived view maps; every other Service keeps its inherited
    /// mapping or the Runtime's default realm. Calling `with_isolated_service`
    /// twice yields two independent realms for that Service.
    ///
    /// The tempting `with_isolated_service("tenant-a")` reading isolates
    /// nothing: no service is named `"tenant-a"`, so two providers of
    /// e.g. `cache` spawned from such views land in one default-realm slot and
    /// the second fails with
    /// [`ServicePublishError::DuplicatePublication`](crate::service::ServicePublishError::DuplicatePublication).
    /// Isolate the service, not the tenant:
    ///
    /// ```
    /// use cordis_core::{Context, Service};
    /// use std::sync::Arc;
    ///
    /// struct Cache { tenant: &'static str }
    /// impl Service for Cache { const NAME: &'static str = "cache"; }
    ///
    /// # fn main() -> Result<(), cordis_core::BoxError> {
    /// let ctx = Context::new();
    ///
    /// // The tenant is the handle; the argument names the service whose
    /// // slot to privatize. Same name, two private slots.
    /// let tenant_a = ctx.with_isolated_service(Cache::NAME);
    /// let tenant_b = ctx.with_isolated_service(Cache::NAME);
    ///
    /// tenant_a.provide(Arc::new(Cache { tenant: "a" }))?;
    /// tenant_b.provide(Arc::new(Cache { tenant: "b" }))?;
    ///
    /// assert_eq!(tenant_a.try_service::<Cache>()?.tenant, "a");
    /// assert_eq!(tenant_b.try_service::<Cache>()?.tenant, "b");
    /// // The default realm never saw a provider — isolation cuts both ways.
    /// assert!(ctx.try_service::<Cache>().is_err());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// This is the direct fresh-private operation: every call chooses a new
    /// realm and changes only the isolate axis. To join an exact Service slot,
    /// allocate and reuse a realm through [`Context::with_service_realms`].
    #[must_use = "a derived context that is dropped has no effect"]
    pub fn with_isolated_service(&self, name: &str) -> Self {
        let mut map = HashMap::new();
        map.insert(name.to_owned(), self.new_service_realm());
        self.derive_isolate(map)
    }

    /// Derive a Context mapping several Service names into exact realms in
    /// one atomic isolate layer; lookup shadows nearest-layer-first exactly like
    /// [`Context::with_isolated_service`], and names absent from `realms`
    /// retain the source view's mapping or the Runtime default.
    ///
    /// The complete batch is validated before a Context is derived. Duplicate
    /// Service names are rejected before foreign-Runtime membership is checked;
    /// either failure leaves the source Context unchanged.
    #[must_use = "a derived context that is dropped has no effect"]
    pub fn with_service_realms<I, K>(
        &self,
        realms: I,
    ) -> std::result::Result<Self, crate::service::RealmMappingError>
    where
        I: IntoIterator<Item = (K, crate::ServiceRealm)>,
        K: Into<String>,
    {
        // Conversion is user code. Complete it before validation so a panic or
        // reentrant call cannot leave a partial layer behind.
        let pairs: Vec<(String, crate::ServiceRealm)> = realms
            .into_iter()
            .map(|(name, realm)| (name.into(), realm))
            .collect();

        let mut names = HashSet::with_capacity(pairs.len());
        for (name, _) in &pairs {
            if !names.insert(name.as_str()) {
                return Err(crate::service::RealmMappingError::DuplicateService {
                    service: name.clone(),
                });
            }
        }

        for (name, realm) in &pairs {
            if !realm.belongs_to(&self.root.realm_membership) {
                return Err(crate::service::RealmMappingError::ForeignRealm {
                    service: name.clone(),
                });
            }
        }

        Ok(self.derive_isolate(pairs.into_iter().collect()))
    }

    /// Shared derive tail for isolate-family derivations: advance only the
    /// isolate position while preserving current Fiber, Scope, and intercept.
    fn derive_isolate(&self, map: HashMap<String, crate::ServiceRealm>) -> Self {
        Self {
            root: self.root.clone(),
            fiber: self.fiber.clone(),
            isolate: Some(Arc::new(IsolateLayer {
                map,
                outer: self.isolate.clone(),
            })),
            scope: self.scope.clone(),
            intercept: self.intercept.clone(),
        }
    }

    /// Return this Context's opaque Runtime-local Event routing position.
    #[must_use]
    pub fn scope(&self) -> Scope {
        Scope {
            membership: self.root.scope_membership.clone(),
            layer: self.scope.clone(),
        }
    }

    /// Derive one child Event [`Scope`] while preserving this Context's
    /// Fiber, isolate, and intercept positions exactly.
    ///
    /// A dispatch routed to the child's scope can reach registrations on
    /// this Context's scope and the child itself, but not registrations on
    /// sibling or descendant scopes unless they are explicitly global.
    #[must_use = "a derived context that is dropped has no effect"]
    pub fn with_child_scope(&self) -> Self {
        Self {
            root: self.root.clone(),
            fiber: self.fiber.clone(),
            isolate: self.isolate.clone(),
            scope: Some(ScopeNode::derive(self.scope.as_ref())),
            intercept: self.intercept.clone(),
        }
    }

    /// Derive a Context with one new innermost prepared layer for Service `S`.
    ///
    /// This changes only the intercept axis and performs no source preparation
    /// or lifecycle work.
    #[must_use = "a derived Context that is dropped has no effect"]
    pub fn with_intercept<S: crate::ConfigurableService>(&self, layer: S::Layer) -> Context {
        self.with_configured_intercept(
            S::NAME.to_owned(),
            crate::plugin::ConfiguredLayer::new::<S, _>(layer),
        )
    }

    pub(crate) fn with_configured_intercept(
        &self,
        name: String,
        configured: crate::plugin::ConfiguredLayer,
    ) -> Context {
        Self {
            root: self.root.clone(),
            fiber: self.fiber.clone(),
            isolate: self.isolate.clone(),
            intercept: Some(Arc::new(InterceptLayer {
                name,
                configured,
                outer: self.intercept.clone(),
            })),
            scope: self.scope.clone(),
        }
    }

    /// Resolve a ConfigurableService from an optional base, every matching
    /// intercept layer in outer-to-inner order, and an optional operation head.
    ///
    /// Layer collection and Service-owned composition run synchronously with
    /// no framework lock held.
    pub fn resolve_config<S: crate::ConfigurableService>(
        &self,
        base: Option<&S::Layer>,
        head: Option<&S::Layer>,
    ) -> std::result::Result<S::Resolved, crate::service::ConfigResolutionError<S::ComposeError>>
    {
        let mut configured = Vec::new();
        let mut node = self.intercept.as_deref();
        while let Some(current) = node {
            if current.name == S::NAME {
                if !current.configured.matches::<S>() {
                    return Err(crate::service::ConfigResolutionError::ContractMismatch {
                        service: S::NAME,
                    });
                }
                configured.push(&current.configured);
            }
            node = current.outer.as_deref();
        }
        configured.reverse();

        let layers = configured.into_iter().map(|layer| {
            layer
                .downcast_ref::<S::Layer>()
                .expect("matching Service contracts retain their declared Layer type")
        });
        S::compose_config(base, layers, head)
            .map_err(crate::service::ConfigResolutionError::Compose)
    }
}

/// Unforgeable membership shared by every Scope capability of one Runtime.
#[derive(Debug)]
pub(crate) struct ScopeMembership;

/// Opaque Runtime-local Event routing position.
#[derive(Clone)]
pub struct Scope {
    pub(crate) membership: Arc<ScopeMembership>,
    pub(crate) layer: Option<Arc<ScopeNode>>,
}

impl Scope {
    pub(crate) fn belongs_to(&self, membership: &Arc<ScopeMembership>) -> bool {
        Arc::ptr_eq(&self.membership, membership)
    }
}

impl std::fmt::Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Scope(..)")
    }
}

/// One node of the Scope chain. Only [`Context::with_child_scope`] appends
/// a node; isolate and intercept derivations preserve the chain unchanged.
/// `new()` and `root()` start at the root Scope (`None`). Scoped dispatch
/// walks this chain by pointer identity.
#[derive(Debug)]
pub(crate) struct ScopeNode {
    parent: Option<Arc<ScopeNode>>,
}

impl ScopeNode {
    /// Whether `head` (a hook's registration-time scope) is reachable from
    /// this chain, i.e. the hook was registered on an ancestor-or-self
    /// scope of this node.
    pub(crate) fn reaches(self: &Arc<Self>, head: &Arc<ScopeNode>) -> bool {
        let mut node: Option<&Arc<ScopeNode>> = Some(self);
        while let Some(current) = node {
            if Arc::ptr_eq(current, head) {
                return true;
            }
            node = current.parent.as_ref();
        }
        false
    }

    fn derive(parent: Option<&Arc<ScopeNode>>) -> Arc<ScopeNode> {
        Arc::new(ScopeNode {
            parent: parent.cloned(),
        })
    }
}

/// Persistent representation of one isolate position. `outer` belongs only to
/// this axis and is folded nearest-first; it is not Context ancestry and carries
/// no Scope, lifecycle, authorization, or Service-provider fallback meaning.
#[derive(Debug)]
pub(crate) struct IsolateLayer {
    map: HashMap<String, crate::ServiceRealm>,
    outer: Option<Arc<IsolateLayer>>,
}

impl IsolateLayer {
    /// Nearest-layer-wins lookup; `None` when no layer defines `name`.
    fn lookup(&self, key: &str) -> Option<RealmKey> {
        let mut node = Some(self);
        while let Some(current) = node {
            if let Some(id) = current.map.get(key) {
                return Some(id.key());
            }
            node = current.outer.as_deref();
        }
        None
    }
}

/// One prepared Service configuration layer plus the next outer intercept
/// layer. This chain represents only the ordered intercept axis; it is not a
/// generic Context hierarchy.
pub(crate) struct InterceptLayer {
    name: String,
    configured: crate::plugin::ConfiguredLayer,
    outer: Option<Arc<InterceptLayer>>,
}

#[cfg(test)]
mod tests {
    use super::SnCounters;
    use std::sync::atomic::Ordering;

    #[test]
    fn realm_key_exhaustion_refuses_to_reuse_an_identity() {
        let counters = SnCounters::default();
        counters.realm.store(u64::MAX, Ordering::Relaxed);

        assert!(
            std::panic::catch_unwind(|| counters.next_realm_key()).is_err(),
            "exhaustion must stop allocation before the default or an existing realm can repeat"
        );
    }
}

#[cfg(test)]
mod issue26_tests {
    use super::*;
    use crate::fiber::DependencyEdge;
    use crate::registry::PluginKey;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use crate::{InjectSpec, Plugin, PreparedPlugin, Service};
    use std::convert::Infallible;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FallbackService;
    impl Service for FallbackService {
        const NAME: &'static str = "issue26-fallback-service";
    }

    struct FallbackDependent(Arc<AtomicUsize>);
    impl Plugin for FallbackDependent {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn inject(&self) -> InjectSpec {
            InjectSpec::none().require(FallbackService::NAME)
        }

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn apply(
            &self,
            _ctx: Context,
            _prepared: &(),
        ) -> impl Future<Output = Result<(), Infallible>> + Send {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        }
    }

    #[test]
    fn incomplete_dependency_projection_falls_back_to_fiber_owned_edges() {
        let ctx = Context::new();
        let fiber = Fiber::new_with_edges(
            "dependent",
            vec![DependencyEdge::new("svc".to_owned(), RealmKey::DEFAULT)],
        );
        ctx.root
            .registry
            .attach_fiber(PluginKey::Anonymous(26), fiber.clone());
        ctx.root.deps.register(&fiber);
        ctx.root.deps.disable_for_test();

        let affected = ctx
            .root
            .dependents_for_edges(&[("svc".to_owned(), RealmKey::DEFAULT)]);
        assert_eq!(affected.len(), 1);
        assert_eq!(affected[0].id(), fiber.id());

        let residents = ctx.root.registry.snapshot_fibers();
        ctx.root.deps.rebuild_for_test(&residents);
        let rebuilt = ctx
            .root
            .dependents_for_edges(&[("svc".to_owned(), RealmKey::DEFAULT)]);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].id(), fiber.id());
    }

    crate::test_harness::cordis_test! {
        async fn disabled_projection_preserves_service_settlement() {
            let ctx = Context::new();
            let applies = Arc::new(AtomicUsize::new(0));
            let dependent = ctx
                .spawn(PreparedPlugin::from_input(
                    FallbackDependent(applies.clone()),
                    (),
                ))
                .await
                .unwrap();
            assert_eq!(dependent.state(), crate::FiberState::Pending);

            ctx.root.deps.disable_for_test();
            let _publication = ctx.provide(Arc::new(FallbackService)).unwrap();

            assert_eq!(dependent.ready().await.unwrap(), crate::FiberState::Active);
            assert_eq!(applies.load(Ordering::SeqCst), 1);
            let _ = ctx.dispose_fiber_graph_with_outcomes().await;
    }
        }
}

#[cfg(test)]
mod critical_section_tests {
    use super::Context;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ReentrantRealmName {
        ctx: Context,
        converted: Arc<AtomicUsize>,
    }

    impl From<ReentrantRealmName> for String {
        fn from(value: ReentrantRealmName) -> Self {
            let snapshot = value.ctx.runtime_snapshot();
            assert!(!snapshot.fibers().is_empty());
            value.converted.fetch_add(1, Ordering::SeqCst);
            "issue55/conversion".to_owned()
        }
    }

    struct ReentrantConfig;
    impl crate::Service for ReentrantConfig {
        const NAME: &'static str = "issue55/config-compose";
    }
    impl crate::ConfigurableService for ReentrantConfig {
        type Config = Context;
        type Layer = Context;
        type Resolved = ();
        type PrepareError = std::convert::Infallible;
        type ComposeError = std::convert::Infallible;

        fn prepare_config(config: Self::Config) -> Result<Self::Layer, Self::PrepareError> {
            assert!(!config.runtime_snapshot().fibers().is_empty());
            Ok(config)
        }

        fn compose_config<'a>(
            base: Option<&'a Self::Layer>,
            layers: impl IntoIterator<Item = &'a Self::Layer>,
            head: Option<&'a Self::Layer>,
        ) -> Result<Self::Resolved, Self::ComposeError> {
            for ctx in base.into_iter().chain(layers).chain(head) {
                assert!(!ctx.runtime_snapshot().fibers().is_empty());
            }
            Ok(())
        }
    }

    #[test]
    fn configuration_prepare_and_compose_can_reenter_runtime_observation() {
        use crate::ConfigurableService;
        let ctx = Context::new();
        let prepared = ReentrantConfig::prepare_config(ctx.clone()).unwrap();
        ctx.resolve_config::<ReentrantConfig>(Some(&prepared), None)
            .unwrap();
    }

    #[test]
    fn realm_name_conversion_can_reenter_runtime_observation() {
        let ctx = Context::new();
        let converted = Arc::new(AtomicUsize::new(0));
        let realm = ctx.new_service_realm();
        let mapped = ctx
            .with_service_realms([(
                ReentrantRealmName {
                    ctx: ctx.clone(),
                    converted: converted.clone(),
                },
                realm,
            )])
            .unwrap();
        assert_eq!(converted.load(Ordering::SeqCst), 1);
        drop(mapped);
    }

    #[test]
    fn root_drop_breaks_root_fiber_disposables_self_cycle() {
        let canary = Arc::new(());
        let weak_canary = Arc::downgrade(&canary);
        let weak_root_fiber = {
            let ctx = Context::new();
            let root_fiber = ctx.root.root_fiber.clone();
            let weak_fiber = Arc::downgrade(&root_fiber);
            let _reg = ctx
                .effect_sync(move || {
                    let _keep_cycle = &root_fiber;
                    let _keep_canary = &canary;
                })
                .expect("root effect_sync admits on live root fiber");
            weak_fiber
        };
        assert!(
            weak_canary.upgrade().is_none(),
            "Root::drop must clear root_fiber.disposables to release captured closures"
        );
        assert!(
            weak_root_fiber.upgrade().is_none(),
            "Root::drop must break root_fiber -> disposables -> Arc<Fiber> retention cycle"
        );
    }

    #[cfg(feature = "internal-api")]
    use crate::test_harness as harness;

    #[cfg(feature = "internal-api")]
    harness::cordis_test! {
        async fn generation_context_token_and_runtime_observer_track_exact_generation() {
            struct TokenObsSvc;
            impl crate::Service for TokenObsSvc {
                const NAME: &'static str = "cordis.core.test.gen_token_obs";
            }

            struct CaptureCap(Arc<parking_lot::Mutex<Option<crate::__internal::ForeignContextCapability>>>);
            impl crate::Plugin for CaptureCap {
                type Config = ();
                type Input = ();
                type PrepareError = std::convert::Infallible;
                type ApplyError = std::convert::Infallible;

                fn prepare(&self, (): ()) -> Result<(), std::convert::Infallible> {
                    Ok(())
                }

                fn apply(
                    &self,
                    ctx: Context,
                    (): &(),
                ) -> impl std::future::Future<Output = Result<(), std::convert::Infallible>> + Send {
                    *self.0.lock() = crate::__internal::capture_foreign_context(&ctx).ok();
                    std::future::ready(Ok(()))
                }
            }

            let root = Context::new();
            let slot_a = Arc::new(parking_lot::Mutex::new(None));
            let slot_b = Arc::new(parking_lot::Mutex::new(None));
            let fiber_a = root
                .spawn(crate::PreparedPlugin::from_input(
                    CaptureCap(slot_a.clone()),
                    (),
                ))
                .await
                .unwrap();
            let fiber_b = root
                .spawn(crate::PreparedPlugin::from_input(
                    CaptureCap(slot_b.clone()),
                    (),
                ))
                .await
                .unwrap();

            let cap_a1 = slot_a.lock().clone().expect("captured generation A1");
            let cap_b1 = slot_b.lock().clone().expect("captured generation B1");
            let observed = Arc::new(AtomicUsize::new(0));
            let delivered = Arc::new(tokio::sync::Notify::new());
            let notified = delivered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let tok_a1 = {
                let gen_a1 = cap_a1.enter().expect("A1 live");
                let gen_b1 = cap_b1.enter().expect("B1 live");
                let t_a = gen_a1.generation_token();
                let t_b = gen_b1.generation_token();
                assert!(t_a > 1, "generation_token must be a non-trivial pointer token");
                assert!(t_b > 1, "generation_token must be a non-trivial pointer token");
                assert_ne!(t_a, t_b, "distinct live generations must not share tokens");
                assert_eq!(t_a, cap_a1.enter().unwrap().generation_token());

                let counter = observed.clone();
                let wake = delivered.clone();
                gen_a1
                    .observe_runtime(crate::event::observer_sync(move |_, _| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        wake.notify_waiters();
                        Ok::<_, std::convert::Infallible>(())
                    }))
                    .expect("observe_runtime admits on live generation");
                t_a
            };

            let _pub = root.provide(Arc::new(TokenObsSvc)).unwrap();
            notified.await;
            assert!(
                observed.load(Ordering::SeqCst) >= 1,
                "GenerationContext::observe_runtime must deliver runtime observations"
            );

            let held_gen_a1 = cap_a1.enter().expect("A1 still live before restart");
            fiber_a.restart().await.unwrap();
            assert!(cap_a1.enter().is_err(), "closed generation A1 must reject enter");
            assert_eq!(
                held_gen_a1.observe_runtime(crate::event::observer_sync(|_, _| {
                    Ok::<_, std::convert::Infallible>(())
                })),
                Err(crate::effect::EffectRegistrationError::InactiveContext),
                "pre-entered GenerationContext from superseded generation A1 must not bind observers onto active generation A2"
            );
            drop(held_gen_a1);
            let cap_a2 = slot_a.lock().clone().expect("captured generation A2");
            let gen_a2 = cap_a2.enter().expect("A2 live");
            let tok_a2 = gen_a2.generation_token();
            assert!(tok_a2 > 1);
            gen_a2
                .observe_runtime(crate::event::observer_sync(|_, _| {
                    Ok::<_, std::convert::Infallible>(())
                }))
                .expect("active replacement generation A2 admits observe_runtime");
            drop(gen_a2);
            let _ = tok_a1;

            fiber_b.dispose().await.unwrap();
            fiber_a.dispose().await.unwrap();
        }
    }
}
