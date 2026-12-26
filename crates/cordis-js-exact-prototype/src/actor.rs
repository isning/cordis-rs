//! Dedicated-thread V8 actor wired through the language-neutral executor seam.

use crate::v8_host::{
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
use cordis_loader::package_catalog::PreparedTargetCatalog;
use cordis_loader::{EntryId, ManagedLiveUpdate, ManagedLoad, ManagedMutationError, PluginEntry};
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

#[path = "actor/portable_guest.rs"]
mod portable_guest;
use portable_guest::*;
#[path = "actor/package_activation.rs"]
mod package_activation;
use package_activation::*;
#[path = "actor/loader_guest.rs"]
mod loader_guest;
use loader_guest::*;
#[path = "actor/guest_module.rs"]
mod guest_module;
use guest_module::*;
#[path = "actor/guest_config.rs"]
mod guest_config;
pub use guest_config::V8GuestConfig;
use guest_config::*;
#[path = "actor/fixture_eval.rs"]
mod fixture_eval;
#[path = "actor/managed_loader.rs"]
mod managed_loader;
pub use managed_loader::V8ManagedLoaderBridge;
#[path = "actor/portable_provider.rs"]
mod portable_provider;
#[path = "actor/run_loop.rs"]
mod run_loop;
use fixture_eval::*;
use portable_provider::drive_parkable_portable_provider_callback;
use run_loop::{actor_main, complete_actor_turn, push_event, update_capability_snapshot};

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
    PreparedGraph(crate::v8_host::PreparedPackageGraph),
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
    pub fn from_prepared_graph(graph: crate::v8_host::PreparedPackageGraph) -> Self {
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

    fn graph(&self) -> Option<&crate::v8_host::PreparedPackageGraph> {
        match &self.source {
            V8PackageSource::PreparedGraph(graph) => Some(graph),
            V8PackageSource::Inline { .. } | V8PackageSource::Filesystem { .. } => None,
        }
    }

    fn filesystem_source(&self) -> Option<(&str, &str)> {
        match &self.source {
            V8PackageSource::Filesystem {
                package_root,
                package_subpath,
            } => Some((package_root.as_str(), package_subpath.as_str())),
            V8PackageSource::Inline { .. } | V8PackageSource::PreparedGraph(_) => None,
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
    /// A guest-only count is null when interruption prevents its observation.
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

    /// Start one confined Compatibility Domain governed by an official JS/TS package's
    /// `package.json` entitlements, `CompatibilityModuleLoader` root guard, and V8 sandbox ops.
    pub fn start_confined_package(
        domain: V8CompatibilityDomainId,
        sandbox: crate::permissions::JsPackageSandboxConfig,
    ) -> Result<Self, V8ActorError> {
        Self::start_domain(
            domain,
            V8EnvironmentProfile::Minimal,
            BTreeMap::new(),
            false,
            None,
            Some(sandbox),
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
            None,
        )
    }

    /// Start the pinned DSH Host domain with its validated PTY dependency.
    pub fn start_dsh_host_domain(
        domain: V8CompatibilityDomainId,
        host_modules: BTreeMap<String, ModuleSpecifier>,
        root: &std::path::Path,
    ) -> Result<Self, V8ActorError> {
        let addon = crate::v8_host::dsh_pty::resolve(root)
            .map_err(|error| V8ActorError::Startup(format!("{error:#}")))?;
        Self::start_domain(
            domain,
            V8EnvironmentProfile::WebT059,
            host_modules,
            true,
            Some(addon),
            None,
        )
    }

    fn start_domain(
        domain: V8CompatibilityDomainId,
        environment: V8EnvironmentProfile,
        host_modules: BTreeMap<String, ModuleSpecifier>,
        drive_event_loop_while_idle: bool,
        dsh_pty_addon: Option<crate::v8_host::dsh_pty::DshPtyAddon>,
        sandbox: Option<crate::permissions::JsPackageSandboxConfig>,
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
                            sandbox,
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
                    snapshot.live_capability_owned = 0;
                    snapshot.live_capability_refs = 0;
                    snapshot.live_capability_senders = 0;
                    snapshot.live_capability_receivers = 0;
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
                runtime_domain: std::sync::OnceLock::new(),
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
            live_generation_handles: self.client.generation_handles.lock().len(),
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
    #[cfg(feature = "foreground")]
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

    /// Stop guest execution during foreground abort, including idle callbacks
    /// that have no generation turn to target with the normal interrupt API.
    #[cfg(feature = "foreground")]
    #[doc(hidden)]
    pub fn abort_foreground_execution(&self) {
        let mut control = self.client.domain_control.lock();
        control.foreground_aborted = true;
        control.admission = DomainAdmission::Shutdown;
        control.claim_changed.notify_one();
        if let Some(isolate) = self.client.isolate_handle.lock().as_ref() {
            isolate.terminate_execution();
        }
        let _ = self.client.commands.send(ActorCommand::InterruptTurn);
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
        std::mem::take(&mut *self.client.generation_handles.lock())
            .into_iter()
            .map(|(_, handle)| handle)
            .collect()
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

    fn runtime_domain(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        Some(
            self.client
                .runtime_domain
                .get_or_init(|| {
                    let client = Arc::downgrade(&self.client);
                    cordis_core::RuntimeDomainShutdown::new(move || {
                        let client = client.clone();
                        Box::pin(async move {
                            if let Some(client) = client.upgrade() {
                                client.shutdown().await.map_err(|error| error.to_string())?;
                            }
                            Ok(())
                        })
                    })
                })
                .clone(),
        )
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
    foreground_aborted: bool,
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
            foreground_aborted: false,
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

    fn interrupted(&self) -> bool {
        self.foreground_aborted
            || matches!(self.admission, DomainAdmission::Interrupt(_))
            || self
                .retirement
                .as_ref()
                .is_some_and(|retirement| retirement.interrupt_claimed)
    }

    fn begin_cleanup_turn(&mut self, instance: u64, context: ForeignContext) -> Option<u64> {
        // Ordinary shutdown drains Core effects after admission closes.
        if self.interrupted() {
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
            let effects = context
                .effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
                .map_err(|_| V8ActorError::StaleGeneration)?;
            {
                let mut control = self.client.domain_control.lock();
                if control.admission != DomainAdmission::Open {
                    return Err(V8ActorError::Unavailable);
                }
                control.generations.insert(self.instance, context.clone());
                self.client
                    .generation_handles
                    .lock()
                    .push((self.instance, generation.clone()));
                self.client.instance_routes.lock().push((
                    self.instance,
                    generation.clone(),
                    fiber.fiber_id().clone(),
                ));
            }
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
        self.client
            .generation_handles
            .lock()
            .retain(|(instance, _)| *instance != self.instance);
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
    runtime_domain: std::sync::OnceLock<cordis_core::RuntimeDomainShutdown>,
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
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| V8ActorError::Unavailable)?;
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
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| V8ActorError::Unavailable)?;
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
    #[cfg(feature = "foreground")]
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

fn activate_instance(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    instance: u64,
    definition: &V8PreparedDefinition,
    reply: &mut oneshot::Sender<Result<(), V8ActorError>>,
    package_resolver: Option<&crate::v8_host::node_host::PackageResolver>,
) -> Option<Result<crate::v8_host::FixtureEvaluation, V8ActorError>> {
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
                .borrow_mut::<crate::v8_host::DomainState>()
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
                .borrow_mut::<crate::v8_host::DomainState>()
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
                    .borrow_mut::<crate::v8_host::DomainState>()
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
                    .borrow_mut::<crate::v8_host::DomainState>()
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
                    .borrow_mut::<crate::v8_host::DomainState>()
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

fn close_actor_instance(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    instances: &mut BTreeMap<u64, V8PreparedDefinition>,
    snapshot: &Mutex<SnapshotState>,
    owner_lease_live: bool,
    instance: u64,
    guest_available: bool,
) -> Result<(), V8ActorError> {
    let result = match instances.get(&instance) {
        Some(definition) if guest_available => {
            close_instance(runtime, isolate, instance, definition)
        }
        Some(definition) => {
            if let V8Workload::LoaderCatalogProvider { managed, .. } = &definition.config.workload {
                if let Some(bridge) = managed {
                    bridge.cancel_updates();
                }
                crate::v8_host::install_managed_loader_bridge(isolate, None);
            }
            crate::v8_host::remove_foreign_context_resources(isolate, instance);
            Ok(None)
        }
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
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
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
    let capability = crate::v8_host::portable_capability_actor_resources(isolate);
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
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    match &definition.config.workload {
        V8Workload::SharedModuleIdentity { label, fail: false } => runtime
            .block_on(evaluate_domain_disposal(isolate, instance, label))
            .map(Some),
        V8Workload::LoaderCatalogProvider { managed, .. } => {
            if let Some(bridge) = managed {
                bridge.cancel_updates();
            }
            crate::v8_host::install_managed_loader_bridge(isolate, None);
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
        V8Workload::PackageModulePlugin(_) => {
            let result =
                runtime.block_on(evaluate_package_module_plugin_disposal(isolate, instance));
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    isolate
        .op_state()
        .borrow_mut()
        .borrow_mut::<crate::v8_host::DomainState>()
        .t109_guest_checkpoint = Some(checkpoint.clone());
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-t109-disposer-{instance}.mjs"))?;
    let source = format!(
        r#"import {{ ops }} from 'cordis:internal-bridge';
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
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = ModuleSpecifier::from_file_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios/promise-effects.mjs"),
    )
    .map_err(|_| anyhow::anyhow!("Promise Effect fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-promise-effect-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ ops }} from 'cordis:internal-bridge';
import {{ configs, plugin, snapshot }} from {};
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
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = ModuleSpecifier::from_file_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios/iterator-effects.mjs"),
    )
    .map_err(|_| anyhow::anyhow!("iterator Effect fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-iterator-effect-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ ops }} from 'cordis:internal-bridge';
import {{ configs, plugin, snapshot }} from {};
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
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    let trace = domain
        .trace
        .take()
        .context("Promise Effect fixture did not publish a trace")?;
    Ok(crate::v8_host::FixtureEvaluation {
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
    first: crate::v8_host::ChildExternalClaim,
) {
    let expected = first.dispatch_batch.wait_all_dispatched();
    let batch = Arc::clone(&first.dispatch_batch);
    let child = first.child;
    let mut claims = vec![first];
    let context = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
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
    let is_confined = isolate
        .op_state()
        .borrow()
        .try_borrow::<crate::permissions::JsSandboxState>()
        .is_some();
    let fixture_name = if is_confined {
        None
    } else {
        Some("promise-effects.mjs")
    };
    let result = if let Some(turn) = turn {
        let result = evaluate_effect_cleanup(isolate, child, &tokens, fixture_name)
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
                Some(outcome) => Err(crate::v8_host::ChildApplyError(outcome.diagnostic.clone())),
                None => Err(crate::v8_host::ChildApplyError(
                    "child Effect outcome missing".into(),
                )),
            },
            Err(error) => Err(crate::v8_host::ChildApplyError(error.to_string())),
        };
        let _ = claim.outcome.send(outcome);
    }
}

async fn evaluate_effect_cleanup(
    isolate: &mut JsRuntime,
    instance: u64,
    tokens: &[u32],
    fixture_name: Option<&str>,
) -> anyhow::Result<()> {
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-effect-cleanup-{instance}-{}.mjs",
        tokens.first().copied().unwrap_or_default()
    ))?;
    let tokens_json = serde_json::to_string(tokens)?;
    let source = if let Some(fixture_name) = fixture_name {
        let fixture_root = std::env::var_os("CORDIS_DSH_EFFECT_FIXTURE_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios")
            });
        let fixture = ModuleSpecifier::from_file_path(fixture_root.join(fixture_name))
            .map_err(|_| anyhow::anyhow!("Effect fixture path is not a file URL"))?;
        let fixture_json = serde_json::to_string(fixture.as_str())?;
        format!(
            r#"import {{ ops }} from 'cordis:internal-bridge';
import {{ snapshot }} from {fixture_json};
const tokens = {tokens_json};
try {{
  const pending = tokens.map((token) => {{
    try {{
      const effect = ops.op_effect_callback_take(token);
      return Promise.resolve(Reflect.apply(effect, undefined, []));
    }} catch (error) {{
      return Promise.reject(error);
    }}
  }});
  const outcomes = await Promise.all(pending.map((promise) => promise.then(
    () => ({{ failed: false, diagnostic: '' }}),
    (error) => {{
      let diagnostic;
      try {{
        diagnostic = String(error?.message ?? error);
      }} catch {{
        diagnostic = 'JavaScript Effect cleanup threw an unprintable value';
      }}
      return {{ failed: true, diagnostic }};
    }},
  )));
  ops.op_record_effect_outcomes(outcomes);
}} finally {{
  ops.op_record_trace(snapshot());
}}
"#,
        )
    } else {
        format!(
            r#"import {{ ops }} from 'cordis:internal-bridge';
const tokens = {tokens_json};
const pending = tokens.map((token) => {{
  try {{
    const effect = ops.op_effect_callback_take(token);
    return Promise.resolve(Reflect.apply(effect, undefined, []));
  }} catch (error) {{
    return Promise.reject(error);
  }}
}});
const outcomes = await Promise.all(pending.map((promise) => promise.then(
  () => ({{ failed: false, diagnostic: '' }}),
  (error) => {{
    let diagnostic;
    try {{
      diagnostic = String(error?.message ?? error);
    }} catch {{
      diagnostic = 'JavaScript Effect cleanup threw an unprintable value';
    }}
    return {{ failed: true, diagnostic }};
  }},
)));
ops.op_record_effect_outcomes(outcomes);
"#,
        )
    };
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
        .await
        .context("load Effect cleanup module")?;
    evaluate_loaded_module(isolate, module, "Effect cleanup").await
}

fn empty_evaluation() -> crate::v8_host::FixtureEvaluation {
    crate::v8_host::FixtureEvaluation {
        trace: Value::Null,
        counters: crate::v8_host::LeakCounters {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    evaluate_named_fixture(isolate, instance, "event-mode", "event-modes.mjs", "run").await
}

async fn evaluate_event_errors(
    isolate: &mut JsRuntime,
    instance: u64,
    export_name: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = ModuleSpecifier::from_file_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios")
            .join(fixture_name),
    )
    .map_err(|_| anyhow::anyhow!("{label} fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!("file:///cordis-v8-{label}-{instance}.mjs"))?;
    let source = format!(
        "import {{ ops }} from 'cordis:internal-bridge';\nimport {{ {export_name} }} from {};\nops.op_record_trace(await {export_name}());\n",
        serde_json::to_string(fixture.as_str())?,
    );
    evaluate_fixture_source(isolate, label, specifier, source).await
}

async fn evaluate_fixture_source(
    isolate: &mut JsRuntime,
    label: &str,
    specifier: ModuleSpecifier,
    source: String,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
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
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    let trace = domain
        .trace
        .take()
        .with_context(|| format!("{label} fixture did not publish a trace"))?;
    Ok(crate::v8_host::FixtureEvaluation {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    evaluate_named_fixture(isolate, instance, "bail", "bail-waterfall.mjs", "runBail").await
}

async fn evaluate_waterfall(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
    let domain = state.borrow::<crate::v8_host::DomainState>();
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    evaluate_named_fixture(isolate, instance, "around-next", "around-next.mjs", "run").await
}

async fn evaluate_around_next_failure(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
    export_name: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
            .borrow_mut::<crate::v8_host::DomainState>()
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
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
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
        r#"import {{ ops }} from 'cordis:internal-bridge';
import plugin, {{ successConfig, failureConfig, takeCheckpoint }} from {};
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
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/function-plugin.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("function Plugin fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-function-plugin-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ ops }} from 'cordis:internal-bridge';
import {{ takeCheckpoint }} from {};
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
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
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

#[cfg(test)]
#[path = "actor/portable_crash_tests.rs"]
mod portable_crash_tests;

#[cfg(test)]
#[path = "actor/cleanup_progress_tests.rs"]
mod cleanup_progress_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "actor/t059_tests.rs"]
mod t059_tests;
