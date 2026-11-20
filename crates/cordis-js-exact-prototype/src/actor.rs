//! Dedicated-thread V8 actor wired through the language-neutral executor seam.

use crate::{
    EffectDispatchBatch, PortableInvocationRegistry, child_fiber_resources, compatibility_runtime,
    effect_child_resources, effect_resources, evaluate_module_identity_fixture,
    evaluate_private_cordis_import_fixture, evaluate_selected_fixture,
    evaluate_tla_dynamic_fixture, function_plugin_resources, host_facade_evaluations,
    install_effect_generation, install_foreign_context, install_host_diagnostic_correlation,
    remove_effect_generation, remove_foreign_context, remove_host_diagnostic_correlation,
    remove_prepared_config, take_effect_outcomes, take_host_diagnostics,
    take_portable_provider_outcome, take_recorded_trace,
};
use anyhow::Context as _;
use cordis_core::__internal::PortableAdmittedCall;
use cordis_core::{
    InjectSpec,
    effect_group::{EffectGroup, EffectGroupStrategy},
    event::{PortableAroundFailure, PortableEventFailure, PortableNext},
    service::{PortableFailureReceipt, PortableServiceFailure, ServiceName, ValuePacket},
};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignFiberProjection, ForeignGenerationHandle,
    ForeignInstance, PluginExecutor,
};
use cordis_loader::{EntryId, ManagedLiveUpdate, ManagedLoad, ManagedMutationError, PluginEntry};
use cordis_package::PreparedTargetCatalog;
use deno_core::{JsRuntime, ModuleSpecifier, v8};
use parking_lot::{Condvar, Mutex};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::task::Poll;
use std::thread::JoinHandle;
use thiserror::Error;
use tokio::sync::{mpsc as async_mpsc, oneshot};

pub(crate) type ActorCommandSender = async_mpsc::UnboundedSender<ActorCommand>;
type ActorCommandReceiver = async_mpsc::UnboundedReceiver<ActorCommand>;

const GUEST_THROW_SOURCE: &str = include_str!("../fixtures/faults/guest-throw.mjs");

/// Stable identity of one V8 Compatibility Domain.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct V8CompatibilityDomainId(Arc<str>);

impl V8CompatibilityDomainId {
    /// Construct a non-empty domain identity used by both executor and guest definition.
    pub fn new(value: impl Into<Arc<str>>) -> Result<Self, V8ActorError> {
        let value = value.into();
        if value.is_empty() {
            return Err(V8ActorError::InvalidDomainId);
        }
        Ok(Self(value))
    }

    /// Borrow the stable domain identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Default)]
struct BarrierState {
    entered: bool,
    released: bool,
    cleaned: bool,
    #[cfg(feature = "test-support")]
    cancelled_guest_trace: Option<Value>,
}

struct BarrierInner {
    state: Mutex<BarrierState>,
    release: Condvar,
    entered: tokio::sync::Notify,
    cleaned: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

/// Deterministic actor fault-injection barrier used by lifecycle acceptance tests.
#[derive(Clone)]
pub struct V8ActorBarrier {
    inner: Arc<BarrierInner>,
}

impl std::fmt::Debug for V8ActorBarrier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("V8ActorBarrier")
            .finish_non_exhaustive()
    }
}

impl V8ActorBarrier {
    fn new() -> Self {
        Self {
            inner: Arc::new(BarrierInner {
                state: Mutex::new(BarrierState::default()),
                release: Condvar::new(),
                entered: tokio::sync::Notify::new(),
                cleaned: tokio::sync::Notify::new(),
                released: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Wait until the actor has allocated the instance but not delivered it.
    pub async fn wait_entered(&self) {
        loop {
            let notified = self.inner.entered.notified();
            if self.inner.state.lock().entered {
                return;
            }
            notified.await;
        }
    }

    /// Release the actor without any elapsed-time polling.
    pub fn release(&self) {
        self.inner.state.lock().released = true;
        self.inner.release.notify_all();
        self.inner.released.notify_waiters();
    }

    /// Wait until delivery or canceled-allocation cleanup is terminal.
    pub async fn wait_cleaned(&self) {
        loop {
            let notified = self.inner.cleaned.notified();
            if self.inner.state.lock().cleaned {
                return;
            }
            notified.await;
        }
    }

    /// Return any trace written by the guest while draining a cancelled activation.
    #[cfg(feature = "test-support")]
    pub fn cancelled_guest_trace(&self) -> Option<Value> {
        self.inner.state.lock().cancelled_guest_trace.clone()
    }

    pub(crate) fn block_actor(&self) {
        let mut state = self.inner.state.lock();
        state.entered = true;
        self.inner.entered.notify_waiters();
        while !state.released {
            self.inner.release.wait(&mut state);
        }
    }

    #[cfg(feature = "test-support")]
    fn acknowledge(&self) {
        self.inner.state.lock().entered = true;
        self.inner.entered.notify_waiters();
    }

    pub(crate) fn mark_entered(&self) {
        self.inner.state.lock().entered = true;
        self.inner.entered.notify_waiters();
    }

    pub(crate) async fn wait_released(&self) {
        loop {
            let released = self.inner.released.notified();
            if self.inner.state.lock().released {
                return;
            }
            released.await;
        }
    }

    fn mark_cleaned(&self) {
        self.inner.state.lock().cleaned = true;
        self.inner.cleaned.notify_waiters();
    }
}

/// One immutable workload accepted by the T025/T026 actor prototype.
#[derive(Clone, Debug)]
pub struct V8GuestConfig {
    workload: V8Workload,
    required_domain: Option<V8CompatibilityDomainId>,
}

/// Loader-owned lifecycle authority shared with the unchanged JavaScript Loader face.
#[derive(Clone, Default)]
pub struct V8ManagedLoaderBridge {
    state: Arc<Mutex<Option<ManagedLoaderState>>>,
    next_live_update: Arc<AtomicU64>,
}

struct ManagedLoaderState {
    binding: Arc<()>,
    load: ManagedLoad,
    _catalog: PreparedTargetCatalog,
    entries: BTreeMap<String, (EntryId, PluginEntry)>,
    live_updates: BTreeMap<String, PendingManagedUpdate>,
}

struct PendingManagedUpdate {
    binding: Arc<()>,
    id: String,
    entry_id: EntryId,
    declaration: PluginEntry,
    update: ManagedLiveUpdate,
}

impl std::fmt::Debug for V8ManagedLoaderBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("V8ManagedLoaderBridge")
            .finish_non_exhaustive()
    }
}

impl V8ManagedLoaderBridge {
    /// Publish the exact managed occurrence set after Loader startup admission.
    pub fn bind(
        &self,
        load: ManagedLoad,
        catalog: PreparedTargetCatalog,
        entries: BTreeMap<String, (EntryId, PluginEntry)>,
    ) {
        let previous = {
            let mut state = self.state.lock();
            state.replace(ManagedLoaderState {
                binding: Arc::new(()),
                load,
                _catalog: catalog,
                entries,
                live_updates: BTreeMap::new(),
            })
        };
        drop(previous);
    }

    pub(crate) async fn begin_update(
        &self,
        id: &str,
        config: serde_json::Value,
    ) -> Result<String, ManagedMutationError> {
        let (binding, load, entry_id, mut declaration) = {
            let state = self.state.lock();
            let state = state.as_ref().ok_or(ManagedMutationError::Disposed)?;
            let (entry_id, declaration) = state
                .entries
                .get(id)
                .ok_or(ManagedMutationError::Unresolved)?;
            (
                state.binding.clone(),
                state.load.clone(),
                entry_id.clone(),
                declaration.clone(),
            )
        };
        declaration.config = config;
        let current = load
            .entry(&entry_id)
            .ok_or(ManagedMutationError::Conflict)?;
        let update = current.begin_live_update(declaration.clone()).await?;
        let token = self
            .next_live_update
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| ManagedMutationError::Conflict)?
            .to_string();
        let mut state = self.state.lock();
        let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
        if !Arc::ptr_eq(&binding, &state.binding) {
            return Err(ManagedMutationError::Conflict);
        }
        state.live_updates.insert(
            token.clone(),
            PendingManagedUpdate {
                binding,
                id: id.to_owned(),
                entry_id,
                declaration,
                update,
            },
        );
        Ok(token)
    }

    pub(crate) fn finish_update(&self, token: &str) -> Result<(), ManagedMutationError> {
        let pending = {
            let mut state = self.state.lock();
            let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
            state
                .live_updates
                .remove(token)
                .ok_or(ManagedMutationError::Conflict)?
        };
        let PendingManagedUpdate {
            binding,
            id,
            entry_id,
            declaration,
            update,
        } = pending;
        update.commit()?;
        self.publish_committed_update(&binding, id, entry_id, declaration)
    }

    fn publish_committed_update(
        &self,
        binding: &Arc<()>,
        id: String,
        entry_id: EntryId,
        declaration: PluginEntry,
    ) -> Result<(), ManagedMutationError> {
        let mut state = self.state.lock();
        let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
        if !Arc::ptr_eq(binding, &state.binding) {
            return Ok(());
        }
        state.entries.insert(id, (entry_id, declaration));
        Ok(())
    }

    pub(crate) fn abort_update(&self, token: &str) -> Result<(), ManagedMutationError> {
        let update = {
            let mut state = self.state.lock();
            let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
            state
                .live_updates
                .remove(token)
                .ok_or(ManagedMutationError::Conflict)?
        };
        drop(update);
        Ok(())
    }

    fn cancel_updates(&self) {
        let updates = {
            let mut state = self.state.lock();
            state
                .as_mut()
                .map(|state| std::mem::take(&mut state.live_updates))
        };
        drop(updates);
    }
}

/// One real Loader occurrence projected by an explicit host-environment adapter.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct V8LoaderCatalogEntry {
    id: String,
    name: String,
    base_url: String,
    module_url: String,
    disabled: serde_json::Value,
}

/// One ambient Cordis Loader builtin resolved from an unchanged module.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct V8LoaderBuiltinEntry {
    name: String,
    module_url: String,
    export: String,
}

impl V8LoaderBuiltinEntry {
    /// Map `cordis:<name>` to one named export of an unchanged module.
    pub fn new(
        name: impl Into<String>,
        module_url: impl Into<String>,
        export: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            module_url: module_url.into(),
            export: export.into(),
        }
    }
}

impl V8LoaderCatalogEntry {
    /// Retain the Loader module identity and its authoritative resolution base.
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        module_url: impl Into<String>,
    ) -> Self {
        let name = name.into();
        Self {
            id: name.clone(),
            name,
            base_url: base_url.into(),
            module_url: module_url.into(),
            disabled: serde_json::Value::Bool(false),
        }
    }

    /// Preserve the Loader row identity separately from module resolution.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Preserve the Loader row's raw disabled value for evaluation in the
    /// same JavaScript Context that owns the Entry.
    pub fn with_disabled(mut self, disabled: serde_json::Value) -> Self {
        self.disabled = disabled;
        self
    }
}

/// A package-root module selected for the literal-inject module-plugin adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8PackageModulePlugin {
    source: V8PackageSource,
    config: Option<serde_json::Value>,
    config_source_adapter: Option<V8PackageConfigSourceAdapter>,
    environment_base_url: Option<String>,
    loader_occurrence_id: Option<String>,
    loader_occurrence_inject: Vec<String>,
}

/// Generic adapter from one serialized configuration-expression vocabulary to
/// an unchanged package that resolves those expressions against a Context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8PackageConfigSourceAdapter {
    module: String,
    export: String,
    source_key: String,
    target_key: String,
    scope_bindings: Vec<V8PackageConfigScopeBinding>,
}

/// One named value exposed to the upstream configuration interpolator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8PackageConfigScopeBinding {
    name: String,
    module: String,
    export: String,
}

impl V8PackageConfigSourceAdapter {
    /// Select the unchanged interpolator export and its serialized expression
    /// node spelling.
    pub fn new(
        module: impl Into<String>,
        export: impl Into<String>,
        source_key: impl Into<String>,
        target_key: impl Into<String>,
    ) -> Self {
        Self {
            module: module.into(),
            export: export.into(),
            source_key: source_key.into(),
            target_key: target_key.into(),
            scope_bindings: Vec::new(),
        }
    }

    /// Add one unchanged module export to the interpolator's Context scope.
    pub fn with_scope_binding(
        mut self,
        name: impl Into<String>,
        module: impl Into<String>,
        export: impl Into<String>,
    ) -> Self {
        self.scope_bindings.push(V8PackageConfigScopeBinding {
            name: name.into(),
            module: module.into(),
            export: export.into(),
        });
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum V8PackageSource {
    Inline {
        package_root: String,
        manifest: Vec<u8>,
        entry_source: String,
    },
    PreparedGraph(crate::PreparedPackageGraph),
    Filesystem {
        package_root: String,
        package_subpath: String,
    },
}

impl V8PackageModulePlugin {
    /// Select a package root, its manifest bytes, and its unchanged built entry.
    pub fn new(
        package_root: impl Into<String>,
        manifest: impl Into<Vec<u8>>,
        entry_source: impl Into<String>,
    ) -> Self {
        Self {
            source: V8PackageSource::Inline {
                package_root: package_root.into(),
                manifest: manifest.into(),
                entry_source: entry_source.into(),
            },
            config: Some(serde_json::json!({})),
            config_source_adapter: None,
            environment_base_url: None,
            loader_occurrence_id: None,
            loader_occurrence_inject: Vec::new(),
        }
    }

    /// Use a reusable source-preserving multi-package graph.
    pub fn from_prepared_graph(graph: crate::PreparedPackageGraph) -> Self {
        Self {
            source: V8PackageSource::PreparedGraph(graph),
            config: Some(serde_json::json!({})),
            config_source_adapter: None,
            environment_base_url: None,
            loader_occurrence_id: None,
            loader_occurrence_inject: Vec::new(),
        }
    }

    /// Load an ordinary filesystem package through the official Node resolver.
    pub fn from_filesystem_package(package_root: impl Into<String>) -> Self {
        Self::from_filesystem_package_subpath(package_root, ".")
    }

    /// Load one exported subpath from an ordinary filesystem package through
    /// the official Node resolver.
    pub fn from_filesystem_package_subpath(
        package_root: impl Into<String>,
        package_subpath: impl Into<String>,
    ) -> Self {
        Self {
            source: V8PackageSource::Filesystem {
                package_root: package_root.into(),
                package_subpath: package_subpath.into(),
            },
            config: Some(serde_json::json!({})),
            config_source_adapter: None,
            environment_base_url: None,
            loader_occurrence_id: None,
            loader_occurrence_inject: Vec::new(),
        }
    }

    /// Supply the immutable language-neutral config value passed through the
    /// package component's own `Config`/Standard Schema before apply.
    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = Some(config);
        self
    }

    /// Preserve whether the Loader occurrence omitted config entirely.
    pub fn with_optional_config(mut self, config: Option<serde_json::Value>) -> Self {
        self.config = config;
        self
    }

    /// Identify the real Loader occurrence represented by this activation.
    pub fn with_loader_occurrence(mut self, id: impl Into<String>) -> Self {
        self.loader_occurrence_id = Some(id.into());
        self
    }

    /// Preserve the Loader occurrence's configured dependency overlay.
    pub fn with_loader_inject(mut self, inject: Vec<String>) -> Self {
        self.loader_occurrence_inject = inject;
        self
    }

    /// Resolve serialized expression nodes through an explicit unchanged
    /// configuration module before the component's own Standard Schema.
    pub fn with_config_source_adapter(mut self, adapter: V8PackageConfigSourceAdapter) -> Self {
        self.config_source_adapter = Some(adapter);
        self
    }

    /// Supply the Loader config-tree anchor exposed as `ctx.baseUrl`.
    pub fn with_environment_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.environment_base_url = Some(base_url.into());
        self
    }

    fn inline(&self) -> Option<(&str, &[u8], &str)> {
        match &self.source {
            V8PackageSource::Inline {
                package_root,
                manifest,
                entry_source,
            } => Some((package_root, manifest, entry_source)),
            V8PackageSource::PreparedGraph(_) | V8PackageSource::Filesystem { .. } => None,
        }
    }

    fn graph(&self) -> Option<&crate::PreparedPackageGraph> {
        match &self.source {
            V8PackageSource::PreparedGraph(graph) => Some(graph),
            V8PackageSource::Inline { .. } | V8PackageSource::Filesystem { .. } => None,
        }
    }

    fn filesystem_root(&self) -> anyhow::Result<ModuleSpecifier> {
        match &self.source {
            V8PackageSource::Filesystem { package_root, .. } => {
                ModuleSpecifier::parse(package_root).map_err(anyhow::Error::from)
            }
            V8PackageSource::Inline { .. } | V8PackageSource::PreparedGraph(_) => {
                anyhow::bail!("the Node profile requires a filesystem package root")
            }
        }
    }

    fn filesystem_subpath(&self) -> anyhow::Result<&str> {
        match &self.source {
            V8PackageSource::Filesystem {
                package_subpath, ..
            } => Ok(package_subpath),
            V8PackageSource::Inline { .. } | V8PackageSource::PreparedGraph(_) => {
                anyhow::bail!("the Node profile requires a filesystem package subpath")
            }
        }
    }
}

/// Explicit host-environment profile selected when a Compatibility Domain starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum V8EnvironmentProfile {
    /// T054 exact semantic profile with no Web globals.
    #[default]
    Minimal,
    /// T059 official Node built-ins, process and package resolution.
    WebT059,
}

impl V8GuestConfig {
    /// Execute the byte-identical R5 Context and ESM fixture graph.
    pub fn selected_fixture() -> Self {
        Self {
            workload: V8Workload::SelectedFixture,
            required_domain: None,
        }
    }

    /// Execute the unchanged event-mode differential fixture.
    pub fn event_modes() -> Self {
        Self {
            workload: V8Workload::EventModes,
            required_domain: None,
        }
    }

    /// Execute the exact synchronous `bail` fixture through core query.
    pub fn bail() -> Self {
        Self {
            workload: V8Workload::Bail,
            required_domain: None,
        }
    }

    /// Execute the exact synchronous/Promise `waterfall` fixture through core Around dispatch.
    pub fn waterfall() -> Self {
        Self {
            workload: V8Workload::Waterfall,
            required_domain: None,
        }
    }

    /// Execute an unhandled waterfall rejection for actor-boundary verification.
    pub fn waterfall_failure() -> Self {
        Self {
            workload: V8Workload::WaterfallFailure,
            required_domain: None,
        }
    }

    /// Execute the official `on`/`once`/prepend/routing differential fixture.
    pub fn listener_routing() -> Self {
        Self {
            workload: V8Workload::ListenerRouting,
            required_domain: None,
        }
    }

    /// Leave one throwing once-listener failure unhandled at activation.
    pub fn listener_routing_failure() -> Self {
        Self {
            workload: V8Workload::ListenerRoutingFailure,
            required_domain: None,
        }
    }

    /// Exercise closed response channels for once listeners.
    #[cfg(feature = "test-support")]
    pub fn listener_routing_send_failure() -> Self {
        Self {
            workload: V8Workload::ListenerRoutingSendFailure,
            required_domain: None,
        }
    }

    /// Execute listener mutation and nested dispatch across the Event modes.
    pub fn nested_mutation() -> Self {
        Self {
            workload: V8Workload::NestedMutation,
            required_domain: None,
        }
    }

    /// Leave one mutation-followed synchronous listener failure unhandled.
    pub fn nested_mutation_failure() -> Self {
        Self {
            workload: V8Workload::NestedMutationFailure,
            required_domain: None,
        }
    }

    /// Execute the official double and stale Around continuation fixture.
    pub fn around_next() -> Self {
        Self {
            workload: V8Workload::AroundNext,
            required_domain: None,
        }
    }

    /// Leave a repeated `next()` call unhandled inside its Around callback.
    pub fn around_next_double_failure() -> Self {
        Self {
            workload: V8Workload::AroundNextDoubleFailure,
            required_domain: None,
        }
    }

    /// Leave a repeated `next()` call unhandled after its waterfall completed.
    pub fn around_next_stale_failure() -> Self {
        Self {
            workload: V8Workload::AroundNextStaleFailure,
            required_domain: None,
        }
    }

    /// Execute the official synchronous, asynchronous and aggregate Event failure fixture.
    pub fn event_errors() -> Self {
        Self {
            workload: V8Workload::EventErrors,
            required_domain: None,
        }
    }

    /// Leave one aggregate listener rejection unhandled at activation.
    pub fn event_errors_failure() -> Self {
        Self {
            workload: V8Workload::EventErrorsFailure,
            required_domain: None,
        }
    }

    /// Evaluate a module that throws a stable guest `TypeError` during activation.
    pub fn guest_throw() -> Self {
        Self {
            workload: V8Workload::GuestThrow,
            required_domain: None,
        }
    }

    /// Evaluate a non-terminating guest task until the host interrupts V8.
    pub fn infinite_loop() -> Self {
        Self {
            workload: V8Workload::InfiniteLoop {
                checkpoint: None,
                sync_listener: false,
            },
            required_domain: None,
        }
    }

    /// Enter a non-cooperative apply loop after a guest-side checkpoint.
    #[cfg(feature = "test-support")]
    pub fn t109_infinite_apply() -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::InfiniteLoop {
                    checkpoint: Some(checkpoint.clone()),
                    sync_listener: false,
                },
                required_domain: None,
            },
            checkpoint,
        )
    }

    /// Enter a non-cooperative synchronous exact Event listener after a guest checkpoint.
    #[cfg(feature = "test-support")]
    pub fn p5_infinite_sync_listener() -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::InfiniteLoop {
                    checkpoint: Some(checkpoint.clone()),
                    sync_listener: true,
                },
                required_domain: None,
            },
            checkpoint,
        )
    }

    /// Inject an actor-fatal boundary failure before guest evaluation.
    pub fn actor_crash() -> Self {
        Self {
            workload: V8Workload::ActorCrash,
            required_domain: None,
        }
    }

    /// Evaluate distinct entry modules against one shared ESM dependency graph.
    pub fn module_identity() -> Self {
        Self {
            workload: V8Workload::ModuleIdentity { fail: false },
            required_domain: None,
        }
    }

    /// Fail during evaluation of the exact module-identity graph.
    pub fn module_identity_failure() -> Self {
        Self {
            workload: V8Workload::ModuleIdentity { fail: true },
            required_domain: None,
        }
    }

    /// Settle top-level await and one admitted literal dynamic import.
    pub fn tla_dynamic() -> Self {
        Self {
            workload: V8Workload::TlaDynamic { deny: false },
            required_domain: None,
        }
    }

    /// Attempt a dynamic import outside the minimal environment profile.
    pub fn tla_dynamic_denied() -> Self {
        Self {
            workload: V8Workload::TlaDynamic { deny: true },
            required_domain: None,
        }
    }

    /// Attempt to import an unsupported private Cordis source path.
    pub fn private_cordis_import() -> Self {
        Self {
            workload: V8Workload::PrivateCordisImport,
            required_domain: None,
        }
    }

    /// Probe selected ESM/object identity through one explicit domain lease.
    pub fn shared_module_identity(
        domain: V8CompatibilityDomainId,
        label: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::SharedModuleIdentity {
                label: label.into(),
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Trigger the official controlled failure after acquiring a domain lease.
    pub fn shared_module_identity_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::SharedModuleIdentity {
                label: String::new(),
                fail: true,
            },
            required_domain: Some(domain),
        }
    }

    /// Import the public bare `cordis` Host facade inside one explicit domain.
    pub fn virtual_cordis(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::VirtualCordis { fail: false },
            required_domain: Some(domain),
        }
    }

    /// Import the Host facade before triggering the fixed guest failure.
    pub fn virtual_cordis_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::VirtualCordis { fail: true },
            required_domain: Some(domain),
        }
    }

    /// Run the unchanged public-shape JavaScript function Plugin fixture.
    pub fn function_plugin(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::FunctionPlugin { fail },
            required_domain: Some(domain),
        }
    }

    /// Run one official public component shape from the byte-identical fixture.
    pub fn component_plugin(
        domain: V8CompatibilityDomainId,
        shape: V8ComponentShape,
        fail: bool,
    ) -> Self {
        Self {
            workload: V8Workload::ComponentPlugin { shape, fail },
            required_domain: Some(domain),
        }
    }

    /// Run one official component shape against the Context Proxy fixture.
    pub fn context_proxy_plugin(
        domain: V8CompatibilityDomainId,
        shape: V8ComponentShape,
        fail: bool,
    ) -> Self {
        Self {
            workload: V8Workload::ContextProxyPlugin { shape, fail },
            required_domain: Some(domain),
        }
    }

    /// Execute the unchanged explicit public Context construction fixture.
    pub fn context_construction(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ContextConstruction { fail: false },
            required_domain: Some(domain),
        }
    }

    /// Execute the controlled Context construction failure fixture.
    pub fn context_construction_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ContextConstruction { fail: true },
            required_domain: Some(domain),
        }
    }

    /// Execute the unchanged public `use`, `inject`, Registry and Fiber fixture.
    pub fn child_registry(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildRegistry { fail: false },
            required_domain: Some(domain),
        }
    }

    /// Execute a child whose first public apply fails and is then disposed.
    pub fn child_registry_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildRegistry { fail: true },
            required_domain: Some(domain),
        }
    }

    /// Execute the official child update, restart and replacement fixture.
    pub fn child_update_replace(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildUpdateReplace,
            required_domain: Some(domain),
        }
    }

    /// Execute the official child self-disposal fixture.
    pub fn child_self_dispose(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildSelfDispose,
            required_domain: Some(domain),
        }
    }

    /// Execute child cleanup across update, restart, replacement and disposal.
    pub fn child_lifecycle_cleanup(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildLifecycleCleanup,
            required_domain: Some(domain),
        }
    }

    /// Execute the unchanged disposer and Promise Effect fixture.
    pub fn promise_effects(mode: V8PromiseEffectMode) -> Self {
        Self {
            workload: V8Workload::PromiseEffects(mode),
            required_domain: None,
        }
    }

    /// Register a disposer that enters a non-cooperative guest loop.
    #[cfg(feature = "test-support")]
    pub fn t109_infinite_disposer() -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::T109InfiniteDisposer {
                    checkpoint: checkpoint.clone(),
                },
                required_domain: None,
            },
            checkpoint,
        )
    }

    /// Execute the unchanged sync/async iterator Effect fixture.
    pub fn iterator_effects(mode: V8IteratorEffectMode) -> Self {
        Self {
            workload: V8Workload::IteratorEffects(mode),
            required_domain: None,
        }
    }

    /// Run Config and Standard Schema behavior for one official component shape.
    pub fn config_standard_schema(
        domain: V8CompatibilityDomainId,
        shape: V8ComponentShape,
        scenario: V8ConfigScenario,
    ) -> Self {
        Self {
            workload: V8Workload::ConfigStandardSchema { shape, scenario },
            required_domain: Some(domain),
        }
    }

    /// Exercise caller-visible Error contracts without exporting guest values from V8.
    pub fn error_shapes(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ErrorShapes,
            required_domain: Some(domain),
        }
    }

    /// Exercise host-only source-map diagnostics without changing guest Errors.
    pub fn source_map_diagnostics(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::SourceMapDiagnostics,
            required_domain: Some(domain),
        }
    }

    /// Run the provider half of the ordinary JavaScript Service identity fixture.
    pub fn service_identity_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceObjectIdentity {
                consumer: false,
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one consumer generation of the ordinary JavaScript Service identity fixture.
    pub fn service_identity_consumer(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::ServiceObjectIdentity {
                consumer: true,
                fail,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the synchronous Service reentry provider, optionally publishing the generated facade.
    pub fn service_reentry_provider(
        domain: V8CompatibilityDomainId,
        portable_facade: bool,
    ) -> Self {
        Self {
            workload: V8Workload::ServiceReentry {
                consumer: false,
                portable_facade,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the unchanged synchronous Service reentry consumer.
    pub fn service_reentry_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceReentry {
                consumer: true,
                portable_facade: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the provider half of the callable, class and Symbol Service fixture.
    pub fn service_shapes_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceValueShapes {
                consumer: false,
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one consumer generation of the callable, class and Symbol Service fixture.
    pub fn service_shapes_consumer(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::ServiceValueShapes {
                consumer: true,
                fail,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one provider generation of the withdrawal/replacement fixture.
    pub fn service_replacement_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceWithdrawalReplacement {
                consumer: false,
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one consumer generation of the withdrawal/replacement fixture.
    pub fn service_replacement_consumer(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::ServiceWithdrawalReplacement {
                consumer: true,
                fail,
            },
            required_domain: Some(domain),
        }
    }

    /// Invoke a generated portable Service binding from an exact V8 plugin.
    pub fn portable_service_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableServiceConsumer {
                checkpoint: None,
                request_text: "v8",
                mismatch: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Exercise the generated V8 portable capability binding against Core.
    pub fn portable_capability(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapability,
            required_domain: Some(domain),
        }
    }

    /// Retain one capability owner for actor-local multi-Runtime accounting.
    pub fn portable_capability_retained(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityRetained,
            required_domain: Some(domain),
        }
    }

    /// Publish a generated capability-bearing portable Service in this actor.
    pub fn portable_capability_call_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallProvider,
            required_domain: Some(domain),
        }
    }

    /// Retain an admitted owner until a later generated Service invocation.
    pub fn portable_capability_matrix_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixProvider,
            required_domain: Some(domain),
        }
    }

    /// Publish the parked A turn that calls B while retaining A-owned capability authority.
    pub fn portable_capability_call_source(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallSource,
            required_domain: Some(domain),
        }
    }

    /// Transfer one generated owner and borrow into a retaining matrix provider.
    pub fn portable_capability_matrix_source(
        domain: V8CompatibilityDomainId,
        source_identity: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixSource {
                source_identity: source_identity.into(),
            },
            required_domain: Some(domain),
        }
    }

    /// Receive bootstrap claims and own the source-side stream-control turn.
    pub fn portable_capability_matrix_stream_controller(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixStreamController,
            required_domain: Some(domain),
        }
    }

    /// Issue matrix claims into an independent stream-control generation.
    pub fn portable_capability_matrix_stream_bootstrap(
        domain: V8CompatibilityDomainId,
        source_identity: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixStreamBootstrap {
                source_identity: source_identity.into(),
            },
            required_domain: Some(domain),
        }
    }

    /// Transfer real capability and stream claims to another V8 actor.
    pub fn portable_capability_call_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallConsumer {
                request: "capability",
            },
            required_domain: Some(domain),
        }
    }

    /// Exercise one typed callback failure across the parked V8 cycle.
    pub fn portable_capability_call_failure(
        domain: V8CompatibilityDomainId,
        request: &'static str,
    ) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallConsumer { request },
            required_domain: Some(domain),
        }
    }

    /// Dispatch one generated portable Event query from an exact V8 plugin.
    pub fn portable_event_query_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::Success,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose tail executes in this V8 generation.
    pub fn portable_event_waterfall_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::Success,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall and retain a structured listener failure.
    pub fn portable_event_waterfall_listener_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::ListenerFailure,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated waterfall and retain the selected listener's codec failure.
    pub fn portable_event_waterfall_listener_codec(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::ListenerCodec,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated waterfall and retain the selected listener's panic.
    pub fn portable_event_waterfall_listener_panic(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::ListenerPanic,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated waterfall whose Around provider proves typed second-use refusal.
    pub fn portable_event_waterfall_next_already_used(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::NextAlreadyUsed,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose guest tail throws at runtime.
    pub fn portable_event_waterfall_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::RuntimeThrow,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose tail returns a domain failure.
    pub fn portable_event_waterfall_domain_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::DomainFailure,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose tail violates its output schema.
    pub fn portable_event_waterfall_codec_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::CodecFailure,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Hold a generated portable waterfall tail for cancellation tests.
    #[cfg(feature = "test-support")]
    pub fn portable_event_waterfall_checkpoint(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableEventWaterfallConsumer {
                    mode: V8PortableWaterfallMode::Pending,
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Dispatch with an incompatible generated Event contract.
    pub fn portable_event_contract_mismatch(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::ContractMismatch,
            },
            required_domain: Some(domain),
        }
    }

    /// Dispatch to a responder returning a generated domain failure.
    pub fn portable_event_domain_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::DomainFailure,
            },
            required_domain: Some(domain),
        }
    }

    /// Dispatch to a responder that panics.
    pub fn portable_event_listener_panic(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::ListenerPanic,
            },
            required_domain: Some(domain),
        }
    }

    /// Reject an invalid JavaScript argument through the generated codec.
    pub fn portable_event_codec_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::CodecFailure,
            },
            required_domain: Some(domain),
        }
    }

    /// Send a graph-malformed packet through the Host op so Core performs the rejection.
    pub fn portable_event_core_packet_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::CoreInvalidPacket,
            },
            required_domain: Some(domain),
        }
    }

    /// Call the Host op with an actor-side Context identity that does not exist.
    pub fn portable_event_missing_context(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::MissingContext,
            },
            required_domain: Some(domain),
        }
    }

    /// Register one generated portable Event query listener from V8.
    pub fn portable_event_query_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::Query,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated query listener whose plain JavaScript throw remains a Core panic.
    pub fn portable_event_query_panic_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::QueryPanic,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated query listener with a deliberately closed actor command port.
    #[cfg(feature = "test-support")]
    pub fn portable_event_unavailable_query_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::UnavailableQuery,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated Around listener with a deliberately closed actor command port.
    #[cfg(feature = "test-support")]
    pub fn portable_event_unavailable_around_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::UnavailableAround,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated query listener whose actor drops the completion reply.
    #[cfg(feature = "test-support")]
    pub fn portable_event_closed_query_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::ClosedQuery,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated Around listener whose actor drops the completion reply.
    #[cfg(feature = "test-support")]
    pub fn portable_event_closed_around_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::ClosedAround,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated portable Event Observer or Mapper from V8.
    pub fn portable_event_plain_listener(domain: V8CompatibilityDomainId, mapper: bool) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: if mapper {
                    V8PortableEventListenerMode::Mapper
                } else {
                    V8PortableEventListenerMode::Observer
                },
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a query listener whose Promise remains pending until its
    /// Core-owned invocation is cancelled.
    pub fn portable_event_pending_query_listener(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableEventListener {
                    mode: V8PortableEventListenerMode::PendingQuery,
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Register one generated portable Event Around listener from V8.
    pub fn portable_event_around_listener(
        domain: V8CompatibilityDomainId,
        double_next: bool,
    ) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: if double_next {
                    V8PortableEventListenerMode::AroundDoubleNext
                } else {
                    V8PortableEventListenerMode::Around
                },
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register an Around listener that explicitly consumes its exact Core registration.
    pub fn portable_event_controlled_around_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::ControlledAround,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register an Around listener and probe the previous generation's opaque control on restart.
    pub fn portable_event_restart_probe_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::RestartProbe,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register an Around listener that pauses after its generated Next tail.
    #[cfg(feature = "test-support")]
    pub fn portable_event_pending_around_listener(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableEventListener {
                    mode: V8PortableEventListenerMode::PendingAround,
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Resolve the generated portable Service with a deliberately different
    /// binary contract identity. Core must refuse before provider work.
    pub fn portable_service_contract_mismatch(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableServiceConsumer {
                checkpoint: None,
                request_text: "v8",
                mismatch: true,
            },
            required_domain: Some(domain),
        }
    }

    /// Pause one portable consumer after its first calls while retaining the
    /// resolved occurrence. Acceptance tests use this to replace the provider
    /// before the same active JavaScript generation invokes again.
    #[cfg(feature = "test-support")]
    pub fn portable_service_consumer_checkpoint(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableServiceConsumer {
                    checkpoint: Some(checkpoint.clone()),
                    request_text: "v8",
                    mismatch: false,
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Invoke the fixture request that keeps a real Wasm provider in flight.
    #[cfg(feature = "test-support")]
    pub fn portable_service_consumer_pending_wasm(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableServiceConsumer {
                checkpoint: None,
                request_text: "spin-wasm-provider",
                mismatch: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish the generated echo portable Service from one exact V8 plugin.
    pub fn portable_service_provider(
        domain: V8CompatibilityDomainId,
        label: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::PortableServiceProvider {
                label: label.into(),
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Pause one generated provider callback inside the dedicated actor.
    #[cfg(feature = "test-support")]
    pub fn portable_service_provider_checkpoint(
        domain: V8CompatibilityDomainId,
        label: impl Into<String>,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableServiceProvider {
                    label: label.into(),
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Register the official mixin projection in this Compatibility Domain.
    pub fn mixin_configured_inject_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Mixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish both required Services used by the configured-inject consumer.
    pub fn mixin_configured_inject_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Provider,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish the optional Service observed only through `Context.get()`.
    pub fn mixin_configured_inject_optional_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::OptionalProvider,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the official configured required and undeclared optional consumer.
    pub fn mixin_configured_inject_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Consumer,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the official array-shaped required dependency declaration.
    pub fn mixin_configured_inject_array_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::ArrayConsumer,
            },
            required_domain: Some(domain),
        }
    }

    /// Register and manually withdraw one official mixin Effect.
    pub fn mixin_configured_inject_manual_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::ManualMixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Fail after mixin registration to exercise exact generation rollback.
    pub fn mixin_configured_inject_failing_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::FailingMixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Attempt one multi-property mixin whose later target conflicts atomically.
    pub fn mixin_configured_inject_conflicting_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::ConflictingMixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Start one manifest-resolved package module through the common adapter.
    pub fn package_module_plugin(
        domain: V8CompatibilityDomainId,
        package: V8PackageModulePlugin,
    ) -> Self {
        Self {
            workload: V8Workload::PackageModulePlugin(package),
            required_domain: Some(domain),
        }
    }

    /// Publish the Loader catalog required by unchanged Loader-aware plugins.
    pub fn loader_catalog_provider(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
    ) -> Self {
        Self::loader_catalog_provider_with_environment(domain, entries, serde_json::Map::new())
    }

    /// Publish Loader plus immutable values supplied by the selected host profile.
    pub fn loader_catalog_provider_with_environment(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        Self {
            workload: V8Workload::LoaderCatalogProvider {
                entries,
                environment,
                managed: None,
                builtins: Vec::new(),
                package_service: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish Loader with an exact Core-owned managed occurrence authority.
    pub fn managed_loader_catalog_provider(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, serde_json::Value>,
        managed: V8ManagedLoaderBridge,
    ) -> Self {
        Self::managed_loader_catalog_provider_with_builtins(
            domain,
            entries,
            environment,
            managed,
            Vec::new(),
        )
    }

    /// Publish Loader with exact managed occurrences and ambient builtins.
    pub fn managed_loader_catalog_provider_with_builtins(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, serde_json::Value>,
        managed: V8ManagedLoaderBridge,
        builtins: Vec<V8LoaderBuiltinEntry>,
    ) -> Self {
        Self {
            workload: V8Workload::LoaderCatalogProvider {
                entries,
                environment,
                managed: Some(managed),
                builtins,
                package_service: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Give the foreground Loader the same package lookup as the Bun backend.
    pub fn with_catalog_package_service(
        mut self,
        upstream: &Path,
        profile: &Path,
        roots: &BTreeMap<&str, &Path>,
    ) -> Self {
        if let V8Workload::LoaderCatalogProvider {
            package_service, ..
        } = &mut self.workload
        {
            *package_service = Some(serde_json::json!([upstream, profile, roots]));
        }
        self
    }

    /// Publish the launcher command-line services required by unchanged app profiles.
    pub fn cmdline_provider(domain: V8CompatibilityDomainId, args: Vec<String>) -> Self {
        Self {
            workload: V8Workload::CmdlineProvider(args),
            required_domain: Some(domain),
        }
    }

    /// Materialize this unchanged component's required Service declarations.
    pub fn inject(&self) -> InjectSpec {
        let required: &[&str] = match self.workload {
            V8Workload::ServiceReentry { consumer: true, .. } => &["fixture.reentry-object"],
            V8Workload::ServiceObjectIdentity { consumer: true, .. } => &["fixture.shared-object"],
            V8Workload::ServiceValueShapes { consumer: true, .. } => &[
                "fixture.callable-service",
                "fixture.class-service",
                "fixture.symbol-service",
            ],
            V8Workload::ServiceWithdrawalReplacement { consumer: true, .. } => {
                &["fixture.withdrawal-replacement"]
            }
            V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Consumer | V8MixinInjectRole::ArrayConsumer,
            } => &["fixture.required-service", "fixture.mixin-source"],
            _ => &[],
        };
        let mut inject = InjectSpec::none();
        for name in required {
            inject =
                inject.require_executor_local(ServiceName::new(*name), crate::service_contract());
        }
        inject
    }
}

/// Official Cordis public component classifications covered by the fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum V8ComponentShape {
    /// A callable without a constructable prototype.
    Function,
    /// A class or other constructable callback.
    Constructor,
    /// An object whose `apply` method is extracted before invocation.
    ObjectApply,
}

impl V8ComponentShape {
    fn fixture_key(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Constructor => "constructor",
            Self::ObjectApply => "object",
        }
    }
}

/// Config source cases covered by the official Standard Schema fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum V8ConfigScenario {
    /// A source object transformed by synchronous validation.
    Success,
    /// An omitted source replaced by the schema default.
    Default,
    /// A source refused with official `ValidationError` issues.
    Invalid,
    /// A source whose validator incorrectly returns a Promise.
    Async,
}

impl V8ConfigScenario {
    fn fixture_key(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Default => "default",
            Self::Invalid => "invalid",
            Self::Async => "async",
        }
    }
}

#[derive(Debug)]
struct PreparedConfigLease {
    id: u64,
    commands: ActorCommandSender,
}

impl Drop for PreparedConfigLease {
    fn drop(&mut self) {
        let _ = self
            .commands
            .send(ActorCommand::ReleasePreparedConfig { prepared: self.id });
    }
}

/// One actor-prepared guest definition retained as the core Plugin input.
///
/// The optional token names only a V8-local validated value. It owns neither
/// config policy nor lifecycle state; dropping the final core-held clone
/// releases that value from the Compatibility Domain.
#[derive(Clone, Debug)]
pub struct V8PreparedDefinition {
    config: V8GuestConfig,
    prepared_config: Option<Arc<PreparedConfigLease>>,
    package_metadata: Option<PackageMetadata>,
}

impl V8PreparedDefinition {
    fn plain(config: V8GuestConfig) -> Self {
        Self {
            config,
            package_metadata: None,
            prepared_config: None,
        }
    }

    /// Dependency metadata from the evaluated package export or the configured workload.
    pub fn inject(&self) -> InjectSpec {
        self.package_metadata
            .as_ref()
            .map(|metadata| metadata.inject.clone())
            .unwrap_or_else(|| self.config.inject())
    }

    /// Name discovered in the evaluated component export.
    #[cfg(feature = "test-support")]
    pub fn component_name(&self) -> Option<&str> {
        self.package_metadata.as_ref()?.name.as_deref()
    }

    /// Shape discovered in the evaluated component export.
    #[cfg(feature = "test-support")]
    pub fn component_shape(&self) -> Option<V8ComponentShape> {
        self.package_metadata
            .as_ref()
            .map(|metadata| metadata.shape)
    }

    /// Whether the evaluated component exposes a Config.
    #[cfg(feature = "test-support")]
    pub fn has_component_config(&self) -> bool {
        self.package_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.has_config)
    }

    fn prepared_config_id(&self) -> Option<u64> {
        self.prepared_config.as_ref().map(|lease| lease.id)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PackageMetadata {
    inject: InjectSpec,
    #[cfg(feature = "test-support")]
    name: Option<String>,
    #[cfg(feature = "test-support")]
    shape: V8ComponentShape,
    #[cfg(feature = "test-support")]
    has_config: bool,
}

#[derive(Clone, Debug)]
enum V8Workload {
    SelectedFixture,
    EventModes,
    Bail,
    Waterfall,
    WaterfallFailure,
    ListenerRouting,
    ListenerRoutingFailure,
    #[cfg(feature = "test-support")]
    ListenerRoutingSendFailure,
    NestedMutation,
    NestedMutationFailure,
    AroundNext,
    AroundNextDoubleFailure,
    AroundNextStaleFailure,
    EventErrors,
    EventErrorsFailure,
    GuestThrow,
    InfiniteLoop {
        checkpoint: Option<V8ActorBarrier>,
        sync_listener: bool,
    },
    ActorCrash,
    ModuleIdentity {
        fail: bool,
    },
    TlaDynamic {
        deny: bool,
    },
    PrivateCordisImport,
    SharedModuleIdentity {
        label: String,
        fail: bool,
    },
    VirtualCordis {
        fail: bool,
    },
    LoaderCatalogProvider {
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, Value>,
        managed: Option<V8ManagedLoaderBridge>,
        builtins: Vec<V8LoaderBuiltinEntry>,
        package_service: Option<Value>,
    },
    CmdlineProvider(Vec<String>),
    PackageModulePlugin(V8PackageModulePlugin),
    FunctionPlugin {
        fail: bool,
    },
    ComponentPlugin {
        shape: V8ComponentShape,
        fail: bool,
    },
    ContextProxyPlugin {
        shape: V8ComponentShape,
        fail: bool,
    },
    ContextConstruction {
        fail: bool,
    },
    ChildRegistry {
        fail: bool,
    },
    ChildUpdateReplace,
    ChildSelfDispose,
    ChildLifecycleCleanup,
    PromiseEffects(V8PromiseEffectMode),
    #[cfg(feature = "test-support")]
    T109InfiniteDisposer {
        checkpoint: V8ActorBarrier,
    },
    IteratorEffects(V8IteratorEffectMode),
    ConfigStandardSchema {
        shape: V8ComponentShape,
        scenario: V8ConfigScenario,
    },
    ErrorShapes,
    SourceMapDiagnostics,
    ServiceReentry {
        consumer: bool,
        portable_facade: bool,
    },
    ServiceObjectIdentity {
        consumer: bool,
        fail: bool,
    },
    ServiceValueShapes {
        consumer: bool,
        fail: bool,
    },
    ServiceWithdrawalReplacement {
        consumer: bool,
        fail: bool,
    },
    PortableServiceConsumer {
        checkpoint: Option<V8ActorBarrier>,
        request_text: &'static str,
        mismatch: bool,
    },
    PortableServiceProvider {
        label: String,
        checkpoint: Option<V8ActorBarrier>,
    },
    PortableCapability,
    PortableCapabilityRetained,
    PortableCapabilityCallProvider,
    PortableCapabilityMatrixProvider,
    PortableCapabilityCallSource,
    PortableCapabilityMatrixSource {
        source_identity: String,
    },
    PortableCapabilityMatrixStreamController,
    PortableCapabilityMatrixStreamBootstrap {
        source_identity: String,
    },
    PortableCapabilityCallConsumer {
        request: &'static str,
    },
    PortableEventQueryConsumer {
        mode: V8PortableEventMode,
    },
    PortableEventWaterfallConsumer {
        mode: V8PortableWaterfallMode,
        checkpoint: Option<V8ActorBarrier>,
    },
    PortableEventListener {
        mode: V8PortableEventListenerMode,
        checkpoint: Option<V8ActorBarrier>,
    },
    MixinConfiguredInject {
        role: V8MixinInjectRole,
    },
}

#[derive(Clone, Copy, Debug)]
enum V8PortableEventMode {
    Success,
    ContractMismatch,
    DomainFailure,
    ListenerPanic,
    CodecFailure,
    CoreInvalidPacket,
    MissingContext,
}

#[derive(Clone, Copy, Debug)]
enum V8PortableWaterfallMode {
    Success,
    ListenerFailure,
    ListenerCodec,
    ListenerPanic,
    NextAlreadyUsed,
    DomainFailure,
    CodecFailure,
    RuntimeThrow,
    #[cfg(feature = "test-support")]
    Pending,
}

#[derive(Clone, Copy, Debug)]
enum V8PortableEventListenerMode {
    Observer,
    Mapper,
    Query,
    QueryPanic,
    PendingQuery,
    Around,
    AroundDoubleNext,
    ControlledAround,
    RestartProbe,
    #[cfg(feature = "test-support")]
    UnavailableQuery,
    #[cfg(feature = "test-support")]
    UnavailableAround,
    #[cfg(feature = "test-support")]
    ClosedQuery,
    #[cfg(feature = "test-support")]
    ClosedAround,
    #[cfg(feature = "test-support")]
    PendingAround,
}

#[derive(Clone, Copy, Debug)]
enum V8MixinInjectRole {
    Mixin,
    Provider,
    OptionalProvider,
    Consumer,
    ArrayConsumer,
    ManualMixin,
    FailingMixin,
    ConflictingMixin,
}

impl V8MixinInjectRole {
    fn fixture_key(self) -> &'static str {
        match self {
            Self::Mixin => "mixinPlugin",
            Self::Provider => "provider",
            Self::OptionalProvider => "optionalProvider",
            Self::Consumer => "consumer",
            Self::ArrayConsumer => "arrayConsumer",
            Self::ManualMixin => "manualMixinPlugin",
            Self::FailingMixin => "mixinPlugin",
            Self::ConflictingMixin => "partialConflictMixinPlugin",
        }
    }
}

/// Apply ending selected by the disposer/Promise Effect fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum V8PromiseEffectMode {
    /// Return a disposer, then a Promise resolving to a disposer on restart.
    Success,
    /// Throw synchronously after registering cleanup.
    Throw,
    /// Reject a Promise after registering cleanup.
    Reject,
}

impl V8PromiseEffectMode {
    fn fixture_key(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Throw => "throw",
            Self::Reject => "reject",
        }
    }
}

/// Apply ending selected by the iterator Effect fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum V8IteratorEffectMode {
    /// Complete sync/async iterators and manually cancel one in-flight iterator.
    Success,
    /// Throw while advancing a synchronous iterator.
    SyncFailure,
    /// Reject while advancing an asynchronous iterator.
    AsyncFailure,
}

impl V8IteratorEffectMode {
    fn fixture_key(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::SyncFailure => "syncFailure",
            Self::AsyncFailure => "asyncFailure",
        }
    }
}

/// Stable failure boundary for one actor command or lifecycle phase.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum V8ActorError {
    /// A Compatibility Domain identity cannot be empty.
    #[error("V8 Compatibility Domain identity cannot be empty")]
    InvalidDomainId,
    /// One prepared guest named a different Compatibility Domain.
    #[error("V8 Compatibility Domain mismatch: expected {expected}, received {received}")]
    DomainMismatch {
        /// Domain owned by this executor.
        expected: String,
        /// Domain requested by the guest definition.
        received: String,
    },
    /// The infrastructure owner lease was already released.
    #[error("V8 Compatibility Domain owner lease is stale")]
    StaleDomainLease,
    /// The dedicated actor thread could not initialize V8.
    #[error("V8 actor startup failed: {0}")]
    Startup(String),
    /// The actor has already reached a terminal state.
    #[error("V8 actor is unavailable")]
    Unavailable,
    /// A guest task failed during the named lifecycle phase.
    #[error("V8 guest {phase} failed: {diagnostic}")]
    Guest {
        /// Stable lifecycle phase.
        phase: &'static str,
        /// Original engine diagnostic.
        diagnostic: String,
    },
    /// The owning Cordis Fiber generation retired before guest activation.
    #[error("Cordis generation retired before V8 activation")]
    StaleGeneration,
    /// A thread-safe V8 hard interrupt retired the affected domain.
    #[error("V8 guest was interrupted during {phase}")]
    Interrupted {
        /// Stable lifecycle phase interrupted by the host.
        phase: &'static str,
    },
    /// The actor itself failed while owning the named phase.
    #[error("V8 actor crashed during {phase}")]
    Crashed {
        /// Stable lifecycle phase owned by the actor at failure.
        phase: &'static str,
    },
    /// The actor thread could not be joined cleanly.
    #[error("V8 actor thread join failed")]
    Join,
}

pub(crate) struct SnapshotState {
    node_event_loop_wakes: u64,
    terminal_domain_ledger: Value,
    terminal_cleanup_error: Option<String>,
    live_domains: usize,
    live_instances: usize,
    live_domain_leases: usize,
    owner_lease_live: bool,
    live_context_handles: usize,
    live_explicit_runtimes: usize,
    created_explicit_runtimes: u64,
    live_generation_handles: usize,
    live_function_effects: usize,
    live_foreign_contexts: usize,
    live_service_values: usize,
    live_portable_providers: usize,
    pub(crate) live_portable_invocations: usize,
    pub(crate) live_capability_owned: usize,
    pub(crate) live_capability_refs: usize,
    pub(crate) live_capability_senders: usize,
    pub(crate) live_capability_receivers: usize,
    live_mixin_registrations: usize,
    live_child_fibers: usize,
    created_child_fibers: u64,
    closed_child_instances: u64,
    retained_child_records: usize,
    retained_registry_identities: usize,
    js_registry_runtime_projections: usize,
    js_child_fiber_projections: usize,
    host_facade_evaluations: usize,
    live_effect_callbacks: usize,
    live_effect_children: usize,
    live_effect_tokens: usize,
    live_dispatch_sessions: usize,
    live_event_callbacks: usize,
    live_event_registrations: usize,
    live_next_tokens: usize,
    pub(crate) live_portable_event_waterfalls: usize,
    live_prepared_configs: usize,
    #[cfg(feature = "test-support")]
    successful_event_query_callbacks: u64,
    last_trace: Option<Value>,
    completed_traces: Vec<Value>,
    terminal: V8ActorTerminal,
    events: Vec<V8ActorEvent>,
    host_diagnostics: Vec<V8HostDiagnostic>,
}

impl Default for SnapshotState {
    fn default() -> Self {
        Self {
            node_event_loop_wakes: 0,
            terminal_domain_ledger: Value::Null,
            terminal_cleanup_error: None,
            live_domains: 0,
            live_instances: 0,
            live_domain_leases: 0,
            owner_lease_live: false,
            live_context_handles: 0,
            live_explicit_runtimes: 0,
            created_explicit_runtimes: 0,
            live_generation_handles: 0,
            live_function_effects: 0,
            live_foreign_contexts: 0,
            live_service_values: 0,
            live_portable_providers: 0,
            live_portable_invocations: 0,
            live_capability_owned: 0,
            live_capability_refs: 0,
            live_capability_senders: 0,
            live_capability_receivers: 0,
            live_mixin_registrations: 0,
            live_child_fibers: 0,
            created_child_fibers: 0,
            closed_child_instances: 0,
            retained_child_records: 0,
            retained_registry_identities: 0,
            js_registry_runtime_projections: 0,
            js_child_fiber_projections: 0,
            host_facade_evaluations: 0,
            live_effect_callbacks: 0,
            live_effect_children: 0,
            live_effect_tokens: 0,
            live_dispatch_sessions: 0,
            live_event_callbacks: 0,
            live_event_registrations: 0,
            live_next_tokens: 0,
            live_portable_event_waterfalls: 0,
            live_prepared_configs: 0,
            #[cfg(feature = "test-support")]
            successful_event_query_callbacks: 0,
            last_trace: None,
            completed_traces: Vec::new(),
            terminal: V8ActorTerminal::Running,
            events: Vec::new(),
            host_diagnostics: Vec::new(),
        }
    }
}

/// Ordered actor event phase retained only for immutable diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum V8ActorPhase {
    /// The dedicated thread created its isolate.
    DomainStarted,
    /// One source config entered synchronous Standard Schema preparation.
    ConfigPreparationStarted,
    /// One synchronous Standard Schema result became a core-held prepared value.
    ConfigPreparationCompleted,
    /// One guest instance allocation became actor-resident.
    InstanceAllocated,
    /// A canceled instantiate receiver caused exact allocation rollback.
    AllocationCancelled,
    /// One delivered instance began guest activation.
    ActivationStarted,
    /// One guest task completed successfully.
    TaskCompleted,
    /// One guest task returned an engine error.
    TaskFailed,
    /// One instance reached terminal close.
    InstanceClosed,
    /// Infrastructure released its lease while generations may remain.
    DomainOwnerReleased,
    /// A hard V8 interrupt retired the domain.
    DomainInterrupted,
    /// An actor-fatal fault retired the domain.
    DomainCrashed,
    /// The isolate was dropped after normal shutdown.
    DomainClosed,
}

/// One ordered immutable actor diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8ActorEvent {
    phase: V8ActorPhase,
    instance: Option<u64>,
    diagnostic: Option<String>,
}

impl V8ActorEvent {
    /// Stable phase classification.
    pub fn phase(&self) -> V8ActorPhase {
        self.phase
    }

    /// Actor-local instance identity, when this event concerns one instance.
    pub fn instance(&self) -> Option<u64> {
        self.instance
    }

    /// Engine diagnostic retained without changing guest-visible errors.
    pub fn diagnostic(&self) -> Option<&str> {
        self.diagnostic.as_deref()
    }
}

/// Host-only source-map resolution result for one observed guest exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum V8SourceMapStatus {
    /// A source-map token produced an original location.
    Mapped,
    /// No adjacent source map was available for the generated module.
    Missing,
    /// Adjacent source-map bytes were present but invalid.
    Malformed,
    /// A valid map contained no token for the generated location.
    NoMapping,
    /// V8 exposed no usable generated JavaScript frame.
    NoFrame,
}

/// One immutable source position retained only for host diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8DiagnosticLocation {
    source_url: String,
    line: u32,
    column: u32,
    name: Option<String>,
}

impl V8DiagnosticLocation {
    pub(crate) fn new(source_url: String, line: u32, column: u32, name: Option<String>) -> Self {
        Self {
            source_url,
            line,
            column,
            name,
        }
    }

    /// Generated or original source URL.
    pub fn source_url(&self) -> &str {
        &self.source_url
    }

    /// One-based source line.
    pub fn line(&self) -> u32 {
        self.line
    }

    /// One-based source column.
    pub fn column(&self) -> u32 {
        self.column
    }

    /// V8 function name for generated frames or source-map name for originals.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

/// Immutable host observation of one original V8 exception.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8HostDiagnostic {
    label: String,
    domain: V8CompatibilityDomainId,
    instance: u64,
    generation_correlation: u64,
    fiber_id: cordis_core::FiberId,
    error_name: Option<String>,
    error_message: Option<String>,
    generated: Option<V8DiagnosticLocation>,
    original: Option<V8DiagnosticLocation>,
    mapping_status: V8SourceMapStatus,
}

impl V8HostDiagnostic {
    pub(crate) fn new(
        label: String,
        correlation: &HostDiagnosticCorrelation,
        error_name: Option<String>,
        error_message: Option<String>,
        generated: Option<V8DiagnosticLocation>,
        original: Option<V8DiagnosticLocation>,
        mapping_status: V8SourceMapStatus,
    ) -> Self {
        Self {
            label,
            domain: correlation.domain.clone(),
            instance: correlation.instance,
            generation_correlation: correlation.generation_correlation,
            fiber_id: correlation.fiber_id.clone(),
            error_name,
            error_message,
            generated,
            original,
            mapping_status,
        }
    }

    /// Fixture or integration boundary that observed the exception.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Compatibility Domain that owned the V8 isolate.
    pub fn domain(&self) -> &V8CompatibilityDomainId {
        &self.domain
    }

    /// Actor allocation correlated with the core Fiber generation.
    pub fn instance(&self) -> u64 {
        self.instance
    }

    /// Actor-local opaque label for this exact activation generation.
    pub fn generation_correlation(&self) -> u64 {
        self.generation_correlation
    }

    /// Core-owned Fiber correlation identity.
    pub fn fiber_id(&self) -> &cordis_core::FiberId {
        &self.fiber_id
    }

    /// Guest Error name copied for host presentation only.
    pub fn error_name(&self) -> Option<&str> {
        self.error_name.as_deref()
    }

    /// Guest Error message copied for host presentation only.
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Generated V8 frame before source-map application.
    pub fn generated(&self) -> Option<&V8DiagnosticLocation> {
        self.generated.as_ref()
    }

    /// Source-map original location, when mapping succeeded.
    pub fn original(&self) -> Option<&V8DiagnosticLocation> {
        self.original.as_ref()
    }

    /// Explicit mapped or fail-closed outcome.
    pub fn mapping_status(&self) -> V8SourceMapStatus {
        self.mapping_status
    }
}

#[derive(Clone)]
pub(crate) struct HostDiagnosticCorrelation {
    domain: V8CompatibilityDomainId,
    instance: u64,
    generation_correlation: u64,
    fiber_id: cordis_core::FiberId,
}

impl HostDiagnosticCorrelation {
    fn new(
        domain: V8CompatibilityDomainId,
        instance: u64,
        generation_correlation: u64,
        fiber_id: cordis_core::FiberId,
    ) -> Self {
        Self {
            domain,
            instance,
            generation_correlation,
            fiber_id,
        }
    }
}

/// Terminal state of one Compatibility Domain actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum V8ActorTerminal {
    /// The actor still accepts commands.
    Running,
    /// The actor was shut down normally.
    Closed,
    /// A hard V8 interrupt retired the poisoned isolate.
    Interrupted,
    /// The actor thread failed unexpectedly.
    Crashed,
}

/// Immutable diagnostic projection of V8 actor resource state.
#[derive(Clone, Debug, PartialEq)]
pub struct V8ActorSnapshot {
    node_event_loop_wakes: u64,
    terminal_domain_ledger: Value,
    terminal_cleanup_error: Option<String>,
    live_domains: usize,
    live_instances: usize,
    live_domain_leases: usize,
    owner_lease_live: bool,
    live_context_handles: usize,
    live_explicit_runtimes: usize,
    created_explicit_runtimes: u64,
    live_generation_handles: usize,
    live_function_effects: usize,
    live_foreign_contexts: usize,
    live_service_values: usize,
    live_portable_providers: usize,
    live_portable_invocations: usize,
    live_capability_owned: usize,
    live_capability_refs: usize,
    live_capability_senders: usize,
    live_capability_receivers: usize,
    live_mixin_registrations: usize,
    live_child_fibers: usize,
    created_child_fibers: u64,
    closed_child_instances: u64,
    retained_child_records: usize,
    retained_registry_identities: usize,
    js_registry_runtime_projections: usize,
    js_child_fiber_projections: usize,
    host_facade_evaluations: usize,
    live_effect_callbacks: usize,
    live_effect_children: usize,
    live_effect_tokens: usize,
    live_dispatch_sessions: usize,
    live_event_callbacks: usize,
    live_event_registrations: usize,
    live_next_tokens: usize,
    live_portable_event_waterfalls: usize,
    live_prepared_configs: usize,
    live_isolate_handles: usize,
    unjoined_actor_threads: usize,
    last_trace: Option<Value>,
    completed_traces: Vec<Value>,
    terminal: V8ActorTerminal,
    events: Vec<V8ActorEvent>,
    host_diagnostics: Vec<V8HostDiagnostic>,
}

impl V8ActorSnapshot {
    /// Readiness polls made by the Node actor outside lifecycle commands.
    pub fn node_event_loop_wakes(&self) -> u64 {
        self.node_event_loop_wakes
    }

    /// Observed resource counts before isolate destruction.
    pub fn terminal_domain_ledger(&self) -> &Value {
        &self.terminal_domain_ledger
    }

    /// Error that prevented the actor from completing terminal cleanup.
    pub fn terminal_cleanup_error(&self) -> Option<&str> {
        self.terminal_cleanup_error.as_deref()
    }

    /// Compatibility Domains still retaining a live isolate.
    pub fn live_domains(&self) -> usize {
        self.live_domains
    }

    /// Guest instances still retained by the actor.
    pub fn live_instances(&self) -> usize {
        self.live_instances
    }

    /// Infrastructure and generation leases currently retaining this domain.
    pub fn live_domain_leases(&self) -> usize {
        self.live_domain_leases
    }

    /// Whether infrastructure can still admit replacement generations.
    pub fn owner_lease_live(&self) -> bool {
        self.owner_lease_live
    }

    /// Explicit public `Context` handles retained by the compatibility bridge.
    pub fn live_context_handles(&self) -> usize {
        self.live_context_handles
    }

    /// Explicit JavaScript-created core Runtimes still retained by the guest.
    pub fn live_explicit_runtimes(&self) -> usize {
        self.live_explicit_runtimes
    }

    /// Explicit JavaScript Context constructions completed in this domain.
    pub fn created_explicit_runtimes(&self) -> u64 {
        self.created_explicit_runtimes
    }

    /// Diagnostic generation probes still retained outside the actor.
    pub fn live_generation_handles(&self) -> usize {
        self.live_generation_handles
    }

    /// JavaScript cleanup callbacks retained for core-owned close Effects.
    pub fn live_function_effects(&self) -> usize {
        self.live_function_effects
    }

    /// JavaScript cleanup callbacks retained for all public component shapes.
    pub fn live_component_effects(&self) -> usize {
        self.live_function_effects
    }

    /// V8 cleanup callbacks retained only for core-owned Effect children.
    pub fn live_effect_callbacks(&self) -> usize {
        self.live_effect_callbacks
    }

    /// V8 disposer callbacks retained inside live iterator/Promise Effects.
    pub fn live_effect_children(&self) -> usize {
        self.live_effect_children
    }

    /// Generation-bound opaque Effect claim tokens retained by the bridge.
    pub fn live_effect_tokens(&self) -> usize {
        self.live_effect_tokens
    }

    /// Opaque exact-generation guards retained by projected guest Contexts.
    pub fn live_foreign_contexts(&self) -> usize {
        self.live_foreign_contexts
    }

    /// Generation-scoped V8 values referenced by core-owned Service occurrences.
    pub fn live_service_values(&self) -> usize {
        self.live_service_values
    }

    /// Generated JavaScript callbacks retained by live portable occurrences.
    pub fn live_portable_providers(&self) -> usize {
        self.live_portable_providers
    }

    /// Actor-local opaque capability owner representations.
    pub fn live_capability_owned(&self) -> usize {
        self.live_capability_owned
    }
    /// Actor-local generation borrow representations.
    pub fn live_capability_refs(&self) -> usize {
        self.live_capability_refs
    }
    /// Actor-local stream sender representations.
    pub fn live_capability_senders(&self) -> usize {
        self.live_capability_senders
    }
    /// Actor-local stream receiver representations.
    pub fn live_capability_receivers(&self) -> usize {
        self.live_capability_receivers
    }

    /// Portable provider calls still owned by the actor crash/drain guard.
    pub fn live_portable_invocations(&self) -> usize {
        self.live_portable_invocations
    }

    /// Generated V8 waterfall tails retained by live Core invocations.
    pub fn live_portable_event_waterfalls(&self) -> usize {
        self.live_portable_event_waterfalls
    }

    /// Mixin property projections retained by live core-owned generations.
    pub fn live_mixin_registrations(&self) -> usize {
        self.live_mixin_registrations
    }

    /// Real core-owned child Fibers still retained by public guest contexts.
    pub fn live_child_fibers(&self) -> usize {
        self.live_child_fibers
    }

    /// Real core-owned child Fibers admitted during this Compatibility Domain.
    pub fn created_child_fibers(&self) -> u64 {
        self.created_child_fibers
    }

    /// Foreign child instances closed by the real core lifecycle owner.
    pub fn closed_child_instances(&self) -> u64 {
        self.closed_child_instances
    }

    /// Rust correlation records retained after child settlement.
    pub fn retained_child_records(&self) -> usize {
        self.retained_child_records
    }

    /// Rust callback identity projections retained after child settlement.
    pub fn retained_registry_identities(&self) -> usize {
        self.retained_registry_identities
    }

    /// JavaScript public Registry runtime projections retained by the facade.
    pub fn js_registry_runtime_projections(&self) -> usize {
        self.js_registry_runtime_projections
    }

    /// JavaScript public Fiber projections retained by the facade.
    pub fn js_child_fiber_projections(&self) -> usize {
        self.js_child_fiber_projections
    }

    /// Number of times the target Host facade module evaluated in this domain.
    pub fn host_facade_evaluations(&self) -> usize {
        self.host_facade_evaluations
    }

    /// Core dispatch sessions still awaiting guest callback progress.
    pub fn live_dispatch_sessions(&self) -> usize {
        self.live_dispatch_sessions
    }

    /// Opaque V8 callback handles retained by the compatibility bridge.
    pub fn live_event_callbacks(&self) -> usize {
        self.live_event_callbacks
    }

    /// Core-owned Event registrations retained by guest roots.
    pub fn live_event_registrations(&self) -> usize {
        self.live_event_registrations
    }

    /// Consumed Around continuation receipts retained for guest diagnostics.
    pub fn live_next_tokens(&self) -> usize {
        self.live_next_tokens
    }

    /// Standard Schema results retained by core-held prepared guest inputs.
    pub fn live_prepared_configs(&self) -> usize {
        self.live_prepared_configs
    }

    /// Thread-safe V8 control handles still retained by the host endpoint.
    pub fn live_isolate_handles(&self) -> usize {
        self.live_isolate_handles
    }

    /// Dedicated actor thread handles not yet joined by terminal shutdown.
    pub fn unjoined_actor_threads(&self) -> usize {
        self.unjoined_actor_threads
    }

    /// Last completed guest-visible fixture trace.
    pub fn last_trace(&self) -> Option<&Value> {
        self.last_trace.as_ref()
    }

    /// Every completed guest activation/disposal trace in actor order.
    pub fn completed_traces(&self) -> &[Value] {
        &self.completed_traces
    }

    /// Current terminal classification for this actor.
    pub fn terminal(&self) -> V8ActorTerminal {
        self.terminal
    }

    /// Ordered diagnostics for actor allocation, task, failure and teardown.
    pub fn events(&self) -> &[V8ActorEvent] {
        &self.events
    }

    /// Ordered host-only exception observations.
    pub fn host_diagnostics(&self) -> &[V8HostDiagnostic] {
        &self.host_diagnostics
    }
}

/// One V8 Compatibility Domain running on a dedicated actor thread.
#[derive(Clone)]
pub struct V8ActorExecutor {
    client: Arc<ActorClient>,
}

impl V8ActorExecutor {
    /// Start one Compatibility Domain and wait until its isolate exists.
    pub fn start() -> Result<Self, V8ActorError> {
        let domain = V8CompatibilityDomainId::new("cordis-v8-actor/default")?;
        Self::start_compatibility_domain(domain)
    }

    /// Sample native resources on the actor between lifecycle turns.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn observe_runtime_resources(&self) -> Result<Value, V8ActorError> {
        let (reply, receive) = oneshot::channel();
        self.client
            .commands
            .send(ActorCommand::ObserveRuntimeResources { reply })
            .map_err(|_| V8ActorError::Unavailable)?;
        receive.await.map_err(|_| V8ActorError::Unavailable)
    }

    /// Start one explicitly identified Compatibility Domain with an owner lease.
    pub fn start_compatibility_domain(
        domain: V8CompatibilityDomainId,
    ) -> Result<Self, V8ActorError> {
        Self::start_compatibility_domain_with_environment(domain, V8EnvironmentProfile::Minimal)
    }

    /// Start a domain with one explicitly named host-environment profile.
    pub fn start_compatibility_domain_with_environment(
        domain: V8CompatibilityDomainId,
        environment: V8EnvironmentProfile,
    ) -> Result<Self, V8ActorError> {
        Self::start_compatibility_domain_with_host_modules(domain, environment, BTreeMap::new())
    }

    /// Start a domain with host-owned virtual module aliases.
    pub fn start_compatibility_domain_with_host_modules(
        domain: V8CompatibilityDomainId,
        environment: V8EnvironmentProfile,
        host_modules: BTreeMap<String, ModuleSpecifier>,
    ) -> Result<Self, V8ActorError> {
        Self::start_compatibility_domain_with_host_modules_and_idle_progress(
            domain,
            environment,
            host_modules,
            true,
        )
    }

    /// Start a domain and explicitly select whether Node advances while no
    /// lifecycle command is executing.
    #[doc(hidden)]
    pub fn start_compatibility_domain_with_host_modules_and_idle_progress(
        domain: V8CompatibilityDomainId,
        environment: V8EnvironmentProfile,
        host_modules: BTreeMap<String, ModuleSpecifier>,
        drive_event_loop_while_idle: bool,
    ) -> Result<Self, V8ActorError> {
        Self::start_domain(
            domain,
            environment,
            host_modules,
            drive_event_loop_while_idle,
            None,
        )
    }

    /// Start the pinned DSH Host domain with its validated PTY dependency.
    pub fn start_dsh_host_domain(
        domain: V8CompatibilityDomainId,
        host_modules: BTreeMap<String, ModuleSpecifier>,
        root: &std::path::Path,
    ) -> Result<Self, V8ActorError> {
        let addon = crate::dsh_pty::resolve(root)
            .map_err(|error| V8ActorError::Startup(format!("{error:#}")))?;
        Self::start_domain(
            domain,
            V8EnvironmentProfile::WebT059,
            host_modules,
            true,
            Some(addon),
        )
    }

    fn start_domain(
        domain: V8CompatibilityDomainId,
        environment: V8EnvironmentProfile,
        host_modules: BTreeMap<String, ModuleSpecifier>,
        drive_event_loop_while_idle: bool,
        dsh_pty_addon: Option<crate::dsh_pty::DshPtyAddon>,
    ) -> Result<Self, V8ActorError> {
        let (commands, receiver) = async_mpsc::unbounded_channel();
        let (ready, started) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(SnapshotState::default()));
        let portable_invocations = Arc::new(PortableInvocationRegistry::new(Arc::clone(&snapshot)));
        let actor_snapshot = Arc::clone(&snapshot);
        let domain_control = Arc::new(Mutex::new(DomainControlState::default()));
        let actor_domain_control = Arc::clone(&domain_control);
        let actor_domain = domain.clone();
        let panic_snapshot = Arc::clone(&snapshot);
        let panic_domain_control = Arc::clone(&domain_control);
        let actor_portable_invocations = Arc::clone(&portable_invocations);
        let next_parked_callback_barrier = Arc::new(Mutex::new(None));
        let actor_next_parked_callback_barrier = Arc::clone(&next_parked_callback_barrier);
        let panic_portable_invocations = Arc::clone(&portable_invocations);
        let join = std::thread::Builder::new()
            .name("cordis-v8-actor".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    actor_main(
                        receiver,
                        ready,
                        actor_snapshot,
                        actor_domain_control,
                        actor_domain,
                        actor_portable_invocations,
                        actor_next_parked_callback_barrier,
                        (
                            environment,
                            host_modules,
                            drive_event_loop_while_idle,
                            dsh_pty_addon,
                        ),
                    )
                }));
                if outcome.is_err() {
                    let mut snapshot = panic_snapshot.lock();
                    snapshot.live_domains = 0;
                    snapshot.live_instances = 0;
                    snapshot.live_domain_leases = 0;
                    snapshot.owner_lease_live = false;
                    snapshot.live_context_handles = 0;
                    snapshot.live_explicit_runtimes = 0;
                    snapshot.live_function_effects = 0;
                    snapshot.live_foreign_contexts = 0;
                    snapshot.live_service_values = 0;
                    snapshot.live_portable_providers = 0;
                    snapshot.live_portable_invocations = 0;
                    snapshot.live_mixin_registrations = 0;
                    snapshot.live_child_fibers = 0;
                    snapshot.retained_child_records = 0;
                    snapshot.retained_registry_identities = 0;
                    snapshot.js_registry_runtime_projections = 0;
                    snapshot.js_child_fiber_projections = 0;
                    snapshot.live_effect_callbacks = 0;
                    snapshot.live_effect_children = 0;
                    snapshot.live_effect_tokens = 0;
                    snapshot.live_dispatch_sessions = 0;
                    snapshot.live_event_callbacks = 0;
                    snapshot.live_event_registrations = 0;
                    snapshot.live_next_tokens = 0;
                    snapshot.live_portable_event_waterfalls = 0;
                    snapshot.live_prepared_configs = 0;
                    snapshot.terminal = V8ActorTerminal::Crashed;
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::DomainCrashed,
                        None,
                        Some("actor thread panic".into()),
                    );
                    drop(snapshot);
                    panic_portable_invocations
                        .fail_all("portable/js-actor-crash", "V8 provider actor crashed");
                    // Publish terminal truth before closing the turn acknowledgement.  A
                    // caller released by that acknowledgement can therefore join the dead
                    // actor without attempting to send another command to it.
                    let mut control = panic_domain_control.lock();
                    control.admission = DomainAdmission::Shutdown;
                    control.claim_changed.notify_one();
                    control.active.take();
                    control.parked.clear();
                }
            })
            .map_err(|error| V8ActorError::Startup(error.to_string()))?;
        let isolate_handle = match started.recv() {
            Ok(Ok(handle)) => handle,
            Ok(Err(error)) => {
                let _ = join.join();
                return Err(error);
            }
            Err(_) => {
                let _ = join.join();
                return Err(V8ActorError::Startup(
                    "actor exited before V8 initialized".into(),
                ));
            }
        };
        Ok(Self {
            client: Arc::new(ActorClient {
                commands,
                domain,
                portable_execution_domain: portable_invocations.domain.clone(),
                #[cfg(all(test, feature = "test-support"))]
                portable_invocations,
                next_instance: AtomicU64::new(0),
                next_prepared_config: AtomicU64::new(0),
                snapshot,
                join: Mutex::new(ActorJoin {
                    thread: Some(join),
                    receipt: None,
                }),
                generation_handles: Mutex::new(Vec::new()),
                instance_routes: Mutex::new(Vec::new()),
                domain_control,
                owner_lease_live: AtomicBool::new(true),
                next_instantiate_barrier: Mutex::new(None),
                next_activation_barrier: Mutex::new(None),
                next_effect_barrier: Arc::new(Mutex::new(None)),
                #[cfg(feature = "test-support")]
                next_parked_callback_barrier,
                #[cfg(feature = "test-support")]
                next_close_queued: Mutex::new(None),
                #[cfg(feature = "test-support")]
                next_read_queued: Mutex::new(None),
                isolate_handle: Mutex::new(Some(isolate_handle)),
            }),
        })
    }

    /// Observe resource counts and the last immutable guest trace.
    pub fn snapshot(&self) -> V8ActorSnapshot {
        let snapshot = self.client.snapshot.lock();
        V8ActorSnapshot {
            node_event_loop_wakes: snapshot.node_event_loop_wakes,
            terminal_domain_ledger: snapshot.terminal_domain_ledger.clone(),
            terminal_cleanup_error: snapshot.terminal_cleanup_error.clone(),
            live_domains: snapshot.live_domains,
            live_instances: snapshot.live_instances,
            live_domain_leases: snapshot.live_domain_leases,
            owner_lease_live: snapshot.owner_lease_live,
            live_context_handles: snapshot.live_context_handles,
            live_explicit_runtimes: snapshot.live_explicit_runtimes,
            created_explicit_runtimes: snapshot.created_explicit_runtimes,
            live_generation_handles: snapshot.live_generation_handles,
            live_function_effects: snapshot.live_function_effects,
            live_foreign_contexts: snapshot.live_foreign_contexts,
            live_service_values: snapshot.live_service_values,
            live_portable_providers: snapshot.live_portable_providers,
            live_portable_invocations: snapshot.live_portable_invocations,
            live_capability_owned: snapshot.live_capability_owned,
            live_capability_refs: snapshot.live_capability_refs,
            live_capability_senders: snapshot.live_capability_senders,
            live_capability_receivers: snapshot.live_capability_receivers,
            live_mixin_registrations: snapshot.live_mixin_registrations,
            live_child_fibers: snapshot.live_child_fibers,
            created_child_fibers: snapshot.created_child_fibers,
            closed_child_instances: snapshot.closed_child_instances,
            retained_child_records: snapshot.retained_child_records,
            retained_registry_identities: snapshot.retained_registry_identities,
            js_registry_runtime_projections: snapshot.js_registry_runtime_projections,
            js_child_fiber_projections: snapshot.js_child_fiber_projections,
            host_facade_evaluations: snapshot.host_facade_evaluations,
            live_effect_callbacks: snapshot.live_effect_callbacks,
            live_effect_children: snapshot.live_effect_children,
            live_effect_tokens: snapshot.live_effect_tokens,
            live_dispatch_sessions: snapshot.live_dispatch_sessions,
            live_event_callbacks: snapshot.live_event_callbacks,
            live_event_registrations: snapshot.live_event_registrations,
            live_next_tokens: snapshot.live_next_tokens,
            live_portable_event_waterfalls: snapshot.live_portable_event_waterfalls,
            live_prepared_configs: snapshot.live_prepared_configs,
            live_isolate_handles: usize::from(self.client.isolate_handle.lock().is_some()),
            unjoined_actor_threads: usize::from(self.client.join.lock().is_pending()),
            last_trace: snapshot.last_trace.clone(),
            completed_traces: snapshot.completed_traces.clone(),
            terminal: snapshot.terminal,
            events: snapshot.events.clone(),
            host_diagnostics: snapshot.host_diagnostics.clone(),
        }
    }

    /// Count successful portable query callbacks completed by this actor.
    #[cfg(feature = "test-support")]
    pub fn successful_event_query_callbacks(&self) -> u64 {
        self.client.snapshot.lock().successful_event_query_callbacks
    }

    /// Resolve the last guest-consumed portable Event failure receipt.
    pub async fn resolved_event_failure_receipt(
        &self,
        receipt: u32,
    ) -> Result<Option<cordis_core::event::ListenerRegistrationId>, V8ActorError> {
        let (reply, response) = oneshot::channel();
        self.client
            .commands
            .send(ActorCommand::ResolvedPortableEventFailureReceipt { receipt, reply })
            .map_err(|_| V8ActorError::Unavailable)?;
        #[cfg(feature = "test-support")]
        if let Some(acknowledgement) = self.client.next_read_queued.lock().take() {
            acknowledgement.acknowledge();
        }
        response.await.map_err(|_| V8ActorError::Unavailable)
    }

    /// Snapshot the live Core listener occurrences owned by this actor.
    pub async fn portable_event_registrations(
        &self,
    ) -> Result<Vec<cordis_core::event::ListenerRegistrationId>, V8ActorError> {
        let (reply, response) = oneshot::channel();
        self.client
            .commands
            .send(ActorCommand::PortableEventRegistrations { reply })
            .map_err(|_| V8ActorError::Unavailable)?;
        response.await.map_err(|_| V8ActorError::Unavailable)
    }

    /// Drain Core-owned guest effects before foreground graph teardown closes
    /// their Contexts and withdraws the services used by their disposers.
    #[cfg(feature = "dsh-host")]
    #[doc(hidden)]
    pub async fn drain_foreground_effects(
        &self,
        mount: Option<cordis_core::FiberId>,
        loader: Option<cordis_core::FiberId>,
    ) -> Result<Vec<String>, V8ActorError> {
        let (reply, response) = oneshot::channel();
        self.client
            .commands
            .send(ActorCommand::ForegroundEffects {
                mount,
                loader,
                reply,
            })
            .map_err(|_| V8ActorError::Unavailable)?;
        let groups = response.await.map_err(|_| V8ActorError::Unavailable)?;
        let mut failures = Vec::new();
        for (instance, group) in groups {
            let report = group.close().await;
            failures.extend(report.failures().iter().map(|failure| {
                format!(
                    "guest generation {instance} Core cleanup: {}",
                    failure.diagnostic()
                )
            }));
        }
        Ok(failures)
    }

    /// Retire the domain, drop its isolate, and join the actor thread.
    pub async fn shutdown(&self) -> Result<(), V8ActorError> {
        self.client.shutdown().await
    }

    /// Release the infrastructure lease; the final generation lease then closes the domain.
    pub async fn release_owner_lease(&self) -> Result<(), V8ActorError> {
        self.client.release_owner_lease().await
    }

    /// Invoke a zero-argument executor-local Service method through an exact live Fiber.
    #[doc(hidden)]
    pub async fn call_service_json(
        &self,
        fiber: &cordis_core::FiberHandle,
        service: &str,
        method: &str,
    ) -> Result<Value, V8ActorError> {
        self.call_service_json_with_args(fiber, service, method, Vec::new())
            .await
    }

    /// Invoke a method on an executor-local Service through an exact live Fiber.
    #[doc(hidden)]
    pub async fn call_service_json_with_args(
        &self,
        fiber: &cordis_core::FiberHandle,
        service: &str,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, V8ActorError> {
        let fiber = fiber.id();
        let instance = self.client.route_instance(&fiber)?;
        let (reply, response) = oneshot::channel();
        self.client
            .commands
            .send(ActorCommand::CallServiceJson {
                instance,
                fiber,
                service: service.to_owned(),
                method: method.to_owned(),
                args,
                reply,
            })
            .map_err(|_| V8ActorError::Unavailable)?;
        response.await.map_err(|_| V8ActorError::Unavailable)?
    }

    /// Resolve the actor-local JavaScript UID for one exact Core Fiber identity.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn fiber_projection_uid(
        &self,
        fiber: &cordis_core::FiberId,
    ) -> Result<u32, V8ActorError> {
        let instance = self.client.route_instance(fiber)?;
        let (reply, response) = oneshot::channel();
        self.client
            .commands
            .send(ActorCommand::FiberProjectionUid {
                instance,
                fiber: fiber.clone(),
                reply,
            })
            .map_err(|_| V8ActorError::Unavailable)?;
        response.await.map_err(|_| V8ActorError::Unavailable)?
    }

    /// Observe the actor instance and exact Core generation routed for this Fiber.
    pub fn routed_generation(
        &self,
        fiber: &cordis_core::FiberId,
    ) -> Result<(u64, ForeignGenerationHandle), V8ActorError> {
        self.client
            .instance_routes
            .lock()
            .iter()
            .find_map(|(instance, generation, id)| {
                (id == fiber && generation.validate().is_ok())
                    .then(|| (*instance, generation.clone()))
            })
            .ok_or(V8ActorError::StaleGeneration)
    }

    /// Drain diagnostic copies of the exact generation guards issued during activation.
    ///
    /// These probes carry no guest value or lifecycle authority beyond the
    /// core-owned generation capability they wrap.
    pub fn take_generation_handles(&self) -> Vec<ForeignGenerationHandle> {
        let handles = std::mem::take(&mut *self.client.generation_handles.lock())
            .into_iter()
            .map(|(_, handle)| handle)
            .collect();
        self.client.snapshot.lock().live_generation_handles = 0;
        handles
    }

    /// Pause the next actor allocation after it exists and before delivery.
    pub fn block_next_instantiate(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        let replaced = self
            .client
            .next_instantiate_barrier
            .lock()
            .replace(barrier.clone());
        assert!(
            replaced.is_none(),
            "only one instantiate barrier may be armed"
        );
        barrier
    }

    /// Pause the next activation after delivery and before guest evaluation.
    pub fn block_next_activation(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        let replaced = self
            .client
            .next_activation_barrier
            .lock()
            .replace(barrier.clone());
        assert!(
            replaced.is_none(),
            "only one activation barrier may be armed"
        );
        barrier
    }

    /// Pause the next core-claimed guest Effect before its V8 callback starts.
    pub fn block_next_effect(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        let replaced = self
            .client
            .next_effect_barrier
            .lock()
            .replace(barrier.clone());
        assert!(replaced.is_none(), "only one Effect barrier may be armed");
        barrier
    }

    /// Pause the next nested portable callback after its outer turn is parked.
    #[cfg(feature = "test-support")]
    pub fn block_next_parked_callback(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        let replaced = self
            .client
            .next_parked_callback_barrier
            .lock()
            .replace(barrier.clone());
        assert!(
            replaced.is_none(),
            "only one parked callback barrier may be armed"
        );
        barrier
    }

    /// Acknowledge that the next exact-generation close entered the actor queue.
    #[cfg(feature = "test-support")]
    pub fn acknowledge_next_close_queued(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        assert!(
            self.client
                .next_close_queued
                .lock()
                .replace(barrier.clone())
                .is_none(),
            "only one close-queue acknowledgement may be armed"
        );
        barrier
    }

    /// Acknowledge that the next ordinary read entered the actor queue.
    #[cfg(feature = "test-support")]
    pub fn acknowledge_next_read_queued(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        assert!(
            self.client
                .next_read_queued
                .lock()
                .replace(barrier.clone())
                .is_none(),
            "only one read-queue acknowledgement may be armed"
        );
        barrier
    }

    /// Await the Core-owned terminal claim for the exact parked generation.
    #[cfg(feature = "test-support")]
    pub async fn wait_parked_dispose_claimed_for_test(&self) {
        let context = self
            .client
            .domain_control
            .lock()
            .parked
            .last()
            .expect("test requires one exact parked generation")
            .context
            .clone();
        context.wait_dispose_claimed().await;
    }

    /// Await Core's exact-generation replacement or disposal commit.
    #[cfg(feature = "test-support")]
    pub async fn wait_parked_generation_closing_for_test(&self) {
        let context = self
            .client
            .domain_control
            .lock()
            .parked
            .last()
            .expect("test requires one exact parked generation")
            .context
            .clone();
        context.wait_generation_closing().await;
    }

    /// Observe that a test-issued interrupt has claimed the current actor turn.
    #[cfg(feature = "test-support")]
    pub fn interrupt_claimed_for_test(&self) -> bool {
        self.client
            .domain_control
            .try_lock()
            .is_some_and(|control| {
                control
                    .active
                    .as_ref()
                    .is_some_and(|active| active.interrupt_ack.is_some())
                    || control
                        .parked
                        .last()
                        .is_some_and(|parked| parked.interrupt_ack.is_some())
            })
    }

    /// Await the committed interrupt claim without elapsed-time polling.
    #[cfg(feature = "test-support")]
    pub async fn wait_interrupt_claimed_for_test(&self) {
        loop {
            let changed = {
                let control = self.client.domain_control.lock();
                if control
                    .active
                    .as_ref()
                    .is_some_and(|active| active.interrupt_ack.is_some())
                    || control
                        .parked
                        .last()
                        .is_some_and(|parked| parked.interrupt_ack.is_some())
                {
                    return;
                }
                Arc::clone(&control.claim_changed)
            };
            changed.notified().await;
        }
    }

    #[cfg(feature = "test-support")]
    /// Observe whether the actor currently owns an exact-generation turn.
    pub fn actor_turn_active_for_test(&self) -> bool {
        self.client
            .domain_control
            .try_lock()
            .is_some_and(|control| control.active.is_some())
    }

    /// Observe that domain-wide shutdown has permanently superseded admission.
    #[cfg(feature = "test-support")]
    pub fn shutdown_claimed_for_test(&self) -> bool {
        self.client
            .domain_control
            .try_lock()
            .is_some_and(|control| control.admission == DomainAdmission::Shutdown)
    }

    /// Await the committed domain shutdown claim without elapsed-time polling.
    #[cfg(feature = "test-support")]
    pub async fn wait_shutdown_claimed_for_test(&self) {
        loop {
            let changed = {
                let control = self.client.domain_control.lock();
                if control.admission == DomainAdmission::Shutdown {
                    return;
                }
                Arc::clone(&control.claim_changed)
            };
            changed.notified().await;
        }
    }

    /// Pause the next actor turn after guest completion and before interrupt acknowledgement.
    #[cfg(feature = "test-support")]
    pub fn block_next_turn_completion(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        let mut control = self.client.domain_control.lock();
        assert!(
            control.finish_barrier.replace(barrier.clone()).is_none(),
            "only one turn-completion barrier may be armed"
        );
        barrier
    }

    /// Pause retirement after Core disposal and actor join, before publishing the receipt.
    #[cfg(feature = "test-support")]
    pub fn block_retirement_publication_for_test(&self) -> V8ActorBarrier {
        let barrier = V8ActorBarrier::new();
        let mut control = self.client.domain_control.lock();
        assert!(control.retirement.is_none());
        assert!(
            control
                .retirement_barrier
                .replace(barrier.clone())
                .is_none()
        );
        barrier
    }

    /// Panic the actor after its current guest turn returns but before turn acknowledgement.
    #[cfg(feature = "test-support")]
    pub fn panic_next_turn_completion_for_test(&self) {
        let mut control = self.client.domain_control.lock();
        assert!(
            !control.panic_on_finish,
            "turn-completion panic already armed"
        );
        control.panic_on_finish = true;
    }

    /// Terminate the current exact-generation V8 turn and retire its isolate.
    pub async fn interrupt(&self) -> Result<(), V8ActorError> {
        let receipt = {
            let mut control = self.client.domain_control.lock();
            if let Some(retirement) = &control.retirement {
                if !retirement.interrupt_claimed {
                    return Err(V8ActorError::Unavailable);
                }
                retirement.receipt.clone()
            } else {
                if control.admission != DomainAdmission::Open
                    || self.client.snapshot.lock().terminal != V8ActorTerminal::Running
                {
                    return Err(V8ActorError::Unavailable);
                }
                let turn = control
                    .active
                    .as_ref()
                    .or_else(|| control.parked.last())
                    .ok_or(V8ActorError::Unavailable)?;
                let target = (turn.instance, turn.context.clone());
                control.next_close_claim = control
                    .next_close_claim
                    .checked_add(1)
                    .ok_or(V8ActorError::Unavailable)?;
                let claim = control.next_close_claim;
                control.admission = DomainAdmission::Interrupt(claim);
                control.claim_changed.notify_one();
                let (acknowledge, acknowledged) = oneshot::channel();
                let parked = control.active.is_none();
                if let Some(active) = control.active.as_mut() {
                    active.interrupt_ack = Some(acknowledge);
                } else {
                    control.parked.last_mut().unwrap().interrupt_ack = Some(acknowledge);
                }
                let interrupted = (parked && !control.polling_package_events)
                    || self
                        .client
                        .isolate_handle
                        .lock()
                        .as_ref()
                        .is_some_and(v8::IsolateHandle::terminate_execution);
                if !interrupted {
                    control
                        .active
                        .as_mut()
                        .and_then(|active| active.interrupt_ack.take());
                    control
                        .parked
                        .last_mut()
                        .and_then(|parked| parked.interrupt_ack.take());
                    if control.admission == DomainAdmission::Interrupt(claim) {
                        control.admission = DomainAdmission::Open;
                    }
                    return Err(V8ActorError::Unavailable);
                }
                // V8 termination stops executing code. The command also
                // wakes a provider waiting on an idle event loop.
                let _ = self.client.commands.send(ActorCommand::InterruptTurn);
                if let Some(checkpoint) = control
                    .active
                    .as_ref()
                    .and_then(|active| active.checkpoint.as_ref())
                {
                    checkpoint.release();
                }
                self.client.start_retirement(
                    &mut control,
                    Some(InterruptRetirement {
                        instance: target.0,
                        context: target.1,
                        acknowledged,
                    }),
                )
            }
        };
        if wait_for_completion(receipt).await? {
            Ok(())
        } else {
            Err(V8ActorError::Unavailable)
        }
    }
}

impl PluginExecutor for V8ActorExecutor {
    type Config = V8GuestConfig;
    type Definition = V8PreparedDefinition;
    type Instance = V8ActorInstance;
    type Error = V8ActorError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        if let Some(required) = &config.required_domain
            && required != &self.client.domain
        {
            return Err(V8ActorError::DomainMismatch {
                expected: self.client.domain.as_str().to_owned(),
                received: required.as_str().to_owned(),
            });
        }
        if let V8Workload::PackageModulePlugin(package) = &config.workload {
            let (reply, response) = mpsc::sync_channel(1);
            self.client
                .commands
                .send(ActorCommand::PreparePackage {
                    package: package.clone(),
                    reply,
                })
                .map_err(|_| V8ActorError::Unavailable)?;
            let metadata = response.recv().map_err(|_| V8ActorError::Unavailable)??;
            return Ok(V8PreparedDefinition {
                config,
                prepared_config: None,
                package_metadata: Some(metadata),
            });
        }
        if matches!(&config.workload, V8Workload::ConfigStandardSchema { .. }) {
            return self.client.prepare_config(config);
        }
        Ok(V8PreparedDefinition::plain(config))
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        Box::pin(async move {
            let instance = self.client.instantiate(definition).await?;
            Ok(V8ActorInstance {
                client: Arc::clone(&self.client),
                instance,
            })
        })
    }

    fn owns_runtime_domain(&self) -> bool {
        true
    }

    fn shutdown_domain(&self) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move { self.shutdown().await })
    }
}

/// One actor-side allocation owned by exactly one Cordis Fiber generation.
pub struct V8ActorInstance {
    client: Arc<ActorClient>,
    instance: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DomainAdmission {
    Open,
    Interrupt(u64),
    Shutdown,
}

struct ActiveGenerationTurn {
    turn: u64,
    instance: u64,
    context: ForeignContext,
    interrupt_ack: Option<oneshot::Sender<()>>,
    checkpoint: Option<V8ActorBarrier>,
}

struct DomainControlState {
    admission: DomainAdmission,
    retirement: Option<DomainRetirement>,
    generations: BTreeMap<u64, ForeignContext>,
    active: Option<ActiveGenerationTurn>,
    parked: Vec<ActiveGenerationTurn>,
    polling_package_events: bool,
    next_turn: u64,
    next_close_claim: u64,
    claim_changed: Arc<tokio::sync::Notify>,
    #[cfg(feature = "test-support")]
    finish_barrier: Option<V8ActorBarrier>,
    #[cfg(feature = "test-support")]
    panic_on_finish: bool,
    #[cfg(feature = "test-support")]
    retirement_barrier: Option<V8ActorBarrier>,
}

impl Default for DomainControlState {
    fn default() -> Self {
        Self {
            admission: DomainAdmission::Open,
            retirement: None,
            generations: BTreeMap::new(),
            active: None,
            parked: Vec::new(),
            polling_package_events: false,
            next_turn: 0,
            next_close_claim: 0,
            claim_changed: Arc::new(tokio::sync::Notify::new()),
            #[cfg(feature = "test-support")]
            finish_barrier: None,
            #[cfg(feature = "test-support")]
            panic_on_finish: false,
            #[cfg(feature = "test-support")]
            retirement_barrier: None,
        }
    }
}

impl DomainControlState {
    fn begin_turn(&mut self, instance: u64) -> Option<u64> {
        if self.admission != DomainAdmission::Open {
            return None;
        }
        self.start_turn(instance)
    }

    fn begin_cleanup_turn(&mut self, instance: u64, context: ForeignContext) -> Option<u64> {
        // Ordinary shutdown drains Core effects even after admission closes.
        // An interrupt poisons this isolate and bars subsequent guest work.
        if self
            .retirement
            .as_ref()
            .is_some_and(|retirement| retirement.interrupt_claimed)
        {
            return None;
        }
        self.start_context_turn(instance, context)
    }

    fn start_turn(&mut self, instance: u64) -> Option<u64> {
        let context = self.generations.get(&instance)?.clone();
        self.start_context_turn(instance, context)
    }

    fn start_context_turn(&mut self, instance: u64, context: ForeignContext) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        self.next_turn = self.next_turn.checked_add(1)?;
        let turn = self.next_turn;
        self.active = Some(ActiveGenerationTurn {
            turn,
            instance,
            context,
            interrupt_ack: None,
            checkpoint: None,
        });
        Some(turn)
    }

    fn finish_turn(&mut self, turn: u64) -> Option<oneshot::Sender<()>> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.turn == turn)
        {
            return self.active.take().and_then(|active| active.interrupt_ack);
        }
        None
    }

    fn park_turn(&mut self, turn: u64) -> bool {
        let Some(active) = self.active.take() else {
            return false;
        };
        if active.turn != turn {
            self.active = Some(active);
            return false;
        }
        self.parked.push(active);
        true
    }

    fn resume_turn(&mut self, turn: u64) -> bool {
        if self.active.is_some() {
            return false;
        }
        let Some(parked) = self.parked.pop() else {
            return false;
        };
        if parked.turn != turn {
            self.parked.push(parked);
            return false;
        }
        self.active = Some(parked);
        true
    }

    fn parked_owns_instance(&self, instance: u64) -> bool {
        self.parked.iter().any(|parked| parked.instance == instance)
    }

    fn attach_checkpoint(&mut self, turn: u64, checkpoint: V8ActorBarrier) {
        if let Some(active) = self.active.as_mut().filter(|active| active.turn == turn) {
            active.checkpoint = Some(checkpoint);
        }
    }
}

impl ForeignInstance for V8ActorInstance {
    type Error = V8ActorError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            context
                .validate()
                .map_err(|_| V8ActorError::StaleGeneration)?;
            let fiber = context
                .fiber_projection()
                .map_err(|_| V8ActorError::StaleGeneration)?;
            let generation = context.generation_handle();
            {
                let mut control = self.client.domain_control.lock();
                if control.admission != DomainAdmission::Open {
                    return Err(V8ActorError::Unavailable);
                }
                control.generations.insert(self.instance, context.clone());
            }
            let effects = context
                .effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
                .map_err(|_| V8ActorError::StaleGeneration)?;
            let count = {
                let mut handles = self.client.generation_handles.lock();
                handles.push((self.instance, generation.clone()));
                handles.len()
            };
            self.client.snapshot.lock().live_generation_handles = count;
            self.client.instance_routes.lock().push((
                self.instance,
                generation.clone(),
                fiber.fiber_id().clone(),
            ));
            // Failed apply still owns its rollback effects until generation close.
            self.client
                .activate(self.instance, context, generation, fiber, effects)
                .await
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(self.close_instance(false))
    }

    fn close_for_generation(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(self.close_instance(true))
    }
}

impl V8ActorInstance {
    async fn close_instance(self, generation_cleanup: bool) -> Result<(), V8ActorError> {
        let result = if generation_cleanup {
            self.client.close_instance(self.instance).await
        } else if let Some(receipt) = self.client.retirement_receipt() {
            wait_for_completion(receipt).await.map(|_| ())
        } else {
            let result = self.client.close_instance(self.instance).await;
            match self.client.retirement_receipt() {
                Some(receipt) => wait_for_completion(receipt).await.map(|_| ()),
                None => result,
            }
        };
        let count = {
            let mut handles = self.client.generation_handles.lock();
            handles.retain(|(instance, _)| *instance != self.instance);
            handles.len()
        };
        self.client.snapshot.lock().live_generation_handles = count;
        self.client
            .instance_routes
            .lock()
            .retain(|(instance, _, _)| *instance != self.instance);
        self.client
            .domain_control
            .lock()
            .generations
            .remove(&self.instance);
        result
    }
}

struct DomainRetirement {
    receipt: Completion<bool>,
    interrupt_claimed: bool,
}

struct InterruptRetirement {
    instance: u64,
    context: ForeignContext,
    acknowledged: oneshot::Receiver<()>,
}

type Completion<T> = tokio::sync::watch::Receiver<Option<Result<T, V8ActorError>>>;

struct ActorJoin {
    thread: Option<JoinHandle<()>>,
    receipt: Option<Completion<()>>,
}

impl ActorJoin {
    fn is_pending(&self) -> bool {
        self.thread.is_some()
            || self
                .receipt
                .as_ref()
                .is_some_and(|receipt| receipt.borrow().is_none())
    }
}

async fn wait_for_completion<T: Clone>(mut receipt: Completion<T>) -> Result<T, V8ActorError> {
    receipt
        .wait_for(Option::is_some)
        .await
        .map_err(|_| V8ActorError::Unavailable)?
        .clone()
        .ok_or(V8ActorError::Unavailable)?
}

struct ActorClient {
    commands: ActorCommandSender,
    domain: V8CompatibilityDomainId,
    portable_execution_domain: cordis_core::__internal::PortableExecutionDomain,
    #[cfg(all(test, feature = "test-support"))]
    portable_invocations: Arc<PortableInvocationRegistry>,
    next_instance: AtomicU64,
    next_prepared_config: AtomicU64,
    snapshot: Arc<Mutex<SnapshotState>>,
    join: Mutex<ActorJoin>,
    generation_handles: Mutex<Vec<(u64, ForeignGenerationHandle)>>,
    instance_routes: Mutex<Vec<(u64, ForeignGenerationHandle, cordis_core::FiberId)>>,
    domain_control: Arc<Mutex<DomainControlState>>,
    owner_lease_live: AtomicBool,
    next_instantiate_barrier: Mutex<Option<V8ActorBarrier>>,
    next_activation_barrier: Mutex<Option<V8ActorBarrier>>,
    next_effect_barrier: Arc<Mutex<Option<V8ActorBarrier>>>,
    #[cfg(feature = "test-support")]
    next_parked_callback_barrier: Arc<Mutex<Option<V8ActorBarrier>>>,
    #[cfg(feature = "test-support")]
    next_close_queued: Mutex<Option<V8ActorBarrier>>,
    #[cfg(feature = "test-support")]
    next_read_queued: Mutex<Option<V8ActorBarrier>>,
    isolate_handle: Mutex<Option<v8::IsolateHandle>>,
}

impl ActorClient {
    fn route_instance(&self, fiber: &cordis_core::FiberId) -> Result<u64, V8ActorError> {
        self.instance_routes
            .lock()
            .iter()
            .find_map(|(instance, generation, id)| {
                (id == fiber && generation.validate().is_ok()).then_some(*instance)
            })
            .ok_or(V8ActorError::StaleGeneration)
    }

    fn prepare_config(&self, config: V8GuestConfig) -> Result<V8PreparedDefinition, V8ActorError> {
        if !self.owner_lease_live.load(Ordering::Acquire) {
            return Err(V8ActorError::StaleDomainLease);
        }
        if self.domain_control.lock().admission != DomainAdmission::Open {
            return Err(V8ActorError::Unavailable);
        }
        let prepared = self
            .next_prepared_config
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .ok_or(V8ActorError::Unavailable)?;
        let (reply, response) = mpsc::sync_channel(1);
        self.commands
            .send(ActorCommand::PrepareConfig {
                prepared,
                config: config.clone(),
                reply,
            })
            .map_err(|_| V8ActorError::Unavailable)?;
        if let Err(error) = response.recv().map_err(|_| V8ActorError::Unavailable)? {
            let _ = self
                .commands
                .send(ActorCommand::ReleasePreparedConfig { prepared });
            return Err(error);
        }
        Ok(V8PreparedDefinition {
            config,
            package_metadata: None,
            prepared_config: Some(Arc::new(PreparedConfigLease {
                id: prepared,
                commands: self.commands.clone(),
            })),
        })
    }

    async fn instantiate(&self, definition: V8PreparedDefinition) -> Result<u64, V8ActorError> {
        if !self.owner_lease_live.load(Ordering::Acquire) {
            return Err(V8ActorError::StaleDomainLease);
        }
        if self.domain_control.lock().admission != DomainAdmission::Open {
            return Err(V8ActorError::Unavailable);
        }
        let instance = self
            .next_instance
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .ok_or(V8ActorError::Unavailable)?;
        let (reply, response) = oneshot::channel();
        let barrier = self.next_instantiate_barrier.lock().take();
        self.commands
            .send(ActorCommand::Instantiate {
                instance,
                definition,
                barrier,
                reply,
            })
            .map_err(|_| V8ActorError::Unavailable)?;
        response.await.map_err(|_| V8ActorError::Unavailable)??;
        Ok(instance)
    }

    async fn activate(
        &self,
        instance: u64,
        context: ForeignContext,
        generation: ForeignGenerationHandle,
        fiber: ForeignFiberProjection,
        effects: EffectGroup,
    ) -> Result<(), V8ActorError> {
        assert!(
            context.bind_portable_execution_domain(self.portable_execution_domain.clone()),
            "fresh V8 Context already has a portable execution domain"
        );
        let (reply, response) = oneshot::channel();
        let barrier = self.next_activation_barrier.lock().take();
        self.commands
            .send(ActorCommand::Activate {
                instance,
                context,
                generation,
                fiber,
                effects,
                commands: self.commands.clone(),
                next_effect_barrier: Arc::clone(&self.next_effect_barrier),
                barrier,
                reply,
            })
            .map_err(|_| V8ActorError::Unavailable)?;
        response.await.map_err(|_| V8ActorError::Unavailable)?
    }

    async fn close_instance(self: &Arc<Self>, instance: u64) -> Result<(), V8ActorError> {
        if self.snapshot.lock().terminal != V8ActorTerminal::Running {
            return self.finish_terminal().await;
        }
        let (reply, response) = oneshot::channel();
        self.commands
            .send(ActorCommand::Close { instance, reply })
            .map_err(|_| V8ActorError::Unavailable)?;
        #[cfg(feature = "test-support")]
        if let Some(acknowledgement) = self.next_close_queued.lock().take() {
            acknowledgement.acknowledge();
        }
        let result = response.await.map_err(|_| V8ActorError::Unavailable)?;
        if self.snapshot.lock().terminal != V8ActorTerminal::Running {
            self.finish_terminal().await?;
        }
        result
    }

    fn retirement_receipt(&self) -> Option<Completion<bool>> {
        self.domain_control
            .lock()
            .retirement
            .as_ref()
            .map(|retirement| retirement.receipt.clone())
    }

    async fn release_owner_lease(self: &Arc<Self>) -> Result<(), V8ActorError> {
        if let Some(receipt) = self.retirement_receipt() {
            return wait_for_completion(receipt).await.map(|_| ());
        }
        let result = self.release_actor_owner_lease().await;
        match self.retirement_receipt() {
            Some(receipt) => wait_for_completion(receipt).await.map(|_| ()),
            None => result,
        }
    }

    async fn release_actor_owner_lease(self: &Arc<Self>) -> Result<(), V8ActorError> {
        if !self.owner_lease_live.swap(false, Ordering::AcqRel) {
            return Err(V8ActorError::StaleDomainLease);
        }
        let (reply, response) = oneshot::channel();
        self.commands
            .send(ActorCommand::ReleaseOwnerLease { reply })
            .map_err(|_| V8ActorError::Unavailable)?;
        response.await.map_err(|_| V8ActorError::Unavailable)??;
        if self.snapshot.lock().terminal != V8ActorTerminal::Running {
            self.finish_terminal().await?;
        }
        Ok(())
    }

    async fn shutdown(self: &Arc<Self>) -> Result<(), V8ActorError> {
        let receipt = {
            let mut control = self.domain_control.lock();
            control.admission = DomainAdmission::Shutdown;
            control.claim_changed.notify_one();
            let _ = self.commands.send(ActorCommand::WakePackageRetirement);
            match &control.retirement {
                Some(retirement) => retirement.receipt.clone(),
                None => self.start_retirement(&mut control, None),
            }
        };
        wait_for_completion(receipt).await?;
        Ok(())
    }

    // Publish the receipt under the admission lock before another caller can
    // claim shutdown. The supervisor owns retirement even if callers cancel.
    fn start_retirement(
        self: &Arc<Self>,
        control: &mut DomainControlState,
        interrupt: Option<InterruptRetirement>,
    ) -> Completion<bool> {
        let contexts: Vec<_> = control
            .generations
            .iter()
            .filter(|(instance, _)| {
                interrupt
                    .as_ref()
                    .is_none_or(|target| target.instance != **instance)
            })
            .map(|(_, context)| context.clone())
            .collect();
        let (completed, receipt) = tokio::sync::watch::channel(None);
        control.retirement = Some(DomainRetirement {
            receipt: receipt.clone(),
            interrupt_claimed: interrupt.is_some(),
        });
        let client = Arc::clone(self);
        #[cfg(feature = "test-support")]
        let barrier = control.retirement_barrier.take();
        cordis_core::__internal::detach_executor_cleanup(async move {
            let dispose =
                futures::future::join_all(contexts.into_iter().map(dispose_for_retirement));
            let interrupt = async {
                if let Some(target) = interrupt {
                    let (acknowledged, disposed) =
                        tokio::join!(target.acknowledged, dispose_for_retirement(target.context));
                    acknowledged.is_ok() && disposed
                } else {
                    false
                }
            };
            let (_, interrupted) = tokio::join!(dispose, interrupt);
            {
                let mut control = client.domain_control.lock();
                control.admission = DomainAdmission::Shutdown;
                control.claim_changed.notify_one();
            }
            if client.snapshot.lock().terminal == V8ActorTerminal::Running {
                let (reply, response) = oneshot::channel();
                if client
                    .commands
                    .send(ActorCommand::Shutdown { reply })
                    .is_ok()
                {
                    // The actor can exit independently on owner release or panic.
                    // In either case the thread join provides the completion barrier.
                    let _ = response.await;
                }
            }
            let joined = client.finish_terminal().await;
            #[cfg(feature = "test-support")]
            if let Some(barrier) = barrier {
                barrier.mark_entered();
                barrier.wait_released().await;
            }
            let result = joined.map(|()| {
                let mut snapshot = client.snapshot.lock();
                if interrupted && snapshot.terminal == V8ActorTerminal::Closed {
                    snapshot.terminal = V8ActorTerminal::Interrupted;
                }
                interrupted && snapshot.terminal == V8ActorTerminal::Interrupted
            });
            let _ = completed.send(Some(result));
        });
        receipt
    }

    async fn finish_terminal(self: &Arc<Self>) -> Result<(), V8ActorError> {
        let receipt = {
            let mut state = self.join.lock();
            match &state.receipt {
                Some(receipt) => receipt.clone(),
                None => {
                    let (completed, receipt) = tokio::sync::watch::channel(None);
                    let join = state
                        .thread
                        .take()
                        .expect("actor thread has no join receipt");
                    state.receipt = Some(receipt.clone());
                    let client = Arc::clone(self);
                    tokio::task::spawn_blocking(move || {
                        let result = join.join().map_err(|_| V8ActorError::Join);
                        client.isolate_handle.lock().take();
                        client.owner_lease_live.store(false, Ordering::Release);
                        client.generation_handles.lock().clear();
                        client.instance_routes.lock().clear();
                        client.snapshot.lock().live_generation_handles = 0;
                        let _ = completed.send(Some(result));
                    });
                    receipt
                }
            }
        };
        wait_for_completion(receipt).await
    }
}

async fn dispose_for_retirement(context: ForeignContext) -> bool {
    if context.dispose_generation().await {
        return true;
    }
    if context.dispose_claimed() {
        context.wait_dispose().await;
        return true;
    }
    false
}

impl Drop for ActorClient {
    fn drop(&mut self) {
        if self.snapshot.lock().terminal == V8ActorTerminal::Running {
            let (reply, _response) = oneshot::channel();
            let _ = self.commands.send(ActorCommand::Shutdown { reply });
        }
        if let Some(join) = self.join.get_mut().thread.take() {
            let _ = join.join();
        }
        self.isolate_handle.get_mut().take();
        self.generation_handles.get_mut().clear();
        self.instance_routes.get_mut().clear();
        self.owner_lease_live.store(false, Ordering::Release);
        self.snapshot.lock().live_generation_handles = 0;
    }
}

pub(crate) enum ActorCommand {
    #[cfg(feature = "test-support")]
    ObserveRuntimeResources {
        reply: oneshot::Sender<Value>,
    },
    InterruptTurn,
    WakePackageRetirement,
    #[cfg(test)]
    CrashForTest {
        barrier: V8ActorBarrier,
    },
    #[cfg(feature = "test-support")]
    FiberProjectionUid {
        instance: u64,
        fiber: cordis_core::FiberId,
        reply: oneshot::Sender<Result<u32, V8ActorError>>,
    },
    CallServiceJson {
        instance: u64,
        fiber: cordis_core::FiberId,
        service: String,
        method: String,
        args: Vec<Value>,
        reply: oneshot::Sender<Result<Value, V8ActorError>>,
    },
    PreparePackage {
        package: V8PackageModulePlugin,
        reply: mpsc::SyncSender<Result<PackageMetadata, V8ActorError>>,
    },
    PrepareConfig {
        prepared: u64,
        config: V8GuestConfig,
        reply: mpsc::SyncSender<Result<(), V8ActorError>>,
    },
    ReleasePreparedConfig {
        prepared: u64,
    },
    Instantiate {
        instance: u64,
        definition: V8PreparedDefinition,
        barrier: Option<V8ActorBarrier>,
        reply: oneshot::Sender<Result<(), V8ActorError>>,
    },
    Activate {
        instance: u64,
        context: ForeignContext,
        generation: ForeignGenerationHandle,
        fiber: ForeignFiberProjection,
        effects: EffectGroup,
        commands: ActorCommandSender,
        next_effect_barrier: Arc<Mutex<Option<V8ActorBarrier>>>,
        barrier: Option<V8ActorBarrier>,
        reply: oneshot::Sender<Result<(), V8ActorError>>,
    },
    RunEffect {
        instance: u64,
        token: u32,
        dispatch_batch: Arc<EffectDispatchBatch>,
        barrier: Option<V8ActorBarrier>,
        reply: oneshot::Sender<Result<(), V8ActorError>>,
    },
    InvokePortable {
        invocation: u64,
        instance: u64,
        provider: u32,
        request: ValuePacket,
    },
    InvokePortableCapabilities {
        invocation: u64,
        instance: u64,
        provider: u32,
        call: PortableAdmittedCall,
        owners: Vec<u32>,
        borrows: Vec<u32>,
        senders: Vec<u32>,
        receivers: Vec<u32>,
    },
    InvokePortableEventQuery {
        instance: u64,
        callback: u32,
        args: ValuePacket,
        cancelled: oneshot::Receiver<()>,
        reply:
            oneshot::Sender<Result<Option<ValuePacket>, cordis_core::event::PortableQueryFailure>>,
    },
    InvokePortableEventAround {
        instance: u64,
        callback: u32,
        args: ValuePacket,
        next: PortableNext,
        cancelled: oneshot::Receiver<()>,
        reply: oneshot::Sender<Result<ValuePacket, PortableAroundFailure>>,
    },
    ResolvedPortableEventFailureReceipt {
        receipt: u32,
        reply: oneshot::Sender<Option<cordis_core::event::ListenerRegistrationId>>,
    },
    #[cfg(feature = "dsh-host")]
    ForegroundEffects {
        mount: Option<cordis_core::FiberId>,
        loader: Option<cordis_core::FiberId>,
        reply: oneshot::Sender<Vec<(u64, EffectGroup)>>,
    },
    PortableEventRegistrations {
        reply: oneshot::Sender<Vec<cordis_core::event::ListenerRegistrationId>>,
    },
    Close {
        instance: u64,
        reply: oneshot::Sender<Result<(), V8ActorError>>,
    },
    ReleaseOwnerLease {
        reply: oneshot::Sender<Result<(), V8ActorError>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<(), V8ActorError>>,
    },
}

enum ActorIsolate {
    Core(JsRuntime),
    Node(deno_runtime::worker::MainWorker),
}

impl Deref for ActorIsolate {
    type Target = JsRuntime;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Core(runtime) => runtime,
            Self::Node(worker) => &worker.js_runtime,
        }
    }
}

impl DerefMut for ActorIsolate {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Core(runtime) => runtime,
            Self::Node(worker) => &mut worker.js_runtime,
        }
    }
}

// The actor owns these channel handles and shared state for its full lifetime.
#[allow(clippy::too_many_arguments)]
fn actor_main(
    mut receiver: ActorCommandReceiver,
    ready: mpsc::SyncSender<Result<v8::IsolateHandle, V8ActorError>>,
    snapshot: Arc<Mutex<SnapshotState>>,
    domain_control: Arc<Mutex<DomainControlState>>,
    domain: V8CompatibilityDomainId,
    portable_invocations: Arc<PortableInvocationRegistry>,
    next_parked_callback_barrier: Arc<Mutex<Option<V8ActorBarrier>>>,
    host: (
        V8EnvironmentProfile,
        BTreeMap<String, ModuleSpecifier>,
        bool,
        Option<crate::dsh_pty::DshPtyAddon>,
    ),
) {
    let (environment, host_modules, drive_event_loop_while_idle, dsh_pty_addon) = host;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(V8ActorError::Startup(error.to_string())));
            return;
        }
    };
    // deno_core captures the current Tokio handle when it creates the isolate.
    // V8 may post delayed foreground work (for example its memory reducer)
    // long after construction, so creating the JsRuntime outside this guard
    // makes deno_core abort instead of silently dropping that work.
    let _runtime_guard = runtime.enter();
    let mut package_resolver = None;
    let mut isolate = match environment {
        V8EnvironmentProfile::Minimal => ActorIsolate::Core(compatibility_runtime()),
        V8EnvironmentProfile::WebT059 => {
            let (mut worker, resolver) = crate::compatibility_node_worker(host_modules);
            package_resolver = Some(resolver);
            if let Some(addon) = dsh_pty_addon {
                worker.js_runtime.op_state().borrow_mut().put(addon);
            }
            if let Err(error) =
                runtime.block_on(crate::install_node_environment(&mut worker.js_runtime))
            {
                let _ = ready.send(Err(V8ActorError::Startup(format!("{error:#}"))));
                return;
            }
            ActorIsolate::Node(worker)
        }
    };
    crate::install_node_package_resolver(&mut isolate, package_resolver.clone());
    let portable_event_actor_callback_active = Arc::new(AtomicBool::new(false));
    {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        domain.portable_invocations = Some(Arc::clone(&portable_invocations));
        domain.portable_event_actor_callback_active =
            Some(Arc::clone(&portable_event_actor_callback_active));
    }
    let isolate_handle = isolate.v8_isolate().thread_safe_handle();
    {
        let mut snapshot = snapshot.lock();
        snapshot.live_domains = 1;
        snapshot.live_domain_leases = 1;
        snapshot.owner_lease_live = true;
        push_event(&mut snapshot, V8ActorPhase::DomainStarted, None, None);
    }
    if ready.send(Ok(isolate_handle)).is_err() {
        snapshot.lock().live_domains = 0;
        return;
    }
    let mut instances = BTreeMap::new();
    let mut prepared_configs = BTreeMap::<u64, bool>::new();
    let mut owner_lease_live = true;
    let mut terminal_reply = None;
    let mut pending_commands = VecDeque::new();
    let mut next_generation_correlation = 0_u64;
    let mut package_activations = BTreeMap::<u64, PendingPackageActivation>::new();

    'actor: loop {
        let command = match pending_commands.pop_front() {
            Some(command) => command,
            None if package_resolver.is_some() && !instances.is_empty() => {
                // Keep command dispatch allocation-free on the actor loop.
                #[allow(clippy::large_enum_variant)]
                enum IdleWork {
                    Command(Option<ActorCommand>),
                    ChildEffect(crate::ChildExternalClaim),
                    PackageActivation(u64, Result<(), V8ActorError>),
                }
                match runtime.block_on(std::future::poll_fn(|cx| {
                    let (interrupted, shutting_down) = {
                        let control = domain_control.lock();
                        let interrupted = control
                            .retirement
                            .as_ref()
                            .is_some_and(|retirement| retirement.interrupt_claimed);
                        if interrupted
                            && let Some(instance) = control
                                .parked
                                .iter()
                                .find(|frame| frame.interrupt_ack.is_some())
                                .map(|frame| frame.instance)
                                .filter(|instance| package_activations.contains_key(instance))
                                .or_else(|| package_activations.keys().next().copied())
                        {
                            return Poll::Ready(Ok(IdleWork::PackageActivation(
                                instance,
                                Err(V8ActorError::Interrupted { phase: "activate" }),
                            )));
                        }
                        (interrupted, control.admission == DomainAdmission::Shutdown)
                    };
                    for (&instance, pending) in &mut package_activations {
                        if shutting_down
                            || pending.reply.poll_closed(cx).is_ready()
                            || pending.closing.as_mut().poll(cx).is_ready()
                        {
                            return Poll::Ready(Ok(IdleWork::PackageActivation(
                                instance,
                                Err(V8ActorError::StaleGeneration),
                            )));
                        }
                    }
                    if (drive_event_loop_while_idle || !package_activations.is_empty())
                        && !interrupted
                    {
                        {
                            let mut control = domain_control.lock();
                            if matches!(control.admission, DomainAdmission::Interrupt(_)) {
                                cx.waker().wake_by_ref();
                                return Poll::Pending;
                            }
                            control.polling_package_events = !package_activations.is_empty();
                        }
                        snapshot.lock().node_event_loop_wakes += 1;
                        let events = isolate.poll_event_loop(cx, Default::default());
                        let mut control = domain_control.lock();
                        control.polling_package_events = false;
                        if matches!(control.admission, DomainAdmission::Interrupt(_)) {
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        if let Poll::Ready(Err(error)) = events {
                            return Poll::Ready(Err(error.to_string()));
                        }
                    }
                    for (&instance, pending) in &mut package_activations {
                        if let Poll::Ready(result) = pending.evaluation.as_mut().poll(cx) {
                            return Poll::Ready(Ok(IdleWork::PackageActivation(
                                instance,
                                result.map(|_| ()).map_err(|error| V8ActorError::Guest {
                                    phase: "activate",
                                    diagnostic: error.to_string(),
                                }),
                            )));
                        }
                    }
                    if let Poll::Ready(command) = receiver.poll_recv(cx) {
                        return Poll::Ready(Ok(IdleWork::Command(command)));
                    }
                    let state = isolate.op_state();
                    let mut state = state.borrow_mut();
                    let domain = state.borrow_mut::<crate::DomainState>();
                    if let Some(channel) = &domain.child_external_effect_rx
                        && let Some(mut channel) = channel.try_lock()
                    {
                        if !domain.child_external_effect_pending.is_empty() {
                            return Poll::Ready(Ok(IdleWork::ChildEffect(
                                domain.child_external_effect_pending.remove(0),
                            )));
                        }
                        if let Poll::Ready(Some(claim)) = channel.poll_recv(cx) {
                            return Poll::Ready(Ok(IdleWork::ChildEffect(claim)));
                        }
                    }
                    Poll::Pending
                })) {
                    Ok(IdleWork::Command(Some(command))) => command,
                    Ok(IdleWork::Command(None)) => break,
                    Ok(IdleWork::PackageActivation(instance, settlement)) => {
                        let pending = package_activations.remove(&instance).unwrap();
                        finish_pending_package_activation(
                            &mut isolate,
                            &domain_control,
                            &snapshot,
                            instance,
                            &instances[&instance],
                            pending,
                            settlement,
                        );
                        continue;
                    }
                    Ok(IdleWork::ChildEffect(first)) => {
                        runtime.block_on(run_idle_child_effects(
                            &mut isolate,
                            &domain_control,
                            first,
                        ));
                        let (callbacks, _) = effect_resources(&mut isolate);
                        let children = effect_child_resources(&mut isolate);
                        let trace = take_recorded_trace(&mut isolate);
                        let mut state = snapshot.lock();
                        state.live_effect_callbacks = callbacks;
                        state.live_effect_tokens = callbacks;
                        state.live_effect_children = children;
                        if let Some(trace) = trace {
                            state.last_trace = Some(trace);
                        }
                        continue;
                    }
                    Err(error) => {
                        let mut snapshot = snapshot.lock();
                        snapshot.terminal_cleanup_error = Some(error.to_string());
                        snapshot.terminal = V8ActorTerminal::Crashed;
                        push_event(
                            &mut snapshot,
                            V8ActorPhase::DomainCrashed,
                            None,
                            Some(error.to_string()),
                        );
                        break;
                    }
                }
            }
            None => match runtime.block_on(receiver.recv()) {
                Some(command) => command,
                None => break,
            },
        };
        match command {
            ActorCommand::InterruptTurn | ActorCommand::WakePackageRetirement => {}
            #[cfg(test)]
            ActorCommand::CrashForTest { barrier } => {
                barrier.block_actor();
                panic!("deterministic actor crash probe")
            }
            #[cfg(feature = "test-support")]
            ActorCommand::FiberProjectionUid {
                instance,
                fiber,
                reply,
            } => {
                let result = if crate::matches_service_route(&mut isolate, instance, &fiber) {
                    Ok(crate::foreign_context_fiber_uid(
                        &mut isolate.op_state().borrow_mut(),
                        instance,
                    ))
                } else {
                    Err(V8ActorError::StaleGeneration)
                };
                let _ = reply.send(result);
            }
            ActorCommand::CallServiceJson {
                instance,
                fiber,
                service,
                method,
                args,
                reply,
            } => {
                if !crate::matches_service_route(&mut isolate, instance, &fiber) {
                    let _ = reply.send(Err(V8ActorError::StaleGeneration));
                    continue;
                }
                let Some(turn) = domain_control.lock().begin_turn(instance) else {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                };
                let result = runtime
                    .block_on(evaluate_service_json(
                        &mut isolate,
                        instance,
                        turn,
                        &service,
                        &method,
                        &args,
                    ))
                    .map_err(|error| V8ActorError::Guest {
                        phase: "service-call",
                        diagnostic: format!("{error:#}"),
                    });
                let interrupted = complete_actor_turn(&domain_control, &mut isolate, turn);
                let _ = reply.send(if interrupted {
                    Err(V8ActorError::Interrupted {
                        phase: "service-call",
                    })
                } else {
                    result
                });
            }
            ActorCommand::PreparePackage { package, reply } => {
                let result = if !owner_lease_live {
                    Err(V8ActorError::StaleDomainLease)
                } else if domain_control.lock().admission != DomainAdmission::Open {
                    Err(V8ActorError::Unavailable)
                } else {
                    runtime
                        .block_on(evaluate_package_component_metadata(
                            &mut isolate,
                            &package,
                            package_resolver.as_ref(),
                        ))
                        .map_err(|error| V8ActorError::Guest {
                            phase: "package-preparation",
                            diagnostic: format!("{error:#}"),
                        })
                };
                let _ = reply.send(result);
            }
            ActorCommand::PrepareConfig {
                prepared,
                config,
                reply,
            } => {
                if !owner_lease_live {
                    let _ = reply.send(Err(V8ActorError::StaleDomainLease));
                    continue;
                }
                if domain_control.lock().admission != DomainAdmission::Open {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                }
                {
                    let mut snapshot = snapshot.lock();
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::ConfigPreparationStarted,
                        None,
                        None,
                    );
                }
                let result = runtime
                    .block_on(evaluate_config_preparation(
                        &mut isolate,
                        prepared,
                        0,
                        &config,
                    ))
                    .map_err(|error| V8ActorError::Guest {
                        phase: "prepare",
                        diagnostic: format!("{error:#}"),
                    });
                snapshot.lock().host_facade_evaluations = host_facade_evaluations(&mut isolate);
                match &result {
                    Ok(()) => {
                        prepared_configs.insert(prepared, false);
                        let mut snapshot = snapshot.lock();
                        snapshot.live_prepared_configs = prepared_configs.len();
                        push_event(
                            &mut snapshot,
                            V8ActorPhase::ConfigPreparationCompleted,
                            None,
                            None,
                        );
                    }
                    Err(error) => {
                        let mut snapshot = snapshot.lock();
                        if let Some(trace) = take_recorded_trace(&mut isolate) {
                            snapshot.last_trace = Some(trace.clone());
                            snapshot.completed_traces.push(trace);
                        }
                        push_event(
                            &mut snapshot,
                            V8ActorPhase::TaskFailed,
                            None,
                            Some(error.to_string()),
                        );
                    }
                }
                let _ = reply.send(result);
            }
            ActorCommand::ReleasePreparedConfig { prepared } => {
                prepared_configs.remove(&prepared);
                remove_prepared_config(&mut isolate, prepared);
                snapshot.lock().live_prepared_configs = prepared_configs.len();
            }
            ActorCommand::Instantiate {
                instance,
                definition,
                barrier,
                reply,
            } => {
                if !owner_lease_live {
                    let _ = reply.send(Err(V8ActorError::StaleDomainLease));
                    continue;
                }
                if domain_control.lock().admission != DomainAdmission::Open {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                }
                if reply.is_closed() {
                    continue;
                }
                if let Some(prepared) = definition.prepared_config_id() {
                    let Some(used) = prepared_configs.get_mut(&prepared) else {
                        let _ = reply.send(Err(V8ActorError::Unavailable));
                        continue;
                    };
                    if *used {
                        let result = runtime
                            .block_on(evaluate_config_preparation(
                                &mut isolate,
                                prepared,
                                instance,
                                &definition.config,
                            ))
                            .map_err(|error| V8ActorError::Guest {
                                phase: "instantiate",
                                diagnostic: format!("{error:#}"),
                            });
                        if let Err(error) = result {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    } else {
                        *used = true;
                    }
                }
                instances.insert(instance, definition);
                {
                    let mut snapshot = snapshot.lock();
                    snapshot.live_instances = instances.len();
                    snapshot.live_domain_leases = instances.len() + usize::from(owner_lease_live);
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::InstanceAllocated,
                        Some(instance),
                        None,
                    );
                }
                if let Some(barrier) = &barrier {
                    barrier.block_actor();
                }
                if reply.send(Ok(())).is_err() {
                    instances.remove(&instance);
                    let mut snapshot = snapshot.lock();
                    snapshot.live_instances = instances.len();
                    snapshot.live_domain_leases = instances.len() + usize::from(owner_lease_live);
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::AllocationCancelled,
                        Some(instance),
                        None,
                    );
                }
                if let Some(barrier) = &barrier {
                    barrier.mark_cleaned();
                }
            }
            ActorCommand::Activate {
                instance,
                context,
                generation,
                fiber,
                effects,
                commands,
                next_effect_barrier,
                barrier,
                mut reply,
            } => {
                let Some(definition) = instances.get(&instance) else {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                };
                let turn = {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                };
                let Some(turn) = turn else {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                };
                if let Some(barrier) = &barrier {
                    barrier.block_actor();
                }
                {
                    let mut snapshot = snapshot.lock();
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::ActivationStarted,
                        Some(instance),
                        None,
                    );
                }
                if matches!(&definition.config.workload, V8Workload::ActorCrash) {
                    instances.clear();
                    let mut snapshot = snapshot.lock();
                    snapshot.live_instances = 0;
                    snapshot.live_domain_leases = 0;
                    snapshot.owner_lease_live = false;
                    snapshot.terminal = V8ActorTerminal::Crashed;
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::DomainCrashed,
                        Some(instance),
                        Some("injected actor-fatal boundary".into()),
                    );
                    drop(snapshot);
                    complete_actor_turn(&domain_control, &mut isolate, turn);
                    let _ = reply.send(Err(V8ActorError::Crashed { phase: "activate" }));
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                    break 'actor;
                }
                if matches!(
                    &definition.config.workload,
                    V8Workload::LoaderCatalogProvider { .. }
                        | V8Workload::CmdlineProvider(_)
                        | V8Workload::PackageModulePlugin(_)
                        | V8Workload::FunctionPlugin { .. }
                        | V8Workload::ComponentPlugin { .. }
                        | V8Workload::ContextProxyPlugin { .. }
                        | V8Workload::ConfigStandardSchema { .. }
                        | V8Workload::ChildRegistry { .. }
                        | V8Workload::ChildUpdateReplace
                        | V8Workload::ChildSelfDispose
                        | V8Workload::ChildLifecycleCleanup
                        | V8Workload::PromiseEffects(_)
                        | V8Workload::IteratorEffects(_)
                        | V8Workload::ErrorShapes
                        | V8Workload::ServiceReentry { .. }
                        | V8Workload::ServiceObjectIdentity { .. }
                        | V8Workload::ServiceValueShapes { .. }
                        | V8Workload::ServiceWithdrawalReplacement { .. }
                        | V8Workload::PortableServiceConsumer { .. }
                        | V8Workload::PortableServiceProvider { .. }
                        | V8Workload::PortableCapability
                        | V8Workload::PortableCapabilityRetained
                        | V8Workload::PortableCapabilityCallProvider
                        | V8Workload::PortableCapabilityMatrixProvider
                        | V8Workload::PortableCapabilityCallSource
                        | V8Workload::PortableCapabilityMatrixSource { .. }
                        | V8Workload::PortableCapabilityMatrixStreamController
                        | V8Workload::PortableCapabilityMatrixStreamBootstrap { .. }
                        | V8Workload::PortableCapabilityCallConsumer { .. }
                        | V8Workload::PortableEventQueryConsumer { .. }
                        | V8Workload::PortableEventWaterfallConsumer { .. }
                        | V8Workload::PortableEventListener { .. }
                        | V8Workload::MixinConfiguredInject { .. }
                ) {
                    install_foreign_context(&mut isolate, instance, context, fiber.clone());
                }
                next_generation_correlation = next_generation_correlation
                    .checked_add(1)
                    .expect("diagnostic generation correlation overflow");
                install_host_diagnostic_correlation(
                    &mut isolate,
                    HostDiagnosticCorrelation::new(
                        domain.clone(),
                        instance,
                        next_generation_correlation,
                        fiber.fiber_id().clone(),
                    ),
                );
                install_effect_generation(
                    &mut isolate,
                    instance,
                    generation,
                    effects,
                    commands,
                    next_effect_barrier,
                );
                let release_fixture_contexts = matches!(
                    &definition.config.workload,
                    V8Workload::EventModes
                        | V8Workload::Bail
                        | V8Workload::Waterfall
                        | V8Workload::WaterfallFailure
                        | V8Workload::ListenerRouting
                        | V8Workload::ListenerRoutingFailure
                        | V8Workload::NestedMutation
                        | V8Workload::NestedMutationFailure
                        | V8Workload::AroundNext
                        | V8Workload::AroundNextDoubleFailure
                        | V8Workload::AroundNextStaleFailure
                        | V8Workload::EventErrors
                        | V8Workload::EventErrorsFailure
                        | V8Workload::ErrorShapes
                );
                #[cfg(feature = "test-support")]
                let release_fixture_contexts = release_fixture_contexts
                    || matches!(
                        definition.config.workload,
                        V8Workload::ListenerRoutingSendFailure
                    );
                {
                    let state = isolate.op_state();
                    state
                        .borrow_mut()
                        .borrow_mut::<crate::DomainState>()
                        .active_instance = Some(instance);
                }
                let mut suspension = None;
                let result = if let V8Workload::PackageModulePlugin(package) =
                    &definition.config.workload
                    && package_resolver.is_some()
                {
                    match runtime.block_on(start_package_activation(
                        &mut isolate,
                        instance,
                        package,
                        package_resolver.as_ref(),
                    )) {
                        Ok(activation) => {
                            suspension = Some(activation);
                            None
                        }
                        Err(error) => Some(Err(V8ActorError::Guest {
                            phase: "activate",
                            diagnostic: format!("{error:#}"),
                        })),
                    }
                } else {
                    activate_instance(
                        &runtime,
                        &mut isolate,
                        instance,
                        definition,
                        &mut reply,
                        package_resolver.as_ref(),
                    )
                };
                remove_host_diagnostic_correlation(&mut isolate);
                let diagnostics = take_host_diagnostics(&mut isolate);
                snapshot.lock().host_diagnostics.extend(diagnostics);
                {
                    let state = isolate.op_state();
                    let mut state = state.borrow_mut();
                    let domain = state.borrow_mut::<crate::DomainState>();
                    domain.active_instance = None;
                    if release_fixture_contexts {
                        domain.release_instance_runtimes(instance);
                    }
                }
                snapshot.lock().host_facade_evaluations = host_facade_evaluations(&mut isolate);
                if let Some((evaluation, cancel)) = suspension {
                    let context = {
                        let mut control = domain_control.lock();
                        let context = control.active.as_ref().unwrap().context.clone();
                        assert!(control.park_turn(turn));
                        context
                    };
                    package_activations.insert(
                        instance,
                        PendingPackageActivation {
                            evaluation,
                            cancel,
                            closing: Box::pin(
                                async move { context.wait_generation_closing().await },
                            ),
                            turn,
                            barrier,
                            reply,
                        },
                    );
                    continue;
                }
                if complete_actor_turn(&domain_control, &mut isolate, turn) {
                    let mut snapshot = snapshot.lock();
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::DomainInterrupted,
                        Some(instance),
                        Some("hard V8 interrupt".into()),
                    );
                    drop(snapshot);
                    let _ = reply.send(Err(V8ActorError::Interrupted { phase: "activate" }));
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                    continue;
                }
                record_activation_result(&mut isolate, &snapshot, instance, result.as_ref());
                complete_actor_turn(&domain_control, &mut isolate, turn);
                if let Some(result) = result {
                    let _ = reply.send(result.map(|_| ()));
                }
                if let Some(barrier) = &barrier {
                    barrier.mark_cleaned();
                }
            }
            ActorCommand::InvokePortable {
                invocation,
                instance,
                provider,
                request,
            } => {
                if !instances.contains_key(&instance) {
                    portable_invocations.complete(
                        invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-provider-stale".into(),
                            message: "V8 provider instance is no longer active".into(),
                            receipt: None,
                        }),
                    );
                    continue;
                }
                let (checkpoint, guest_checkpoint) = instances
                    .get(&instance)
                    .and_then(|definition| match &definition.config.workload {
                        V8Workload::PortableServiceProvider { checkpoint, label } => {
                            Some((checkpoint.clone(), test_guest_provider_checkpoint(label)))
                        }
                        _ => None,
                    })
                    .unwrap_or((None, false));
                if !guest_checkpoint && let Some(checkpoint) = &checkpoint {
                    checkpoint.block_actor();
                }
                let turn = {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                };
                let Some(turn) = turn else {
                    portable_invocations.complete(
                        invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-domain-closing".into(),
                            message: "V8 compatibility domain is closing".into(),
                            receipt: None,
                        }),
                    );
                    continue;
                };
                let result = drive_parkable_portable_provider_callback(
                    &runtime,
                    &mut isolate,
                    &mut receiver,
                    &mut pending_commands,
                    &mut instances,
                    &snapshot,
                    owner_lease_live,
                    &mut Vec::new(),
                    &mut BTreeSet::new(),
                    &domain_control,
                    &portable_invocations,
                    &next_parked_callback_barrier,
                    turn,
                    invocation,
                    instance,
                    provider,
                    request,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap_or_else(|error| {
                    Err(PortableServiceFailure {
                        code: "portable/js-provider".into(),
                        message: format!("{error:#}"),
                        receipt: None,
                    })
                });
                if let Some(trace) = take_recorded_trace(&mut isolate) {
                    let mut snapshot = snapshot.lock();
                    snapshot.last_trace = Some(trace.clone());
                    snapshot.completed_traces.push(trace);
                }
                snapshot.lock().live_portable_event_waterfalls =
                    crate::portable_event_waterfalls(&mut isolate);
                complete_actor_turn(&domain_control, &mut isolate, turn);
                if !guest_checkpoint && let Some(checkpoint) = &checkpoint {
                    checkpoint.mark_cleaned();
                }
                portable_invocations.complete(invocation, result);
            }
            ActorCommand::InvokePortableCapabilities {
                invocation,
                instance,
                provider,
                call,
                owners,
                borrows,
                senders,
                receivers,
            } => {
                if !instances.contains_key(&instance) {
                    portable_invocations.complete(
                        invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-provider-stale".into(),
                            message: "V8 provider instance is no longer active".into(),
                            receipt: None,
                        }),
                    );
                    continue;
                }
                let turn = domain_control.lock().begin_turn(instance);
                let result = if let Some(turn) = turn {
                    match crate::install_portable_capability_call(
                        &mut isolate,
                        instance,
                        call,
                        owners,
                        borrows.clone(),
                        senders.clone(),
                        receivers.clone(),
                    ) {
                        Ok((request, owners)) => {
                            let result = drive_parkable_portable_provider_callback(
                                &runtime,
                                &mut isolate,
                                &mut receiver,
                                &mut pending_commands,
                                &mut instances,
                                &snapshot,
                                owner_lease_live,
                                &mut Vec::new(),
                                &mut BTreeSet::new(),
                                &domain_control,
                                &portable_invocations,
                                &next_parked_callback_barrier,
                                turn,
                                invocation,
                                instance,
                                provider,
                                request,
                                owners,
                                borrows,
                                senders,
                                receivers,
                            )
                            .unwrap_or_else(|error| {
                                Err(PortableServiceFailure {
                                    code: "portable/js-provider".into(),
                                    message: format!("{error:#}"),
                                    receipt: None,
                                })
                            });
                            complete_actor_turn(&domain_control, &mut isolate, turn);
                            result
                        }
                        Err(error) => {
                            complete_actor_turn(&domain_control, &mut isolate, turn);
                            Err(PortableServiceFailure {
                                code: "portable/js-adapter".into(),
                                message: format!("{error:#}"),
                                receipt: None,
                            })
                        }
                    }
                } else {
                    Err(PortableServiceFailure {
                        code: "portable/js-domain-closing".into(),
                        message: "V8 compatibility domain is closing".into(),
                        receipt: None,
                    })
                };
                portable_invocations.complete(invocation, result);
            }
            ActorCommand::InvokePortableEventQuery {
                instance,
                callback,
                args,
                cancelled,
                reply,
            } => {
                #[cfg(feature = "test-support")]
                if instances.get(&instance).is_some_and(|definition| {
                    matches!(
                        &definition.config.workload,
                        V8Workload::PortableEventListener {
                            mode: V8PortableEventListenerMode::ClosedQuery,
                            ..
                        }
                    )
                }) {
                    drop(reply);
                    continue;
                }
                let turn = if instances.contains_key(&instance) {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                } else {
                    None
                };
                let result = if let Some(turn) = turn {
                    let checkpoint = instances.get(&instance).and_then(|definition| {
                        match &definition.config.workload {
                            V8Workload::PortableEventListener { checkpoint, .. } => {
                                checkpoint.clone()
                            }
                            _ => None,
                        }
                    });
                    if let Some(checkpoint) = &checkpoint {
                        domain_control
                            .lock()
                            .attach_checkpoint(turn, checkpoint.clone());
                    }
                    portable_event_actor_callback_active.store(true, Ordering::Release);
                    let result = runtime
                        .block_on(evaluate_portable_event_callback(
                            &mut isolate,
                            callback,
                            args,
                            None,
                            cancelled,
                            checkpoint.as_ref(),
                        ))
                        .map_err(|error| {
                            cordis_core::event::PortableQueryFailure::RuntimePanic(format!(
                                "{error:#}"
                            ))
                        })
                        .and_then(|outcome| match outcome {
                            None => {
                                Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                                    "V8 Event listener invocation was cancelled".into(),
                                ))
                            }
                            Some(outcome) => match outcome {
                                crate::PortableEventCallbackOutcome::Miss => Ok(None),
                                crate::PortableEventCallbackOutcome::Ok(packet) => Ok(Some(packet)),
                                crate::PortableEventCallbackOutcome::Domain(error) => {
                                    Err(cordis_core::event::PortableQueryFailure::Domain(error))
                                }
                                crate::PortableEventCallbackOutcome::RuntimePanic(diagnostic) => {
                                    Err(cordis_core::event::PortableQueryFailure::RuntimePanic(
                                        diagnostic,
                                    ))
                                }
                                crate::PortableEventCallbackOutcome::Next(_) => {
                                    Err(cordis_core::event::PortableQueryFailure::Domain(
                                        PortableEventFailure {
                                            code: "portable/js-event-protocol".into(),
                                            message: "query listener returned an Around failure"
                                                .into(),
                                        },
                                    ))
                                }
                            },
                        });
                    complete_actor_turn(&domain_control, &mut isolate, turn);
                    result
                } else {
                    Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                        "V8 Event listener instance is no longer active".into(),
                    ))
                };
                portable_event_actor_callback_active.store(false, Ordering::Release);
                #[cfg(feature = "test-support")]
                if result.is_ok() {
                    snapshot.lock().successful_event_query_callbacks += 1;
                }
                let _ = reply.send(result);
            }
            ActorCommand::InvokePortableEventAround {
                instance,
                callback,
                args,
                next,
                cancelled,
                reply,
            } => {
                #[cfg(feature = "test-support")]
                if instances.get(&instance).is_some_and(|definition| {
                    matches!(
                        &definition.config.workload,
                        V8Workload::PortableEventListener {
                            mode: V8PortableEventListenerMode::ClosedAround,
                            ..
                        }
                    )
                }) {
                    drop(reply);
                    continue;
                }
                let turn = if instances.contains_key(&instance) {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                } else {
                    None
                };
                let result = if let Some(turn) = turn {
                    let checkpoint = instances.get(&instance).and_then(|definition| {
                        match &definition.config.workload {
                            V8Workload::PortableEventListener { checkpoint, .. } => {
                                checkpoint.clone()
                            }
                            _ => None,
                        }
                    });
                    if let Some(checkpoint) = &checkpoint {
                        domain_control
                            .lock()
                            .attach_checkpoint(turn, checkpoint.clone());
                    }
                    portable_event_actor_callback_active.store(true, Ordering::Release);
                    let result = runtime
                        .block_on(evaluate_portable_event_callback(
                            &mut isolate,
                            callback,
                            args,
                            Some(next),
                            cancelled,
                            checkpoint.as_ref(),
                        ))
                        .map_err(|error| PortableAroundFailure::RuntimePanic(format!("{error:#}")));
                    complete_actor_turn(&domain_control, &mut isolate, turn);
                    result.and_then(|outcome| match outcome {
                        None => Err(PortableAroundFailure::ExecutorLifecycle(
                            "V8 Event listener invocation was cancelled".into(),
                        )),
                        Some(outcome) => match outcome {
                            crate::PortableEventCallbackOutcome::Ok(packet) => Ok(packet),
                            crate::PortableEventCallbackOutcome::Domain(error) => {
                                Err(PortableAroundFailure::Domain(error))
                            }
                            crate::PortableEventCallbackOutcome::RuntimePanic(diagnostic) => {
                                Err(PortableAroundFailure::RuntimePanic(diagnostic))
                            }
                            crate::PortableEventCallbackOutcome::Next(error) => Err(error),
                            crate::PortableEventCallbackOutcome::Miss => {
                                Err(PortableAroundFailure::Domain(PortableEventFailure {
                                    code: "portable/js-event-protocol".into(),
                                    message: "Around listener returned no packet".into(),
                                }))
                            }
                        },
                    })
                } else {
                    Err(PortableAroundFailure::ExecutorLifecycle(
                        "V8 Event listener instance is no longer active".into(),
                    ))
                };
                portable_event_actor_callback_active.store(false, Ordering::Release);
                let _ = reply.send(result);
            }
            ActorCommand::ResolvedPortableEventFailureReceipt { receipt, reply } => {
                let identity = {
                    let state = isolate.op_state();
                    let state = state.borrow();
                    state
                        .borrow::<crate::DomainState>()
                        .last_consumed_event_failure_receipt
                        .as_ref()
                        .filter(|(candidate, _)| *candidate == receipt)
                        .map(|(_, identity)| identity.clone())
                };
                let _ = reply.send(identity);
            }
            #[cfg(feature = "dsh-host")]
            ActorCommand::ForegroundEffects {
                mount,
                loader,
                reply,
            } => {
                let state = isolate.op_state();
                let state = state.borrow();
                let domain = state.borrow::<crate::DomainState>();
                let mut groups = domain
                    .effect_generations
                    .iter()
                    .rev()
                    .map(|(&instance, generation)| {
                        let fiber = domain
                            .foreign_contexts
                            .get(&instance)
                            .map(|record| record.fiber.fiber_id());
                        let priority = if fiber.is_some() && fiber == loader.as_ref() {
                            2
                        } else if fiber.is_some() && fiber == mount.as_ref() {
                            1
                        } else {
                            0
                        };
                        (priority, instance, generation.group.clone())
                    })
                    .collect::<Vec<_>>();
                // The mount removes the root Include and its adopted rows.
                // Run their effects first and keep the Loader available to the mount.
                groups.sort_by_key(|(priority, _, _)| *priority);
                let _ = reply.send(
                    groups
                        .into_iter()
                        .map(|(_, instance, group)| (instance, group))
                        .collect(),
                );
            }
            ActorCommand::PortableEventRegistrations { reply } => {
                let registrations = {
                    let state = isolate.op_state();
                    let state = state.borrow();
                    state
                        .borrow::<crate::DomainState>()
                        .portable_event_callbacks
                        .values()
                        .filter_map(|callback| callback.registration.clone())
                        .collect()
                };
                let _ = reply.send(registrations);
            }
            ActorCommand::Close { instance, reply } => {
                if let Some(pending) = package_activations.remove(&instance) {
                    finish_pending_package_activation(
                        &mut isolate,
                        &domain_control,
                        &snapshot,
                        instance,
                        &instances[&instance],
                        pending,
                        Err(V8ActorError::StaleGeneration),
                    );
                }
                let result = close_actor_instance(
                    &runtime,
                    &mut isolate,
                    &mut instances,
                    &snapshot,
                    owner_lease_live,
                    instance,
                );
                if !owner_lease_live && instances.is_empty() {
                    terminal_reply = Some((reply, result));
                    break;
                }
                let _ = reply.send(result);
            }
            ActorCommand::RunEffect {
                instance,
                token,
                dispatch_batch,
                barrier,
                reply,
            } => {
                let expected = dispatch_batch.wait_all_dispatched();
                let mut batch = vec![(instance, token, barrier, reply)];
                while batch.len() < expected {
                    let deferred = pending_commands.iter().position(|command| {
                        matches!(command, ActorCommand::RunEffect { dispatch_batch: candidate, .. }
                            if Arc::ptr_eq(&dispatch_batch, candidate))
                    });
                    let command = if let Some(index) = deferred {
                        pending_commands.remove(index)
                    } else {
                        runtime.block_on(receiver.recv())
                    };
                    let Some(command) = command else {
                        break 'actor;
                    };
                    match command {
                        ActorCommand::RunEffect {
                            instance,
                            token,
                            dispatch_batch: candidate,
                            barrier,
                            reply,
                        } if Arc::ptr_eq(&dispatch_batch, &candidate) => {
                            batch.push((instance, token, barrier, reply));
                        }
                        command => pending_commands.push_back(command),
                    }
                }
                let turn = {
                    let mut control = domain_control.lock();
                    let context = control.generations.get(&instance).cloned();
                    context.and_then(|context| control.begin_cleanup_turn(instance, context))
                };
                let Some(turn) = turn else {
                    for (_, _, barrier, reply) in batch {
                        let _ = reply.send(Err(V8ActorError::Unavailable));
                        if let Some(barrier) = &barrier {
                            barrier.mark_cleaned();
                        }
                    }
                    continue;
                };
                for (_, _, barrier, _) in &batch {
                    if let Some(barrier) = barrier {
                        barrier.block_actor();
                    }
                }
                let tokens = batch
                    .iter()
                    .map(|(_, token, _, _)| *token)
                    .collect::<Vec<_>>();
                let fixture = match instances
                    .get(&instance)
                    .map(|definition| &definition.config.workload)
                {
                    Some(V8Workload::IteratorEffects(_)) => "iterator-effects.mjs",
                    _ => "promise-effects.mjs",
                };
                let outcomes = runtime
                    .block_on(evaluate_effect_cleanup(
                        &mut isolate,
                        instance,
                        &tokens,
                        fixture,
                    ))
                    .and_then(|()| {
                        take_effect_outcomes(&mut isolate)
                            .context("Promise Effect cleanup did not publish outcomes")
                    });
                let interrupted = complete_actor_turn(&domain_control, &mut isolate, turn);
                if let Some(trace) = take_recorded_trace(&mut isolate) {
                    snapshot.lock().last_trace = Some(trace);
                }
                // This ledger includes JS child generations as well as actor instances.
                let (callbacks, _) = effect_resources(&mut isolate);
                {
                    let mut state = snapshot.lock();
                    state.live_effect_callbacks = callbacks;
                    state.live_effect_children = effect_child_resources(&mut isolate);
                    state.live_effect_tokens = callbacks;
                }
                for (index, (_, _, barrier, reply)) in batch.into_iter().enumerate() {
                    let result = if interrupted {
                        Err(V8ActorError::Interrupted { phase: "cleanup" })
                    } else {
                        match &outcomes {
                            Ok(outcomes) if outcomes.len() == tokens.len() => {
                                let outcome = &outcomes[index];
                                if outcome.failed {
                                    Err(V8ActorError::Guest {
                                        phase: "cleanup",
                                        diagnostic: outcome.diagnostic.clone(),
                                    })
                                } else {
                                    Ok(())
                                }
                            }
                            Ok(outcomes) => Err(V8ActorError::Guest {
                                phase: "cleanup",
                                diagnostic: format!(
                                    "cleanup returned {} outcomes for {} callbacks",
                                    outcomes.len(),
                                    tokens.len()
                                ),
                            }),
                            Err(error) => Err(V8ActorError::Guest {
                                phase: "cleanup",
                                diagnostic: format!("{error:#}"),
                            }),
                        }
                    };
                    if let Err(V8ActorError::Guest { diagnostic, .. }) = &result
                        && matches!(
                            instances
                                .get(&instance)
                                .map(|definition| &definition.config.workload),
                            Some(V8Workload::PackageModulePlugin(_))
                        )
                    {
                        isolate
                            .op_state()
                            .borrow_mut()
                            .borrow_mut::<crate::DomainState>()
                            .package_cleanup_errors
                            .entry(instance)
                            .or_insert_with(|| diagnostic.clone());
                    }
                    let _ = reply.send(result);
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                }
            }
            #[cfg(feature = "test-support")]
            ActorCommand::ObserveRuntimeResources { reply } => {
                let _ = reply.send(crate::observe_verifier_resources(&mut isolate));
            }
            ActorCommand::ReleaseOwnerLease { reply } => {
                if !owner_lease_live {
                    let _ = reply.send(Err(V8ActorError::StaleDomainLease));
                    continue;
                }
                owner_lease_live = false;
                let mut snapshot = snapshot.lock();
                snapshot.owner_lease_live = false;
                snapshot.live_domain_leases = instances.len();
                push_event(&mut snapshot, V8ActorPhase::DomainOwnerReleased, None, None);
                drop(snapshot);
                if instances.is_empty() {
                    terminal_reply = Some((reply, Ok(())));
                    break;
                }
                let _ = reply.send(Ok(()));
            }
            ActorCommand::Shutdown { reply } => {
                instances.clear();
                let mut snapshot = snapshot.lock();
                snapshot.live_instances = 0;
                snapshot.live_domain_leases = 0;
                snapshot.owner_lease_live = false;
                drop(snapshot);
                terminal_reply = Some((reply, Ok(())));
                break;
            }
        }
    }

    for (_, pending) in package_activations {
        let _ = pending.reply.send(Err(V8ActorError::Unavailable));
        if let Some(barrier) = pending.barrier {
            barrier.mark_cleaned();
        }
    }
    drop(pending_commands);
    drop(receiver);
    portable_invocations.fail_all(
        "portable/js-provider-unavailable",
        "V8 provider actor retired before invocation",
    );
    if let Some(retire) = crate::retire_terminal_domain_projections(&mut isolate)
        && let Err(error) = runtime.block_on(isolate.call(&retire))
    {
        snapshot.lock().terminal_cleanup_error =
            Some(format!("retire terminal JS projections: {error:#}"));
    }
    if let Err(error) = runtime.block_on(crate::retire_node_environment(&mut isolate)) {
        let mut snapshot = snapshot.lock();
        let diagnostic = format!("retire Node environment: {error:#}");
        if let Some(previous) = &mut snapshot.terminal_cleanup_error {
            previous.push_str(&format!("; {diagnostic}"));
        } else {
            snapshot.terminal_cleanup_error = Some(diagnostic);
        }
    }
    snapshot.lock().terminal_domain_ledger = crate::observe_domain_ledger(&mut isolate);
    drop(isolate);
    {
        let mut snapshot = snapshot.lock();
        snapshot.live_domains = 0;
        snapshot.live_instances = 0;
        snapshot.live_domain_leases = 0;
        snapshot.owner_lease_live = false;
        snapshot.live_context_handles = 0;
        snapshot.live_explicit_runtimes = 0;
        snapshot.live_function_effects = 0;
        snapshot.live_foreign_contexts = 0;
        snapshot.live_service_values = 0;
        snapshot.live_portable_providers = 0;
        snapshot.live_portable_invocations = 0;
        snapshot.live_mixin_registrations = 0;
        snapshot.live_child_fibers = 0;
        snapshot.retained_child_records = 0;
        snapshot.retained_registry_identities = 0;
        snapshot.js_registry_runtime_projections = 0;
        snapshot.js_child_fiber_projections = 0;
        snapshot.live_effect_callbacks = 0;
        snapshot.live_effect_children = 0;
        snapshot.live_effect_tokens = 0;
        snapshot.live_dispatch_sessions = 0;
        snapshot.live_event_callbacks = 0;
        snapshot.live_event_registrations = 0;
        snapshot.live_next_tokens = 0;
        snapshot.live_portable_event_waterfalls = 0;
        snapshot.live_prepared_configs = 0;
        snapshot.live_capability_owned = 0;
        snapshot.live_capability_refs = 0;
        snapshot.live_capability_senders = 0;
        snapshot.live_capability_receivers = 0;
        if snapshot.terminal == V8ActorTerminal::Running {
            snapshot.terminal = V8ActorTerminal::Closed;
            push_event(&mut snapshot, V8ActorPhase::DomainClosed, None, None);
        }
    }
    if let Some((reply, result)) = terminal_reply {
        let _ = reply.send(result);
    }
}

fn finish_pending_package_activation(
    isolate: &mut JsRuntime,
    domain_control: &Mutex<DomainControlState>,
    snapshot: &Mutex<SnapshotState>,
    instance: u64,
    definition: &V8PreparedDefinition,
    pending: PendingPackageActivation,
    settlement: Result<(), V8ActorError>,
) {
    {
        let mut control = domain_control.lock();
        // Packages can settle in any order. Portable call frames continue to
        // use the stack discipline of resume_turn.
        let index = control
            .parked
            .iter()
            .position(|frame| frame.turn == pending.turn)
            .expect("pending package owns its parked turn");
        assert!(control.active.is_none());
        control.active = Some(control.parked.remove(index));
    }
    let interrupted = complete_actor_turn(domain_control, isolate, pending.turn);
    let settlement = if interrupted {
        push_event(
            &mut snapshot.lock(),
            V8ActorPhase::DomainInterrupted,
            Some(instance),
            Some("hard V8 interrupt".into()),
        );
        Err(V8ActorError::Interrupted { phase: "activate" })
    } else {
        settlement
    };
    if settlement.is_err() {
        // This export is synchronous. Dropping the evaluation alone would
        // still let a later promise settlement publish an occurrence or trace.
        drop(isolate.call(&pending.cancel));
    }
    let V8Workload::PackageModulePlugin(package) = &definition.config.workload else {
        unreachable!("only package activation can be pending");
    };
    let aborted = settlement.as_ref().err();
    let result = finish_package_activation(
        isolate,
        instance,
        package,
        settlement
            .as_ref()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("{error}")),
    )
    .map_err(|error| V8ActorError::Guest {
        phase: "activate",
        diagnostic: format!("{error:#}"),
    });
    record_activation_result(isolate, snapshot, instance, Some(&result));
    let _ = pending.reply.send(match aborted {
        Some(V8ActorError::StaleGeneration) => Err(V8ActorError::StaleGeneration),
        Some(V8ActorError::Interrupted { .. }) => {
            Err(V8ActorError::Interrupted { phase: "activate" })
        }
        _ => result.map(|_| ()),
    });
    if let Some(barrier) = pending.barrier {
        barrier.mark_cleaned();
    }
}

fn record_activation_result(
    isolate: &mut JsRuntime,
    snapshot: &Mutex<SnapshotState>,
    instance: u64,
    result: Option<&Result<crate::FixtureEvaluation, V8ActorError>>,
) {
    if let Some(Ok(evaluation)) = result {
        let counters = isolate
            .op_state()
            .borrow()
            .borrow::<crate::DomainState>()
            .counters();
        let mut snapshot = snapshot.lock();
        snapshot.last_trace = Some(evaluation.trace.clone());
        snapshot.completed_traces.push(evaluation.trace.clone());
        snapshot.live_context_handles = counters.live_context_handles;
        snapshot.live_explicit_runtimes = counters.live_runtimes;
        snapshot.created_explicit_runtimes = counters.created_runtimes;
        snapshot.live_dispatch_sessions = evaluation.live_dispatch_sessions;
        snapshot.live_event_callbacks = evaluation.live_event_callbacks;
        snapshot.live_event_registrations = evaluation.live_event_registrations;
        snapshot.live_next_tokens = evaluation.live_next_tokens;
        snapshot.live_portable_event_waterfalls = crate::portable_event_waterfalls(isolate);
        push_event(
            &mut snapshot,
            V8ActorPhase::TaskCompleted,
            Some(instance),
            None,
        );
    } else if let Some(Err(error)) = result {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        let counters = domain.counters();
        let live_dispatch_sessions = domain.dispatch_sessions.len();
        let live_event_callbacks = domain.event_callbacks.len();
        let live_next_tokens = domain.consumed_next_tokens.len();
        let live_portable_event_waterfalls = domain.portable_event_waterfalls.len();
        drop(state);
        let mut snapshot = snapshot.lock();
        if let Some(trace) = take_recorded_trace(isolate) {
            snapshot.last_trace = Some(trace.clone());
            snapshot.completed_traces.push(trace);
        }
        snapshot.live_context_handles = counters.live_context_handles;
        snapshot.live_dispatch_sessions = live_dispatch_sessions;
        snapshot.live_event_callbacks = live_event_callbacks;
        snapshot.live_event_registrations = live_event_callbacks;
        snapshot.live_next_tokens = live_next_tokens;
        snapshot.live_portable_event_waterfalls = live_portable_event_waterfalls;
        push_event(
            &mut snapshot,
            V8ActorPhase::TaskFailed,
            Some(instance),
            Some(error.to_string()),
        );
    }
    let (effects, contexts, service_values, mixins, portable_providers, portable_events) =
        function_plugin_resources(isolate);
    let capability = crate::portable_capability_actor_resources(isolate);
    let (effect_callbacks, _) = effect_resources(isolate);
    let (
        children,
        created_children,
        closed_children,
        child_records,
        registry_identities,
        js_registry_runtimes,
        js_child_fibers,
    ) = child_fiber_resources(isolate);
    {
        let mut snapshot = snapshot.lock();
        snapshot.live_function_effects = effects;
        snapshot.live_foreign_contexts = contexts;
        snapshot.live_service_values = service_values;
        snapshot.live_portable_providers = portable_providers;
        update_capability_snapshot(&mut snapshot, capability);
        snapshot.live_event_callbacks = snapshot.live_event_callbacks.max(portable_events);
        snapshot.live_event_registrations = snapshot.live_event_registrations.max(portable_events);
        snapshot.live_mixin_registrations = mixins;
        snapshot.live_effect_callbacks = effect_callbacks;
        snapshot.live_effect_children = effect_child_resources(isolate);
        snapshot.live_effect_tokens = effect_callbacks;
        snapshot.live_child_fibers = children;
        snapshot.created_child_fibers = created_children;
        snapshot.closed_child_instances = closed_children;
        snapshot.retained_child_records = child_records;
        snapshot.retained_registry_identities = registry_identities;
        snapshot.js_registry_runtime_projections = js_registry_runtimes;
        snapshot.js_child_fiber_projections = js_child_fibers;
    }
}

fn complete_actor_turn(
    domain_control: &Mutex<DomainControlState>,
    isolate: &mut JsRuntime,
    turn: u64,
) -> bool {
    // A descendant may already have removed a cancelled parked turn.
    if !domain_control
        .lock()
        .active
        .as_ref()
        .is_some_and(|active| active.turn == turn)
    {
        return false;
    }
    #[cfg(feature = "test-support")]
    {
        let mut control = domain_control.lock();
        if std::mem::take(&mut control.panic_on_finish) {
            drop(control);
            panic!("injected actor panic before turn acknowledgement");
        }
    }
    #[cfg(feature = "test-support")]
    let barrier = {
        let mut control = domain_control.lock();
        control.finish_barrier.take()
    };
    #[cfg(feature = "test-support")]
    if let Some(barrier) = barrier {
        barrier.block_actor();
        barrier.mark_cleaned();
    }
    let acknowledgement = domain_control.lock().finish_turn(turn);
    let Some(acknowledgement) = acknowledgement else {
        return false;
    };
    isolate.v8_isolate().cancel_terminate_execution();
    let _ = acknowledgement.send(());
    true
}

fn push_event(
    snapshot: &mut SnapshotState,
    phase: V8ActorPhase,
    instance: Option<u64>,
    diagnostic: Option<String>,
) {
    snapshot.events.push(V8ActorEvent {
        phase,
        instance,
        diagnostic,
    });
}

fn update_capability_snapshot(
    snapshot: &mut SnapshotState,
    observation: crate::PortableCapabilityObservation,
) {
    snapshot.live_capability_owned = observation.owned;
    snapshot.live_capability_refs = observation.references;
    snapshot.live_capability_senders = observation.senders;
    snapshot.live_capability_receivers = observation.receivers;
}

fn activate_instance(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    instance: u64,
    definition: &V8PreparedDefinition,
    reply: &mut oneshot::Sender<Result<(), V8ActorError>>,
    package_resolver: Option<&crate::node_host::PackageResolver>,
) -> Option<Result<crate::FixtureEvaluation, V8ActorError>> {
    let result = match &definition.config.workload {
        V8Workload::SelectedFixture => runtime
            .block_on(evaluate_selected_fixture(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::EventModes => runtime
            .block_on(evaluate_event_modes(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::Bail => runtime
            .block_on(evaluate_bail(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::Waterfall => runtime
            .block_on(evaluate_waterfall(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::WaterfallFailure => runtime
            .block_on(evaluate_waterfall_failure(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ListenerRouting => runtime
            .block_on(evaluate_listener_routing(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ListenerRoutingFailure => runtime
            .block_on(evaluate_listener_routing_failure(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        #[cfg(feature = "test-support")]
        V8Workload::ListenerRoutingSendFailure => runtime
            .block_on(evaluate_listener_routing_send_failure(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::NestedMutation => runtime
            .block_on(evaluate_nested_mutation(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::NestedMutationFailure => runtime
            .block_on(evaluate_nested_mutation_failure(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::AroundNext => runtime
            .block_on(evaluate_around_next(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::AroundNextDoubleFailure => runtime
            .block_on(evaluate_around_next_failure(
                isolate,
                instance,
                "double",
                "runDoubleFailure",
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::AroundNextStaleFailure => runtime
            .block_on(evaluate_around_next_failure(
                isolate,
                instance,
                "stale",
                "runStaleFailure",
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::EventErrors => runtime
            .block_on(evaluate_event_errors(isolate, instance, "run"))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::EventErrorsFailure => runtime
            .block_on(evaluate_event_errors(isolate, instance, "runFailure"))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::GuestThrow => runtime
            .block_on(evaluate_guest_throw(isolate, instance))
            .map(|()| empty_evaluation())
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::InfiniteLoop {
            checkpoint,
            sync_listener,
        } => runtime
            .block_on(evaluate_infinite_loop(
                isolate,
                instance,
                checkpoint.as_ref(),
                *sync_listener,
            ))
            .map(|()| empty_evaluation())
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ActorCrash => unreachable!("actor crash retires before guest evaluation"),
        V8Workload::ModuleIdentity { fail } => runtime
            .block_on(evaluate_module_identity_fixture(isolate, instance, *fail))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::TlaDynamic { deny } => runtime
            .block_on(evaluate_tla_dynamic_fixture(isolate, instance, *deny))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PrivateCordisImport => runtime
            .block_on(evaluate_private_cordis_import_fixture(isolate, instance))
            .map(|()| empty_evaluation())
            .map_err(|error| V8ActorError::Guest {
                phase: "module-resolution",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::SharedModuleIdentity { label, fail } => runtime
            .block_on(evaluate_domain_activation(isolate, instance, label, *fail))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::VirtualCordis { fail } => runtime
            .block_on(evaluate_virtual_cordis(isolate, instance, *fail))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::LoaderCatalogProvider { entries, environment, managed, builtins, package_service } => runtime
            .block_on(evaluate_loader_catalog_provider(isolate, instance, entries, environment, managed.clone(), builtins, package_service.as_ref()))
            .map_err(|error| V8ActorError::Guest { phase: "activate", diagnostic: format!("{error:#}") }),
        V8Workload::CmdlineProvider(args) => runtime
            .block_on(evaluate_cmdline_provider(isolate, instance, args))
            .map_err(|error| V8ActorError::Guest { phase: "activate", diagnostic: format!("{error:#}") }),
        V8Workload::PackageModulePlugin(package) => runtime
            .block_on(evaluate_package_module_plugin(isolate, instance, package, package_resolver))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::FunctionPlugin { fail } => runtime
            .block_on(evaluate_function_plugin(isolate, instance, *fail))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ComponentPlugin { shape, fail } => runtime
            .block_on(evaluate_component_plugin(
                isolate, instance, *shape, *fail, false,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ContextProxyPlugin { shape, fail } => runtime
            .block_on(evaluate_component_plugin(
                isolate, instance, *shape, *fail, true,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ContextConstruction { fail } => runtime
            .block_on(evaluate_context_construction(isolate, instance, *fail))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ChildRegistry { fail } => runtime
            .block_on(evaluate_child_registry(isolate, instance, *fail))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ChildUpdateReplace => runtime
            .block_on(evaluate_child_update_replace(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ChildSelfDispose => runtime
            .block_on(evaluate_child_self_dispose(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ChildLifecycleCleanup => runtime
            .block_on(evaluate_child_lifecycle_cleanup(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PromiseEffects(mode) => runtime
            .block_on(evaluate_promise_effect_activation(isolate, instance, *mode))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        #[cfg(feature = "test-support")]
        V8Workload::T109InfiniteDisposer { checkpoint } => runtime
            .block_on(evaluate_t109_disposer_activation(
                isolate, instance, checkpoint,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::IteratorEffects(mode) => runtime
            .block_on(evaluate_iterator_effect_activation(
                isolate, instance, *mode,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ConfigStandardSchema { shape, .. } => runtime
            .block_on(evaluate_config_standard_schema(
                isolate,
                instance,
                *shape,
                definition
                    .prepared_config_id()
                    .expect("config workload retains one prepared value"),
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ErrorShapes => runtime
            .block_on(evaluate_error_shapes(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::SourceMapDiagnostics => runtime
            .block_on(evaluate_source_map_diagnostics(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ServiceReentry {
            consumer,
            portable_facade,
        } => runtime
            .block_on(evaluate_service_fixture(
                isolate,
                instance,
                *consumer,
                false,
                "service-reentry",
                "Service reentry",
                *portable_facade,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ServiceObjectIdentity { consumer, fail } => runtime
            .block_on(evaluate_service_object_identity(
                isolate, instance, *consumer, *fail,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ServiceValueShapes { consumer, fail } => runtime
            .block_on(evaluate_service_value_shapes(
                isolate, instance, *consumer, *fail,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::ServiceWithdrawalReplacement { consumer, fail } => runtime
            .block_on(evaluate_service_fixture(
                isolate,
                instance,
                *consumer,
                *fail,
                "service-withdrawal-replacement",
                "Service withdrawal/replacement",
                false,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableServiceConsumer {
            checkpoint,
            request_text,
            mismatch,
        } => return runtime.block_on(async {
            let state = isolate.op_state();
            let (cancel, cancelled) = tokio::sync::watch::channel(false);
            state
                .borrow_mut()
                .borrow_mut::<crate::DomainState>()
                .portable_activation_cancellation = Some((instance, cancelled));
            let initial = tokio::select! {
                biased;
                _ = reply.closed() => None,
                result = evaluate_portable_service_consumer(
                    isolate, instance, request_text, *mismatch,
                ) => Some(result),
            };
            let result = if let (Some(Ok(_)), Some(checkpoint)) = (&initial, checkpoint) {
                checkpoint.mark_entered();
                let released = tokio::select! {
                    biased;
                    _ = reply.closed() => false,
                    _ = checkpoint.wait_released() => true,
                };
                if released {
                    // Poll the reply again after observing release. The caller
                    // can close it between the two polls in the wait above.
                    tokio::select! {
                        biased;
                        _ = reply.closed() => None,
                        result = evaluate_retained_portable_service(isolate, instance) => Some(result),
                    }
                } else {
                    None
                }
            } else {
                initial
            };
            if result.is_none() {
                cancel.send_replace(true);
                // The evaluation future is gone. Drain the host op so it drops
                // its wait while the adapter leaves the guest await suspended.
                let _ = isolate.run_event_loop(Default::default()).await;
                let trace = take_recorded_trace(isolate);
                #[cfg(feature = "test-support")]
                if let Some(checkpoint) = checkpoint {
                    checkpoint.inner.state.lock().cancelled_guest_trace = trace;
                }
                #[cfg(not(feature = "test-support"))]
                drop(trace);
            }
            if let Some(checkpoint) = checkpoint {
                checkpoint.mark_cleaned();
            }
            state
                .borrow_mut()
                .borrow_mut::<crate::DomainState>()
                .portable_activation_cancellation = None;
            result.map(|result| result.map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }))
        }),
        V8Workload::PortableServiceProvider { label, checkpoint } => {
            if test_guest_provider_checkpoint(label)
                && let Some(checkpoint) = checkpoint
            {
                let state = isolate.op_state();
                state
                    .borrow_mut()
                    .borrow_mut::<crate::DomainState>()
                    .portable_event_checkpoints
                    .insert(instance, checkpoint.clone());
            }
            runtime
                .block_on(evaluate_portable_service_provider(isolate, instance, label))
                .map_err(|error| V8ActorError::Guest {
                    phase: "activate",
                    diagnostic: format!("{error:#}"),
                })
        }
        V8Workload::PortableCapability => runtime
            .block_on(evaluate_portable_capability(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityRetained => runtime
            .block_on(evaluate_portable_capability_retained(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityCallProvider => runtime
            .block_on(evaluate_portable_capability_call_provider(
                isolate, instance,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityMatrixProvider => runtime
            .block_on(evaluate_portable_capability_matrix_provider(
                isolate, instance,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityCallSource => runtime
            .block_on(evaluate_portable_capability_call_source(isolate, instance))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityMatrixSource { source_identity } => runtime
            .block_on(evaluate_portable_capability_matrix_source(
                isolate,
                instance,
                source_identity,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityMatrixStreamController => runtime
            .block_on(evaluate_portable_capability_matrix_stream_controller(
                isolate, instance,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityMatrixStreamBootstrap { source_identity } => runtime
            .block_on(evaluate_portable_capability_matrix_stream_bootstrap(
                isolate,
                instance,
                source_identity,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableCapabilityCallConsumer { request } => runtime
            .block_on(evaluate_portable_capability_call_consumer(
                isolate, instance, request,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableEventQueryConsumer { mode } => runtime
            .block_on(evaluate_portable_event_query_consumer(
                isolate, instance, *mode,
            ))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
        V8Workload::PortableEventWaterfallConsumer { mode, checkpoint } => {
            if let Some(checkpoint) = checkpoint {
                isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::DomainState>()
                    .portable_event_checkpoints
                    .insert(instance, checkpoint.clone());
            }
            runtime
                .block_on(evaluate_portable_event_waterfall_consumer(
                    isolate, instance, *mode,
                ))
                .map_err(|error| V8ActorError::Guest {
                    phase: "activate",
                    diagnostic: format!("{error:#}"),
                })
        }
        V8Workload::PortableEventListener { mode, checkpoint } => {
            if let Some(checkpoint) = checkpoint {
                isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::DomainState>()
                    .portable_event_checkpoints
                    .insert(instance, checkpoint.clone());
            }
            runtime
                .block_on(evaluate_portable_event_listener(isolate, instance, *mode))
                .map_err(|error| V8ActorError::Guest {
                    phase: "activate",
                    diagnostic: format!("{error:#}"),
                })
        }
        V8Workload::MixinConfiguredInject { role } => runtime
            .block_on(evaluate_mixin_configured_inject(isolate, instance, *role))
            .map_err(|error| V8ActorError::Guest {
                phase: "activate",
                diagnostic: format!("{error:#}"),
            }),
    };
    Some(result)
}

async fn evaluate_portable_service_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    request_text: &str,
    mismatch: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-consumer-{instance}.mjs"
    ))?;
    let mismatch_source = mismatch.then(|| {
        format!(
            r#"import {{ descriptor }} from {};
import {{ resolvePortable }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
let mismatch;
try {{
  resolvePortable(context, {{ ...descriptor, schemaSha256: Array(32).fill(0) }});
}} catch (error) {{
  mismatch = {{ kind: error.kind, service: error.service, message: error.message }};
}}
ops.op_record_trace({{ mismatch }});
"#,
            serde_json::to_string(binding.as_str()).expect("binding URL serializes"),
            serde_json::to_string(&instance.to_string()).expect("instance serializes"),
        )
    });
    let source = mismatch_source.unwrap_or_else(|| {
        let request_text = serde_json::to_string(request_text).expect("request text serializes");
        format!(
            r#"import {{ resolveEcho }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const echo = resolveEcho(context);
globalThis.__cordisPortableEcho = echo;
let response;
let invocationError;
try {{
  response = await echo.invoke({{ text: {request_text}, suffix: [1, 2, 3] }});
}} catch (error) {{
  invocationError = {{
    name: error.name,
    kind: error.kind,
    service: error.service,
    message: error.message,
  }};
}}
let providerError;
if (!invocationError) try {{
  await echo.invoke({{ text: 'domain', suffix: [] }});
}} catch (error) {{
  providerError = {{
    name: error.name,
    kind: error.kind,
    code: error.code,
    message: error.message,
  }};
}}
globalThis.__cordisPortableEvidence = invocationError
  ? {{ invocationError }}
  : {{ portable: response, providerError }};
ops.op_record_trace(globalThis.__cordisPortableEvidence);
"#,
            serde_json::to_string(binding.as_str()).expect("binding URL serializes"),
            serde_json::to_string(&instance.to_string()).expect("instance serializes"),
        )
    });
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_retained_portable_service(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-consumer-retained-{instance}.mjs"
    ))?;
    let source = r#"const ops = globalThis.__cordisOps;
let stale;
try {
  await globalThis.__cordisPortableEcho.invoke({ text: 'after-replacement', suffix: [] });
} catch (error) {
  stale = {
    name: error.name,
    kind: error.kind,
    service: error.service,
  };
}
ops.op_record_trace({ ...globalThis.__cordisPortableEvidence, stale });
"#
    .to_owned();
    evaluate_function_plugin_operation(isolate, specifier, source, "retained invoke").await
}

async fn evaluate_portable_capability(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const unit = {{ root: 0, nodes: [{{ kind: 'unit' }}] }};
const text = value => ({{ root: 0, nodes: [{{ kind: 'text', value }}] }});
let callbackCount = 0;
let malformedContractRejected = false;
try {{
  issuePortableCapability(context, {{ ...descriptor, schemaSha256: [1] }}, async packet => {{
    callbackCount += 1;
    return packet;
  }});
}} catch (error) {{
  malformedContractRejected = /32 bytes/.test(error.message);
}}
const owner = issuePortableCapability(context, descriptor, async packet => {{
  callbackCount += 1;
  return packet;
}});
let malformedPacketRejected = false;
try {{ owner.move({{ root: 0, nodes: [{{ kind: 'sequence', value: [0] }}] }}) }}
catch (error) {{ malformedPacketRejected = error.kind === 'invalidPacket' }}
const moved = owner.move(unit);
let movedSourceRejected = false;
try {{ owner.borrow(context) }} catch (error) {{ movedSourceRejected = /moved/.test(error.message) }}
const reference = moved.borrow(context);
const stream = reference.openStream(1);
const peer = reference.openStream(0);
let crossPairRejected = false;
try {{ await ops.op_context_portable_capability_close_stream(4, 7) }}
catch (error) {{ crossPairRejected = /different stream pairs/.test(error.message) }}
let missingPairRejected = false;
try {{ await ops.op_context_portable_capability_close_stream(999, 5) }}
catch (error) {{ missingPairRejected = /stale capability sender/.test(error.message) }}
await peer.close();
await stream.send(text('first'));
let secondCommitted = false;
const second = stream.send(text('second')).then(() => {{ secondCommitted = true }});
await Promise.resolve();
const blockedBeforeGrant = !secondCommitted;
const first = await stream.recv();
stream.grant(1);
await second;
const secondItem = await stream.recv();
await stream.close();
reference.close();
await moved.release();
for (let index = 0; index < 64; index += 1) {{
  const repeated = issuePortableCapability(context, descriptor, async packet => packet);
  await repeated.release();
}}
const resources = ops.op_context_portable_capability_snapshot(BigInt({}));
ops.op_record_trace({{
  portableCapability: {{
    movedSourceRejected,
    malformedContractRejected,
    malformedPacketRejected,
    callbackCount,
    crossPairRejected,
    missingPairRejected,
    repeatedReleaseCount: 64,
    blockedBeforeGrant,
    first: first.nodes[first.root].value,
    second: secondItem.nodes[secondItem.root].value,
    resources,
  }},
}});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_retained(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-retained-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
issuePortableCapability(context, descriptor, async packet => packet);
ops.op_record_trace({{ portableCapabilityRetained: true }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_call_provider(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-call-provider-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ provideEcho }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
provideEcho(context, async (request, claims) => {{
  const owner = claims.owners[0];
  const reference = owner.borrow(context);
  const invoked = await reference.invoke({{ root: 0, nodes: [{{ kind: 'text', value: request.text }}] }});
  const stream = reference.openStream(0);
  let committed = false;
  const sending = stream.send({{ root: 0, nodes: [{{ kind: 'text', value: 'stream:v8-provider' }}] }})
    .then(() => {{ committed = true }});
  await ops.op_context_portable_capability_wait_checkpoint(BigInt({}), 1, 0);
  const blockedBeforeCredit = !committed;
  stream.grant(1);
  await sending;
  const streamed = await stream.recv();
  await stream.close();
  reference.close();
  await owner.release();
  return {{
    text: `${{invoked.nodes[invoked.root].value}}:${{streamed.nodes[streamed.root].value}}:${{blockedBeforeCredit}}`,
    bytes: request.suffix,
  }};
}});
ops.op_record_trace({{ portableCapabilityCallProvider: 'ready' }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_matrix_provider(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-provider-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor, provideEcho }} from {};
import {{ providePortable }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const trigger = Object.freeze({{ ...descriptor, service: 'cordis.test.generated.capability-trigger' }});
let retained;
const invokeRetained = async (text, suffix) => {{
  if (!retained) throw new Error('matrix provider has no retained capability');
  const ownerTransfers = retained.owner ? 1 : 0;
  const borrowedCalls = retained.reference ? 1 : 0;
  let futurePending = 1;
  const callbackFuture = retained.reference.invoke({{
    root: 0, nodes: [
      {{ kind: 'variant', value: ['matrix', 1] }},
      {{ kind: 'fields', value: [['text', 2], ['bytes', 3]] }},
      {{ kind: 'text', value: text }},
      {{ kind: 'bytes', value: [9, 8, 7] }},
    ],
  }});
  const invoked = await callbackFuture;
  let futuresSettled = 1;
  futurePending -= 1;
  let payloadValidations = 0;
  if (invoked.nodes[0]?.kind !== 'variant' || invoked.nodes[0].value[0] !== 'matrix' ||
      invoked.nodes[2]?.value !== text || invoked.nodes[3]?.value.join(',') !== '9,8,7') {{
    throw new Error('matrix callback record/variant/bytes mismatch');
  }}
  const callbackReceipt = invoked.nodes.at(-1)?.value;
  const receiptParts = callbackReceipt?.split('|');
  if (receiptParts?.length !== 5 || receiptParts[0] !== 'callback-entry' ||
      !receiptParts[1] || receiptParts[2] !== 'borrow' ||
      receiptParts[3] !== text || receiptParts[4] !== '1') {{
    throw new Error('matrix callback did not return the submitted borrow receipt');
  }}
  payloadValidations += 1;
  const stream = retained.reference.openStream(0);
  const peer = retained.reference.openStream(0);
  const typedRefusals = ops.op_context_portable_capability_pair_refusals();
  ops.op_record_trace({{ portableCapabilityTypedRefusals: typedRefusals }});
  await peer.close();
  let blockedBeforeCredit = true;
  let zeroCreditCheckpoints = 0;
  const streamed = [];
  for (const item of ['stream:v8-provider', 'stream:v8-provider:second']) {{
    let committed = false;
    const sending = stream.send({{
      root: 0, nodes: [{{ kind: 'text', value: item }}],
    }}).then(() => {{ committed = true }});
    await ops.op_context_portable_capability_wait_checkpoint(BigInt({}), 1, 0);
    zeroCreditCheckpoints += 1;
    blockedBeforeCredit &&= !committed;
    stream.grant(1);
    await sending;
    streamed.push(await stream.recv());
  }}
  if (streamed.map(packet => packet.nodes[packet.root].value).join(',') !==
      'stream:v8-provider,stream:v8-provider:second') {{
    throw new Error('matrix stream ordering mismatch');
  }}
  await stream.close();
  retained.reference.close();
  await retained.owner.release();
  retained = undefined;
  ops.op_record_trace({{
    portableCapabilityTypedRefusals: typedRefusals,
    portableCapabilityMatrixObservation: {{
    ownerTransfers, borrowedCalls, payloadValidations, callbackReceipt,
    futurePending, futuresSettled, zeroCreditCheckpoints, orderedItems: streamed.length,
    }}
  }});
  return {{
    text: `${{invoked.nodes[2].value}}:${{streamed[0].nodes[streamed[0].root].value}}:${{blockedBeforeCredit}}`,
    bytes: suffix,
  }};
}};
provideEcho(context, async (request, claims) => {{
  const owner = claims.owners[0];
  const reference = claims.borrows[0];
  if (!owner || !reference) throw new Error('matrix provider requires exact owner and borrow claims');
  retained = {{ owner, reference }};
  return {{ text: 'retained:v8', bytes: request.suffix }};
}});
providePortable(context, trigger, async packet => {{
  const text = packet.nodes[1].value;
  const suffix = packet.nodes[2].value;
  const response = await invokeRetained(text, suffix);
  return {{ root: 0, nodes: [
    {{ kind: 'fields', value: [['text', 1], ['bytes', 2]] }},
    {{ kind: 'text', value: response.text }},
    {{ kind: 'bytes', value: response.bytes }},
  ] }};
}});
ops.op_record_trace({{ portableCapabilityMatrixProvider: 'ready' }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_matrix_source(
    isolate: &mut JsRuntime,
    instance: u64,
    source_identity: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-source-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ capabilityContracts, resolveEcho }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const target = resolveEcho(context);
const sourceIdentity = {};
let callbackOrdinal = 0;
const callback = role => async packet => {{
  const root = packet.nodes[packet.root];
  const textIndex = root.kind === 'fields'
    ? root.value.find(([name]) => name === 'text')?.[1]
    : 2;
  const text = packet.nodes[textIndex]?.value;
  if (typeof text !== 'string') throw new TypeError('matrix callback has no generated text');
  const receipt = `callback-entry|${{sourceIdentity}}|${{role}}|${{text}}|${{++callbackOrdinal}}`;
  ops.op_record_trace({{ portableCapabilityMatrixCallbackEntry: {{
    sourceIdentity, invocationIdentity: text, ordinal: callbackOrdinal, role,
  }} }});
  return {{
    ...packet,
    nodes: [...packet.nodes, {{ kind: 'text', value: receipt }}],
  }};
}};
const owner = issuePortableCapability(context, capabilityContracts.owner, callback('owner'));
const borrowOwner = issuePortableCapability(context, capabilityContracts.borrow, callback('borrow'));
const borrowed = borrowOwner.borrow(context);
const response = await target.invokeCall(
  {{ text: 'v8-source', suffix: [1, 2, 3] }},
  {{ owners: [owner], borrows: [borrowed] }},
);
ops.op_record_trace({{ portableCapabilityMatrixSource: response }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(source_identity)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_matrix_stream_controller(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-stream-controller-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ assignStreamControlHalves, provideStreamControl, resolveEcho, streamControlPhase, streamDestinationClaims }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const target = resolveEcho(context);
let receiver;
provideStreamControl(context, async (request, claims) => {{
  const phase = streamControlPhase(claims);
  if (phase === 'bootstrap') {{
    if (receiver) throw new Error('matrix stream controller was initialized twice');
    const owner = claims.owners[0];
    const halves = assignStreamControlHalves(owner.borrow(context).openStream(0).split());
    receiver = halves.source;
    return await target.invokeCall(request, streamDestinationClaims(owner, claims.borrows[0], halves));
  }}
  if (phase !== 'control' || !receiver) throw new Error('matrix stream controller is not initialized');
  receiver.grant(1);
  const item = await receiver.recv();
  if (!item || item.nodes[item.root]?.kind !== 'text') {{
    throw new Error('matrix stream controller expected one text item');
  }}
  return {{ text: item.nodes[item.root].value, bytes: request.suffix }};
}});
ops.op_record_trace({{ portableCapabilityMatrixStreamController: 'ready' }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_matrix_stream_bootstrap(
    isolate: &mut JsRuntime,
    instance: u64,
    source_identity: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-stream-bootstrap-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ capabilityContracts, resolveStreamControl }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const control = resolveStreamControl(context);
const sourceIdentity = {};
let callbackOrdinal = 0;
const callback = role => async packet => {{
  const root = packet.nodes[packet.root];
  const textIndex = root.value.find(([name]) => name === 'text')?.[1];
  const text = packet.nodes[textIndex]?.value;
  if (typeof text !== 'string') throw new TypeError('matrix stream callback has no generated text');
  const receipt = `callback-entry|${{sourceIdentity}}|${{role}}|${{text}}|${{++callbackOrdinal}}`;
  ops.op_record_trace({{ portableCapabilityMatrixCallbackEntry: {{
    sourceIdentity, invocationIdentity: text, ordinal: callbackOrdinal, role,
  }} }});
  return {{
    ...packet,
    nodes: [...packet.nodes, {{ kind: 'text', value: receipt }}],
  }};
}};
const owner = issuePortableCapability(context, capabilityContracts.owner, callback('owner'));
const borrowOwner = issuePortableCapability(context, capabilityContracts.borrow, callback('borrow'));
const borrowed = borrowOwner.borrow(context);
const response = await control.invokeCall(
  {{ text: 'v8-source', suffix: [1, 2, 3] }},
  {{ owners: [owner], borrows: [borrowed] }},
);
ops.op_record_trace({{ portableCapabilityMatrixStreamBootstrap: response }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(source_identity)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_call_source(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    #[cfg(feature = "test-support")]
    let callback_checkpoint = "await ops.op_context_portable_capability_callback_checkpoint();";
    #[cfg(not(feature = "test-support"))]
    let callback_checkpoint = "";
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-call-source-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ issuePortableCapability, providePortable, resolvePortable }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const cycle = Object.freeze({{ ...descriptor, service: 'cordis.test.generated.cycle-source' }});
const target = resolvePortable(context, descriptor);
let callbackCount = 0;
const callback = async packet => {{
  callbackCount += 1;
  {callback_checkpoint}
  const text = packet.nodes[packet.root].value;
  if (text === 'domain-error') {{
    const error = new Error('fixture callback domain failure');
    error.code = 'fixture/callback-domain';
    throw error;
  }}
  if (text === 'callback-throw') throw new Error('fixture callback throw');
  if (text === 'codec-error') return {{ root: 9, nodes: [] }};
  return packet;
}};
providePortable(context, cycle, async packet => {{
  const owner = issuePortableCapability(context, descriptor, callback);
  const response = await target.invokeCall(packet, {{ owners: [owner] }});
  ops.op_record_trace({{ portableCapabilityCycleSource: {{ callbackCount }} }});
  return response;
}});
ops.op_record_trace({{ portableCapabilityCycleSource: {{ ready: true }} }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_capability_call_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    request_text: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-call-consumer-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ resolvePortable }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const cycle = Object.freeze({{ ...descriptor, service: 'cordis.test.generated.cycle-source' }});
const service = resolvePortable(context, cycle);
const request = {{ root: 0, nodes: [
  {{ kind: 'fields', value: [['text', 1], ['suffix', 2]] }},
  {{ kind: 'text', value: {} }},
  {{ kind: 'bytes', value: [1, 2, 3] }},
] }};
let responsePacket;
try {{
  responsePacket = await service.invoke(request);
}} catch (error) {{
  ops.op_record_trace({{ portableCapabilityCallError: {{
    code: error.code,
    message: error.message,
    receipt: error.receipt,
  }} }});
  throw error;
}}
const response = {{
  text: responsePacket.nodes[1].value,
  bytes: responsePacket.nodes[2].value,
}};
const resources = ops.op_context_portable_capability_snapshot(BigInt({}));
ops.op_record_trace({{
  portableCapabilityCall: {{ response, resources }},
}});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(request_text)?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_event_query_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PortableEventMode,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-event-consumer-{instance}.mjs"
    ))?;
    let (binding_name, value, raw_packet, context_instance) = match mode {
        V8PortableEventMode::Success => ("queryLookup", serde_json::json!("v8"), false, instance),
        V8PortableEventMode::ContractMismatch => (
            "queryIncompatibleLookup",
            serde_json::json!("v8"),
            false,
            instance,
        ),
        V8PortableEventMode::DomainFailure => {
            ("queryLookup", serde_json::json!("domain"), false, instance)
        }
        V8PortableEventMode::ListenerPanic => {
            ("queryLookup", serde_json::json!("panic"), false, instance)
        }
        V8PortableEventMode::CodecFailure => {
            ("queryLookup", serde_json::json!(17), false, instance)
        }
        V8PortableEventMode::CoreInvalidPacket => {
            ("queryLookup", serde_json::json!("unused"), true, instance)
        }
        V8PortableEventMode::MissingContext => {
            ("queryLookup", serde_json::json!("unused"), true, u64::MAX)
        }
    };
    let source = if raw_packet {
        format!(
            r#"import {{ LookupDescriptor }} from {};
import {{ PortableEventError }} from 'cordis:internal-portable';
const ops = globalThis.__cordisOps;
try {{
  const result = await ops.op_context_portable_event_query(BigInt({}), LookupDescriptor,
    {{ root: 0, nodes: [{{ kind: 'sequence', value: [999] }}] }});
  if (result.status === 'error') throw new PortableEventError(result.error);
}} catch (error) {{
  ops.op_record_trace({{ portableEventError: {{ name: error.name, kind: error.kind,
    code: error.code, message: error.message, diagnostic: error.diagnostic, receipt: error.receipt }} }});
}}
"#,
            serde_json::to_string(binding.as_str())?,
            serde_json::to_string(&context_instance.to_string())?,
        )
    } else {
        format!(
            r#"import {{ {} }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
try {{
  const answer = await {}(context, {});
  ops.op_record_trace({{ portableEvent: answer }});
}} catch (error) {{
  ops.op_record_trace({{ portableEventError: {{ name: error.name, kind: error.kind,
    code: error.code, message: error.message, diagnostic: error.diagnostic, receipt: error.receipt }} }});
}}
"#,
            binding_name,
            serde_json::to_string(binding.as_str())?,
            serde_json::to_string(&context_instance.to_string())?,
            binding_name,
            serde_json::to_string(&value)?,
        )
    };
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_event_waterfall_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PortableWaterfallMode,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-event-waterfall-consumer-{instance}.mjs"
    ))?;
    let tail = match mode {
        V8PortableWaterfallMode::Success => "async value => `v8-tail:${value}`".to_owned(),
        V8PortableWaterfallMode::ListenerFailure
        | V8PortableWaterfallMode::ListenerCodec
        | V8PortableWaterfallMode::ListenerPanic =>
            "async value => `v8-tail:${value}`".to_owned(),
        V8PortableWaterfallMode::NextAlreadyUsed => "async value => `v8-tail:${value}`".to_owned(),
        V8PortableWaterfallMode::DomainFailure => {
            "async () => { const error = new Error('generated V8 tail domain refusal'); error.kind = 'listenerDomain'; error.code = 'fixture/v8-tail-domain'; throw error }".to_owned()
        }
        V8PortableWaterfallMode::CodecFailure => "async () => 'invalid-output'".to_owned(),
        V8PortableWaterfallMode::RuntimeThrow => {
            "async () => { throw new Error('generated V8 tail runtime throw') }".to_owned()
        }
        #[cfg(feature = "test-support")]
        V8PortableWaterfallMode::Pending => format!("async () => {{ ops.op_context_portable_waterfall_checkpoint(BigInt('{instance}')); while (true) {{}} }}"),
    };
    let listener_failure_input = match mode {
        V8PortableWaterfallMode::ListenerFailure => Some("matrix-failure"),
        V8PortableWaterfallMode::ListenerCodec => Some("matrix-codec"),
        V8PortableWaterfallMode::ListenerPanic => Some("matrix-panic"),
        _ => None,
    };
    let invocation = if let Some(input) = listener_failure_input {
        format!(
            r#"try {{
  await waterfallLookup(context, {input}, {tail});
  throw new Error('expected portable Event listener failure');
}} catch (error) {{
  ops.op_record_trace({{ portableEventWaterfallError: {{ name: error.name, kind: error.kind,
    code: error.code, message: error.message, diagnostic: error.diagnostic, receipt: error.receipt }} }});
}}"#,
            input = serde_json::to_string(input)?,
            tail = tail,
        )
    } else if matches!(mode, V8PortableWaterfallMode::NextAlreadyUsed) {
        format!(
            "const output = await waterfallLookup(context, 'double-next', {tail});\nops.op_record_trace({{ portableEventNextAlreadyUsed: output }});",
            tail = tail,
        )
    } else {
        format!(
            "const output = await waterfallLookup(context, 'v8', {tail});\nops.op_record_trace({{ portableEventWaterfall: output }});",
            tail = tail,
        )
    };
    let source = format!(
        r#"import {{ waterfallLookup }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
{invocation}
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        invocation = invocation,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_portable_event_listener(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PortableEventListenerMode,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-event-listener-{instance}.mjs"
    ))?;
    let (registration, handler, label) = match mode {
        V8PortableEventListenerMode::Observer => (
            "onLookupObserver",
            "async value => { if (value === 'observe-error') { const error = new Error('V8 observer received the arguments'); error.kind = 'listenerDomain'; error.code = 'lookup/v8-observed'; throw error; } }",
            "observer",
        ),
        V8PortableEventListenerMode::Mapper => (
            "onLookupMapper",
            "async value => `${value}:v8-mapped`",
            "mapper",
        ),
        V8PortableEventListenerMode::Query => (
            "onLookupQuery",
            "async value => { globalThis.__portablePendingResolve?.(); delete globalThis.__portablePendingResolve; if (value === 'domain-v8-provider' || value === 'domain' || value === 'domain-wasm') { const error = new Error('V8 responder refused the lookup'); error.kind = 'listenerDomain'; error.code = 'lookup/v8-refused'; throw error; } return `v8:${value}` }",
            "query",
        ),
        V8PortableEventListenerMode::QueryPanic => (
            "onLookupQuery",
            "async () => { throw new Error('V8 query provider panic') }",
            "query-panic",
        ),
        V8PortableEventListenerMode::PendingQuery => (
            "onLookupQuery",
            "async () => { ops.op_context_portable_event_checkpoint(); return new Promise(resolve => { globalThis.__portablePendingResolve = () => resolve('stale') }) }",
            "pending-query",
        ),
        V8PortableEventListenerMode::Around => (
            "onLookupAround",
            "async (value, next) => `${await next.call(`${value}:v8`)}:return`",
            "around",
        ),
        V8PortableEventListenerMode::AroundDoubleNext => (
            "onLookupAround",
            "async (value, next) => { await next.call(`${value}:v8`); return next.call(value) }",
            "around-double-next",
        ),
        V8PortableEventListenerMode::ControlledAround => (
            "onLookupAround",
            "async (value, next) => { const output = await next.call(`${value}:v8`); await globalThis.__portableListenerRegistration.remove(); let repeat; try { await globalThis.__portableListenerRegistration.remove() } catch (error) { repeat = error.kind } return `${output}:removed:${repeat}` }",
            "controlled-around",
        ),
        V8PortableEventListenerMode::RestartProbe => (
            "onLookupAround",
            "async (value, next) => { const output = await next.call(`${value}:v8`); if (value === 'double-next') { try { await next.call(value); throw new Error('second Next unexpectedly succeeded') } catch (error) { if (error.kind !== 'nextAlreadyUsed') throw error; return `${output}:second=${error.kind}` } } if (value === 'matrix-failure') { const error = new Error('V8 Around provider refused after Next'); error.kind = 'listenerDomain'; error.code = 'matrix/around-v8'; throw error; } if (value === 'matrix-codec') return 'invalid-output'; if (value === 'matrix-panic') throw new Error('V8 Around provider panic'); return `${output}:return` }",
            "restart-probe",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::UnavailableQuery => (
            "onLookupQuery",
            "async value => `unreachable:${value}`",
            "unavailable-query",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::UnavailableAround => (
            "onLookupAround",
            "async (value, next) => next.call(value)",
            "unavailable-around",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::ClosedQuery => (
            "onLookupQuery",
            "async value => `unreachable:${value}`",
            "closed-query",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::ClosedAround => (
            "onLookupAround",
            "async (value, next) => next.call(value)",
            "closed-around",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::PendingAround => (
            "onLookupAround",
            "async (value, next) => { const tail = next.call(`${value}:v8`); ops.op_context_portable_event_checkpoint(); await tail; return new Promise(() => {}) }",
            "pending-around",
        ),
    };
    let source = format!(
        r#"import {{ {} }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const previousRegistration = globalThis.__portableListenerRegistration;
globalThis.__portableListenerRegistration = {}(context, {});
const label = {};
const trace = {{ portableEventListener: label }};
if (label === 'restart-probe' && previousRegistration !== undefined) {{
  try {{ await previousRegistration.remove(); trace.previousRegistration = 'removed' }}
  catch (error) {{ trace.previousRegistration = error.kind }}
}}
ops.op_record_trace(trace);
"#,
        registration,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        registration,
        handler,
        serde_json::to_string(label)?,
    );
    #[cfg(feature = "test-support")]
    let unavailable = matches!(
        mode,
        V8PortableEventListenerMode::UnavailableQuery
            | V8PortableEventListenerMode::UnavailableAround
    );
    #[cfg(feature = "test-support")]
    if unavailable {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::DomainState>()
            .portable_event_unavailable_instances
            .insert(instance);
    }
    let result = evaluate_function_plugin_operation(isolate, specifier, source, "activate").await;
    #[cfg(feature = "test-support")]
    if unavailable {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::DomainState>()
            .portable_event_unavailable_instances
            .remove(&instance);
    }
    result
}

#[cfg(feature = "test-support")]
fn test_active_waterfall_label(label: &str) -> bool {
    matches!(label, "active-waterfall" | "active-waterfall-double")
}

#[cfg(not(feature = "test-support"))]
fn test_active_waterfall_label(_: &str) -> bool {
    false
}

fn test_guest_provider_checkpoint(label: &str) -> bool {
    test_active_waterfall_label(label)
        || (cfg!(feature = "test-support") && label == "pending-provider")
}

async fn evaluate_portable_service_provider(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-provider-{instance}.mjs"
    ))?;
    let event_binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let event_binding = ModuleSpecifier::from_file_path(event_binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    #[cfg(feature = "test-support")]
    let test_setup = if label == "active-waterfall-double" {
        "globalThis.__cordisTestDoubleWaterfallResume = true;"
    } else {
        ""
    };
    #[cfg(not(feature = "test-support"))]
    let test_setup = "";
    #[cfg(feature = "test-support")]
    let test_behavior = if label == "pending-provider" {
        format!(
            "ops.op_context_portable_pending_provider_checkpoint(BigInt('{instance}')); return new Promise(() => {{}});"
        )
    } else if label == "releasable-provider" {
        "await ops.op_context_portable_capability_callback_checkpoint();".into()
    } else if test_active_waterfall_label(label) {
        format!(
            r#"if (label === 'active-waterfall' || label === 'active-waterfall-double') {{
    const text = await waterfallLookup(context, request.text, async value => {{
      globalThis.__cordisOps.op_context_portable_waterfall_checkpoint(BigInt('{instance}'));
      return `${{value}}:v8-active-tail`;
    }});
    return {{ text, bytes: request.suffix }};
  }}"#
        )
    } else {
        String::new()
    };
    #[cfg(not(feature = "test-support"))]
    let test_behavior = String::new();
    let source = format!(
        r#"import {{ provideEcho }} from {};
import {{ waterfallLookup }} from {};
const ops = globalThis.__cordisOps;
const context = ops.op_host_context_factory()(BigInt({}));
const label = {};
{test_setup}
provideEcho(context, async request => {{
  {test_behavior}
  if (request.text === 'domain' || request.text === 'fail-wasm') {{
    const error = new Error(`domain request rejected by ${{label}}`);
    error.code = 'echo/rejected';
    throw error;
  }}
  return {{
    text: `${{request.text}}:${{label}}`,
    bytes: [...request.suffix].reverse(),
  }};
}});
ops.op_record_trace({{ portableProvider: label }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(event_binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(label)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keeps the callback request and each ordered authority projection explicit."
)]
fn prepare_portable_provider_callback(
    isolate: &mut JsRuntime,
    invocation: u64,
    instance: u64,
    provider: u32,
    request: ValuePacket,
    owners: Vec<crate::PortableCapabilityOwnerProjection>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
) -> anyhow::Result<v8::Global<v8::Function>> {
    let request = crate::PortablePacketProjection::try_from(request)?;
    let dispatcher = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        if domain
            .portable_provider_invocation
            .replace(crate::PortableProviderInvocationProjection {
                invocation: invocation.to_string(),
                instance: instance.to_string(),
                provider,
                request,
                owners,
                borrows,
                senders,
                receivers,
            })
            .is_some()
        {
            anyhow::bail!("portable provider invocation slot is occupied")
        }
        domain
            .portable_provider_dispatcher
            .clone()
            .ok_or_else(|| anyhow::anyhow!("portable provider dispatcher is absent"))?
    };
    Ok(dispatcher)
}

fn finish_portable_provider_callback<E>(
    isolate: &mut JsRuntime,
    invocation: u64,
    dispatched: Result<v8::Global<v8::Value>, E>,
) -> anyhow::Result<Result<ValuePacket, PortableServiceFailure>>
where
    E: std::fmt::Display,
{
    isolate
        .op_state()
        .borrow_mut()
        .borrow_mut::<crate::DomainState>()
        .portable_provider_invocation
        .take();
    dispatched
        .map_err(|error| anyhow::anyhow!("evaluate portable provider invocation: {error}"))?;
    take_portable_provider_outcome(isolate, invocation)
        .ok_or_else(|| anyhow::anyhow!("portable provider produced no outcome"))
}

type PortableProviderCall =
    std::pin::Pin<Box<dyn Future<Output = anyhow::Result<v8::Global<v8::Value>>>>>;

struct ParkedPortableProvider {
    turn: u64,
    invocation: u64,
    instance: u64,
    provider: u32,
    cancelled: tokio::sync::watch::Receiver<bool>,
    call: Option<PortableProviderCall>,
}

fn cancelled_provider() -> PortableServiceFailure {
    PortableServiceFailure {
        code: "portable/js-provider-cancelled".into(),
        message: "V8 provider invocation was cancelled".into(),
        receipt: None,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "The actor loop lends its isolate, queue, and admission state separately."
)]
fn drive_parkable_portable_provider_callback(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    receiver: &mut ActorCommandReceiver,
    pending_commands: &mut VecDeque<ActorCommand>,
    instances: &mut BTreeMap<u64, V8PreparedDefinition>,
    snapshot: &Mutex<SnapshotState>,
    owner_lease_live: bool,
    ancestors: &mut Vec<ParkedPortableProvider>,
    cancelled_instances: &mut BTreeSet<u64>,
    domain_control: &Mutex<DomainControlState>,
    portable_invocations: &PortableInvocationRegistry,
    _next_parked_callback_barrier: &Mutex<Option<V8ActorBarrier>>,
    turn: u64,
    invocation: u64,
    instance: u64,
    provider: u32,
    request: ValuePacket,
    owners: Vec<crate::PortableCapabilityOwnerProjection>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
) -> anyhow::Result<Result<ValuePacket, PortableServiceFailure>> {
    let mut cancelled = portable_invocations.cancellation(invocation);
    let dispatcher = prepare_portable_provider_callback(
        isolate, invocation, instance, provider, request, owners, borrows, senders, receivers,
    )?;
    if *cancelled.borrow() {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::DomainState>()
            .portable_provider_invocation
            .take();
        return Ok(Err(cancelled_provider()));
    }
    // call enters V8 synchronously. The watch read above is the admission point.
    #[cfg(feature = "test-support")]
    if !ancestors.is_empty()
        && let Some(checkpoint) = _next_parked_callback_barrier.lock().take()
    {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        assert!(
            domain
                .portable_capability_callback_checkpoint
                .replace(checkpoint)
                .is_none(),
            "nested callback checkpoint already armed"
        );
    }
    let entered = isolate.call(&dispatcher);
    let mut call: PortableProviderCall = Box::pin(async { entered.await.map_err(Into::into) });
    let mut event_loop_complete = false;
    loop {
        #[allow(
            clippy::large_enum_variant,
            reason = "Moves a queued actor command directly through the polling loop without allocating."
        )]
        enum ParkedProgress {
            Cancelled,
            AncestorCancelled(usize),
            Settled(anyhow::Result<v8::Global<v8::Value>>),
            EventLoop(anyhow::Result<()>),
            Command(Option<ActorCommand>),
        }
        let progress = runtime.block_on(async {
            use futures::stream::{FuturesUnordered, StreamExt as _};
            let mut parked_cancellations = ancestors.iter_mut().enumerate().filter_map(|(index, frame)| {
                frame.call.as_ref()?;
                Some(async move {
                    let _ = frame.cancelled.wait_for(|cancelled| *cancelled).await;
                    index
                })
            }).collect::<FuturesUnordered<_>>();
            tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => ParkedProgress::Cancelled,
                Some(index) = parked_cancellations.next() => ParkedProgress::AncestorCancelled(index),
                settled = &mut call => ParkedProgress::Settled(settled),
                event = isolate.run_event_loop(Default::default()), if !event_loop_complete => {
                    ParkedProgress::EventLoop(event.map_err(Into::into))
                }
                command = receiver.recv() => ParkedProgress::Command(command),
            }
        });
        let command = match progress {
            ParkedProgress::Cancelled => {
                drop(call);
                isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::DomainState>()
                    .portable_provider_invocation
                    .take();
                take_portable_provider_outcome(isolate, invocation);
                return Ok(Err(cancelled_provider()));
            }
            ParkedProgress::AncestorCancelled(index) => {
                let frame = &mut ancestors[index];
                drop(frame.call.take());
                cancelled_instances.insert(frame.instance);
                take_portable_provider_outcome(isolate, frame.invocation);
                let acknowledgement = {
                    let mut control = domain_control.lock();
                    let index = control
                        .parked
                        .iter()
                        .position(|turn| turn.turn == frame.turn)
                        .expect("parked provider owns its turn");
                    control.parked.remove(index).interrupt_ack
                };
                if let Some(acknowledgement) = acknowledgement {
                    let _ = acknowledgement.send(());
                }
                let mut failure = cancelled_provider();
                failure.receipt = Some(PortableFailureReceipt {
                    invocation: frame.invocation,
                    provider: Some(u64::from(frame.provider)),
                    reference: None,
                });
                portable_invocations.complete(frame.invocation, Err(failure));
                continue;
            }
            ParkedProgress::Settled(settled) => {
                return finish_portable_provider_callback(isolate, invocation, settled);
            }
            ParkedProgress::EventLoop(Err(error)) => return Err(error),
            ParkedProgress::EventLoop(Ok(())) => {
                event_loop_complete = true;
                continue;
            }
            ParkedProgress::Command(Some(command)) => command,
            ParkedProgress::Command(None) => {
                anyhow::bail!("V8 actor command queue closed while turn was parked")
            }
        };
        match command {
            ActorCommand::InvokePortable {
                invocation: nested_invocation,
                instance: nested_instance,
                provider: nested_provider,
                request: nested_request,
            } if instances.contains_key(&nested_instance) => {
                let nested_turn = {
                    let mut control = domain_control.lock();
                    if !control.park_turn(turn) {
                        anyhow::bail!("portable provider turn could not be parked exactly");
                    }
                    let nested = control.begin_turn(nested_instance);
                    if nested.is_none() {
                        assert!(
                            control.resume_turn(turn),
                            "refused nesting must restore the outer turn"
                        );
                    }
                    nested
                };
                let Some(nested_turn) = nested_turn else {
                    portable_invocations.complete(
                        nested_invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-domain-closing".into(),
                            message: "V8 compatibility domain refused the nested turn".into(),
                            receipt: None,
                        }),
                    );
                    continue;
                };
                ancestors.push(ParkedPortableProvider {
                    turn,
                    invocation,
                    instance,
                    provider,
                    cancelled,
                    call: Some(call),
                });
                let mut nested = drive_parkable_portable_provider_callback(
                    runtime,
                    isolate,
                    receiver,
                    pending_commands,
                    instances,
                    snapshot,
                    owner_lease_live,
                    ancestors,
                    cancelled_instances,
                    domain_control,
                    portable_invocations,
                    _next_parked_callback_barrier,
                    nested_turn,
                    nested_invocation,
                    nested_instance,
                    nested_provider,
                    nested_request,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap_or_else(|error| {
                    Err(PortableServiceFailure {
                        code: "portable/js-provider".into(),
                        message: format!("{error:#}"),
                        receipt: None,
                    })
                });
                if let Err(failure) = &mut nested {
                    failure.receipt = Some(PortableFailureReceipt {
                        invocation: nested_invocation,
                        provider: Some(u64::from(nested_provider)),
                        reference: None,
                    });
                }
                complete_actor_turn(domain_control, isolate, nested_turn);
                portable_invocations.complete(nested_invocation, nested);
                let frame = ancestors.pop().expect("one ancestor per nested call");
                let Some(resumed) = frame.call else {
                    return Ok(Err(cancelled_provider()));
                };
                cancelled = frame.cancelled;
                call = resumed;
                if !domain_control.lock().resume_turn(turn) {
                    anyhow::bail!("portable provider turn could not be resumed exactly");
                }
                event_loop_complete = false;
            }
            ActorCommand::InvokePortableCapabilities {
                invocation: nested_invocation,
                ..
            } => {
                portable_invocations.complete(
                    nested_invocation,
                    Err(PortableServiceFailure {
                        code: "portable/js-nested-capability-recursion".into(),
                        message: "nested claim-bearing V8 recursion is unsupported".into(),
                        receipt: None,
                    }),
                );
            }
            ActorCommand::InterruptTurn => {
                anyhow::bail!("parked portable provider execution interrupted");
            }
            command @ ActorCommand::Shutdown { .. } => {
                pending_commands.push_front(command);
                anyhow::bail!("portable provider stopped for actor shutdown");
            }
            command @ ActorCommand::Close {
                instance: closing, ..
            } if closing == instance || domain_control.lock().parked_owns_instance(closing) => {
                pending_commands.push_front(command);
                anyhow::bail!("portable provider stopped for instance close");
            }
            ActorCommand::Close {
                instance: closing,
                reply,
            } if cancelled_instances.remove(&closing) => {
                let result = close_actor_instance(
                    runtime,
                    isolate,
                    instances,
                    snapshot,
                    owner_lease_live,
                    closing,
                );
                let _ = reply.send(result);
                event_loop_complete = false;
            }
            command => pending_commands.push_back(command),
        }
    }
}

async fn evaluate_portable_event_callback(
    isolate: &mut JsRuntime,
    callback: u32,
    args: ValuePacket,
    next: Option<PortableNext>,
    mut cancelled: oneshot::Receiver<()>,
    checkpoint: Option<&V8ActorBarrier>,
) -> anyhow::Result<Option<crate::PortableEventCallbackOutcome>> {
    let request = crate::PortablePacketProjection::try_from(args)?;
    let dispatcher = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        let next = next.map(|next| {
            domain.next_portable_event_next = domain
                .next_portable_event_next
                .checked_add(1)
                .expect("portable Event Next handle overflow");
            let handle = domain.next_portable_event_next;
            let previous = domain.portable_event_next.insert(handle, next);
            assert!(previous.is_none(), "portable Event Next handle collision");
            handle
        });
        if domain
            .portable_event_invocation
            .replace(crate::PortableEventInvocationProjection {
                invocation: {
                    domain.next_portable_event_invocation = domain
                        .next_portable_event_invocation
                        .checked_add(1)
                        .expect("portable Event invocation overflow");
                    domain.next_portable_event_invocation
                },
                callback,
                request,
                next,
            })
            .is_some()
        {
            anyhow::bail!("portable Event invocation slot is occupied")
        }
        domain.portable_event_active_next = next;
        domain
            .portable_event_dispatcher
            .clone()
            .ok_or_else(|| anyhow::anyhow!("portable Event dispatcher is absent"))?
    };
    let dispatched = {
        let interrupted = async {
            match checkpoint {
                Some(checkpoint) => checkpoint.wait_released().await,
                None => std::future::pending().await,
            }
        };
        let evaluation = async {
            #[allow(
                deprecated,
                reason = "the reusable dispatcher is a zero-argument V8 function"
            )]
            let result = isolate.call_and_await(&dispatcher).await;
            // The pending-listener fixtures deliberately return a Promise
            // without any event-loop work that could settle it.
            if checkpoint.is_some_and(|checkpoint| checkpoint.inner.state.lock().entered)
                && matches!(&result, Err(error) if matches!(*error.0, deno_core::error::CoreErrorKind::PendingPromiseResolution))
            {
                return std::future::pending().await;
            }
            result.context("evaluate portable Event listener invocation")
        };
        tokio::select! {
            result = evaluation => Some(result),
            _ = interrupted => Some(Err(anyhow::anyhow!("portable Event listener execution interrupted"))),
            _ = &mut cancelled => None,
        }
    };
    let outcome = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        domain.portable_event_invocation.take();
        domain.portable_event_active_invocation.take();
        domain.portable_event_active_callback.take();
        if let Some(next) = domain.portable_event_active_next.take() {
            domain.portable_event_next.remove(&next);
        }
        domain.portable_event_next_failures.clear();
        domain.portable_event_outcome.take()
    };
    let Some(dispatched) = dispatched else {
        return Ok(None);
    };
    dispatched?;
    outcome
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("portable Event listener produced no outcome"))
}

fn close_actor_instance(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    instances: &mut BTreeMap<u64, V8PreparedDefinition>,
    snapshot: &Mutex<SnapshotState>,
    owner_lease_live: bool,
    instance: u64,
) -> Result<(), V8ActorError> {
    let result = match instances.get(&instance) {
        Some(definition) => close_instance(runtime, isolate, instance, definition),
        None => Ok(None),
    }
    .map_err(|error| V8ActorError::Guest {
        phase: "close",
        diagnostic: format!("{error:#}"),
    });
    instances.remove(&instance);
    remove_effect_generation(isolate, instance);
    let (explicit, live_next_tokens, cleanup_error) = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        domain.release_instance_runtimes(instance);
        domain
            .consumed_next_tokens
            .retain(|_, owner| *owner != instance);
        (
            domain.counters(),
            domain.consumed_next_tokens.len(),
            domain.package_cleanup_errors.remove(&instance),
        )
    };
    let (effects, contexts, service_values, mixins, portable_providers, portable_events) =
        function_plugin_resources(isolate);
    let capability = crate::portable_capability_actor_resources(isolate);
    let (effect_callbacks, _) = effect_resources(isolate);
    let (
        children,
        created_children,
        closed_children,
        child_records,
        registry_identities,
        js_registry_runtimes,
        js_child_fibers,
    ) = child_fiber_resources(isolate);
    let mut snapshot = snapshot.lock();
    snapshot.live_instances = instances.len();
    snapshot.live_domain_leases = instances.len() + usize::from(owner_lease_live);
    snapshot.live_context_handles = explicit.live_context_handles;
    snapshot.live_explicit_runtimes = explicit.live_runtimes;
    snapshot.created_explicit_runtimes = explicit.created_runtimes;
    snapshot.live_function_effects = effects;
    snapshot.live_foreign_contexts = contexts;
    snapshot.live_service_values = service_values;
    snapshot.live_portable_providers = portable_providers;
    update_capability_snapshot(&mut snapshot, capability);
    snapshot.live_event_callbacks = explicit.live_js_callbacks.unwrap_or(0) + portable_events;
    snapshot.live_event_registrations = snapshot.live_event_callbacks;
    snapshot.live_mixin_registrations = mixins;
    snapshot.live_effect_callbacks = effect_callbacks;
    snapshot.live_effect_children = effect_child_resources(isolate);
    snapshot.live_effect_tokens = effect_callbacks;
    snapshot.live_child_fibers = children;
    snapshot.created_child_fibers = created_children;
    snapshot.closed_child_instances = closed_children;
    snapshot.retained_child_records = child_records;
    snapshot.retained_registry_identities = registry_identities;
    snapshot.js_registry_runtime_projections = js_registry_runtimes;
    snapshot.js_child_fiber_projections = js_child_fibers;
    snapshot.live_next_tokens = live_next_tokens;
    if let Ok(Some(evaluation)) = &result {
        snapshot.last_trace = Some(evaluation.trace.clone());
        snapshot.completed_traces.push(evaluation.trace.clone());
    }
    push_event(
        &mut snapshot,
        V8ActorPhase::InstanceClosed,
        Some(instance),
        result.as_ref().err().map(ToString::to_string).or_else(|| {
            cleanup_error.map(|diagnostic| {
                V8ActorError::Guest {
                    phase: "close",
                    diagnostic,
                }
                .to_string()
            })
        }),
    );
    drop(snapshot);
    result.map(|_| ())
}

fn close_instance(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    instance: u64,
    definition: &V8PreparedDefinition,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    match &definition.config.workload {
        V8Workload::SharedModuleIdentity { label, fail: false } => runtime
            .block_on(evaluate_domain_disposal(isolate, instance, label))
            .map(Some),
        V8Workload::LoaderCatalogProvider { managed, .. } => {
            if let Some(bridge) = managed {
                bridge.cancel_updates();
            }
            crate::install_managed_loader_bridge(isolate, None);
            let retirement = isolate.execute_script(
                "cordis:loader-profile-retire",
                format!("globalThis.__cordisLoaderProfileRetire?.({instance}n);"),
            );
            remove_foreign_context(isolate, instance);
            retirement?;
            Ok(None)
        }
        V8Workload::CmdlineProvider(_) => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PackageModulePlugin(package) => {
            let result =
                runtime.block_on(evaluate_package_module_plugin_disposal(isolate, instance));
            if let Some(graph) = package.graph() {
                crate::uninstall_package_graph(graph);
            }
            remove_foreign_context(isolate, instance);
            result.map(Some)
        }
        V8Workload::FunctionPlugin { .. } => {
            let result = runtime.block_on(evaluate_function_plugin_disposal(isolate, instance));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ComponentPlugin { shape, .. } => {
            let result = runtime.block_on(evaluate_component_plugin_disposal(
                isolate, instance, *shape, false,
            ));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ContextProxyPlugin { shape, .. } => {
            let result = runtime.block_on(evaluate_component_plugin_disposal(
                isolate, instance, *shape, true,
            ));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ChildRegistry { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::ChildUpdateReplace
        | V8Workload::ChildSelfDispose
        | V8Workload::ChildLifecycleCleanup => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PromiseEffects(_) | V8Workload::IteratorEffects(_) => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::ConfigStandardSchema { shape, .. } => {
            let result = runtime.block_on(evaluate_config_standard_schema_disposal(
                isolate, instance, *shape,
            ));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ErrorShapes => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::SourceMapDiagnostics => Ok(None),
        V8Workload::ServiceReentry { .. } => {
            let result = runtime.block_on(evaluate_service_fixture_disposal(
                isolate,
                instance,
                "service-reentry",
                "Service reentry",
            ));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ServiceObjectIdentity { .. } => {
            let result =
                runtime.block_on(evaluate_service_object_identity_disposal(isolate, instance));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ServiceValueShapes { .. } => {
            let result =
                runtime.block_on(evaluate_service_value_shapes_disposal(isolate, instance));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::ServiceWithdrawalReplacement { .. } => {
            let result = runtime.block_on(evaluate_service_fixture_disposal(
                isolate,
                instance,
                "service-withdrawal-replacement",
                "Service withdrawal/replacement",
            ));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::MixinConfiguredInject { .. } => {
            let result =
                runtime.block_on(evaluate_mixin_configured_inject_disposal(isolate, instance));
            remove_foreign_context(isolate, instance);
            result
        }
        V8Workload::PortableServiceConsumer { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableServiceProvider { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableCapability => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableCapabilityRetained => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableCapabilityCallProvider
        | V8Workload::PortableCapabilityMatrixProvider
        | V8Workload::PortableCapabilityCallSource
        | V8Workload::PortableCapabilityMatrixSource { .. }
        | V8Workload::PortableCapabilityMatrixStreamController
        | V8Workload::PortableCapabilityMatrixStreamBootstrap { .. }
        | V8Workload::PortableCapabilityCallConsumer { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableEventQueryConsumer { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableEventWaterfallConsumer { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        V8Workload::PortableEventListener { .. } => {
            remove_foreign_context(isolate, instance);
            Ok(None)
        }
        _ => Ok(None),
    }
}

#[cfg(feature = "test-support")]
async fn evaluate_t109_disposer_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    checkpoint: &V8ActorBarrier,
) -> anyhow::Result<crate::FixtureEvaluation> {
    isolate
        .op_state()
        .borrow_mut()
        .borrow_mut::<crate::DomainState>()
        .t109_guest_checkpoint = Some(checkpoint.clone());
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-t109-disposer-{instance}.mjs"))?;
    let source = format!(
        r#"const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const disposer = () => {{
  ops.op_t109_guest_checkpoint();
  while (true) {{}}
}};
ops.op_effect_register(foreign, disposer);
ops.op_record_trace({{ t109Disposer: 'registered' }});
"#,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load T109 disposer module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run T109 disposer activation")?;
    evaluated
        .await
        .context("evaluate T109 disposer activation")?;
    take_promise_effect_evaluation(isolate)
}

async fn evaluate_promise_effect_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PromiseEffectMode,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = ModuleSpecifier::from_file_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios/promise-effects.mjs"),
    )
    .map_err(|_| anyhow::anyhow!("Promise Effect fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-promise-effect-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ configs, plugin, snapshot }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const context = ops.op_host_context_factory()(foreign);
try {{
  let result;
  try {{
    result = Reflect.apply(plugin, undefined, [context, configs[{}]]);
  }} catch (error) {{
    ops.op_foreign_context_mark_sync_failure(foreign);
    throw error;
  }}
  const effect = await result;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function') ops.op_effect_register(foreign, effect);
}} finally {{
  ops.op_record_trace(snapshot());
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(mode.fixture_key())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load Promise Effect activation module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run Promise Effect activation task")?;
    evaluated
        .await
        .context("evaluate Promise Effect activation task")?;
    take_promise_effect_evaluation(isolate)
}

async fn evaluate_iterator_effect_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8IteratorEffectMode,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = ModuleSpecifier::from_file_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios/iterator-effects.mjs"),
    )
    .map_err(|_| anyhow::anyhow!("iterator Effect fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-iterator-effect-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ configs, plugin, snapshot }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const context = ops.op_host_context_factory()(foreign);
try {{
  let result;
  try {{
    result = Reflect.apply(plugin, undefined, [context, configs[{}]]);
  }} catch (error) {{
    ops.op_foreign_context_mark_sync_failure(foreign);
    throw error;
  }}
  const effect = await result;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function') ops.op_effect_register(foreign, effect);
}} finally {{
  ops.op_record_trace(snapshot());
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(mode.fixture_key())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load iterator Effect activation module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run iterator Effect activation task")?;
    evaluated
        .await
        .context("evaluate iterator Effect activation task")?;
    take_promise_effect_evaluation(isolate)
}

fn take_promise_effect_evaluation(
    isolate: &mut JsRuntime,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::DomainState>();
    let trace = domain
        .trace
        .take()
        .context("Promise Effect fixture did not publish a trace")?;
    Ok(crate::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    })
}

// A Core-initiated drain can claim child Effects without a JavaScript
// Fiber.dispose() on the stack to receive them.
async fn run_idle_child_effects(
    isolate: &mut JsRuntime,
    domain_control: &Mutex<DomainControlState>,
    first: crate::ChildExternalClaim,
) {
    let expected = first.dispatch_batch.wait_all_dispatched();
    let batch = Arc::clone(&first.dispatch_batch);
    let child = first.child;
    let mut claims = vec![first];
    let context = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::DomainState>();
        let channel = domain
            .child_external_effect_rx
            .as_ref()
            .expect("live child Effect bridge");
        let mut channel = channel
            .try_lock()
            .expect("idle claim releases the receiver");
        while claims.len() < expected {
            if let Some(index) = domain
                .child_external_effect_pending
                .iter()
                .position(|claim| Arc::ptr_eq(&claim.dispatch_batch, &batch))
            {
                claims.push(domain.child_external_effect_pending.remove(index));
                continue;
            }
            let claim = channel
                .try_recv()
                .expect("all batch claims were dispatched");
            if Arc::ptr_eq(&claim.dispatch_batch, &batch) {
                claims.push(claim);
            } else {
                domain.child_external_effect_pending.push(claim);
            }
        }
        domain
            .foreign_contexts
            .get(&child)
            .map(|record| record.context.clone())
    };
    let tokens = claims.iter().map(|claim| claim.token).collect::<Vec<_>>();
    let turn = context.and_then(|context| domain_control.lock().begin_cleanup_turn(child, context));
    let result = if let Some(turn) = turn {
        let result = evaluate_effect_cleanup(isolate, child, &tokens, "promise-effects.mjs")
            .await
            .and_then(|()| take_effect_outcomes(isolate).context("child Effect outcomes missing"));
        if complete_actor_turn(domain_control, isolate, turn) {
            Err(anyhow::anyhow!(V8ActorError::Interrupted {
                phase: "cleanup"
            }))
        } else {
            result
        }
    } else {
        Err(anyhow::anyhow!(V8ActorError::Unavailable))
    };
    for (index, claim) in claims.into_iter().enumerate() {
        let outcome = match &result {
            Ok(outcomes) => match outcomes.get(index) {
                Some(outcome) if !outcome.failed => Ok(()),
                Some(outcome) => Err(crate::ChildApplyError(outcome.diagnostic.clone())),
                None => Err(crate::ChildApplyError(
                    "child Effect outcome missing".into(),
                )),
            },
            Err(error) => Err(crate::ChildApplyError(error.to_string())),
        };
        let _ = claim.outcome.send(outcome);
    }
}

async fn evaluate_effect_cleanup(
    isolate: &mut JsRuntime,
    instance: u64,
    tokens: &[u32],
    fixture_name: &str,
) -> anyhow::Result<()> {
    let fixture_root = std::env::var_os("CORDIS_DSH_EFFECT_FIXTURE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios")
        });
    let fixture = ModuleSpecifier::from_file_path(fixture_root.join(fixture_name))
        .map_err(|_| anyhow::anyhow!("Effect fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-effect-cleanup-{instance}-{}.mjs",
        tokens.first().copied().unwrap_or_default()
    ))?;
    let source = format!(
        r#"import {{ snapshot }} from {};
const ops = globalThis.__cordisOps;
const tokens = {};
try {{
  const pending = tokens.map((token) => {{
    const effect = ops.op_effect_callback_take(token);
    try {{
      return Promise.resolve(Reflect.apply(effect, undefined, []));
    }} catch (error) {{
      return Promise.reject(error);
    }}
  }});
  const outcomes = await Promise.all(pending.map((promise) => promise.then(
    () => ({{ failed: false, diagnostic: '' }}),
    (error) => ({{
      failed: true,
      diagnostic: String(error?.message ?? error),
    }}),
  )));
  ops.op_record_effect_outcomes(outcomes);
}} finally {{
  ops.op_record_trace(snapshot());
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(tokens)?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load Effect cleanup module")?;
    evaluate_loaded_module(isolate, module, "Effect cleanup").await
}

fn empty_evaluation() -> crate::FixtureEvaluation {
    crate::FixtureEvaluation {
        trace: Value::Null,
        counters: crate::LeakCounters {
            created_runtimes: 0,
            live_runtimes: 0,
            peak_live_runtimes: 0,
            live_context_handles: 0,
            live_js_callbacks: None,
            live_resources: None,
        },
        live_dispatch_sessions: 0,
        live_event_callbacks: 0,
        live_event_registrations: 0,
        live_next_tokens: 0,
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    }
}

async fn evaluate_guest_throw(isolate: &mut JsRuntime, instance: u64) -> anyhow::Result<()> {
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-guest-throw-{instance}.mjs"))?;
    let module = isolate
        .load_side_es_module_from_code(&specifier, GUEST_THROW_SOURCE.to_owned())
        .await
        .context("load controlled guest failure module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run controlled guest failure task")?;
    evaluated
        .await
        .context("evaluate controlled guest failure task")?;
    Ok(())
}

async fn evaluate_event_modes(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(isolate, instance, "event-mode", "event-modes.mjs", "run").await
}

async fn evaluate_event_errors(
    isolate: &mut JsRuntime,
    instance: u64,
    export_name: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "event-errors",
        "event-errors.mjs",
        export_name,
    )
    .await
}

async fn evaluate_named_fixture(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
    fixture_name: &str,
    export_name: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = ModuleSpecifier::from_file_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios")
            .join(fixture_name),
    )
    .map_err(|_| anyhow::anyhow!("{label} fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!("file:///cordis-v8-{label}-{instance}.mjs"))?;
    let source = format!(
        "import {{ {export_name} }} from {};\nglobalThis.__cordisOps.op_record_trace(await {export_name}());\n",
        serde_json::to_string(fixture.as_str())?,
    );
    evaluate_fixture_source(isolate, label, specifier, source).await
}

async fn evaluate_fixture_source(
    isolate: &mut JsRuntime,
    label: &str,
    specifier: ModuleSpecifier,
    source: String,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load {label} differential module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run {label} differential task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate {label} differential task"))?;

    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::DomainState>();
    let trace = domain
        .trace
        .take()
        .with_context(|| format!("{label} fixture did not publish a trace"))?;
    Ok(crate::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    })
}

async fn evaluate_bail(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(isolate, instance, "bail", "bail-waterfall.mjs", "runBail").await
}

async fn evaluate_waterfall(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "waterfall",
        "bail-waterfall.mjs",
        "runWaterfall",
    )
    .await
}

async fn evaluate_waterfall_failure(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "waterfall-failure",
        "bail-waterfall.mjs",
        "runWaterfallFailure",
    )
    .await
}

async fn evaluate_listener_routing(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "listener-routing",
        "listener-routing.mjs",
        "run",
    )
    .await
}

async fn evaluate_listener_routing_failure(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "listener-routing-failure",
        "listener-routing.mjs",
        "runFailure",
    )
    .await
}

#[cfg(feature = "test-support")]
async fn evaluate_listener_routing_send_failure(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let label = "listener-routing-send-failure";
    let specifier = ModuleSpecifier::parse(&format!("file:///cordis-v8-{label}-{instance}.mjs"))?;
    let evaluation = evaluate_fixture_source(
        isolate,
        label,
        specifier,
        r#"
import { Context } from 'cordis'
import { abandonOnceOutcomeForTest } from 'cordis:host'
const root = new Context()
const failures = []
for (const [kind, event, mode] of [
  ['responder', 't042/listener-routing', 'listener-emit'],
  ['around', 't043/mutation-waterfall', 'mutation-waterfall'],
]) {
  root.once(event, () => { throw new Error('abandoned listener ran') })
  try {
    abandonOnceOutcomeForTest(root, mode)
  } catch (error) {
    failures.push({
      kind,
      name: error.name,
      message: error.message,
      errorPrototype: Object.getPrototypeOf(error) === Error.prototype,
    })
  }
  if (kind === 'responder') {
    root.emit(event)
  } else if (root.waterfall(event, () => 'tail') !== 'tail') {
    throw new Error('once Around registration still intercepts dispatch')
  }
}
globalThis.__cordisOps.op_record_trace(failures)
"#
        .into(),
    )
    .await?;
    let state = isolate.op_state();
    let state = state.borrow();
    let domain = state.borrow::<crate::DomainState>();
    anyhow::ensure!(
        evaluation.live_dispatch_sessions == 0
            && evaluation.live_event_callbacks == 0
            && evaluation.live_event_registrations == 0
            && domain.pending_invocations.is_empty(),
        "closed once response channels left event metadata before fixture cleanup"
    );
    Ok(evaluation)
}

async fn evaluate_nested_mutation(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "nested-mutation",
        "nested-mutation.mjs",
        "run",
    )
    .await
}

async fn evaluate_nested_mutation_failure(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        "nested-mutation-failure",
        "nested-mutation.mjs",
        "runFailure",
    )
    .await
}

async fn evaluate_around_next(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(isolate, instance, "around-next", "around-next.mjs", "run").await
}

async fn evaluate_around_next_failure(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
    export_name: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_named_fixture(
        isolate,
        instance,
        &format!("around-next-{label}"),
        "around-next.mjs",
        export_name,
    )
    .await
}

async fn evaluate_infinite_loop(
    isolate: &mut JsRuntime,
    instance: u64,
    checkpoint: Option<&V8ActorBarrier>,
    sync_listener: bool,
) -> anyhow::Result<()> {
    if let Some(checkpoint) = checkpoint {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::DomainState>()
            .t109_guest_checkpoint = Some(checkpoint.clone());
    }
    let specifier = ModuleSpecifier::parse(&format!("file:///cordis-v8-infinite-{instance}.mjs"))?;
    let source = if sync_listener {
        r#"import { Context } from 'cordis';
const ctx = new Context();
ctx.on('t040/event-modes', () => {
  globalThis.__cordisOps.op_t109_guest_checkpoint();
  while (true) {}
});
ctx.emit('t040/event-modes');
throw new Error('synchronous listener returned');"#
    } else if checkpoint.is_some() {
        "globalThis.__cordisOps.op_t109_guest_checkpoint(); while (true) {}"
    } else {
        "while (true) {}"
    };
    let module = isolate
        .load_side_es_module_from_code(&specifier, source.to_owned())
        .await
        .context("load controlled infinite guest module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run controlled infinite guest task")?;
    evaluated
        .await
        .context("evaluate controlled infinite guest task")?;
    Ok(())
}

async fn evaluate_function_plugin(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/function-plugin.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("function Plugin fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-function-plugin-activate-{instance}.mjs"
    ))?;
    let config = if fail {
        "failureConfig"
    } else {
        "successConfig"
    };
    let source = format!(
        r#"import plugin, {{ successConfig, failureConfig, takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const context = ops.op_host_context_factory()(foreign);
try {{
  const effect = await Reflect.apply(plugin, undefined, [context, {config}]);
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('function Plugin must return an Effect or undefined');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('function Plugin effect already exists');
  }}
  ops.op_record_trace(takeCheckpoint());
}} catch (error) {{
  const trace = takeCheckpoint();
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_function_plugin_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/function-plugin.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("function Plugin fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-function-plugin-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeCheckpoint());
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load function Plugin dispose module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run function Plugin dispose task")?;
    evaluated
        .await
        .context("evaluate function Plugin dispose task")?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

static NEXT_PACKAGE_PREPARE_PROBE: AtomicU64 = AtomicU64::new(0);

fn literal_inject_package_entry(
    package: &cordis_package::PreparedPackage,
) -> Result<&cordis_package::PackagePath, String> {
    if package.exports().is_declared() {
        let root = package
            .exports()
            .root()
            .ok_or_else(|| "package exports does not declare root '.'".to_owned())?;
        return select_literal_inject_export(root);
    }
    package
        .main_entry()
        .ok_or_else(|| "package has neither root exports nor main/module entry".to_owned())
}

fn select_literal_inject_export(
    target: &cordis_package::ExportTarget,
) -> Result<&cordis_package::PackagePath, String> {
    match target {
        cordis_package::ExportTarget::Path(path) => Ok(path),
        cordis_package::ExportTarget::Blocked => Err("package root export is blocked".to_owned()),
        cordis_package::ExportTarget::Conditions(branches) => branches
            .iter()
            .find(|branch| matches!(branch.name(), "import" | "default"))
            .ok_or_else(|| {
                "package root export has no supported import/default condition".to_owned()
            })
            .and_then(|branch| select_literal_inject_export(branch.target())),
        cordis_package::ExportTarget::Alternatives(targets) => {
            let mut diagnostic = "package root export alternatives did not match".to_owned();
            for target in targets {
                match select_literal_inject_export(target) {
                    Ok(path) => return Ok(path),
                    Err(error) => diagnostic = error,
                }
            }
            Err(diagnostic)
        }
        _ => Err("unsupported package root export target".to_owned()),
    }
}

async fn evaluate_loaded_module(
    isolate: &mut JsRuntime,
    module: deno_core::ModuleId,
    phase: &str,
) -> anyhow::Result<()> {
    let mut evaluated = std::pin::pin!(isolate.mod_evaluate(module));
    futures::future::poll_fn(|cx| {
        let event_loop = isolate.poll_event_loop(cx, Default::default());
        if let Poll::Ready(Err(error)) = event_loop {
            return Poll::Ready(Err(anyhow::Error::new(error)));
        }
        if let Poll::Ready(result) = evaluated.as_mut().poll(cx) {
            return Poll::Ready(result.map_err(anyhow::Error::new));
        }
        match event_loop {
            Poll::Ready(Ok(())) => Poll::Ready(Err(anyhow::anyhow!(
                "module promise remained pending after event-loop quiescence"
            ))),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => unreachable!("handled above"),
        }
    })
    .await
    .with_context(|| format!("evaluate {phase} task"))?;
    Ok(())
}

fn package_config_source(package: &V8PackageModulePlugin) -> anyhow::Result<(String, String)> {
    let Some(adapter) = &package.config_source_adapter else {
        return Ok((String::new(), "return sourceConfig;".to_owned()));
    };
    let mut imports = format!(
        "import * as __cordisConfigInterpolator from {};",
        serde_json::to_string(&adapter.module)?,
    );
    let mut bindings = String::new();
    for (index, binding) in adapter.scope_bindings.iter().enumerate() {
        imports.push_str(&format!(
            "\nimport * as __cordisConfigBinding{index} from {};",
            serde_json::to_string(&binding.module)?,
        ));
        bindings.push_str(&format!(
            "Object.defineProperty(scope, {}, {{ value: __cordisConfigBinding{index}[{}], enumerable: true }});\n",
            serde_json::to_string(&binding.name)?,
            serde_json::to_string(&binding.export)?,
        ));
    }
    let resolution = format!(
        r#"const scope = Object.create(ctx);
{bindings}
const sourceKey = {};
const targetKey = {};
const restore = (value) => {{
  if (!value || typeof value !== 'object') return value;
  if (!Array.isArray(value) && Object.keys(value).length === 1 && typeof value[sourceKey] === 'string') {{
    return {{ [targetKey]: value[sourceKey] }};
  }}
  if (Array.isArray(value)) return value.map(restore);
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, restore(item)]));
}};
const interpolate = __cordisConfigInterpolator[{}];
if (typeof interpolate !== 'function') throw new TypeError('configuration interpolator export is not a function');
return interpolate(scope, restore(sourceConfig));"#,
        serde_json::to_string(&adapter.source_key)?,
        serde_json::to_string(&adapter.target_key)?,
        serde_json::to_string(&adapter.export)?,
    );
    Ok((imports, resolution))
}

async fn evaluate_package_component_metadata(
    isolate: &mut JsRuntime,
    package: &V8PackageModulePlugin,
    node_package_resolver: Option<&crate::node_host::PackageResolver>,
) -> anyhow::Result<PackageMetadata> {
    let entry = if let Some(resolver) = node_package_resolver {
        let entry = resolver
            .resolve_package_entry(&package.filesystem_root()?, package.filesystem_subpath()?)?;
        let module = isolate.load_side_es_module(&entry.specifier).await?;
        evaluate_loaded_module(isolate, module, "package component entry").await?;
        entry.specifier
    } else if let Some(graph) = package.graph() {
        crate::install_package_graph(Some(graph.clone()))?;
        let specifier = graph.entry_specifier();
        let result = async {
            let module = isolate.load_side_es_module(&specifier).await?;
            evaluate_loaded_module(isolate, module, "package component entry").await
        }
        .await;
        crate::uninstall_package_graph(graph);
        result?;
        specifier
    } else {
        crate::install_package_graph(None)?;
        let (package_root, manifest, entry_source) = package
            .inline()
            .ok_or_else(|| anyhow::anyhow!("prepared package graph was not installed"))?;
        let manifest = cordis_package::PackageReader::new().read(manifest)?;
        let selected = literal_inject_package_entry(&manifest).map_err(anyhow::Error::msg)?;
        let specifier = ModuleSpecifier::parse(package_root)?.join(selected.as_str())?;
        let module = isolate
            .load_side_es_module_from_code(&specifier, entry_source.to_owned())
            .await?;
        evaluate_loaded_module(isolate, module, "package component entry").await?;
        specifier
    };
    let probe = ModuleSpecifier::parse(&format!(
        "file:///cordis-package-prepare-{}.mjs",
        NEXT_PACKAGE_PREPARE_PROBE.fetch_add(1, Ordering::Relaxed)
    ))?;
    let source = format!(
        r#"import * as namespace from {};
const component = 'default' in namespace ? namespace.default : namespace;
const callback = typeof component === 'function' ? component : component?.apply;
if (typeof callback !== 'function') throw new TypeError('invalid component, expected function/class/object apply');
function resolveInject(value, result = Object.create(null)) {{
  if (!value) return result;
  if (Array.isArray(value)) {{ for (const name of value) result[name] = true; return result; }}
  if (typeof value === 'object') {{ resolveInject(Object.getPrototypeOf(value), result); for (const name of Object.keys(value)) result[name] = true; }}
  return result;
}}
const names = Object.keys(resolveInject(component.inject));
const metadata = {{ names }};
if ({}) {{
  const GeneratorFunction = function* () {{}}.constructor;
  const AsyncGeneratorFunction = async function* () {{}}.constructor;
  metadata.shape = callback !== component ? 'object'
    : component.prototype && !(component instanceof GeneratorFunction) && !(component instanceof AsyncGeneratorFunction)
      ? 'constructor' : 'function';
  metadata.name = typeof component.name === 'string' && component.name || null;
  metadata.hasConfig = Reflect.has(component, 'Config');
}}
globalThis.__cordisOps.op_record_trace(metadata);"#,
        serde_json::to_string(entry.as_str())?,
        cfg!(feature = "test-support"),
    );
    let module = isolate
        .load_side_es_module_from_code(&probe, source)
        .await?;
    evaluate_loaded_module(isolate, module, "package component metadata probe").await?;
    let value = take_recorded_trace(isolate).context("component metadata probe did not report")?;
    let names: Vec<String> = serde_json::from_value(value["names"].clone())?;
    Ok(PackageMetadata {
        inject: names.into_iter().fold(InjectSpec::none(), |inject, name| {
            inject.require_executor_local(ServiceName::new(name), crate::service_contract())
        }),
        #[cfg(feature = "test-support")]
        name: value["name"].as_str().map(str::to_owned),
        #[cfg(feature = "test-support")]
        shape: match value["shape"].as_str() {
            Some("object") => V8ComponentShape::ObjectApply,
            Some("constructor") => V8ComponentShape::Constructor,
            Some("function") => V8ComponentShape::Function,
            _ => anyhow::bail!("unexpected component shape"),
        },
        #[cfg(feature = "test-support")]
        has_config: value["hasConfig"]
            .as_bool()
            .context("missing Config presence")?,
    })
}

type PackageActivationFuture = futures::future::LocalBoxFuture<
    'static,
    Result<v8::Global<v8::Value>, Box<deno_core::error::JsError>>,
>;

struct PendingPackageActivation {
    evaluation: PackageActivationFuture,
    cancel: v8::Global<v8::Function>,
    closing: futures::future::LocalBoxFuture<'static, ()>,
    turn: u64,
    barrier: Option<V8ActorBarrier>,
    reply: oneshot::Sender<Result<(), V8ActorError>>,
}

async fn evaluate_package_module_plugin(
    isolate: &mut JsRuntime,
    instance: u64,
    package: &V8PackageModulePlugin,
    resolver: Option<&crate::node_host::PackageResolver>,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let (evaluation, cancel) =
        start_package_activation(isolate, instance, package, resolver).await?;
    let result = isolate
        .with_event_loop_promise(evaluation, Default::default())
        .await
        .map(|_| ())
        .context("evaluate package activation task");
    if result.is_err() {
        drop(isolate.call(&cancel));
    }
    finish_package_activation(isolate, instance, package, result)
}

async fn start_package_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    package_plugin: &V8PackageModulePlugin,
    node_package_resolver: Option<&crate::node_host::PackageResolver>,
) -> anyhow::Result<(PackageActivationFuture, v8::Global<v8::Function>)> {
    let config = package_plugin
        .config
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?
        .unwrap_or_else(|| "undefined".to_owned());
    let environment_base_url = package_plugin.environment_base_url.clone();
    let loader_occurrence_id = package_plugin.loader_occurrence_id.clone();
    let loader_occurrence_inject = package_plugin.loader_occurrence_inject.clone();
    let (config_imports, config_resolution) = package_config_source(package_plugin)?;
    let (entry_specifier, package_name, entry_name, entry_module) =
        if let Some(resolver) = node_package_resolver {
            let entry = resolver.resolve_package_entry(
                &package_plugin.filesystem_root()?,
                package_plugin.filesystem_subpath()?,
            )?;
            let module = isolate
                .load_side_es_module(&entry.specifier)
                .await
                .context("load Node package entry")?;
            (
                entry.specifier,
                entry.package_name,
                entry.package_entry,
                module,
            )
        } else if let Some(graph) = package_plugin.graph() {
            crate::install_package_graph(Some(graph.clone()))?;
            let specifier = graph.entry_specifier();
            let module = isolate
                .load_side_es_module(&specifier)
                .await
                .context("load prepared package graph")?;
            (
                specifier,
                graph.entry_package().to_owned(),
                "prepared-graph".to_owned(),
                module,
            )
        } else {
            let (package_root, manifest, entry_source) = package_plugin
                .inline()
                .ok_or_else(|| anyhow::anyhow!("prepared package graph was not installed"))?;
            let package = cordis_package::PackageReader::new().read(manifest)?;
            let entry = literal_inject_package_entry(&package).map_err(anyhow::Error::msg)?;
            let specifier = ModuleSpecifier::parse(package_root)?.join(entry.as_str())?;
            let module = isolate
                .load_side_es_module_from_code(&specifier, entry_source.to_owned())
                .await
                .context("load unchanged package module entry")?;
            (
                specifier,
                package.name().to_owned(),
                entry.as_str().to_owned(),
                module,
            )
        };
    evaluate_loaded_module(isolate, entry_module, "package entry module").await?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-package-module-plugin-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import * as plugin from {};
	{}
	import {{ ValidationError }} from 'cordis';
let cancelled = false;
const retirement = Promise.withResolvers();
export function cancel() {{
  cancelled = true;
  retirement.resolve();
}}
export async function activate() {{
	try {{
	const packageName = {};
const ctx = globalThis.__cordisOps.op_host_context_factory()(BigInt({instance}), undefined, {{ baseUrl: {} }});
const component = 'default' in plugin ? plugin.default : plugin;
const apply = typeof component === 'function' ? component : component?.apply;
const inject = component?.inject ?? [];
	const name = typeof component?.name === 'string' && component.name ? component.name : packageName;
	if (typeof apply !== 'function') throw new TypeError('unsupported normalized package component');
if (Array.isArray(inject)) {{
  for (const service of inject) ctx.fiber.inject[service] ??= null;
}} else {{
  for (const service in inject) ctx.fiber.inject[service] = inject[service] ?? null;
}}
for (const service of Array.isArray(inject) ? inject : Object.keys(inject)) if (!(service in ctx)) throw new Error(`required ${{service}} Service did not resolve through core`);
const GeneratorFunction = function* () {{}}.constructor;
const AsyncGeneratorFunction = async function* () {{}}.constructor;
const constructor = typeof component === 'function' && component.prototype && !(component instanceof GeneratorFunction) && !(component instanceof AsyncGeneratorFunction);
let disposer;
const sourceConfig = {};
const loaderOccurrenceId = {};
const loaderOccurrenceInject = {};
if (loaderOccurrenceId !== null) {{
  const loaderOptions = Object.freeze({{
    id: loaderOccurrenceId,
    name: packageName,
    ...(loaderOccurrenceInject.length ? {{ inject: loaderOccurrenceInject }} : {{}}),
    ...(sourceConfig === undefined ? {{}} : {{ config: sourceConfig }}),
  }});
  globalThis.__cordisLoaderOccurrenceBegin?.(loaderOccurrenceId, Object.freeze({{
    instance: BigInt({instance}),
    ctx,
    options: loaderOptions,
  }}));
}}
const resolvedConfig = (() => {{
  {}
}})();
const resolveConfig = (schema, input) => {{
  const runtime = {{ Config: schema }};
  if (!runtime.Config) return input;
  const result = runtime.Config['~standard'].validate(input);
  if ('then' in result) throw new TypeError('Async config validation is not supported');
  if (result.issues) throw new ValidationError(result.issues);
  return result.value;
}};
const initialize = () => {{
if (constructor) {{
  const config = resolveConfig(component.Config, resolvedConfig);
  ctx.fiber.config = resolvedConfig;
  ctx.fiber.effectiveConfig = config;
  ctx.fiber.runtime = Object.freeze({{ name, callback: component, target: component, Config: component.Config }});
  const value = new component(ctx, config);
  for (const hook of value?.[Symbol.for('cordis.initHooks')] ?? []) hook();
  disposer = value?.[Symbol.for('cordis.init')]?.();
}} else {{
  const config = resolveConfig(component?.Config, resolvedConfig);
  ctx.fiber.config = resolvedConfig;
  ctx.fiber.effectiveConfig = config;
  ctx.fiber.runtime = Object.freeze({{ name, callback: apply, target: component, Config: component?.Config }});
  disposer = apply(ctx, config);
}}
  return disposer;
}};
const timerOwnership = globalThis.__cordisTimerOwnership;
let registeredDisposer;
const registerDisposer = () => {{
  disposer = initialize();
  // Core joins the Effect on close. Release its apply wait if this exact
  // generation retires while the guest promise is still pending.
  const cleanup = timerOwnership && disposer !== null && typeof disposer === 'object' && 'then' in disposer
    ? Promise.race([disposer, retirement.promise])
    : disposer;
  registeredDisposer = ctx.effect(() => cleanup, `${{name}}.cleanup`);
  return registeredDisposer;
}};
if (timerOwnership) {{
  await timerOwnership.activate(BigInt({instance}), registerDisposer);
}} else {{
  await registerDisposer();
}}
if (cancelled) return;
if (loaderOccurrenceId !== null) {{
  const loaderOptions = Object.freeze({{
    id: loaderOccurrenceId,
    name: packageName,
    ...(loaderOccurrenceInject.length ? {{ inject: loaderOccurrenceInject }} : {{}}),
    ...(sourceConfig === undefined ? {{}} : {{ config: sourceConfig }}),
  }});
  const occurrence = Object.freeze({{
    instance: BigInt({instance}),
    ctx,
    options: loaderOptions,
  }});
  globalThis.__cordisLoaderOccurrenceCommit?.(loaderOccurrenceId, occurrence);
}}
globalThis.__cordisPackageModuleDisposers ??= new Map();
globalThis.__cordisPackageModuleDisposers.set(BigInt({instance}), registeredDisposer);
const serviceTrace = globalThis.__cordisPackageServiceProbe ? await globalThis.__cordisPackageServiceProbe() : {{}};
if (cancelled) return;
globalThis.__cordisOps.op_record_correlated_trace(BigInt({instance}), {{
  name, inject,
	  package: packageName,
	  packageEntry: {},
  moduleEvaluated: true,
  applied: true,
  capabilities: {{
    timers: typeof setTimeout === 'function',
    microtasks: typeof queueMicrotask === 'function',
    url: typeof URL === 'function' && typeof URLSearchParams === 'function',
    abort: typeof AbortController === 'function' && typeof AbortSignal === 'function',
    ...(typeof ReadableStream === 'function' ? {{
      streams: true,
      blob: typeof Blob === 'function' && typeof File === 'function',
      fetchData: typeof FormData === 'function' && typeof Headers === 'function' && typeof Request === 'function' && typeof Response === 'function',
      fetch: typeof fetch === 'function',
    }} : {{}}),
  }},
  ...serviceTrace,
}});
}} catch (error) {{
  if (cancelled) return;
  globalThis.__cordisOps.op_record_correlated_trace(BigInt({instance}), {{
    __cordisPackageActivationError: {{
      name: error?.name,
      message: error?.message ?? String(error),
      stack: error?.stack,
    }},
  }});
}}
}}
"#,
        serde_json::to_string(entry_specifier.as_str())?,
        config_imports,
        serde_json::to_string(&package_name)?,
        serde_json::to_string(
            environment_base_url
                .as_deref()
                .unwrap_or(entry_specifier.as_str()),
        )?,
        config,
        serde_json::to_string(&loader_occurrence_id)?,
        serde_json::to_string(&loader_occurrence_inject)?,
        config_resolution,
        serde_json::to_string(&entry_name)?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load function Plugin package-module-plugin module")?;
    evaluate_loaded_module(isolate, module, "package activation wrapper").await?;
    let namespace = isolate.get_module_namespace(module)?;
    let (activate, cancel) = {
        deno_core::scope!(scope, isolate);
        let namespace = v8::Local::new(scope, namespace);
        let function = |scope: &mut v8::PinScope<'_, '_>, name| {
            let key = v8::String::new(scope, name).expect("package wrapper export name");
            let value = namespace
                .get(scope, key.into())
                .context("read package wrapper export")?;
            let function = v8::Local::<v8::Function>::try_from(value)
                .context("package wrapper export is not a function")?;
            Ok::<_, anyhow::Error>(v8::Global::new(scope, function))
        };
        (function(scope, "activate")?, function(scope, "cancel")?)
    };
    Ok((Box::pin(isolate.call(&activate)), cancel))
}

fn finish_package_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    package: &V8PackageModulePlugin,
    result: anyhow::Result<()>,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let trace = crate::take_correlated_trace(isolate, instance);
    let result = result.and_then(|()| {
        let trace = trace.context("package activation did not publish its trace")?;
        if let Some(error) = trace.get("__cordisPackageActivationError") {
            anyhow::bail!("{error}");
        }
        Ok(function_plugin_evaluation(isolate, trace))
    });
    if result.is_err() && package.loader_occurrence_id.is_some() {
        isolate.execute_script(
            "cordis:loader-occurrence-abort",
            format!("globalThis.__cordisLoaderOccurrenceAbort?.(BigInt({instance}));"),
        )?;
    }
    result
}

async fn evaluate_package_module_plugin_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    isolate.execute_script(
        "cordis:package-module-close-preflight",
        format!(
            r#"(() => {{
  const disposers = globalThis.__cordisPackageModuleDisposers;
  const key = BigInt({instance});
  if (typeof disposers?.get(key) === 'function') return;
  disposers?.delete(key);
  globalThis.__cordisLoaderOccurrenceRemove?.(key);
  globalThis.__cordisOps.op_record_trace({{ packageModuleClosed: true, asyncDisposerAwaited: false }});
}})();"#,
        ),
    )?;
    if let Some(trace) = take_recorded_trace(isolate) {
        return Ok(function_plugin_evaluation(isolate, trace));
    }
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-literal-inject-package-close-{instance}.mjs"
    ))?;
    let source = format!(
        r#"const disposers = globalThis.__cordisPackageModuleDisposers;
const key = BigInt({instance});
const disposer = disposers?.get(key);
try {{
  if (typeof disposer === 'function') {{
    await disposer();
  }}
  globalThis.__cordisOps.op_record_trace({{ packageModuleClosed: true, asyncDisposerAwaited: typeof disposer === 'function' }});
}} finally {{
  disposers?.delete(key);
  globalThis.__cordisLoaderOccurrenceRemove?.(key);
}}
"#,
    );
    evaluate_package_operation_until_settled(isolate, specifier, source, "package-module-close")
        .await
}

async fn evaluate_loader_catalog_provider(
    isolate: &mut JsRuntime,
    instance: u64,
    entries: &[V8LoaderCatalogEntry],
    environment: &serde_json::Map<String, serde_json::Value>,
    managed: Option<V8ManagedLoaderBridge>,
    builtins: &[V8LoaderBuiltinEntry],
    package_service: Option<&Value>,
) -> anyhow::Result<crate::FixtureEvaluation> {
    crate::install_managed_loader_bridge(isolate, managed);
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-loader-catalog-provider-{instance}.mjs"
    ))?;
    let mut source = format!(
        r#"import {{ Context }} from 'cordis';
const environment = Object.freeze({});
const ctx = globalThis.__cordisOps.op_host_context_factory()(BigInt({instance}), undefined, {{
  baseUrl: {}[0]?.base_url ?? import.meta.url,
}});
const profiles = globalThis.__cordisLoaderProfiles ??= new Map();
const liveOccurrences = globalThis.__cordisLoaderLiveOccurrences ??= new Map();
const pendingOwners = globalThis.__cordisLoaderPendingOwners ??= new Map();
const profileKey = BigInt({instance});
const profile = {{
  active: false,
  disposed: false,
  revision: 0,
  pending: new Map(),
  occurrences: new Map([...liveOccurrences.values()].map(value => [value.id, value.occurrence])),
  settlementScheduled: false,
  waiters: new Set(),
}};
profiles.set(profileKey, profile);
globalThis.__cordisLoaderProfileRetire = (key) => {{
  const owner = profiles.get(key);
  if (!owner) return;
  owner.disposed = true;
  profiles.delete(key);
  for (const occurrence of owner.pending.keys()) pendingOwners.delete(occurrence);
  owner.pending.clear();
  owner.occurrences.clear();
  const error = new Error('loader generation was disposed while awaiting settlement');
  owner.bootstrap?.reject(error);
  for (const waiter of owner.waiters) waiter.reject(error);
  owner.waiters.clear();
}};
const settle = (owner) => {{
  if (owner.disposed || owner.waiters.size === 0 || owner.settlementScheduled) return;
  owner.settlementScheduled = true;
  queueMicrotask(() => {{
    owner.settlementScheduled = false;
    if (owner.disposed || owner.waiters.size === 0 || owner.pending.size !== 0) return;
    const revision = owner.revision;
    queueMicrotask(() => {{
      if (owner.disposed || owner.waiters.size === 0) return;
      if (owner.pending.size !== 0 || owner.revision !== revision) {{
        settle(owner);
        return;
      }}
      for (const waiter of owner.waiters) waiter.resolve();
      owner.waiters.clear();
    }});
  }});
}};
const selectedProfile = () => {{
  const owned = [...profiles].filter(([, candidate]) => !candidate.disposed);
  return owned.length === 1 ? owned[0] : undefined;
}};
globalThis.__cordisLoaderOccurrenceBegin = (id, occurrence) => {{
  const selected = selectedProfile();
  if (!selected) return;
  const [ownerKey, owner] = selected;
  const projected = Object.freeze({{
    ...occurrence,
    fiber: occurrence.ctx.fiber,
  }});
  owner.pending.set(occurrence.instance, {{ id, occurrence: projected }});
  pendingOwners.set(occurrence.instance, ownerKey);
  owner.revision += 1;
  const entry = catalog.find(entry => entry.id === id);
  if (entry) {{
    const next = {{ ...(projected.options ?? {{}}), id: entry.options.id, name: entry.options.name, disabled: entry.options.disabled }};
    for (const key of Reflect.ownKeys(entry.options)) delete entry.options[key];
    Object.assign(entry.options, next);
    projected.fiber.parent = entry.ctx;
    projected.fiber.entry = entry;
    const inject = entry.options.inject ?? {{}};
    if (Array.isArray(inject)) {{
      for (const name of inject) projected.fiber.inject[name] = null;
    }} else {{
      for (const name in inject) projected.fiber.inject[name] = inject[name] ?? null;
    }}
  }}
  ctx.emit('internal/plugin', projected.fiber);
  settle(owner);
}};
globalThis.__cordisLoaderOccurrenceCommit = (id, occurrence) => {{
  const ownerKey = pendingOwners.get(occurrence.instance);
  const owner = profiles.get(ownerKey);
  const pending = owner?.pending.get(occurrence.instance);
  if (!owner || !pending || !owner.pending.delete(occurrence.instance)) return;
  pendingOwners.delete(occurrence.instance);
  const committed = Object.freeze({{
    ...pending.occurrence,
    options: occurrence.options,
  }});
  liveOccurrences.set(occurrence.instance, {{ id, occurrence: committed }});
  owner.occurrences.set(id, committed);
  owner.revision += 1;
  settle(owner);
}};
globalThis.__cordisLoaderOccurrenceAbort = (occurrenceInstance) => {{
  const ownerKey = pendingOwners.get(occurrenceInstance);
  const owner = profiles.get(ownerKey);
  pendingOwners.delete(occurrenceInstance);
  if (!owner) return;
  if (owner.pending.delete(occurrenceInstance)) owner.revision += 1;
  settle(owner);
}};
globalThis.__cordisLoaderOccurrenceRemove = (occurrenceInstance) => {{
  pendingOwners.delete(occurrenceInstance);
  liveOccurrences.delete(occurrenceInstance);
  for (const owner of profiles.values()) {{
    const changed = owner.pending.delete(occurrenceInstance);
    let removed = changed;
    for (const [id, occurrence] of owner.occurrences) {{
      if (occurrence.instance !== occurrenceInstance) continue;
      owner.occurrences.delete(id);
      removed = true;
    }}
    if (removed) owner.revision += 1;
    settle(owner);
  }}
}};
const rootEntries = new Map();
const rootStore = Object.create(null);
const entryKey = Symbol.for('cordis.entry');
const treeContext = ctx.extend({{ baseUrl: {}[0]?.base_url ?? import.meta.url }});
const managedTree = {{ ctx: treeContext, store: rootStore }};
const managedGroup = {{ ctx: treeContext, tree: managedTree, data: [] }};
const managedMode = globalThis.__cordisOps.op_loader_managed_enabled();
const withManagedLiveUpdate = async (id, config, update) => {{
  const token = await globalThis.__cordisOps.op_loader_managed_begin_update(id, config);
  try {{
    await update();
  }} catch (error) {{
    globalThis.__cordisOps.op_loader_managed_abort_update(token);
    throw error;
  }}
  globalThis.__cordisOps.op_loader_managed_finish_update(token);
}};
const packageResolutionBaseUrl = treeContext.baseUrl;
const loader = {{ ctx }};
// The facade owns the same Entry lifecycle boundary as Loader's built-in
// isolate hook. Entry contexts receive inherited maps at construction and
// resolve declared realms immediately before their Fiber is admitted.
const localRealms = new WeakMap();
const labeledRealms = new Map();
ctx.on('internal/plugin', (fiber) => {{
  const entry = fiber.parent[entryKey];
  if (entry && !fiber.entry) fiber.entry = entry;
}});
ctx.on('loader/entry-init', (entry) => {{
  entry.ctx[Context.isolate] = Object.create(entry.ctx[Context.isolate]);
  entry.ctx[Context.intercept] = Object.create(entry.ctx[Context.intercept]);
  const patchContext = entry._patchContext.bind(entry);
  entry._patchContext = async (diff) => {{
    const parentIsolate = entry.parent.ctx[Context.isolate];
    const isolate = entry.ctx[Context.isolate];
    Object.setPrototypeOf(isolate, parentIsolate);
    for (const name of Object.keys(isolate)) delete isolate[name];
    for (const [name, label] of Object.entries(entry.options.isolate ?? {{}})) {{
      if (!label) continue;
      let realm;
      if (label === true) {{
        realm = localRealms.get(entry);
        if (!realm) localRealms.set(entry, realm = Symbol(`${{name}}#${{entry.id}}`));
      }} else {{
        const key = `${{name}}@${{label}}`;
        realm = labeledRealms.get(key);
        if (!realm) labeledRealms.set(key, realm = Symbol(key));
      }}
      isolate[name] = realm;
    }}
    const intercept = entry.ctx[Context.intercept];
    Object.setPrototypeOf(intercept, entry.parent.ctx[Context.intercept]);
    for (const name of Object.keys(intercept)) delete intercept[name];
    Object.assign(intercept, entry.options.intercept ?? {{}});
    await patchContext(diff);
  }};
}});
// Matches the official Loader expression boundary: the raw expression stays
// on Entry.options and is evaluated against that Entry's Context.
const evaluateDisabled = new Function('ctx', 'expr', `with (ctx) {{ return eval(expr) }}`);
const committedConfigs = new Map();
const catalog = {}.map((seed) => {{
  const occurrence = profile.occurrences.get(seed.id);
  const options = {{
    id: seed.id,
    name: seed.name,
    disabled: seed.disabled,
    ...(occurrence?.options ?? {{}}),
  }};
  const entry = {{
  loader,
  ctx: undefined,
  moduleNamespace: undefined,
  parent: managedGroup,
  options,
  subgroup: undefined,
  subtree: undefined,
  _initTask: undefined,
  get id() {{ return this.options.id; }},
  get disabled() {{
    const value = this.options.disabled;
    const expression = value && typeof value === 'object'
      ? (value.__jsExpr ?? value.expression)
      : undefined;
    if (typeof expression !== 'string') return Boolean(value);
    return Boolean(evaluateDisabled(this.ctx, expression));
  }},
  get fiber() {{
    if (!profile.active || profile.disposed) return Object.freeze({{}});
    const occurrence = profile.occurrences.get(seed.id)
      ?? [...profile.pending.values()].find(candidate => candidate.id === seed.id)?.occurrence;
    return occurrence?.fiber;
  }},
  async update(change) {{
    if (!globalThis.__cordisOps.op_loader_managed_enabled()) {{
      throw new Error('Loader occurrence is not lifecycle-managed');
    }}
    const next = structuredClone(change?.config ?? {{}});
    await withManagedLiveUpdate(seed.id, next, () => this.fiber.update(next, true));
    const trace = {{ provider: 'loader-managed-fiber', operation: 'update', id: seed.id, noSave: true }};
    (globalThis.__cordisManagedLoaderUpdates ??= []).push(trace);
    globalThis.__cordisOps.op_record_trace(trace);
    committedConfigs.set(seed.id, structuredClone(next));
    entry.options.config = structuredClone(next);
  }},
  }};
  entry.ctx = treeContext.extend({{ [entryKey]: entry, baseUrl: seed.base_url }});
  rootStore[seed.id] = entry;
  rootEntries.set(seed.id, entry);
  managedGroup.data.push(options);
  return entry;
}});
managedTree.entries = function* entries() {{
  for (const entry of Object.values(this.store)) {{
    yield entry;
    if (entry.subtree?.entries) yield* entry.subtree.entries();
  }}
}};
const managedEntryBindings = new WeakMap();
const adoptionScopes = new WeakMap();
const unclaimedManagedEntries = new Set(catalog);
let managedProjectionClaimed = false;
let claimNextManagedProjection = false;
let bootstrapInclude;
ctx.on('loader/entry-init', (entry) => {{
  const update = entry.update.bind(entry);
  entry.update = async (...args) => {{
    const options = args[0];
    const id = options?.id ?? entry.options?.id;
    const owner = entry.parent?.tree?.ctx?.fiber?.entry;
    let managed = managedEntryBindings.get(entry);
    const adoptionScope = owner === undefined ? undefined : adoptionScopes.get(owner);
    if (managed === undefined && !entry.fiber) {{
      managed = adoptionScope?.get(id);
      if (!unclaimedManagedEntries.has(managed)) managed = undefined;
    }}
    if (managed !== undefined && !entry.fiber) {{
      adoptionScope.delete(id);
      unclaimedManagedEntries.delete(managed);
      managedEntryBindings.set(entry, managed);
      entry.options = options;
      entry.fiber = managed.fiber;
      if (entry.fiber) {{
        entry.fiber.parent = entry.ctx;
        entry.fiber.entry = entry;
      }}
      managed.managedAlias = true;
      return;
    }}
    if (managed === undefined || !entry.fiber) {{
      await update(...args);
      return;
    }}
    const next = structuredClone(
      Object.prototype.hasOwnProperty.call(options ?? {{}}, 'config')
        ? options?.config ?? {{}}
        : entry.options.config ?? {{}},
    );
    if (JSON.stringify(next) === JSON.stringify(managed.options.config ?? {{}})) {{
      await update(...args);
      return;
    }}
    await withManagedLiveUpdate(managed.id, next, () => update(...args));
    const trace = {{ provider: 'loader-managed-fiber', operation: 'update', id: managed.id, noSave: true }};
    (globalThis.__cordisManagedLoaderUpdates ??= []).push(trace);
    globalThis.__cordisOps.op_record_trace(trace);
    committedConfigs.set(managed.id, structuredClone(next));
    managed.options.config = structuredClone(next);
  }};
}}, {{ global: true }});
const resolutions = new Map({}.map((entry) => [entry.name, entry.module_url]));
const builtinCatalog = new Map({}.map((entry) => [entry.name, entry]));
Object.assign(loader, {{
  builtins: new Proxy(Object.create(null), {{
    get(target, name) {{
      if (Reflect.has(target, name)) return Reflect.get(target, name);
      const entry = builtinCatalog.get(String(name));
      if (!entry) return undefined;
      return import(entry.module_url).then(module => module[entry.export]);
    }},
  }}),
  store: rootStore,
  unwrapExports(module) {{ return module?.default ?? module; }},
  showLog() {{}},
  getTasks() {{
    return [...loader.entries()]
      .map(entry => entry._initTask ?? entry.fiber?.inertia)
      .filter(task => task !== undefined && task !== null);
  }},
  *entries() {{
    for (const entry of managedTree.entries()) {{
      if (entry.managedAlias) continue;
      yield entry;
    }}
  }},
  resolve(id) {{
    const parts = String(id).split(':');
    let tree = managedTree;
    const final = parts.pop();
    for (const part of parts) {{
      tree = tree.store[part]?.subtree;
      if (!tree) throw new Error(`cannot resolve entry ${{id}}`);
    }}
    const entry = tree.store[final];
    if (!entry) throw new Error(`cannot resolve entry ${{id}}`);
    return entry;
  }},
  async create(options) {{
    let id = options.id && String(options.id);
    if (!id) do id = Math.random().toString(16).slice(2, 10);
    while (rootEntries.has(id) || catalog.some(entry => entry.id === id));
    options.id = id;
    if (rootEntries.has(id)) throw new Error(`duplicate Loader entry: ${{id}}`);
    const builtin = String(options.name).startsWith('cordis:')
      ? loader.builtins[String(options.name).slice('cordis:'.length)]
      : undefined;
    const imported = builtin ? undefined : await import(
      resolutions.get(options.name)
        ?? globalThis.__cordisOps.op_node_package_resolve(options.name, packageResolutionBaseUrl)
    );
    const component = builtin ?? imported.default ?? imported;
    let fiber;
    const projection = {{
      id,
      options: structuredClone(options),
      parent: managedGroup,
      get fiber() {{ return fiber; }},
      async update(change) {{
        const next = structuredClone(change?.config ?? {{}});
        await fiber.update(next);
        projection.options = {{ ...projection.options, config: next }};
      }},
    }};
    if (claimNextManagedProjection) {{
      claimNextManagedProjection = false;
      managedProjectionClaimed = true;
      adoptionScopes.set(
        projection,
        new Map([...unclaimedManagedEntries].map(candidate => [candidate.id, candidate])),
      );
    }}
    rootEntries.set(id, projection);
    rootStore[id] = projection;
    const entryContext = treeContext.extend({{ [entryKey]: projection }});
    fiber = entryContext.use(component, options.config);
    // Bind the admitted Core Fiber to the exact entry created by this Loader.
    const admitted = fiber.ctx.fiber;
    admitted.parent = entryContext;
    admitted.entry = projection;
    if (id === 'include' && options.name === 'cordis:include') bootstrapInclude ??= projection;
    await admitted.await();
    return id;
  }},
  async remove(id) {{
    id = String(id);
    const entry = rootEntries.get(id);
    if (!entry) return;
    adoptionScopes.delete(entry);
    rootEntries.delete(id);
    delete rootStore[id];
    await entry.fiber?.dispose();
  }},
  entriesManaged: catalog,
  async drainDshAgentLoop() {{
    // The pinned factory stops admission, cancels live agents, and joins their
    // drivers. Its regular Effect disposer runs after the Core gate closes.
    await ctx.get('agentLoop', true).ownership.dispose();
  }},
  async awaitBootstrapInclude() {{
    try {{
      const entry = bootstrapInclude;
      if (!entry) throw new Error('missing cordis:include bootstrap occurrence');
      await entry.fiber[Symbol.for('cordis.loader.await-active')]();
      if (rootEntries.get(entry.id) !== entry) {{
        throw new Error('cordis:include bootstrap occurrence was disposed');
      }}
      profile.bootstrap?.resolve();
    }} catch (error) {{
      profile.bootstrap?.reject(error);
      throw error;
    }}
  }},
  claimManagedProjection() {{
    if (managedProjectionClaimed || claimNextManagedProjection) {{
      throw new Error('managed Loader projection is already claimed');
    }}
    claimNextManagedProjection = true;
  }},
  async await() {{
    if (profile.bootstrap) await profile.bootstrap.promise;
    return loader.awaitComposition();
  }},
  async awaitComposition() {{
    while (true) {{
      if (profile.disposed) throw new Error('loader generation was disposed while awaiting settlement');
      const tasks = loader.getTasks();
      if (tasks.length) {{
        await Promise.allSettled(tasks);
        continue;
      }}
      if (profile.pending.size === 0) {{
        const revision = profile.revision;
        await Promise.resolve();
        if (profile.pending.size === 0 && profile.revision === revision && loader.getTasks().length === 0) return;
        continue;
      }}
      await new Promise((resolve, reject) => {{
        const waiter = {{ resolve, reject }};
        profile.waiters.add(waiter);
        settle(profile);
      }});
    }}
  }},
  activateEnvironment(requireBootstrapInclude = false) {{
    // Guest readiness consumers can subscribe during composition, before the
    // foreground host mounts the root Include.
    if (requireBootstrapInclude && !profile.bootstrap) {{
      profile.bootstrap = Promise.withResolvers();
      profile.bootstrap.promise.catch(() => {{}});
    }}
    for (const [name, value] of Object.entries(environment)) ctx.provide(name, Object.freeze(value));
    profile.active = true;
    profile.revision += 1;
    settle(profile);
    return {{ activated: Object.keys(environment) }};
  }},
  effectiveDisabled() {{
    return Object.fromEntries(catalog.map(entry => [entry.id, entry.disabled]));
  }},
  internal: Object.freeze({{
    version: 'v2',
    async import(specifier, baseUrl) {{
      const url = resolutions.get(specifier)
        ?? globalThis.__cordisOps.op_node_package_resolve(specifier, baseUrl);
      return import(url);
    }},
    resolveSync(baseUrl, request) {{
      const url = resolutions.get(request.specifier)
        ?? globalThis.__cordisOps.op_node_package_resolve(request.specifier, baseUrl);
      return {{ url }};
    }},
  }}),
}});
ctx.provide('loader', loader);
globalThis.__cordisOps.op_record_trace({{ provider: 'loader', entries: catalog.length }});
"#,
        serde_json::to_string(environment)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(builtins)?,
    );
    if let Some(config) = package_service {
        source.push_str(include_str!("bun_dsh_packages.mjs"));
        source.push_str(&format!(
            "\nawait installBunDshPackages(ctx, ...{});\n",
            config
        ));
    }
    evaluate_package_operation_until_settled(isolate, specifier, source, "loader-catalog-provider")
        .await
}

async fn evaluate_cmdline_provider(
    isolate: &mut JsRuntime,
    instance: u64,
    args: &[String],
) -> anyhow::Result<crate::FixtureEvaluation> {
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-cmdline-provider-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import 'cordis';
const ctx = globalThis.__cordisOps.op_host_context_factory()(BigInt({instance}));
const args = Object.freeze({});
ctx.provide('cmdlineArgs', Object.freeze({{ get() {{ return args; }} }}));
ctx.provide('appExit', () => {{}});
ctx.provide('appReady', Object.freeze({{
  onReady(listener) {{
    if (typeof listener !== 'function') throw new TypeError('appReady listener must be a function');
    queueMicrotask(listener);
    return () => {{}};
  }},
}}));
globalThis.__cordisOps.op_record_trace({{ provider: 'cmdlineArgs', args: args.length }});
"#,
        serde_json::to_string(args)?,
    );
    evaluate_package_operation_until_settled(isolate, specifier, source, "cmdline-provider").await
}

async fn evaluate_package_operation_until_settled(
    isolate: &mut JsRuntime,
    specifier: ModuleSpecifier,
    source: String,
    phase: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load {phase} module"))?;
    let result = evaluate_loaded_module(isolate, module, phase).await;
    let trace = take_recorded_trace(isolate);
    result?;
    let trace = trace.with_context(|| format!("{phase} did not publish a trace"))?;
    Ok(function_plugin_evaluation(isolate, trace))
}

async fn evaluate_service_json(
    isolate: &mut JsRuntime,
    instance: u64,
    turn: u64,
    service: &str,
    method: &str,
    args: &[Value],
) -> anyhow::Result<Value> {
    let specifier = ModuleSpecifier::parse(&format!("file:///cordis-v8-service-call-{turn}.mjs"))?;
    let source = format!(
        r#"const ctx = globalThis.__cordisOps.op_host_context_factory()(BigInt({instance}));
const target = ctx.get({}, false);
const callback = target?.[{}];
if (typeof callback !== 'function') throw new TypeError('Service method is not callable');
const result = await callback.apply(target, {});
globalThis.__cordisOps.op_record_correlated_trace(BigInt({instance}), result ?? null);
"#,
        serde_json::to_string(service)?,
        serde_json::to_string(method)?,
        serde_json::to_string(args)?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await?;
    let result = evaluate_loaded_module(isolate, module, "service-call").await;
    let trace = crate::take_correlated_trace(isolate, instance);
    result?;
    trace.context("service call did not publish its result")
}

async fn evaluate_function_plugin_operation(
    isolate: &mut JsRuntime,
    specifier: ModuleSpecifier,
    source: String,
    phase: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load function Plugin {phase} module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run function Plugin {phase} task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate function Plugin {phase} task"))?;
    let trace = take_recorded_trace(isolate)
        .with_context(|| format!("function Plugin {phase} did not publish a trace"))?;
    Ok(function_plugin_evaluation(isolate, trace))
}

fn function_plugin_evaluation(isolate: &mut JsRuntime, trace: Value) -> crate::FixtureEvaluation {
    let state = isolate.op_state();
    let state = state.borrow();
    let domain = state.borrow::<crate::DomainState>();
    crate::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    }
}

async fn evaluate_component_plugin(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
    fail: bool,
    context_proxy: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture_name = if context_proxy {
        "context-proxy.mjs"
    } else {
        "component-shapes.mjs"
    };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios")
        .join(fixture_name);
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("component shapes fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-component-plugin-activate-{instance}.mjs"
    ))?;
    let shape = shape.fixture_key();
    let configs = if fail {
        "failureConfigs"
    } else {
        "successConfigs"
    };
    let source = format!(
        r#"import {{ components, successConfigs, failureConfigs, takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
const component = components[shape];
const context = ops.op_host_context_factory()(foreign);
const GeneratorFunction = function* () {{}}.constructor;
const AsyncGeneratorFunction = async function* () {{}}.constructor;
function isConstructor(callback) {{
  if (!callback.prototype) return false;
  if (callback instanceof GeneratorFunction) return false;
  if (AsyncGeneratorFunction !== Function && callback instanceof AsyncGeneratorFunction) return false;
  return true;
}}
try {{
  let callback;
  try {{
    if (typeof component === 'function') callback = component;
    else if (component && typeof component === 'object' && typeof component.apply === 'function') callback = component.apply;
  }} catch {{}}
  if (!callback) throw new Error('invalid component, expect function or object with an "apply" method, received ' + typeof component);
  let effect;
  if (isConstructor(callback)) {{
    const value = new callback(context, {configs}[shape]);
    for (const hook of value?.[Symbol.for('cordis.initHooks')] ?? []) hook();
    effect = value?.[Symbol.for('cordis.init')]?.();
  }} else {{
    effect = callback(context, {configs}[shape]);
  }}
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('component Plugin effect already exists');
  }}
  ops.op_record_trace(takeCheckpoint(shape));
}} catch (error) {{
  const trace = takeCheckpoint(shape);
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_component_plugin_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
    context_proxy: bool,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    let fixture_name = if context_proxy {
        "context-proxy.mjs"
    } else {
        "component-shapes.mjs"
    };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios")
        .join(fixture_name);
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("component shapes fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-component-plugin-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeCheckpoint(shape));
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape.fixture_key())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load component Plugin dispose module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run component Plugin dispose task")?;
    evaluated
        .await
        .context("evaluate component Plugin dispose task")?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

async fn evaluate_error_shapes(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/error-shapes.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("Error shape fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-error-shapes-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ run }} from {};
const context = globalThis.__cordisOps.op_host_context_factory()(BigInt({}));
globalThis.__cordisOps.op_record_trace(await run(context));
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "error-shapes").await
}

async fn evaluate_source_map_diagnostics(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/source-map-diagnostics.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("source-map diagnostic fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-source-map-diagnostics-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ run }} from {};
const ops = globalThis.__cordisOps;
ops.op_record_trace(await run((label, error) => ops.op_host_exception_observe(label, error)));
"#,
        serde_json::to_string(fixture.as_str())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "source-map-diagnostics").await
}

async fn evaluate_service_object_identity(
    isolate: &mut JsRuntime,
    instance: u64,
    consumer: bool,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_service_fixture(
        isolate,
        instance,
        consumer,
        fail,
        "service-object-identity",
        "Service identity",
        false,
    )
    .await
}

async fn evaluate_mixin_configured_inject(
    isolate: &mut JsRuntime,
    instance: u64,
    role: V8MixinInjectRole,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/mixin-configured-inject.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("mixin configured inject fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-mixin-configured-inject-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ mixinPlugin, manualMixinPlugin, partialConflictMixinPlugin, provider, optionalProvider, consumer, arrayConsumer, takeCheckpoint }} from {};
import {{ Inject }} from 'cordis';
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const components = {{ mixinPlugin, manualMixinPlugin, partialConflictMixinPlugin, provider, optionalProvider, consumer, arrayConsumer }};
const component = components[{}];
const context = ops.op_host_context_factory()(foreign, Inject.resolve(component.inject));
try {{
  let effect = component(context, {});
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('Mixin configured inject Plugin effect already exists');
  }}
  ops.op_record_trace(takeCheckpoint());
}} catch (error) {{
  const trace = takeCheckpoint();
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(role.fixture_key())?,
        if matches!(role, V8MixinInjectRole::FailingMixin) {
            "{ fail: true }"
        } else {
            "{}"
        },
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_mixin_configured_inject_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    evaluate_service_fixture_disposal(
        isolate,
        instance,
        "mixin-configured-inject",
        "Mixin configured inject",
    )
    .await
}

async fn evaluate_service_object_identity_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    evaluate_service_fixture_disposal(
        isolate,
        instance,
        "service-object-identity",
        "Service identity",
    )
    .await
}

async fn evaluate_service_value_shapes(
    isolate: &mut JsRuntime,
    instance: u64,
    consumer: bool,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    evaluate_service_fixture(
        isolate,
        instance,
        consumer,
        fail,
        "service-value-shapes",
        "Service value shapes",
        false,
    )
    .await
}

async fn evaluate_service_fixture(
    isolate: &mut JsRuntime,
    instance: u64,
    consumer: bool,
    fail: bool,
    fixture_name: &str,
    diagnostic_name: &str,
    portable_facade: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("fixtures/scenarios/{fixture_name}.mjs"));
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("{diagnostic_name} fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-{fixture_name}-activate-{instance}.mjs"
    ))?;
    let role = if consumer { "consumer" } else { "provider" };
    let (facade_import, facade_call) = if portable_facade {
        let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/portable/generated-echo.mjs");
        let binding = ModuleSpecifier::from_file_path(binding)
            .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
        (
            format!(
                "import {{ provideEchoFromLocal }} from {};",
                serde_json::to_string(binding.as_str())?
            ),
            "provideEchoFromLocal(context, provider.provide[0]);",
        )
    } else {
        (String::new(), "")
    };
    let source = format!(
        r#"import {{ provider, consumer, takeCheckpoint }} from {};
{facade_import}
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const component = {} === 'consumer' ? consumer : provider;
const context = ops.op_host_context_factory()(foreign);
try {{
  let effect = component(context, {{ fail: {} }});
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError({} + ' Plugin effect already exists');
  }}
  {facade_call}
  ops.op_record_trace(takeCheckpoint());
}} catch (error) {{
  const trace = takeCheckpoint();
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(role)?,
        serde_json::to_string(&fail)?,
        serde_json::to_string(diagnostic_name)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_service_value_shapes_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    evaluate_service_fixture_disposal(
        isolate,
        instance,
        "service-value-shapes",
        "Service value shapes",
    )
    .await
}

async fn evaluate_service_fixture_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    fixture_name: &str,
    diagnostic_name: &str,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("fixtures/scenarios/{fixture_name}.mjs"));
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("{diagnostic_name} fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-{fixture_name}-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeCheckpoint());
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load {diagnostic_name} dispose module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run {diagnostic_name} dispose task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate {diagnostic_name} dispose task"))?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

async fn evaluate_config_standard_schema(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
    prepared: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/config-standard-schema.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("config Standard Schema fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-config-standard-schema-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ components, takeTrace, describeError }} from {};
import {{ ValidationError }} from 'cordis';
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
const component = components[shape];
const config = ops.op_prepared_config_get(BigInt({}));
const context = ops.op_host_context_factory()(foreign);
const GeneratorFunction = function* () {{}}.constructor;
const AsyncGeneratorFunction = async function* () {{}}.constructor;
function isConstructor(callback) {{
  if (!callback.prototype) return false;
  if (callback instanceof GeneratorFunction) return false;
  if (AsyncGeneratorFunction !== Function && callback instanceof AsyncGeneratorFunction) return false;
  return true;
}}
try {{
  let callback;
  try {{
    if (typeof component === 'function') callback = component;
    else if (component && typeof component === 'object' && typeof component.apply === 'function') callback = component.apply;
  }} catch {{}}
  if (!callback) throw new Error('invalid component, expect function or object with an "apply" method, received ' + typeof component);
  let effect;
  if (isConstructor(callback)) {{
    const value = new callback(context, config);
    for (const hook of value?.[Symbol.for('cordis.initHooks')] ?? []) hook();
    effect = value?.[Symbol.for('cordis.init')]?.();
  }} else {{
    effect = callback(context, config);
  }}
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('config Plugin effect already exists');
  }}
  ops.op_record_trace(takeTrace(shape));
}} catch (error) {{
  const trace = takeTrace(shape);
  trace.error = describeError(error, ValidationError);
  ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape.fixture_key())?,
        serde_json::to_string(&prepared.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

async fn evaluate_config_preparation(
    isolate: &mut JsRuntime,
    prepared: u64,
    operation: u64,
    definition: &V8GuestConfig,
) -> anyhow::Result<()> {
    let (shape, scenario) = match &definition.workload {
        V8Workload::ConfigStandardSchema { shape, scenario } => (*shape, *scenario),
        _ => anyhow::bail!("config preparation requires a config Standard Schema workload"),
    };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/config-standard-schema.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("config Standard Schema fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-config-standard-schema-prepare-{prepared}-{operation}.mjs"
    ))?;
    let source = format!(
        r#"import {{ components, configs, takeTrace, describeError }} from {};
import {{ resolveConfig, ValidationError }} from 'cordis';
const ops = globalThis.__cordisOps;
const shape = {};
const scenario = {};
const component = components[shape];
const raw = scenario === 'default' ? undefined : configs[shape][scenario];
try {{
  const value = resolveConfig({{ Config: component.Config }}, raw);
  ops.op_prepared_config_set(BigInt({}), value);
}} catch (error) {{
  const trace = takeTrace(shape);
  trace.error = describeError(error, ValidationError);
  ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(shape.fixture_key())?,
        serde_json::to_string(scenario.fixture_key())?,
        serde_json::to_string(&prepared.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load config Standard Schema preparation module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run config Standard Schema preparation task")?;
    evaluated
        .await
        .context("evaluate config Standard Schema preparation task")?;
    Ok(())
}

async fn evaluate_config_standard_schema_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
) -> anyhow::Result<Option<crate::FixtureEvaluation>> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/config-standard-schema.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("config Standard Schema fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-config-standard-schema-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeTrace }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeTrace(shape));
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape.fixture_key())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load config Standard Schema dispose module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run config Standard Schema dispose task")?;
    evaluated
        .await
        .context("evaluate config Standard Schema dispose task")?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

async fn evaluate_domain_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let expression = if fail {
        "fail()".to_owned()
    } else {
        format!("activate({}, singleton)", serde_json::to_string(label)?)
    };
    evaluate_domain_operation(isolate, instance, "activate", &expression).await
}

async fn evaluate_virtual_cordis(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/virtual-cordis.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("virtual cordis fixture path is not a file URL"))?;
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-virtual-cordis-{instance}.mjs"))?;
    let function = if fail { "runFailure" } else { "run" };
    let source = format!(
        "import {{ {function} }} from {};\nglobalThis.__cordisOps.op_record_trace(await {function}());\n",
        serde_json::to_string(fixture.as_str())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load virtual cordis entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run virtual cordis task")?;
    evaluated.await.context("evaluate virtual cordis task")?;

    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::DomainState>();
    let trace = domain
        .trace
        .take()
        .context("virtual cordis fixture did not publish a trace")?;
    Ok(crate::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    })
}

async fn evaluate_context_construction(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/context-construction.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("Context construction fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-context-construction-{instance}.mjs"
    ))?;
    let function = if fail { "runFailure" } else { "run" };
    let source = format!(
        "import {{ {function} }} from {};\nglobalThis.__cordisOps.op_record_trace(await {function}());\n",
        serde_json::to_string(fixture.as_str())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load Context construction entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run Context construction task")?;
    evaluated
        .await
        .context("evaluate Context construction task")?;
    let trace = take_recorded_trace(isolate)
        .context("Context construction fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

async fn evaluate_child_registry(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/child-registry.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("child Registry fixture path is not a file URL"))?;
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-child-registry-{instance}.mjs"))?;
    let function = if fail { "runFailure" } else { "run" };
    let source = format!(
        "import {{ {function} }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await {function}(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load child Registry entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run child Registry task")?;
    evaluated.await.context("evaluate child Registry task")?;
    let trace =
        take_recorded_trace(isolate).context("child Registry fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

async fn evaluate_child_update_replace(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/child-update-replace.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("child lifecycle fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-child-update-replace-{instance}.mjs"
    ))?;
    let source = format!(
        "import {{ run }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await run(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load child lifecycle entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run child lifecycle task")?;
    evaluated.await.context("evaluate child lifecycle task")?;
    let trace =
        take_recorded_trace(isolate).context("child lifecycle fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

async fn evaluate_child_self_dispose(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/child-self-dispose.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("child self-dispose fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-child-self-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        "import {{ run }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await run(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load child self-dispose entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run child self-dispose task")?;
    evaluated
        .await
        .context("evaluate child self-dispose task")?;
    let trace = take_recorded_trace(isolate)
        .context("child self-dispose fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

async fn evaluate_child_lifecycle_cleanup(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/lifecycle-cleanup.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("lifecycle cleanup fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-child-lifecycle-cleanup-{instance}.mjs"
    ))?;
    let source = format!(
        "import {{ run }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await run(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load lifecycle cleanup entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run lifecycle cleanup task")?;
    evaluated.await.context("evaluate lifecycle cleanup task")?;
    let trace = take_recorded_trace(isolate)
        .context("lifecycle cleanup fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

async fn evaluate_domain_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let expression = format!("dispose({})", serde_json::to_string(label)?);
    evaluate_domain_operation(isolate, instance, "dispose", &expression).await
}

async fn evaluate_domain_operation(
    isolate: &mut JsRuntime,
    instance: u64,
    phase: &str,
    expression: &str,
) -> anyhow::Result<crate::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/domain-lease.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("domain lease fixture path is not a file URL"))?;
    let singleton =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/modules/singleton.mjs");
    let singleton = ModuleSpecifier::from_file_path(singleton)
        .map_err(|_| anyhow::anyhow!("singleton fixture path is not a file URL"))?;
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-domain-{phase}-{instance}.mjs"))?;
    let source = format!(
        "import {{ activate, dispose, fail }} from {};\nimport {{ singleton }} from {};\nglobalThis.__cordisOps.op_record_trace({expression});\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(singleton.as_str())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load shared domain {phase} module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run shared domain {phase} task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate shared domain {phase} task"))?;

    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::DomainState>();
    let trace = domain
        .trace
        .take()
        .with_context(|| format!("shared domain {phase} did not publish a trace"))?;
    Ok(crate::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    })
}

#[cfg(test)]
mod portable_crash_tests {
    use super::*;
    use cordis_core::service::{
        PortableContract, PortableServiceError, PortableValueNode, ServiceName, ValuePacket,
    };
    use cordis_core::{Context, Plugin, PreparedPlugin};
    use cordis_executor::{
        NativePortableCodecError, NativePortableContextExt, NativePortableService,
        NativePortableServiceRef,
    };
    use std::convert::Infallible;

    fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
        NativePortableCodecError {
            code: code.into(),
            message: message.into(),
        }
    }

    include!("../fixtures/portable/generated_echo.rs");

    struct Consumer {
        reference: Arc<Mutex<Option<NativePortableServiceRef<GeneratedEcho>>>>,
    }

    impl Plugin for Consumer {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = PortableServiceError;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
            *self.reference.lock() = Some(context.try_native::<GeneratedEcho>()?);
            Ok(())
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn cancelled_provider_never_enters_guest() {
        let executor = Arc::new(V8ActorExecutor::start().unwrap());
        let root = Context::new();
        let plugin = cordis_executor::ForeignPlugin::new(
            "fixture/portable-v8-provider-pre-cancel",
            Arc::clone(&executor),
        );
        let (config, checkpoint) = V8GuestConfig::portable_service_provider_checkpoint(
            executor.client.domain.clone(),
            "pending-provider",
        );
        let definition = Plugin::prepare(&plugin, config).unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        let instance = executor.client.next_instance.load(Ordering::Relaxed);
        let (invocation, completion) = executor.client.portable_invocations.begin();
        completion.cancelled.send_replace(true);
        executor
            .client
            .commands
            .send(ActorCommand::InvokePortable {
                invocation,
                instance,
                provider: 1,
                request: GeneratedEcho::encode_request(GeneratedEchoRequest {
                    text: "must not enter".into(),
                    suffix: vec![],
                })
                .unwrap(),
            })
            .unwrap();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::V8PortableInvocation { completion },
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().code, "portable/js-provider-cancelled");
        assert!(
            !checkpoint.inner.state.lock().entered,
            "cancelled invocation entered JS"
        );
        assert_eq!(executor.snapshot().live_portable_invocations(), 0);
        provider.dispose().await.unwrap();
        executor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn actor_panic_completes_a_real_core_portable_invocation() {
        let executor = Arc::new(V8ActorExecutor::start().unwrap());
        let root = Context::new();
        let plugin = cordis_executor::ForeignPlugin::new(
            "fixture/portable-v8-provider-crash",
            Arc::clone(&executor),
        );
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_service_provider(executor.client.domain.clone(), "crash"),
        )
        .unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        assert_eq!(executor.snapshot().live_portable_providers(), 1);

        let retained = Arc::new(Mutex::new(None));
        let consumer = root
            .spawn(PreparedPlugin::from_input(
                Consumer {
                    reference: Arc::clone(&retained),
                },
                (),
            ))
            .await
            .unwrap();
        let reference = retained.lock().take().unwrap();
        let barrier = V8ActorBarrier::new();

        executor
            .client
            .commands
            .send(ActorCommand::CrashForTest {
                barrier: barrier.clone(),
            })
            .unwrap();
        barrier.wait_entered().await;
        let invocation = tokio::spawn(async move {
            reference
                .invoke(GeneratedEchoRequest {
                    text: "crash".into(),
                    suffix: vec![],
                })
                .await
        });
        while executor.snapshot().live_portable_invocations() == 0 {
            tokio::task::yield_now().await;
        }
        barrier.release();
        let result = invocation.await.unwrap();
        assert_eq!(
            result,
            Err(cordis_executor::NativePortableCallError::Core(
                PortableServiceError::Provider(PortableServiceFailure {
                    code: "portable/js-actor-crash".into(),
                    message: "V8 provider actor crashed".into(),
                    receipt: None,
                })
            ))
        );

        provider.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
        assert!(root.runtime_snapshot().services().is_empty());
        let terminal = executor.snapshot();
        assert_eq!(terminal.terminal(), V8ActorTerminal::Crashed);
        assert_eq!(terminal.live_portable_invocations(), 0);
        assert_eq!(terminal.live_portable_providers(), 0);
        assert_eq!(terminal.live_instances(), 0);
        assert_eq!(terminal.live_isolate_handles(), 0);
        assert_eq!(terminal.unjoined_actor_threads(), 0);
    }
}

#[cfg(test)]
mod cleanup_progress_tests {
    #[tokio::test]
    async fn cleanup_batch_reuses_interleaved_commands_already_in_the_queue() {
        let executor = super::V8ActorExecutor::start().unwrap();
        let first = std::sync::Arc::new(super::EffectDispatchBatch::default());
        let second = std::sync::Arc::new(super::EffectDispatchBatch::default());
        for batch in [&first, &second] {
            batch.register();
            batch.register();
        }

        let mut responses = Vec::new();
        for (instance, token, batch) in [
            (1, 1, &first),
            (2, 2, &second),
            (2, 3, &second),
            (1, 4, &first),
        ] {
            let (reply, response) = tokio::sync::oneshot::channel();
            executor
                .client
                .commands
                .send(super::ActorCommand::RunEffect {
                    instance,
                    token,
                    dispatch_batch: batch.clone(),
                    barrier: None,
                    reply,
                })
                .unwrap();
            batch.mark_dispatched();
            responses.push(response);
        }

        // The actor has no corresponding instances. Each command must still
        // receive its terminal reply, including both deferred commands.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for response in responses {
                assert!(matches!(
                    response.await.unwrap(),
                    Err(super::V8ActorError::Unavailable)
                ));
            }
            executor.shutdown().await.unwrap();
        })
        .await
        .expect("interleaved Effect cleanup batches must drain");
    }

    use super::*;

    #[tokio::test]
    async fn root_disposal_releases_timer_owner_across_await() {
        let (mut worker, _) = crate::compatibility_node_worker(Default::default());
        let runtime = &mut worker.js_runtime;
        crate::install_node_environment(runtime).await.unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///timer-owner.mjs").unwrap(),
                r#"import { Context } from 'cordis';
                   const ctx = new Context();
                   globalThis.disposeTimerRoot = () => ctx.fiber.dispose();
                   ctx.effect(async () => {
                     await Promise.resolve();
                     setInterval(() => {}, 60_000);
                     setTimeout(() => {}, 60_000);
                   });
                   await Promise.resolve();"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::observe_domain_ledger(runtime);
        assert_eq!(live["environmentTimerOwners"], 1);
        assert_eq!(live["environmentTimers"], 2);
        let disposed = runtime
            .execute_script("cordis:dispose-timer-root", "disposeTimerRoot()")
            .unwrap();
        let disposed = runtime.resolve(disposed);
        runtime
            .with_event_loop_promise(disposed, Default::default())
            .await
            .unwrap();
        let terminal = crate::observe_domain_ledger(runtime);
        assert_eq!(terminal["environmentTimerOwners"], 0);
        assert_eq!(terminal["environmentTimers"], 0);
    }

    #[tokio::test]
    async fn iterator_and_disposer_web_timers_keep_the_effect_owner() {
        let (mut worker, _) = crate::compatibility_node_worker(Default::default());
        let runtime = &mut worker.js_runtime;
        crate::install_node_environment(runtime).await.unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///iterator-timer-owner.mjs").unwrap(),
                r#"import { Context } from 'cordis';
                   const ctx = new Context();
                   const hold = () => setInterval(() => {}, 60_000);
                   hold();
                   const sync = ctx.extend().effect(function* () {
                     try {
                       hold();
                       return () => { hold(); };
                     } finally {
                       hold();
                     }
                   });
                   let entered, resume;
                   const ready = new Promise(resolve => { entered = resolve; });
                   const barrier = new Promise(resolve => { resume = resolve; });
                   const async = ctx.effect(async function* () {
                     try {
                       await Promise.resolve();
                       hold();
                       entered();
                       await barrier;
                       yield async () => { await Promise.resolve(); hold(); };
                     } finally {
                       await Promise.resolve();
                       hold();
                     }
                   });
                   globalThis.disposeIteratorEffects = async () => {
                     const disposing = async();
                     resume();
                     await disposing;
                     await sync();
                   };
                   globalThis.disposeIteratorRoot = () => ctx.fiber.dispose();
                   await ready;"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::observe_domain_ledger(runtime);
        assert_eq!(live["environmentTimerOwners"], 2);
        assert_eq!(live["environmentTimers"], 4);
        for (command, expected_timers, expected_owners) in [
            ("disposeIteratorEffects()", 7, 2),
            ("disposeIteratorRoot()", 1, 1),
        ] {
            let result = runtime
                .execute_script("cordis:iterator-timer-owner", command)
                .unwrap();
            let result = runtime.resolve(result);
            runtime
                .with_event_loop_promise(result, Default::default())
                .await
                .unwrap();
            let ledger = crate::observe_domain_ledger(runtime);
            assert_eq!(ledger["environmentTimers"], expected_timers, "{command}");
            assert_eq!(
                ledger["environmentTimerOwners"], expected_owners,
                "{command}"
            );
        }
        crate::retire_node_environment(runtime).await.unwrap();
        let terminal = crate::observe_domain_ledger(runtime);
        assert_eq!(terminal["environmentTimers"], 0);
        assert_eq!(terminal["environmentTimerOwners"], 0);
    }

    #[tokio::test]
    async fn terminal_shutdown_cancels_node_timers_outside_web_ownership() {
        let (mut worker, _) = crate::compatibility_node_worker(Default::default());
        let runtime = &mut worker.js_runtime;
        crate::install_node_environment(runtime).await.unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///terminal-node-timers.mjs").unwrap(),
                r#"import { setInterval as nodeInterval } from 'node:timers';
                   import { setTimeout as delay } from 'node:timers/promises';
                   nodeInterval(() => {}, 60_000);
                   void delay(60_000, undefined, { ref: false });
                   setTimeout(() => {}, 60_000);"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::observe_domain_ledger(runtime);
        assert_eq!(live["environmentTimers"], 3);
        assert_eq!(live["environmentTimerOwners"], 1);

        crate::retire_node_environment(runtime).await.unwrap();
        let terminal = crate::observe_domain_ledger(runtime);
        assert_eq!(terminal["environmentTimers"], 0);
        assert_eq!(terminal["environmentTimerOwners"], 0);
    }

    #[tokio::test]
    async fn terminal_shutdown_drains_system_timers_after_destroy_hook_errors() {
        let (mut worker, _) = crate::compatibility_node_worker(Default::default());
        let runtime = &mut worker.js_runtime;
        crate::install_node_environment(runtime).await.unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///terminal-node-timer-hooks.mjs").unwrap(),
                r#"import { createHook } from 'node:async_hooks';
                   import { Socket } from 'node:net';
                   import { setInterval as nodeInterval, setTimeout as nodeTimeout } from 'node:timers';
                   import { setTimeout as delay } from 'node:timers/promises';
                   const handles = [];
                   let fired = false;
                   let lateAttempts = 0;
                   const hook = createHook({
                     init(_id, type, _trigger, handle) {
                       if (type === 'Timeout') handles.push(handle);
                     },
                     destroy(id) {
                       if (!handles.some(handle => handle._asyncId === id)) return;
                       // Every destroy attempts another live timer. A draining loop
                       // without a scheduling seal would keep generating work.
                       lateAttempts++;
                       try {
                         nodeTimeout(() => { fired = true }, 60_000);
                       } catch (error) {
                         if (!error.message.includes('timer owner has been disposed')) throw error;
                       }
                       throw new Error('destroy hook failure');
                     },
                   }).enable();
                   globalThis.timerRetirementProbe = () => {
                     hook.disable();
                     return { fired, lateAttempts, destroyed: handles.map(handle => handle._destroyed) };
                   };
                   nodeInterval(() => { fired = true }, 60_000);
                   void delay(60_000, undefined, { ref: false });
                   new Socket().setTimeout(60_000, () => { fired = true });
                   setTimeout(() => { fired = true }, 60_000);"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::observe_domain_ledger(runtime);
        assert_eq!(live["environmentTimers"], 4);
        assert_eq!(live["environmentTimerOwners"], 1);

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::retire_node_environment(runtime),
        )
        .await
        .expect("timer retirement must settle")
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("Timer retirement failed for 4 timeout(s)"),
            "{error:#}"
        );
        let probe = runtime
            .execute_script("cordis:timer-retirement-probe", "timerRetirementProbe()")
            .unwrap();
        {
            deno_core::scope!(scope, runtime);
            let probe = deno_core::v8::Local::new(scope, probe);
            let probe: serde_json::Value = deno_core::serde_v8::from_v8(scope, probe).unwrap();
            assert_eq!(
                probe,
                serde_json::json!({"fired": false, "lateAttempts": 4, "destroyed": [true, true, true, true]}),
                "{error:#}"
            );
        }
        let terminal = crate::observe_domain_ledger(runtime);
        assert_eq!(terminal["environmentTimers"], 0);
        assert_eq!(terminal["environmentTimerOwners"], 0);
    }

    #[tokio::test]
    async fn effect_cleanup_settles_with_unrelated_referenced_timer() {
        let (mut worker, _) = crate::compatibility_node_worker(Default::default());
        let runtime = &mut worker.js_runtime;
        crate::install_node_environment(runtime).await.unwrap();
        runtime
            .execute_script(
                "cordis:held-timer",
                "globalThis.heldTimer = setInterval(() => {}, 60000);",
            )
            .unwrap();

        assert_eq!(
            crate::observe_domain_ledger(runtime)["environmentTimers"],
            1
        );

        // The previous whole-loop wait remains pending on the live timer.
        {
            let loop_drain = runtime.run_event_loop(Default::default());
            let mut loop_drain = std::pin::pin!(loop_drain);
            assert!(futures::poll!(loop_drain.as_mut()).is_pending());
        }
        let cleanup = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            evaluate_effect_cleanup(runtime, 1, &[], "promise-effects.mjs"),
        )
        .await;
        runtime
            .execute_script(
                "cordis:release-timer",
                "clearInterval(globalThis.heldTimer);",
            )
            .unwrap();
        assert_eq!(
            crate::observe_domain_ledger(runtime)["environmentTimers"],
            0
        );
        cleanup
            .expect("Effect cleanup must settle with the unrelated timer still referenced")
            .unwrap();
        assert!(take_effect_outcomes(runtime).unwrap().is_empty());
    }
}

#[cfg(all(test, feature = "test-support"))]
mod t059_tests;
