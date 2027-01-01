use crate::*;
use anyhow::{Context as _, Result};
use cordis_core::__internal::{
    ForeignRegistryIdentity, PortableAdmittedCall, PortableCallEnvelope, PortableCallReservation,
    PortableCapabilityEndpoint, PortableCapabilityEnvelope, PortableCapabilityOwned,
    PortableCapabilityRef, PortableStreamReceiver, PortableStreamSender, RetainedSpawnOutcome,
    capture_foreign_context, detach_completion, foreign_registry_identity_referenced,
    fresh_foreign_registry_identity, replace_foreign_registry_alias,
    replace_foreign_registry_identity, resolve_foreign_registry_identity,
    spawn_prepared_retaining_initial_failure,
};
use cordis_core::effect_group::{EffectGroup, EffectGroupRegistration, EffectGroupStrategy};
use cordis_core::event::{
    ListenerOptions, ListenerRegistration, ListenerRegistrationError, ListenerRegistrationId, Next,
    PortableAroundFailure, PortableEventFailure, PortableNext, PortableNextError, around,
    responder,
};
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServicePublication, ExecutorLocalSetError, ExecutorLocalValue,
    PortableExecutionDomain,
};
use cordis_core::sync_dispatch::{SyncDispatchError, SyncDispatchSession};
use cordis_core::{
    Context, FiberHandle, FiberId, FiberState, InjectSpec, Plugin, PreparedChange, PreparedPlugin,
};
use cordis_core::{Event, QueryOutcome, Routing};
use cordis_foreign::{
    ExecutorFuture, ForeignChildSpawnOutcome, ForeignContext, ForeignEventRegistrationError,
    ForeignFiberProjection, ForeignGenerationHandle, ForeignInstance, ForeignMixinError,
    ForeignMixinRegistration, ForeignPlugin, ForeignPortableWaterfallProgress,
    ForeignPortableWaterfallTail, PluginExecutor,
};
use deno_core::error::ModuleLoaderError;
use deno_core::{
    FsModuleLoader, JsRuntime, ModuleLoadOptions, ModuleLoadReferrer, ModuleLoadResponse,
    ModuleLoader, ModuleSource, ModuleSourceCode, ModuleSpecifier, ModuleType, OpState,
    ResolutionKind, RuntimeOptions, extension, op2, resolve_import, v8,
};
use parking_lot::Mutex;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::Instant;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

#[path = "actor.rs"]
mod actor;
#[path = "compatibility_module_loader.rs"]
mod compatibility_module_loader;
use compatibility_module_loader::*;
#[path = "domain_retirement.rs"]
mod domain_retirement;
use domain_retirement::*;
#[path = "child_ops.rs"]
mod child_ops;
#[path = "portable_ops.rs"]
mod portable_ops;
use child_ops::*;
#[path = "event_ops.rs"]
mod event_ops;
use event_ops::*;
#[path = "service_ops.rs"]
mod service_ops;
use portable_ops::*;
use service_ops::*;
#[cfg(target_os = "linux")]
#[path = "native_descriptors.rs"]
mod native_descriptors;
#[cfg(feature = "node-compat")]
#[path = "node_host.rs"]
mod node_host;
#[path = "package_graph.rs"]
mod package_graph;

pub use actor::{
    V8CompatibilityDomainOptions, V8EnvironmentProfile, V8LoaderBuiltinEntry, V8LoaderCatalogEntry,
    V8ManagedLoaderBridge, V8PackageConfigScopeBinding, V8PackageConfigSourceAdapter,
    V8PackageModulePlugin,
};
pub use package_graph::{
    HostExternal, PackageGraphError, PackageGraphPhase, PackageInput, PreparedPackageGraph,
};

pub use actor::{
    V8ActorBarrier, V8ActorError, V8ActorEvent, V8ActorExecutor, V8ActorPhase, V8ActorSnapshot,
    V8ActorTerminal, V8CompatibilityDomainId, V8ComponentShape, V8ConfigScenario,
    V8DiagnosticLocation, V8GuestConfig, V8HostDiagnostic, V8IteratorEffectMode,
    V8PreparedDefinition, V8PromiseEffectMode, V8SourceMapStatus,
};

pub(crate) const INTERNAL_BRIDGE_SPECIFIER: &str = "cordis:internal-bridge";
pub(crate) const INTERNAL_BRIDGE_SOURCE: &str = include_str!("internal_bridge.js");
const HOST_SPECIFIER: &str = "cordis:host";
const DSH_PACKAGE_SERVICE_SPECIFIER: &str = "cordis:internal-dsh-package-service";
const PUBLIC_SPECIFIER: &str = "cordis:public";
const PUBLIC_SOURCE: &str = include_str!("public.js");
const PORTABLE_SPECIFIER: &str = "cordis:internal-portable";
const PORTABLE_SOURCE: &str = include_str!("portable.js");
const HOST_SOURCE: &str = include_str!("host.js");

fn host_source() -> std::borrow::Cow<'static, str> {
    const BRIDGE_PRELUDE: &str = "import { core as __cordisBridgeCore, ops as __cordisBridgeOps, timerOwnership as __cordisBridgeTimerOwnership } from 'cordis:internal-bridge';\n";
    #[cfg(feature = "test-support")]
    {
        std::borrow::Cow::Owned(format!(
            "{BRIDGE_PRELUDE}{}{}",
            HOST_SOURCE.replace(
                "/* cordis-test-support:waterfall-second-resume */",
                r#"if (ops.op_test_take_double_waterfall_resume()) {
    const second = await ops.op_context_portable_event_waterfall_resume(suspended.suspension, outcome)
    ops.op_record_trace({ portableEventSecondResume: second })
  }"#,
            ),
            r#"
export function abandonOnceOutcomeForTest(ctx, mode) {
  const step = ops.op_event_start(recordOf(ctx).handle, mode, 0)
  if (step.status !== 'pending' || step.invocations.length !== 1) {
    throw new Error('expected exactly one pending listener')
  }
  if (!ops.op_test_abandon_event_session(step.session)) {
    throw new Error('expected a live dispatch session')
  }
  return ops.op_event_resume(step.session, [invocationOutcome(step.invocations[0], false)])
}
"#
        ))
    }
    #[cfg(not(feature = "test-support"))]
    {
        std::borrow::Cow::Owned(format!("{BRIDGE_PRELUDE}{HOST_SOURCE}"))
    }
}

const LOADER_SPECIFIER: &str = "cordis:loader";
const LOADER_SOURCE: &str = include_str!("loader.js");
const MINIMAL_ENVIRONMENT_PROFILE: &str = "minimal";

pub(crate) type InitialActivatedChild = (
    ForeignContext,
    EffectGroup,
    oneshot::Sender<ChildApplyOutcome>,
);

pub(crate) type ClaimedDispatchedBatch = (u64, Vec<(u32, oneshot::Sender<ChildApplyOutcome>)>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
/// Resources retained by the compatibility domain after one probe.
pub struct LeakCounters {
    /// Number of explicit Rust runtimes created during the probe.
    pub created_runtimes: u64,
    /// Rust runtimes still retained by the bridge.
    pub live_runtimes: usize,
    /// Maximum number of distinct Rust runtimes retained concurrently.
    pub peak_live_runtimes: usize,
    /// Rust Context handles still retained by the bridge.
    pub live_context_handles: usize,
    /// Guest callbacks retained by the bridge; unavailable until callbacks exist.
    pub live_js_callbacks: Option<usize>,
    /// Non-Context guest resources retained by the bridge; unavailable until resources exist.
    pub live_resources: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Raw timing samples for one compatibility-domain probe.
pub struct Measurements {
    /// V8 isolate plus deno_core runtime construction.
    pub actor_isolate_start_us: u64,
    /// Compatibility-domain construction; currently the same construction stage.
    pub compatibility_domain_creation_us: u64,
    /// Each explicit `new Context()` Rust runtime allocation.
    pub explicit_runtime_create_us: Vec<u64>,
    /// First plugin apply, absent until plugin support exists.
    pub first_apply_us: Option<u64>,
    /// Loading and evaluating both unchanged fixture graphs.
    pub module_evaluation_us: u64,
    /// Linux resident set after fixture evaluation.
    pub steady_rss_kib: Option<u64>,
    /// Synchronous Context derivation bridge calls.
    pub sync_bridge_us: Vec<u64>,
    /// Async bridge sample, absent until an async semantic op exists.
    pub async_bridge_us: Option<u64>,
    /// Hard interruption sample, absent until interruption exists.
    pub interrupt_latency_us: Option<u64>,
    /// Root-runtime terminal cleanup samples.
    pub cleanup_us: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Observable trace, leak counters and measurements from one probe.
pub struct ProbeReport {
    /// Fixture result serialized exactly as the official oracle runner does.
    pub trace: Value,
    /// Resource counts after both fixture roots are disposed.
    pub counters: LeakCounters,
    /// Raw single-run timings.
    pub measurements: Measurements,
    /// Raw nanosecond samples for synchronous Context derivation bridge calls.
    #[serde(default)]
    pub sync_bridge_ns: Vec<u64>,
}

#[derive(Default)]
pub(crate) struct ProbeTimingCollector {
    pub(crate) runtime_create_us: Vec<u64>,
    pub(crate) bridge_ns: Vec<u64>,
    pub(crate) cleanup_us: Vec<u64>,
}

pub(crate) struct FixtureEvaluation {
    pub(crate) trace: Value,
    pub(crate) counters: LeakCounters,
    pub(crate) live_dispatch_sessions: usize,
    pub(crate) live_event_callbacks: usize,
    pub(crate) live_event_registrations: usize,
    pub(crate) terminal_ledger: DomainResourceLedger,
    pub(crate) module_evaluation_us: u64,
    pub(crate) runtime_create_us: Vec<u64>,
    pub(crate) bridge_ns: Vec<u64>,
    pub(crate) cleanup_us: Vec<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DomainResourceLedger {
    pub(crate) context_handles: usize,
    pub(crate) runtimes: usize,
    pub(crate) runtime_owners: usize,
    pub(crate) foreign_contexts: usize,
    pub(crate) child_fibers: usize,
    pub(crate) pending_child_fibers: usize,
    pub(crate) child_realms: usize,
    pub(crate) registry_identities: usize,
    pub(crate) root_projections: usize,
    pub(crate) fiber_projections: usize,
    pub(crate) js_registry_projections: usize,
    pub(crate) js_child_projections: usize,
    pub(crate) js_root_projections: usize,
    pub(crate) effect_generations: usize,
    pub(crate) root_effect_groups: usize,
    pub(crate) effect_callbacks: usize,
    pub(crate) effect_children: usize,
    pub(crate) effect_replies: usize,
    pub(crate) external_effect_claims: usize,
    pub(crate) external_effect_bridge_handles: usize,
    pub(crate) event_callbacks: usize,
    pub(crate) event_hubs: usize,
    pub(crate) dispatch_sessions: usize,
    pub(crate) pending_invocations: usize,
    pub(crate) consumed_next_tokens: usize,
    pub(crate) function_plugin_effects: usize,
    pub(crate) prepared_config_values: usize,
    pub(crate) package_graph_leases: usize,
    pub(crate) package_graph_owners: usize,
    pub(crate) service_values: usize,
    pub(crate) portable_references: usize,
    pub(crate) portable_providers: usize,
    pub(crate) portable_provider_invocations: usize,
    pub(crate) portable_capability_owned: usize,
    pub(crate) portable_capability_refs: usize,
    pub(crate) portable_capability_senders: usize,
    pub(crate) portable_capability_receivers: usize,
    pub(crate) portable_event_callbacks: usize,
    pub(crate) portable_event_invocation: usize,
    pub(crate) portable_event_waterfalls: usize,
    pub(crate) portable_event_next: usize,
    pub(crate) portable_event_next_failures: usize,
    pub(crate) portable_event_failure_receipts: usize,
    pub(crate) root_service_publications: usize,
    pub(crate) mixin_registrations: usize,
    pub(crate) loader_entries: usize,
    pub(crate) diagnostic_records: usize,
    pub(crate) active_instance: usize,
    pub(crate) effect_outcomes: usize,
    pub(crate) pending_trace: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) environment_timers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fetch_bodies: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fetch_readers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fetch_requests: Option<usize>,
}

impl DomainResourceLedger {
    pub(crate) fn is_zero(&self) -> bool {
        let mut normalized = self.clone();
        if normalized.environment_timers == Some(0) {
            normalized.environment_timers = None;
        }
        if normalized.fetch_bodies == Some(0) {
            normalized.fetch_bodies = None;
        }
        if normalized.fetch_readers == Some(0) {
            normalized.fetch_readers = None;
        }
        if normalized.fetch_requests == Some(0) {
            normalized.fetch_requests = None;
        }
        normalized == Self::default()
    }
}

pub(crate) struct ContextHandle {
    pub(crate) runtime: u64,
    pub(crate) context: Context,
    pub(crate) root_projection: u32,
}

pub(crate) struct ForeignContextRecord {
    pub(crate) projection_generation: u32,
    pub(crate) context: ForeignContext,
    pub(crate) generation: ForeignGenerationHandle,
    pub(crate) fiber: ForeignFiberProjection,
    pub(crate) root_projection: u32,
}

pub(crate) struct PortableReferenceRecord {
    pub(crate) instance: u64,
    pub(crate) service: String,
    pub(crate) reference: Arc<PortableServiceRef>,
}

pub(crate) struct PortableProviderRecord {
    pub(crate) instance: u64,
    pub(crate) callback: v8::Global<v8::Function>,
}

pub(crate) struct PortableCapabilityOwnedRecord {
    pub(crate) instance: u64,
    pub(crate) descriptor: PortableContractProjection,
    pub(crate) owned: PortableCapabilityOwned,
}

pub(crate) struct PortableCapabilityRefRecord {
    pub(crate) instance: u64,
    pub(crate) service: String,
    pub(crate) reference: Arc<PortableCapabilityRef>,
}

pub(crate) struct PortableCapabilitySenderRecord {
    pub(crate) instance: u64,
    pub(crate) pair: u64,
    pub(crate) service: String,
    pub(crate) sender: Arc<PortableStreamSender>,
}

pub(crate) struct V8StreamReceiver {
    pub(crate) inner: PortableStreamReceiver,
    pub(crate) receive_gate: tokio::sync::Semaphore,
}

impl V8StreamReceiver {
    pub(crate) fn new(inner: PortableStreamReceiver) -> Self {
        Self {
            inner,
            receive_gate: tokio::sync::Semaphore::new(1),
        }
    }
}

pub(crate) struct PortableCapabilityReceiverRecord {
    pub(crate) instance: u64,
    pub(crate) pair: u64,
    pub(crate) service: String,
    pub(crate) receiver: Arc<V8StreamReceiver>,
}

#[cfg(feature = "test-support")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PortableStreamPairRefusalProjection {
    pub(crate) cross_pair_rejected: bool,
    pub(crate) missing_pair_rejected: bool,
}

pub(crate) struct PortableEventCallbackRecord {
    pub(crate) instance: u64,
    pub(crate) callback: v8::Global<v8::Function>,
    pub(crate) registration: Option<cordis_core::event::ListenerRegistrationId>,
}

pub(crate) struct PortableEventRegistrationRecord {
    pub(crate) instance: u64,
    pub(crate) callback: u32,
    pub(crate) event: String,
    pub(crate) registration: Option<ListenerRegistration>,
}

#[derive(Clone, Copy)]
pub(crate) enum PortableEventCallbackKind {
    Observer,
    Mapper,
    Query,
    Around,
}

pub(crate) struct V8PortableEventQueryEndpoint {
    pub(crate) instance: u64,
    pub(crate) callback: u32,
    pub(crate) commands: actor::ActorCommandSender,
    pub(crate) actor_callback_active: Arc<AtomicBool>,
}

pub(crate) struct V8PortableEventAroundEndpoint {
    pub(crate) instance: u64,
    pub(crate) callback: u32,
    pub(crate) commands: actor::ActorCommandSender,
    pub(crate) actor_callback_active: Arc<AtomicBool>,
}

struct PortableEventCancellation(Option<tokio::sync::oneshot::Sender<()>>);

impl PortableEventCancellation {
    fn disarm(&mut self) {
        self.0.take();
    }
}

impl Drop for PortableEventCancellation {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            let _ = cancel.send(());
        }
    }
}

impl cordis_core::event::PortableQueryEndpoint for V8PortableEventQueryEndpoint {
    fn invoke(&self, args: ValuePacket) -> cordis_core::event::PortableQueryFuture {
        if self.actor_callback_active.load(Ordering::Acquire) {
            return Box::pin(async {
                Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                    "the V8 compatibility domain cannot reenter its active Event callback".into(),
                ))
            });
        }
        let (reply, completion) = tokio::sync::oneshot::channel();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        if self
            .commands
            .send(actor::ActorCommand::InvokePortableEventQuery {
                instance: self.instance,
                callback: self.callback,
                args,
                cancelled,
                reply,
            })
            .is_err()
        {
            return Box::pin(async {
                Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                    "V8 Event actor is unavailable".into(),
                ))
            });
        }
        Box::pin(async move {
            let mut cancel = PortableEventCancellation(Some(cancel));
            let outcome = completion.await.unwrap_or_else(|_| {
                Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                    "V8 Event actor closed before completing the listener".into(),
                ))
            });
            cancel.disarm();
            outcome
        })
    }
}

impl cordis_core::event::PortableAroundEndpoint for V8PortableEventAroundEndpoint {
    fn invoke(
        &self,
        args: ValuePacket,
        next: PortableNext,
    ) -> cordis_core::event::PortableAroundFuture {
        if self.actor_callback_active.load(Ordering::Acquire) {
            return Box::pin(async {
                Err(PortableAroundFailure::ExecutorLifecycle(
                    "the V8 compatibility domain cannot reenter its active Event callback".into(),
                ))
            });
        }
        let (reply, completion) = tokio::sync::oneshot::channel();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        if self
            .commands
            .send(actor::ActorCommand::InvokePortableEventAround {
                instance: self.instance,
                callback: self.callback,
                args,
                next,
                cancelled,
                reply,
            })
            .is_err()
        {
            return Box::pin(async {
                Err(PortableAroundFailure::ExecutorLifecycle(
                    "V8 Event actor is unavailable".into(),
                ))
            });
        }
        Box::pin(async move {
            let mut cancel = PortableEventCancellation(Some(cancel));
            let outcome = completion.await.unwrap_or_else(|_| {
                Err(PortableAroundFailure::ExecutorLifecycle(
                    "V8 Event actor closed before completing the listener".into(),
                ))
            });
            cancel.disarm();
            outcome
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PortableProviderInvocationProjection {
    pub(crate) invocation: String,
    pub(crate) instance: String,
    pub(crate) provider: u32,
    pub(crate) request: PortablePacketProjection,
    pub(crate) owners: Vec<PortableCapabilityOwnerProjection>,
    pub(crate) borrows: Vec<u32>,
    pub(crate) senders: Vec<u32>,
    pub(crate) receivers: Vec<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PortableEventInvocationProjection {
    pub(crate) invocation: u32,
    pub(crate) callback: u32,
    pub(crate) request: PortablePacketProjection,
    pub(crate) next: Option<u32>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(crate) enum PortableEventCallbackOutcomeProjection {
    Miss,
    Ok { packet: PortablePacketProjection },
    Error { code: String, message: String },
    Panic { diagnostic: String },
    Next { receipt: u32 },
}

pub(crate) enum PortableEventCallbackOutcome {
    Miss,
    Ok(ValuePacket),
    Domain(PortableEventFailure),
    RuntimePanic(String),
    Next(PortableAroundFailure),
}

pub(crate) struct V8PortableEndpoint {
    pub(crate) instance: u64,
    pub(crate) provider: u32,
    pub(crate) commands: actor::ActorCommandSender,
    pub(crate) invocations: Arc<PortableInvocationRegistry>,
    pub(crate) capability_handles: Arc<AtomicU32>,
}

struct PortableInvocationState {
    finished: bool,
    result: Option<Result<ValuePacket, PortableServiceFailure>>,
}

pub(crate) struct PortableInvocationCompletion {
    pub(crate) cancelled: tokio::sync::watch::Sender<bool>,
    state: Mutex<PortableInvocationState>,
    ready: parking_lot::Condvar,
    waker: futures::task::AtomicWaker,
}

pub(crate) struct PortableInvocationRegistry {
    pub(crate) domain: PortableExecutionDomain,
    next: AtomicU64,
    state: Mutex<PortableInvocationRegistryState>,
    pub(crate) snapshot: Arc<Mutex<actor::SnapshotState>>,
}

#[derive(Default)]
struct PortableInvocationRegistryState {
    pending: BTreeMap<u64, Arc<PortableInvocationCompletion>>,
}

impl PortableInvocationRegistry {
    pub(crate) fn new(snapshot: Arc<Mutex<actor::SnapshotState>>) -> Self {
        Self {
            domain: PortableExecutionDomain::serialized_with_cross_domain_parking(),
            next: AtomicU64::new(0),
            state: Mutex::new(PortableInvocationRegistryState::default()),
            snapshot,
        }
    }

    pub(crate) fn begin(&self) -> (u64, Arc<PortableInvocationCompletion>) {
        let invocation =
            cordis_core::__internal::fetch_checked_add_one_u64(&self.next, Ordering::Relaxed)
                .expect("portable invocation identity overflow")
                + 1;
        let completion = Arc::new(PortableInvocationCompletion::new());
        let mut state = self.state.lock();
        let previous = state.pending.insert(invocation, Arc::clone(&completion));
        assert!(previous.is_none(), "portable invocation identity collision");
        self.snapshot.lock().live_portable_invocations = state.pending.len();
        (invocation, completion)
    }

    pub(crate) fn cancellation(&self, invocation: u64) -> tokio::sync::watch::Receiver<bool> {
        self.state.lock().pending[&invocation].cancelled.subscribe()
    }

    pub(crate) fn accepts_outcome(&self, invocation: u64) -> bool {
        self.state
            .lock()
            .pending
            .get(&invocation)
            .is_some_and(|completion| !*completion.cancelled.borrow())
    }

    pub(crate) fn complete(
        &self,
        invocation: u64,
        result: Result<ValuePacket, PortableServiceFailure>,
    ) {
        let mut state = self.state.lock();
        let Some(completion) = state.pending.remove(&invocation) else {
            return;
        };
        self.snapshot.lock().live_portable_invocations = state.pending.len();
        drop(state);
        completion.complete(result);
    }

    pub(crate) fn fail_all(&self, code: &str, message: &str) {
        let mut state = self.state.lock();
        let pending = std::mem::take(&mut state.pending);
        self.snapshot.lock().live_portable_invocations = state.pending.len();
        drop(state);
        for completion in pending.into_values() {
            completion.complete(Err(PortableServiceFailure {
                code: code.into(),
                message: message.into(),
                receipt: None,
                status: None,
            }));
        }
    }
}

#[cfg(test)]
mod portable_invocation_registry_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn registry() -> (
        Arc<PortableInvocationRegistry>,
        Arc<Mutex<actor::SnapshotState>>,
    ) {
        let snapshot = Arc::new(Mutex::new(actor::SnapshotState::default()));
        (
            Arc::new(PortableInvocationRegistry::new(Arc::clone(&snapshot))),
            snapshot,
        )
    }

    fn wait_until_state_transaction_is_blocked_on_snapshot(registry: &PortableInvocationRegistry) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while registry.state.try_lock().is_some() {
            assert!(
                Instant::now() < deadline,
                "registry transaction never acquired its state lock"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn begin_holds_state_until_its_snapshot_commit() {
        let (registry, snapshot) = registry();
        let snapshot_guard = snapshot.lock();
        let begin_registry = Arc::clone(&registry);
        let begin = std::thread::spawn(move || begin_registry.begin());
        wait_until_state_transaction_is_blocked_on_snapshot(&registry);
        assert!(registry.state.try_lock().is_none());
        drop(snapshot_guard);
        let (_, completion) = begin.join().unwrap();
        registry.fail_all("portable/test-crash", "test crash");
        assert!(completion.state.lock().finished);
        assert!(registry.state.lock().pending.is_empty());
        assert_eq!(snapshot.lock().live_portable_invocations, 0);
    }

    #[test]
    fn complete_holds_state_until_its_snapshot_commit() {
        let (registry, snapshot) = registry();
        let (invocation, completion) = registry.begin();
        let snapshot_guard = snapshot.lock();
        let complete_registry = Arc::clone(&registry);
        let complete = std::thread::spawn(move || {
            complete_registry.complete(
                invocation,
                Ok(ValuePacket {
                    root: 0,
                    nodes: vec![cordis_core::service::PortableValueNode::Unit],
                }),
            )
        });
        wait_until_state_transaction_is_blocked_on_snapshot(&registry);
        assert!(registry.state.try_lock().is_none());
        drop(snapshot_guard);
        complete.join().unwrap();
        registry.fail_all("portable/test-crash", "test crash");
        assert!(completion.state.lock().finished);
        assert!(registry.state.lock().pending.is_empty());
        assert_eq!(snapshot.lock().live_portable_invocations, 0);
    }
}

impl PortableInvocationCompletion {
    fn new() -> Self {
        Self {
            state: Mutex::new(PortableInvocationState {
                finished: false,
                result: None,
            }),
            cancelled: tokio::sync::watch::Sender::new(false),
            ready: parking_lot::Condvar::new(),
            waker: futures::task::AtomicWaker::new(),
        }
    }

    pub(crate) fn complete(&self, result: Result<ValuePacket, PortableServiceFailure>) {
        let mut state = self.state.lock();
        if state.finished {
            return;
        }
        state.finished = true;
        state.result = Some(result);
        drop(state);
        self.ready.notify_all();
        self.waker.wake();
    }
}

pub(crate) struct V8PortableInvocation {
    pub(crate) completion: Arc<PortableInvocationCompletion>,
}

impl Future for V8PortableInvocation {
    type Output = Result<ValuePacket, PortableServiceFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<Self::Output> {
        self.completion.waker.register(context.waker());
        let mut state = self.completion.state.lock();
        match state.result.take() {
            Some(result) => Poll::Ready(result),
            None => Poll::Pending,
        }
    }
}

impl Drop for V8PortableInvocation {
    fn drop(&mut self) {
        if self.completion.state.lock().finished {
            return;
        }
        self.completion.cancelled.send_replace(true);
        let wait = || {
            let mut state = self.completion.state.lock();
            while !state.finished {
                self.completion.ready.wait(&mut state);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime)
                if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread => {}
            Ok(_) => tokio::task::block_in_place(wait),
            Err(_) => wait(),
        }
    }
}

fn reserve_contiguous_u32_handles(
    counter: &AtomicU32,
    counts: [usize; 4],
) -> Result<[Vec<u32>; 4], PortableServiceFailure> {
    let exhausted = || PortableServiceFailure {
        code: "portable/representation-exhausted".into(),
        message: "V8 capability representation space exhausted".into(),
        receipt: None,
        status: None,
    };
    let mut total_u32 = 0_u32;
    let mut lens = [0_u32; 4];
    for (idx, count) in counts.into_iter().enumerate() {
        let len = u32::try_from(count).map_err(|_| exhausted())?;
        total_u32 = total_u32.checked_add(len).ok_or_else(exhausted)?;
        lens[idx] = len;
    }
    if total_u32 == 0 {
        return Ok([Vec::new(), Vec::new(), Vec::new(), Vec::new()]);
    }
    let mut cur = counter.load(Ordering::Relaxed);
    let base = loop {
        let next = cur.checked_add(total_u32).ok_or_else(exhausted)?;
        match counter.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => break cur,
            Err(actual) => cur = actual,
        }
    };
    let mut cursor = base;
    Ok(lens.map(|len| {
        (0..len)
            .map(|_| {
                cursor += 1;
                cursor
            })
            .collect()
    }))
}

impl PortableServiceEndpoint for V8PortableEndpoint {
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture {
        let commands = self.commands.clone();
        let instance = self.instance;
        let provider = self.provider;
        let (invocation, completion) = self.invocations.begin();
        if commands
            .send(actor::ActorCommand::InvokePortable {
                invocation,
                instance,
                provider,
                request,
            })
            .is_err()
        {
            self.invocations.complete(
                invocation,
                Err(PortableServiceFailure {
                    code: "portable/js-provider-unavailable".into(),
                    message: "V8 provider actor is unavailable".into(),
                    receipt: None,
                    status: None,
                }),
            );
        }
        Box::pin(V8PortableInvocation { completion })
    }

    fn reserve_call(
        &self,
        envelope: &PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        let [owners, borrows, senders, receivers] = reserve_contiguous_u32_handles(
            &self.capability_handles,
            [
                envelope.transfer_count(),
                envelope.borrow_count(),
                envelope.stream_sender_count(),
                envelope.stream_receiver_count(),
            ],
        )?;
        let commands = self.commands.clone();
        let invocations = Arc::clone(&self.invocations);
        let instance = self.instance;
        let provider = self.provider;
        Ok(PortableCallReservation::new(move |call| {
            let (invocation, completion) = invocations.begin();
            if commands
                .send(actor::ActorCommand::InvokePortableCapabilities {
                    invocation,
                    instance,
                    provider,
                    call,
                    owners,
                    borrows,
                    senders,
                    receivers,
                })
                .is_err()
            {
                invocations.complete(
                    invocation,
                    Err(PortableServiceFailure {
                        code: "portable/js-provider-unavailable".into(),
                        message: "V8 provider actor is unavailable".into(),
                        receipt: None,
                        status: None,
                    }),
                );
            }
            Box::pin(V8PortableInvocation { completion })
        }))
    }
}

impl PortableCapabilityEndpoint for V8PortableEndpoint {
    fn invoke(&self, request: ValuePacket) -> cordis_core::__internal::PortableCapabilityFuture {
        PortableServiceEndpoint::invoke(self, request)
    }
}

pub(crate) fn retain_event_failure_receipt(
    domain: &mut DomainState,
    instance: u64,
    registration: ListenerRegistrationId,
) -> Result<Option<u32>, deno_error::JsErrorBox> {
    if !domain.is_foreign_instance_live(instance) {
        return Ok(None);
    }
    let receipt = domain
        .next_event_failure_receipt
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("Event failure receipt overflow"))?;
    domain.next_event_failure_receipt = receipt;
    let previous = domain.insert_event_failure_receipt(receipt, instance, registration);
    assert!(previous.is_none(), "Event failure receipt collision");
    Ok(Some(receipt))
}

pub(crate) fn project_waterfall_error(
    state: &Rc<RefCell<OpState>>,
    instance: u64,
    error: PortableWaterfallSuspensionError,
) -> Result<PortableEventErrorProjection, deno_error::JsErrorBox> {
    let registration = match &error {
        PortableWaterfallSuspensionError::Dispatch(DispatchError::Invocation(failure)) => {
            failure.registration_id().cloned()
        }
        _ => None,
    };
    let mut projection: PortableEventErrorProjection = error.into();
    if let Some(registration) = registration {
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<DomainState>();
        projection.receipt = retain_event_failure_receipt(domain, instance, registration)?;
    }
    Ok(projection)
}

pub(crate) struct ForeignEffectGeneration {
    pub(crate) generation: ForeignGenerationHandle,
    pub(crate) group: EffectGroup,
    pub(crate) target: EffectDispatchTarget,
    pub(crate) dispatch_batch: Arc<EffectDispatchBatch>,
    pub(crate) sync_activation_failure: bool,
}

#[derive(Clone)]
pub(crate) enum EffectDispatchTarget {
    Actor {
        commands: actor::ActorCommandSender,
        next_barrier: Arc<parking_lot::Mutex<Option<actor::V8ActorBarrier>>>,
    },
    Child {
        events: Arc<ChildActivationQueue>,
        external_events: Arc<ChildExternalClaimQueue>,
        direct: Arc<AtomicBool>,
    },
}

pub(crate) struct ChildExternalClaim {
    pub(crate) child: u64,
    pub(crate) token: u32,
    pub(crate) dispatch_batch: Arc<EffectDispatchBatch>,
    pub(crate) outcome: tokio::sync::oneshot::Sender<ChildApplyOutcome>,
}

pub(crate) struct GuestEffectHandle {
    pub(crate) owner: GuestResourceOwner,
    pub(crate) callback: Option<v8::Global<v8::Function>>,
    pub(crate) children: Vec<v8::Global<v8::Function>>,
    pub(crate) compound: bool,
    pub(crate) registration: Option<EffectGroupRegistration>,
    pub(crate) dispatch_batch: Arc<EffectDispatchBatch>,
}

#[derive(Default)]
struct EffectDispatchState {
    active: usize,
    dispatched: usize,
}

/// Engine coordination metadata for callbacks already claimed by one core drain.
#[derive(Default)]
pub(crate) struct EffectDispatchBatch {
    state: parking_lot::Mutex<EffectDispatchState>,
    ready: parking_lot::Condvar,
    async_ready: tokio::sync::Notify,
}

impl EffectDispatchBatch {
    pub(crate) fn register(&self) {
        let mut state = self.state.lock();
        state.active = state
            .active
            .checked_add(1)
            .expect("EffectDispatchBatch active count overflow");
    }

    pub(crate) fn disarm(&self) {
        {
            let mut state = self.state.lock();
            state.active = state
                .active
                .checked_sub(1)
                .expect("EffectDispatchBatch active count underflow");
            self.ready.notify_all();
        }
        self.async_ready.notify_waiters();
    }

    pub(crate) fn mark_dispatched(&self) {
        {
            let mut state = self.state.lock();
            state.dispatched = state
                .dispatched
                .checked_add(1)
                .expect("EffectDispatchBatch dispatched count overflow");
            self.ready.notify_all();
        }
        self.async_ready.notify_waiters();
    }

    pub(crate) async fn wait_all_dispatched_async(&self) -> usize {
        loop {
            let notified = self.async_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock();
                if state.dispatched >= state.active {
                    return state.active;
                }
            }
            notified.await;
        }
    }

    pub(crate) fn wait_all_dispatched(&self) -> usize {
        run_blocking_wait(|| {
            let mut state = self.state.lock();
            while state.dispatched < state.active {
                self.ready.wait(&mut state);
            }
            state.active
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuestEffectOutcome {
    pub(crate) failed: bool,
    pub(crate) diagnostic: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum GuestResourceOwner {
    Context(u32),
    Foreign(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ConsumedTokenOwner {
    StandaloneRuntime(u64),
    ForeignInstance(u64),
}

pub(crate) struct ServiceValueRecord {
    pub(crate) owner: GuestResourceOwner,
    pub(crate) value: v8::Global<v8::Value>,
}

pub(crate) struct RootServicePublication {
    pub(crate) handle: u32,
    pub(crate) name: String,
    pub(crate) value: ExecutorLocalValue,
    pub(crate) publication: ExecutorLocalServicePublication,
}

pub(crate) struct LoaderEntryRecord {
    pub(crate) child: u64,
    pub(crate) name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForeignMixinProjection {
    pub(crate) source: String,
    pub(crate) key: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForeignMixinRegisterOutcome {
    pub(crate) token: Option<NonZeroU32>,
    pub(crate) conflict: Option<String>,
}

pub(crate) struct ForeignMixinRecord {
    pub(crate) owner: u64,
    pub(crate) source: String,
    pub(crate) count: usize,
    pub(crate) registration: ForeignMixinRegistration,
}

pub(crate) struct ChildRecord {
    pub(crate) owner_instance: Option<u64>,
    pub(crate) parent_child: Option<u64>,
    pub(crate) registry_identity: u32,
    pub(crate) context: ForeignContext,
    pub(crate) activation: Arc<ChildActivationQueue>,
    pub(crate) outcome:
        Option<tokio::sync::oneshot::Sender<std::result::Result<(), ChildApplyError>>>,
    pub(crate) result: Option<Arc<ChildResultSlot>>,
    pub(crate) last_error: Option<String>,
    pub(crate) executor: Arc<ChildExecutor>,
    pub(crate) name: String,
    pub(crate) handle: Option<FiberHandle>,
    pub(crate) effect_close_started: bool,
    pub(crate) direct_effect_bridge: Arc<AtomicBool>,
    pub(crate) pending_effect_terminal: Option<ChildStart>,
}

pub(crate) struct PendingChildRecord {
    pub(crate) owner_instance: Option<u64>,
    pub(crate) parent_child: Option<u64>,
    pub(crate) registry_identity: u32,
    pub(crate) root_projection: u32,
    pub(crate) activation: Arc<ChildActivationQueue>,
    pub(crate) executor: Arc<ChildExecutor>,
    pub(crate) name: String,
    pub(crate) handle: FiberHandle,
}

pub(crate) struct RegistryIdentityRecord {
    pub(crate) identity: ForeignRegistryIdentity,
    pub(crate) root_projection: u32,
}

pub(crate) enum ChildStart {
    Activated {
        context: ForeignContext,
        effects: EffectGroup,
        outcome: tokio::sync::oneshot::Sender<ChildApplyOutcome>,
    },
    EffectClaim {
        token: u32,
        dispatch_batch: Arc<EffectDispatchBatch>,
        outcome: tokio::sync::oneshot::Sender<ChildApplyOutcome>,
    },
    EffectsClosed {
        failures: Vec<String>,
    },
    Failed(String),
}

pub(crate) enum ChildOrigin {
    Explicit(Context),
    Foreign {
        context: ForeignContext,
        parent: u64,
    },
}

pub(crate) struct ChildSpawnCompletion {
    pub(crate) handle: FiberHandle,
    pub(crate) failed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChildDisposeOutcome {
    pub(crate) disposed: bool,
    pub(crate) released_registry_identities: Vec<u32>,
    pub(crate) released_children: Vec<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChildDisposeStep {
    pub(crate) done: bool,
    pub(crate) child: Option<u64>,
    pub(crate) tokens: Vec<u32>,
    pub(crate) outcome: Option<ChildDisposeOutcome>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChildOperationStartOutcome {
    pub(crate) started: bool,
    pub(crate) error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChildEffectStep {
    pub(crate) done: bool,
    pub(crate) tokens: Vec<u32>,
    pub(crate) failures: Vec<String>,
    pub(crate) error: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ChildApplyError(pub(crate) String);

impl std::fmt::Display for ChildApplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ChildApplyError {}

pub(crate) type ChildApplyOutcome = std::result::Result<(), ChildApplyError>;

#[derive(Clone)]
pub(crate) struct ChildExecutor {
    pub(crate) activation: Arc<ChildActivationQueue>,
    pub(crate) activated: Arc<AtomicBool>,
    pub(crate) closes: Arc<AtomicU64>,
}

pub(crate) struct ChildInstance {
    activation: Arc<ChildActivationQueue>,
    activated: Arc<AtomicBool>,
    closes: Arc<AtomicU64>,
}

impl PluginExecutor for ChildExecutor {
    type Config = ();
    type Definition = ();
    type Instance = ChildInstance;
    type Error = ChildApplyError;

    fn prepare(&self, (): ()) -> std::result::Result<(), ChildApplyError> {
        Ok(())
    }

    fn instantiate<'a>(
        &'a self,
        (): (),
    ) -> ExecutorFuture<'a, std::result::Result<Self::Instance, ChildApplyError>> {
        Box::pin(std::future::ready(Ok(ChildInstance {
            activation: Arc::clone(&self.activation),
            activated: Arc::clone(&self.activated),
            closes: Arc::clone(&self.closes),
        })))
    }
}

impl ForeignInstance for ChildInstance {
    type Error = ChildApplyError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, std::result::Result<(), ChildApplyError>> {
        Box::pin(async move {
            let effects = context
                .effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
                .map_err(|error| ChildApplyError(error.to_string()))?;
            let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
            let cancelled = self.activation.wait_cancelled();
            tokio::pin!(cancelled);
            cancelled.as_mut().enable();
            if !self.activation.send(ChildStart::Activated {
                context,
                effects,
                outcome: outcome_tx,
            }) {
                return Err(ChildApplyError(
                    "child activation bridge is unavailable".into(),
                ));
            }
            self.activated.store(true, Ordering::Release);
            tokio::select! {
                outcome = outcome_rx => outcome
                    .unwrap_or_else(|_| Err(ChildApplyError("child apply was abandoned".into()))),
                _ = &mut cancelled => {
                    Err(ChildApplyError("child Fiber disposed before apply".into()))
                }
            }
        })
    }

    fn close(self) -> ExecutorFuture<'static, std::result::Result<(), ChildApplyError>> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(())))
    }
}

fn run_blocking_wait<T>(wait: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(wait)
        }
        _ => wait(),
    }
}

#[derive(Default)]
struct ChildActivationQueueState {
    queue: VecDeque<ChildStart>,
    closed: bool,
    cancelled: bool,
}

#[derive(Default)]
pub(crate) struct ChildActivationQueue {
    state: Mutex<ChildActivationQueueState>,
    sync_ready: parking_lot::Condvar,
    async_ready: tokio::sync::Notify,
    cancelled_notify: tokio::sync::Notify,
}

impl ChildActivationQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn send(&self, event: ChildStart) -> bool {
        {
            let mut state = self.state.lock();
            if state.cancelled
                && let ChildStart::Activated { outcome, .. } = event
            {
                drop(state);
                let _ = outcome.send(Err(ChildApplyError(
                    "child Fiber disposed before apply".into(),
                )));
                return true;
            }
            if state.closed {
                return false;
            }
            state.queue.push_back(event);
        }
        self.sync_ready.notify_all();
        self.async_ready.notify_waiters();
        true
    }

    pub(crate) fn cancel(&self) {
        let mut abandoned = Vec::new();
        {
            let mut state = self.state.lock();
            state.cancelled = true;
            let mut retained = VecDeque::with_capacity(state.queue.len());
            while let Some(item) = state.queue.pop_front() {
                match item {
                    ChildStart::Activated { outcome, .. } => abandoned.push(outcome),
                    other => retained.push_back(other),
                }
            }
            state.queue = retained;
        }
        for outcome in abandoned {
            let _ = outcome.send(Err(ChildApplyError(
                "child Fiber disposed before apply".into(),
            )));
        }
        self.cancelled_notify.notify_waiters();
        self.sync_ready.notify_all();
        self.async_ready.notify_waiters();
    }

    pub(crate) fn close(&self) {
        self.state.lock().closed = true;
        self.sync_ready.notify_all();
        self.async_ready.notify_waiters();
    }

    pub(crate) fn wait_cancelled(&self) -> tokio::sync::futures::Notified<'_> {
        self.cancelled_notify.notified()
    }

    pub(crate) fn notify_sync(&self) {
        self.sync_ready.notify_all();
    }

    pub(crate) fn try_recv(&self) -> Option<ChildStart> {
        self.state.lock().queue.pop_front()
    }

    pub(crate) fn recv_blocking(&self) -> Option<ChildStart> {
        run_blocking_wait(|| {
            let mut state = self.state.lock();
            loop {
                if let Some(event) = state.queue.pop_front() {
                    return Some(event);
                }
                if state.closed {
                    return None;
                }
                self.sync_ready.wait(&mut state);
            }
        })
    }

    pub(crate) async fn recv_async(&self) -> Option<ChildStart> {
        loop {
            let notified = self.async_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock();
                if let Some(event) = state.queue.pop_front() {
                    return Some(event);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub(crate) fn wait_initial_or_result(
        &self,
        result: &ChildResultSlot,
    ) -> Option<std::result::Result<FiberHandle, InitialActivatedChild>> {
        run_blocking_wait(|| {
            let mut state = self.state.lock();
            loop {
                if let Some(event) = state.queue.pop_front() {
                    return match event {
                        ChildStart::Activated {
                            context,
                            effects,
                            outcome,
                        } => Some(Err((context, effects, outcome))),
                        ChildStart::Failed(_)
                        | ChildStart::EffectClaim { .. }
                        | ChildStart::EffectsClosed { .. } => None,
                    };
                }
                if let Some(outcome) = result.try_take() {
                    return match outcome {
                        Ok(completion) if !completion.failed => Some(Ok(completion.handle)),
                        _ => None,
                    };
                }
                if state.closed || result.is_closed() {
                    return None;
                }
                self.sync_ready.wait(&mut state);
            }
        })
    }
}

#[derive(Default)]
struct ChildResultSlotState {
    value: Option<std::result::Result<ChildSpawnCompletion, String>>,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct ChildResultSlot {
    state: Mutex<ChildResultSlotState>,
    sync_ready: parking_lot::Condvar,
    async_ready: tokio::sync::Notify,
}

impl ChildResultSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn complete(
        &self,
        value: std::result::Result<ChildSpawnCompletion, String>,
        activation: &ChildActivationQueue,
    ) {
        {
            let mut state = self.state.lock();
            state.value = Some(value);
            state.closed = true;
        }
        self.sync_ready.notify_all();
        self.async_ready.notify_waiters();
        activation.notify_sync();
    }

    pub(crate) fn mark_closed(&self, activation: &ChildActivationQueue) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        drop(state);
        self.sync_ready.notify_all();
        self.async_ready.notify_waiters();
        activation.notify_sync();
    }

    pub(crate) fn try_take(&self) -> Option<std::result::Result<ChildSpawnCompletion, String>> {
        self.state.lock().value.take()
    }

    pub(crate) fn is_closed(&self) -> bool {
        let state = self.state.lock();
        state.closed && state.value.is_none()
    }

    pub(crate) fn recv_blocking(
        &self,
    ) -> Option<std::result::Result<ChildSpawnCompletion, String>> {
        run_blocking_wait(|| {
            let mut state = self.state.lock();
            loop {
                if let Some(value) = state.value.take() {
                    return Some(value);
                }
                if state.closed {
                    return None;
                }
                self.sync_ready.wait(&mut state);
            }
        })
    }

    pub(crate) async fn recv_async(
        &self,
    ) -> Option<std::result::Result<ChildSpawnCompletion, String>> {
        loop {
            let notified = self.async_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock();
                if let Some(value) = state.value.take() {
                    return Some(value);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

pub(crate) struct ChildResultSlotGuard {
    slot: Arc<ChildResultSlot>,
    activation: Arc<ChildActivationQueue>,
    armed: bool,
}

impl ChildResultSlotGuard {
    pub(crate) fn new(slot: Arc<ChildResultSlot>, activation: Arc<ChildActivationQueue>) -> Self {
        Self {
            slot,
            activation,
            armed: true,
        }
    }

    pub(crate) fn complete(mut self, value: std::result::Result<ChildSpawnCompletion, String>) {
        self.armed = false;
        self.slot.complete(value, &self.activation);
    }
}

impl Drop for ChildResultSlotGuard {
    fn drop(&mut self) {
        if self.armed {
            self.slot.mark_closed(&self.activation);
        }
    }
}

#[derive(Default)]
pub(crate) struct ChildExternalClaimQueue {
    queue: Mutex<VecDeque<ChildExternalClaim>>,
    in_flight: AtomicUsize,
    sync_ready: parking_lot::Condvar,
    async_ready: tokio::sync::Notify,
    idle_waker: futures::task::AtomicWaker,
}

impl ChildExternalClaimQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn begin_in_flight(&self) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn finish_in_flight(&self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.sync_ready.notify_all();
    }

    pub(crate) fn has_in_flight_or_queued(&self) -> bool {
        self.in_flight.load(Ordering::Acquire) > 0 || !self.queue.lock().is_empty()
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.queue.lock().len()
    }

    pub(crate) fn remove_child(&self, child: u64) {
        self.queue.lock().retain(|claim| claim.child != child);
    }

    #[cfg(feature = "node-compat")]
    pub(crate) fn poll_pop_front(&self, cx: &mut TaskContext<'_>) -> Poll<ChildExternalClaim> {
        if let Some(claim) = self.queue.lock().pop_front() {
            return Poll::Ready(claim);
        }
        self.idle_waker.register(cx.waker());
        match self.queue.lock().pop_front() {
            Some(claim) => Poll::Ready(claim),
            None => Poll::Pending,
        }
    }

    pub(crate) async fn take_batch(
        &self,
        first: ChildExternalClaim,
    ) -> (u64, Vec<(u32, oneshot::Sender<ChildApplyOutcome>)>) {
        let expected = first.dispatch_batch.wait_all_dispatched_async().await;
        let batch = Arc::clone(&first.dispatch_batch);
        let owner = first.child;
        let mut claims = Vec::with_capacity(expected);
        claims.push((first.token, first.outcome));
        while claims.len() < expected {
            let notified = self.async_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut queue = self.queue.lock();
                let mut remaining = VecDeque::with_capacity(queue.len());
                while let Some(candidate) = queue.pop_front() {
                    if claims.len() < expected && Arc::ptr_eq(&candidate.dispatch_batch, &batch) {
                        claims.push((candidate.token, candidate.outcome));
                    } else {
                        remaining.push_back(candidate);
                    }
                }
                *queue = remaining;
                if claims.len() >= expected {
                    break;
                }
            }
            notified.await;
        }
        (owner, claims)
    }

    pub(crate) fn claim_dispatched_batch_sync(
        &self,
        timeout: std::time::Duration,
    ) -> Option<ClaimedDispatchedBatch> {
        let deadline = Instant::now() + timeout;
        let first = run_blocking_wait(|| {
            let mut queue = self.queue.lock();
            loop {
                if let Some(claim) = queue.pop_front() {
                    return Some(claim);
                }
                if self.in_flight.load(Ordering::Acquire) == 0 || Instant::now() >= deadline {
                    return None;
                }
                if self.sync_ready.wait_until(&mut queue, deadline).timed_out() && queue.is_empty()
                {
                    return None;
                }
            }
        })?;
        let expected = first.dispatch_batch.wait_all_dispatched();
        let batch = Arc::clone(&first.dispatch_batch);
        let owner = first.child;
        let mut collected = Vec::with_capacity(expected);
        collected.push(first);
        let batch_deadline = Instant::now() + timeout;
        let complete = run_blocking_wait(|| {
            let mut queue = self.queue.lock();
            loop {
                if collected.len() >= expected {
                    return true;
                }
                let mut remaining = VecDeque::with_capacity(queue.len());
                let mut matched = false;
                while let Some(candidate) = queue.pop_front() {
                    if collected.len() < expected && Arc::ptr_eq(&candidate.dispatch_batch, &batch)
                    {
                        collected.push(candidate);
                        matched = true;
                    } else {
                        remaining.push_back(candidate);
                    }
                }
                *queue = remaining;
                if collected.len() >= expected {
                    return true;
                }
                if matched {
                    continue;
                }
                if Instant::now() >= batch_deadline {
                    return false;
                }
                if self
                    .sync_ready
                    .wait_until(&mut queue, batch_deadline)
                    .timed_out()
                {
                    return false;
                }
            }
        });
        if !complete {
            let mut queue = self.queue.lock();
            for claim in collected.into_iter().rev() {
                queue.push_front(claim);
            }
            return None;
        }
        let pairs = collected
            .into_iter()
            .map(|claim| (claim.token, claim.outcome))
            .collect();
        Some((owner, pairs))
    }

    pub(crate) async fn claim_next_batch_or_dispose(
        &self,
        context: &ForeignContext,
    ) -> Option<(u64, Vec<(u32, oneshot::Sender<ChildApplyOutcome>)>)> {
        let first = loop {
            let notified = self.async_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(claim) = self.queue.lock().pop_front() {
                break claim;
            }
            tokio::select! {
                _ = context.wait_dispose() => return None,
                _ = &mut notified => {}
            }
        };
        Some(self.take_batch(first).await)
    }
}

pub(crate) struct EventModes;

impl Event for EventModes {
    const NAME: &'static str = "t040/event-modes";
    type Args = ();
    type Output = ();
}

pub(crate) struct BailModes;

impl Event for BailModes {
    const NAME: &'static str = "t041/bail";
    type Args = ();
    type Output = ();
}

pub(crate) struct WaterfallModes;

impl Event for WaterfallModes {
    const NAME: &'static str = "t041/waterfall";
    type Args = ();
    type Output = ();
}

pub(crate) struct ListenerRouting;

impl Event for ListenerRouting {
    const NAME: &'static str = "t042/listener-routing";
    type Args = ();
    type Output = ();
}

pub(crate) struct MutationEmit;

impl Event for MutationEmit {
    const NAME: &'static str = "t043/mutation-emit";
    type Args = ();
    type Output = ();
}

pub(crate) struct MutationParallel;

impl Event for MutationParallel {
    const NAME: &'static str = "t043/mutation-parallel";
    type Args = ();
    type Output = ();
}

pub(crate) struct MutationQuery;

impl Event for MutationQuery {
    const NAME: &'static str = "t043/mutation-query";
    type Args = ();
    type Output = ();
}

pub(crate) struct MutationWaterfall;

impl Event for MutationWaterfall {
    const NAME: &'static str = "t043/mutation-waterfall";
    type Args = ();
    type Output = ();
}

pub(crate) struct AroundNext;

impl Event for AroundNext {
    const NAME: &'static str = "t044/around-next";
    type Args = ();
    type Output = ();
}

macro_rules! r5_event {
    ($name:ident, $value:literal) => {
        pub(crate) struct $name;
        impl Event for $name {
            const NAME: &'static str = $value;
            type Args = ();
            type Output = ();
        }
    };
}

r5_event!(R5Event, "r5.event");
r5_event!(R5Nested, "nested");
pub(crate) struct ExactJsEvent;

impl Event for ExactJsEvent {
    const NAME: &'static str = "exact-js";
    const TRANSIENT_NAMED_CONTRACT: bool = true;
    type Args = ();
    type Output = ();
}
r5_event!(R5Flow, "flow");
r5_event!(R5Mutation, "mutation");
r5_event!(R5ParallelError, "parallel-error");
r5_event!(R5DoubleNext, "double-next");

#[derive(Debug, thiserror::Error)]
#[error("guest listener failed: {0}")]
pub(crate) struct GuestListenerFailure(pub(crate) String);

pub(crate) struct GuestResponderRequest {
    pub(crate) id: u32,
    pub(crate) callback: u32,
    pub(crate) reply: oneshot::Sender<Result<bool, GuestListenerFailure>>,
}

pub(crate) struct GuestAroundRequest {
    pub(crate) id: u32,
    pub(crate) callback: u32,
    pub(crate) commands: tokio_mpsc::UnboundedSender<GuestAroundCommand>,
}

pub(crate) enum GuestInvocationRequest {
    Responder(GuestResponderRequest),
    Around(GuestAroundRequest),
}

impl GuestInvocationRequest {
    pub(crate) fn id(&self) -> u32 {
        match self {
            Self::Responder(request) => request.id,
            Self::Around(request) => request.id,
        }
    }

    pub(crate) fn callback(&self) -> u32 {
        match self {
            Self::Responder(request) => request.callback,
            Self::Around(request) => request.callback,
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Responder(_) => "responder",
            Self::Around(_) => "around",
        }
    }
}

pub(crate) enum GuestAroundCommand {
    Next,
    Complete(Result<(), GuestListenerFailure>),
}

pub(crate) struct GuestAroundContinuation {
    pub(crate) id: u32,
    pub(crate) result: Result<(), GuestListenerFailure>,
}

#[derive(Default)]
pub(crate) struct GuestInvocationHub {
    next_id: AtomicU32,
    queued: parking_lot::Mutex<VecDeque<GuestInvocationRequest>>,
    continuations: parking_lot::Mutex<VecDeque<GuestAroundContinuation>>,
}

impl GuestInvocationHub {
    fn allocate_id(&self) -> Result<u32, GuestListenerFailure> {
        cordis_core::__internal::fetch_checked_add_one_u32(&self.next_id, Ordering::Relaxed)
            .map(|id| id + 1)
            .ok_or_else(|| GuestListenerFailure("event invocation ID exhausted".into()))
    }

    pub(crate) async fn invoke(&self, callback: u32) -> Result<Option<()>, GuestListenerFailure> {
        let id = self.allocate_id()?;
        let (reply, response) = oneshot::channel();
        self.queued
            .lock()
            .push_back(GuestInvocationRequest::Responder(GuestResponderRequest {
                id,
                callback,
                reply,
            }));
        match response.await {
            Ok(Ok(answered)) => Ok(answered.then_some(())),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(GuestListenerFailure("dispatch session retired".into())),
        }
    }

    pub(crate) fn drain(&self) -> Vec<GuestInvocationRequest> {
        self.queued.lock().drain(..).collect()
    }

    pub(crate) async fn invoke_around<E>(
        &self,
        callback: u32,
        next: Next<E>,
    ) -> Result<(), GuestListenerFailure>
    where
        E: Event<Args = (), Output = ()>,
    {
        let id = self.allocate_id()?;
        let (commands, mut receiver) = tokio_mpsc::unbounded_channel();
        self.queued
            .lock()
            .push_back(GuestInvocationRequest::Around(GuestAroundRequest {
                id,
                callback,
                commands,
            }));
        let mut next = Some(next);
        while let Some(command) = receiver.recv().await {
            match command {
                GuestAroundCommand::Next => {
                    let result = match next.take() {
                        Some(next) => next
                            .call(())
                            .await
                            .map_err(|error| GuestListenerFailure(error.to_string())),
                        None => Err(GuestListenerFailure("waterfall next already used".into())),
                    };
                    self.continuations
                        .lock()
                        .push_back(GuestAroundContinuation { id, result });
                }
                GuestAroundCommand::Complete(result) => return result,
            }
        }
        Err(GuestListenerFailure("dispatch session retired".into()))
    }

    pub(crate) fn drain_continuations(&self) -> Vec<GuestAroundContinuation> {
        self.continuations.lock().drain(..).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum GuestEventRuntime {
    Fixture(u64),
    Foreign(u32),
}

pub(crate) struct GuestCallbackHandle {
    pub(crate) once: bool,
    pub(crate) runtime: GuestEventRuntime,
    pub(crate) foreign_owner: Option<u64>,
    pub(crate) permission_scope: Option<String>,
    pub(crate) registration: ListenerRegistration,
    pub(crate) callback: v8::Global<v8::Function>,
}

pub(crate) enum GuestDispatchCompletion {
    Emit(Result<(), cordis_core::event::DispatchError>),
    ForeignEmit(bool),
    Parallel(Result<(), cordis_core::event::DispatchError>),
    Serial(Result<QueryOutcome<()>, cordis_core::event::DispatchError>),
    Waterfall(Result<(), cordis_core::event::DispatchError>),
}

pub(crate) type GuestDispatchFuture =
    Pin<Box<dyn Future<Output = GuestDispatchCompletion> + Send + 'static>>;

pub(crate) struct GuestDispatchSession {
    pub(crate) runtime: GuestEventRuntime,
    pub(crate) session: SyncDispatchSession<tokio::task::Unconstrained<GuestDispatchFuture>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuestInvocation {
    pub(crate) id: u32,
    pub(crate) callback: u32,
    pub(crate) kind: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuestContinuation {
    pub(crate) id: u32,
    pub(crate) failed: bool,
    pub(crate) diagnostic: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuestDispatchStep {
    pub(crate) session: u32,
    pub(crate) status: &'static str,
    pub(crate) invocations: Vec<GuestInvocation>,
    pub(crate) continuation: Option<GuestContinuation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuestInvocationOutcome {
    pub(crate) id: u32,
    pub(crate) answered: bool,
    pub(crate) failed: bool,
    pub(crate) diagnostic: String,
}

pub(crate) struct ExternalEffectPermit(Option<Arc<ChildExternalClaimQueue>>);

impl ExternalEffectPermit {
    pub(crate) fn new(queue: Arc<ChildExternalClaimQueue>) -> Self {
        queue.begin_in_flight();
        Self(Some(queue))
    }

    pub(crate) fn release(&mut self) {
        if let Some(queue) = self.0.take() {
            queue.finish_in_flight();
        }
    }
}

impl Drop for ExternalEffectPermit {
    fn drop(&mut self) {
        self.release();
    }
}

impl ChildExternalClaimQueue {
    pub(crate) fn send_with_permit(
        &self,
        claim: ChildExternalClaim,
        mut permit: ExternalEffectPermit,
    ) -> std::result::Result<(), ()> {
        {
            let mut queue = self.queue.lock();
            queue.push_back(claim);
            if permit.0.take().is_some() {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.sync_ready.notify_all();
        self.async_ready.notify_waiters();
        self.idle_waker.wake();
        Ok(())
    }
}

#[derive(Default, PartialEq, Eq)]
pub(crate) struct InstancePortableHandles {
    pub(crate) references: BTreeSet<u32>,
    pub(crate) providers: BTreeSet<u32>,
    pub(crate) owned: BTreeSet<u32>,
    pub(crate) refs: BTreeSet<u32>,
    pub(crate) senders: BTreeSet<u32>,
    pub(crate) receivers: BTreeSet<u32>,
    pub(crate) event_callbacks: BTreeSet<u32>,
    pub(crate) event_registrations: BTreeSet<u32>,
    pub(crate) waterfalls: BTreeSet<u32>,
    pub(crate) failure_receipts: BTreeSet<u32>,
}

impl InstancePortableHandles {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Default)]
pub(crate) struct DomainState {
    pub(crate) package_graph_leases: BTreeMap<u64, PackageGraphLease>,
    pub(crate) next_runtime: u64,
    pub(crate) next_handle: u32,
    pub(crate) next_mixin: u32,
    pub(crate) created_runtimes: u64,
    pub(crate) peak_live_runtimes: usize,
    pub(crate) handles: BTreeMap<u32, ContextHandle>,
    pub(crate) handles_by_root: HashMap<u32, BTreeSet<u32>>,
    pub(crate) runtime_handles: BTreeMap<u64, BTreeSet<u32>>,
    pub(crate) runtime_owners: BTreeMap<u64, Option<u64>>,
    pub(crate) runtimes_by_owner: BTreeMap<Option<u64>, BTreeSet<u64>>,
    pub(crate) effect_generations: BTreeMap<u64, ForeignEffectGeneration>,
    pub(crate) root_effect_groups: BTreeMap<u32, EffectGroup>,
    pub(crate) next_effect: u32,
    pub(crate) effect_callbacks: BTreeMap<u32, GuestEffectHandle>,
    pub(crate) effect_callbacks_by_owner: HashMap<GuestResourceOwner, BTreeSet<u32>>,
    pub(crate) live_effect_callbacks_present: usize,
    pub(crate) live_effect_children_only: usize,
    pub(crate) effect_outcomes: Option<Vec<GuestEffectOutcome>>,
    pub(crate) child_effect_replies:
        BTreeMap<u32, (u64, tokio::sync::oneshot::Sender<ChildApplyOutcome>)>,
    pub(crate) child_effect_replies_by_child: BTreeMap<u64, BTreeSet<u32>>,
    pub(crate) child_external_effect_queue: Option<Arc<ChildExternalClaimQueue>>,
    pub(crate) active_instance: Option<u64>,
    pub(crate) portable_activation_cancellation: Option<(u64, tokio::sync::watch::Receiver<bool>)>,
    pub(crate) next_callback: u32,
    pub(crate) event_callbacks: BTreeMap<u32, GuestCallbackHandle>,
    pub(crate) event_callbacks_by_runtime: BTreeMap<GuestEventRuntime, BTreeSet<u32>>,
    pub(crate) event_callbacks_by_correlation:
        HashMap<(GuestEventRuntime, ListenerRegistrationId), u32>,
    pub(crate) event_callbacks_by_owner: BTreeMap<u64, BTreeSet<u32>>,
    pub(crate) event_hubs: BTreeMap<GuestEventRuntime, Arc<GuestInvocationHub>>,
    pub(crate) foreign_event_domain: Option<u64>,
    pub(crate) event_profile_observed: bool,
    pub(crate) next_dispatch_session: u32,
    pub(crate) dispatch_sessions: BTreeMap<u32, GuestDispatchSession>,
    pub(crate) dispatch_sessions_by_runtime: BTreeMap<GuestEventRuntime, BTreeSet<u32>>,
    pub(crate) pending_invocations: BTreeMap<(u32, u32), GuestInvocationRequest>,
    pub(crate) consumed_next_tokens: BTreeMap<(u32, u32), ConsumedTokenOwner>,
    pub(crate) consumed_next_tokens_by_owner: BTreeMap<ConsumedTokenOwner, BTreeSet<(u32, u32)>>,
    pub(crate) next_event_failure_receipt: u32,
    pub(crate) event_failure_receipts:
        BTreeMap<u32, (u64, cordis_core::event::ListenerRegistrationId)>,
    pub(crate) last_consumed_event_failure_receipt:
        Option<(u32, cordis_core::event::ListenerRegistrationId)>,
    pub(crate) trace: Option<Value>,
    pub(crate) correlated_traces: BTreeMap<u64, Value>,
    pub(crate) package_cleanup_errors: BTreeMap<u64, String>,
    pub(crate) managed_loader: Option<V8ManagedLoaderBridge>,
    #[cfg(feature = "node-compat")]
    pub(crate) node_package_resolver: Option<node_host::PackageResolver>,
    pub(crate) probe_timings: Option<ProbeTimingCollector>,
    pub(crate) host_facade_evaluations: usize,
    pub(crate) host_context_factory: Option<v8::Global<v8::Function>>,
    pub(crate) timer_owner_count: Option<usize>,
    pub(crate) cancelled_environment_timers: usize,
    pub(crate) timer_ownership_retirement: Option<v8::Global<v8::Function>>,
    pub(crate) node_timer_inventory: Option<v8::Global<v8::Function>>,
    pub(crate) instance_timer_retirement: Option<v8::Global<v8::Function>>,
    pub(crate) loader_occurrence_abort: Option<v8::Global<v8::Function>>,
    pub(crate) loader_profile_retire: Option<v8::Global<v8::Function>>,
    pub(crate) host_pending_child_retirement: Option<v8::Global<v8::Function>>,
    pub(crate) retired_children: RetiredChildProjections,
    pub(crate) retire_terminal_projections: bool,
    pub(crate) foreign_contexts: BTreeMap<u64, ForeignContextRecord>,
    pub(crate) foreign_contexts_by_root: HashMap<u32, BTreeSet<u64>>,
    pub(crate) next_root_projection: u32,
    pub(crate) root_projections: HashMap<FiberId, u32>,
    pub(crate) root_projection_fibers: HashMap<u32, FiberId>,
    pub(crate) child_realms: HashMap<(u32, String), cordis_core::__internal::WeakServiceRealm>,
    pub(crate) next_fiber_projection: u32,
    pub(crate) fiber_projections: HashMap<FiberId, u32>,
    pub(crate) next_registry_identity: u32,
    pub(crate) registry_identities: BTreeMap<u32, RegistryIdentityRecord>,
    pub(crate) registry_projection_by_key: HashMap<(u32, ForeignRegistryIdentity), u32>,
    pub(crate) registries_by_root: BTreeMap<u32, BTreeSet<u32>>,
    pub(crate) children_by_registry_identity: BTreeMap<u32, BTreeSet<u64>>,
    pub(crate) pending_by_registry_identity: BTreeMap<u32, BTreeSet<u64>>,
    pub(crate) children_by_parent: BTreeMap<u64, BTreeSet<u64>>,
    pub(crate) pending_children_by_parent: BTreeMap<u64, BTreeSet<u64>>,
    pub(crate) children_by_owner_instance: BTreeMap<Option<u64>, BTreeSet<u64>>,
    pub(crate) next_child: u64,
    pub(crate) next_foreign_projection_generation: u32,
    pub(crate) child_records: BTreeMap<u64, ChildRecord>,
    pub(crate) pending_child_records: BTreeMap<u64, PendingChildRecord>,
    pub(crate) created_child_fibers: u64,
    pub(crate) closed_child_instances: Arc<AtomicU64>,
    pub(crate) js_registry_runtime_projections: usize,
    pub(crate) js_child_fiber_projections: usize,
    pub(crate) js_root_context_projections: usize,
    pub(crate) function_plugin_effects: BTreeMap<u64, v8::Global<v8::Function>>,
    pub(crate) prepared_config_values: BTreeMap<u64, v8::Global<v8::Value>>,
    pub(crate) service_values: HashMap<ExecutorLocalValue, ServiceValueRecord>,
    pub(crate) service_values_by_owner: HashMap<GuestResourceOwner, HashSet<ExecutorLocalValue>>,
    pub(crate) instance_portable_handles: BTreeMap<u64, InstancePortableHandles>,
    pub(crate) retired_capability_providers: Arc<Mutex<Vec<u32>>>,
    pub(crate) next_portable_reference: u32,
    pub(crate) portable_references: BTreeMap<u32, PortableReferenceRecord>,
    pub(crate) next_portable_provider: u32,
    pub(crate) portable_providers: BTreeMap<u32, PortableProviderRecord>,
    pub(crate) portable_provider_dispatcher: Option<v8::Global<v8::Function>>,
    pub(crate) portable_provider_invocation: Option<PortableProviderInvocationProjection>,
    pub(crate) portable_provider_outcomes:
        BTreeMap<u64, Result<ValuePacket, PortableServiceFailure>>,
    #[cfg(feature = "test-support")]
    pub(crate) portable_capability_callback_checkpoint: Option<actor::V8ActorBarrier>,
    #[cfg(feature = "test-support")]
    pub(crate) test_double_waterfall_resume: bool,
    pub(crate) t109_guest_checkpoint: Option<actor::V8ActorBarrier>,
    pub(crate) portable_invocations: Option<Arc<PortableInvocationRegistry>>,
    pub(crate) next_portable_capability: Arc<AtomicU32>,
    pub(crate) next_portable_capability_invocation: u64,
    pub(crate) next_portable_stream_pair: u64,
    pub(crate) portable_capability_owned: BTreeMap<u32, PortableCapabilityOwnedRecord>,
    pub(crate) portable_capability_refs: BTreeMap<u32, PortableCapabilityRefRecord>,
    pub(crate) portable_capability_senders: BTreeMap<u32, PortableCapabilitySenderRecord>,
    pub(crate) portable_capability_receivers: BTreeMap<u32, PortableCapabilityReceiverRecord>,
    pub(crate) next_portable_event_callback: u32,
    pub(crate) portable_event_callbacks: BTreeMap<u32, PortableEventCallbackRecord>,
    pub(crate) next_portable_event_registration: u32,
    pub(crate) portable_event_registrations: BTreeMap<u32, PortableEventRegistrationRecord>,
    pub(crate) portable_event_checkpoints: BTreeMap<u64, actor::V8ActorBarrier>,
    pub(crate) portable_event_actor_callback_active: Option<Arc<AtomicBool>>,
    #[cfg(feature = "test-support")]
    pub(crate) portable_event_unavailable_instances: BTreeSet<u64>,
    pub(crate) portable_event_dispatcher: Option<v8::Global<v8::Function>>,
    pub(crate) portable_event_invocation: Option<PortableEventInvocationProjection>,
    pub(crate) next_portable_event_invocation: u32,
    pub(crate) portable_event_active_invocation: Option<u32>,
    pub(crate) portable_event_active_callback: Option<u32>,
    pub(crate) portable_event_active_next: Option<u32>,
    pub(crate) portable_event_outcome: Option<PortableEventCallbackOutcome>,
    pub(crate) next_portable_event_next: u32,
    pub(crate) portable_event_next: BTreeMap<u32, (u32, u64, PortableNext)>,
    pub(crate) next_portable_event_next_failure: u32,
    pub(crate) portable_event_next_failures: BTreeMap<u32, (u32, u64, PortableAroundFailure)>,
    pub(crate) portable_event_next_by_invocation: BTreeMap<u32, (BTreeSet<u32>, BTreeSet<u32>)>,
    pub(crate) next_portable_event_waterfall: u32,
    pub(crate) portable_event_waterfalls: BTreeMap<u32, (u64, ForeignPortableWaterfallTail)>,
    pub(crate) next_root_service_publication: u32,
    pub(crate) root_service_publications: BTreeMap<u32, RootServicePublication>,
    pub(crate) root_service_publications_by_handle: BTreeMap<u32, BTreeSet<u32>>,
    pub(crate) root_service_token_by_value: HashMap<ExecutorLocalValue, u32>,
    pub(crate) loader_entries: BTreeMap<String, LoaderEntryRecord>,
    pub(crate) foreign_mixin_registrations: BTreeMap<u32, ForeignMixinRecord>,
    pub(crate) foreign_mixins_by_owner: BTreeMap<u64, BTreeSet<u32>>,
    pub(crate) live_foreign_mixin_entries: usize,
    pub(crate) host_diagnostics: HostDiagnosticState,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PortableCapabilityObservation {
    pub(crate) owned: usize,
    pub(crate) references: usize,
    pub(crate) senders: usize,
    pub(crate) receivers: usize,
}

pub(crate) fn install_portable_capability_call(
    isolate: &mut JsRuntime,
    instance: u64,
    call: PortableAdmittedCall,
    owner_reps: Vec<u32>,
    borrow_reps: Vec<u32>,
    sender_reps: Vec<u32>,
    receiver_reps: Vec<u32>,
) -> Result<(ValuePacket, Vec<PortableCapabilityOwnerProjection>)> {
    let (packet, owners, borrows, senders, receivers) = call.into_parts();
    if owners.len() != owner_reps.len()
        || borrows.len() != borrow_reps.len()
        || senders.len() != sender_reps.len()
        || receivers.len() != receiver_reps.len()
    {
        anyhow::bail!("portable capability reservation shape changed before V8 commit");
    }
    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    let stream_count = u64::try_from(senders.len())? + u64::try_from(receivers.len())?;
    domain
        .next_portable_stream_pair
        .checked_add(stream_count)
        .context("portable stream pair overflow")?;
    let owner_projection = owners
        .iter()
        .zip(owner_reps.iter().copied())
        .map(|(owner, handle)| PortableCapabilityOwnerProjection {
            handle,
            descriptor: PortableContractProjection::from_capability(owner.contract()),
        })
        .collect::<Vec<_>>();
    for (handle, owner) in owner_reps.into_iter().zip(owners) {
        domain.insert_portable_capability_owned(
            handle,
            PortableCapabilityOwnedRecord {
                instance,
                descriptor: PortableContractProjection::from_capability(owner.contract()),
                owned: owner,
            },
        );
    }
    for (handle, reference) in borrow_reps.into_iter().zip(borrows) {
        let service = "cordis.portable.capability".to_owned();
        domain.insert_portable_capability_ref(
            handle,
            PortableCapabilityRefRecord {
                instance,
                service,
                reference: Arc::new(reference),
            },
        );
    }
    for (handle, sender) in sender_reps.into_iter().zip(senders) {
        domain.next_portable_stream_pair += 1;
        let service = "cordis.portable.capability".to_owned();
        domain.insert_portable_capability_sender(
            handle,
            PortableCapabilitySenderRecord {
                instance,
                pair: domain.next_portable_stream_pair,
                service,
                sender: Arc::new(sender),
            },
        );
    }
    for (handle, receiver) in receiver_reps.into_iter().zip(receivers) {
        domain.next_portable_stream_pair += 1;
        let service = "cordis.portable.capability".to_owned();
        domain.insert_portable_capability_receiver(
            handle,
            PortableCapabilityReceiverRecord {
                instance,
                pair: domain.next_portable_stream_pair,
                service,
                receiver: Arc::new(V8StreamReceiver::new(receiver)),
            },
        );
    }
    Ok((packet, owner_projection))
}

enum CachedSourceMap {
    Missing,
    Malformed,
    Parsed(Box<sourcemap::SourceMap>),
}

#[derive(Default)]
pub(crate) struct HostDiagnosticState {
    pub(crate) correlation: Option<actor::HostDiagnosticCorrelation>,
    pub(crate) pending: Vec<actor::V8HostDiagnostic>,
    source_maps: HashMap<String, CachedSourceMap>,
    pub(crate) confined: bool,
}

impl HostDiagnosticState {
    fn load_source_map(source_url: &str) -> CachedSourceMap {
        let Some(path) = ModuleSpecifier::parse(source_url)
            .ok()
            .and_then(|url| url.to_file_path().ok())
        else {
            return CachedSourceMap::Missing;
        };
        let mut map_os = path.into_os_string();
        map_os.push(".map");
        let map_path = std::path::PathBuf::from(map_os);
        let Ok(bytes) = cordis_bundle::safe_fs::read_regular_file_bounded(
            &map_path,
            crate::MAX_JS_FS_BYTES as u64,
            cordis_permissions::SymlinkPolicy::Follow,
        ) else {
            return CachedSourceMap::Missing;
        };
        match sourcemap::SourceMap::from_slice(&bytes) {
            Ok(parsed) => CachedSourceMap::Parsed(Box::new(parsed)),
            Err(_) => CachedSourceMap::Malformed,
        }
    }
}

fn diagnostic_location(
    frame: &deno_core::error::JsStackFrame,
) -> Option<actor::V8DiagnosticLocation> {
    let source_url = frame.file_name.clone()?;
    let line = u32::try_from(frame.line_number?).ok()?;
    let column = u32::try_from(frame.column_number?).ok()?;
    Some(actor::V8DiagnosticLocation::new(
        source_url,
        line,
        column,
        frame.function_name.clone(),
    ))
}

fn map_diagnostic_location(
    state: &mut HostDiagnosticState,
    generated: &actor::V8DiagnosticLocation,
) -> (
    actor::V8SourceMapStatus,
    Option<actor::V8DiagnosticLocation>,
) {
    if state.confined {
        return (actor::V8SourceMapStatus::Missing, None);
    }
    let key = generated.source_url();
    if !state.source_maps.contains_key(key) {
        let loaded = HostDiagnosticState::load_source_map(key);
        state.source_maps.insert(key.to_owned(), loaded);
    }
    let source_map = match state.source_maps.get(key) {
        Some(CachedSourceMap::Parsed(map)) => map,
        Some(CachedSourceMap::Malformed) => return (actor::V8SourceMapStatus::Malformed, None),
        Some(CachedSourceMap::Missing) | None => return (actor::V8SourceMapStatus::Missing, None),
    };
    let Some(line) = generated.line().checked_sub(1) else {
        return (actor::V8SourceMapStatus::NoMapping, None);
    };
    let Some(column) = generated.column().checked_sub(1) else {
        return (actor::V8SourceMapStatus::NoMapping, None);
    };
    let Some(token) = source_map.lookup_token(line, column) else {
        return (actor::V8SourceMapStatus::NoMapping, None);
    };
    let Some(src_name) = token.get_source() else {
        return (actor::V8SourceMapStatus::NoMapping, None);
    };
    let Some(orig_line) = token.get_src_line().checked_add(1) else {
        return (actor::V8SourceMapStatus::NoMapping, None);
    };
    let Some(orig_col) = token.get_src_col().checked_add(1) else {
        return (actor::V8SourceMapStatus::NoMapping, None);
    };
    let name = token.get_name().map(ToOwned::to_owned);
    let resolved_url = ModuleSpecifier::parse(key)
        .ok()
        .and_then(|base| base.join(src_name).ok())
        .map_or_else(|| src_name.to_owned(), |url| url.to_string());
    (
        actor::V8SourceMapStatus::Mapped,
        Some(actor::V8DiagnosticLocation::new(
            resolved_url,
            orig_line,
            orig_col,
            name,
        )),
    )
}

#[op2(nofast, reentrant)]
fn op_host_exception_observe<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    #[string] label: String,
    error: v8::Local<'s, v8::Value>,
) -> Result<(), deno_error::JsErrorBox> {
    {
        let op_state = JsRuntime::op_state_from(scope);
        let op_state = op_state.borrow();
        crate::permissions::deny_in_sandbox(&op_state, "op_host_exception_observe")?;
    }
    let error = deno_core::error::JsError::from_v8_exception(scope, error);
    let generated = error.frames.iter().find_map(diagnostic_location);
    let op_state = JsRuntime::op_state_from(scope);
    let mut op_state = op_state.borrow_mut();
    let state = &mut op_state.borrow_mut::<DomainState>().host_diagnostics;
    let Some(correlation) = state.correlation.clone() else {
        return Ok(());
    };
    let (mapping_status, original) = match &generated {
        Some(generated) => map_diagnostic_location(state, generated),
        None => (actor::V8SourceMapStatus::NoFrame, None),
    };
    state.pending.push(actor::V8HostDiagnostic::new(
        label,
        &correlation,
        error.name.clone(),
        error.message.clone(),
        generated,
        original,
        mapping_status,
    ));
    Ok(())
}

/// Return the executor-local service contract exposed by the V8 host.
pub fn service_contract() -> ExecutorLocalContract {
    ExecutorLocalContract::new(
        "cordis-js-v8",
        "cordis-js-4.0.0-rc.13-host-v1",
        "exact-domain-value",
    )
}

#[op2(fast)]
fn op_host_facade_loaded(state: &mut OpState) {
    let domain = state.borrow_mut::<DomainState>();
    domain.host_facade_evaluations = domain.host_facade_evaluations.saturating_add(1);
}

impl DomainState {
    pub(crate) fn drain_retired_capability_providers(&mut self) {
        let retired = std::mem::take(&mut *self.retired_capability_providers.lock());
        for provider in retired {
            self.remove_portable_provider(provider);
        }
    }

    pub(crate) fn is_foreign_instance_live(&self, instance: u64) -> bool {
        self.foreign_contexts
            .get(&instance)
            .is_some_and(|record| record.generation.validate().is_ok())
    }

    fn cleanup_empty_instance_portable_handles(&mut self, instance: u64) {
        if self
            .instance_portable_handles
            .get(&instance)
            .is_some_and(InstancePortableHandles::is_empty)
        {
            self.instance_portable_handles.remove(&instance);
        }
    }

    pub(crate) fn insert_portable_reference(
        &mut self,
        handle: u32,
        record: PortableReferenceRecord,
    ) -> Option<PortableReferenceRecord> {
        let instance = record.instance;
        let previous = self.portable_references.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.references.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .references
            .insert(handle);
        previous
    }

    pub(crate) fn insert_portable_provider(
        &mut self,
        handle: u32,
        record: PortableProviderRecord,
    ) -> Option<PortableProviderRecord> {
        let instance = record.instance;
        let previous = self.portable_providers.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.providers.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .providers
            .insert(handle);
        previous
    }

    pub(crate) fn remove_portable_provider(
        &mut self,
        handle: u32,
    ) -> Option<PortableProviderRecord> {
        let removed = self.portable_providers.remove(&handle)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.instance) {
            set.providers.remove(&handle);
        }
        self.cleanup_empty_instance_portable_handles(removed.instance);
        Some(removed)
    }

    pub(crate) fn insert_portable_capability_owned(
        &mut self,
        handle: u32,
        record: PortableCapabilityOwnedRecord,
    ) -> Option<PortableCapabilityOwnedRecord> {
        let instance = record.instance;
        let previous = self.portable_capability_owned.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.owned.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .owned
            .insert(handle);
        previous
    }

    pub(crate) fn remove_portable_capability_owned(
        &mut self,
        handle: u32,
    ) -> Option<PortableCapabilityOwnedRecord> {
        let removed = self.portable_capability_owned.remove(&handle)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.instance) {
            set.owned.remove(&handle);
        }
        self.cleanup_empty_instance_portable_handles(removed.instance);
        Some(removed)
    }

    pub(crate) fn insert_portable_capability_ref(
        &mut self,
        handle: u32,
        record: PortableCapabilityRefRecord,
    ) -> Option<PortableCapabilityRefRecord> {
        let instance = record.instance;
        let previous = self.portable_capability_refs.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.refs.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .refs
            .insert(handle);
        previous
    }

    pub(crate) fn remove_portable_capability_ref(
        &mut self,
        handle: u32,
    ) -> Option<PortableCapabilityRefRecord> {
        let removed = self.portable_capability_refs.remove(&handle)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.instance) {
            set.refs.remove(&handle);
        }
        self.cleanup_empty_instance_portable_handles(removed.instance);
        Some(removed)
    }

    pub(crate) fn insert_portable_capability_sender(
        &mut self,
        handle: u32,
        record: PortableCapabilitySenderRecord,
    ) -> Option<PortableCapabilitySenderRecord> {
        let instance = record.instance;
        let previous = self.portable_capability_senders.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.senders.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .senders
            .insert(handle);
        previous
    }

    pub(crate) fn remove_portable_capability_sender(
        &mut self,
        handle: u32,
    ) -> Option<PortableCapabilitySenderRecord> {
        let removed = self.portable_capability_senders.remove(&handle)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.instance) {
            set.senders.remove(&handle);
        }
        self.cleanup_empty_instance_portable_handles(removed.instance);
        Some(removed)
    }

    pub(crate) fn insert_portable_capability_receiver(
        &mut self,
        handle: u32,
        record: PortableCapabilityReceiverRecord,
    ) -> Option<PortableCapabilityReceiverRecord> {
        let instance = record.instance;
        let previous = self.portable_capability_receivers.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.receivers.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .receivers
            .insert(handle);
        previous
    }

    pub(crate) fn remove_portable_capability_receiver(
        &mut self,
        handle: u32,
    ) -> Option<PortableCapabilityReceiverRecord> {
        let removed = self.portable_capability_receivers.remove(&handle)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.instance) {
            set.receivers.remove(&handle);
        }
        self.cleanup_empty_instance_portable_handles(removed.instance);
        Some(removed)
    }

    pub(crate) fn insert_portable_event_callback(
        &mut self,
        handle: u32,
        record: PortableEventCallbackRecord,
    ) -> Option<PortableEventCallbackRecord> {
        let instance = record.instance;
        let previous = self.portable_event_callbacks.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.event_callbacks.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .event_callbacks
            .insert(handle);
        previous
    }

    pub(crate) fn remove_portable_event_callback(
        &mut self,
        handle: u32,
    ) -> Option<PortableEventCallbackRecord> {
        let removed = self.portable_event_callbacks.remove(&handle)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.instance) {
            set.event_callbacks.remove(&handle);
        }
        self.cleanup_empty_instance_portable_handles(removed.instance);
        Some(removed)
    }

    pub(crate) fn insert_portable_event_registration(
        &mut self,
        handle: u32,
        record: PortableEventRegistrationRecord,
    ) -> Option<PortableEventRegistrationRecord> {
        let instance = record.instance;
        let previous = self.portable_event_registrations.insert(handle, record);
        if let Some(prev) = &previous
            && prev.instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(&prev.instance) {
                set.event_registrations.remove(&handle);
            }
            self.cleanup_empty_instance_portable_handles(prev.instance);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .event_registrations
            .insert(handle);
        previous
    }

    pub(crate) fn insert_portable_event_waterfall(
        &mut self,
        id: u32,
        instance: u64,
        tail: ForeignPortableWaterfallTail,
    ) -> Option<(u64, ForeignPortableWaterfallTail)> {
        let previous = self.portable_event_waterfalls.insert(id, (instance, tail));
        if let Some((prev_instance, _)) = &previous
            && *prev_instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(prev_instance) {
                set.waterfalls.remove(&id);
            }
            let prev = *prev_instance;
            self.cleanup_empty_instance_portable_handles(prev);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .waterfalls
            .insert(id);
        previous
    }

    pub(crate) fn remove_portable_event_waterfall(
        &mut self,
        id: u32,
    ) -> Option<(u64, ForeignPortableWaterfallTail)> {
        let removed = self.portable_event_waterfalls.remove(&id)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.0) {
            set.waterfalls.remove(&id);
        }
        self.cleanup_empty_instance_portable_handles(removed.0);
        Some(removed)
    }

    pub(crate) fn insert_event_failure_receipt(
        &mut self,
        receipt: u32,
        instance: u64,
        registration: ListenerRegistrationId,
    ) -> Option<(u64, ListenerRegistrationId)> {
        let previous = self
            .event_failure_receipts
            .insert(receipt, (instance, registration));
        if let Some((prev_instance, _)) = &previous
            && *prev_instance != instance
        {
            if let Some(set) = self.instance_portable_handles.get_mut(prev_instance) {
                set.failure_receipts.remove(&receipt);
            }
            let prev = *prev_instance;
            self.cleanup_empty_instance_portable_handles(prev);
        }
        self.instance_portable_handles
            .entry(instance)
            .or_default()
            .failure_receipts
            .insert(receipt);
        previous
    }

    pub(crate) fn remove_event_failure_receipt(
        &mut self,
        receipt: u32,
    ) -> Option<(u64, ListenerRegistrationId)> {
        let removed = self.event_failure_receipts.remove(&receipt)?;
        if let Some(set) = self.instance_portable_handles.get_mut(&removed.0) {
            set.failure_receipts.remove(&receipt);
        }
        self.cleanup_empty_instance_portable_handles(removed.0);
        Some(removed)
    }

    pub(crate) fn insert_portable_event_next(
        &mut self,
        handle: u32,
        invocation: u32,
        instance: u64,
        next: PortableNext,
    ) -> Option<(u32, u64, PortableNext)> {
        let previous = self
            .portable_event_next
            .insert(handle, (invocation, instance, next));
        self.portable_event_next_by_invocation
            .entry(invocation)
            .or_default()
            .0
            .insert(handle);
        previous
    }

    pub(crate) fn insert_portable_event_next_failure(
        &mut self,
        receipt: u32,
        invocation: u32,
        instance: u64,
        failure: PortableAroundFailure,
    ) -> Option<(u32, u64, PortableAroundFailure)> {
        let previous = self
            .portable_event_next_failures
            .insert(receipt, (invocation, instance, failure));
        self.portable_event_next_by_invocation
            .entry(invocation)
            .or_default()
            .1
            .insert(receipt);
        previous
    }

    pub(crate) fn remove_portable_event_next_failure(
        &mut self,
        receipt: u32,
    ) -> Option<(u32, u64, PortableAroundFailure)> {
        let removed = self.portable_event_next_failures.remove(&receipt)?;
        if let Some((nexts, failures)) = self.portable_event_next_by_invocation.get_mut(&removed.0)
        {
            failures.remove(&receipt);
            if nexts.is_empty() && failures.is_empty() {
                self.portable_event_next_by_invocation.remove(&removed.0);
            }
        }
        Some(removed)
    }

    pub(crate) fn remove_portable_event_next_for_invocation(&mut self, invocation: u32) {
        if let Some((nexts, failures)) = self.portable_event_next_by_invocation.remove(&invocation)
        {
            for handle in nexts {
                self.portable_event_next.remove(&handle);
            }
            for receipt in failures {
                self.portable_event_next_failures.remove(&receipt);
            }
        }
    }

    pub(crate) fn insert_service_value(
        &mut self,
        key: ExecutorLocalValue,
        record: ServiceValueRecord,
    ) {
        let owner = record.owner;
        if let Some(prev) = self.service_values.insert(key.clone(), record)
            && prev.owner != owner
            && let Some(set) = self.service_values_by_owner.get_mut(&prev.owner)
        {
            set.remove(&key);
            if set.is_empty() {
                self.service_values_by_owner.remove(&prev.owner);
            }
        }
        self.service_values_by_owner
            .entry(owner)
            .or_default()
            .insert(key);
    }

    pub(crate) fn remove_service_value(
        &mut self,
        key: &ExecutorLocalValue,
    ) -> Option<ServiceValueRecord> {
        let removed = self.service_values.remove(key)?;
        if let Some(set) = self.service_values_by_owner.get_mut(&removed.owner) {
            set.remove(key);
            if set.is_empty() {
                self.service_values_by_owner.remove(&removed.owner);
            }
        }
        Some(removed)
    }

    fn remove_service_values_for_owner(&mut self, owner: GuestResourceOwner) {
        if let Some(keys) = self.service_values_by_owner.remove(&owner) {
            for key in keys {
                self.service_values.remove(&key);
            }
        }
    }

    pub(crate) fn insert_root_service_publication(
        &mut self,
        token: u32,
        publication: RootServicePublication,
    ) {
        let handle = publication.handle;
        let value = publication.value.clone();
        if let Some(prev) = self.root_service_publications.insert(token, publication) {
            self.root_service_token_by_value.remove(&prev.value);
            if prev.handle != handle
                && let Some(set) = self
                    .root_service_publications_by_handle
                    .get_mut(&prev.handle)
            {
                set.remove(&token);
                if set.is_empty() {
                    self.root_service_publications_by_handle
                        .remove(&prev.handle);
                }
            }
        }
        self.root_service_publications_by_handle
            .entry(handle)
            .or_default()
            .insert(token);
        self.root_service_token_by_value.insert(value, token);
    }

    pub(crate) fn remove_root_service_publication(
        &mut self,
        token: u32,
    ) -> Option<RootServicePublication> {
        let removed = self.root_service_publications.remove(&token)?;
        self.root_service_token_by_value.remove(&removed.value);
        if let Some(set) = self
            .root_service_publications_by_handle
            .get_mut(&removed.handle)
        {
            set.remove(&token);
            if set.is_empty() {
                self.root_service_publications_by_handle
                    .remove(&removed.handle);
            }
        }
        Some(removed)
    }

    pub(crate) fn rebind_root_service_publication_value(
        &mut self,
        old_value: &ExecutorLocalValue,
        new_value: ExecutorLocalValue,
    ) {
        if let Some(token) = self.root_service_token_by_value.remove(old_value) {
            if let Some(record) = self.root_service_publications.get_mut(&token) {
                record.value = new_value.clone();
            }
            self.root_service_token_by_value.insert(new_value, token);
        }
    }

    pub(crate) fn insert_effect_callback(&mut self, token: u32, handle: GuestEffectHandle) {
        let owner = handle.owner;
        let has_cb = handle.callback.is_some();
        let child_len = handle.children.len();
        if let Some(prev) = self.effect_callbacks.insert(token, handle) {
            self.live_effect_callbacks_present = self
                .live_effect_callbacks_present
                .saturating_sub(usize::from(prev.callback.is_some()));
            self.live_effect_children_only = self
                .live_effect_children_only
                .saturating_sub(prev.children.len());
            if prev.owner != owner
                && let Some(set) = self.effect_callbacks_by_owner.get_mut(&prev.owner)
            {
                set.remove(&token);
                if set.is_empty() {
                    self.effect_callbacks_by_owner.remove(&prev.owner);
                }
            }
        }
        self.live_effect_callbacks_present += usize::from(has_cb);
        self.live_effect_children_only += child_len;
        self.effect_callbacks_by_owner
            .entry(owner)
            .or_default()
            .insert(token);
    }

    pub(crate) fn remove_effect_callback(&mut self, token: u32) -> Option<GuestEffectHandle> {
        let removed = self.effect_callbacks.remove(&token)?;
        self.live_effect_callbacks_present = self
            .live_effect_callbacks_present
            .saturating_sub(usize::from(removed.callback.is_some()));
        self.live_effect_children_only = self
            .live_effect_children_only
            .saturating_sub(removed.children.len());
        if let Some(set) = self.effect_callbacks_by_owner.get_mut(&removed.owner) {
            set.remove(&token);
            if set.is_empty() {
                self.effect_callbacks_by_owner.remove(&removed.owner);
            }
        }
        Some(removed)
    }

    fn remove_effect_callbacks_for_owner(&mut self, owner: GuestResourceOwner) {
        if let Some(tokens) = self.effect_callbacks_by_owner.remove(&owner) {
            for token in tokens {
                if let Some(removed) = self.effect_callbacks.remove(&token) {
                    self.live_effect_callbacks_present = self
                        .live_effect_callbacks_present
                        .saturating_sub(usize::from(removed.callback.is_some()));
                    self.live_effect_children_only = self
                        .live_effect_children_only
                        .saturating_sub(removed.children.len());
                }
            }
        }
    }

    pub(crate) fn insert_event_callback(&mut self, id: u32, entry: GuestCallbackHandle) {
        let runtime = entry.runtime;
        let owner = entry.foreign_owner;
        let correlation = entry.registration.correlation_id();
        if let Some(prev) = self.event_callbacks.insert(id, entry) {
            self.event_callbacks_by_correlation
                .remove(&(prev.runtime, prev.registration.correlation_id()));
            if let Some(set) = self.event_callbacks_by_runtime.get_mut(&prev.runtime) {
                set.remove(&id);
                if set.is_empty() {
                    self.event_callbacks_by_runtime.remove(&prev.runtime);
                }
            }
            if let Some(prev_owner) = prev.foreign_owner
                && let Some(set) = self.event_callbacks_by_owner.get_mut(&prev_owner)
            {
                set.remove(&id);
                if set.is_empty() {
                    self.event_callbacks_by_owner.remove(&prev_owner);
                }
            }
        }
        self.event_callbacks_by_runtime
            .entry(runtime)
            .or_default()
            .insert(id);
        self.event_callbacks_by_correlation
            .insert((runtime, correlation), id);
        if let Some(owner) = owner {
            self.event_callbacks_by_owner
                .entry(owner)
                .or_default()
                .insert(id);
        }
    }

    pub(crate) fn remove_event_callback(&mut self, id: u32) -> Option<GuestCallbackHandle> {
        let removed = self.event_callbacks.remove(&id)?;
        self.event_callbacks_by_correlation
            .remove(&(removed.runtime, removed.registration.correlation_id()));
        if let Some(set) = self.event_callbacks_by_runtime.get_mut(&removed.runtime) {
            set.remove(&id);
            if set.is_empty() {
                self.event_callbacks_by_runtime.remove(&removed.runtime);
            }
        }
        if let Some(owner) = removed.foreign_owner
            && let Some(set) = self.event_callbacks_by_owner.get_mut(&owner)
        {
            set.remove(&id);
            if set.is_empty() {
                self.event_callbacks_by_owner.remove(&owner);
            }
        }
        Some(removed)
    }

    pub(crate) fn insert_dispatch_session(&mut self, id: u32, session: GuestDispatchSession) {
        let runtime = session.runtime;
        if let Some(prev) = self.dispatch_sessions.insert(id, session)
            && prev.runtime != runtime
            && let Some(set) = self.dispatch_sessions_by_runtime.get_mut(&prev.runtime)
        {
            set.remove(&id);
            if set.is_empty() {
                self.dispatch_sessions_by_runtime.remove(&prev.runtime);
            }
        }
        self.dispatch_sessions_by_runtime
            .entry(runtime)
            .or_default()
            .insert(id);
    }

    pub(crate) fn remove_dispatch_session(&mut self, id: u32) -> Option<GuestDispatchSession> {
        let removed = self.dispatch_sessions.remove(&id)?;
        if let Some(set) = self.dispatch_sessions_by_runtime.get_mut(&removed.runtime) {
            set.remove(&id);
            if set.is_empty() {
                self.dispatch_sessions_by_runtime.remove(&removed.runtime);
            }
        }
        Some(removed)
    }

    fn remove_pending_invocations_for_session(&mut self, session: u32) {
        let keys: Vec<(u32, u32)> = self
            .pending_invocations
            .range((session, 0)..=(session, u32::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.pending_invocations.remove(&key);
        }
    }

    pub(crate) fn insert_consumed_next_token(
        &mut self,
        key: (u32, u32),
        owner: ConsumedTokenOwner,
    ) {
        if let Some(prev_owner) = self.consumed_next_tokens.insert(key, owner)
            && prev_owner != owner
            && let Some(set) = self.consumed_next_tokens_by_owner.get_mut(&prev_owner)
        {
            set.remove(&key);
            if set.is_empty() {
                self.consumed_next_tokens_by_owner.remove(&prev_owner);
            }
        }
        self.consumed_next_tokens_by_owner
            .entry(owner)
            .or_default()
            .insert(key);
    }

    pub(crate) fn remove_consumed_next_tokens_for_owner(&mut self, owner: ConsumedTokenOwner) {
        if let Some(keys) = self.consumed_next_tokens_by_owner.remove(&owner) {
            for key in keys {
                self.consumed_next_tokens.remove(&key);
            }
        }
    }

    pub(crate) fn insert_registry_identity(
        &mut self,
        projection: u32,
        record: RegistryIdentityRecord,
    ) {
        let key = (record.root_projection, record.identity);
        let root = record.root_projection;
        if let Some(prev) = self.registry_identities.insert(projection, record) {
            self.registry_projection_by_key
                .remove(&(prev.root_projection, prev.identity));
            if let Some(set) = self.registries_by_root.get_mut(&prev.root_projection) {
                set.remove(&projection);
                if set.is_empty() {
                    self.registries_by_root.remove(&prev.root_projection);
                }
            }
        }
        self.registry_projection_by_key.insert(key, projection);
        self.registries_by_root
            .entry(root)
            .or_default()
            .insert(projection);
    }

    pub(crate) fn remove_registry_identity(
        &mut self,
        projection: u32,
    ) -> Option<RegistryIdentityRecord> {
        let removed = self.registry_identities.remove(&projection)?;
        self.registry_projection_by_key
            .remove(&(removed.root_projection, removed.identity));
        if let Some(set) = self.registries_by_root.get_mut(&removed.root_projection) {
            set.remove(&projection);
            if set.is_empty() {
                self.registries_by_root.remove(&removed.root_projection);
            }
        }
        Some(removed)
    }

    pub(crate) fn clear_registry_identities(&mut self) {
        self.registry_identities.clear();
        self.registry_projection_by_key.clear();
        self.registries_by_root.clear();
    }

    pub(crate) fn clear_root_projections(&mut self) {
        self.root_projections.clear();
        self.root_projection_fibers.clear();
    }

    pub(crate) fn insert_child_record(&mut self, child: u64, record: ChildRecord) {
        let owner = record.owner_instance;
        let parent = record.parent_child;
        let reg = record.registry_identity;
        if let Some(prev) = self.child_records.insert(child, record) {
            self.unindex_child_record_keys(
                child,
                prev.owner_instance,
                prev.parent_child,
                prev.registry_identity,
            );
        }
        self.children_by_owner_instance
            .entry(owner)
            .or_default()
            .insert(child);
        if let Some(parent) = parent {
            self.children_by_parent
                .entry(parent)
                .or_default()
                .insert(child);
        }
        self.children_by_registry_identity
            .entry(reg)
            .or_default()
            .insert(child);
    }

    fn unindex_child_record_keys(
        &mut self,
        child: u64,
        owner: Option<u64>,
        parent: Option<u64>,
        reg: u32,
    ) {
        if let Some(set) = self.children_by_owner_instance.get_mut(&owner) {
            set.remove(&child);
            if set.is_empty() {
                self.children_by_owner_instance.remove(&owner);
            }
        }
        if let Some(parent) = parent
            && let Some(set) = self.children_by_parent.get_mut(&parent)
        {
            set.remove(&child);
            if set.is_empty() {
                self.children_by_parent.remove(&parent);
            }
        }
        if let Some(set) = self.children_by_registry_identity.get_mut(&reg) {
            set.remove(&child);
            if set.is_empty() {
                self.children_by_registry_identity.remove(&reg);
            }
        }
    }

    pub(crate) fn remove_child_record(&mut self, child: u64) -> Option<ChildRecord> {
        let removed = self.child_records.remove(&child)?;
        self.unindex_child_record_keys(
            child,
            removed.owner_instance,
            removed.parent_child,
            removed.registry_identity,
        );
        Some(removed)
    }

    pub(crate) fn rebind_single_child_registry_identity(
        &mut self,
        child: u64,
        new_registry_identity: u32,
    ) {
        let Some(record) = self.child_records.get_mut(&child) else {
            return;
        };
        let old = record.registry_identity;
        if old == new_registry_identity {
            return;
        }
        record.registry_identity = new_registry_identity;
        if let Some(set) = self.children_by_registry_identity.get_mut(&old) {
            set.remove(&child);
            if set.is_empty() {
                self.children_by_registry_identity.remove(&old);
            }
        }
        self.children_by_registry_identity
            .entry(new_registry_identity)
            .or_default()
            .insert(child);
    }

    pub(crate) fn migrate_children_registry_identity(&mut self, from: u32, to: u32) {
        if from == to {
            return;
        }
        if let Some(children) = self.children_by_registry_identity.remove(&from) {
            let target_set = self.children_by_registry_identity.entry(to).or_default();
            for child in children {
                if let Some(record) = self.child_records.get_mut(&child) {
                    record.registry_identity = to;
                }
                target_set.insert(child);
            }
        }
        if let Some(pending) = self.pending_by_registry_identity.remove(&from) {
            let target_set = self.pending_by_registry_identity.entry(to).or_default();
            for child in pending {
                if let Some(record) = self.pending_child_records.get_mut(&child) {
                    record.registry_identity = to;
                }
                target_set.insert(child);
            }
        }
    }

    pub(crate) fn insert_pending_child_record(&mut self, child: u64, record: PendingChildRecord) {
        let parent = record.parent_child;
        let reg = record.registry_identity;
        if let Some(prev) = self.pending_child_records.insert(child, record) {
            self.unindex_pending_child_keys(child, prev.parent_child, prev.registry_identity);
        }
        if let Some(parent) = parent {
            self.pending_children_by_parent
                .entry(parent)
                .or_default()
                .insert(child);
        }
        self.pending_by_registry_identity
            .entry(reg)
            .or_default()
            .insert(child);
    }

    fn unindex_pending_child_keys(&mut self, child: u64, parent: Option<u64>, reg: u32) {
        if let Some(parent) = parent
            && let Some(set) = self.pending_children_by_parent.get_mut(&parent)
        {
            set.remove(&child);
            if set.is_empty() {
                self.pending_children_by_parent.remove(&parent);
            }
        }
        if let Some(set) = self.pending_by_registry_identity.get_mut(&reg) {
            set.remove(&child);
            if set.is_empty() {
                self.pending_by_registry_identity.remove(&reg);
            }
        }
    }

    pub(crate) fn remove_pending_child_record(&mut self, child: u64) -> Option<PendingChildRecord> {
        let removed = self.pending_child_records.remove(&child)?;
        self.unindex_pending_child_keys(child, removed.parent_child, removed.registry_identity);
        Some(removed)
    }

    pub(crate) fn insert_child_effect_reply(
        &mut self,
        token: u32,
        child: u64,
        reply: oneshot::Sender<ChildApplyOutcome>,
    ) {
        if let Some((prev_child, _)) = self.child_effect_replies.insert(token, (child, reply))
            && prev_child != child
            && let Some(set) = self.child_effect_replies_by_child.get_mut(&prev_child)
        {
            set.remove(&token);
            if set.is_empty() {
                self.child_effect_replies_by_child.remove(&prev_child);
            }
        }
        self.child_effect_replies_by_child
            .entry(child)
            .or_default()
            .insert(token);
    }

    pub(crate) fn remove_child_effect_reply(
        &mut self,
        token: u32,
    ) -> Option<(u64, oneshot::Sender<ChildApplyOutcome>)> {
        let removed = self.child_effect_replies.remove(&token)?;
        if let Some(set) = self.child_effect_replies_by_child.get_mut(&removed.0) {
            set.remove(&token);
            if set.is_empty() {
                self.child_effect_replies_by_child.remove(&removed.0);
            }
        }
        Some(removed)
    }

    pub(crate) fn insert_foreign_mixin(&mut self, token: u32, record: ForeignMixinRecord) {
        let owner = record.owner;
        let count = record.count;
        if let Some(prev) = self.foreign_mixin_registrations.insert(token, record) {
            self.live_foreign_mixin_entries =
                self.live_foreign_mixin_entries.saturating_sub(prev.count);
            if prev.owner != owner
                && let Some(set) = self.foreign_mixins_by_owner.get_mut(&prev.owner)
            {
                set.remove(&token);
                if set.is_empty() {
                    self.foreign_mixins_by_owner.remove(&prev.owner);
                }
            }
        }
        self.live_foreign_mixin_entries += count;
        self.foreign_mixins_by_owner
            .entry(owner)
            .or_default()
            .insert(token);
    }

    pub(crate) fn remove_foreign_mixin(&mut self, token: u32) -> Option<ForeignMixinRecord> {
        let removed = self.foreign_mixin_registrations.remove(&token)?;
        self.live_foreign_mixin_entries = self
            .live_foreign_mixin_entries
            .saturating_sub(removed.count);
        if let Some(set) = self.foreign_mixins_by_owner.get_mut(&removed.owner) {
            set.remove(&token);
            if set.is_empty() {
                self.foreign_mixins_by_owner.remove(&removed.owner);
            }
        }
        Some(removed)
    }

    fn portable_capability_observation(&self) -> PortableCapabilityObservation {
        PortableCapabilityObservation {
            owned: self.portable_capability_owned.len(),
            references: self.portable_capability_refs.len(),
            senders: self.portable_capability_senders.len(),
            receivers: self.portable_capability_receivers.len(),
        }
    }

    fn retire_instance_portable_handles(&mut self, instance: u64) {
        self.drain_retired_capability_providers();
        self.portable_event_checkpoints.remove(&instance);
        let Some(handles) = self.instance_portable_handles.remove(&instance) else {
            return;
        };
        for h in handles.references {
            self.portable_references.remove(&h);
        }
        for h in handles.providers {
            self.portable_providers.remove(&h);
        }
        for h in handles.owned {
            self.portable_capability_owned.remove(&h);
        }
        for h in handles.refs {
            self.portable_capability_refs.remove(&h);
        }
        for h in handles.senders {
            self.portable_capability_senders.remove(&h);
        }
        for h in handles.receivers {
            self.portable_capability_receivers.remove(&h);
        }
        for h in handles.event_callbacks {
            self.portable_event_callbacks.remove(&h);
        }
        for h in handles.event_registrations {
            self.portable_event_registrations.remove(&h);
        }
        for h in handles.waterfalls {
            self.portable_event_waterfalls.remove(&h);
        }
        for h in handles.failure_receipts {
            self.event_failure_receipts.remove(&h);
        }
    }

    pub(crate) fn terminal_ledger_from_op_state(state: &OpState) -> DomainResourceLedger {
        let domain = state.borrow::<DomainState>();
        let package_graph_owners = state
            .try_borrow::<PackageGraphRegistry>()
            .map_or(0, PackageGraphRegistry::owner_count);
        domain.terminal_ledger_with_package_owners(package_graph_owners)
    }

    fn terminal_ledger_with_package_owners(
        &self,
        package_graph_owners: usize,
    ) -> DomainResourceLedger {
        let (external_claims, external_bridge_handles) =
            match self.child_external_effect_queue.as_ref() {
                Some(queue) => (queue.pending_len(), 1),
                None => (0, 0),
            };
        DomainResourceLedger {
            context_handles: self.handles.len(),
            runtimes: self.runtime_handles.len(),
            runtime_owners: self.runtime_owners.len(),
            foreign_contexts: self.foreign_contexts.len(),
            child_fibers: self.child_records.len(),
            pending_child_fibers: self.pending_child_records.len(),
            child_realms: self.child_realms.len(),
            registry_identities: self.registry_identities.len(),
            root_projections: self.root_projections.len(),
            fiber_projections: self.fiber_projections.len(),
            js_registry_projections: self.js_registry_runtime_projections,
            js_child_projections: self.js_child_fiber_projections,
            js_root_projections: self.js_root_context_projections,
            effect_generations: self.effect_generations.len(),
            root_effect_groups: self.root_effect_groups.len(),
            effect_callbacks: self.effect_callbacks.len(),
            effect_children: self.live_effect_children_only + self.live_effect_callbacks_present,
            effect_replies: self.child_effect_replies.len(),
            external_effect_claims: external_claims,
            external_effect_bridge_handles: external_bridge_handles,
            event_callbacks: self.event_callbacks.len(),
            event_hubs: self.event_hubs.len(),
            dispatch_sessions: self.dispatch_sessions.len(),
            pending_invocations: self.pending_invocations.len(),
            consumed_next_tokens: self.consumed_next_tokens.len(),
            function_plugin_effects: self.function_plugin_effects.len(),
            prepared_config_values: self.prepared_config_values.len(),
            package_graph_leases: self.package_graph_leases.len(),
            package_graph_owners,
            service_values: self.service_values.len(),
            portable_references: self.portable_references.len(),
            portable_providers: self.portable_providers.len(),
            portable_provider_invocations: usize::from(self.portable_provider_invocation.is_some())
                + self.portable_provider_outcomes.len(),
            portable_capability_owned: self.portable_capability_owned.len(),
            portable_capability_refs: self.portable_capability_refs.len(),
            portable_capability_senders: self.portable_capability_senders.len(),
            portable_capability_receivers: self.portable_capability_receivers.len(),
            portable_event_callbacks: self.portable_event_callbacks.len(),
            portable_event_invocation: usize::from(self.portable_event_invocation.is_some())
                + usize::from(self.portable_event_active_invocation.is_some())
                + usize::from(self.portable_event_outcome.is_some())
                + usize::from(self.portable_event_active_next.is_some())
                + usize::from(self.portable_event_active_callback.is_some()),
            portable_event_waterfalls: self.portable_event_waterfalls.len(),
            portable_event_next: self.portable_event_next.len(),
            portable_event_next_failures: self.portable_event_next_failures.len(),
            portable_event_failure_receipts: self.event_failure_receipts.len(),
            root_service_publications: self.root_service_publications.len(),
            mixin_registrations: self.foreign_mixin_registrations.len(),
            loader_entries: self.loader_entries.len(),
            diagnostic_records: self.host_diagnostics.pending.len()
                + usize::from(self.host_diagnostics.correlation.is_some()),
            active_instance: usize::from(self.active_instance.is_some()),
            effect_outcomes: usize::from(self.effect_outcomes.is_some()),
            pending_trace: usize::from(self.trace.is_some()) + self.correlated_traces.len(),
            environment_timers: None,
            fetch_bodies: None,
            fetch_readers: None,
            fetch_requests: None,
        }
    }

    pub(crate) fn child_external_effect_bridge(&mut self) -> Arc<ChildExternalClaimQueue> {
        Arc::clone(
            self.child_external_effect_queue
                .get_or_insert_with(ChildExternalClaimQueue::new),
        )
    }

    pub(crate) fn maybe_retire_child_external_effect_bridge(&mut self) {
        if self.child_records.is_empty()
            && self.pending_child_records.is_empty()
            && self.child_effect_replies.is_empty()
            && self
                .child_external_effect_queue
                .as_ref()
                .is_none_or(|queue| !queue.has_in_flight_or_queued())
        {
            self.child_external_effect_queue = None;
        }
    }

    pub(crate) fn remove_child_effect_resources(&mut self, child: u64) {
        self.effect_generations.remove(&child);
        self.remove_effect_callbacks_for_owner(GuestResourceOwner::Foreign(child));
        if let Some(tokens) = self.child_effect_replies_by_child.remove(&child) {
            for token in tokens {
                self.child_effect_replies.remove(&token);
            }
        }
        if let Some(queue) = self.child_external_effect_queue.as_ref() {
            queue.remove_child(child);
        }
        self.remove_service_values_for_owner(GuestResourceOwner::Foreign(child));
    }

    pub(crate) fn insert_foreign_context(
        &mut self,
        instance: u64,
        context: ForeignContext,
        fiber: ForeignFiberProjection,
        root_projection: u32,
    ) -> Result<Option<ForeignContextRecord>, deno_error::JsErrorBox> {
        let next_gen = self
            .next_foreign_projection_generation
            .checked_add(1)
            .ok_or_else(|| {
                deno_error::JsErrorBox::generic("foreign Context projection generation overflow")
            })?;
        self.next_foreign_projection_generation = next_gen;
        let previous = self.foreign_contexts.insert(
            instance,
            ForeignContextRecord {
                projection_generation: next_gen,
                generation: context.generation_handle(),
                context,
                fiber,
                root_projection,
            },
        );
        if let Some(prev) = &previous
            && prev.root_projection != root_projection
            && let Some(set) = self.foreign_contexts_by_root.get_mut(&prev.root_projection)
        {
            set.remove(&instance);
            if set.is_empty() {
                self.foreign_contexts_by_root.remove(&prev.root_projection);
            }
        }
        self.foreign_contexts_by_root
            .entry(root_projection)
            .or_default()
            .insert(instance);
        Ok(previous)
    }

    pub(crate) fn root_projection_for(
        &mut self,
        fiber: &FiberId,
    ) -> Result<u32, deno_error::JsErrorBox> {
        match self.root_projections.get(fiber) {
            Some(projection) => Ok(*projection),
            None => {
                let projection = self.next_root_projection.checked_add(1).ok_or_else(|| {
                    deno_error::JsErrorBox::generic("root projection handle overflow")
                })?;
                self.next_root_projection = projection;
                self.root_projections.insert(fiber.clone(), projection);
                self.root_projection_fibers
                    .insert(projection, fiber.clone());
                Ok(projection)
            }
        }
    }

    pub(crate) fn fiber_projection_for(
        &mut self,
        fiber: &FiberId,
    ) -> Result<u32, deno_error::JsErrorBox> {
        match self.fiber_projections.get(fiber) {
            Some(projection) => Ok(*projection),
            None => {
                let projection = self.next_fiber_projection.checked_add(1).ok_or_else(|| {
                    deno_error::JsErrorBox::generic("fiber projection handle overflow")
                })?;
                self.next_fiber_projection = projection;
                self.fiber_projections.insert(fiber.clone(), projection);
                Ok(projection)
            }
        }
    }

    pub(crate) fn insert_handle(
        &mut self,
        runtime: u64,
        context: Context,
        root_projection: u32,
    ) -> Result<u32, deno_error::JsErrorBox> {
        let handle = self
            .next_handle
            .checked_add(1)
            .ok_or_else(|| deno_error::JsErrorBox::generic("context handle overflow"))?;
        self.next_handle = handle;
        self.handles.insert(
            handle,
            ContextHandle {
                runtime,
                context,
                root_projection,
            },
        );
        self.handles_by_root
            .entry(root_projection)
            .or_default()
            .insert(handle);
        self.runtime_handles
            .entry(runtime)
            .or_default()
            .insert(handle);
        Ok(handle)
    }

    pub(crate) fn insert_runtime_owner(&mut self, runtime: u64, owner: Option<u64>) {
        if let Some(prev) = self.runtime_owners.insert(runtime, owner)
            && prev != owner
            && let Some(set) = self.runtimes_by_owner.get_mut(&prev)
        {
            set.remove(&runtime);
            if set.is_empty() {
                self.runtimes_by_owner.remove(&prev);
            }
        }
        self.runtimes_by_owner
            .entry(owner)
            .or_default()
            .insert(runtime);
    }

    fn remove_runtime_owner(&mut self, runtime: u64) {
        if let Some(owner) = self.runtime_owners.remove(&runtime)
            && let Some(set) = self.runtimes_by_owner.get_mut(&owner)
        {
            set.remove(&runtime);
            if set.is_empty() {
                self.runtimes_by_owner.remove(&owner);
            }
        }
    }

    fn counters(&self) -> LeakCounters {
        LeakCounters {
            created_runtimes: self.created_runtimes,
            live_runtimes: self.runtime_handles.len(),
            peak_live_runtimes: self.peak_live_runtimes,
            live_context_handles: self.handles.len(),
            live_js_callbacks: self
                .event_profile_observed
                .then_some(self.event_callbacks.len()),
            live_resources: self.event_profile_observed.then_some(
                self.event_callbacks.len()
                    + self.dispatch_sessions.len()
                    + self.pending_invocations.len()
                    + self.consumed_next_tokens.len(),
            ),
        }
    }

    pub(crate) fn release_runtime(&mut self, runtime: u64) {
        let started = self.probe_timings.as_ref().map(|_| Instant::now());
        self.remove_runtime_events(runtime);
        self.remove_consumed_next_tokens_for_owner(ConsumedTokenOwner::StandaloneRuntime(runtime));
        if let Some(handles) = self.runtime_handles.remove(&runtime) {
            for handle in &handles {
                if let Some(record) = self.handles.remove(handle) {
                    let mut root_empty = false;
                    if let Some(set) = self.handles_by_root.get_mut(&record.root_projection) {
                        set.remove(handle);
                        if set.is_empty() {
                            self.handles_by_root.remove(&record.root_projection);
                            root_empty = !self
                                .foreign_contexts_by_root
                                .contains_key(&record.root_projection);
                        }
                    }
                    if root_empty
                        && let Some(fiber_id) =
                            self.root_projection_fibers.remove(&record.root_projection)
                    {
                        self.root_projections.remove(&fiber_id);
                    }
                }
                self.root_effect_groups.remove(handle);
                self.remove_effect_callbacks_for_owner(GuestResourceOwner::Context(*handle));
                if let Some(tokens) = self.root_service_publications_by_handle.remove(handle) {
                    for token in tokens {
                        if let Some(removed) = self.root_service_publications.remove(&token) {
                            self.root_service_token_by_value.remove(&removed.value);
                        }
                    }
                }
                self.remove_service_values_for_owner(GuestResourceOwner::Context(*handle));
            }
        }
        self.remove_runtime_owner(runtime);
        if self.runtime_handles.is_empty()
            && self.child_records.is_empty()
            && self.pending_child_records.is_empty()
            && self.foreign_contexts.is_empty()
        {
            self.fiber_projections.clear();
        }
        self.maybe_retire_child_external_effect_bridge();
        if let (Some(started), Some(timings)) = (started, self.probe_timings.as_mut()) {
            timings.cleanup_us.push(elapsed_us(started));
        }
    }

    pub(crate) fn release_instance_runtimes(&mut self, instance: u64) {
        if let Some(runtimes) = self.runtimes_by_owner.remove(&Some(instance)) {
            for runtime in runtimes {
                self.release_runtime(runtime);
            }
        }
        if let Some(children) = self.children_by_owner_instance.remove(&Some(instance)) {
            for child in children {
                self.remove_child_effect_resources(child);
                if let Some(record) = self.remove_child_record(child) {
                    record.activation.close();
                }
                self.retire_foreign_instance_resources(child);
            }
        }
        self.maybe_retire_child_external_effect_bridge();
    }

    pub(crate) fn release_unowned_runtimes(&mut self) {
        if let Some(runtimes) = self.runtimes_by_owner.remove(&None) {
            for runtime in runtimes {
                self.release_runtime(runtime);
            }
        }
        if let Some(children) = self.children_by_owner_instance.remove(&None) {
            for child in children {
                self.remove_child_effect_resources(child);
                if let Some(record) = self.remove_child_record(child) {
                    record.activation.close();
                }
                self.retire_foreign_instance_resources(child);
            }
        }
        self.maybe_retire_child_external_effect_bridge();
    }

    pub(crate) fn retire_foreign_instance_resources(&mut self, instance: u64) {
        self.function_plugin_effects.remove(&instance);
        self.retire_foreign_event_context(instance);
        self.remove_consumed_next_tokens_for_owner(ConsumedTokenOwner::ForeignInstance(instance));
        self.retire_instance_portable_handles(instance);
        self.remove_service_values_for_owner(GuestResourceOwner::Foreign(instance));
        if let Some(tokens) = self.foreign_mixins_by_owner.remove(&instance) {
            for token in tokens {
                if let Some(removed) = self.foreign_mixin_registrations.remove(&token) {
                    self.live_foreign_mixin_entries = self
                        .live_foreign_mixin_entries
                        .saturating_sub(removed.count);
                }
            }
        }
    }

    pub(crate) fn remove_effect_generation(&mut self, instance: u64) {
        self.effect_generations.remove(&instance);
        self.remove_effect_callbacks_for_owner(GuestResourceOwner::Foreign(instance));
    }

    fn retire_foreign_event_context(&mut self, instance: u64) {
        self.package_graph_leases.remove(&instance);
        if let Some(record) = self.foreign_contexts.remove(&instance) {
            let mut last_peer = true;
            if let Some(set) = self
                .foreign_contexts_by_root
                .get_mut(&record.root_projection)
            {
                set.remove(&instance);
                if set.is_empty() {
                    self.foreign_contexts_by_root
                        .remove(&record.root_projection);
                } else {
                    last_peer = false;
                }
            }
            if let Some(callbacks) = self.event_callbacks_by_owner.remove(&instance) {
                for id in callbacks {
                    if let Some(callback) = self.remove_event_callback(id) {
                        callback.registration.remove();
                    }
                }
            }
            if last_peer {
                self.remove_guest_events(GuestEventRuntime::Foreign(record.root_projection));
            }
        }
    }

    pub(crate) fn foreign_event_name(
        &mut self,
        event: &str,
    ) -> Result<String, deno_error::JsErrorBox> {
        static NEXT_DOMAIN: AtomicU64 = AtomicU64::new(0);
        let domain = match self.foreign_event_domain {
            Some(domain) => domain,
            None => {
                let mut cur = NEXT_DOMAIN.load(Ordering::Relaxed);
                let allocated = loop {
                    let next = cur.checked_add(1).ok_or_else(|| {
                        deno_error::JsErrorBox::generic("foreign Event domain counter exhausted")
                    })?;
                    match NEXT_DOMAIN.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break cur,
                        Err(actual) => cur = actual,
                    }
                };
                self.foreign_event_domain = Some(allocated);
                allocated
            }
        };
        Ok(format!("exact-js/{domain}/{event}"))
    }

    fn remove_runtime_events(&mut self, runtime: u64) {
        self.remove_guest_events(GuestEventRuntime::Fixture(runtime));
    }

    fn remove_guest_events(&mut self, runtime: GuestEventRuntime) {
        if let Some(callback_ids) = self.event_callbacks_by_runtime.remove(&runtime) {
            for callback in callback_ids {
                if let Some(entry) = self.event_callbacks.remove(&callback) {
                    self.event_callbacks_by_correlation
                        .remove(&(entry.runtime, entry.registration.correlation_id()));
                    if let Some(owner) = entry.foreign_owner
                        && let Some(set) = self.event_callbacks_by_owner.get_mut(&owner)
                    {
                        set.remove(&callback);
                        if set.is_empty() {
                            self.event_callbacks_by_owner.remove(&owner);
                        }
                    }
                    entry.registration.remove();
                }
            }
        }
        if let Some(session_ids) = self.dispatch_sessions_by_runtime.remove(&runtime) {
            for session in session_ids {
                self.dispatch_sessions.remove(&session);
                self.remove_pending_invocations_for_session(session);
            }
        }
        self.event_hubs.remove(&runtime);
    }
}

pub(crate) fn child_is_live(record: &ChildRecord) -> bool {
    record.handle.as_ref().map_or_else(
        || record.context.validate().is_ok(),
        |handle| handle.state() != FiberState::Disposed,
    )
}

pub(crate) fn resolve_registry_identity(
    state: &DomainState,
    root_projection: u32,
    identity: ForeignRegistryIdentity,
) -> Option<ForeignRegistryIdentity> {
    if let Some(handle) = state
        .handles_by_root
        .get(&root_projection)
        .and_then(|handles| handles.iter().next())
        .and_then(|handle| state.handles.get(handle))
    {
        return Some(resolve_foreign_registry_identity(&handle.context, identity));
    }
    state
        .foreign_contexts_by_root
        .get(&root_projection)
        .and_then(|instances| instances.iter().next())
        .and_then(|instance| state.foreign_contexts.get(instance))
        .map(|context| context.context.resolve_registry_identity(identity))
}

pub(crate) fn replace_registry_alias(
    state: &DomainState,
    root_projection: u32,
    source: ForeignRegistryIdentity,
    target: ForeignRegistryIdentity,
) -> Option<ForeignRegistryIdentity> {
    if let Some(handle) = state
        .handles_by_root
        .get(&root_projection)
        .and_then(|handles| handles.iter().next())
        .and_then(|handle| state.handles.get(handle))
    {
        return Some(replace_foreign_registry_alias(
            &handle.context,
            source,
            target,
        ));
    }
    state
        .foreign_contexts_by_root
        .get(&root_projection)
        .into_iter()
        .flat_map(|instances| instances.iter())
        .filter_map(|instance| state.foreign_contexts.get(instance))
        .find_map(|context| context.context.replace_registry_alias(source, target).ok())
}

pub(crate) fn registry_identity_referenced(
    state: &DomainState,
    root_projection: u32,
    identity: ForeignRegistryIdentity,
) -> bool {
    if let Some(handle) = state
        .handles_by_root
        .get(&root_projection)
        .and_then(|handles| handles.iter().next())
        .and_then(|handle| state.handles.get(handle))
    {
        return foreign_registry_identity_referenced(&handle.context, identity);
    }
    state
        .foreign_contexts_by_root
        .get(&root_projection)
        .and_then(|instances| instances.iter().next())
        .and_then(|instance| state.foreign_contexts.get(instance))
        .is_some_and(|context| context.context.registry_identity_referenced(identity))
}

#[op2(fast)]
fn op_foreign_context_mark_sync_failure(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<(), deno_error::JsErrorBox> {
    state
        .borrow_mut::<DomainState>()
        .effect_generations
        .get_mut(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("foreign Context is absent"))?
        .sync_activation_failure = true;
    Ok(())
}

#[op2(fast)]
fn op_foreign_context_sync_failure(state: &mut OpState, #[bigint] instance: u64) -> bool {
    state
        .borrow::<DomainState>()
        .effect_generations
        .get(&instance)
        .is_some_and(|generation| generation.sync_activation_failure)
}

#[op2]
fn op_effect_register(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<u32, deno_error::JsErrorBox> {
    register_effect_handle(state, instance, Some(callback), false)
}

#[op2(fast)]
fn op_effect_open(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<u32, deno_error::JsErrorBox> {
    register_effect_handle(state, instance, None, true)
}

fn register_effect_handle(
    state: &mut OpState,
    instance: u64,
    callback: Option<v8::Global<v8::Function>>,
    compound: bool,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let generation = state
        .effect_generations
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    generation
        .generation
        .validate()
        .map_err(|_| deno_error::JsErrorBox::type_error("foreign Context generation is stale"))?;
    let next_token = state
        .next_effect
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("effect token overflow"))?;
    let target = generation.target.clone();
    let dispatch_batch = Arc::clone(&generation.dispatch_batch);
    let cleanup_batch = Arc::clone(&dispatch_batch);
    let external_permit = match &target {
        EffectDispatchTarget::Actor { .. } => None,
        EffectDispatchTarget::Child {
            external_events, ..
        } => Some(ExternalEffectPermit::new(Arc::clone(external_events))),
    };
    let registration = generation
        .group
        .register_effect(move || async move {
            let mut external_permit = external_permit;
            match target {
                EffectDispatchTarget::Actor {
                    commands,
                    next_barrier,
                } => {
                    let (reply, response) = oneshot::channel();
                    commands
                        .send(actor::ActorCommand::RunEffect {
                            instance,
                            token: next_token,
                            dispatch_batch: Arc::clone(&cleanup_batch),
                            barrier: next_barrier.lock().take(),
                            reply,
                        })
                        .map_err(|_| ChildApplyError("V8 actor is unavailable".into()))?;
                    cleanup_batch.mark_dispatched();
                    response
                        .await
                        .map_err(|_| ChildApplyError("V8 Effect outcome was abandoned".into()))?
                        .map_err(|error| ChildApplyError(error.to_string()))
                }
                EffectDispatchTarget::Child {
                    events,
                    external_events,
                    direct,
                } => {
                    let (outcome, response) = oneshot::channel();
                    if direct.load(Ordering::Acquire) {
                        if let Some(mut permit) = external_permit.take() {
                            permit.release();
                        }
                        if !events.send(ChildStart::EffectClaim {
                            token: next_token,
                            dispatch_batch: Arc::clone(&cleanup_batch),
                            outcome,
                        }) {
                            return Err(ChildApplyError(
                                "child Effect bridge is unavailable".into(),
                            ));
                        }
                    } else {
                        let permit = external_permit
                            .take()
                            .expect("child effect holds external permit");
                        external_events
                            .send_with_permit(
                                ChildExternalClaim {
                                    child: instance,
                                    token: next_token,
                                    dispatch_batch: Arc::clone(&cleanup_batch),
                                    outcome,
                                },
                                permit,
                            )
                            .map_err(|_| {
                                ChildApplyError("child Effect bridge is unavailable".into())
                            })?;
                    }
                    cleanup_batch.mark_dispatched();
                    response
                        .await
                        .map_err(|_| ChildApplyError("child Effect outcome was abandoned".into()))?
                }
            }
        })
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    state.next_effect = next_token;
    dispatch_batch.register();
    state.insert_effect_callback(
        next_token,
        GuestEffectHandle {
            owner: GuestResourceOwner::Foreign(instance),
            callback,
            children: Vec::new(),
            compound,
            registration: Some(registration),
            dispatch_batch,
        },
    );
    Ok(next_token)
}

#[op2(fast)]
fn op_context_root_effect_open(
    state: &mut OpState,
    handle: u32,
) -> Result<u32, deno_error::JsErrorBox> {
    let context = state
        .borrow::<DomainState>()
        .handles
        .get(&handle)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale root Context"))?;
    let state = state.borrow_mut::<DomainState>();
    let next_token = state
        .next_effect
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("effect token overflow"))?;
    if let std::collections::btree_map::Entry::Vacant(entry) =
        state.root_effect_groups.entry(handle)
    {
        let group = context
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
        entry.insert(group);
    }
    let registration = state.root_effect_groups[&handle]
        .register_effect(|| async { Ok::<(), ChildApplyError>(()) })
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    state.next_effect = next_token;
    let dispatch_batch = Arc::new(EffectDispatchBatch::default());
    dispatch_batch.register();
    state.insert_effect_callback(
        next_token,
        GuestEffectHandle {
            owner: GuestResourceOwner::Context(handle),
            callback: None,
            children: Vec::new(),
            compound: true,
            registration: Some(registration),
            dispatch_batch,
        },
    );
    Ok(next_token)
}

#[op2(fast)]
fn op_effect_disarm(state: &mut OpState, token: u32) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(handle) = state.effect_callbacks.get_mut(&token) else {
        return false;
    };
    let Some(registration) = handle.registration.take() else {
        return false;
    };
    if registration.disarm() {
        handle.dispatch_batch.disarm();
        true
    } else {
        false
    }
}

#[op2]
fn op_effect_callback_set(
    state: &mut OpState,
    token: u32,
    #[scoped] callback: v8::Global<v8::Function>,
) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(handle) = state.effect_callbacks.get_mut(&token) else {
        return false;
    };
    if !handle.compound || handle.callback.is_some() {
        return false;
    }
    handle.callback = Some(callback);
    state.live_effect_callbacks_present += 1;
    true
}

#[op2]
fn op_effect_child_push(
    state: &mut OpState,
    token: u32,
    #[scoped] callback: v8::Global<v8::Function>,
) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(handle) = state.effect_callbacks.get_mut(&token) else {
        return false;
    };
    if !handle.compound {
        return false;
    }
    handle.children.push(callback);
    state.live_effect_children_only += 1;
    true
}

#[op2(fast)]
fn op_effect_child_has(state: &mut OpState, token: u32) -> bool {
    state
        .borrow::<DomainState>()
        .effect_callbacks
        .get(&token)
        .is_some_and(|handle| !handle.children.is_empty())
}

#[op2]
fn op_effect_child_take(
    state: &mut OpState,
    token: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let Some(child) = state
        .effect_callbacks
        .get_mut(&token)
        .and_then(|handle| handle.children.pop())
    else {
        return Err(deno_error::JsErrorBox::type_error("effect child is absent"));
    };
    state.live_effect_children_only = state.live_effect_children_only.saturating_sub(1);
    Ok(child)
}

#[op2(fast)]
fn op_effect_finish(state: &mut OpState, token: u32) -> bool {
    state
        .borrow_mut::<DomainState>()
        .remove_effect_callback(token)
        .is_some()
}

#[op2]
fn op_effect_callback_take(
    state: &mut OpState,
    token: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let Some(handle) = state.effect_callbacks.get_mut(&token) else {
        return Err(deno_error::JsErrorBox::type_error("stale effect token"));
    };
    let callback = handle
        .callback
        .take()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("effect callback is absent"))?;
    state.live_effect_callbacks_present = state.live_effect_callbacks_present.saturating_sub(1);
    let compound = handle.compound;
    if !compound {
        state.remove_effect_callback(token);
    }
    Ok(callback)
}

#[op2]
fn op_record_effect_outcomes(state: &mut OpState, #[serde] outcomes: Vec<GuestEffectOutcome>) {
    state.borrow_mut::<DomainState>().effect_outcomes = Some(outcomes);
}

#[op2(fast)]
fn op_context_new(state: &mut OpState) -> Result<u32, deno_error::JsErrorBox> {
    let measure = state.borrow::<DomainState>().probe_timings.is_some();
    let started = measure.then(Instant::now);
    let context = Context::new();
    let state = state.borrow_mut::<DomainState>();
    let runtime = state
        .next_runtime
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("runtime id overflow"))?;
    let root_id = context.runtime_snapshot().fibers()[0].id().clone();
    let root_projection = state.root_projection_for(&root_id)?;
    let handle = state.insert_handle(runtime, context, root_projection)?;
    state.next_runtime = runtime;
    state.created_runtimes = state.created_runtimes.saturating_add(1);
    let active_owner = state.active_instance;
    state.insert_runtime_owner(runtime, active_owner);
    state.peak_live_runtimes = state.peak_live_runtimes.max(state.runtime_handles.len());
    if let (Some(started), Some(timings)) = (started, state.probe_timings.as_mut()) {
        timings.runtime_create_us.push(elapsed_us(started));
    }
    Ok(handle)
}

#[op2(fast)]
fn op_context_derive(
    state: &mut OpState,
    handle: u32,
    #[string] kind: String,
    #[string] label: String,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let started = state.probe_timings.as_ref().map(|_| Instant::now());
    let Some(parent) = state.handles.get(&handle) else {
        return Ok(0);
    };
    let runtime = parent.runtime;
    let root_projection = parent.root_projection;
    let context = match kind.as_str() {
        "isolate" => parent.context.with_isolated_service(&label),
        "extend" => parent.context.with_child_scope(),
        "intercept" => parent.context.clone(),
        _ => return Ok(0),
    };
    let derived = state.insert_handle(runtime, context, root_projection)?;
    if let (Some(started), Some(timings)) = (started, state.probe_timings.as_mut()) {
        timings
            .bridge_ns
            .push(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
    }
    Ok(derived)
}

#[op2(fast)]
fn op_context_root_dispose(state: &mut OpState, handle: u32) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(runtime) = state.handles.get(&handle).map(|record| record.runtime) else {
        return false;
    };
    if state
        .runtime_owners
        .get(&runtime)
        .is_some_and(Option::is_none)
    {
        state.release_runtime(runtime);
    } else {
        state.remove_runtime_events(runtime);
        state.remove_consumed_next_tokens_for_owner(ConsumedTokenOwner::StandaloneRuntime(runtime));
        state.root_effect_groups.remove(&handle);
    }
    true
}

#[op2(fast)]
fn op_context_handle_root_projection(state: &mut OpState, handle: u32) -> u32 {
    state
        .borrow::<DomainState>()
        .handles
        .get(&handle)
        .map_or(0, |record| record.root_projection)
}

#[op2]
fn op_record_trace(state: &mut OpState, #[serde] trace: serde_json::Value) {
    state.borrow_mut::<DomainState>().trace = Some(trace);
}

#[op2]
fn op_host_pending_child_retirement_set(
    state: &mut OpState,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<(), deno_error::JsErrorBox> {
    let slot = &mut state
        .borrow_mut::<DomainState>()
        .host_pending_child_retirement;
    if slot.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "host pending child retirement callback already installed",
        ));
    }
    *slot = Some(callback);
    Ok(())
}

#[op2]
fn op_timer_ownership_install(
    state: &mut OpState,
    #[scoped] retire: v8::Global<v8::Function>,
    #[scoped] inventory: v8::Global<v8::Function>,
    #[scoped] retire_instance: v8::Global<v8::Function>,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_timer_ownership_install")?;
    let domain = state.borrow_mut::<DomainState>();
    if domain.timer_ownership_retirement.is_some()
        || domain.node_timer_inventory.is_some()
        || domain.instance_timer_retirement.is_some()
    {
        return Err(deno_error::JsErrorBox::generic(
            "timer ownership callbacks already installed",
        ));
    }
    domain.timer_ownership_retirement = Some(retire);
    domain.node_timer_inventory = Some(inventory);
    domain.instance_timer_retirement = Some(retire_instance);
    domain.timer_owner_count = Some(0);
    Ok(())
}

#[op2]
fn op_loader_hooks_install(
    state: &mut OpState,
    #[scoped] abort: v8::Global<v8::Function>,
    #[scoped] retire_profile: v8::Global<v8::Function>,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_hooks_install")?;
    let domain = state.borrow_mut::<DomainState>();
    if domain.loader_occurrence_abort.is_some() || domain.loader_profile_retire.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "loader lifecycle hooks already installed",
        ));
    }
    domain.loader_occurrence_abort = Some(abort);
    domain.loader_profile_retire = Some(retire_profile);
    Ok(())
}

#[op2(fast)]
fn op_timer_owner_count(state: &mut OpState, #[smi] owners: u32, cancelled: bool) {
    let domain = state.borrow_mut::<DomainState>();
    domain.timer_owner_count = Some(owners as usize);
    domain.cancelled_environment_timers += usize::from(cancelled);
}

#[cfg(all(test, feature = "node-compat"))]
pub(crate) async fn retire_node_environment(runtime: &mut JsRuntime) -> Result<()> {
    retire_environment(runtime, true).await
}

pub(crate) async fn retire_environment(
    runtime: &mut JsRuntime,
    guest_available: bool,
) -> Result<()> {
    {
        let state = runtime.op_state();
        let mut state = state.borrow_mut();
        let fetch_resources: Vec<_> = state
            .resource_table
            .names()
            .filter_map(|(id, name)| {
                matches!(
                    name.as_ref(),
                    "fetchResponse" | "fetchRequest" | "fetchCancelHandle"
                )
                .then_some(id)
            })
            .collect();
        for id in fetch_resources {
            state.resource_table.take_any(id)?.close();
        }
    }

    let retire_timers = {
        let state = runtime.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<DomainState>();
        domain.instance_timer_retirement = None;
        domain.timer_ownership_retirement.take()
    };
    let timer_result = if let Some(retire) = retire_timers.filter(|_| guest_available) {
        use deno_core::stats::{RuntimeActivity, RuntimeActivityStatsFilter};
        let timer_ids: Vec<_> = runtime
            .runtime_activity_stats_factory()
            .capture(&RuntimeActivityStatsFilter::default().with_timers())
            .dump()
            .active
            .into_iter()
            .filter_map(|activity| match activity {
                RuntimeActivity::Timer(id, _) | RuntimeActivity::Interval(id, _) => Some(id),
                _ => None,
            })
            .collect();
        let timer_ids = {
            deno_core::scope!(scope, runtime);
            let ids =
                deno_core::serde_v8::to_v8(scope, timer_ids).expect("Deno timer IDs serialize");
            v8::Global::new(scope, ids)
        };
        runtime
            .call_with_args(&retire, &[timer_ids])
            .await
            .context("retire environment timers")
            .map(drop)
    } else {
        Ok(())
    };
    #[cfg(target_os = "linux")]
    if let Some(registry) = native_descriptors::registry(runtime) {
        if !guest_available {
            registry.cancel_all();
            return timer_result;
        }
        runtime
            .with_event_loop_future(
                Box::pin(async {
                    registry.close_all().await;
                    Ok::<_, std::convert::Infallible>(())
                }),
                Default::default(),
            )
            .await
            .expect("descriptor drain is infallible");
    }
    timer_result
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetiredChildProjections {
    pub(crate) children: Vec<String>,
    pub(crate) registry_identities: Vec<u32>,
}

#[op2]
#[serde]
fn op_host_retired_children_take(state: &mut OpState) -> RetiredChildProjections {
    std::mem::take(&mut state.borrow_mut::<DomainState>().retired_children)
}

#[op2(fast)]
fn op_host_retire_terminal_projections(state: &mut OpState) -> bool {
    std::mem::take(
        &mut state
            .borrow_mut::<DomainState>()
            .retire_terminal_projections,
    )
}

#[op2]
fn op_host_context_factory_set(
    state: &mut OpState,
    #[scoped] factory: v8::Global<v8::Function>,
) -> Result<(), deno_error::JsErrorBox> {
    let slot = &mut state.borrow_mut::<DomainState>().host_context_factory;
    if slot.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "Cordis Host Context factory already installed",
        ));
    }
    *slot = Some(factory);
    Ok(())
}

#[op2]
fn op_host_context_factory(
    state: &mut OpState,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    state
        .borrow::<DomainState>()
        .host_context_factory
        .clone()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("Cordis Host Context factory is absent"))
}

#[op2(fast)]
fn op_foreign_context_validate(state: &mut OpState, #[bigint] instance: u64) -> bool {
    state
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .is_some_and(|context| context.generation.validate().is_ok())
}

#[op2(fast)]
fn op_foreign_context_projection_generation(state: &mut OpState, #[bigint] instance: u64) -> u32 {
    state
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .filter(|record| record.generation.validate().is_ok())
        .map_or(0, |record| record.projection_generation)
}

#[op2]
#[string]
fn op_foreign_context_fiber_name(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<String, deno_error::JsErrorBox> {
    let state = state.borrow::<DomainState>();
    if let Some(record) = state.pending_child_records.get(&instance) {
        return Ok(record.name.clone());
    }
    if let Some(handle) = state
        .child_records
        .get(&instance)
        .and_then(|record| record.handle.as_ref())
    {
        return Ok(handle.name().to_owned());
    }
    let record = state.foreign_contexts.get(&instance).ok_or_else(|| {
        deno_error::JsErrorBox::type_error(format!("foreign Context {instance} is absent"))
    })?;
    Ok(record.context.fiber_projection().map_or_else(
        |_| record.fiber.name().to_owned(),
        |fiber| fiber.name().to_owned(),
    ))
}

#[op2(fast)]
fn op_foreign_context_fiber_state(state: &mut OpState, #[bigint] instance: u64) -> u8 {
    let state = state.borrow::<DomainState>();
    service_provider_state(state, instance).map_or(4, fiber_state_index)
}

fn service_provider_state(state: &DomainState, instance: u64) -> Option<FiberState> {
    if let Some(record) = state.pending_child_records.get(&instance) {
        return Some(record.handle.state());
    }
    if let Some(record) = state.child_records.get(&instance) {
        return Some(record.context.lifecycle_state());
    }
    state
        .foreign_contexts
        .get(&instance)
        .and_then(|record| record.context.fiber_projection().ok())
        .map(|fiber| fiber.state())
}

pub(crate) fn fiber_state_index(state: FiberState) -> u8 {
    match state {
        FiberState::Pending => 0,
        FiberState::Loading => 1,
        FiberState::Active => 2,
        FiberState::Failed => 3,
        FiberState::Disposed => 4,
        FiberState::Unloading => 5,
    }
}

#[op2(fast)]
fn op_foreign_context_fiber_uid(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<u32, deno_error::JsErrorBox> {
    foreign_context_fiber_uid(state, instance)
}

fn foreign_context_fiber_uid(
    state: &mut OpState,
    instance: u64,
) -> Result<u32, deno_error::JsErrorBox> {
    let fiber = {
        let state = state.borrow::<DomainState>();
        if let Some(record) = state.pending_child_records.get(&instance) {
            if cordis_core::__internal::foreign_dispose_claimed(&record.handle) {
                return Ok(0);
            }
            record.handle.id()
        } else if let Some(record) = state.child_records.get(&instance) {
            if record.context.dispose_claimed() {
                return Ok(0);
            }
            record.context.lifecycle_id()
        } else {
            let Some(record) = state.foreign_contexts.get(&instance) else {
                return Ok(0);
            };
            let Ok(fiber) = record.context.fiber_projection() else {
                return Ok(0);
            };
            fiber.fiber_id().clone()
        }
    };
    let existing = state
        .borrow::<DomainState>()
        .fiber_projections
        .get(&fiber)
        .copied();
    match existing {
        Some(uid) => Ok(uid),
        None => state
            .borrow_mut::<DomainState>()
            .fiber_projection_for(&fiber),
    }
}

#[op2(fast)]
fn op_foreign_context_root_projection(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow::<DomainState>();
    state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.root_projection)
        .or_else(|| {
            state
                .pending_child_records
                .get(&instance)
                .map(|record| record.root_projection)
        })
        .ok_or_else(|| deno_error::JsErrorBox::type_error("foreign Context is absent"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoaderEntryProjection {
    id: String,
    name: String,
    child: u64,
}

#[op2(fast)]
fn op_loader_entry_insert(
    state: &mut OpState,
    #[string] id: String,
    #[string] name: String,
    #[bigint] child: u64,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_entry_insert")?;
    let domain = state.borrow_mut::<DomainState>();
    if domain.loader_entries.contains_key(&id)
        || (!domain.child_records.contains_key(&child)
            && !domain.pending_child_records.contains_key(&child))
    {
        return Ok(false);
    }
    domain
        .loader_entries
        .insert(id, LoaderEntryRecord { child, name });
    Ok(true)
}

#[op2]
#[serde]
fn op_loader_entry_resolve(
    state: &mut OpState,
    #[string] id: String,
) -> Result<Option<LoaderEntryProjection>, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_entry_resolve")?;
    Ok(state
        .borrow::<DomainState>()
        .loader_entries
        .get(&id)
        .map(|entry| LoaderEntryProjection {
            id,
            name: entry.name.clone(),
            child: entry.child,
        }))
}

#[op2]
#[serde]
fn op_loader_entry_entries(
    state: &mut OpState,
) -> Result<Vec<LoaderEntryProjection>, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_entry_entries")?;
    Ok(state
        .borrow::<DomainState>()
        .loader_entries
        .iter()
        .map(|(id, entry)| LoaderEntryProjection {
            id: id.clone(),
            name: entry.name.clone(),
            child: entry.child,
        })
        .collect())
}

#[op2(fast)]
fn op_loader_entry_remove(
    state: &mut OpState,
    #[string] id: String,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_entry_remove")?;
    Ok(state
        .borrow_mut::<DomainState>()
        .loader_entries
        .remove(&id)
        .is_some())
}

#[op2]
#[serde]
fn op_context_mixin_register(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] source: String,
    #[serde] entries: Vec<(String, String)>,
) -> Result<ForeignMixinRegisterOutcome, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:provide", &source)?;
    let projection_count = entries.len();
    let state = state.borrow_mut::<DomainState>();
    let context = &state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?
        .context;
    let next_token = state
        .next_mixin
        .checked_add(1)
        .and_then(NonZeroU32::new)
        .ok_or_else(|| deno_error::JsErrorBox::generic("mixin token overflow"))?;
    let registration = match context.register_mixin(source.clone(), entries) {
        Ok(registration) => registration,
        Err(ForeignMixinError::TargetOccupied { target }) => {
            return Ok(ForeignMixinRegisterOutcome {
                token: None,
                conflict: Some(target),
            });
        }
        Err(error) => return Err(deno_error::JsErrorBox::type_error(error.to_string())),
    };
    state.next_mixin = next_token.get();
    state.insert_foreign_mixin(
        next_token.get(),
        ForeignMixinRecord {
            owner: instance,
            source,
            count: projection_count,
            registration,
        },
    );
    Ok(ForeignMixinRegisterOutcome {
        token: Some(next_token),
        conflict: None,
    })
}

#[op2(fast)]
fn op_context_mixin_remove(
    state: &mut OpState,
    #[bigint] instance: u64,
    token: u32,
) -> Result<bool, deno_error::JsErrorBox> {
    let maybe_source = state
        .borrow::<DomainState>()
        .foreign_mixin_registrations
        .get(&token)
        .filter(|record| record.owner == instance)
        .map(|record| record.source.clone());
    match maybe_source {
        Some(ref source) => {
            crate::permissions::check_sandbox_scoped_permission(state, "service:provide", source)?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(state, &["service:provide"])?;
            return Ok(false);
        }
    }
    Ok(state
        .borrow_mut::<DomainState>()
        .remove_foreign_mixin(token)
        .is_some_and(|record| record.registration.dispose()))
}

#[op2]
#[serde]
fn op_context_mixin_resolve(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] target: String,
    for_write: bool,
) -> Result<Option<ForeignMixinProjection>, deno_error::JsErrorBox> {
    let resolved = {
        let Some(context) = state
            .borrow::<DomainState>()
            .foreign_contexts
            .get(&instance)
            .map(|entry| entry.context.clone())
        else {
            if for_write {
                crate::permissions::check_sandbox_any_domain_active(
                    state,
                    &["service:call", "service:provide"],
                )?;
            } else {
                crate::permissions::check_sandbox_domain_active(state, "service:call")?;
            }
            return Ok(None);
        };
        context.resolve_mixin(&target).ok().flatten()
    };
    let Some(mixin) = resolved else {
        if for_write {
            crate::permissions::check_sandbox_any_domain_active(
                state,
                &["service:call", "service:provide"],
            )?;
        } else {
            crate::permissions::check_sandbox_domain_active(state, "service:call")?;
        }
        return Ok(None);
    };
    let source = mixin.source().to_owned();
    let key = mixin.key().to_owned();
    if for_write {
        crate::permissions::check_sandbox_any_scoped_permission(
            state,
            &[("service:call", &source), ("service:provide", &source)],
        )?;
    } else {
        crate::permissions::check_sandbox_scoped_permission(state, "service:call", &source)?;
    }
    Ok(Some(ForeignMixinProjection { source, key }))
}

#[op2]
fn op_function_plugin_effect_set(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[scoped] effect: v8::Global<v8::Function>,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_function_plugin_effect_set")?;
    let effects = &mut state.borrow_mut::<DomainState>().function_plugin_effects;
    if effects.contains_key(&instance) {
        return Ok(false);
    }
    effects.insert(instance, effect);
    Ok(true)
}

#[op2(fast)]
fn op_function_plugin_effect_has(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_function_plugin_effect_has")?;
    Ok(state
        .borrow::<DomainState>()
        .function_plugin_effects
        .contains_key(&instance))
}

#[op2]
fn op_function_plugin_effect_take(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_function_plugin_effect_take")?;
    state
        .borrow_mut::<DomainState>()
        .function_plugin_effects
        .remove(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("function Plugin effect is absent"))
}

#[op2]
fn op_prepared_config_set(
    state: &mut OpState,
    #[bigint] prepared: u64,
    #[scoped] value: v8::Global<v8::Value>,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_prepared_config_set")?;
    let values = &mut state.borrow_mut::<DomainState>().prepared_config_values;
    if values.contains_key(&prepared) {
        return Err(deno_error::JsErrorBox::generic(
            "prepared config value already installed",
        ));
    }
    values.insert(prepared, value);
    Ok(())
}

#[op2]
fn op_prepared_config_get(
    state: &mut OpState,
    #[bigint] prepared: u64,
) -> Result<v8::Global<v8::Value>, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_prepared_config_get")?;
    state
        .borrow::<DomainState>()
        .prepared_config_values
        .get(&prepared)
        .cloned()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("prepared config value is absent"))
}

extension!(
    cordis_js_exact_domain,
    ops = [
        op_host_facade_loaded,
        op_foreign_context_mark_sync_failure,
        op_foreign_context_sync_failure,
        op_effect_register,
        op_effect_open,
        op_context_root_effect_open,
        op_effect_disarm,
        op_effect_callback_set,
        op_effect_child_push,
        op_effect_child_has,
        op_effect_child_take,
        op_effect_finish,
        op_effect_callback_take,
        op_record_effect_outcomes,
        op_context_new,
        op_context_derive,
        op_context_root_dispose,
        op_context_handle_root_projection,
        op_registry_identity_new,
        op_registry_identity_live,
        op_registry_identity_exists,
        op_registry_identity_resolve,
        op_registry_identity_replace,
        op_registry_identity_release_if_empty,
        op_registry_size,
        op_registry_fibers,
        op_context_child_start_explicit,
        op_context_child_start_foreign,
        op_context_child_wait_activation,
        op_context_child_ready,
        op_context_child_finish,
        op_context_child_fail_begin,
        op_context_child_fail_finish,
        op_context_child_effect_close_begin,
        op_context_child_effect_count,
        op_context_child_effect_step,
        op_context_child_effect_resolve,
        op_context_child_operation_check,
        op_context_child_operation_start,
        op_context_child_dispose_begin,
        op_context_child_dispose_claimed,
        op_context_child_dispose_step,
        op_child_projection_resources,
        op_node_package_resolve,
        op_loader_managed_enabled,
        op_loader_managed_begin_update,
        op_loader_managed_finish_update,
        op_loader_managed_abort_update,
        op_record_trace,
        op_record_correlated_trace,
        op_host_pending_child_retirement_set,
        op_timer_ownership_install,
        op_loader_hooks_install,
        op_timer_owner_count,
        op_host_retired_children_take,
        op_host_retire_terminal_projections,
        op_host_context_factory_set,
        op_host_context_factory,
        op_foreign_context_validate,
        op_foreign_context_projection_generation,
        op_foreign_context_fiber_name,
        op_foreign_context_fiber_state,
        op_foreign_context_fiber_uid,
        op_foreign_context_root_projection,
        op_context_portable_resolve,
        op_context_portable_invoke,
        op_context_portable_invoke_call,
        op_context_portable_capability_issue,
        op_context_portable_capability_move,
        op_context_portable_capability_borrow,
        op_context_portable_capability_invoke,
        op_context_portable_capability_callback_checkpoint,
        op_context_portable_capability_release,
        op_context_portable_capability_open_stream,
        op_context_portable_capability_drop_ref,
        op_context_portable_capability_snapshot,
        op_context_portable_capability_wait_checkpoint,
        op_context_portable_capability_send,
        op_context_portable_capability_grant,
        op_context_portable_capability_recv,
        op_context_portable_capability_close_stream,
        op_context_portable_capability_close_receiver,
        op_context_portable_event_query,
        op_context_portable_event_waterfall_start,
        op_context_portable_event_waterfall_resume,
        op_context_portable_event_consume_failure_receipt,
        op_context_portable_event_on_query,
        op_context_portable_event_on_observer,
        op_context_portable_event_on_mapper,
        op_context_portable_event_on_around,
        op_context_portable_event_registration_remove,
        op_context_portable_event_dispatcher_set,
        op_context_portable_event_take,
        op_context_portable_event_callback,
        op_context_portable_event_checkpoint,
        op_context_portable_event_finish,
        op_context_portable_event_next,
        op_context_portable_provide,
        op_context_portable_provider_dispatcher_set,
        op_context_portable_provider_take,
        op_context_portable_provider_callback,
        op_context_portable_provider_finish,
        op_context_service_has,
        op_context_service_get,
        op_context_service_provide,
        op_context_service_set,
        op_foreign_root_service_get,
        op_context_root_service_has,
        op_context_root_service_get,
        op_context_root_service_provide,
        op_context_root_service_remove,
        op_context_root_service_set,
        op_loader_entry_insert,
        op_loader_entry_resolve,
        op_loader_entry_entries,
        op_loader_entry_remove,
        op_context_mixin_register,
        op_context_mixin_remove,
        op_context_mixin_resolve,
        op_event_on,
        op_foreign_event_on,
        op_foreign_event_candidate,
        op_foreign_event_emit,
        op_foreign_root_event_anchor,
        op_event_off,
        op_event_callback,
        op_event_start,
        op_event_resume,
        op_event_next,
        crate::permissions::op_cordis_fs_read_text,
        crate::permissions::op_cordis_fs_write_text,
        crate::permissions::op_cordis_env_get,
        crate::permissions::op_cordis_net_check_connect
    ],
    state = |state| state.put(DomainState::default()),
);

extension!(
    cordis_js_exact_fixture_ops,
    ops = [
        op_function_plugin_effect_set,
        op_function_plugin_effect_has,
        op_function_plugin_effect_take,
        op_prepared_config_set,
        op_prepared_config_get,
        op_host_exception_observe,
    ],
);

#[cfg(feature = "test-support")]
#[op2(fast)]
fn op_test_child_realm_count(state: &mut OpState) -> Result<u32, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_test_child_realm_count")?;
    u32::try_from(state.borrow::<DomainState>().child_realms.len())
        .map_err(|_| deno_error::JsErrorBox::generic("child realm count overflow"))
}

#[cfg(feature = "test-support")]
#[op2(fast)]
fn op_test_abandon_event_session(
    state: &mut OpState,
    session: u32,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_test_abandon_event_session")?;
    Ok(state
        .borrow_mut::<DomainState>()
        .remove_dispatch_session(session)
        .is_some())
}

#[cfg(feature = "test-support")]
#[op2(fast)]
fn op_test_take_double_waterfall_resume(state: &mut OpState) -> bool {
    std::mem::take(
        &mut state
            .borrow_mut::<DomainState>()
            .test_double_waterfall_resume,
    )
}

#[cfg(feature = "test-support")]
extension!(
    cordis_js_exact_test_support,
    ops = [
        op_context_portable_waterfall_checkpoint,
        op_context_portable_pending_provider_checkpoint,
        op_context_portable_capability_pair_refusals,
        op_t109_guest_checkpoint,
        op_test_child_realm_count,
        op_test_abandon_event_session,
        op_test_take_double_waterfall_resume,
    ],
);

#[cfg(unix)]
#[cfg(feature = "node-compat")]
#[path = "node_stat.rs"]
mod node_stat;

#[cfg(all(unix, feature = "node-compat"))]
extension!(
    cordis_node_stat,
    ops = [node_stat::op_cordis_node_stat_sync],
    lazy_loaded_esm = ["src/node_stat_adapter.js"]
);

extension!(cordis_core_bridge, js = ["src/bridge_core.js"]);
extension!(
    cordis_node_core_bridge,
    lazy_loaded_esm = [
        "src/bridge_t059.js",
        "src/node_fd_adapter.js",
        "src/node_tty_adapter.js",
        "src/node_write_adapter.js",
        "src/node_timer_ownership.js"
    ]
);

fn base_unconfined_extensions() -> Vec<deno_core::Extension> {
    #[cfg(feature = "test-support")]
    {
        vec![
            cordis_js_exact_domain::init(),
            cordis_js_exact_fixture_ops::init(),
            cordis_js_exact_test_support::init(),
        ]
    }
    #[cfg(not(feature = "test-support"))]
    {
        vec![
            cordis_js_exact_domain::init(),
            cordis_js_exact_fixture_ops::init(),
        ]
    }
}

fn domain_extensions() -> Vec<deno_core::Extension> {
    let mut extensions = base_unconfined_extensions();
    extensions.push(cordis_core_bridge::init());
    extensions
}

fn confined_domain_extensions() -> Vec<deno_core::Extension> {
    vec![cordis_js_exact_domain::init()]
}

pub(crate) async fn load_host_wrapper_es_module(
    isolate: &mut JsRuntime,
    specifier: &ModuleSpecifier,
    source: String,
) -> std::result::Result<deno_core::ModuleId, deno_core::error::CoreError> {
    let _lease = isolate
        .op_state()
        .borrow()
        .try_borrow::<compatibility_module_loader::AuthorizedHostWrappers>()
        .map(|registry| registry.register(specifier.as_str().to_owned()));
    isolate
        .load_side_es_module_from_code(specifier, source)
        .await
}

pub(crate) fn host_facade_evaluations(runtime: &mut JsRuntime) -> usize {
    runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .host_facade_evaluations
}

pub(crate) fn install_foreign_context(
    runtime: &mut JsRuntime,
    instance: u64,
    context: ForeignContext,
    fiber: ForeignFiberProjection,
) -> Result<()> {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    let root_projection = domain
        .root_projection_for(fiber.root_fiber_id())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let previous = domain
        .insert_foreign_context(instance, context, fiber, root_projection)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    anyhow::ensure!(previous.is_none(), "foreign Context instance collision");
    Ok(())
}

pub(crate) fn call_v8_bigint_hook(
    runtime: &mut JsRuntime,
    hook: &v8::Global<v8::Function>,
    arg: u64,
    context_label: &str,
) -> Result<()> {
    deno_core::scope!(scope, runtime);
    deno_core::v8::tc_scope!(let tc_scope, scope);
    let function = v8::Local::new(tc_scope, hook);
    let undefined: v8::Local<v8::Value> = v8::undefined(tc_scope).into();
    let bigint: v8::Local<v8::Value> = v8::BigInt::new_from_u64(tc_scope, arg).into();
    if function.call(tc_scope, undefined, &[bigint]).is_none() {
        let message = tc_scope
            .exception()
            .map(|exc| deno_core::error::JsError::from_v8_exception(tc_scope, exc).to_string())
            .unwrap_or_else(|| format!("{context_label} threw an unknown exception"));
        anyhow::bail!("{context_label}: {message}");
    }
    Ok(())
}

pub(crate) fn invoke_loader_occurrence_abort(runtime: &mut JsRuntime, instance: u64) -> Result<()> {
    let abort_fn = runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .loader_occurrence_abort
        .clone();
    match abort_fn {
        Some(abort_fn) => {
            call_v8_bigint_hook(runtime, &abort_fn, instance, "abort loader occurrence")
        }
        None => Ok(()),
    }
}

pub(crate) fn invoke_loader_profile_retire(runtime: &mut JsRuntime, profile_id: u64) -> Result<()> {
    let retire_fn = runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .loader_profile_retire
        .clone();
    match retire_fn {
        Some(retire_fn) => {
            call_v8_bigint_hook(runtime, &retire_fn, profile_id, "retire loader profile")
        }
        None => Ok(()),
    }
}

pub(crate) fn remove_foreign_context(runtime: &mut JsRuntime, instance: u64) -> Result<()> {
    let retire_fn = runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .instance_timer_retirement
        .clone();
    let timer_result = match retire_fn {
        Some(retire_fn) => {
            call_v8_bigint_hook(runtime, &retire_fn, instance, "retire instance timers")
        }
        None => Ok(()),
    };
    remove_foreign_context_resources(runtime, instance);
    timer_result
}

pub(crate) fn remove_foreign_context_resources(runtime: &mut JsRuntime, instance: u64) {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    domain.retire_foreign_instance_resources(instance);
}

pub(crate) struct FunctionPluginResources {
    pub(crate) effects: usize,
    pub(crate) contexts: usize,
    pub(crate) service_values: usize,
    pub(crate) mixins: usize,
    pub(crate) portable_providers: usize,
    pub(crate) portable_events: usize,
}

pub(crate) fn function_plugin_resources(runtime: &mut JsRuntime) -> FunctionPluginResources {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    domain.drain_retired_capability_providers();
    FunctionPluginResources {
        effects: domain.function_plugin_effects.len(),
        contexts: domain.foreign_contexts.len(),
        service_values: domain.service_values.len(),
        mixins: domain.live_foreign_mixin_entries,
        portable_providers: domain.portable_providers.len(),
        portable_events: domain.portable_event_callbacks.len(),
    }
}

pub(crate) fn portable_capability_actor_resources(
    runtime: &mut JsRuntime,
) -> PortableCapabilityObservation {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    domain.drain_retired_capability_providers();
    domain.portable_capability_observation()
}

pub(crate) fn install_effect_generation(
    runtime: &mut JsRuntime,
    instance: u64,
    generation: ForeignGenerationHandle,
    group: EffectGroup,
    commands: actor::ActorCommandSender,
    next_barrier: Arc<parking_lot::Mutex<Option<actor::V8ActorBarrier>>>,
) {
    let state = runtime.op_state();
    state
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .effect_generations
        .insert(
            instance,
            ForeignEffectGeneration {
                generation,
                group,
                target: EffectDispatchTarget::Actor {
                    commands,
                    next_barrier,
                },
                dispatch_batch: Arc::new(EffectDispatchBatch::default()),
                sync_activation_failure: false,
            },
        );
}

pub(crate) fn remove_effect_generation(runtime: &mut JsRuntime, instance: u64) {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .remove_effect_generation(instance);
}

pub(crate) fn effect_resources(runtime: &mut JsRuntime) -> (usize, usize) {
    let state = runtime.op_state();
    let state = state.borrow();
    let domain = state.borrow::<DomainState>();
    (
        domain.effect_callbacks.len(),
        domain.effect_generations.len(),
    )
}

pub(crate) fn effect_child_resources(runtime: &mut JsRuntime) -> usize {
    let state = runtime.op_state();
    let state = state.borrow();
    state.borrow::<DomainState>().live_effect_children_only
}

pub(crate) fn child_fiber_resources(
    runtime: &mut JsRuntime,
) -> (usize, u64, u64, usize, usize, usize, usize) {
    let state = runtime.op_state();
    let state = state.borrow();
    let domain = state.borrow::<DomainState>();
    (
        domain
            .child_records
            .values()
            .filter(|record| child_is_live(record))
            .count(),
        domain.created_child_fibers,
        domain.closed_child_instances.load(Ordering::SeqCst),
        domain.child_records.len(),
        domain.registry_identities.len(),
        domain.js_registry_runtime_projections,
        domain.js_child_fiber_projections,
    )
}

pub(crate) fn remove_prepared_config(runtime: &mut JsRuntime, prepared: u64) {
    let _ = runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .prepared_config_values
        .remove(&prepared);
}

pub(crate) fn take_recorded_trace(runtime: &mut JsRuntime) -> Option<Value> {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .trace
        .take()
}

pub(crate) fn install_host_diagnostic_correlation(
    runtime: &mut JsRuntime,
    correlation: actor::HostDiagnosticCorrelation,
) {
    let previous = runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .host_diagnostics
        .correlation
        .replace(correlation);
    assert!(previous.is_none(), "host diagnostic correlation collision");
}

pub(crate) fn remove_host_diagnostic_correlation(runtime: &mut JsRuntime) {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .host_diagnostics
        .correlation = None;
}

pub(crate) fn take_host_diagnostics(runtime: &mut JsRuntime) -> Vec<actor::V8HostDiagnostic> {
    std::mem::take(
        &mut runtime
            .op_state()
            .borrow_mut()
            .borrow_mut::<DomainState>()
            .host_diagnostics
            .pending,
    )
}

pub(crate) fn take_effect_outcomes(runtime: &mut JsRuntime) -> Option<Vec<GuestEffectOutcome>> {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .effect_outcomes
        .take()
}

async fn run_on_local_v8_thread<T, F, Fut>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T>>,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = std::thread::Builder::new()
        .name("cordis-v8-probe".into())
        .spawn(move || {
            use tokio::runtime as v8_rt;
            let result = v8_rt::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|rt| {
                    let rt = crate::v8_host::actor::ActorRuntime::new(rt);
                    let out = rt.block_on(f());
                    drop(rt);
                    out
                });
            let _ = tx.send(result);
        })
        .context("spawn dedicated single-thread V8 probe runtime")?;
    let out = rx
        .await
        .map_err(|_| anyhow::anyhow!("V8 probe thread panicked before returning"))?;
    let _ = tokio::task::spawn_blocking(move || handle.join()).await;
    out
}

/// Run byte-identical R5 `context` and `modules` fixtures in one V8 domain.
pub async fn run_fixture_probe() -> Result<ProbeReport> {
    run_on_local_v8_thread(|| async move {
        let isolate_started = Instant::now();
        let mut runtime = compatibility_runtime();
        let actor_isolate_start_us = elapsed_us(isolate_started);
        let evaluation = evaluate_selected_fixture(&mut runtime, 0).await?;
        anyhow::ensure!(
            evaluation.terminal_ledger.is_zero(),
            "selected fixtures left Compatibility Domain resources live: {}",
            serde_json::to_string(&evaluation.terminal_ledger)?
        );
        let measurements = Measurements {
            actor_isolate_start_us,
            compatibility_domain_creation_us: actor_isolate_start_us,
            explicit_runtime_create_us: evaluation.runtime_create_us,
            first_apply_us: None,
            module_evaluation_us: evaluation.module_evaluation_us,
            steady_rss_kib: current_rss_kib(),
            sync_bridge_us: evaluation.bridge_ns.iter().map(|ns| ns / 1_000).collect(),
            async_bridge_us: None,
            interrupt_latency_us: None,
            cleanup_us: evaluation.cleanup_us,
        };
        Ok(ProbeReport {
            trace: evaluation.trace,
            counters: evaluation.counters,
            measurements,
            sync_bridge_ns: evaluation.bridge_ns,
        })
    })
    .await
}

pub(crate) fn compatibility_runtime() -> JsRuntime {
    let loader = Rc::new(CompatibilityModuleLoader::default());
    let runtime = JsRuntime::new(RuntimeOptions {
        module_loader: Some(loader.clone()),
        extensions: domain_extensions(),
        ..Default::default()
    });
    {
        let op_state_rc = runtime.op_state();
        let mut op_state = op_state_rc.borrow_mut();
        op_state.put(loader.graphs.clone());
        op_state.put(loader.host_wrappers.clone());
    }
    runtime
}

/// Creates a V8 compatibility runtime whose module loader enforces
/// [`cordis_permissions::PermissionChecker::check_module_import`] against
/// `package_root`.
pub(crate) fn compatibility_runtime_confined(
    checker: Arc<cordis_permissions::PermissionChecker>,
    package_root: std::path::PathBuf,
) -> JsRuntime {
    let graphs = PackageGraphRegistry::confined(Arc::clone(&checker), package_root.clone());
    let loader = Rc::new(CompatibilityModuleLoader {
        graphs,
        permission_guard: Some((checker, package_root)),
        ..Default::default()
    });
    let runtime = JsRuntime::new(RuntimeOptions {
        module_loader: Some(loader.clone()),
        extensions: confined_domain_extensions(),
        ..Default::default()
    });
    {
        let op_state_rc = runtime.op_state();
        let mut op_state = op_state_rc.borrow_mut();
        op_state.put(loader.graphs.clone());
        op_state.put(loader.host_wrappers.clone());
        op_state
            .borrow_mut::<DomainState>()
            .host_diagnostics
            .confined = true;
    }
    runtime
}

#[cfg(all(test, feature = "node-compat"))]
pub(crate) fn compatibility_node_worker(
    host_modules: BTreeMap<String, ModuleSpecifier>,
) -> Result<(deno_runtime::worker::MainWorker, node_host::PackageResolver)> {
    compatibility_node_worker_with_observer(host_modules, None)
}

#[cfg(feature = "node-compat")]
pub(crate) fn compatibility_node_worker_with_observer(
    host_modules: BTreeMap<String, ModuleSpecifier>,
    module_load_observer: Option<Arc<dyn V8ModuleLoadObserver>>,
) -> Result<(deno_runtime::worker::MainWorker, node_host::PackageResolver)> {
    use deno_runtime::worker::{MainWorker, WorkerOptions, WorkerServiceOptions};
    let main_module = ModuleSpecifier::parse("cordis:compatibility-domain")
        .expect("compatibility domain main module is a URL");
    let mut options = WorkerOptions::default();
    let mut utf8_args = Vec::new();
    for raw_arg in std::env::args_os() {
        let arg = raw_arg
            .into_string()
            .map_err(|_| anyhow::anyhow!("process argv contains invalid UTF-8"))?;
        utf8_args.push(arg);
    }
    let mut args = utf8_args.into_iter();
    options.bootstrap.argv0 = args.next();
    options.bootstrap.args = args.collect();
    options.bootstrap.has_node_modules_dir = true;
    options.extensions.extend(base_unconfined_extensions());
    options.extensions.push(cordis_node_core_bridge::init());
    #[cfg(unix)]
    options.extensions.push(cordis_node_stat::init());
    #[cfg(target_os = "linux")]
    options
        .extensions
        .push(native_descriptors::cordis_native_descriptors::init());
    let fs: deno_fs::FileSystemRc = Arc::new(deno_fs::RealFs);
    let (node_services, cjs_support, package_resolver) = node_host::services();
    let loader = Rc::new(CompatibilityModuleLoader {
        node_t059: true,
        node_resolver: Some(node_services.node_resolver.clone()),
        cjs_support: Some(cjs_support),
        module_load_observer,
        host_modules,
        ..Default::default()
    });
    let services = WorkerServiceOptions::<
        deno_resolver::npm::DenoInNpmPackageChecker,
        deno_resolver::npm::ByonmNpmResolver<sys_traits::impls::RealSys>,
        sys_traits::impls::RealSys,
    > {
        blob_store: deno_web::BlobStore::default_arc(),
        broadcast_channel: Default::default(),
        deno_rt_native_addon_loader: None,
        feature_checker: Arc::new(deno_runtime::FeatureChecker::default()),
        fs,
        module_loader: loader.clone(),
        node_services: Some(node_services),
        npm_process_state_provider: None,
        permissions: deno_permissions::PermissionsContainer::allow_all(Arc::new(
            deno_permissions::RuntimePermissionDescriptorParser::new(sys_traits::impls::RealSys),
        )),
        root_cert_store_provider: None,
        fetch_dns_resolver: Default::default(),
        shared_array_buffer_store: None,
        compiled_wasm_module_store: None,
        v8_code_cache: None,
        bundle_provider: None,
    };
    let worker = MainWorker::bootstrap_from_options(&main_module, services, options);
    {
        let op_state_rc = worker.js_runtime.op_state();
        let mut op_state = op_state_rc.borrow_mut();
        op_state.put(loader.graphs.clone());
        op_state.put(loader.host_wrappers.clone());
    }
    Ok((worker, package_resolver))
}

#[cfg(feature = "node-compat")]
pub(crate) async fn install_node_environment(runtime: &mut JsRuntime) -> Result<()> {
    let specifier = ModuleSpecifier::parse("node:cordis-host-bootstrap")?;
    let mut imports = String::new();
    #[cfg(unix)]
    imports.push_str("import 'ext:cordis_node_stat/src/node_stat_adapter.js';");
    imports.push_str(
        "import 'ext:cordis_node_core_bridge/src/bridge_t059.js'; import 'ext:cordis_node_core_bridge/src/node_timer_ownership.js';",
    );
    #[cfg(target_os = "linux")]
    imports.push_str("import 'ext:cordis_node_core_bridge/src/node_fd_adapter.js';");
    let module = runtime
        .load_side_es_module_from_code(&specifier, imports)
        .await?;
    let evaluated = runtime.mod_evaluate(module);
    runtime.run_event_loop(Default::default()).await?;
    evaluated.await?;
    Ok(())
}

fn enable_probe_timings(runtime: &mut JsRuntime) {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    if domain.probe_timings.is_none() {
        domain.probe_timings = Some(ProbeTimingCollector::default());
    }
}

pub(crate) async fn evaluate_selected_fixture(
    runtime: &mut JsRuntime,
    nonce: u64,
) -> Result<FixtureEvaluation> {
    enable_probe_timings(runtime);
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let context_specifier = ModuleSpecifier::from_file_path(fixture_root.join("context.mjs"))
        .map_err(|_| anyhow::anyhow!("context fixture path is not a file URL"))?;
    let modules_specifier = ModuleSpecifier::from_file_path(fixture_root.join("modules.mjs"))
        .map_err(|_| anyhow::anyhow!("modules fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-exact-probe-{nonce}.mjs"))?;
    let source = format!(
        "import {{ ops }} from 'cordis:internal-bridge';\nimport {{ run as context }} from {};\nimport {{ run as modules }} from {};\nops.op_record_trace({{ context: await context(), modules: await modules() }});\n",
        serde_json::to_string(context_specifier.as_str())?,
        serde_json::to_string(modules_specifier.as_str())?,
    );

    let evaluation_started = Instant::now();
    let module = load_host_wrapper_es_module(runtime, &main_specifier, source)
        .await
        .context("load compatibility probe module")?;
    let evaluated = runtime.mod_evaluate(module);
    runtime
        .run_event_loop(Default::default())
        .await
        .context("run compatibility-domain event loop")?;
    evaluated
        .await
        .context("evaluate compatibility probe module")?;
    let module_evaluation_us = elapsed_us(evaluation_started);

    take_fixture_evaluation(runtime, module_evaluation_us)
}

/// Observe ownership before terminal disposal. This proves that an
/// executor-local root projection cannot be invisible while its core Context
/// handle remains live.
#[doc(hidden)]
pub async fn probe_live_root_resource_ledger() -> Result<Value> {
    run_on_local_v8_thread(|| async move {
        let mut runtime = compatibility_runtime();
        let specifier = ModuleSpecifier::parse("file:///cordis-js-live-root-ledger.mjs")?;
        let module = runtime
            .load_side_es_module_from_code(
                &specifier,
                "import { Context } from 'cordis'; globalThis.__liveRoot = new Context();",
            )
            .await?;
        let evaluated = runtime.mod_evaluate(module);
        runtime.run_event_loop(Default::default()).await?;
        evaluated.await?;
        let state = runtime.op_state();
        let state = state.borrow();
        Ok(serde_json::to_value(
            DomainState::terminal_ledger_from_op_state(&state),
        )?)
    })
    .await
}

/// Execute one byte-pinned R5 public-surface scenario in a fresh Compatibility Domain.
///
/// Setting `inject_loader_leak` inserts one artificial loader entry before
/// taking the terminal ledger so negative tests can assert leak detection.
pub async fn run_r5_public_scenario(name: &str, inject_loader_leak: bool) -> Result<Value> {
    let owned_name = name.to_owned();
    run_on_local_v8_thread(move || async move {
    let name = owned_name.as_str();
    const SCENARIOS: &[&str] = &[
        "surface",
        "context",
        "components",
        "services",
        "events",
        "effects",
        "config-errors",
        "loader",
        "modules",
        "utilities",
        "logger",
        "loader-public-behavior",
    ];
    if !SCENARIOS.contains(&name) {
        anyhow::bail!("unknown R5 public scenario: {name}");
    }
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios")
        .join(format!("{name}.mjs"));
    let fixture_specifier = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("R5 fixture path is not a file URL"))?;
    let main_specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-js-r5-public-{}.mjs",
        name.replace('-', "_")
    ))?;
    let source = format!(
        "import {{ ops }} from 'cordis:internal-bridge';\nimport {{ run }} from {};\nops.op_record_trace(await run());\n",
        serde_json::to_string(fixture_specifier.as_str())?,
    );
    let mut runtime = compatibility_runtime();
    let module = load_host_wrapper_es_module(&mut runtime, &main_specifier, source)
        .await
        .with_context(|| format!("load unchanged R5 {name} scenario"))?;
    let evaluated = runtime.mod_evaluate(module);
    runtime
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run unchanged R5 {name} scenario"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate unchanged R5 {name} scenario"))?;
    if inject_loader_leak {
        runtime
            .op_state()
            .borrow_mut()
            .borrow_mut::<DomainState>()
            .loader_entries
            .insert(
                "injected-ledger-leak".into(),
                LoaderEntryRecord {
                    child: u64::MAX,
                    name: "injected".into(),
                },
            );
    }
    let evaluation = take_fixture_evaluation(&mut runtime, 0)?;
    anyhow::ensure!(
        evaluation.terminal_ledger.is_zero(),
        "R5 {name} scenario left Compatibility Domain resources live: {}",
        serde_json::to_string(&evaluation.terminal_ledger)?
    );
    Ok(evaluation.trace)
    })
    .await
}

pub(crate) async fn evaluate_module_identity_fixture(
    runtime: &mut JsRuntime,
    nonce: u64,
    fail: bool,
) -> Result<FixtureEvaluation> {
    enable_probe_timings(runtime);
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let identity_specifier =
        ModuleSpecifier::from_file_path(fixture_root.join("module-identity.mjs"))
            .map_err(|_| anyhow::anyhow!("module identity fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-module-identity-{nonce}.mjs"))?;
    let source = format!(
        "import {{ ops }} from 'cordis:internal-bridge';\nimport {{ run, runFailure }} from {};\nops.op_record_trace(await {}());\n",
        serde_json::to_string(identity_specifier.as_str())?,
        if fail { "runFailure" } else { "run" },
    );

    let evaluation_started = Instant::now();
    let module = load_host_wrapper_es_module(runtime, &main_specifier, source)
        .await
        .context("load module identity probe entry")?;
    let evaluated = runtime.mod_evaluate(module);
    runtime
        .run_event_loop(Default::default())
        .await
        .context("run module identity event loop")?;
    evaluated.await.context("evaluate module identity entry")?;
    let module_evaluation_us = elapsed_us(evaluation_started);

    take_fixture_evaluation(runtime, module_evaluation_us)
}

pub(crate) async fn evaluate_tla_dynamic_fixture(
    runtime: &mut JsRuntime,
    nonce: u64,
    deny: bool,
) -> Result<FixtureEvaluation> {
    enable_probe_timings(runtime);
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let fixture_specifier = ModuleSpecifier::from_file_path(fixture_root.join("tla-dynamic.mjs"))
        .map_err(|_| anyhow::anyhow!("TLA fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-tla-dynamic-{nonce}.mjs"))?;
    let function = if deny { "runDenied" } else { "runAllowed" };
    let source = format!(
        "import {{ ops }} from 'cordis:internal-bridge';\nimport {{ {function} }} from {};\nops.op_record_trace(await {function}());\n",
        serde_json::to_string(fixture_specifier.as_str())?,
    );

    let evaluation_started = Instant::now();
    let module = load_host_wrapper_es_module(runtime, &main_specifier, source)
        .await
        .context("load TLA/dynamic-import probe entry")?;
    let evaluated = runtime.mod_evaluate(module);
    runtime
        .run_event_loop(Default::default())
        .await
        .context("run TLA/dynamic-import event loop")?;
    evaluated
        .await
        .context("evaluate TLA/dynamic-import entry")?;
    let module_evaluation_us = elapsed_us(evaluation_started);

    take_fixture_evaluation(runtime, module_evaluation_us)
}

pub(crate) async fn evaluate_private_cordis_import_fixture(
    runtime: &mut JsRuntime,
    nonce: u64,
) -> Result<()> {
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let fixture_specifier =
        ModuleSpecifier::from_file_path(fixture_root.join("private-cordis-import.mjs"))
            .map_err(|_| anyhow::anyhow!("private Cordis import fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-private-import-{nonce}.mjs"))?;
    let source = format!(
        "import {};\n",
        serde_json::to_string(fixture_specifier.as_str())?
    );

    runtime
        .load_side_es_module_from_code(&main_specifier, source)
        .await
        .context("resolve private Cordis source import")?;
    anyhow::bail!("private Cordis source import unexpectedly resolved")
}

fn take_fixture_evaluation(
    runtime: &mut JsRuntime,
    module_evaluation_us: u64,
) -> Result<FixtureEvaluation> {
    let state_rc = runtime.op_state();
    let trace = {
        let mut state = state_rc.borrow_mut();
        let domain = state.borrow_mut::<DomainState>();
        domain.drain_retired_capability_providers();
        domain
            .trace
            .take()
            .context("fixture did not publish a trace")?
    };
    let terminal_ledger = {
        let state_ref = state_rc.borrow();
        DomainState::terminal_ledger_from_op_state(&state_ref)
    };
    let mut state = state_rc.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    domain.release_unowned_runtimes();
    let counters = domain.counters();
    let timings = domain.probe_timings.take().unwrap_or_default();
    let live_event_callbacks = domain.event_callbacks.len() + domain.portable_event_callbacks.len();
    let evaluation = FixtureEvaluation {
        trace,
        counters,
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks,
        live_event_registrations: live_event_callbacks,
        terminal_ledger,
        module_evaluation_us,
        runtime_create_us: timings.runtime_create_us,
        bridge_ns: timings.bridge_ns,
        cleanup_us: timings.cleanup_us,
    };
    Ok(evaluation)
}

pub(crate) fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(target_os = "linux")]
fn linux_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn current_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux_rss_kib()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod portable_error_projection_tests {
    use super::{PortableErrorProjection, PortableServiceError};

    #[test]
    fn unbound_execution_domain_remains_a_structured_configuration_error() {
        let projection =
            PortableErrorProjection::from(PortableServiceError::ExecutionDomainUnbound);
        assert_eq!(projection.kind, "executionDomainUnbound");
        assert_eq!(
            projection.message,
            "the portable execution domain is not bound"
        );
    }
}

#[op2]
fn op_record_correlated_trace(
    state: &mut OpState,
    #[bigint] correlation: u64,
    #[serde] trace: serde_json::Value,
) -> Result<(), deno_error::JsErrorBox> {
    let traces = &mut state.borrow_mut::<DomainState>().correlated_traces;
    if traces.contains_key(&correlation) {
        return Err(deno_error::JsErrorBox::generic(
            "trace correlation is already settled",
        ));
    }
    traces.insert(correlation, trace);
    Ok(())
}

pub(crate) fn take_correlated_trace(runtime: &mut JsRuntime, correlation: u64) -> Option<Value> {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .correlated_traces
        .remove(&correlation)
}

pub(crate) fn install_managed_loader_bridge(
    isolate: &mut JsRuntime,
    bridge: Option<actor::V8ManagedLoaderBridge>,
) {
    isolate
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .managed_loader = bridge;
}

#[cfg(feature = "node-compat")]
pub(crate) fn install_node_package_resolver(
    isolate: &mut JsRuntime,
    resolver: Option<node_host::PackageResolver>,
) {
    isolate
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .node_package_resolver = resolver;
}

#[op2]
#[string]
fn op_node_package_resolve(
    state: &mut OpState,
    #[string] specifier: String,
    #[string] referrer: String,
) -> Result<String, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_node_package_resolve")?;
    #[cfg(feature = "node-compat")]
    {
        let resolver = state
            .borrow::<DomainState>()
            .node_package_resolver
            .as_ref()
            .ok_or_else(|| deno_error::JsErrorBox::generic("Node package resolver is absent"))?;
        let referrer = deno_core::ModuleSpecifier::parse(&referrer)
            .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
        resolver
            .resolve_specifier(&specifier, &referrer)
            .map(|url| url.to_string())
            .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
    }
    #[cfg(not(feature = "node-compat"))]
    {
        let _ = (specifier, referrer);
        Err(deno_error::JsErrorBox::generic(
            "Node package resolver is absent",
        ))
    }
}

#[op2(fast)]
fn op_loader_managed_enabled(state: &mut OpState) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_managed_enabled")?;
    Ok(state.borrow::<DomainState>().managed_loader.is_some())
}

#[op2]
#[string]
async fn op_loader_managed_begin_update(
    state: Rc<RefCell<OpState>>,
    #[string] id: String,
    #[serde] config: serde_json::Value,
) -> Result<String, deno_error::JsErrorBox> {
    let bridge = {
        let state = state.borrow();
        crate::permissions::deny_in_sandbox(&state, "op_loader_managed_begin_update")?;
        state
            .borrow::<DomainState>()
            .managed_loader
            .clone()
            .ok_or_else(|| deno_error::JsErrorBox::generic("managed Loader authority is absent"))?
    };
    bridge
        .begin_update(&id, config)
        .await
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2(fast)]
fn op_loader_managed_finish_update(
    state: &mut OpState,
    #[string] token: String,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_managed_finish_update")?;
    state
        .borrow::<DomainState>()
        .managed_loader
        .as_ref()
        .ok_or_else(|| deno_error::JsErrorBox::generic("managed Loader authority is absent"))?
        .finish_update(&token)
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2(fast)]
fn op_loader_managed_abort_update(
    state: &mut OpState,
    #[string] token: String,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_loader_managed_abort_update")?;
    state
        .borrow::<DomainState>()
        .managed_loader
        .as_ref()
        .ok_or_else(|| deno_error::JsErrorBox::generic("managed Loader authority is absent"))?
        .abort_update(&token)
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

pub(crate) fn matches_service_route(
    runtime: &mut JsRuntime,
    instance: u64,
    fiber: &cordis_core::FiberId,
) -> bool {
    let state = runtime.op_state();
    let state = state.borrow();
    state
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .is_some_and(|record| {
            record.fiber.fiber_id() == fiber && record.generation.validate().is_ok()
        })
}

#[cfg(all(test, not(feature = "test-support")))]
mod default_surface_tests {
    use super::*;
    #[cfg(not(miri))]
    use crate::test_harness as harness;

    crate::test_harness::cordis_test! {
        async fn default_cordis_module_omits_the_dispatch_abandonment_control() {
            let mut runtime = compatibility_runtime();
            let specifier = ModuleSpecifier::parse("cordis:default-surface-test").unwrap();
            let module = load_host_wrapper_es_module(
                &mut runtime,
                &specifier,
                r#"import * as cordis from 'cordis'
    import * as host from 'cordis:host'
    import { ops } from 'cordis:internal-bridge'
    if ('abandonOnceOutcomeForTest' in cordis || 'abandonOnceOutcomeForTest' in host ||
        'op_test_abandon_event_session' in ops) {
      throw new Error('dispatch abandonment control leaked into the default profile')
    }"#
                .to_owned(),
            )
            .await
            .unwrap();
            let evaluated = runtime.mod_evaluate(module);
            runtime.run_event_loop(Default::default()).await.unwrap();
            evaluated.await.unwrap();
        }
    }
}

#[cfg(test)]
mod reverse_index_and_diagnostic_tests {
    use super::*;

    #[test]
    fn domain_state_reverse_indices_queues_and_source_map_diagnostics_preserve_invariants() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
        let mut runtime = compatibility_runtime();
        let fn_val = runtime
            .execute_script("<reverse-idx-fn>", "(() => 1)")
            .expect("compile test function");
        let global_fn = {
            deno_core::scope!(scope, runtime);
            let local_val = v8::Local::new(scope, &fn_val);
            let local_fn = v8::Local::<v8::Function>::try_from(local_val).unwrap();
            v8::Global::new(scope, local_fn)
        };

        struct CaptureInstance(Arc<Mutex<Option<ForeignContext>>>);
        impl ForeignInstance for CaptureInstance {
            type Error = ChildApplyError;
            fn activate<'a>(
                &'a mut self,
                context: ForeignContext,
            ) -> ExecutorFuture<'a, std::result::Result<(), ChildApplyError>> {
                *self.0.lock() = Some(context);
                Box::pin(std::future::ready(Ok(())))
            }
            fn close(self) -> ExecutorFuture<'static, std::result::Result<(), ChildApplyError>> {
                Box::pin(std::future::ready(Ok(())))
            }
        }
        struct CaptureExec(Arc<Mutex<Option<ForeignContext>>>);
        impl PluginExecutor for CaptureExec {
            type Config = ();
            type Definition = ();
            type Instance = CaptureInstance;
            type Error = ChildApplyError;
            fn prepare(&self, (): ()) -> std::result::Result<(), ChildApplyError> {
                Ok(())
            }
            fn instantiate<'a>(
                &'a self,
                (): (),
            ) -> ExecutorFuture<'a, std::result::Result<Self::Instance, ChildApplyError>>
            {
                Box::pin(std::future::ready(Ok(CaptureInstance(Arc::clone(&self.0)))))
            }
        }

        let root = Context::new();
        let captured = Arc::new(Mutex::new(None));
        let (fctx, probe_handle) = futures::executor::block_on(async {
            let fp = ForeignPlugin::new(
                "reverse-idx-probe",
                Arc::new(CaptureExec(Arc::clone(&captured))),
            );
            let fin = cordis_core::Plugin::prepare(&fp, ()).expect("prepare probe");
            let handle = root
                .spawn(cordis_core::PreparedPlugin::from_input(fp, fin))
                .await
                .expect("spawn probe");
            (captured.lock().take().expect("captured fctx"), handle)
        });
        let fcap = capture_foreign_context(&root).expect("capture root foreign capability");
        fcap.bind_portable_execution_domain(PortableExecutionDomain::reentrant())
            .expect("bind root execution domain");
        let fiber_proj = fctx.fiber_projection().expect("root fiber projection");
        let make_reg = || {
            root.on::<R5Flow, _>(cordis_core::event::around(|_, (), _next| async {
                Ok::<(), std::convert::Infallible>(())
            }))
            .expect("register listener")
        };
        let mut domain = DomainState::default();
        assert!(DomainResourceLedger::default().is_zero());

        // 1. ForeignContext root_projection rebind & root/fiber projection allocation.
        assert!(
            domain
                .insert_foreign_context(10, fctx.clone(), fiber_proj.clone(), 1)
                .unwrap()
                .is_none()
        );
        assert!(domain.is_foreign_instance_live(10));
        assert!(
            domain
                .insert_foreign_context(10, fctx.clone(), fiber_proj.clone(), 2)
                .unwrap()
                .is_some()
        );
        assert!(!domain.foreign_contexts_by_root.contains_key(&1));
        assert!(domain.foreign_contexts_by_root[&2].contains(&10));
        let rp = domain.root_projection_for(fiber_proj.fiber_id()).unwrap();
        assert_eq!(
            domain.root_projection_for(fiber_proj.fiber_id()).unwrap(),
            rp
        );
        let fp = domain.fiber_projection_for(fiber_proj.fiber_id()).unwrap();
        assert_eq!(
            domain.fiber_projection_for(fiber_proj.fiber_id()).unwrap(),
            fp
        );

        // 2. Portable provider, event callback, event registration, failure receipt, and next failure overwrites.
        domain.insert_portable_provider(
            1,
            PortableProviderRecord {
                instance: 10,
                callback: global_fn.clone(),
            },
        );
        domain.insert_portable_provider(
            1,
            PortableProviderRecord {
                instance: 20,
                callback: global_fn.clone(),
            },
        );
        assert!(!domain.instance_portable_handles.contains_key(&10));
        assert!(domain.instance_portable_handles[&20].providers.contains(&1));
        domain.retired_capability_providers.lock().push(1);
        domain.drain_retired_capability_providers();
        assert!(domain.portable_providers.is_empty());
        assert!(!domain.instance_portable_handles.contains_key(&20));

        domain.insert_portable_event_callback(
            1,
            PortableEventCallbackRecord {
                instance: 10,
                callback: global_fn.clone(),
                registration: None,
            },
        );
        domain.insert_portable_event_callback(
            1,
            PortableEventCallbackRecord {
                instance: 20,
                callback: global_fn.clone(),
                registration: None,
            },
        );
        assert!(!domain.instance_portable_handles.contains_key(&10));
        assert!(
            domain.instance_portable_handles[&20]
                .event_callbacks
                .contains(&1)
        );
        assert!(domain.remove_portable_event_callback(1).is_some());

        let reg1 = make_reg();
        let corr1 = reg1.correlation_id().clone();
        let reg2 = make_reg();
        let corr2 = reg2.correlation_id().clone();

        domain.insert_portable_event_registration(
            1,
            PortableEventRegistrationRecord {
                instance: 10,
                callback: 1,
                event: "r5.event".into(),
                registration: Some(reg1),
            },
        );
        domain.insert_portable_event_registration(
            1,
            PortableEventRegistrationRecord {
                instance: 20,
                callback: 1,
                event: "r5.event".into(),
                registration: None,
            },
        );
        assert!(!domain.instance_portable_handles.contains_key(&10));
        assert!(
            domain.instance_portable_handles[&20]
                .event_registrations
                .contains(&1)
        );

        domain.insert_event_failure_receipt(1, 10, corr1);
        domain.insert_event_failure_receipt(1, 20, corr2);
        assert!(!domain.instance_portable_handles.contains_key(&10));
        assert!(domain.remove_event_failure_receipt(1).is_some());

        domain.insert_portable_event_next_failure(
            1,
            7,
            10,
            PortableAroundFailure::ExecutorLifecycle("closed".into()),
        );
        domain.insert_portable_event_next_failure(
            2,
            7,
            10,
            PortableAroundFailure::ExecutorLifecycle("closed2".into()),
        );
        assert!(domain.remove_portable_event_next_failure(1).is_some());
        domain.remove_portable_event_next_for_invocation(7);
        assert!(domain.portable_event_next_failures.is_empty());

        // 3. Portable capabilities (owned, ref, sender, receiver) & V8PortableEndpoint closed-channel paths.
        let snapshot = Arc::new(Mutex::new(actor::SnapshotState::default()));
        let inv_reg = Arc::new(PortableInvocationRegistry::new(snapshot));
        let (inv_id, inv_comp) = inv_reg.begin();
        assert!(inv_reg.accepts_outcome(inv_id));
        let _rx_cancel = inv_reg.cancellation(inv_id);
        inv_reg.fail_all("portable/closed", "domain closed");
        assert!(!inv_reg.accepts_outcome(inv_id));
        drop(inv_comp);

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(cmd_rx);
        let endpoint = Arc::new(V8PortableEndpoint {
            instance: 10,
            provider: 1,
            commands: cmd_tx,
            invocations: Arc::clone(&inv_reg),
            capability_handles: Arc::new(AtomicU32::new(0)),
        });
        let closed_pkt = ValuePacket::try_from(PortablePacketProjection {
            root: 0,
            nodes: vec![PortableNodeProjection::Unit],
        })
        .expect("unit packet");
        let closed_res =
            futures::executor::block_on(PortableServiceEndpoint::invoke(&*endpoint, closed_pkt));
        assert!(closed_res.is_err());

        let cap_proj = PortableContractProjection {
            service: "cordis.portable.capability".into(),
            namespace: "ns".into(),
            package: "pkg".into(),
            interface: "iface".into(),
            version: "1.0.0".into(),
            schema_sha256: vec![0u8; 32],
        };
        let (_, cap_contract) = cap_proj.clone().into_core().unwrap();
        let make_owned = || {
            fcap.issue_portable_capability_with_cleanup(
                cap_contract.clone(),
                Arc::clone(&endpoint) as Arc<dyn PortableCapabilityEndpoint>,
                cordis_core::__internal::PortableCapabilityCleanup::new(|| async {
                    Ok::<(), std::convert::Infallible>(())
                }),
            )
            .expect("issue capability")
        };
        let owned1 = make_owned();
        let cref1 = owned1.borrow(&fcap).expect("borrow 1");
        let (st_tx1, st_rx1) = cref1.open_stream(2).expect("open stream 1");
        let owned2 = make_owned();
        let cref2 = owned2.borrow(&fcap).expect("borrow 2");
        let (st_tx2, st_rx2) = cref2.open_stream(2).expect("open stream 2");

        domain.insert_portable_capability_owned(
            1,
            PortableCapabilityOwnedRecord {
                instance: 10,
                descriptor: cap_proj.clone(),
                owned: owned1,
            },
        );
        domain.insert_portable_capability_owned(
            1,
            PortableCapabilityOwnedRecord {
                instance: 20,
                descriptor: cap_proj,
                owned: owned2,
            },
        );
        assert!(domain.remove_portable_capability_owned(1).is_some());

        domain.insert_portable_capability_ref(
            1,
            PortableCapabilityRefRecord {
                instance: 10,
                service: "s".into(),
                reference: Arc::new(cref1),
            },
        );
        domain.insert_portable_capability_ref(
            1,
            PortableCapabilityRefRecord {
                instance: 20,
                service: "s".into(),
                reference: Arc::new(cref2),
            },
        );
        assert!(domain.remove_portable_capability_ref(1).is_some());

        domain.insert_portable_capability_sender(
            1,
            PortableCapabilitySenderRecord {
                instance: 10,
                pair: 1,
                service: "s".into(),
                sender: Arc::new(st_tx1),
            },
        );
        domain.insert_portable_capability_sender(
            1,
            PortableCapabilitySenderRecord {
                instance: 20,
                pair: 2,
                service: "s".into(),
                sender: Arc::new(st_tx2),
            },
        );
        assert!(domain.remove_portable_capability_sender(1).is_some());

        domain.insert_portable_capability_receiver(
            1,
            PortableCapabilityReceiverRecord {
                instance: 10,
                pair: 1,
                service: "s".into(),
                receiver: Arc::new(V8StreamReceiver::new(st_rx1)),
            },
        );
        domain.insert_portable_capability_receiver(
            1,
            PortableCapabilityReceiverRecord {
                instance: 20,
                pair: 2,
                service: "s".into(),
                receiver: Arc::new(V8StreamReceiver::new(st_rx2)),
            },
        );
        assert!(domain.remove_portable_capability_receiver(1).is_some());

        // 4. ServiceValue, RootServicePublication, EffectCallback, EventCallback, DispatchSession, ConsumedToken.
        let val1 = fctx.bind_executor_local_value(service_contract()).unwrap();
        let val2 = fctx.bind_executor_local_value(service_contract()).unwrap();
        let val3 = fctx.bind_executor_local_value(service_contract()).unwrap();
        domain.insert_service_value(
            val1.clone(),
            ServiceValueRecord {
                owner: GuestResourceOwner::Context(1),
                value: fn_val.clone(),
            },
        );
        domain.insert_service_value(
            val1.clone(),
            ServiceValueRecord {
                owner: GuestResourceOwner::Foreign(2),
                value: fn_val.clone(),
            },
        );
        assert!(
            !domain
                .service_values_by_owner
                .contains_key(&GuestResourceOwner::Context(1))
        );
        assert!(domain.remove_service_value(&val1).is_some());

        let pub1 = fctx
            .provide_executor_local(ServiceName::new("svc.r1"), service_contract(), val1.clone())
            .unwrap();
        let pub2 = fctx
            .provide_executor_local(ServiceName::new("svc.r2"), service_contract(), val2.clone())
            .unwrap();
        domain.insert_root_service_publication(
            1,
            RootServicePublication {
                handle: 1,
                name: "svc.r1".into(),
                value: val1,
                publication: pub1,
            },
        );
        domain.insert_root_service_publication(
            1,
            RootServicePublication {
                handle: 2,
                name: "svc.r2".into(),
                value: val2.clone(),
                publication: pub2,
            },
        );
        assert!(!domain.root_service_publications_by_handle.contains_key(&1));
        domain.rebind_root_service_publication_value(&val2, val3.clone());
        assert_eq!(domain.root_service_token_by_value.get(&val3), Some(&1));
        assert!(domain.remove_root_service_publication(1).is_some());

        let batch = Arc::new(EffectDispatchBatch::default());
        domain.insert_effect_callback(
            1,
            GuestEffectHandle {
                owner: GuestResourceOwner::Context(1),
                callback: Some(global_fn.clone()),
                children: vec![global_fn.clone()],
                compound: false,
                registration: None,
                dispatch_batch: Arc::clone(&batch),
            },
        );
        domain.insert_effect_callback(
            1,
            GuestEffectHandle {
                owner: GuestResourceOwner::Context(2),
                callback: None,
                children: Vec::new(),
                compound: false,
                registration: None,
                dispatch_batch: batch,
            },
        );
        assert_eq!(domain.live_effect_callbacks_present, 0);
        assert_eq!(domain.live_effect_children_only, 0);
        domain.remove_effect_callbacks_for_owner(GuestResourceOwner::Context(2));
        assert!(domain.effect_callbacks.is_empty());

        let cb_reg1 = make_reg();
        let cb_reg2 = make_reg();
        domain.insert_event_callback(
            1,
            GuestCallbackHandle {
                once: false,
                runtime: GuestEventRuntime::Fixture(1),
                foreign_owner: Some(10),
                permission_scope: None,
                registration: cb_reg1,
                callback: global_fn.clone(),
            },
        );
        domain.insert_event_callback(
            1,
            GuestCallbackHandle {
                once: true,
                runtime: GuestEventRuntime::Fixture(2),
                foreign_owner: Some(20),
                permission_scope: None,
                registration: cb_reg2,
                callback: global_fn,
            },
        );
        assert!(
            !domain
                .event_callbacks_by_runtime
                .contains_key(&GuestEventRuntime::Fixture(1))
        );
        assert!(!domain.event_callbacks_by_owner.contains_key(&10));
        assert!(domain.remove_event_callback(1).is_some());

        domain.insert_dispatch_session(
            1,
            GuestDispatchSession {
                runtime: GuestEventRuntime::Fixture(1),
                session: SyncDispatchSession::new(tokio::task::unconstrained(Box::pin(async {
                    GuestDispatchCompletion::ForeignEmit(true)
                }))),
            },
        );
        domain.insert_dispatch_session(
            1,
            GuestDispatchSession {
                runtime: GuestEventRuntime::Fixture(2),
                session: SyncDispatchSession::new(tokio::task::unconstrained(Box::pin(async {
                    GuestDispatchCompletion::ForeignEmit(false)
                }))),
            },
        );
        assert!(
            !domain
                .dispatch_sessions_by_runtime
                .contains_key(&GuestEventRuntime::Fixture(1))
        );
        assert!(domain.remove_dispatch_session(1).is_some());

        domain.insert_consumed_next_token((1, 1), ConsumedTokenOwner::StandaloneRuntime(1));
        domain.insert_consumed_next_token((1, 1), ConsumedTokenOwner::ForeignInstance(2));
        assert!(
            !domain
                .consumed_next_tokens_by_owner
                .contains_key(&ConsumedTokenOwner::StandaloneRuntime(1))
        );
        domain.remove_consumed_next_tokens_for_owner(ConsumedTokenOwner::ForeignInstance(2));
        assert!(domain.consumed_next_tokens.is_empty());

        // 5. Registry identities, ChildRecord rebind/migrate, EffectReply, RuntimeOwner, and release_*_runtimes.
        domain.insert_registry_identity(
            1,
            RegistryIdentityRecord {
                identity: fresh_foreign_registry_identity(),
                root_projection: 1,
            },
        );
        domain.insert_registry_identity(
            1,
            RegistryIdentityRecord {
                identity: fresh_foreign_registry_identity(),
                root_projection: 2,
            },
        );
        assert!(!domain.registries_by_root.contains_key(&1));
        assert!(domain.remove_registry_identity(1).is_some());
        domain.clear_registry_identities();
        domain.clear_root_projections();

        let child_exec = Arc::new(ChildExecutor {
            activation: ChildActivationQueue::new(),
            activated: Arc::new(AtomicBool::new(false)),
            closes: Arc::new(AtomicU64::new(0)),
        });
        let make_child = |owner_instance, parent_child, registry_identity| ChildRecord {
            owner_instance,
            parent_child,
            registry_identity,
            context: fctx.clone(),
            activation: ChildActivationQueue::new(),
            outcome: None,
            result: None,
            last_error: None,
            executor: Arc::clone(&child_exec),
            name: "child".into(),
            handle: None,
            effect_close_started: false,
            direct_effect_bridge: Arc::new(AtomicBool::new(false)),
            pending_effect_terminal: None,
        };
        domain.insert_child_record(100, make_child(Some(10), Some(1), 1));
        domain.insert_child_record(100, make_child(Some(20), Some(2), 2));
        assert!(!domain.children_by_owner_instance.contains_key(&Some(10)));
        assert!(!domain.children_by_parent.contains_key(&1));
        domain.rebind_single_child_registry_identity(999, 5);
        domain.rebind_single_child_registry_identity(100, 2);
        domain.rebind_single_child_registry_identity(100, 3);
        assert_eq!(domain.child_records[&100].registry_identity, 3);
        domain.migrate_children_registry_identity(3, 3);
        domain.migrate_children_registry_identity(3, 4);
        assert_eq!(domain.child_records[&100].registry_identity, 4);

        domain.insert_child_record(101, make_child(None, None, 4));
        let (rep_tx1, _rep_rx1) = oneshot::channel();
        let (rep_tx2, _rep_rx2) = oneshot::channel();
        domain.insert_child_effect_reply(1, 100, rep_tx1);
        domain.insert_child_effect_reply(1, 101, rep_tx2);
        assert!(!domain.child_effect_replies_by_child.contains_key(&100));
        assert!(domain.remove_child_effect_reply(1).is_some());

        domain.insert_runtime_owner(1, Some(10));
        domain.insert_runtime_owner(1, Some(20));
        domain.insert_runtime_owner(2, None);
        domain.release_instance_runtimes(20);
        domain.release_unowned_runtimes();
        assert!(domain.child_records.is_empty());

        // 6. Queues (ChildActivationQueue, ChildResultSlot, ChildExternalClaimQueue) & source-map diagnostics.
        let act_q = ChildActivationQueue::new();
        assert!(act_q.send(ChildStart::Failed("err".into())));
        act_q.cancel();
        let (act_tx, mut act_rx) = oneshot::channel();
        let eff_group = fctx
            .effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
            .unwrap();
        assert!(act_q.send(ChildStart::Activated {
            context: fctx.clone(),
            effects: eff_group,
            outcome: act_tx,
        }));
        assert!(act_rx.try_recv().unwrap().is_err());
        assert!(matches!(act_q.recv_blocking(), Some(ChildStart::Failed(_))));
        act_q.close();
        assert!(!act_q.send(ChildStart::Failed("closed".into())));
        assert!(act_q.recv_blocking().is_none());

        let slot = ChildResultSlot::new();
        slot.mark_closed(&act_q);
        slot.mark_closed(&act_q);
        assert!(slot.is_closed());
        assert!(slot.recv_blocking().is_none());

        let ext_q = ChildExternalClaimQueue::new();
        assert_eq!(ext_q.pending_len(), 0);
        assert!(
            ext_q
                .claim_dispatched_batch_sync(std::time::Duration::from_millis(1))
                .is_none()
        );
        ext_q.begin_in_flight();
        assert!(
            ext_q
                .claim_dispatched_batch_sync(std::time::Duration::from_millis(2))
                .is_none()
        );
        ext_q.finish_in_flight();

        // Incomplete 2-item batch times out and pushes collected claim back to front of queue.
        let partial_batch = Arc::new(EffectDispatchBatch::default());
        partial_batch.register();
        partial_batch.register();
        partial_batch.mark_dispatched();
        partial_batch.mark_dispatched();
        let (claim_tx, _claim_rx) = oneshot::channel();
        let permit = ExternalEffectPermit::new(Arc::clone(&ext_q));
        ext_q
            .send_with_permit(
                ChildExternalClaim {
                    child: 777,
                    token: 1,
                    dispatch_batch: Arc::clone(&partial_batch),
                    outcome: claim_tx,
                },
                permit,
            )
            .unwrap();
        assert_eq!(ext_q.pending_len(), 1);
        assert!(
            ext_q
                .claim_dispatched_batch_sync(std::time::Duration::from_millis(3))
                .is_none()
        );
        assert_eq!(ext_q.pending_len(), 1);
        ext_q.remove_child(777);
        assert_eq!(ext_q.pending_len(), 0);

        // Additional reverse-index rebind, pending-child migration, mixin overwrite, and runtime-event sweeps.
        let mx1 = fctx
            .register_mixin("mx.src".into(), vec![("k1".into(), "v1".into())])
            .unwrap();
        let mx2 = fctx
            .register_mixin("mx.src2".into(), vec![("k2".into(), "v2".into())])
            .unwrap();
        domain.insert_foreign_mixin(
            1,
            ForeignMixinRecord {
                owner: 10,
                source: "mx.src".into(),
                count: 1,
                registration: mx1,
            },
        );
        domain.insert_foreign_mixin(
            1,
            ForeignMixinRecord {
                owner: 20,
                source: "mx.src2".into(),
                count: 2,
                registration: mx2,
            },
        );
        assert_eq!(domain.live_foreign_mixin_entries, 2);
        assert!(!domain.foreign_mixins_by_owner.contains_key(&10));
        assert!(domain.remove_foreign_mixin(1).is_some());
        assert_eq!(domain.live_foreign_mixin_entries, 0);

        let (ce_tx, _ce_rx) = oneshot::channel();
        domain.insert_child_effect_reply(55, 500, ce_tx);
        domain.remove_child_effect_resources(500);
        assert!(domain.child_effect_replies.is_empty());

        let pub_h = fctx
            .provide_executor_local(ServiceName::new("svc.rh"), service_contract(), val3.clone())
            .unwrap();
        domain.insert_root_service_publication(
            99,
            RootServicePublication {
                handle: 77,
                name: "svc.rh".into(),
                value: val3,
                publication: pub_h,
            },
        );
        domain.runtime_handles.insert(770, BTreeSet::from([77]));
        domain.release_runtime(770);
        assert!(domain.root_service_publications.is_empty());

        let make_pending_child = |parent_child, registry_identity| PendingChildRecord {
            owner_instance: Some(10),
            parent_child,
            registry_identity,
            root_projection: 1,
            activation: ChildActivationQueue::new(),
            executor: Arc::clone(&child_exec),
            name: "pending-child".into(),
            handle: probe_handle.clone(),
        };
        domain.insert_pending_child_record(300, make_pending_child(Some(1), 10));
        domain.insert_pending_child_record(300, make_pending_child(Some(2), 11));
        assert!(!domain.pending_children_by_parent.contains_key(&1));
        domain.migrate_children_registry_identity(11, 12);
        assert_eq!(domain.pending_child_records[&300].registry_identity, 12);
        assert!(domain.remove_pending_child_record(300).is_some());
        assert!(domain.pending_by_registry_identity.is_empty());

        let cb_rt9 = make_reg();
        let fn_rt9 = domain.service_values.values().next();
        let _ = fn_rt9;
        domain.insert_dispatch_session(
            9,
            GuestDispatchSession {
                runtime: GuestEventRuntime::Fixture(9),
                session: SyncDispatchSession::new(tokio::task::unconstrained(Box::pin(async {
                    GuestDispatchCompletion::ForeignEmit(true)
                }))),
            },
        );
        domain.remove_runtime_events(9);
        let _ = cb_rt9.remove();
        assert!(
            !domain
                .dispatch_sessions_by_runtime
                .contains_key(&GuestEventRuntime::Fixture(9))
        );

        // Source-map diagnostics: confined, missing, malformed, and valid v3 source map.
        let sm_dir = std::env::temp_dir().join(format!(
            "cordis-v8-sm-test-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&sm_dir).unwrap();
        let bad_js = sm_dir.join("bad.js");
        std::fs::write(&bad_js, b"throw new Error('x');\n").unwrap();
        std::fs::write(sm_dir.join("bad.js.map"), b"{not-json").unwrap();
        let ok_js = sm_dir.join("ok.js");
        std::fs::write(&ok_js, b"throw new Error('y');\n").unwrap();
        std::fs::write(
            sm_dir.join("ok.js.map"),
            br#"{"version":3,"file":"ok.js","sources":["src/ok.ts"],"names":["boom"],"mappings":"AAAAA"}"#,
        )
        .unwrap();

        let bad_url = ModuleSpecifier::from_file_path(&bad_js)
            .unwrap()
            .to_string();
        let ok_url = ModuleSpecifier::from_file_path(&ok_js).unwrap().to_string();
        let mut diag_state = HostDiagnosticState {
            confined: true,
            ..Default::default()
        };
        let loc_ok = actor::V8DiagnosticLocation::new(ok_url, 1, 1, Some("boom".into()));
        assert_eq!(
            map_diagnostic_location(&mut diag_state, &loc_ok).0,
            actor::V8SourceMapStatus::Missing
        );
        diag_state.confined = false;
        let (status_mapped, mapped_loc) = map_diagnostic_location(&mut diag_state, &loc_ok);
        assert_eq!(status_mapped, actor::V8SourceMapStatus::Mapped);
        assert!(mapped_loc.unwrap().source_url().ends_with("src/ok.ts"));

        let loc_bad = actor::V8DiagnosticLocation::new(bad_url, 1, 1, None);
        assert_eq!(
            map_diagnostic_location(&mut diag_state, &loc_bad).0,
            actor::V8SourceMapStatus::Malformed
        );
        let loc_zero = actor::V8DiagnosticLocation::new(loc_ok.source_url().to_owned(), 0, 1, None);
        assert_eq!(
            map_diagnostic_location(&mut diag_state, &loc_zero).0,
            actor::V8SourceMapStatus::NoMapping
        );
        let _ = std::fs::remove_dir_all(&sm_dir);

        let opts = V8CompatibilityDomainOptions::new()
            .with_environment(V8EnvironmentProfile::Minimal)
            .with_host_modules(BTreeMap::new())
            .with_idle_event_loop_progress(true);
        assert!(!format!("{opts:?}").is_empty());

        let slot_dropped = Arc::new(ChildResultSlot::default());
        let act_dropped = ChildActivationQueue::new();
        {
            let _guard =
                ChildResultSlotGuard::new(Arc::clone(&slot_dropped), Arc::clone(&act_dropped));
        }
        assert!(futures::executor::block_on(slot_dropped.recv_async()).is_none());

        // Queued Activated item drained by ChildActivationQueue::cancel().
        let act_q2 = ChildActivationQueue::new();
        let (act_tx2, mut act_rx2) = oneshot::channel();
        let eff_group2 = fctx
            .effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
            .unwrap();
        assert!(act_q2.send(ChildStart::Activated {
            context: fctx.clone(),
            effects: eff_group2,
            outcome: act_tx2,
        }));
        act_q2.cancel();
        assert!(act_rx2.try_recv().unwrap().is_err());

        // OpState portable invoke_call pre-commit capability/stream rollback & child registry ops.
        let _ = fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        let desc = cordis_js_wire::PortableContractProjection {
            service: "svc.rollback".into(),
            namespace: "cordis.test".into(),
            package: "pkg".into(),
            interface: "iface".into(),
            version: "1.0.0".into(),
            schema_sha256: vec![7u8; 32],
        };
        let (svc_name, contract) = desc.clone().into_core().unwrap();
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(cmd_rx);
        let inv_reg = Arc::new(PortableInvocationRegistry::new(Arc::new(Mutex::new(
            actor::SnapshotState::default(),
        ))));
        let endpoint = Arc::new(V8PortableEndpoint {
            instance: 10,
            provider: 1,
            commands: cmd_tx,
            invocations: Arc::clone(&inv_reg),
            capability_handles: Arc::new(AtomicU32::new(500)),
        });
        let prov_captured = Arc::new(Mutex::new(None));
        let (prov_fctx, prov_handle) = futures::executor::block_on(async {
            let fp = ForeignPlugin::new(
                "rollback-prov-probe",
                Arc::new(CaptureExec(Arc::clone(&prov_captured))),
            );
            let fin = cordis_core::Plugin::prepare(&fp, ()).expect("prepare prov");
            let handle = root
                .spawn(cordis_core::PreparedPlugin::from_input(fp, fin))
                .await
                .expect("spawn prov");
            (prov_captured.lock().take().expect("prov fctx"), handle)
        });
        let _ = prov_fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        let publication = prov_fctx
            .provide_portable(svc_name, contract.clone(), Arc::clone(&endpoint) as _)
            .unwrap();
        domain
            .insert_foreign_context(10, fctx.clone(), fctx.fiber_projection().unwrap(), 1)
            .unwrap();
        let owned_cap = fctx
            .issue_portable_capability_with_cleanup(
                contract.clone(),
                Arc::clone(&endpoint) as _,
                cordis_core::__internal::PortableCapabilityCleanup::new(|| async {
                    Ok::<(), std::convert::Infallible>(())
                }),
            )
            .unwrap();
        let owned_cap2 = fctx
            .issue_portable_capability_with_cleanup(
                contract,
                endpoint as _,
                cordis_core::__internal::PortableCapabilityCleanup::new(|| async {
                    Ok::<(), std::convert::Infallible>(())
                }),
            )
            .unwrap();
        domain.insert_portable_capability_owned(
            101,
            PortableCapabilityOwnedRecord {
                instance: 10,
                descriptor: desc.clone(),
                owned: owned_cap,
            },
        );
        domain.insert_portable_capability_owned(
            102,
            PortableCapabilityOwnedRecord {
                instance: 10,
                descriptor: desc.clone(),
                owned: owned_cap2,
            },
        );

        runtime.op_state().borrow_mut().put(domain);

        runtime
            .execute_script(
                "<portable-sync-ops>",
                r#"
                (() => {
                  const ops = globalThis.__cordisOps;
                  const desc = {
                    service: "svc.rollback",
                    namespace: "cordis.test",
                    package: "pkg",
                    interface: "iface",
                    version: "1.0.0",
                    schemaSha256: Array(32).fill(7),
                  };
                  let threw = false;
                  try { ops.op_context_portable_resolve(999, desc); } catch { threw = true; }
                  if (!threw) throw new Error("expected stale instance resolve error");

                  const res = ops.op_context_portable_resolve(10, desc);
                  if (res.status !== "ok") throw new Error("expected ok resolve: " + JSON.stringify(res));
                  const refId = res.reference;

                  threw = false;
                  try { ops.op_context_portable_capability_borrow(10, 999); } catch { threw = true; }
                  if (!threw) throw new Error("expected missing owner borrow error");

                  threw = false;
                  try { ops.op_context_portable_capability_borrow(999, 101); } catch { threw = true; }
                  if (!threw) throw new Error("expected cross-instance borrow error");

                  const bor = ops.op_context_portable_capability_borrow(10, 101);
                  if (bor.status !== "ok") throw new Error("expected ok borrow: " + JSON.stringify(bor));
                  const borrowId = bor.handle;

                  const bor2 = ops.op_context_portable_capability_borrow(10, 102);
                  if (bor2.status !== "ok") throw new Error("expected ok borrow2: " + JSON.stringify(bor2));
                  const borrowId2 = bor2.handle;

                  const st = ops.op_context_portable_capability_open_stream(borrowId, 2);
                  if (st.status !== "ok") throw new Error("expected ok stream: " + JSON.stringify(st));

                  threw = false;
                  try { ops.op_context_portable_capability_grant(999, 1); } catch { threw = true; }
                  if (!threw) throw new Error("expected stale receiver grant error");

                  const gr = ops.op_context_portable_capability_grant(st.receiver, 1);
                  if (gr.status !== "ok") throw new Error("expected ok grant");

                  if (ops.op_context_mixin_resolve(999, "missing", true) !== null) {
                    throw new Error("expected null mixin resolve");
                  }
                  if (ops.op_context_mixin_resolve(999, "missing", false) !== null) {
                    throw new Error("expected null mixin read resolve");
                  }

                  const regProj = ops.op_registry_identity_new(1);
                  globalThis.__t12Ids = {
                    refId,
                    borrowId,
                    borrowId2,
                    txH: st.sender,
                    rxH: st.receiver,
                    regProj,
                  };
                })()
                "#,
            )
            .expect("sync portable ops contract");

        let (ref_id, tx_h, rx_h, reg_proj) = {
            let st_rc = runtime.op_state();
            let st = st_rc.borrow();
            let dom = st.borrow::<DomainState>();
            let (&ref_id, _) = dom.portable_references.iter().next().unwrap();
            let (&tx_h, _) = dom.portable_capability_senders.iter().next().unwrap();
            let (&rx_h, _) = dom.portable_capability_receivers.iter().next().unwrap();
            let (&reg_proj, _) = dom.registry_identities.iter().next().unwrap();
            (ref_id, tx_h, rx_h, reg_proj)
        };

        // Cross-instance overwrite on insert_portable_reference & pending child records.
        {
            let st_rc = runtime.op_state();
            let mut st = st_rc.borrow_mut();
            let dom = st.borrow_mut::<DomainState>();
            let cloned_ref = Arc::clone(&dom.portable_references[&ref_id].reference);
            dom.insert_portable_reference(
                ref_id,
                PortableReferenceRecord {
                    instance: 2099,
                    service: "svc.rollback".into(),
                    reference: cloned_ref.clone(),
                },
            );
            dom.insert_portable_reference(
                ref_id,
                PortableReferenceRecord {
                    instance: 10,
                    service: "svc.rollback".into(),
                    reference: cloned_ref,
                },
            );
            assert!(!dom.instance_portable_handles.contains_key(&2099));

            dom.insert_pending_child_record(
                401,
                PendingChildRecord {
                    owner_instance: Some(10),
                    parent_child: Some(400),
                    registry_identity: reg_proj,
                    root_projection: 1,
                    activation: ChildActivationQueue::new(),
                    executor: Arc::clone(&child_exec),
                    name: "p401".into(),
                    handle: probe_handle.clone(),
                },
            );
            dom.insert_pending_child_record(
                400,
                PendingChildRecord {
                    owner_instance: Some(10),
                    parent_child: None,
                    registry_identity: reg_proj,
                    root_projection: 1,
                    activation: ChildActivationQueue::new(),
                    executor: Arc::clone(&child_exec),
                    name: "p400".into(),
                    handle: probe_handle.clone(),
                },
            );
        }

        runtime
            .execute_script(
                "<registry-fibers-check>",
                r#"
                (() => {
                  const ops = globalThis.__cordisOps;
                  const { regProj } = globalThis.__t12Ids;
                  if (!ops.op_registry_identity_live(regProj)) {
                    throw new Error("expected live registry identity");
                  }
                  const fibers = Array.from(ops.op_registry_fibers(regProj));
                  if (fibers.length !== 2 || fibers[0] !== 400 || fibers[1] !== 401) {
                    throw new Error("unexpected registry fibers: " + JSON.stringify(fibers));
                  }
                })()
                "#,
            )
            .expect("registry identity fibers contract");

        drop(publication);
        futures::executor::block_on(prov_handle.dispose()).expect("dispose provider fiber");
        let basic_rt = crate::test_harness::aux_current_thread_runtime!();
        basic_rt.block_on(async {
            runtime
                .execute_script(
                    "<portable-async-ops>",
                    r#"
                    globalThis.__t12AsyncErr = null;
                    globalThis.__t12AsyncOk = false;
                    (async () => {
                      const ops = globalThis.__cordisOps;
                      const { refId, borrowId, borrowId2, txH, rxH } = globalThis.__t12Ids;
                      const pkt = { root: 0, nodes: [{ kind: "unit" }] };

                      const expectThrow = async (fn, label) => {
                        let threw = false;
                        try { await fn(); } catch { threw = true; }
                        if (!threw) throw new Error("expected throw on " + label);
                      };

                      await expectThrow(() => ops.op_context_portable_invoke(999, pkt), "stale invoke");
                      await ops.op_context_portable_invoke(refId, pkt);
                      await expectThrow(() => ops.op_context_portable_capability_send(999, pkt), "stale send");
                      await expectThrow(
                        () => ops.op_context_portable_invoke_call(999, pkt, [], [], [], []),
                        "stale invoke_call",
                      );
                      await expectThrow(
                        () => ops.op_context_portable_invoke_call(refId, pkt, [101], [101], [], []),
                        "duplicate handle invoke_call",
                      );
                      for (const [ow, bo, se, re] of [
                        [[999], [], [], []],
                        [[], [999], [], []],
                        [[], [], [999], []],
                        [[], [], [], [999]],
                      ]) {
                        await expectThrow(
                          () => ops.op_context_portable_invoke_call(refId, pkt, ow, bo, se, re),
                          "missing handle invoke_call",
                        );
                      }

                      await expectThrow(
                        () => ops.op_context_portable_invoke_call(refId, pkt, [101], [borrowId], [], []),
                        "duplicate occurrence invoke_call",
                      );

                      const callRes = await ops.op_context_portable_invoke_call(
                        refId,
                        pkt,
                        [101],
                        [borrowId2],
                        [txH],
                        [rxH],
                      );
                      if (callRes.status !== "error" || callRes.committed !== false) {
                        throw new Error("expected uncommitted rollback error: " + JSON.stringify(callRes));
                      }
                      globalThis.__t12AsyncOk = true;
                    })().catch((e) => {
                      globalThis.__t12AsyncErr = String(e && e.stack ? e.stack : e);
                    });
                    "#,
                )
                .expect("launch async portable ops");
            runtime
                .run_event_loop(Default::default())
                .await
                .expect("drive async portable ops");
        });
        drop(basic_rt);
        runtime
            .execute_script(
                "<portable-async-verify>",
                r#"
                if (globalThis.__t12AsyncErr) throw new Error(globalThis.__t12AsyncErr);
                if (!globalThis.__t12AsyncOk) throw new Error("async portable ops did not settle");
                "#,
            )
            .expect("verify async portable ops");

        {
            let st_rc = runtime.op_state();
            let st = st_rc.borrow();
            let dom = st.borrow::<DomainState>();
            assert!(dom.portable_capability_owned.contains_key(&101));
            assert!(dom.portable_capability_senders.contains_key(&tx_h));
            assert!(dom.portable_capability_receivers.contains_key(&rx_h));
        }

        futures::executor::block_on(probe_handle.dispose()).expect("dispose probe");
        {
            let st_rc = runtime.op_state();
            let mut st = st_rc.borrow_mut();
            let dom = st.borrow_mut::<DomainState>();
            let step = child_ops::retire_child_projections(dom, 400);
            assert!(step.done);
            assert!(dom.pending_child_records.is_empty());
        }
    }
}

/// Callback used to validate an injected DSH PTY addon path.
pub type DshPtyAddonValidator = Arc<dyn Fn(&std::path::Path) -> Result<()> + Send + Sync>;

/// Injected PTY addon path and optional validator for DSH host domains.
#[derive(Clone)]
pub struct DshPtyAddonSpec {
    path: Option<String>,
    validator: Option<DshPtyAddonValidator>,
}

impl std::fmt::Debug for DshPtyAddonSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DshPtyAddonSpec")
            .field("path", &self.path)
            .finish()
    }
}

impl DshPtyAddonSpec {
    /// Construct a new PTY addon specification.
    pub fn new(path: Option<String>, validator: Option<DshPtyAddonValidator>) -> Self {
        Self { path, validator }
    }

    /// Return the resolved UTF-8 addon path, if any.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// Validate the addon path using the injected validator callback.
    pub fn validate(&self, path: &std::path::Path) -> Result<()> {
        if let Some(validator) = &self.validator {
            validator(path)
        } else {
            Ok(())
        }
    }
}

/// Optional observer notified when V8 resolves or loads a module.
pub trait V8ModuleLoadObserver: Send + Sync + 'static {
    /// Called after a module specifier is resolved.
    fn on_resolve(&self, referrer: &str, specifier: &str, resolved: &str);
    /// Called after a module source is loaded.
    fn on_load(&self, url: &ModuleSpecifier);
}

pub(crate) fn wire_err(error: cordis_js_wire::WireProjectionError) -> deno_error::JsErrorBox {
    deno_error::JsErrorBox::type_error(error.message)
}
