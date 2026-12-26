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
use cordis_executor::{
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
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::task::{Context as TaskContext, Poll};
use std::time::Instant;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

#[path = "actor.rs"]
mod actor;
#[path = "compatibility_module_loader.rs"]
mod compatibility_module_loader;
#[cfg(all(test, feature = "dsh-host"))]
#[path = "d07.rs"]
mod d07;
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
#[path = "node_host.rs"]
mod node_host;
#[path = "package_graph.rs"]
mod package_graph;

pub use actor::{
    V8EnvironmentProfile, V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge,
    V8PackageConfigScopeBinding, V8PackageConfigSourceAdapter, V8PackageModulePlugin,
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
    const BRIDGE_PRELUDE: &str =
        "import { core as __cordisBridgeCore, ops as __cordisBridgeOps, timerOwnership as __cordisBridgeTimerOwnership } from 'cordis:internal-bridge';
";
    #[cfg(feature = "test-support")]
    {
        std::borrow::Cow::Owned(format!(
            "{BRIDGE_PRELUDE}{}{}",
            HOST_SOURCE.replace(
                "/* cordis-test-support:waterfall-second-resume */",
                r#"if (globalThis.__cordisTestDoubleWaterfallResume === true) {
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
    std::borrow::Cow::Owned(format!(
        "{BRIDGE_PRELUDE}{}",
        HOST_SOURCE.replace("/* cordis-test-support:waterfall-second-resume */", "")
    ))
}
const LOADER_SPECIFIER: &str = "cordis:loader";
const LOADER_SOURCE: &str = include_str!("loader.js");
const MINIMAL_ENVIRONMENT_PROFILE: &str = "minimal";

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
}

pub(crate) struct FixtureEvaluation {
    pub(crate) trace: Value,
    pub(crate) counters: LeakCounters,
    pub(crate) live_dispatch_sessions: usize,
    pub(crate) live_event_callbacks: usize,
    pub(crate) live_event_registrations: usize,
    pub(crate) live_next_tokens: usize,
    terminal_ledger: DomainResourceLedger,
    module_evaluation_us: u64,
    runtime_create_us: Vec<u64>,
    bridge_ns: Vec<u64>,
    cleanup_us: Vec<u64>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct DomainResourceLedger {
    context_handles: usize,
    runtimes: usize,
    runtime_owners: usize,
    foreign_contexts: usize,
    child_fibers: usize,
    pending_child_fibers: usize,
    child_realms: usize,
    registry_identities: usize,
    root_projections: usize,
    fiber_projections: usize,
    js_registry_projections: usize,
    js_child_projections: usize,
    js_root_projections: usize,
    effect_generations: usize,
    root_effect_groups: usize,
    effect_callbacks: usize,
    effect_children: usize,
    effect_replies: usize,
    external_effect_claims: usize,
    external_effect_bridge_handles: usize,
    event_callbacks: usize,
    event_hubs: usize,
    dispatch_sessions: usize,
    pending_invocations: usize,
    consumed_next_tokens: usize,
    function_plugin_effects: usize,
    prepared_config_values: usize,
    package_graph_leases: usize,
    package_graph_owners: usize,
    service_values: usize,
    portable_references: usize,
    portable_providers: usize,
    portable_provider_invocations: usize,
    portable_capability_owned: usize,
    portable_capability_refs: usize,
    portable_capability_senders: usize,
    portable_capability_receivers: usize,
    portable_event_callbacks: usize,
    portable_event_invocation: usize,
    portable_event_waterfalls: usize,
    portable_event_next: usize,
    portable_event_next_failures: usize,
    portable_event_failure_receipts: usize,
    root_service_publications: usize,
    mixin_registrations: usize,
    loader_entries: usize,
    diagnostic_records: usize,
    active_instance: usize,
    effect_outcomes: usize,
    pending_trace: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_timers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetch_bodies: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetch_readers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetch_requests: Option<usize>,
}

impl DomainResourceLedger {
    fn is_zero(&self) -> bool {
        serde_json::to_value(self)
            .expect("resource ledger serializes")
            .as_object()
            .is_some_and(|values| values.values().all(|value| value.as_u64() == Some(0)))
    }
}

struct ContextHandle {
    runtime: u64,
    context: Context,
    root_projection: u32,
}

struct ForeignContextRecord {
    projection_generation: u32,
    context: ForeignContext,
    generation: ForeignGenerationHandle,
    fiber: ForeignFiberProjection,
    root_projection: u32,
}

struct PortableReferenceRecord {
    instance: u64,
    reference: Arc<PortableServiceRef>,
}

struct PortableProviderRecord {
    instance: u64,
    callback: v8::Global<v8::Function>,
}

struct PortableCapabilityOwnedRecord {
    instance: u64,
    provider: u32,
    descriptor: PortableContractProjection,
    owned: PortableCapabilityOwned,
}

struct PortableCapabilityRefRecord {
    instance: u64,
    reference: Arc<PortableCapabilityRef>,
}

struct PortableCapabilitySenderRecord {
    instance: u64,
    pair: u64,
    sender: Arc<PortableStreamSender>,
}

struct V8StreamReceiver {
    inner: PortableStreamReceiver,
    #[allow(
        clippy::disallowed_types,
        reason = "Serializes receive operations while close and credit remain independent."
    )]
    receive_gate: tokio::sync::Mutex<()>,
}

impl V8StreamReceiver {
    fn new(inner: PortableStreamReceiver) -> Self {
        Self {
            inner,
            receive_gate: Default::default(),
        }
    }
}

struct PortableCapabilityReceiverRecord {
    instance: u64,
    pair: u64,
    receiver: Arc<V8StreamReceiver>,
}

#[cfg(feature = "test-support")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableStreamPairRefusalProjection {
    cross_pair_rejected: bool,
    missing_pair_rejected: bool,
}

struct PortableEventCallbackRecord {
    instance: u64,
    callback: v8::Global<v8::Function>,
    registration: Option<cordis_core::event::ListenerRegistrationId>,
}

struct PortableEventRegistrationRecord {
    instance: u64,
    callback: u32,
    registration: Option<ListenerRegistration>,
}

#[derive(Clone, Copy)]
enum PortableEventCallbackKind {
    Observer,
    Mapper,
    Query,
    Around,
}

struct V8PortableEventQueryEndpoint {
    instance: u64,
    callback: u32,
    commands: actor::ActorCommandSender,
    actor_callback_active: Arc<AtomicBool>,
}

struct V8PortableEventAroundEndpoint {
    instance: u64,
    callback: u32,
    commands: actor::ActorCommandSender,
    actor_callback_active: Arc<AtomicBool>,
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
struct PortableProviderInvocationProjection {
    invocation: String,
    instance: String,
    provider: u32,
    request: PortablePacketProjection,
    owners: Vec<PortableCapabilityOwnerProjection>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableEventInvocationProjection {
    invocation: u32,
    callback: u32,
    request: PortablePacketProjection,
    next: Option<u32>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableEventCallbackOutcomeProjection {
    Miss,
    Ok { packet: PortablePacketProjection },
    Error { code: String, message: String },
    Panic { diagnostic: String },
    Next { receipt: u32 },
}

enum PortableEventCallbackOutcome {
    Miss,
    Ok(ValuePacket),
    Domain(PortableEventFailure),
    RuntimePanic(String),
    Next(PortableAroundFailure),
}

struct V8PortableEndpoint {
    instance: u64,
    provider: u32,
    commands: actor::ActorCommandSender,
    invocations: Arc<PortableInvocationRegistry>,
    capability_handles: Arc<AtomicU32>,
}

struct PortableInvocationState {
    finished: bool,
    result: Option<Result<ValuePacket, PortableServiceFailure>>,
}

pub(crate) struct PortableInvocationCompletion {
    cancelled: tokio::sync::watch::Sender<bool>,
    state: Mutex<PortableInvocationState>,
    ready: parking_lot::Condvar,
    waker: futures::task::AtomicWaker,
}

pub(crate) struct PortableInvocationRegistry {
    domain: PortableExecutionDomain,
    next: AtomicU64,
    state: Mutex<PortableInvocationRegistryState>,
    snapshot: Arc<Mutex<actor::SnapshotState>>,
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

    fn begin(&self) -> (u64, Arc<PortableInvocationCompletion>) {
        let invocation = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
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

    fn accepts_outcome(&self, invocation: u64) -> bool {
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
                    nodes: vec![PortableValueNode::Unit],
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

struct V8PortableInvocation {
    completion: Arc<PortableInvocationCompletion>,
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
        // Core runs these invocations on its multithreaded completion runtime.
        // A cancelled invocation still joins the actor, whose nested callbacks
        // also need completion workers. Let Tokio hand this worker's tasks off
        // before waiting so concurrent cancellations cannot starve those callbacks,
        // while avoiding a block_in_place panic when dropped outside Tokio.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime)
                if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread => {}
            Ok(_) => tokio::task::block_in_place(wait),
            Err(_) => wait(),
        }
    }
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
                }),
            );
        }
        Box::pin(V8PortableInvocation { completion })
    }

    fn reserve_call(
        &self,
        envelope: &PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        let allocate = |count: usize| -> Result<Vec<u32>, PortableServiceFailure> {
            (0..count)
                .map(|_| {
                    self.capability_handles
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                            value.checked_add(1)
                        })
                        .map(|previous| previous + 1)
                        .map_err(|_| PortableServiceFailure {
                            code: "portable/representation-exhausted".into(),
                            message: "V8 capability representation space exhausted".into(),
                            receipt: None,
                        })
                })
                .collect()
        };
        let owners = allocate(envelope.transfer_count())?;
        let borrows = allocate(envelope.borrow_count())?;
        let senders = allocate(envelope.stream_sender_count())?;
        let receivers = allocate(envelope.stream_receiver_count())?;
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

fn retain_event_failure_receipt(
    domain: &mut DomainState,
    instance: u64,
    registration: ListenerRegistrationId,
) -> Result<u32, deno_error::JsErrorBox> {
    domain.next_event_failure_receipt = domain
        .next_event_failure_receipt
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("Event failure receipt overflow"))?;
    let receipt = domain.next_event_failure_receipt;
    let previous = domain
        .event_failure_receipts
        .insert(receipt, (instance, registration));
    assert!(previous.is_none(), "Event failure receipt collision");
    Ok(receipt)
}

fn project_waterfall_error(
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
        projection.receipt = Some(retain_event_failure_receipt(
            domain,
            instance,
            registration,
        )?);
    }
    Ok(projection)
}

struct ForeignEffectGeneration {
    generation: ForeignGenerationHandle,
    group: EffectGroup,
    target: EffectDispatchTarget,
    dispatch_batch: Arc<EffectDispatchBatch>,
    sync_activation_failure: bool,
}

#[derive(Clone)]
enum EffectDispatchTarget {
    Actor {
        commands: actor::ActorCommandSender,
        next_barrier: Arc<parking_lot::Mutex<Option<actor::V8ActorBarrier>>>,
    },
    Child {
        events: mpsc::SyncSender<ChildStart>,
        external_events: tokio::sync::mpsc::UnboundedSender<ChildExternalClaim>,
        direct: Arc<AtomicBool>,
    },
}

struct ChildExternalClaim {
    child: u64,
    token: u32,
    dispatch_batch: Arc<EffectDispatchBatch>,
    outcome: tokio::sync::oneshot::Sender<ChildApplyOutcome>,
}

struct GuestEffectHandle {
    owner: GuestResourceOwner,
    callback: Option<v8::Global<v8::Function>>,
    children: Vec<v8::Global<v8::Function>>,
    compound: bool,
    registration: Option<EffectGroupRegistration>,
    dispatch_batch: Arc<EffectDispatchBatch>,
}

#[derive(Default)]
struct EffectDispatchState {
    active: usize,
    dispatched: usize,
}

/// Engine coordination metadata for callbacks already claimed by one core drain.
///
/// This neither owns callbacks nor decides cleanup order. The core EffectGroup
/// remains the sole cleanup authority; the actor uses this count only to start
/// all V8 callbacks claimed by one concurrent drain in the same JavaScript job.
#[derive(Default)]
pub(crate) struct EffectDispatchBatch {
    state: parking_lot::Mutex<EffectDispatchState>,
    ready: parking_lot::Condvar,
}

impl EffectDispatchBatch {
    fn register(&self) {
        self.state.lock().active += 1;
    }

    fn disarm(&self) {
        self.state.lock().active -= 1;
    }

    fn mark_dispatched(&self) {
        self.state.lock().dispatched += 1;
        self.ready.notify_all();
    }

    pub(crate) fn wait_all_dispatched(&self) -> usize {
        let mut state = self.state.lock();
        while state.dispatched < state.active {
            self.ready.wait(&mut state);
        }
        state.active
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuestEffectOutcome {
    failed: bool,
    diagnostic: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuestResourceOwner {
    Context(u32),
    Foreign(u64),
}

struct ServiceValueRecord {
    owner: GuestResourceOwner,
    value: v8::Global<v8::Value>,
}

struct RootServicePublication {
    handle: u32,
    value: ExecutorLocalValue,
    publication: ExecutorLocalServicePublication,
}

struct LoaderEntryRecord {
    child: u64,
    name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ForeignMixinProjection {
    source: String,
    key: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ForeignMixinRegisterOutcome {
    token: u32,
    conflict: Option<String>,
}

struct ChildRecord {
    owner_instance: Option<u64>,
    parent_child: Option<u64>,
    registry_identity: u32,
    context: ForeignContext,
    activation: Arc<Mutex<mpsc::Receiver<ChildStart>>>,
    outcome: Option<tokio::sync::oneshot::Sender<std::result::Result<(), ChildApplyError>>>,
    result: Option<mpsc::Receiver<std::result::Result<ChildSpawnCompletion, String>>>,
    last_error: Option<String>,
    executor: Arc<ChildExecutor>,
    name: String,
    handle: Option<FiberHandle>,
    effect_close_started: bool,
    direct_effect_bridge: Arc<AtomicBool>,
    pending_effect_terminal: Option<ChildStart>,
}

struct PendingChildRecord {
    owner_instance: Option<u64>,
    parent_child: Option<u64>,
    registry_identity: u32,
    root_projection: u32,
    activation: Arc<Mutex<mpsc::Receiver<ChildStart>>>,
    executor: Arc<ChildExecutor>,
    name: String,
    handle: FiberHandle,
}

struct RegistryIdentityRecord {
    identity: ForeignRegistryIdentity,
    root_projection: u32,
}

enum ChildStart {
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

enum ChildOrigin {
    Explicit(Context),
    Foreign {
        context: ForeignContext,
        parent: u64,
    },
}

struct ChildSpawnCompletion {
    handle: FiberHandle,
    failed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChildDisposeOutcome {
    disposed: bool,
    released_registry_identities: Vec<u32>,
    released_children: Vec<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChildDisposeStep {
    done: bool,
    child: Option<u64>,
    tokens: Vec<u32>,
    outcome: Option<ChildDisposeOutcome>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChildOperationStartOutcome {
    started: bool,
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChildEffectStep {
    done: bool,
    tokens: Vec<u32>,
    failures: Vec<String>,
    error: Option<String>,
}

#[derive(Debug)]
struct ChildApplyError(String);

impl std::fmt::Display for ChildApplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ChildApplyError {}

type ChildApplyOutcome = std::result::Result<(), ChildApplyError>;
#[derive(Default)]
struct ChildActivationSignals {
    ready: tokio::sync::Notify,
    cancelled: tokio::sync::Notify,
}

#[derive(Clone)]
struct ChildExecutor {
    activation: mpsc::SyncSender<ChildStart>,
    activated: Arc<AtomicBool>,
    activation_signals: Arc<ChildActivationSignals>,
    closes: Arc<AtomicU64>,
}

struct ChildInstance {
    activation: mpsc::SyncSender<ChildStart>,
    activated: Arc<AtomicBool>,
    activation_signals: Arc<ChildActivationSignals>,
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
            activation: self.activation.clone(),
            activated: self.activated.clone(),
            activation_signals: self.activation_signals.clone(),
            closes: self.closes.clone(),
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
            self.activation
                .send(ChildStart::Activated {
                    context,
                    effects,
                    outcome: outcome_tx,
                })
                .map_err(|_| ChildApplyError("child activation bridge is unavailable".into()))?;
            self.activated.store(true, Ordering::Release);
            self.activation_signals.ready.notify_waiters();
            tokio::select! {
                outcome = outcome_rx => outcome
                    .unwrap_or_else(|_| Err(ChildApplyError("child apply was abandoned".into()))),
                _ = self.activation_signals.cancelled.notified() => {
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

struct EventModes;

impl Event for EventModes {
    const NAME: &'static str = "t040/event-modes";
    type Args = ();
    type Output = ();
}

struct BailModes;

impl Event for BailModes {
    const NAME: &'static str = "t041/bail";
    type Args = ();
    type Output = ();
}

struct WaterfallModes;

impl Event for WaterfallModes {
    const NAME: &'static str = "t041/waterfall";
    type Args = ();
    type Output = ();
}

struct ListenerRouting;

impl Event for ListenerRouting {
    const NAME: &'static str = "t042/listener-routing";
    type Args = ();
    type Output = ();
}

struct MutationEmit;

impl Event for MutationEmit {
    const NAME: &'static str = "t043/mutation-emit";
    type Args = ();
    type Output = ();
}

struct MutationParallel;

impl Event for MutationParallel {
    const NAME: &'static str = "t043/mutation-parallel";
    type Args = ();
    type Output = ();
}

struct MutationQuery;

impl Event for MutationQuery {
    const NAME: &'static str = "t043/mutation-query";
    type Args = ();
    type Output = ();
}

struct MutationWaterfall;

impl Event for MutationWaterfall {
    const NAME: &'static str = "t043/mutation-waterfall";
    type Args = ();
    type Output = ();
}

struct AroundNext;

impl Event for AroundNext {
    const NAME: &'static str = "t044/around-next";
    type Args = ();
    type Output = ();
}

macro_rules! r5_event {
    ($name:ident, $value:literal) => {
        struct $name;
        impl Event for $name {
            const NAME: &'static str = $value;
            type Args = ();
            type Output = ();
        }
    };
}

r5_event!(R5Event, "r5.event");
r5_event!(R5Nested, "nested");
struct ExactJsEvent;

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
struct GuestListenerFailure(String);

struct GuestResponderRequest {
    id: u32,
    callback: u32,
    reply: oneshot::Sender<Result<bool, GuestListenerFailure>>,
}

struct GuestAroundRequest {
    id: u32,
    callback: u32,
    commands: tokio_mpsc::UnboundedSender<GuestAroundCommand>,
}

enum GuestInvocationRequest {
    Responder(GuestResponderRequest),
    Around(GuestAroundRequest),
}

impl GuestInvocationRequest {
    fn id(&self) -> u32 {
        match self {
            Self::Responder(request) => request.id,
            Self::Around(request) => request.id,
        }
    }

    fn callback(&self) -> u32 {
        match self {
            Self::Responder(request) => request.callback,
            Self::Around(request) => request.callback,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Responder(_) => "responder",
            Self::Around(_) => "around",
        }
    }
}

enum GuestAroundCommand {
    Next,
    Complete(Result<(), GuestListenerFailure>),
}

struct GuestAroundContinuation {
    id: u32,
    result: Result<(), GuestListenerFailure>,
}

#[derive(Default)]
struct GuestInvocationHub {
    next_id: AtomicU32,
    queued: parking_lot::Mutex<VecDeque<GuestInvocationRequest>>,
    continuations: parking_lot::Mutex<VecDeque<GuestAroundContinuation>>,
}

impl GuestInvocationHub {
    fn allocate_id(&self) -> Result<u32, GuestListenerFailure> {
        self.next_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map(|id| id + 1)
            .map_err(|_| GuestListenerFailure("event invocation ID exhausted".into()))
    }

    async fn invoke(&self, callback: u32) -> Result<Option<()>, GuestListenerFailure> {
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

    fn drain(&self) -> Vec<GuestInvocationRequest> {
        self.queued.lock().drain(..).collect()
    }

    async fn invoke_around<E>(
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

    fn drain_continuations(&self) -> Vec<GuestAroundContinuation> {
        self.continuations.lock().drain(..).collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GuestEventRuntime {
    Fixture(u64),
    Foreign(u32),
}

struct GuestCallbackHandle {
    once: bool,
    runtime: GuestEventRuntime,
    foreign_owner: Option<u64>,
    registration: ListenerRegistration,
    callback: v8::Global<v8::Function>,
}

enum GuestDispatchCompletion {
    Emit(Result<(), DispatchError>),
    ForeignEmit(bool),
    Parallel(Result<(), DispatchError>),
    Serial(Result<QueryOutcome<()>, DispatchError>),
    Waterfall(Result<(), DispatchError>),
}

type GuestDispatchFuture = Pin<Box<dyn Future<Output = GuestDispatchCompletion> + Send + 'static>>;

struct GuestDispatchSession {
    runtime: GuestEventRuntime,
    session: SyncDispatchSession<tokio::task::Unconstrained<GuestDispatchFuture>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestInvocation {
    id: u32,
    callback: u32,
    kind: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestContinuation {
    id: u32,
    failed: bool,
    diagnostic: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestDispatchStep {
    session: u32,
    status: &'static str,
    invocations: Vec<GuestInvocation>,
    continuation: Option<GuestContinuation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuestInvocationOutcome {
    id: u32,
    answered: bool,
    failed: bool,
    diagnostic: String,
}

#[derive(Default)]
struct DomainState {
    package_graph_leases: BTreeMap<u64, PackageGraphLease>,
    next_runtime: u64,
    next_handle: u32,
    next_mixin: u32,
    created_runtimes: u64,
    peak_live_runtimes: usize,
    handles: BTreeMap<u32, ContextHandle>,
    runtime_handles: BTreeMap<u64, BTreeSet<u32>>,
    runtime_owners: BTreeMap<u64, Option<u64>>,
    effect_generations: BTreeMap<u64, ForeignEffectGeneration>,
    root_effect_groups: BTreeMap<u32, EffectGroup>,
    next_effect: u32,
    effect_callbacks: BTreeMap<u32, GuestEffectHandle>,
    effect_outcomes: Option<Vec<GuestEffectOutcome>>,
    child_effect_replies: BTreeMap<u32, (u64, tokio::sync::oneshot::Sender<ChildApplyOutcome>)>,
    child_external_effect_tx: Option<tokio::sync::mpsc::UnboundedSender<ChildExternalClaim>>,
    child_external_effect_rx:
        Option<Arc<futures::lock::Mutex<tokio::sync::mpsc::UnboundedReceiver<ChildExternalClaim>>>>,
    child_external_effect_pending: Vec<ChildExternalClaim>,
    active_instance: Option<u64>,
    portable_activation_cancellation: Option<(u64, tokio::sync::watch::Receiver<bool>)>,
    next_callback: u32,
    event_callbacks: BTreeMap<u32, GuestCallbackHandle>,
    event_hubs: BTreeMap<GuestEventRuntime, Arc<GuestInvocationHub>>,
    foreign_event_domain: Option<u64>,
    event_profile_observed: bool,
    next_dispatch_session: u32,
    dispatch_sessions: BTreeMap<u32, GuestDispatchSession>,
    pending_invocations: BTreeMap<(u32, u32), GuestInvocationRequest>,
    // Non-authoritative receipts for opaque guest tokens already consumed by
    // core's move-only `Next`. They preserve the official repeated-call
    // diagnostic after the owning dispatch reaches a terminal state.
    consumed_next_tokens: BTreeMap<(u32, u32), u64>,
    next_event_failure_receipt: u32,
    event_failure_receipts: BTreeMap<u32, (u64, cordis_core::event::ListenerRegistrationId)>,
    last_consumed_event_failure_receipt: Option<(u32, cordis_core::event::ListenerRegistrationId)>,
    trace: Option<Value>,
    correlated_traces: BTreeMap<u64, Value>,
    package_cleanup_errors: BTreeMap<u64, String>,
    managed_loader: Option<V8ManagedLoaderBridge>,
    node_package_resolver: Option<node_host::PackageResolver>,
    runtime_create_us: Vec<u64>,
    bridge_ns: Vec<u64>,
    cleanup_us: Vec<u64>,
    host_facade_evaluations: usize,
    host_context_factory: Option<v8::Global<v8::Function>>,
    timer_owner_count: Option<usize>,
    cancelled_environment_timers: usize,
    timer_ownership_retirement: Option<v8::Global<v8::Function>>,
    node_timer_inventory: Option<v8::Global<v8::Function>>,
    host_pending_child_retirement: Option<v8::Global<v8::Function>>,
    retired_children: RetiredChildProjections,
    retire_terminal_projections: bool,
    foreign_contexts: BTreeMap<u64, ForeignContextRecord>,
    next_root_projection: u32,
    root_projections: HashMap<FiberId, u32>,
    child_realms: HashMap<(u32, String), cordis_core::__internal::WeakServiceRealm>,
    next_fiber_projection: u32,
    fiber_projections: HashMap<FiberId, u32>,
    next_registry_identity: u32,
    registry_identities: BTreeMap<u32, RegistryIdentityRecord>,
    next_child: u64,
    next_foreign_projection_generation: u32,
    child_records: BTreeMap<u64, ChildRecord>,
    pending_child_records: BTreeMap<u64, PendingChildRecord>,
    created_child_fibers: u64,
    closed_child_instances: Arc<AtomicU64>,
    js_registry_runtime_projections: usize,
    js_child_fiber_projections: usize,
    js_root_context_projections: usize,
    function_plugin_effects: BTreeMap<u64, v8::Global<v8::Function>>,
    prepared_config_values: BTreeMap<u64, v8::Global<v8::Value>>,
    service_values: HashMap<ExecutorLocalValue, ServiceValueRecord>,
    next_portable_reference: u32,
    portable_references: BTreeMap<u32, PortableReferenceRecord>,
    next_portable_provider: u32,
    portable_providers: BTreeMap<u32, PortableProviderRecord>,
    portable_provider_dispatcher: Option<v8::Global<v8::Function>>,
    portable_provider_invocation: Option<PortableProviderInvocationProjection>,
    portable_provider_outcomes: BTreeMap<u64, Result<ValuePacket, PortableServiceFailure>>,
    #[cfg(feature = "test-support")]
    portable_capability_callback_checkpoint: Option<actor::V8ActorBarrier>,
    t109_guest_checkpoint: Option<actor::V8ActorBarrier>,
    portable_invocations: Option<Arc<PortableInvocationRegistry>>,
    next_portable_capability: Arc<AtomicU32>,
    next_portable_capability_invocation: u64,
    next_portable_stream_pair: u64,
    portable_capability_owned: BTreeMap<u32, PortableCapabilityOwnedRecord>,
    portable_capability_refs: BTreeMap<u32, PortableCapabilityRefRecord>,
    portable_capability_senders: BTreeMap<u32, PortableCapabilitySenderRecord>,
    portable_capability_receivers: BTreeMap<u32, PortableCapabilityReceiverRecord>,
    next_portable_event_callback: u32,
    portable_event_callbacks: BTreeMap<u32, PortableEventCallbackRecord>,
    next_portable_event_registration: u32,
    portable_event_registrations: BTreeMap<u32, PortableEventRegistrationRecord>,
    portable_event_checkpoints: BTreeMap<u64, actor::V8ActorBarrier>,
    portable_event_actor_callback_active: Option<Arc<AtomicBool>>,
    #[cfg(feature = "test-support")]
    portable_event_unavailable_instances: BTreeSet<u64>,
    portable_event_dispatcher: Option<v8::Global<v8::Function>>,
    portable_event_invocation: Option<PortableEventInvocationProjection>,
    next_portable_event_invocation: u32,
    portable_event_active_invocation: Option<u32>,
    portable_event_active_callback: Option<u32>,
    portable_event_active_next: Option<u32>,
    portable_event_outcome: Option<PortableEventCallbackOutcome>,
    next_portable_event_next: u32,
    portable_event_next: BTreeMap<u32, PortableNext>,
    next_portable_event_next_failure: u32,
    portable_event_next_failures: BTreeMap<u32, PortableAroundFailure>,
    next_portable_event_waterfall: u32,
    portable_event_waterfalls: BTreeMap<u32, (u64, ForeignPortableWaterfallTail)>,
    next_root_service_publication: u32,
    root_service_publications: BTreeMap<u32, RootServicePublication>,
    loader_entries: BTreeMap<String, LoaderEntryRecord>,
    foreign_mixin_registrations: BTreeMap<u32, (u64, usize, ForeignMixinRegistration)>,
    host_diagnostics: HostDiagnosticState,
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
    let (packet, owners, borrows, senders, receivers) = call.into_all_parts();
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
        domain.portable_capability_owned.insert(
            handle,
            PortableCapabilityOwnedRecord {
                instance,
                provider: 0,
                descriptor: PortableContractProjection::from_capability(owner.contract()),
                owned: owner,
            },
        );
    }
    for (handle, reference) in borrow_reps.into_iter().zip(borrows) {
        domain.portable_capability_refs.insert(
            handle,
            PortableCapabilityRefRecord {
                instance,
                reference: Arc::new(reference),
            },
        );
    }
    for (handle, sender) in sender_reps.into_iter().zip(senders) {
        domain.next_portable_stream_pair += 1;
        domain.portable_capability_senders.insert(
            handle,
            PortableCapabilitySenderRecord {
                instance,
                pair: domain.next_portable_stream_pair,
                sender: Arc::new(sender),
            },
        );
    }
    for (handle, receiver) in receiver_reps.into_iter().zip(receivers) {
        domain.next_portable_stream_pair += 1;
        domain.portable_capability_receivers.insert(
            handle,
            PortableCapabilityReceiverRecord {
                instance,
                pair: domain.next_portable_stream_pair,
                receiver: Arc::new(V8StreamReceiver::new(receiver)),
            },
        );
    }
    Ok((packet, owner_projection))
}

struct DiagnosticSourceMapLoader;

impl DiagnosticSourceMapLoader {
    fn file_path(source_url: &str) -> Option<std::path::PathBuf> {
        ModuleSpecifier::parse(source_url).ok()?.to_file_path().ok()
    }

    fn map_bytes(source_url: &str) -> Option<Vec<u8>> {
        let mut path = Self::file_path(source_url)?.into_os_string();
        path.push(".map");
        std::fs::read(std::path::PathBuf::from(path)).ok()
    }
}

impl ModuleLoader for DiagnosticSourceMapLoader {
    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        resolve_import(specifier, referrer).map_err(ModuleLoaderError::from_err)
    }

    fn load(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        FsModuleLoader.load(module_specifier, maybe_referrer, options)
    }

    fn get_source_map(&self, file_name: &str) -> Option<std::borrow::Cow<'_, [u8]>> {
        Self::map_bytes(file_name).map(std::borrow::Cow::Owned)
    }

    fn source_map_source_exists(&self, source_url: &str) -> Option<bool> {
        Some(Self::file_path(source_url)?.is_file())
    }
}

struct HostDiagnosticState {
    correlation: Option<actor::HostDiagnosticCorrelation>,
    pending: Vec<actor::V8HostDiagnostic>,
    mapper: deno_core::SourceMapper,
    confined: bool,
}

impl Default for HostDiagnosticState {
    fn default() -> Self {
        Self {
            correlation: None,
            pending: Vec::new(),
            mapper: deno_core::SourceMapper::new(Rc::new(DiagnosticSourceMapLoader)),
            confined: false,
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
    let Some(bytes) = DiagnosticSourceMapLoader::map_bytes(generated.source_url()) else {
        return (actor::V8SourceMapStatus::Missing, None);
    };
    let Ok(source_map) = sourcemap::SourceMap::from_slice(&bytes) else {
        return (actor::V8SourceMapStatus::Malformed, None);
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
    let name = token.get_name().map(ToOwned::to_owned);
    let application =
        state
            .mapper
            .apply_source_map(generated.source_url(), generated.line(), generated.column());
    let (source_url, line, column) = match application {
        deno_core::SourceMapApplication::Unchanged => {
            return (actor::V8SourceMapStatus::NoMapping, None);
        }
        deno_core::SourceMapApplication::LineAndColumn {
            line_number,
            column_number,
        } => (
            generated.source_url().to_owned(),
            line_number,
            column_number,
        ),
        deno_core::SourceMapApplication::LineAndColumnAndFileName {
            file_name,
            line_number,
            column_number,
        } => (file_name, line_number, column_number),
    };
    (
        actor::V8SourceMapStatus::Mapped,
        Some(actor::V8DiagnosticLocation::new(
            source_url, line, column, name,
        )),
    )
}

#[op2(nofast, reentrant)]
fn op_host_exception_observe<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    #[string] label: String,
    error: v8::Local<'s, v8::Value>,
) {
    let error = deno_core::error::JsError::from_v8_exception(scope, error);
    let generated = error.frames.iter().find_map(diagnostic_location);
    let op_state = JsRuntime::op_state_from(scope);
    let mut op_state = op_state.borrow_mut();
    let state = &mut op_state.borrow_mut::<DomainState>().host_diagnostics;
    let Some(correlation) = state.correlation.clone() else {
        return;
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
}

pub(super) fn service_contract() -> ExecutorLocalContract {
    ExecutorLocalContract::new(
        "cordis-js-v8",
        "cordis-js-4.0.0-rc.13-host-v1",
        "exact-domain-value",
    )
}

#[op2(fast)]
fn op_host_facade_loaded(state: &mut OpState) {
    state.borrow_mut::<DomainState>().host_facade_evaluations += 1;
}

impl DomainState {
    fn portable_capability_observation(&self) -> PortableCapabilityObservation {
        PortableCapabilityObservation {
            owned: self.portable_capability_owned.len(),
            references: self.portable_capability_refs.len(),
            senders: self.portable_capability_senders.len(),
            receivers: self.portable_capability_receivers.len(),
        }
    }

    fn remove_portable_references(&mut self, instance: u64) {
        self.portable_references
            .retain(|_, reference| reference.instance != instance);
    }

    fn remove_portable_providers(&mut self, instance: u64) {
        self.portable_providers
            .retain(|_, provider| provider.instance != instance);
    }

    fn remove_portable_capabilities(&mut self, instance: u64) {
        self.portable_capability_owned
            .retain(|_, record| record.instance != instance);
        self.portable_capability_refs
            .retain(|_, record| record.instance != instance);
        self.portable_capability_senders
            .retain(|_, record| record.instance != instance);
        self.portable_capability_receivers
            .retain(|_, record| record.instance != instance);
    }

    fn remove_portable_event_callbacks(&mut self, instance: u64) {
        self.portable_event_callbacks
            .retain(|_, callback| callback.instance != instance);
        self.portable_event_registrations
            .retain(|_, registration| registration.instance != instance);
        self.portable_event_checkpoints.remove(&instance);
        self.event_failure_receipts
            .retain(|_, (owner, _)| *owner != instance);
    }

    fn terminal_ledger(&self) -> DomainResourceLedger {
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
            effect_children: self
                .effect_callbacks
                .values()
                .map(|effect| effect.children.len() + usize::from(effect.callback.is_some()))
                .sum(),
            effect_replies: self.child_effect_replies.len(),
            external_effect_claims: self.child_external_effect_pending.len(),
            external_effect_bridge_handles: usize::from(self.child_external_effect_tx.is_some())
                + usize::from(self.child_external_effect_rx.is_some()),
            event_callbacks: self.event_callbacks.len(),
            event_hubs: self.event_hubs.len(),
            dispatch_sessions: self.dispatch_sessions.len(),
            pending_invocations: self.pending_invocations.len(),
            consumed_next_tokens: self.consumed_next_tokens.len(),
            function_plugin_effects: self.function_plugin_effects.len(),
            prepared_config_values: self.prepared_config_values.len(),
            package_graph_leases: self.package_graph_leases.len(),
            package_graph_owners: 0,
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

    fn child_external_effect_bridge(
        &mut self,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<ChildExternalClaim>,
        Arc<futures::lock::Mutex<tokio::sync::mpsc::UnboundedReceiver<ChildExternalClaim>>>,
    ) {
        if self.child_external_effect_tx.is_none() {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            self.child_external_effect_tx = Some(sender);
            self.child_external_effect_rx = Some(Arc::new(futures::lock::Mutex::new(receiver)));
        }
        (
            self.child_external_effect_tx
                .as_ref()
                .expect("child Effect sender is initialized")
                .clone(),
            Arc::clone(
                self.child_external_effect_rx
                    .as_ref()
                    .expect("child Effect receiver is initialized"),
            ),
        )
    }

    fn remove_child_effect_resources(&mut self, child: u64) {
        self.effect_generations.remove(&child);
        self.effect_callbacks
            .retain(|_, handle| handle.owner != GuestResourceOwner::Foreign(child));
        self.child_effect_replies
            .retain(|_, (owner, _)| *owner != child);
        self.child_external_effect_pending
            .retain(|claim| claim.child != child);
        self.service_values
            .retain(|_, record| record.owner != GuestResourceOwner::Foreign(child));
    }

    fn insert_foreign_context(
        &mut self,
        instance: u64,
        context: ForeignContext,
        fiber: ForeignFiberProjection,
        root_projection: u32,
    ) -> Option<ForeignContextRecord> {
        self.next_foreign_projection_generation = self
            .next_foreign_projection_generation
            .checked_add(1)
            .expect("foreign Context projection generation overflow");
        self.foreign_contexts.insert(
            instance,
            ForeignContextRecord {
                projection_generation: self.next_foreign_projection_generation,
                generation: context.generation_handle(),
                context,
                fiber,
                root_projection,
            },
        )
    }

    fn root_projection_for(&mut self, fiber: &FiberId) -> u32 {
        match self.root_projections.get(fiber) {
            Some(projection) => *projection,
            None => {
                self.next_root_projection = self
                    .next_root_projection
                    .checked_add(1)
                    .expect("root projection handle overflow");
                let projection = self.next_root_projection;
                self.root_projections.insert(fiber.clone(), projection);
                projection
            }
        }
    }

    fn fiber_projection_for(&mut self, fiber: &FiberId) -> u32 {
        match self.fiber_projections.get(fiber) {
            Some(projection) => *projection,
            None => {
                self.next_fiber_projection = self
                    .next_fiber_projection
                    .checked_add(1)
                    .expect("fiber projection handle overflow");
                let projection = self.next_fiber_projection;
                self.fiber_projections.insert(fiber.clone(), projection);
                projection
            }
        }
    }

    fn insert_handle(&mut self, runtime: u64, context: Context, root_projection: u32) -> u32 {
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .expect("context handle overflow");
        let handle = self.next_handle;
        self.handles.insert(
            handle,
            ContextHandle {
                runtime,
                context,
                root_projection,
            },
        );
        self.runtime_handles
            .entry(runtime)
            .or_default()
            .insert(handle);
        handle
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

    fn release_runtime(&mut self, runtime: u64) {
        let started = Instant::now();
        self.remove_runtime_events(runtime);
        if let Some(handles) = self.runtime_handles.remove(&runtime) {
            for handle in &handles {
                if let Some(record) = self.handles.remove(handle) {
                    self.root_projections
                        .retain(|_, projection| *projection != record.root_projection);
                }
                self.root_effect_groups.remove(handle);
            }
            self.root_service_publications
                .retain(|_, record| !handles.contains(&record.handle));
            self.service_values.retain(|_, record| match record.owner {
                GuestResourceOwner::Context(handle) => !handles.contains(&handle),
                GuestResourceOwner::Foreign(_) => true,
            });
        }
        self.runtime_owners.remove(&runtime);
        // These are opaque executor correlations, never admission/state
        // authorities. Once core reports no live Context or child Fiber, no
        // owner remains that could legally resolve either projection cache.
        if self.runtime_handles.is_empty()
            && self.child_records.is_empty()
            && self.pending_child_records.is_empty()
            && self.foreign_contexts.is_empty()
        {
            self.fiber_projections.clear();
        }
        // The bridge is a domain coordinator handle, not a child resource. It
        // can close only after core owns no child and no pending/reply claim.
        if self.child_records.is_empty()
            && self.pending_child_records.is_empty()
            && self.child_external_effect_pending.is_empty()
            && self.child_effect_replies.is_empty()
        {
            self.child_external_effect_tx = None;
            self.child_external_effect_rx = None;
        }
        self.cleanup_us.push(elapsed_us(started));
    }

    pub(crate) fn release_instance_runtimes(&mut self, instance: u64) {
        let runtimes = self
            .runtime_owners
            .iter()
            .filter_map(|(runtime, owner)| (*owner == Some(instance)).then_some(*runtime))
            .collect::<Vec<_>>();
        for runtime in runtimes {
            self.release_runtime(runtime);
        }
        let children = self
            .child_records
            .iter()
            .filter_map(|(child, record)| {
                (record.owner_instance == Some(instance)).then_some(*child)
            })
            .collect::<Vec<_>>();
        for child in children {
            self.remove_child_effect_resources(child);
            self.child_records.remove(&child);
            self.retire_foreign_instance_resources(child);
        }
    }

    fn release_unowned_runtimes(&mut self) {
        let runtimes = self
            .runtime_owners
            .iter()
            .filter_map(|(runtime, owner)| owner.is_none().then_some(*runtime))
            .collect::<Vec<_>>();
        for runtime in runtimes {
            self.release_runtime(runtime);
        }
        let children = self
            .child_records
            .iter()
            .filter_map(|(child, record)| record.owner_instance.is_none().then_some(*child))
            .collect::<Vec<_>>();
        for child in children {
            self.remove_child_effect_resources(child);
            self.child_records.remove(&child);
            self.retire_foreign_instance_resources(child);
        }
    }

    fn retire_foreign_instance_resources(&mut self, instance: u64) {
        self.function_plugin_effects.remove(&instance);
        self.retire_foreign_event_context(instance);
        self.remove_portable_references(instance);
        self.remove_portable_providers(instance);
        self.remove_portable_capabilities(instance);
        self.remove_portable_event_callbacks(instance);
        self.portable_event_waterfalls
            .retain(|_, (owner, _)| *owner != instance);
        self.service_values
            .retain(|_, value| value.owner != GuestResourceOwner::Foreign(instance));
        self.foreign_mixin_registrations
            .retain(|_, (owner, _, _)| *owner != instance);
    }

    fn remove_effect_generation(&mut self, instance: u64) {
        self.effect_generations.remove(&instance);
        self.effect_callbacks
            .retain(|_, handle| handle.owner != GuestResourceOwner::Foreign(instance));
    }

    fn retire_foreign_event_context(&mut self, instance: u64) {
        self.package_graph_leases.remove(&instance);
        if let Some(record) = self.foreign_contexts.remove(&instance) {
            let callbacks: Vec<_> = self
                .event_callbacks
                .iter()
                .filter_map(|(id, callback)| {
                    (callback.foreign_owner == Some(instance)).then_some(*id)
                })
                .collect();
            for id in callbacks {
                if let Some(callback) = self.event_callbacks.remove(&id) {
                    callback.registration.remove();
                }
            }
            if !self
                .foreign_contexts
                .values()
                .any(|peer| peer.root_projection == record.root_projection)
            {
                self.remove_guest_events(GuestEventRuntime::Foreign(record.root_projection));
            }
        }
    }

    fn foreign_event_name(&mut self, event: &str) -> String {
        static NEXT_DOMAIN: AtomicU64 = AtomicU64::new(0);
        let domain = self
            .foreign_event_domain
            .get_or_insert_with(|| NEXT_DOMAIN.fetch_add(1, Ordering::Relaxed));
        format!("exact-js/{domain}/{event}")
    }

    fn remove_runtime_events(&mut self, runtime: u64) {
        self.remove_guest_events(GuestEventRuntime::Fixture(runtime));
    }

    fn remove_guest_events(&mut self, runtime: GuestEventRuntime) {
        let callback_ids = self
            .event_callbacks
            .iter()
            .filter_map(|(callback, entry)| (entry.runtime == runtime).then_some(*callback))
            .collect::<Vec<_>>();
        for callback in callback_ids {
            if let Some(entry) = self.event_callbacks.remove(&callback) {
                entry.registration.remove();
            }
        }
        let session_ids = self
            .dispatch_sessions
            .iter()
            .filter_map(|(session, entry)| (entry.runtime == runtime).then_some(*session))
            .collect::<Vec<_>>();
        for session in session_ids {
            self.dispatch_sessions.remove(&session);
        }
        self.event_hubs.remove(&runtime);
        self.pending_invocations
            .retain(|(session, _), _| self.dispatch_sessions.contains_key(session));
    }
}

fn child_is_live(record: &ChildRecord) -> bool {
    record.handle.as_ref().map_or_else(
        || record.context.validate().is_ok(),
        |handle| handle.state() != FiberState::Disposed,
    )
}

fn resolve_registry_identity(
    state: &DomainState,
    root_projection: u32,
    identity: ForeignRegistryIdentity,
) -> Option<ForeignRegistryIdentity> {
    if let Some(context) = state
        .handles
        .values()
        .find(|context| context.root_projection == root_projection)
    {
        return Some(resolve_foreign_registry_identity(
            &context.context,
            identity,
        ));
    }
    state
        .foreign_contexts
        .values()
        .find(|context| context.root_projection == root_projection)
        .map(|context| context.context.resolve_registry_identity(identity))
}

fn replace_registry_alias(
    state: &DomainState,
    root_projection: u32,
    source: ForeignRegistryIdentity,
    target: ForeignRegistryIdentity,
) -> Option<ForeignRegistryIdentity> {
    if let Some(context) = state
        .handles
        .values()
        .find(|context| context.root_projection == root_projection)
    {
        return Some(replace_foreign_registry_alias(
            &context.context,
            source,
            target,
        ));
    }
    state
        .foreign_contexts
        .values()
        .filter(|context| context.root_projection == root_projection)
        .find_map(|context| context.context.replace_registry_alias(source, target).ok())
}

fn registry_identity_referenced(
    state: &DomainState,
    root_projection: u32,
    identity: ForeignRegistryIdentity,
) -> bool {
    if let Some(context) = state
        .handles
        .values()
        .find(|context| context.root_projection == root_projection)
    {
        return foreign_registry_identity_referenced(&context.context, identity);
    }
    state
        .foreign_contexts
        .values()
        .find(|context| context.root_projection == root_projection)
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
    state.next_effect = state
        .next_effect
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("effect token overflow"))?;
    let token = state.next_effect;
    let target = generation.target.clone();
    let dispatch_batch = Arc::clone(&generation.dispatch_batch);
    let cleanup_batch = Arc::clone(&dispatch_batch);
    let registration = generation
        .group
        .register_effect(move || async move {
            match target {
                EffectDispatchTarget::Actor {
                    commands,
                    next_barrier,
                } => {
                    let (reply, response) = oneshot::channel();
                    commands
                        .send(actor::ActorCommand::RunEffect {
                            instance,
                            token,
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
                        events
                            .send(ChildStart::EffectClaim {
                                token,
                                dispatch_batch: Arc::clone(&cleanup_batch),
                                outcome,
                            })
                            .map_err(|_| {
                                ChildApplyError("child Effect bridge is unavailable".into())
                            })?;
                    } else {
                        external_events
                            .send(ChildExternalClaim {
                                child: instance,
                                token,
                                dispatch_batch: Arc::clone(&cleanup_batch),
                                outcome,
                            })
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
    dispatch_batch.register();
    state.effect_callbacks.insert(
        token,
        GuestEffectHandle {
            owner: GuestResourceOwner::Foreign(instance),
            callback,
            children: Vec::new(),
            compound,
            registration: Some(registration),
            dispatch_batch,
        },
    );
    Ok(token)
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
    if let std::collections::btree_map::Entry::Vacant(entry) =
        state.root_effect_groups.entry(handle)
    {
        let group = context
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
        entry.insert(group);
    }
    state.next_effect = state
        .next_effect
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("effect token overflow"))?;
    let token = state.next_effect;
    let registration = state.root_effect_groups[&handle]
        .register_effect(|| async { Ok::<(), ChildApplyError>(()) })
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    let dispatch_batch = Arc::new(EffectDispatchBatch::default());
    dispatch_batch.register();
    state.effect_callbacks.insert(
        token,
        GuestEffectHandle {
            owner: GuestResourceOwner::Context(handle),
            callback: None,
            children: Vec::new(),
            compound: true,
            registration: Some(registration),
            dispatch_batch,
        },
    );
    Ok(token)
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
    state
        .borrow_mut::<DomainState>()
        .effect_callbacks
        .get_mut(&token)
        .and_then(|handle| handle.children.pop())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("effect child is absent"))
}

#[op2(fast)]
fn op_effect_finish(state: &mut OpState, token: u32) -> bool {
    state
        .borrow_mut::<DomainState>()
        .effect_callbacks
        .remove(&token)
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
    if !handle.compound {
        state.effect_callbacks.remove(&token);
    }
    Ok(callback)
}

#[op2]
fn op_record_effect_outcomes(state: &mut OpState, #[serde] outcomes: Vec<GuestEffectOutcome>) {
    state.borrow_mut::<DomainState>().effect_outcomes = Some(outcomes);
}

#[op2(fast)]
fn op_context_new(state: &mut OpState) -> u32 {
    let started = Instant::now();
    let context = Context::new();
    let state = state.borrow_mut::<DomainState>();
    state.next_runtime = state
        .next_runtime
        .checked_add(1)
        .expect("runtime id overflow");
    let runtime = state.next_runtime;
    state.created_runtimes += 1;
    state.runtime_owners.insert(runtime, state.active_instance);
    let root_id = context.runtime_snapshot().fibers()[0].id().clone();
    let root_projection = state.root_projection_for(&root_id);
    let handle = state.insert_handle(runtime, context, root_projection);
    state.peak_live_runtimes = state.peak_live_runtimes.max(state.runtime_handles.len());
    state.runtime_create_us.push(elapsed_us(started));
    handle
}

#[op2(fast)]
fn op_context_derive(
    state: &mut OpState,
    handle: u32,
    #[string] kind: String,
    #[string] label: String,
) -> u32 {
    let started = Instant::now();
    let state = state.borrow_mut::<DomainState>();
    let Some(parent) = state.handles.get(&handle) else {
        return 0;
    };
    let runtime = parent.runtime;
    let root_projection = parent.root_projection;
    let context = match kind.as_str() {
        "isolate" => parent.context.with_isolated_service(&label),
        // `extend` changes JavaScript view metadata only. A language-neutral
        // while projecting explicit core Scope ancestry for listener routing.
        // The JavaScript filter remains an opaque guest value and never
        // selects listeners in the executor.
        "extend" => parent.context.with_child_scope(),
        // A language-neutral arbitrary intercept seam does not yet exist, so
        // `intercept` remains an explicitly recorded deviation rather than a
        // shadow core table.
        "intercept" => parent.context.clone(),
        _ => return 0,
    };
    let derived = state.insert_handle(runtime, context, root_projection);
    state
        .bridge_ns
        .push(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
    derived
}

#[op2(fast)]
fn op_context_root_dispose(state: &mut OpState, handle: u32) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(runtime) = state.handles.get(&handle).map(|record| record.runtime) else {
        return false;
    };
    // Actor-owned explicit Context runtimes remain generation capabilities
    // until the Rust owner closes; standalone fixture runtimes have no owner
    // and can be reclaimed immediately at terminal root disposal.
    if state
        .runtime_owners
        .get(&runtime)
        .is_some_and(Option::is_none)
    {
        state.release_runtime(runtime);
    } else {
        // The generation capability remains observable until its Rust owner
        // closes, but terminal Context-owned registrations stop immediately.
        state.remove_runtime_events(runtime);
        state.root_effect_groups.remove(&handle);
    }
    state.consumed_next_tokens.retain(|_, owner| *owner != 0);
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
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_timer_ownership_install")?;
    let domain = state.borrow_mut::<DomainState>();
    if domain.timer_ownership_retirement.is_some() || domain.node_timer_inventory.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "timer ownership callbacks already installed",
        ));
    }
    domain.timer_ownership_retirement = Some(retire);
    domain.node_timer_inventory = Some(inventory);
    domain.timer_owner_count = Some(0);
    Ok(())
}

#[op2(fast)]
fn op_timer_owner_count(state: &mut OpState, #[smi] owners: u32, cancelled: bool) {
    let domain = state.borrow_mut::<DomainState>();
    domain.timer_owner_count = Some(owners as usize);
    domain.cancelled_environment_timers += usize::from(cancelled);
}

#[cfg(test)]
pub(crate) async fn retire_node_environment(runtime: &mut JsRuntime) -> Result<()> {
    retire_environment(runtime, true).await
}

pub(crate) async fn retire_environment(
    runtime: &mut JsRuntime,
    guest_available: bool,
) -> Result<()> {
    // A terminated guest cannot release a response body through its JS stream.
    // Close native Fetch resources before taking the terminal resource ledger.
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

    let retire_timers = runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .timer_ownership_retirement
        .take();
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
            // Pending descriptor Ops are driven by this event loop. Cancel
            // their native I/O and let isolate destruction drop the leases.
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
struct RetiredChildProjections {
    children: Vec<String>,
    registry_identities: Vec<u32>,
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

fn fiber_state_index(state: FiberState) -> u8 {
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
fn op_foreign_context_fiber_uid(state: &mut OpState, #[bigint] instance: u64) -> u32 {
    foreign_context_fiber_uid(state, instance)
}

fn foreign_context_fiber_uid(state: &mut OpState, instance: u64) -> u32 {
    let fiber = {
        let state = state.borrow::<DomainState>();
        if let Some(record) = state.pending_child_records.get(&instance) {
            if cordis_core::__internal::foreign_dispose_claimed(&record.handle) {
                return 0;
            }
            record.handle.id()
        } else if let Some(record) = state.child_records.get(&instance) {
            if record.context.dispose_claimed() {
                return 0;
            }
            record.context.lifecycle_id()
        } else {
            let Some(record) = state.foreign_contexts.get(&instance) else {
                return 0;
            };
            let Ok(fiber) = record.context.fiber_projection() else {
                return 0;
            };
            fiber.fiber_id().clone()
        }
    };
    let existing = state
        .borrow::<DomainState>()
        .fiber_projections
        .get(&fiber)
        .copied();
    existing.unwrap_or_else(|| {
        state
            .borrow_mut::<DomainState>()
            .fiber_projection_for(&fiber)
    })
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
    crate::permissions::check_sandbox_permission(state, "service:provide")?;
    let projection_count = entries.len();
    let state = state.borrow_mut::<DomainState>();
    let context = &state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?
        .context;
    let token = state
        .next_mixin
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("mixin token overflow"))?;
    let registration = match context.register_mixin(source, entries) {
        Ok(registration) => registration,
        Err(ForeignMixinError::TargetOccupied { target }) => {
            return Ok(ForeignMixinRegisterOutcome {
                token: 0,
                conflict: Some(target),
            });
        }
        Err(error) => return Err(deno_error::JsErrorBox::type_error(error.to_string())),
    };
    state.next_mixin = token;
    state
        .foreign_mixin_registrations
        .insert(token, (instance, projection_count, registration));
    Ok(ForeignMixinRegisterOutcome {
        token,
        conflict: None,
    })
}

#[op2(fast)]
fn op_context_mixin_remove(
    state: &mut OpState,
    #[bigint] instance: u64,
    token: u32,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_permission(state, "service:provide")?;
    let registration = state
        .borrow_mut::<DomainState>()
        .foreign_mixin_registrations
        .remove(&token);
    Ok(match registration {
        Some((owner, _, registration)) if owner == instance => registration.dispose(),
        Some(registration) => {
            state
                .borrow_mut::<DomainState>()
                .foreign_mixin_registrations
                .insert(token, registration);
            false
        }
        None => false,
    })
}

#[op2]
#[serde]
fn op_context_mixin_resolve(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] target: String,
    for_write: bool,
) -> Result<Option<ForeignMixinProjection>, deno_error::JsErrorBox> {
    if for_write {
        crate::permissions::check_sandbox_any_permission(
            state,
            &["service:call", "service:provide"],
        )?;
    } else {
        crate::permissions::check_sandbox_permission(state, "service:call")?;
    }
    let Some(context) = state
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .map(|entry| entry.context.clone())
    else {
        return Ok(None);
    };
    Ok(context
        .resolve_mixin(&target)
        .ok()
        .flatten()
        .map(|mixin| ForeignMixinProjection {
            source: mixin.source().to_owned(),
            key: mixin.key().to_owned(),
        }))
}

#[op2]
fn op_function_plugin_effect_set(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[scoped] effect: v8::Global<v8::Function>,
) -> bool {
    let effects = &mut state.borrow_mut::<DomainState>().function_plugin_effects;
    if effects.contains_key(&instance) {
        return false;
    }
    effects.insert(instance, effect);
    true
}

#[op2(fast)]
fn op_function_plugin_effect_has(state: &mut OpState, #[bigint] instance: u64) -> bool {
    state
        .borrow::<DomainState>()
        .function_plugin_effects
        .contains_key(&instance)
}

#[op2]
fn op_function_plugin_effect_take(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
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
) {
    state
        .borrow_mut::<DomainState>()
        .prepared_config_values
        .insert(prepared, value);
}

#[op2]
fn op_prepared_config_get(
    state: &mut OpState,
    #[bigint] prepared: u64,
) -> Result<v8::Global<v8::Value>, deno_error::JsErrorBox> {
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
        op_function_plugin_effect_set,
        op_function_plugin_effect_has,
        op_function_plugin_effect_take,
        op_prepared_config_set,
        op_prepared_config_get,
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
        op_host_exception_observe,
        crate::permissions::op_cordis_fs_read_text,
        crate::permissions::op_cordis_fs_write_text,
        crate::permissions::op_cordis_env_get,
        crate::permissions::op_cordis_net_check_connect
    ],
    state = |state| state.put(DomainState::default()),
);

#[cfg(feature = "test-support")]
#[op2(fast)]
fn op_test_child_realm_count(state: &mut OpState) -> u32 {
    state
        .borrow::<DomainState>()
        .child_realms
        .len()
        .try_into()
        .unwrap()
}

#[cfg(feature = "test-support")]
#[op2(fast)]
fn op_test_abandon_event_session(state: &mut OpState, session: u32) -> bool {
    state
        .borrow_mut::<DomainState>()
        .dispatch_sessions
        .remove(&session)
        .is_some()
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
    ],
);

#[cfg(unix)]
#[path = "node_stat.rs"]
mod node_stat;

#[cfg(unix)]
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

fn domain_extensions() -> Vec<deno_core::Extension> {
    #[cfg(feature = "test-support")]
    {
        vec![
            cordis_js_exact_domain::init(),
            cordis_js_exact_test_support::init(),
            cordis_core_bridge::init(),
        ]
    }
    #[cfg(not(feature = "test-support"))]
    {
        vec![
            cordis_js_exact_domain::init(),
            cordis_core_bridge::init(),
        ]
    }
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
    isolate.load_side_es_module_from_code(specifier, source).await
}

pub(crate) fn host_facade_evaluations(runtime: &mut JsRuntime) -> usize {
    runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .host_facade_evaluations
}

pub(crate) fn portable_event_waterfalls(runtime: &mut JsRuntime) -> usize {
    runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .portable_event_waterfalls
        .len()
}

pub(crate) fn install_foreign_context(
    runtime: &mut JsRuntime,
    instance: u64,
    context: ForeignContext,
    fiber: ForeignFiberProjection,
) {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    let root_projection = domain.root_projection_for(fiber.root_fiber_id());
    let previous = domain.insert_foreign_context(instance, context, fiber, root_projection);
    assert!(previous.is_none(), "foreign Context instance collision");
}

pub(crate) fn remove_foreign_context(runtime: &mut JsRuntime, instance: u64) {
    if runtime
        .op_state()
        .borrow()
        .borrow::<DomainState>()
        .timer_ownership_retirement
        .is_some()
    {
        let _ = runtime.execute_script(
            "cordis:retire-instance-timers",
            format!("globalThis.__cordisTimerOwnership.retire({instance}n)"),
        );
    }
    remove_foreign_context_resources(runtime, instance);
}

pub(crate) fn remove_foreign_context_resources(runtime: &mut JsRuntime, instance: u64) {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    domain.retire_foreign_instance_resources(instance);
}

pub(crate) fn function_plugin_resources(
    runtime: &mut JsRuntime,
) -> (usize, usize, usize, usize, usize, usize) {
    let state = runtime.op_state();
    let state = state.borrow();
    let domain = state.borrow::<DomainState>();
    (
        domain.function_plugin_effects.len(),
        domain.foreign_contexts.len(),
        domain.service_values.len(),
        domain
            .foreign_mixin_registrations
            .values()
            .map(|(_, count, _)| count)
            .sum(),
        domain.portable_providers.len(),
        domain.portable_event_callbacks.len(),
    )
}

pub(crate) fn portable_capability_actor_resources(
    runtime: &mut JsRuntime,
) -> PortableCapabilityObservation {
    let state = runtime.op_state();
    let state = state.borrow();
    state
        .borrow::<DomainState>()
        .portable_capability_observation()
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
    state
        .borrow::<DomainState>()
        .effect_callbacks
        .values()
        .map(|handle| handle.children.len())
        .sum()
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

fn take_effect_outcomes(runtime: &mut JsRuntime) -> Option<Vec<GuestEffectOutcome>> {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .effect_outcomes
        .take()
}

pub(crate) fn take_portable_provider_outcome(
    runtime: &mut JsRuntime,
    invocation: u64,
) -> Option<Result<ValuePacket, PortableServiceFailure>> {
    runtime
        .op_state()
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .portable_provider_outcomes
        .remove(&invocation)
}

/// Run byte-identical R5 `context` and `modules` fixtures in one V8 domain.
pub async fn run_fixture_probe() -> Result<ProbeReport> {
    Ok(run_fixture_probe_inner().await?.0)
}

/// Run the direct fixture probe and return its synchronous bridge timings in nanoseconds.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub async fn run_fixture_probe_with_bridge_ns() -> Result<(ProbeReport, Vec<u64>)> {
    run_fixture_probe_inner().await
}

async fn run_fixture_probe_inner() -> Result<(ProbeReport, Vec<u64>)> {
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
        steady_rss_kib: linux_rss_kib(),
        sync_bridge_us: evaluation.bridge_ns.iter().map(|ns| ns / 1_000).collect(),
        async_bridge_us: None,
        interrupt_latency_us: None,
        cleanup_us: evaluation.cleanup_us,
    };
    Ok((
        ProbeReport {
            trace: evaluation.trace,
            counters: evaluation.counters,
            measurements,
        },
        evaluation.bridge_ns,
    ))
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

pub(crate) fn compatibility_node_worker(
    host_modules: BTreeMap<String, ModuleSpecifier>,
) -> (deno_runtime::worker::MainWorker, node_host::PackageResolver) {
    use deno_runtime::worker::{MainWorker, WorkerOptions, WorkerServiceOptions};
    let main_module = ModuleSpecifier::parse("cordis:compatibility-domain")
        .expect("compatibility domain main module is a URL");
    let mut options = WorkerOptions::default();
    let mut args = std::env::args_os().map(|arg| arg.to_string_lossy().into_owned());
    options.bootstrap.argv0 = args.next();
    options.bootstrap.args = args.collect();
    options.bootstrap.has_node_modules_dir = true;
    options.extensions.extend(domain_extensions());
    options
        .extensions
        .retain(|extension| extension.name != "cordis_core_bridge");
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
    (worker, package_resolver)
}

#[path = "dsh_pty.rs"]
mod dsh_pty;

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

pub(crate) async fn evaluate_selected_fixture(
    runtime: &mut JsRuntime,
    nonce: u64,
) -> Result<FixtureEvaluation> {
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let context_specifier = ModuleSpecifier::from_file_path(fixture_root.join("context.mjs"))
        .map_err(|_| anyhow::anyhow!("context fixture path is not a file URL"))?;
    let modules_specifier = ModuleSpecifier::from_file_path(fixture_root.join("modules.mjs"))
        .map_err(|_| anyhow::anyhow!("modules fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-exact-probe-{nonce}.mjs"))?;
    let source = format!(
        "import {{ run as context }} from {};\nimport {{ run as modules }} from {};\nglobalThis.__cordisOps.op_record_trace({{ context: await context(), modules: await modules() }});\n",
        serde_json::to_string(context_specifier.as_str())?,
        serde_json::to_string(modules_specifier.as_str())?,
    );

    let evaluation_started = Instant::now();
    let module = runtime
        .load_side_es_module_from_code(&main_specifier, source)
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

/// Execute one byte-pinned R5 public-surface scenario in a fresh Compatibility Domain.
///
/// This is deliberately scenario-granular so the full-public-surface differential can
/// report every open group instead of stopping at the first missing export.
pub async fn run_r5_public_scenario(name: &str) -> Result<Value> {
    run_r5_public_scenario_inner(name, false).await
}

/// Observe ownership before terminal disposal. This proves that an
/// executor-local root projection cannot be invisible while its core Context
/// handle remains live.
#[doc(hidden)]
pub async fn probe_live_root_resource_ledger() -> Result<Value> {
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
        state.borrow::<DomainState>().terminal_ledger(),
    )?)
}

#[doc(hidden)]
pub async fn run_r5_public_scenario_with_injected_loader_leak(name: &str) -> Result<Value> {
    run_r5_public_scenario_inner(name, true).await
}

async fn run_r5_public_scenario_inner(name: &str, inject_loader_leak: bool) -> Result<Value> {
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
        "import {{ run }} from {};\nglobalThis.__cordisOps.op_record_trace(await run());\n",
        serde_json::to_string(fixture_specifier.as_str())?,
    );
    let mut runtime = compatibility_runtime();
    let module = runtime
        .load_side_es_module_from_code(&main_specifier, source)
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
}

pub(crate) async fn evaluate_module_identity_fixture(
    runtime: &mut JsRuntime,
    nonce: u64,
    fail: bool,
) -> Result<FixtureEvaluation> {
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let identity_specifier =
        ModuleSpecifier::from_file_path(fixture_root.join("module-identity.mjs"))
            .map_err(|_| anyhow::anyhow!("module identity fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-module-identity-{nonce}.mjs"))?;
    let source = format!(
        "import {{ run, runFailure }} from {};\nglobalThis.__cordisOps.op_record_trace(await {}());\n",
        serde_json::to_string(identity_specifier.as_str())?,
        if fail { "runFailure" } else { "run" },
    );

    let evaluation_started = Instant::now();
    let module = runtime
        .load_side_es_module_from_code(&main_specifier, source)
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
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios");
    let fixture_specifier = ModuleSpecifier::from_file_path(fixture_root.join("tla-dynamic.mjs"))
        .map_err(|_| anyhow::anyhow!("TLA fixture path is not a file URL"))?;
    let main_specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-js-tla-dynamic-{nonce}.mjs"))?;
    let function = if deny { "runDenied" } else { "runAllowed" };
    let source = format!(
        "import {{ {function} }} from {};\nglobalThis.__cordisOps.op_record_trace(await {function}());\n",
        serde_json::to_string(fixture_specifier.as_str())?,
    );

    let evaluation_started = Instant::now();
    let module = runtime
        .load_side_es_module_from_code(&main_specifier, source)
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
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    let trace = domain
        .trace
        .take()
        .context("fixture did not publish a trace")?;
    let terminal_ledger = domain.terminal_ledger();
    domain.release_unowned_runtimes();
    let counters = domain.counters();
    let evaluation = FixtureEvaluation {
        trace,
        counters,
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len() + domain.portable_event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len()
            + domain.portable_event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len() + domain.portable_event_next.len(),
        terminal_ledger,
        module_evaluation_us,
        runtime_create_us: std::mem::take(&mut domain.runtime_create_us),
        bridge_ns: std::mem::take(&mut domain.bridge_ns),
        cleanup_us: std::mem::take(&mut domain.cleanup_us),
    };
    Ok(evaluation)
}

fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn linux_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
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

    #[tokio::test(flavor = "current_thread")]
    async fn default_cordis_module_omits_the_dispatch_abandonment_control() {
        let mut runtime = compatibility_runtime();
        let specifier = ModuleSpecifier::parse("cordis:default-surface-test").unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &specifier,
                r#"import * as cordis from 'cordis'
import * as host from 'cordis:host'
if ('abandonOnceOutcomeForTest' in cordis || 'abandonOnceOutcomeForTest' in host ||
    'op_test_abandon_event_session' in globalThis.__cordisOps) {
  throw new Error('dispatch abandonment control leaked into the default profile')
}"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime.run_event_loop(Default::default()).await.unwrap();
        evaluated.await.unwrap();
    }
}
