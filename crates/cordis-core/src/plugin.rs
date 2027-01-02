//! Typed Plugin preparation, sealing, and dependency declarations.
//!
//! Source configuration is prepared synchronously before lifecycle admission.
//! [`PreparedPlugin`] then seals one Plugin together with one value of its
//! declared [`Plugin::Input`] contract and materialized declarations; only [`Context::spawn`] begins
//! lifecycle work.

use crate::Context;
use crate::effect::BoxFuture;
use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;
use std::sync::Arc;
#[cfg(feature = "internal-api")]
use std::sync::atomic::{AtomicU64, Ordering};

/// A prepared, typed configuration layer retained for one Service contract.
#[derive(Clone)]
pub(crate) struct ConfiguredLayer {
    service_type: TypeId,
    value: Arc<dyn Any + Send + Sync>,
}

impl ConfiguredLayer {
    pub(crate) fn new<S: crate::Service + 'static, L: Send + Sync + 'static>(value: L) -> Self {
        Self {
            service_type: TypeId::of::<S>(),
            value: Arc::new(value),
        }
    }

    pub(crate) fn matches<S: crate::Service + 'static>(&self) -> bool {
        self.service_type == TypeId::of::<S>()
    }

    pub(crate) fn downcast_ref<L: 'static>(&self) -> Option<&L> {
        self.value.downcast_ref()
    }
}

/// One normalized required-Service declaration.
#[derive(Clone)]
pub(crate) struct InjectEntry {
    pub(crate) name: String,
    pub(crate) configured: Option<ConfiguredLayer>,
    #[cfg(feature = "internal-api")]
    pub(crate) executor_local_contract: Option<crate::service::ExecutorLocalContract>,
}

/// An immutable, normalized set of required Services.
///
/// There is at most one effective row for each Service name. Both builders are
/// consuming upserts: the later row wins, and [`InjectSpec::require`] clears a
/// previously configured layer for the same Service.
#[derive(Clone, Default)]
#[must_use = "an InjectSpec has no effect until it is sealed into a PreparedPlugin"]
pub struct InjectSpec {
    entries: BTreeMap<String, InjectEntry>,
}

impl std::fmt::Debug for InjectSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(
                self.entries
                    .values()
                    .map(|entry| (&entry.name, entry.configured.is_some())),
            )
            .finish()
    }
}

impl InjectSpec {
    /// Return the semantic empty dependency declaration.
    pub fn none() -> Self {
        Self::default()
    }

    /// Require `name`, replacing and clearing any earlier configured row.
    pub fn require(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.entries.insert(
            name.clone(),
            InjectEntry {
                name,
                configured: None,
                #[cfg(feature = "internal-api")]
                executor_local_contract: None,
            },
        );
        self
    }

    /// Require one runtime-named executor-local Service with an exact
    /// compatibility-domain contract.
    #[cfg(feature = "internal-api")]
    pub(crate) fn require_executor_local(
        mut self,
        name: crate::service::ServiceName,
        contract: crate::service::ExecutorLocalContract,
    ) -> Self {
        let name = name.as_str().to_owned();
        self.entries.insert(
            name.clone(),
            InjectEntry {
                name,
                configured: None,
                executor_local_contract: Some(contract),
            },
        );
        self
    }

    /// Require configurable Service `S` with an already-prepared typed layer.
    pub fn require_configured<S: crate::ConfigurableService>(mut self, layer: S::Layer) -> Self {
        let name = S::NAME.to_owned();
        self.entries.insert(
            name.clone(),
            InjectEntry {
                name,
                configured: Some(ConfiguredLayer::new::<S, _>(layer)),
                #[cfg(feature = "internal-api")]
                executor_local_contract: None,
            },
        );
        self
    }

    pub(crate) fn overlay(mut self, overlay: Self) -> Self {
        self.entries.extend(overlay.entries);
        self
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &InjectEntry> {
        self.entries.values()
    }
}

/// A reusable behavior contract with synchronous typed preparation.
pub trait Plugin: Send + 'static {
    /// Consumer-facing source configuration.
    type Config;
    /// Semantically complete apply input retained by Cordis.
    type Input: Send + 'static;
    /// Synchronous source-preparation failure.
    type PrepareError: Error;
    /// Failure returned by one apply attempt.
    type ApplyError: Error;

    /// Return the diagnostic Plugin name.
    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(std::any::type_name::<Self>())
    }

    /// Return this Plugin's required-Service declarations.
    fn inject(&self) -> InjectSpec {
        InjectSpec::none()
    }

    /// Return the executor/domain shutdown transaction associated with this
    /// Plugin occurrence, when one exists.
    #[doc(hidden)]
    #[cfg(feature = "internal-api")]
    fn runtime_domain_shutdown(&self) -> Option<RuntimeDomainShutdown> {
        None
    }

    /// Synchronously validate and prepare source configuration.
    ///
    /// Runs before any lifecycle admission: an `Err` is the caller's own
    /// typed value and a panic is an ordinary unwind — nothing is
    /// normalized and no Runtime state exists yet.
    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError>;

    /// Apply one Plugin input to `ctx`.
    ///
    /// Keep each poll non-blocking. Move synchronous blocking sections to
    /// `tokio::task::spawn_blocking` and await its JoinHandle asynchronously.
    /// Do not assume affinity to the spawning runtime: apply may be polled on
    /// a Cordis-owned runtime, and `tokio::spawn`, `Handle::current()` and
    /// [`Context::run`](crate::Context::run) inside apply use whichever runtime
    /// polls it. A blocked poll can stall unrelated Fibers' lifecycle work and
    /// async cleanup.
    ///
    /// A returned error or a panic is normalized exactly once into the
    /// opaque [`PluginFailure`](crate::lifecycle::PluginFailure) (kind plus owned
    /// diagnostic text) at the framework boundary: for the initial apply
    /// it becomes [`SpawnError::InitialApply`](crate::lifecycle::SpawnError) with
    /// the attempted Fiber fully rolled back and unlinked; for later
    /// applies it parks the Fiber `Failed` with its generation rolled
    /// back.
    fn apply(
        &self,
        ctx: Context,
        input: &Self::Input,
    ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send;
}

impl<P: Plugin + Sync> Plugin for Arc<P> {
    type Config = P::Config;
    type Input = P::Input;
    type PrepareError = P::PrepareError;
    type ApplyError = P::ApplyError;

    fn name(&self) -> Cow<'_, str> {
        (**self).name()
    }

    fn inject(&self) -> InjectSpec {
        (**self).inject()
    }

    #[cfg(feature = "internal-api")]
    fn runtime_domain_shutdown(&self) -> Option<RuntimeDomainShutdown> {
        (**self).runtime_domain_shutdown()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        (**self).prepare(config)
    }

    fn apply(
        &self,
        ctx: Context,
        input: &Self::Input,
    ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
        (**self).apply(ctx, input)
    }
}

pub(crate) trait SealedPlugin: Send + Sync {
    fn apply_boxed(
        self: Arc<Self>,
        ctx: Context,
    ) -> BoxFuture<Result<(), crate::fiber::PluginFailure>>;

    /// Replace the retained Plugin input with the change's candidate,
    /// leaving the Plugin behavior untouched.
    ///
    /// The caller holds the fiber's lifecycle slot, so no apply lease is
    /// outstanding and the state is home. A foreign-contract change is
    /// handed back with the state intact (the precommit check upstream of
    /// this call is the guarantee; this arm is the fail-closed backstop).
    fn swap_input(&self, change: PreparedChange) -> Result<Box<dyn Any + Send>, PreparedChange>;

    /// Move the Plugin behavior into a fresh seal carrying the change's
    /// candidate — the era swap's successor. The old seal is left empty:
    /// its fiber is already disposed, so no apply can observe the vacancy.
    ///
    /// A foreign-contract change, or a source whose behavior was already moved
    /// into a successor (empty state), hands the change back instead of
    /// corrupting either side.
    fn into_successor(
        self: Arc<Self>,
        change: PreparedChange,
    ) -> Result<Arc<dyn SealedPlugin>, PreparedChange>;

    #[cfg(feature = "internal-api")]
    fn into_change(self: Arc<Self>) -> PreparedChange;
}

struct TypedPlugin<P: Plugin> {
    state: parking_lot::Mutex<Option<(P, P::Input)>>,
}

struct StateLease<P: Plugin> {
    owner: Arc<TypedPlugin<P>>,
    state: Option<(P, P::Input)>,
}

impl<P: Plugin> Drop for StateLease<P> {
    fn drop(&mut self) {
        let state = self
            .state
            .take()
            .expect("a Plugin state lease owns its value");
        let replaced = self.owner.state.lock().replace(state);
        debug_assert!(replaced.is_none(), "a Plugin cannot apply concurrently");
        drop(replaced);
    }
}

impl<P: Plugin> SealedPlugin for TypedPlugin<P> {
    fn apply_boxed(
        self: Arc<Self>,
        ctx: Context,
    ) -> BoxFuture<Result<(), crate::fiber::PluginFailure>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .take()
                .expect("the lifecycle arbiter serializes Plugin apply");
            let lease = StateLease {
                owner: self,
                state: Some(state),
            };
            let (plugin, input) = lease
                .state
                .as_ref()
                .expect("the state lease remains populated during apply");
            // the last boundary that knows the error's type: the typed
            // ApplyError normalizes exactly once, here, into the opaque
            // PluginFailure — the original object, `Any` access, and
            // downcasts never escape (the `Error`-only bound is why the
            // value cannot ride the Send + Sync boxed-error channel)
            let result = plugin.apply(ctx, input).await;
            result.map_err(|error| crate::fiber::PluginFailure::returned(error.to_string()))
        })
    }

    fn swap_input(&self, change: PreparedChange) -> Result<Box<dyn Any + Send>, PreparedChange> {
        let (contract, input) = change.into_parts();
        if contract != TypeId::of::<P>() {
            return Err(PreparedChange::from_parts(contract, input));
        }
        let input = match input.downcast::<P::Input>() {
            Ok(input) => *input,
            // the contract check above is exhaustive: from_input seals
            // exactly this pairing
            Err(input) => return Err(PreparedChange::from_parts(contract, input)),
        };
        let superseded = {
            let mut state = self.state.lock();
            match state.as_mut() {
                Some((_, current)) => std::mem::replace(current, input),
                // the lifecycle-slot guarantee failed: refuse, never corrupt.
                // Hand the candidate back; its destruction remains outside the
                // state critical section when the returned value is dropped.
                None => {
                    return Err(PreparedChange::from_parts(
                        contract,
                        Box::new(input) as Box<dyn Any + Send>,
                    ));
                }
            }
        };
        // Return the user-owned old input to the lifecycle caller. It must
        // publish a committed completion owner before running arbitrary Drop.
        Ok(Box::new(superseded))
    }

    fn into_successor(
        self: Arc<Self>,
        change: PreparedChange,
    ) -> Result<Arc<dyn SealedPlugin>, PreparedChange> {
        let (contract, input) = change.into_parts();
        if contract != TypeId::of::<P>() {
            return Err(PreparedChange::from_parts(contract, input));
        }
        let input = match input.downcast::<P::Input>() {
            Ok(input) => *input,
            Err(input) => return Err(PreparedChange::from_parts(contract, input)),
        };
        let taken = self.state.lock().take();
        match taken {
            Some((plugin, _superseded)) => Ok(Arc::new(TypedPlugin {
                state: parking_lot::Mutex::new(Some((plugin, input))),
            })),
            None => Err(PreparedChange::from_parts(
                contract,
                Box::new(input) as Box<dyn Any + Send>,
            )),
        }
    }

    #[cfg(feature = "internal-api")]
    fn into_change(self: Arc<Self>) -> PreparedChange {
        let (_, input) = self
            .state
            .lock()
            .take()
            .expect("a not-yet-admitted PreparedPlugin still owns its typed state");
        PreparedChange::from_input::<P>(input)
    }
}

/// A move-only seal associating one Plugin with one value of its declared Input contract.
///
/// Construction synchronously materializes [`Plugin::name`] and
/// [`Plugin::inject`]. Runtime lifecycle paths use those sealed values and do
/// not call either declaration method again.
#[must_use = "a PreparedPlugin must be passed to Context::spawn to begin lifecycle work"]
pub struct PreparedPlugin {
    pub(crate) plugin: Arc<dyn SealedPlugin>,
    pub(crate) name: String,
    pub(crate) inject: InjectSpec,
    pub(crate) contract: TypeId,
    pub(crate) registry_key: crate::registry::PluginKey,
    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) runtime_domain_shutdown: Option<RuntimeDomainShutdown>,
}

#[cfg(any(test, feature = "internal-api"))]
mod domain {
    use crate::effect::BoxFuture;
    use futures::FutureExt;
    use std::sync::Arc;

    /// One executor/domain shutdown transaction retained by Loader outcomes.
    #[doc(hidden)]
    #[derive(Clone)]
    pub struct RuntimeDomainShutdown {
        identity: RuntimeDomainIdentity,
        state: Arc<RuntimeDomainState>,
    }

    struct RuntimeDomainState {
        runtime: parking_lot::Mutex<Option<Arc<crate::runtime::RuntimeBinding>>>,
        membership: parking_lot::Mutex<RuntimeDomainMembership>,
        shutdown: Arc<dyn Fn() -> BoxFuture<Result<(), String>> + Send + Sync>,
        closed: tokio::sync::watch::Sender<bool>,
    }

    struct RuntimeDomainMembership {
        members: usize,
        retirement_requested: bool,
        phase: RuntimeDomainPhase,
    }

    enum RuntimeDomainPhase {
        Open,
        ShuttingDown,
        Closed(RuntimeDomainRetirement),
    }

    pub(crate) struct RuntimeDomainMemberLease {
        state: Option<Arc<RuntimeDomainState>>,
    }

    impl Drop for RuntimeDomainMemberLease {
        fn drop(&mut self) {
            if let Some(state) = self.state.take() {
                state.release_member();
            }
        }
    }

    impl RuntimeDomainMemberLease {
        pub(crate) async fn release(mut self) {
            let Some(state) = self.state.take() else {
                return;
            };
            if state.release_member() {
                state.wait_closed().await;
            }
        }
    }

    /// Result of requesting retirement for one shared executor domain.
    #[doc(hidden)]
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum RuntimeDomainRetirement {
        /// This request retired the final member and shut the domain down.
        Shutdown,
        /// Fibers outside this roster still own the domain.
        Retained { members: usize },
        /// The domain callback returned its original diagnostic.
        Failed { diagnostic: String },
        /// The domain callback panicked; the panic was contained and retained.
        Panicked { diagnostic: String },
    }

    impl RuntimeDomainState {
        fn release_member(self: &Arc<Self>) -> bool {
            let start = {
                let mut membership = self.membership.lock();
                membership.members = membership
                    .members
                    .checked_sub(1)
                    .expect("runtime domain member lease is released exactly once");
                if membership.members == 0
                    && membership.retirement_requested
                    && matches!(membership.phase, RuntimeDomainPhase::Open)
                {
                    membership.phase = RuntimeDomainPhase::ShuttingDown;
                    true
                } else {
                    false
                }
            };
            if start {
                Self::start_shutdown(Arc::clone(self));
            }
            start
        }

        async fn wait_closed(&self) -> RuntimeDomainRetirement {
            let mut closed = self.closed.subscribe();
            loop {
                let _ = closed.borrow_and_update();
                if let RuntimeDomainPhase::Closed(outcome) = &self.membership.lock().phase {
                    return outcome.clone();
                }
                closed
                    .changed()
                    .await
                    .expect("runtime domain completion retains its watch sender");
            }
        }

        fn start_shutdown(state: Arc<Self>) {
            let binding = state
                .runtime
                .lock()
                .clone()
                .unwrap_or_else(crate::runtime::RuntimeBinding::shared_unattached);
            binding.spawn_completion(async move {
                let callback =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (state.shutdown)()));
                let outcome = match callback {
                    Ok(callback) => {
                        match std::panic::AssertUnwindSafe(callback).catch_unwind().await {
                            Ok(Ok(())) => RuntimeDomainRetirement::Shutdown,
                            Ok(Err(diagnostic)) => RuntimeDomainRetirement::Failed { diagnostic },
                            Err(payload) => RuntimeDomainRetirement::Panicked {
                                diagnostic: crate::contained::consume_panic_payload(
                                    payload,
                                    "non-string panic payload",
                                ),
                            },
                        }
                    }
                    Err(payload) => RuntimeDomainRetirement::Panicked {
                        diagnostic: crate::contained::consume_panic_payload(
                            payload,
                            "non-string panic payload",
                        ),
                    },
                };
                state.membership.lock().phase = RuntimeDomainPhase::Closed(outcome);
                state.closed.send_replace(true);
            });
        }
    }

    /// Opaque exact identity of one executor/runtime domain.
    #[doc(hidden)]
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    pub struct RuntimeDomainIdentity(usize);

    impl std::fmt::Debug for RuntimeDomainIdentity {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("RuntimeDomainIdentity(..)")
        }
    }

    impl std::fmt::Debug for RuntimeDomainShutdown {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("RuntimeDomainShutdown")
                .field("identity", &self.identity)
                .finish_non_exhaustive()
        }
    }

    impl RuntimeDomainShutdown {
        pub(crate) fn bind_runtime(&self, runtime: Arc<crate::runtime::RuntimeBinding>) {
            let mut slot = self.state.runtime.lock();
            if slot.is_none() {
                *slot = Some(runtime);
            }
        }

        #[doc(hidden)]
        pub fn new(
            shutdown: impl Fn() -> BoxFuture<Result<(), String>> + Send + Sync + 'static,
        ) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT_IDENTITY: AtomicUsize = AtomicUsize::new(0);
            let identity =
                crate::runtime::fetch_checked_add_one_usize(&NEXT_IDENTITY, Ordering::Relaxed)
                    .expect("runtime domain identity space exhausted");
            let (closed, _receiver) = tokio::sync::watch::channel(false);
            Self {
                identity: RuntimeDomainIdentity(identity),
                state: Arc::new(RuntimeDomainState {
                    runtime: parking_lot::Mutex::new(None),
                    membership: parking_lot::Mutex::new(RuntimeDomainMembership {
                        members: 0,
                        retirement_requested: false,
                        phase: RuntimeDomainPhase::Open,
                    }),
                    shutdown: Arc::new(shutdown),
                    closed,
                }),
            }
        }

        #[doc(hidden)]
        pub fn identity(&self) -> RuntimeDomainIdentity {
            self.identity
        }

        #[doc(hidden)]
        pub(crate) fn acquire_member(&self) -> Option<RuntimeDomainMemberLease> {
            let mut membership = self.state.membership.lock();
            if !matches!(membership.phase, RuntimeDomainPhase::Open) {
                return None;
            }
            membership.members = membership.members.checked_add(1)?;
            Some(RuntimeDomainMemberLease {
                state: Some(Arc::clone(&self.state)),
            })
        }

        #[doc(hidden)]
        pub async fn shutdown(&self) -> RuntimeDomainRetirement {
            let start = {
                let mut membership = self.state.membership.lock();
                membership.retirement_requested = true;
                if membership.members != 0 {
                    return RuntimeDomainRetirement::Retained {
                        members: membership.members,
                    };
                }
                match &membership.phase {
                    RuntimeDomainPhase::Open => {
                        membership.phase = RuntimeDomainPhase::ShuttingDown;
                        true
                    }
                    RuntimeDomainPhase::ShuttingDown => false,
                    RuntimeDomainPhase::Closed(outcome) => return outcome.clone(),
                }
            };
            if start {
                RuntimeDomainState::start_shutdown(Arc::clone(&self.state));
            }
            self.state.wait_closed().await
        }
    }
}

#[cfg(any(test, feature = "internal-api"))]
pub(crate) use domain::RuntimeDomainMemberLease;
#[cfg(any(test, feature = "internal-api"))]
#[doc(hidden)]
pub use domain::{RuntimeDomainIdentity, RuntimeDomainRetirement, RuntimeDomainShutdown};

/// Core-issued identity for one foreign executor's semantic Plugin callback.
///
/// The identity selects a real Registry allocation; it grants no lookup or
/// lifecycle authority and exposes no Registry representation.
#[cfg(feature = "internal-api")]
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ForeignRegistryIdentity(u64);

#[cfg(feature = "internal-api")]
pub(crate) fn fresh_foreign_registry_identity() -> ForeignRegistryIdentity {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut value = NEXT.load(Ordering::Relaxed);
    loop {
        let next = value
            .checked_add(1)
            .expect("foreign Registry identity overflow");
        match NEXT.compare_exchange_weak(value, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return ForeignRegistryIdentity(value),
            Err(observed) => value = observed,
        }
    }
}

impl PreparedPlugin {
    /// Seal `plugin` with one value of its declared [`Plugin::Input`] contract.
    pub fn from_input<P: Plugin>(plugin: P, input: P::Input) -> Self {
        let name = plugin.name().into_owned();
        let inject = plugin.inject();
        #[cfg(feature = "internal-api")]
        let runtime_domain_shutdown = plugin.runtime_domain_shutdown();
        #[cfg(all(test, not(feature = "internal-api")))]
        let runtime_domain_shutdown = None;
        let contract = TypeId::of::<P>();
        Self {
            plugin: Arc::new(TypedPlugin {
                state: parking_lot::Mutex::new(Some((plugin, input))),
            }),
            name,
            inject,
            contract,
            registry_key: crate::registry::PluginKey::Typed(contract),
            #[cfg(any(test, feature = "internal-api"))]
            runtime_domain_shutdown,
        }
    }

    #[doc(hidden)]
    #[cfg(feature = "internal-api")]
    pub fn runtime_domain_shutdown(&self) -> Option<RuntimeDomainShutdown> {
        self.runtime_domain_shutdown.clone()
    }

    /// Select one core-issued foreign callback identity for Registry grouping.
    #[doc(hidden)]
    #[cfg(feature = "internal-api")]
    pub fn with_foreign_registry_identity(mut self, identity: ForeignRegistryIdentity) -> Self {
        self.registry_key = crate::registry::PluginKey::Foreign(self.contract, identity);
        self
    }

    /// Apply a normalized Loader dependency overlay before lifecycle admission.
    pub fn with_inject_overlay(mut self, overlay: InjectSpec) -> Self {
        self.inject = self.inject.overlay(overlay);
        self
    }

    /// Convert a resolved but unadmitted occurrence into a Core update candidate.
    ///
    /// Loader uses this unsupported sibling seam to update the exact Fiber it
    /// already owns instead of spawning a parallel lifecycle authority.
    #[doc(hidden)]
    #[cfg(feature = "internal-api")]
    pub fn into_change(self) -> PreparedChange {
        self.plugin.into_change()
    }
}

/// A move-only, one-attempt prepared input replacement for update or era replacement.
///
/// The value contains only Plugin contract identity and one complete replacement
/// Input value. It contains no Plugin behavior, creation recipe, Context, FiberHandle,
/// or lifecycle authority.
#[must_use = "a PreparedChange is consumed by one update or era-replacement attempt"]
pub struct PreparedChange {
    pub(crate) contract: TypeId,
    pub(crate) input: Box<dyn Any + Send>,
}

impl PreparedChange {
    /// Seal one replacement [`Plugin::Input`] value for Plugin contract `P`.
    pub fn from_input<P: Plugin>(input: P::Input) -> Self {
        Self {
            contract: TypeId::of::<P>(),
            input: Box::new(input),
        }
    }

    /// The Plugin contract this candidate was sealed for.
    pub(crate) fn contract(&self) -> TypeId {
        self.contract
    }

    pub(crate) fn into_parts(self) -> (TypeId, Box<dyn Any + Send>) {
        (self.contract, self.input)
    }

    pub(crate) fn from_parts(contract: TypeId, input: Box<dyn Any + Send>) -> Self {
        Self { contract, input }
    }
}

#[cfg(test)]
mod critical_section_tests {
    use super::{PreparedChange, SealedPlugin, TypedPlugin};
    use crate::{Context, Plugin};
    use std::convert::Infallible;
    use std::future::ready;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    struct PreparedDropProbe {
        entered: Option<mpsc::Sender<()>>,
        release: Option<mpsc::Receiver<()>>,
    }

    impl PreparedDropProbe {
        fn inert() -> Self {
            Self {
                entered: None,
                release: None,
            }
        }
    }

    impl Drop for PreparedDropProbe {
        fn drop(&mut self) {
            if let Some(entered) = self.entered.take() {
                entered.send(()).expect("drop observer is alive");
                self.release
                    .take()
                    .expect("blocking probe has a release receiver")
                    .recv()
                    .expect("drop release is sent");
            }
        }
    }

    struct DropPreparedPlugin;

    impl Plugin for DropPreparedPlugin {
        type Config = ();
        type Input = PreparedDropProbe;
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<Self::Input, Self::PrepareError> {
            Ok(PreparedDropProbe::inert())
        }

        fn apply(
            &self,
            _ctx: Context,
            _input: &Self::Input,
        ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
            ready(Ok(()))
        }
    }

    #[test]
    fn prepared_replacement_releases_bookkeeping_before_superseded_drop() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let plugin = Arc::new(TypedPlugin {
            state: parking_lot::Mutex::new(Some((
                DropPreparedPlugin,
                PreparedDropProbe {
                    entered: Some(entered_tx),
                    release: Some(release_rx),
                },
            ))),
        });

        let swapping = Arc::clone(&plugin);
        let worker = std::thread::spawn(move || {
            let result = swapping.swap_input(PreparedChange::from_input::<DropPreparedPlugin>(
                PreparedDropProbe::inert(),
            ));
            assert!(result.is_ok(), "matching prepared change is accepted");
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("superseded input value reaches Drop");
        let bookkeeping_is_open = plugin.state.try_lock().is_some();
        release_tx.send(()).expect("release blocked Drop");
        worker.join().expect("replacement worker completes");

        assert!(
            bookkeeping_is_open,
            "a blocked user Drop must not retain the Plugin state critical section"
        );
    }
}

#[cfg(test)]
mod runtime_domain_retirement_tests {
    use super::{RuntimeDomainRetirement, RuntimeDomainShutdown};
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    crate::test_harness::cordis_test! {
    async fn retained_retirement_is_completed_when_the_final_member_releases() {
        let completed = Arc::new(Notify::new());
        let completed_for_shutdown = Arc::clone(&completed);
        let domain = RuntimeDomainShutdown::new(move || {
            let completed = Arc::clone(&completed_for_shutdown);
            Box::pin(async move {
                completed.notify_waiters();
                Ok(())
            })
        });
        let member = domain.acquire_member().expect("open domain admits member");

        assert_eq!(
            domain.shutdown().await,
            RuntimeDomainRetirement::Retained { members: 1 }
        );
        let completion = completed.notified();
        drop(member);
        completion.await;
        assert_eq!(domain.shutdown().await, RuntimeDomainRetirement::Shutdown);

        let expected_rt_id = tokio::runtime::Handle::current().id();
        let observed_rt_id = Arc::new(parking_lot::Mutex::new(None));
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let bound_domain = RuntimeDomainShutdown::new({
            let observed_rt_id = Arc::clone(&observed_rt_id);
            let entered = Arc::clone(&entered);
            let resume = Arc::clone(&resume);
            move || {
                let observed_rt_id = Arc::clone(&observed_rt_id);
                let entered = Arc::clone(&entered);
                let resume = Arc::clone(&resume);
                Box::pin(async move {
                    *observed_rt_id.lock() = Some(tokio::runtime::Handle::current().id());
                    entered.notify_one();
                    resume.notified().await;
                    Ok(())
                })
            }
        });
        bound_domain.bind_runtime(crate::runtime::RuntimeBinding::new(Some(
            tokio::runtime::Handle::current(),
        )));
        bound_domain.bind_runtime(crate::runtime::RuntimeBinding::shared_unattached());

        let async_member = bound_domain
            .acquire_member()
            .expect("open bound domain admits member");
        assert_eq!(
            bound_domain.shutdown().await,
            RuntimeDomainRetirement::Retained { members: 1 }
        );
        let mut release_fut = Box::pin(async_member.release());
        assert!(
            futures::poll!(release_fut.as_mut()).is_pending(),
            "member.release() must wait until async domain shutdown completes"
        );
        entered.notified().await;
        assert!(
            futures::poll!(release_fut.as_mut()).is_pending(),
            "member.release() remains pending while domain callback is parked"
        );
        resume.notify_one();
        release_fut.await;
        assert_eq!(*observed_rt_id.lock(), Some(expected_rt_id));
        assert_eq!(
            bound_domain.shutdown().await,
            RuntimeDomainRetirement::Shutdown
        );
    }
    }

    crate::test_harness::cordis_test! {
    async fn concurrent_retirement_callers_join_one_completion() {
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let domain = RuntimeDomainShutdown::new({
            let entered = Arc::clone(&entered);
            let resume = Arc::clone(&resume);
            let calls = Arc::clone(&calls);
            move || {
                let entered = Arc::clone(&entered);
                let resume = Arc::clone(&resume);
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    entered.notify_one();
                    resume.notified().await;
                    Ok(())
                })
            }
        });

        let first = tokio::spawn({
            let domain = domain.clone();
            async move { domain.shutdown().await }
        });
        entered.notified().await;
        let second = domain.shutdown();
        tokio::pin!(second);
        tokio::select! {
            outcome = &mut second => panic!("joiner completed before the shared callback: {outcome:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(!first.is_finished());
        resume.notify_one();

        assert_eq!(first.await.unwrap(), RuntimeDomainRetirement::Shutdown);
        assert_eq!(second.await, RuntimeDomainRetirement::Shutdown);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    }

    crate::test_harness::cordis_test! {
    async fn panicking_payload_destructor_does_not_strand_domain_shutdown() {
        struct PanicOnDrop;

        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("domain panic payload destructor");
            }
        }

        let domain =
            RuntimeDomainShutdown::new(|| Box::pin(async { std::panic::panic_any(PanicOnDrop) }));
        let expected = RuntimeDomainRetirement::Panicked {
            diagnostic: "non-string panic payload; panic payload destructor panicked: domain panic payload destructor".to_owned(),
        };
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), domain.shutdown())
            .await
            .expect("the domain publishes its terminal outcome");
        assert_eq!(outcome, expected);
        assert_eq!(domain.shutdown().await, expected);
    }
    }

    crate::test_harness::cordis_test! {
    async fn failure_and_panic_are_retained_for_every_joiner() {
        let failed =
            RuntimeDomainShutdown::new(|| Box::pin(async { Err("domain failure".to_owned()) }));
        assert_eq!(
            failed.shutdown().await,
            RuntimeDomainRetirement::Failed {
                diagnostic: "domain failure".to_owned()
            }
        );
        assert_eq!(
            failed.shutdown().await,
            RuntimeDomainRetirement::Failed {
                diagnostic: "domain failure".to_owned()
            }
        );

        let panicked = RuntimeDomainShutdown::new(|| Box::pin(async { panic!("domain panic") }));
        assert_eq!(
            panicked.shutdown().await,
            RuntimeDomainRetirement::Panicked {
                diagnostic: "domain panic".to_owned()
            }
        );
        assert_eq!(
            panicked.shutdown().await,
            RuntimeDomainRetirement::Panicked {
                diagnostic: "domain panic".to_owned()
            }
        );
    }
    }
}
