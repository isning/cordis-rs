//! Disposable V8 compatibility-domain proof for `cordis-js-4rc13-exact`.
//!
//! This crate deliberately implements only selected prototype fixture slices.
//! It is not the exact profile: the committed deviation matrix is the authority
//! for unimplemented rows.

use anyhow::{Context as _, Result};
use cordis_core::__internal::{
    ForeignRegistryIdentity, PortableAdmittedCall, PortableCallEnvelope, PortableCallReservation,
    PortableCapabilityEndpoint, PortableCapabilityEnvelope, PortableCapabilityError,
    PortableCapabilityOwned, PortableCapabilityRef, PortableCapabilitySnapshot,
    PortableStreamReceiver, PortableStreamSender, RetainedSpawnOutcome, capture_foreign_context,
    detach_completion, foreign_registry_identity_referenced, fresh_foreign_registry_identity,
    replace_foreign_registry_alias, replace_foreign_registry_identity,
    resolve_foreign_registry_identity, spawn_prepared_retaining_initial_failure,
};
use cordis_core::effect_group::{EffectGroup, EffectGroupRegistration, EffectGroupStrategy};
use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    ListenerRegistrationError, ListenerRegistrationId, Next, PortableAroundFailure,
    PortableEventContract, PortableEventFailure, PortableNext, PortableNextError, around,
    responder,
};
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServicePublication, ExecutorLocalSetError, ExecutorLocalValue, PortableContract,
    PortableExecutionDomain, PortableFailureReceipt, PortableServiceEndpoint, PortableServiceError,
    PortableServiceFailure, PortableServiceFuture, PortableServiceRef, PortableValueNode,
    ServiceName, ValuePacket,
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
    ForeignPortableWaterfallTail, PluginExecutor, PortableEventDispatchError,
    PortableWaterfallSuspensionError,
};
use deno_core::error::ModuleLoaderError;
use deno_core::{
    FsModuleLoader, JsRuntime, ModuleLoadOptions, ModuleLoadReferrer, ModuleLoadResponse,
    ModuleLoader, ModuleSource, ModuleSourceCode, ModuleSpecifier, ModuleType, OpState,
    ResolutionKind, RuntimeOptions, extension, op2, resolve_import, v8,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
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

mod actor;
#[cfg(feature = "dsh-host")]
#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
mod bun_runtime;
#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
pub use bun_runtime::BunRuntime;
mod dsh_web;
#[cfg(target_os = "linux")]
mod native_descriptors;
mod node_host;
mod package_graph;

pub use actor::{
    V8EnvironmentProfile, V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge,
    V8PackageConfigScopeBinding, V8PackageConfigSourceAdapter, V8PackageModulePlugin,
};
#[cfg(feature = "dsh-host")]
pub use dsh_web::{DshWebComposition, DshWebRow};
pub use package_graph::{
    HostExternal, PackageGraphError, PackageGraphPhase, PackageInput, PreparedPackageGraph,
};

pub use actor::{
    V8ActorBarrier, V8ActorError, V8ActorEvent, V8ActorExecutor, V8ActorPhase, V8ActorSnapshot,
    V8ActorTerminal, V8CompatibilityDomainId, V8ComponentShape, V8ConfigScenario,
    V8DiagnosticLocation, V8GuestConfig, V8HostDiagnostic, V8IteratorEffectMode,
    V8PreparedDefinition, V8PromiseEffectMode, V8SourceMapStatus,
};

const HOST_SPECIFIER: &str = "cordis:host";
const PUBLIC_SPECIFIER: &str = "cordis:public";
const PUBLIC_SOURCE: &str = include_str!("public.js");
const PORTABLE_SPECIFIER: &str = "cordis:internal-portable";
const PORTABLE_SOURCE: &str = include_str!("portable.js");
const HOST_SOURCE: &str = include_str!("host.js");

fn host_source() -> std::borrow::Cow<'static, str> {
    #[cfg(feature = "test-support")]
    {
        std::borrow::Cow::Owned(HOST_SOURCE.replace(
            "/* cordis-test-support:waterfall-second-resume */",
            r#"if (globalThis.__cordisTestDoubleWaterfallResume === true) {
    const second = await ops.op_context_portable_event_waterfall_resume(suspended.suspension, outcome)
    ops.op_record_trace({ portableEventSecondResume: second })
  }"#,
        ) + r#"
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
"#)
    }
    #[cfg(not(feature = "test-support"))]
    std::borrow::Cow::Owned(
        HOST_SOURCE.replace("/* cordis-test-support:waterfall-second-resume */", ""),
    )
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

#[allow(
    clippy::disallowed_types,
    reason = "Serializes access to a stream receiver across async receive operations."
)]
type PortableStreamReceiverLock = tokio::sync::Mutex<PortableStreamReceiver>;

struct PortableCapabilityReceiverRecord {
    instance: u64,
    pair: u64,
    receiver: Arc<PortableStreamReceiverLock>,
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
pub(crate) struct PortableCapabilityOwnerProjection {
    handle: u32,
    descriptor: PortableContractProjection,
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
            domain: PortableExecutionDomain::serialized(),
            next: AtomicU64::new(0),
            state: Mutex::new(PortableInvocationRegistryState::default()),
            snapshot,
        }
    }

    fn begin(&self) -> (u64, Arc<PortableInvocationCompletion>) {
        let invocation = self
            .next
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .expect("portable invocation identity overflow");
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
        // Core runs these invocations on its multithreaded completion runtime.
        // A cancelled invocation still joins the actor, whose nested callbacks
        // also need completion workers. Let Tokio hand this worker's tasks off
        // before waiting so concurrent cancellations cannot starve those callbacks.
        tokio::task::block_in_place(|| {
            let mut state = self.completion.state.lock();
            while !state.finished {
                self.completion.ready.wait(&mut state);
            }
        });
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
}

/// Explicit generated-JavaScript projection of one portable contract.
///
/// This boundary is deliberately separate from the opaque exact-JavaScript
/// Service lane. It carries the complete binary contract identity into Core.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableContractProjection {
    service: String,
    namespace: String,
    package: String,
    interface: String,
    version: String,
    schema_sha256: Vec<u8>,
}

impl PortableContractProjection {
    fn from_capability(contract: &PortableContract) -> Self {
        Self {
            service: "cordis.portable.capability".into(),
            namespace: contract.namespace().into(),
            package: contract.package().into(),
            interface: contract.interface().into(),
            version: contract.version().into(),
            schema_sha256: contract.schema_sha256().to_vec(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortableEventContractProjection {
    event: String,
    args: PortablePacketContractProjection,
    output: PortablePacketContractProjection,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortablePacketContractProjection {
    namespace: String,
    package: String,
    interface: String,
    version: String,
    schema_sha256: Vec<u8>,
}

impl PortablePacketContractProjection {
    fn into_core(self) -> Result<PortableContract, deno_error::JsErrorBox> {
        let schema_sha256: [u8; 32] = self.schema_sha256.try_into().map_err(|_| {
            deno_error::JsErrorBox::type_error(
                "portable Event schemaSha256 must contain exactly 32 bytes",
            )
        })?;
        PortableContract::new(
            self.namespace,
            self.package,
            self.interface,
            self.version,
            schema_sha256,
        )
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))
    }
}

impl PortableEventContractProjection {
    fn into_core(self) -> Result<PortableEventContract, deno_error::JsErrorBox> {
        PortableEventContract::new(self.event, self.args.into_core()?, self.output.into_core()?)
            .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))
    }
}

impl PortableContractProjection {
    fn into_core(self) -> Result<(ServiceName, PortableContract), deno_error::JsErrorBox> {
        let schema_sha256: [u8; 32] = self.schema_sha256.try_into().map_err(|_| {
            deno_error::JsErrorBox::type_error(
                "portable contract schemaSha256 must contain exactly 32 bytes",
            )
        })?;
        let contract = PortableContract::new(
            self.namespace,
            self.package,
            self.interface,
            self.version,
            schema_sha256,
        )
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))?;
        Ok((ServiceName::new(self.service), contract))
    }
}

/// Non-JSON V8 projection of the portable packet vocabulary.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
enum PortableNodeProjection {
    Unit,
    Boolean(bool),
    Signed(String),
    Unsigned(String),
    Float64(f64),
    Text(String),
    Bytes(Vec<u8>),
    Sequence(Vec<u32>),
    Fields(Vec<(String, u32)>),
    Variant(String, Option<u32>),
}

impl TryFrom<PortableNodeProjection> for PortableValueNode {
    type Error = deno_error::JsErrorBox;

    fn try_from(node: PortableNodeProjection) -> Result<Self, Self::Error> {
        Ok(match node {
            PortableNodeProjection::Unit => Self::Unit,
            PortableNodeProjection::Boolean(value) => Self::Boolean(value),
            PortableNodeProjection::Signed(value) => Self::Signed(value.parse().map_err(|_| {
                deno_error::JsErrorBox::type_error("portable signed value is not an i64")
            })?),
            PortableNodeProjection::Unsigned(value) => {
                Self::Unsigned(value.parse().map_err(|_| {
                    deno_error::JsErrorBox::type_error("portable unsigned value is not a u64")
                })?)
            }
            PortableNodeProjection::Float64(value) => Self::Float64(value),
            PortableNodeProjection::Text(value) => Self::Text(value),
            PortableNodeProjection::Bytes(value) => Self::Bytes(value),
            PortableNodeProjection::Sequence(value) => Self::Sequence(value),
            PortableNodeProjection::Fields(value) => Self::Fields(value),
            PortableNodeProjection::Variant(case, value) => Self::Variant(case, value),
        })
    }
}

impl TryFrom<PortableValueNode> for PortableNodeProjection {
    type Error = deno_error::JsErrorBox;

    fn try_from(node: PortableValueNode) -> Result<Self, Self::Error> {
        Ok(match node {
            PortableValueNode::Unit => Self::Unit,
            PortableValueNode::Boolean(value) => Self::Boolean(value),
            PortableValueNode::Signed(value) => Self::Signed(value.to_string()),
            PortableValueNode::Unsigned(value) => Self::Unsigned(value.to_string()),
            PortableValueNode::Float64(value) => Self::Float64(value),
            PortableValueNode::Text(value) => Self::Text(value),
            PortableValueNode::Bytes(value) => Self::Bytes(value),
            PortableValueNode::Sequence(value) => Self::Sequence(value),
            PortableValueNode::Fields(value) => Self::Fields(value),
            PortableValueNode::Variant(case, value) => Self::Variant(case, value),
            _ => {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable response contains an unsupported node kind",
                ));
            }
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortablePacketProjection {
    root: u32,
    nodes: Vec<PortableNodeProjection>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableErrorProjection {
    kind: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<String>,
}

impl From<PortableCapabilityError> for PortableErrorProjection {
    fn from(error: PortableCapabilityError) -> Self {
        let message = error.to_string();
        let (kind, code, diagnostic) = match error {
            PortableCapabilityError::StaleGeneration => ("staleGeneration", None, None),
            PortableCapabilityError::StaleOccurrence => ("staleOccurrence", None, None),
            PortableCapabilityError::ContractMismatch => ("contractMismatch", None, None),
            PortableCapabilityError::DuplicateOwnedClaim => ("duplicateOwnedClaim", None, None),
            PortableCapabilityError::MissingOwnedClaim => ("missingOwnedClaim", None, None),
            PortableCapabilityError::ForeignRuntime => ("foreignRuntime", None, None),
            PortableCapabilityError::InvalidPacket(error) => {
                ("invalidPacket", None, Some(error.to_string()))
            }
            PortableCapabilityError::Provider(failure) => {
                ("provider", Some(failure.code), Some(failure.message))
            }
            PortableCapabilityError::ProviderPanicked { diagnostic } => {
                ("providerPanicked", None, Some(diagnostic))
            }
            PortableCapabilityError::StreamClosed => ("streamClosed", None, None),
            PortableCapabilityError::CreditOverflow => ("creditOverflow", None, None),
            PortableCapabilityError::IdentityExhausted => ("identityExhausted", None, None),
            PortableCapabilityError::TransferExhausted => ("transferExhausted", None, None),
            PortableCapabilityError::Cleanup { failure } => {
                ("cleanup", None, Some(failure.to_string()))
            }
            _ => ("unknown", None, None),
        };
        Self {
            kind,
            message,
            service: None,
            code,
            diagnostic,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableCapabilityHandleProjection {
    Ok { handle: u32 },
    Error { error: PortableErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableCapabilityInvokeProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableErrorProjection,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableFailureReceiptProjection {
    invocation: String,
    provider: Option<String>,
    reference: Option<String>,
}

impl From<PortableFailureReceipt> for PortableFailureReceiptProjection {
    fn from(receipt: PortableFailureReceipt) -> Self {
        Self {
            invocation: receipt.invocation.to_string(),
            provider: receipt.provider.map(|value| value.to_string()),
            reference: receipt.reference.map(|value| value.to_string()),
        }
    }
}

impl TryFrom<PortableFailureReceiptProjection> for PortableFailureReceipt {
    type Error = deno_error::JsErrorBox;

    fn try_from(receipt: PortableFailureReceiptProjection) -> Result<Self, Self::Error> {
        let parse = |field: &'static str, value: String| {
            value.parse::<u64>().map_err(|_| {
                deno_error::JsErrorBox::type_error(format!("invalid portable {field} receipt"))
            })
        };
        Ok(Self {
            invocation: parse("invocation", receipt.invocation)?,
            provider: receipt
                .provider
                .map(|value| parse("provider", value))
                .transpose()?,
            reference: receipt
                .reference
                .map(|value| parse("reference", value))
                .transpose()?,
        })
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableCapabilityStreamProjection {
    Ok { sender: u32, receiver: u32 },
    Error { error: PortableErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableCapabilityReceiveProjection {
    Item { packet: PortablePacketProjection },
    Closed,
    Error { error: PortableErrorProjection },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableCapabilitySnapshotProjection {
    resources: usize,
    operations: usize,
    streams: usize,
    stream_items: usize,
    stream_credits: usize,
    waiting_senders: usize,
    adapter_providers: usize,
}

impl PortableCapabilitySnapshotProjection {
    fn new(snapshot: PortableCapabilitySnapshot, adapter_providers: usize) -> Self {
        Self {
            resources: snapshot.resources,
            operations: snapshot.operations,
            streams: snapshot.streams,
            stream_items: snapshot.stream_items,
            stream_credits: snapshot.stream_credits,
            waiting_senders: snapshot.waiting_senders,
            adapter_providers,
        }
    }
}

impl From<PortableServiceError> for PortableErrorProjection {
    fn from(error: PortableServiceError) -> Self {
        let message = error.to_string();
        match error {
            PortableServiceError::ExecutionDomainUnbound => Self {
                kind: "executionDomainUnbound",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
            PortableServiceError::StaleGeneration => Self {
                kind: "staleGeneration",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
            PortableServiceError::Unavailable { service } => Self {
                kind: "unavailable",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::ContractMismatch { service } => Self {
                kind: "contractMismatch",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::DuplicatePublication { service } => Self {
                kind: "duplicatePublication",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::StaleOccurrence { service } => Self {
                kind: "staleOccurrence",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::InvalidPacket(error) => Self {
                kind: "invalidPacket",
                message,
                service: None,
                code: None,
                diagnostic: Some(error.to_string()),
            },
            PortableServiceError::Provider(failure) => Self {
                kind: "provider",
                message: failure.message,
                service: None,
                code: Some(failure.code),
                diagnostic: None,
            },
            PortableServiceError::ProviderPanicked { diagnostic } => Self {
                kind: "providerPanicked",
                message,
                service: None,
                code: None,
                diagnostic: Some(diagnostic),
            },
            PortableServiceError::ExecutionDomainReentryUnsupported { service } => Self {
                kind: "executionDomainReentryUnsupported",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            _ => Self {
                kind: "unknown",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableResolveProjection {
    Ok { reference: u32 },
    Error { error: PortableErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableInvokeProjection {
    Cancelled,
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableErrorProjection,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableCallProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableErrorProjection,
        committed: bool,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableProvideProjection {
    Ok,
    Error { error: PortableErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableEventQueryProjection {
    Miss,
    Answer { packet: PortablePacketProjection },
    Error { error: PortableEventErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableEventWaterfallProjection {
    Tail {
        suspension: u32,
        packet: PortablePacketProjection,
    },
    Complete {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableEventErrorProjection,
    },
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableWaterfallTailOutcomeProjection {
    Ok { packet: PortablePacketProjection },
    Error { code: String, message: String },
    Next { receipt: u32 },
    Panic { diagnostic: String },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableEventRegistrationProjection {
    Ok { registration: u32 },
    Error { error: PortableEventErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableEventNextProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableEventErrorProjection,
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<u32>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PortableEventErrorProjection {
    kind: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    diagnostic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<u32>,
}

impl PortableEventErrorProjection {
    fn stale() -> Self {
        Self {
            kind: "staleGeneration",
            message: "foreign handle generation is stale".into(),
            code: None,
            diagnostic: "the issuing plugin generation no longer admits Event operations".into(),
            receipt: None,
        }
    }
}

impl From<PortableEventDispatchError> for PortableEventErrorProjection {
    fn from(error: PortableEventDispatchError) -> Self {
        match error {
            PortableEventDispatchError::StaleGeneration => Self::stale(),
            PortableEventDispatchError::Dispatch(error) => {
                let message = error.to_string();
                match error {
                    DispatchError::EventContractMismatch { .. }
                    | DispatchError::RuntimeEventContractMismatch { .. } => Self {
                        kind: "contractMismatch",
                        diagnostic: message.clone(),
                        message,
                        code: None,
                        receipt: None,
                    },
                    DispatchError::InvalidPortablePacket { diagnostic } => Self {
                        kind: "invalidPacket",
                        message,
                        code: None,
                        diagnostic,
                        receipt: None,
                    },
                    DispatchError::Invocation(failure) => {
                        if let Some(domain) = failure.portable_failure() {
                            Self {
                                kind: if domain.code == "invalid-packet" {
                                    "invalidPacket"
                                } else {
                                    "listenerDomain"
                                },
                                message: domain.message.clone(),
                                code: Some(domain.code.clone()),
                                diagnostic: failure.diagnostic().into(),
                                receipt: None,
                            }
                        } else {
                            Self {
                                kind: match failure.kind() {
                                    InvocationFailureKind::Panic => "listenerPanic",
                                    InvocationFailureKind::ReturnedError => "dispatch",
                                    _ => "dispatch",
                                },
                                message,
                                code: None,
                                diagnostic: failure.diagnostic().into(),
                                receipt: None,
                            }
                        }
                    }
                    other => Self {
                        kind: "dispatch",
                        diagnostic: other.to_string(),
                        message,
                        code: None,
                        receipt: None,
                    },
                }
            }
            other => Self {
                kind: "dispatch",
                message: other.to_string(),
                code: None,
                diagnostic: other.to_string(),
                receipt: None,
            },
        }
    }
}

impl From<PortableWaterfallSuspensionError> for PortableEventErrorProjection {
    fn from(error: PortableWaterfallSuspensionError) -> Self {
        match error {
            PortableWaterfallSuspensionError::StaleGeneration => Self::stale(),
            PortableWaterfallSuspensionError::Dispatch(error) => {
                PortableEventDispatchError::Dispatch(error).into()
            }
            other => Self {
                kind: "adapter",
                message: other.to_string(),
                code: None,
                diagnostic: other.to_string(),
                receipt: None,
            },
        }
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

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PortableProviderOutcomeProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        code: String,
        message: String,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

impl TryFrom<PortablePacketProjection> for ValuePacket {
    type Error = deno_error::JsErrorBox;

    fn try_from(packet: PortablePacketProjection) -> Result<Self, Self::Error> {
        Ok(Self {
            root: packet.root,
            nodes: packet
                .nodes
                .into_iter()
                .map(PortableValueNode::try_from)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<ValuePacket> for PortablePacketProjection {
    type Error = deno_error::JsErrorBox;

    fn try_from(packet: ValuePacket) -> Result<Self, Self::Error> {
        Ok(Self {
            root: packet.root,
            nodes: packet
                .nodes
                .into_iter()
                .map(PortableNodeProjection::try_from)
                .collect::<Result<_, _>>()?,
        })
    }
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
    instance: u64,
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

struct ServiceValueRecord {
    instance: u64,
    value: v8::Global<v8::Value>,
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
            self.activated.store(true, Ordering::Release);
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
                .expect("child starter remains until activation");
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
    async fn invoke(&self, callback: u32) -> Result<Option<()>, GuestListenerFailure> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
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
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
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
    session: SyncDispatchSession<GuestDispatchFuture>,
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
    pending_invocations: BTreeMap<u32, GuestInvocationRequest>,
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
    root_service_publications: BTreeMap<u32, ExecutorLocalServicePublication>,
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
        domain.next_portable_stream_pair = domain
            .next_portable_stream_pair
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("portable stream pair overflow"))?;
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
        domain.next_portable_stream_pair = domain
            .next_portable_stream_pair
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("portable stream pair overflow"))?;
        domain.portable_capability_receivers.insert(
            handle,
            PortableCapabilityReceiverRecord {
                instance,
                pair: domain.next_portable_stream_pair,
                receiver: Arc::new(PortableStreamReceiverLock::new(receiver)),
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
}

impl Default for HostDiagnosticState {
    fn default() -> Self {
        Self {
            correlation: None,
            pending: Vec::new(),
            mapper: deno_core::SourceMapper::new(Rc::new(DiagnosticSourceMapLoader)),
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

fn service_contract() -> ExecutorLocalContract {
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
            .retain(|_, handle| handle.instance != child);
        self.child_effect_replies
            .retain(|_, (owner, _)| *owner != child);
        self.child_external_effect_pending
            .retain(|claim| claim.child != child);
        self.service_values
            .retain(|_, record| record.instance != child);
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
            self.service_values
                .retain(|_, record| !handles.contains(&(record.instance as u32)));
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
            self.retire_foreign_event_context(child);
            self.remove_portable_references(child);
            self.remove_portable_providers(child);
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
            self.retire_foreign_event_context(child);
            self.remove_portable_references(child);
            self.remove_portable_providers(child);
        }
    }

    fn remove_effect_generation(&mut self, instance: u64) {
        self.effect_generations.remove(&instance);
        self.effect_callbacks
            .retain(|_, handle| handle.instance != instance);
    }

    fn retire_foreign_event_context(&mut self, instance: u64) {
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
            .retain(|_, request| self.event_callbacks.contains_key(&request.callback()));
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
        .find(|context| context.root_projection == root_projection)
        .map(|context| context.context.replace_registry_alias(source, target))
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
fn op_foreign_context_mark_sync_failure(state: &mut OpState, #[bigint] instance: u64) {
    state
        .borrow_mut::<DomainState>()
        .effect_generations
        .get_mut(&instance)
        .expect("foreign Context is absent")
        .sync_activation_failure = true;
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
            instance,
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
            instance: u64::from(handle),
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

#[op2(fast)]
fn op_registry_identity_new(state: &mut OpState, root_projection: u32) -> u32 {
    let state = state.borrow_mut::<DomainState>();
    state.next_registry_identity = state
        .next_registry_identity
        .checked_add(1)
        .expect("Registry identity projection overflow");
    let projection = state.next_registry_identity;
    state.registry_identities.insert(
        projection,
        RegistryIdentityRecord {
            identity: fresh_foreign_registry_identity(),
            root_projection,
        },
    );
    projection
}

#[op2(fast)]
fn op_registry_identity_live(state: &mut OpState, registry_identity: u32) -> bool {
    let state = state.borrow::<DomainState>();
    state
        .child_records
        .values()
        .any(|child| child.registry_identity == registry_identity && child_is_live(child))
        || state.pending_child_records.values().any(|child| {
            child.registry_identity == registry_identity
                && child.handle.state() != FiberState::Disposed
        })
}

#[op2(fast)]
fn op_registry_identity_exists(state: &mut OpState, registry_identity: u32) -> bool {
    state
        .borrow::<DomainState>()
        .registry_identities
        .contains_key(&registry_identity)
}

#[op2(fast)]
fn op_registry_identity_resolve(
    state: &mut OpState,
    root_projection: u32,
    registry_identity: u32,
) -> u32 {
    let state = state.borrow::<DomainState>();
    let Some(record) = state.registry_identities.get(&registry_identity) else {
        return 0;
    };
    if record.root_projection != root_projection {
        return 0;
    }
    let Some(resolved) = resolve_registry_identity(state, root_projection, record.identity) else {
        return 0;
    };
    state
        .registry_identities
        .iter()
        .find_map(|(projection, record)| {
            (record.root_projection == root_projection && record.identity == resolved)
                .then_some(*projection)
        })
        .unwrap_or(0)
}

#[op2(fast)]
fn op_registry_identity_replace(
    state: &mut OpState,
    root_projection: u32,
    source_identity: u32,
    target_identity: u32,
) -> u32 {
    let state = state.borrow_mut::<DomainState>();
    let (source, target) = match (
        state.registry_identities.get(&source_identity),
        state.registry_identities.get(&target_identity),
    ) {
        (Some(source), Some(target))
            if source.root_projection == root_projection
                && target.root_projection == root_projection =>
        {
            (source.identity, target.identity)
        }
        _ => return 0,
    };
    let Some(resolved_source) = replace_registry_alias(state, root_projection, source, target)
    else {
        return 0;
    };
    let resolved_projection = state
        .registry_identities
        .iter()
        .find_map(|(projection, record)| {
            (record.root_projection == root_projection && record.identity == resolved_source)
                .then_some(*projection)
        })
        .unwrap_or(0);
    for child in state.child_records.values_mut() {
        if child.registry_identity == source_identity {
            child.registry_identity = target_identity;
        }
    }
    resolved_projection
}

#[op2(fast)]
fn op_registry_identity_release_if_empty(state: &mut OpState, registry_identity: u32) -> bool {
    let state = state.borrow_mut::<DomainState>();
    if state
        .child_records
        .values()
        .any(|child| child.registry_identity == registry_identity && child_is_live(child))
    {
        return false;
    }
    let Some(identity) = state.registry_identities.get(&registry_identity) else {
        return false;
    };
    if registry_identity_referenced(state, identity.root_projection, identity.identity) {
        return false;
    }
    state
        .registry_identities
        .remove(&registry_identity)
        .is_some()
}

#[op2(fast)]
fn op_registry_size(state: &mut OpState, root_projection: u32) -> u32 {
    let state = state.borrow::<DomainState>();
    state
        .registry_identities
        .iter()
        .filter(|(identity, record)| {
            record.root_projection == root_projection
                && state
                    .child_records
                    .values()
                    .any(|child| child.registry_identity == **identity && child_is_live(child))
        })
        .count()
        .try_into()
        .expect("Registry size exceeds u32")
}

#[op2]
#[serde]
fn op_registry_fibers(state: &mut OpState, registry_identity: u32) -> Vec<u64> {
    let state = state.borrow::<DomainState>();
    if !state.registry_identities.contains_key(&registry_identity) {
        return Vec::new();
    }
    let mut fibers: Vec<_> = state
        .child_records
        .iter()
        .filter_map(|(child, record)| {
            (child_is_live(record) && record.registry_identity == registry_identity)
                .then_some(*child)
        })
        .collect();
    fibers.extend(
        state
            .pending_child_records
            .iter()
            .filter_map(|(child, record)| {
                (record.registry_identity == registry_identity
                    && record.handle.state() != FiberState::Disposed)
                    .then_some(*child)
            }),
    );
    fibers.sort_unstable();
    fibers
}

// Each argument is supplied by the child admission boundary.
#[allow(clippy::too_many_arguments)]
fn start_child(
    state: &mut OpState,
    origin: ChildOrigin,
    root_projection: u32,
    registry_identity: u32,
    name: String,
    inject: Vec<String>,
    loader_plan: bool,
    realms: Option<BTreeMap<String, String>>,
) -> u64 {
    let parent_child = match &origin {
        ChildOrigin::Explicit(_) => None,
        ChildOrigin::Foreign { parent, .. } => Some(*parent),
    };
    let identity = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.registry_identities.get(&registry_identity) else {
            return 0;
        };
        if record.root_projection != root_projection {
            return 0;
        }
        record.identity
    };
    let (activation_tx, activation_rx) = mpsc::sync_channel(1);
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let activated = Arc::new(AtomicBool::new(false));
    let closes = state.borrow::<DomainState>().closed_child_instances.clone();
    let activation_signals = Arc::new(ChildActivationSignals::default());
    let executor = Arc::new(ChildExecutor {
        activation: activation_tx.clone(),
        activated: activated.clone(),
        activation_signals: activation_signals.clone(),
        closes,
    });
    let inject = inject.into_iter().fold(InjectSpec::none(), |spec, name| {
        spec.require_executor_local(ServiceName::new(name), service_contract())
    });
    let plugin = ForeignPlugin::new(name.clone(), executor.clone()).with_inject(inject);
    let definition = Plugin::prepare(&plugin, ()).expect("ChildExecutor preparation is infallible");
    let prepared =
        PreparedPlugin::from_input(plugin, definition).with_foreign_registry_identity(identity);
    let deferred = realms.is_some();
    let ownership =
        if let (Some(realms), ChildOrigin::Foreign { context, parent }) = (realms, &origin) {
            let domain = state.borrow_mut::<DomainState>();
            let Some(generation) = domain.effect_generations.get(parent) else {
                return 0;
            };
            let owner = generation.group.clone();
            domain
                .child_realms
                .retain(|_, realm| realm.upgrade().is_some());
            let realms = realms
                .into_iter()
                .map(|(name, token)| {
                    let key = (root_projection, token);
                    let realm = domain
                        .child_realms
                        .get(&key)
                        .and_then(|realm| realm.upgrade())
                        .unwrap_or_else(|| {
                            let realm = context.new_service_realm();
                            domain.child_realms.insert(
                                key,
                                cordis_core::__internal::downgrade_service_realm(&realm),
                            );
                            realm
                        });
                    (name, realm)
                })
                .collect();
            Some((owner, realms))
        } else {
            None
        };
    let loader_key = name.clone();
    detach_completion(async move {
        let result: std::result::Result<ChildSpawnCompletion, String> = match origin {
            ChildOrigin::Explicit(context) if loader_plan => {
                async {
                    let mut builder = cordis_loader::LoadPlanBuilder::new();
                    let mut entry = cordis_loader::PluginEntry::new(Value::Null);
                    entry.key = Some(loader_key);
                    builder
                        .add_plugin(None, entry)
                        .map_err(|error| error.to_string())?;
                    let plan = builder.finish().map_err(|error| error.to_string())?;
                    let prepared = parking_lot::Mutex::new(Some(prepared));
                    let resolver = |_request: cordis_loader::resolver::PluginRequest<'_>| {
                        Ok::<_, std::convert::Infallible>(prepared.lock().take())
                    };
                    let outcome = plan.load(&context, &resolver).await;
                    outcome
                        .fiber_handles()
                        .next()
                        .cloned()
                        .map(|handle| ChildSpawnCompletion {
                            handle,
                            failed: false,
                        })
                        .ok_or_else(|| format!("Loader plan failed: {:?}", outcome.entries()))
                }
                .await
            }
            ChildOrigin::Explicit(context) => {
                spawn_prepared_retaining_initial_failure(&context, prepared)
                    .await
                    .map(|outcome| match outcome {
                        RetainedSpawnOutcome::Ready(handle) => ChildSpawnCompletion {
                            handle,
                            failed: false,
                        },
                        RetainedSpawnOutcome::Failed { handle, .. } => ChildSpawnCompletion {
                            handle,
                            failed: true,
                        },
                    })
                    .map_err(|error| error.to_string())
            }
            ChildOrigin::Foreign { context, .. } if deferred => {
                let (owner, realms) = ownership.expect("deferred child ownership checked");
                context
                    .admit_child(prepared, owner, realms)
                    .await
                    .map(|handle| ChildSpawnCompletion {
                        handle,
                        failed: false,
                    })
                    .map_err(|error| error.to_string())
            }
            ChildOrigin::Foreign { context, .. } => context
                .spawn_child(prepared)
                .await
                .map(|outcome| match outcome {
                    ForeignChildSpawnOutcome::Ready(handle) => ChildSpawnCompletion {
                        handle,
                        failed: false,
                    },
                    ForeignChildSpawnOutcome::Failed { handle, .. } => ChildSpawnCompletion {
                        handle,
                        failed: true,
                    },
                })
                .map_err(|error| error.to_string()),
        };
        if let Err(error) = &result
            && !activated.load(Ordering::Acquire)
        {
            let _ = activation_tx.send(ChildStart::Failed(error.clone()));
            activation_signals.ready.notify_waiters();
        }
        let _ = result_tx.send(result);
    });
    let mut admitted_handle = None;
    let pending_handle = if deferred {
        let Ok(Ok(completion)) = result_rx.recv() else {
            return 0;
        };
        match activation_rx.try_recv() {
            Ok(ChildStart::Activated {
                context,
                effects,
                outcome,
            }) => {
                admitted_handle = Some(completion.handle);
                Err((context, effects, outcome))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(completion.handle),
            _ => return 0,
        }
    } else {
        loop {
            match activation_rx.try_recv() {
                Ok(ChildStart::Activated {
                    context,
                    effects,
                    outcome,
                }) => break Err((context, effects, outcome)),
                Ok(ChildStart::Failed(_)) | Err(mpsc::TryRecvError::Disconnected) => return 0,
                Ok(_) => return 0,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match result_rx.try_recv() {
                Ok(Ok(completion)) if completion.handle.state() == FiberState::Pending => {
                    break Ok(completion.handle);
                }
                Ok(_) | Err(mpsc::TryRecvError::Disconnected) => return 0,
                Err(mpsc::TryRecvError::Empty) => std::thread::yield_now(),
            }
        }
    };
    let (context, effects, outcome) = match pending_handle {
        Ok(handle) => {
            let state = state.borrow_mut::<DomainState>();
            let owner_instance = state.active_instance;
            state.next_child = if state.next_child == 0 {
                1_u64 << 63
            } else {
                state
                    .next_child
                    .checked_add(1)
                    .expect("child handle overflow")
            };
            let child = state.next_child;
            state.fiber_projection_for(&handle.id());
            state.pending_child_records.insert(
                child,
                PendingChildRecord {
                    owner_instance,
                    parent_child,
                    registry_identity,
                    root_projection,
                    activation: Arc::new(Mutex::new(activation_rx)),
                    executor,
                    name,
                    handle,
                },
            );
            state.created_child_fibers += 1;
            return child;
        }
        Err(active) => active,
    };
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(_) => return 0,
    };
    {
        let state = state.borrow_mut::<DomainState>();
        let owner_instance = state.active_instance;
        state.next_child = if state.next_child == 0 {
            1_u64 << 63
        } else {
            state
                .next_child
                .checked_add(1)
                .expect("child handle overflow")
        };
        let child = state.next_child;
        // Official Fiber uids are allocated in child creation order.  The
        // embedding parent is not a JavaScript-visible child and therefore
        // must not consume this projection namespace.
        state.fiber_projection_for(fiber.fiber_id());
        let previous = state.insert_foreign_context(child, context.clone(), fiber, root_projection);
        assert!(previous.is_none(), "child foreign Context collision");
        let direct_effect_bridge = Arc::new(AtomicBool::new(false));
        let (external_events, _) = state.child_external_effect_bridge();
        state.effect_generations.insert(
            child,
            ForeignEffectGeneration {
                generation: context.generation_handle(),
                group: effects,
                target: EffectDispatchTarget::Child {
                    events: executor.activation.clone(),
                    external_events,
                    direct: Arc::clone(&direct_effect_bridge),
                },
                dispatch_batch: Arc::new(EffectDispatchBatch::default()),
                sync_activation_failure: false,
            },
        );
        state.child_records.insert(
            child,
            ChildRecord {
                owner_instance,
                parent_child,
                registry_identity,
                context,
                activation: Arc::new(Mutex::new(activation_rx)),
                outcome: Some(outcome),
                result: (!deferred).then_some(result_rx),
                last_error: None,
                executor,
                name,
                handle: admitted_handle,
                effect_close_started: false,
                direct_effect_bridge,
            },
        );
        state.created_child_fibers += 1;
        child
    }
}

#[op2]
#[bigint]
fn op_context_child_start_explicit(
    state: &mut OpState,
    handle: u32,
    registry_identity: u32,
    #[string] name: String,
    #[serde] inject: Vec<String>,
    loader_plan: bool,
) -> u64 {
    let (origin, root_projection) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.handles.get(&handle) else {
            return 0;
        };
        (record.context.clone(), record.root_projection)
    };
    start_child(
        state,
        ChildOrigin::Explicit(origin),
        root_projection,
        registry_identity,
        name,
        inject,
        loader_plan,
        None,
    )
}

#[op2]
#[bigint]
fn op_context_child_start_foreign(
    state: &mut OpState,
    #[bigint] instance: u64,
    registry_identity: u32,
    #[string] name: String,
    #[serde] inject: Vec<String>,
    loader_plan: bool,
    #[serde] realms: Option<BTreeMap<String, String>>,
) -> u64 {
    let (origin, root_projection) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return 0;
        };
        (record.context.clone(), record.root_projection)
    };
    start_child(
        state,
        ChildOrigin::Foreign {
            context: origin,
            parent: instance,
        },
        root_projection,
        registry_identity,
        name,
        inject,
        loader_plan,
        realms,
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum ChildActivationAdmission {
    Activated,
    Disposed,
    Failed,
}

#[op2]
#[serde]
async fn op_context_child_wait_activation(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> ChildActivationAdmission {
    let (receiver, signals, handle) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        if domain.child_records.contains_key(&child) {
            return ChildActivationAdmission::Activated;
        }
        let Some(record) = domain.pending_child_records.get(&child) else {
            return ChildActivationAdmission::Failed;
        };
        (
            Arc::clone(&record.activation),
            Arc::clone(&record.executor.activation_signals),
            record.handle.clone(),
        )
    };
    // A pending child may stay unactivated for its entire lifetime. Its
    // executor keeps the activation sender alive through terminal disposal.
    let start = loop {
        let notified = signals.ready.notified();
        let event = receiver.lock().try_recv();
        match event {
            Ok(event) => break event,
            Err(mpsc::TryRecvError::Disconnected) => return ChildActivationAdmission::Failed,
            Err(mpsc::TryRecvError::Empty) => {
                tokio::select! {
                    _ = notified => {}
                    _ = cordis_core::__internal::wait_foreign_dispose_claimed(&handle) => {
                        // Release an activation that races this wait. The permit
                        // survives until the instance starts waiting for apply.
                        signals.cancelled.notify_one();
                        return ChildActivationAdmission::Disposed;
                    }
                }
            }
        }
    };
    let ChildStart::Activated {
        context,
        effects,
        outcome,
    } = start
    else {
        return if cordis_core::__internal::foreign_dispose_claimed(&handle) {
            ChildActivationAdmission::Disposed
        } else {
            ChildActivationAdmission::Failed
        };
    };
    let mut op_state = state.borrow_mut();
    let domain = op_state.borrow_mut::<DomainState>();
    let Some(pending) = domain.pending_child_records.remove(&child) else {
        return if cordis_core::__internal::foreign_dispose_claimed(&handle) {
            ChildActivationAdmission::Disposed
        } else {
            ChildActivationAdmission::Failed
        };
    };
    if cordis_core::__internal::foreign_dispose_claimed(&pending.handle) {
        let _ = outcome.send(Err(ChildApplyError(
            "child Fiber disposed before apply".into(),
        )));
        domain.pending_child_records.insert(child, pending);
        return ChildActivationAdmission::Disposed;
    }
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(_) => return ChildActivationAdmission::Failed,
    };
    domain.insert_foreign_context(child, context.clone(), fiber, pending.root_projection);
    let direct_effect_bridge = Arc::new(AtomicBool::new(false));
    let (external_events, _) = domain.child_external_effect_bridge();
    domain.effect_generations.insert(
        child,
        ForeignEffectGeneration {
            generation: context.generation_handle(),
            group: effects,
            target: EffectDispatchTarget::Child {
                events: pending.executor.activation.clone(),
                external_events,
                direct: Arc::clone(&direct_effect_bridge),
            },
            dispatch_batch: Arc::new(EffectDispatchBatch::default()),
            sync_activation_failure: false,
        },
    );
    domain.child_records.insert(
        child,
        ChildRecord {
            owner_instance: pending.owner_instance,
            parent_child: pending.parent_child,
            registry_identity: pending.registry_identity,
            context,
            activation: pending.activation,
            outcome: Some(outcome),
            result: None,
            last_error: None,
            executor: pending.executor,
            name: pending.name,
            handle: Some(pending.handle),
            effect_close_started: false,
            direct_effect_bridge,
        },
    );
    ChildActivationAdmission::Activated
}

#[op2]
async fn op_context_child_ready(state: Rc<RefCell<OpState>>, #[bigint] child: u64) -> u8 {
    let handle = {
        let state = state.borrow();
        state
            .borrow::<DomainState>()
            .child_records
            .get(&child)
            .and_then(|record| record.handle.clone())
    };
    let Some(handle) = handle else {
        return fiber_state_index(FiberState::Disposed);
    };
    fiber_state_index(handle.ready().await.unwrap_or_else(|_| handle.state()))
}

#[op2]
async fn op_context_child_finish(state: Rc<RefCell<OpState>>, #[bigint] child: u64) -> bool {
    settle_child(state, child).await
}

#[op2(fast)]
fn op_context_child_fail_begin(
    state: &mut OpState,
    #[bigint] child: u64,
    #[string] diagnostic: String,
) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
        return false;
    };
    let Some(outcome) = record.outcome.take() else {
        return false;
    };
    record.direct_effect_bridge.store(true, Ordering::Release);
    record.last_error = Some(diagnostic.clone());
    let _ = outcome.send(Err(ChildApplyError(diagnostic)));
    true
}

#[op2(fast)]
fn op_context_child_fail_finish(state: &mut OpState, #[bigint] child: u64) -> bool {
    if state
        .borrow::<DomainState>()
        .child_records
        .get(&child)
        .is_some_and(|record| record.handle.is_some() && record.result.is_none())
    {
        return true;
    }

    let result = {
        let state = state.borrow_mut::<DomainState>();
        state
            .child_records
            .get_mut(&child)
            .and_then(|record| record.result.take())
    };
    let Some(result) = result else {
        return false;
    };
    let Ok(Ok(completion)) = result.recv() else {
        return false;
    };
    if !completion.failed {
        return false;
    }
    let state = state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
        return false;
    };
    record.handle = Some(completion.handle);
    true
}

#[op2(fast)]
fn op_context_child_effect_close_begin(state: &mut OpState, #[bigint] child: u64) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
        return false;
    };
    if record.effect_close_started {
        return true;
    }
    record.direct_effect_bridge.store(true, Ordering::Release);
    let Some(generation) = state.effect_generations.get(&child) else {
        return false;
    };
    let group = generation.group.clone();
    let events = record.executor.activation.clone();
    record.effect_close_started = true;
    detach_completion(async move {
        let report = group.close().await;
        let failures = report
            .failures()
            .iter()
            .map(|failure| failure.diagnostic().to_owned())
            .collect();
        let _ = events.send(ChildStart::EffectsClosed { failures });
    });
    true
}

#[op2(fast)]
fn op_context_child_effect_count(state: &mut OpState, #[bigint] child: u64) -> u32 {
    state
        .borrow::<DomainState>()
        .effect_callbacks
        .values()
        .filter(|handle| handle.instance == child)
        .count()
        .try_into()
        .expect("child Effect count exceeds u32")
}

#[op2]
#[serde]
async fn op_context_child_effect_step(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> ChildEffectStep {
    let receiver = {
        let state = state.borrow();
        state
            .borrow::<DomainState>()
            .child_records
            .get(&child)
            .map(|record| Arc::clone(&record.activation))
    };
    let Some(receiver) = receiver else {
        return ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("child Effect bridge is absent".into()),
        };
    };
    let event = receiver.lock().recv().ok();
    match event {
        Some(ChildStart::EffectClaim {
            token,
            dispatch_batch,
            outcome,
        }) => {
            let expected = dispatch_batch.wait_all_dispatched();
            let mut claims = vec![(token, outcome)];
            while claims.len() < expected {
                let next = {
                    let state = state.borrow();
                    state
                        .borrow::<DomainState>()
                        .child_records
                        .get(&child)
                        .map(|record| Arc::clone(&record.activation))
                };
                let Some(next) = next else { break };
                match next.lock().recv() {
                    Ok(ChildStart::EffectClaim { token, outcome, .. }) => {
                        claims.push((token, outcome));
                    }
                    _ => break,
                }
            }
            let tokens = claims.iter().map(|(token, _)| *token).collect();
            let mut state = state.borrow_mut();
            let domain = state.borrow_mut::<DomainState>();
            domain.child_effect_replies.extend(
                claims
                    .into_iter()
                    .map(|(token, reply)| (token, (child, reply))),
            );
            ChildEffectStep {
                done: false,
                tokens,
                failures: Vec::new(),
                error: None,
            }
        }
        Some(ChildStart::EffectsClosed { failures }) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures,
            error: None,
        },
        Some(ChildStart::Failed(error)) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some(error),
        },
        Some(ChildStart::Activated { .. }) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("unexpected child activation while draining Effects".into()),
        },
        None => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("child Effect bridge closed".into()),
        },
    }
}

#[op2]
fn op_context_child_effect_resolve(
    state: &mut OpState,
    #[bigint] child: u64,
    #[serde] tokens: Vec<u32>,
    #[serde] outcomes: Vec<GuestEffectOutcome>,
) -> bool {
    if tokens.len() != outcomes.len() {
        return false;
    }
    let state = state.borrow_mut::<DomainState>();
    for (token, outcome) in tokens.into_iter().zip(outcomes) {
        let Some((owner, reply)) = state.child_effect_replies.remove(&token) else {
            return false;
        };
        if owner != child {
            state.child_effect_replies.insert(token, (owner, reply));
            return false;
        }
        let result = if outcome.failed {
            Err(ChildApplyError(outcome.diagnostic))
        } else {
            Ok(())
        };
        let _ = reply.send(result);
    }
    true
}

fn child_change(record: &ChildRecord) -> PreparedChange {
    let plugin = ForeignPlugin::new(record.name.clone(), record.executor.clone());
    let definition = Plugin::prepare(&plugin, ()).expect("ChildExecutor preparation is infallible");
    PreparedChange::from_input::<ForeignPlugin<ChildExecutor>>(definition)
}

#[op2]
#[serde]
fn op_context_child_operation_check(
    state: &mut OpState,
    #[bigint] child: u64,
    operation: u8,
    registry_identity: u32,
) -> ChildOperationStartOutcome {
    let state = state.borrow::<DomainState>();
    let Some(record) = state.child_records.get(&child) else {
        return ChildOperationStartOutcome {
            started: false,
            error: Some("cannot create effect on inactive context".into()),
        };
    };
    let Some(handle) = record.handle.as_ref() else {
        return ChildOperationStartOutcome {
            started: false,
            error: Some("child Fiber is still settling".into()),
        };
    };
    if operation == 0 && handle.state() == FiberState::Failed {
        return ChildOperationStartOutcome {
            started: false,
            error: record
                .last_error
                .clone()
                .or_else(|| Some("child Fiber apply failed".into())),
        };
    }
    if handle.state() == FiberState::Disposed || record.outcome.is_some() || record.result.is_some()
    {
        return ChildOperationStartOutcome {
            started: false,
            error: Some("cannot create effect on inactive context".into()),
        };
    }
    if operation == 2 {
        let Some(identity) = state.registry_identities.get(&registry_identity) else {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("replacement Registry identity is absent".into()),
            };
        };
        if identity.root_projection
            != state
                .foreign_contexts
                .get(&child)
                .map_or(0, |context| context.root_projection)
        {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("replacement Registry belongs to another Runtime".into()),
            };
        }
    }
    ChildOperationStartOutcome {
        started: true,
        error: None,
    }
}

#[op2]
#[serde]
fn op_context_child_operation_start(
    state: &mut OpState,
    #[bigint] child: u64,
    operation: u8,
    registry_identity: u32,
) -> ChildOperationStartOutcome {
    let (handle, change, activation, activation_sender, activated, target_identity) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.child_records.get(&child) else {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("cannot create effect on inactive context".into()),
            };
        };
        let Some(handle) = record.handle.clone() else {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("child Fiber is still settling".into()),
            };
        };
        if operation == 0 && handle.state() == FiberState::Failed {
            return ChildOperationStartOutcome {
                started: false,
                error: record
                    .last_error
                    .clone()
                    .or_else(|| Some("child Fiber apply failed".into())),
            };
        }
        if handle.state() == FiberState::Disposed
            || record.outcome.is_some()
            || record.result.is_some()
        {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("cannot create effect on inactive context".into()),
            };
        }
        let target_identity = if operation == 2 {
            let Some(identity) = state.registry_identities.get(&registry_identity) else {
                return ChildOperationStartOutcome {
                    started: false,
                    error: Some("replacement Registry identity is absent".into()),
                };
            };
            if identity.root_projection
                != state
                    .foreign_contexts
                    .get(&child)
                    .map_or(0, |context| context.root_projection)
            {
                return ChildOperationStartOutcome {
                    started: false,
                    error: Some("replacement Registry belongs to another Runtime".into()),
                };
            }
            Some(identity.identity)
        } else {
            None
        };
        (
            handle,
            child_change(record),
            record.activation.clone(),
            record.executor.activation.clone(),
            record.executor.activated.clone(),
            target_identity,
        )
    };
    activated.store(false, Ordering::Release);

    let completion_handle = handle.clone();
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let failure_sender = activation_sender.clone();
    detach_completion(async move {
        let result = match operation {
            0 => handle
                .restart()
                .await
                .map(|()| completion_handle.clone())
                .map_err(|error| error.to_string()),
            1 => handle
                .update(change)
                .await
                .map(|_| completion_handle.clone())
                .map_err(|error| error.to_string()),
            2 => replace_foreign_registry_identity(
                &handle,
                change,
                target_identity.expect("replace validates its Registry identity"),
            )
            .await
            .map(|_| completion_handle.clone())
            .map_err(|error| error.to_string()),
            _ => unreachable!("the Host facade sends a known lifecycle operation"),
        };
        let result = match result {
            Ok(handle) => Ok(ChildSpawnCompletion {
                handle,
                failed: false,
            }),
            Err(_error)
                if activated.load(Ordering::Acquire)
                    && completion_handle.state() == FiberState::Failed =>
            {
                Ok(ChildSpawnCompletion {
                    handle: completion_handle,
                    failed: true,
                })
            }
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = &result
            && !activated.load(Ordering::Acquire)
        {
            let _ = failure_sender.send(ChildStart::Failed(error.clone()));
        }
        let _ = result_tx.send(result);
    });

    let (context, effects, outcome) = match activation.lock().recv() {
        Ok(ChildStart::Activated {
            context,
            effects,
            outcome,
        }) => (context, effects, outcome),
        Ok(ChildStart::Failed(error)) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some(error),
            };
        }
        Err(_) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("child Fiber activation failed".into()),
            };
        }
        Ok(_) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("unexpected child Effect event".into()),
            };
        }
    };
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(error) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some(error.to_string()),
            };
        }
    };
    let state = state.borrow_mut::<DomainState>();
    let root_projection = state
        .foreign_contexts
        .get(&child)
        .expect("a lifecycle operation keeps the child projection")
        .root_projection;
    state
        .service_values
        .retain(|_, value| value.instance != child);
    state.retire_foreign_event_context(child);
    state.insert_foreign_context(child, context.clone(), fiber, root_projection);
    let direct_effect_bridge = Arc::new(AtomicBool::new(false));
    let (external_events, _) = state.child_external_effect_bridge();
    state.effect_generations.insert(
        child,
        ForeignEffectGeneration {
            generation: context.generation_handle(),
            group: effects,
            target: EffectDispatchTarget::Child {
                events: activation_sender,
                external_events,
                direct: Arc::clone(&direct_effect_bridge),
            },
            dispatch_batch: Arc::new(EffectDispatchBatch::default()),
            sync_activation_failure: false,
        },
    );
    let record = state
        .child_records
        .get_mut(&child)
        .expect("a lifecycle operation keeps the child record");
    record.context = context;
    record.outcome = Some(outcome);
    record.result = Some(result_rx);
    record.effect_close_started = false;
    record.direct_effect_bridge = direct_effect_bridge;
    if operation == 2 {
        record.registry_identity = registry_identity;
    }
    ChildOperationStartOutcome {
        started: true,
        error: None,
    }
}

async fn settle_child(state: Rc<RefCell<OpState>>, child: u64) -> bool {
    let (outcome, self_disposing) = {
        let mut op_state = state.borrow_mut();
        let state = op_state.borrow_mut::<DomainState>();
        let Some(record) = state.child_records.get_mut(&child) else {
            return false;
        };
        // A foreign callback may synchronously claim its own terminal
        // generation before returning its apply outcome.  Waiting for the
        // initial spawn handoff in that callback would wait for the callback
        // itself.  The core generation gate is the authority for this case:
        // commit the outcome, then let the core-owned terminal transaction
        // finish independently.
        (record.outcome.take(), record.context.dispose_claimed())
    };
    let Some(outcome) = outcome else {
        return false;
    };
    let _ = outcome.send(Ok(()));
    if self_disposing {
        return true;
    }
    if state
        .borrow()
        .borrow::<DomainState>()
        .child_records
        .get(&child)
        .is_some_and(|record| record.handle.is_some() && record.result.is_none())
    {
        return true;
    }
    let result = {
        let mut op_state = state.borrow_mut();
        let state = op_state.borrow_mut::<DomainState>();
        state
            .child_records
            .get_mut(&child)
            .and_then(|record| record.result.take())
    };
    let Some(result) = result else {
        return false;
    };
    let Ok(Ok(Ok(completion))) = tokio::task::spawn_blocking(move || result.recv()).await else {
        return false;
    };
    if completion.failed {
        return false;
    }
    let mut op_state = state.borrow_mut();
    let state = op_state.borrow_mut::<DomainState>();
    let record = state.child_records.get_mut(&child);
    let Some(record) = record else {
        return false;
    };
    record.handle = Some(completion.handle);
    record.last_error = None;
    true
}

#[op2(fast)]
fn op_context_child_dispose_begin(state: &mut OpState, #[bigint] child: u64) -> bool {
    let domain = state.borrow::<DomainState>();
    if let Some(record) = domain.pending_child_records.get(&child) {
        return cordis_core::__internal::request_foreign_dispose(&record.handle);
    }
    domain
        .child_records
        .get(&child)
        .is_some_and(|record| record.context.request_dispose())
}

/// Claim the first already-dispatched core cleanup batch without yielding the
/// JavaScript job.  This preserves Cordis's public guarantee that concurrent
/// disposers have started when `Fiber::dispose()` returns its promise; the
/// claims and their ordering still come exclusively from the core EffectGroup.
#[op2]
#[serde]
fn op_context_child_dispose_claimed(state: &mut OpState) -> Option<ChildDisposeStep> {
    let domain = state.borrow_mut::<DomainState>();
    let mut claims = Vec::new();
    if !domain.child_external_effect_pending.is_empty() {
        claims.push(domain.child_external_effect_pending.remove(0));
    } else {
        let receiver = domain.child_external_effect_rx.as_ref()?;
        let deadline = Instant::now() + std::time::Duration::from_millis(100);
        loop {
            if let Some(mut receiver) = receiver.try_lock()
                && let Ok(claim) = receiver.try_recv()
            {
                claims.push(claim);
                break;
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::yield_now();
        }
    }
    let expected = claims[0].dispatch_batch.wait_all_dispatched();
    let batch = Arc::clone(&claims[0].dispatch_batch);
    let owner = claims[0].child;
    while claims.len() < expected {
        let position = domain
            .child_external_effect_pending
            .iter()
            .position(|claim| Arc::ptr_eq(&claim.dispatch_batch, &batch));
        if let Some(position) = position {
            claims.push(domain.child_external_effect_pending.remove(position));
            continue;
        }
        let receiver = domain.child_external_effect_rx.as_ref()?;
        let mut receiver = receiver.try_lock()?;
        match receiver.try_recv() {
            Ok(claim) if Arc::ptr_eq(&claim.dispatch_batch, &batch) => claims.push(claim),
            Ok(claim) => domain.child_external_effect_pending.push(claim),
            Err(_) => std::thread::yield_now(),
        }
    }
    let tokens = claims.iter().map(|claim| claim.token).collect();
    domain.child_effect_replies.extend(
        claims
            .into_iter()
            .map(|claim| (claim.token, (claim.child, claim.outcome))),
    );
    Some(ChildDisposeStep {
        done: false,
        child: Some(owner),
        tokens,
        outcome: None,
    })
}

#[op2]
#[serde]
async fn op_context_child_dispose_step(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> ChildDisposeStep {
    let pending = state
        .borrow()
        .borrow::<DomainState>()
        .pending_child_records
        .get(&child)
        .map(|record| record.handle.clone());
    if let Some(handle) = pending {
        cordis_core::__internal::wait_foreign_dispose(&handle).await;
        return finish_child_dispose(&state, child);
    }
    let (context, receiver) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        (
            domain
                .child_records
                .get(&child)
                .map(|record| record.context.clone()),
            domain.child_external_effect_rx.as_ref().map(Arc::clone),
        )
    };
    let Some(context) = context else {
        return ChildDisposeStep {
            done: true,
            child: None,
            tokens: Vec::new(),
            outcome: Some(ChildDisposeOutcome {
                disposed: false,
                released_registry_identities: Vec::new(),
                released_children: Vec::new(),
            }),
        };
    };
    let Some(receiver) = receiver else {
        context.wait_dispose().await;
        return finish_child_dispose(&state, child);
    };

    let mut receiver = receiver.lock().await;
    let mut pending = {
        let mut op_state = state.borrow_mut();
        std::mem::take(
            &mut op_state
                .borrow_mut::<DomainState>()
                .child_external_effect_pending,
        )
    };
    let first = if pending.is_empty() {
        tokio::select! {
            _ = context.wait_dispose() => None,
            claim = receiver.recv() => claim,
        }
    } else {
        Some(pending.remove(0))
    };
    let Some(first) = first else {
        drop(receiver);
        return finish_child_dispose(&state, child);
    };

    let expected = first.dispatch_batch.wait_all_dispatched();
    let batch = Arc::clone(&first.dispatch_batch);
    let owner = first.child;
    let mut claims = vec![first];
    let mut deferred = Vec::new();
    for claim in pending {
        if claims.len() < expected && Arc::ptr_eq(&claim.dispatch_batch, &batch) {
            claims.push(claim);
        } else {
            deferred.push(claim);
        }
    }
    while claims.len() < expected {
        let Some(claim) = receiver.recv().await else {
            break;
        };
        if Arc::ptr_eq(&claim.dispatch_batch, &batch) {
            claims.push(claim);
        } else {
            deferred.push(claim);
        }
    }
    drop(receiver);

    let tokens = claims.iter().map(|claim| claim.token).collect();
    let mut op_state = state.borrow_mut();
    let domain = op_state.borrow_mut::<DomainState>();
    domain.child_external_effect_pending.extend(deferred);
    domain.child_effect_replies.extend(
        claims
            .into_iter()
            .map(|claim| (claim.token, (claim.child, claim.outcome))),
    );
    ChildDisposeStep {
        done: false,
        child: Some(owner),
        tokens,
        outcome: None,
    }
}

fn finish_child_dispose(state: &Rc<RefCell<OpState>>, child: u64) -> ChildDisposeStep {
    retire_child_projections(state.borrow_mut().borrow_mut::<DomainState>(), child)
}

fn retire_child_projections(state: &mut DomainState, child: u64) -> ChildDisposeStep {
    if !state.child_records.contains_key(&child)
        && !state.pending_child_records.contains_key(&child)
    {
        return ChildDisposeStep {
            done: true,
            child: None,
            tokens: Vec::new(),
            outcome: Some(ChildDisposeOutcome {
                disposed: false,
                released_registry_identities: Vec::new(),
                released_children: Vec::new(),
            }),
        };
    }

    let mut released_children = vec![child];
    let mut cursor = 0;
    while cursor < released_children.len() {
        let parent = released_children[cursor];
        let descendants = state
            .child_records
            .iter()
            .filter_map(|(candidate, record)| {
                (record.parent_child == Some(parent) && record.context.dispose_complete())
                    .then_some(*candidate)
            })
            .chain(
                state
                    .pending_child_records
                    .iter()
                    .filter_map(|(candidate, record)| {
                        (record.parent_child == Some(parent)
                            && cordis_core::__internal::foreign_dispose_complete(&record.handle))
                        .then_some(*candidate)
                    }),
            )
            .collect::<Vec<_>>();
        for descendant in descendants {
            if !released_children.contains(&descendant) {
                released_children.push(descendant);
            }
        }
        cursor += 1;
    }
    released_children.sort_unstable();

    let registry_identities = released_children
        .iter()
        .filter_map(|child| {
            state
                .child_records
                .get(child)
                .map(|record| record.registry_identity)
                .or_else(|| {
                    state
                        .pending_child_records
                        .get(child)
                        .map(|record| record.registry_identity)
                })
        })
        .collect::<BTreeSet<_>>();
    for released in &released_children {
        if let Some(record) = state.pending_child_records.remove(released) {
            let _ = record
                .executor
                .activation
                .try_send(ChildStart::Failed("pending child Fiber disposed".into()));
            state.fiber_projections.remove(&record.handle.id());
        }
        state.remove_child_effect_resources(*released);
        state.child_records.remove(released);
        state.retire_foreign_event_context(*released);
        state.remove_portable_references(*released);
        state.remove_portable_providers(*released);
    }

    let mut released_registry_identities = Vec::new();
    for registry_identity in registry_identities {
        let release_identity = !state
            .child_records
            .values()
            .any(|record| record.registry_identity == registry_identity)
            && state
                .registry_identities
                .get(&registry_identity)
                .is_none_or(|identity| {
                    !registry_identity_referenced(
                        state,
                        identity.root_projection,
                        identity.identity,
                    )
                });
        if release_identity {
            state.registry_identities.remove(&registry_identity);
            released_registry_identities.push(registry_identity);
        }
    }

    ChildDisposeStep {
        done: true,
        child: None,
        tokens: Vec::new(),
        outcome: Some(ChildDisposeOutcome {
            disposed: true,
            released_registry_identities,
            released_children,
        }),
    }
}

#[op2(fast)]
fn op_child_projection_resources(
    state: &mut OpState,
    registry_runtimes: u32,
    child_fibers: u32,
    roots: u32,
) {
    let state = state.borrow_mut::<DomainState>();
    state.js_registry_runtime_projections = registry_runtimes as usize;
    state.js_child_fiber_projections = child_fibers as usize;
    state
        .child_realms
        .retain(|_, realm| realm.upgrade().is_some());
    state.js_root_context_projections = roots as usize;
}

#[op2]
fn op_event_on(
    state: &mut OpState,
    handle: u32,
    #[string] event: String,
    #[scoped] callback: v8::Global<v8::Function>,
    prepend: bool,
    global: bool,
    once: bool,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    state.event_profile_observed = true;
    let entry = state
        .handles
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale Context handle"))?;
    let runtime = GuestEventRuntime::Fixture(entry.runtime);
    let context = entry.context.clone();
    let hub = Arc::clone(
        state
            .event_hubs
            .entry(runtime)
            .or_insert_with(|| Arc::new(GuestInvocationHub::default())),
    );
    state.next_callback = state
        .next_callback
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("event callback handle overflow"))?;
    let callback_id = state.next_callback;
    let mut options = ListenerOptions::default();
    if prepend {
        options = options.prepend();
    }
    if global {
        options = options.global();
    }
    if once {
        options = options.once();
    }
    let registration = match event.as_str() {
        EventModes::NAME => {
            let hub = Arc::clone(&hub);
            context.on::<EventModes, _>(responder(move |_, ()| {
                let hub = Arc::clone(&hub);
                async move { hub.invoke(callback_id).await }
            }))
        }
        BailModes::NAME => {
            let hub = Arc::clone(&hub);
            context.on::<BailModes, _>(responder(move |_, ()| {
                let hub = Arc::clone(&hub);
                async move { hub.invoke(callback_id).await }
            }))
        }
        WaterfallModes::NAME => {
            let hub = Arc::clone(&hub);
            context.on::<WaterfallModes, _>(around(move |_, (), next| {
                let hub = Arc::clone(&hub);
                async move { hub.invoke_around(callback_id, next).await }
            }))
        }
        ListenerRouting::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<ListenerRouting, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationEmit::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationEmit, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationParallel::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationParallel, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationQuery::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationQuery, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationWaterfall::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationWaterfall, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        AroundNext::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<AroundNext, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        R5Event::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Event, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5Nested::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Nested, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5Mutation::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Mutation, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5ParallelError::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5ParallelError, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5Flow::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Flow, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        R5DoubleNext::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5DoubleNext, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        _ => {
            return Err(deno_error::JsErrorBox::type_error(format!(
                "unsupported event in the fixed bridge: {event}"
            )));
        }
    }
    .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    state.event_callbacks.insert(
        callback_id,
        GuestCallbackHandle {
            runtime,
            foreign_owner: None,
            once,
            registration,
            callback,
        },
    );
    Ok(callback_id)
}

// Foreign Contexts share the same Core EventStore and the same synchronous
// session driver as explicit Contexts. Only opaque callback handles live here.
#[op2]
fn op_foreign_event_on(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] event: String,
    #[scoped] callback: v8::Global<v8::Function>,
    prepend: bool,
    global: bool,
    once: bool,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let runtime = GuestEventRuntime::Foreign(record.root_projection);
    let context = record.context.clone();
    let event = state.foreign_event_name(&event);
    state.event_profile_observed = true;
    let hub = state.event_hubs.entry(runtime).or_default().clone();
    state.next_callback = state
        .next_callback
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("event callback handle overflow"))?;
    let callback_id = state.next_callback;
    let mut options = ListenerOptions::default();
    if prepend {
        options = options.prepend();
    }
    if global {
        options = options.global();
    }
    if once {
        options = options.once();
    }
    let plain = Arc::clone(&hub);
    let registration = context
        .on_dynamic_named::<ExactJsEvent, _, _, _, _, _, _>(
            event,
            move |_, ()| {
                let hub = Arc::clone(&plain);
                async move { hub.invoke(callback_id).await }
            },
            move |_, (), next| {
                let hub = Arc::clone(&hub);
                async move { hub.invoke_around(callback_id, next).await }
            },
            options,
        )
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    state.event_callbacks.insert(
        callback_id,
        GuestCallbackHandle {
            runtime,
            foreign_owner: Some(instance),
            once,
            registration,
            callback,
        },
    );
    Ok(callback_id)
}

#[op2]
#[serde]
fn op_foreign_event_candidate(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] event: String,
    epoch: u32,
    index: u32,
) -> Result<Option<(u32, usize, u32)>, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let runtime = GuestEventRuntime::Foreign(record.root_projection);
    let context = record.context.clone();
    let event = state.foreign_event_name(&event);
    let candidate = context
        .named_emit_candidate::<ExactJsEvent>(event, (epoch != 0).then_some(epoch), index as usize)
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))?;
    Ok(candidate.and_then(|(epoch, len, id)| {
        state.event_callbacks.iter().find_map(|(&callback, entry)| {
            (entry.runtime == runtime && entry.registration.correlation_id() == id)
                .then_some((epoch, len, callback))
        })
    }))
}

#[op2]
#[serde]
fn op_foreign_event_emit(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] event: String,
    #[serde] selected: Option<Vec<u32>>,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let runtime = GuestEventRuntime::Foreign(record.root_projection);
    let context = record.context.clone();
    let event = state.foreign_event_name(&event);
    let selected: Option<Vec<_>> = selected.map(|callbacks| {
        callbacks
            .into_iter()
            .filter_map(|id| state.event_callbacks.get(&id))
            .filter(|entry| entry.runtime == runtime)
            .map(|entry| entry.registration.correlation_id())
            .collect()
    });
    let future = Box::pin(async move {
        let result = match selected {
            Some(ids) => {
                context
                    .emit_named_filtered::<ExactJsEvent>(event, (), Some(&ids))
                    .await
            }
            None => context.emit_named::<ExactJsEvent>(event, ()).await,
        };
        GuestDispatchCompletion::ForeignEmit(result.is_ok())
    });
    start_guest_dispatch(state, runtime, future)
}

// Root projections do not own a foreign generation. Named events are
// unscoped, so borrow one live generation in the same runtime for admission.
#[op2(fast)]
#[bigint]
fn op_foreign_root_event_anchor(state: &mut OpState, root_projection: u32) -> u64 {
    state
        .borrow::<DomainState>()
        .foreign_contexts
        .iter()
        .find(|(_, record)| {
            record.root_projection == root_projection && record.generation.validate().is_ok()
        })
        .map_or(0, |(&instance, _)| instance)
}

#[op2(fast)]
fn op_event_off(state: &mut OpState, callback: u32) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(entry) = state.event_callbacks.remove(&callback) else {
        return false;
    };
    entry.registration.remove()
}

#[op2]
fn op_event_callback(
    state: &mut OpState,
    callback: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    state
        .borrow::<DomainState>()
        .event_callbacks
        .get(&callback)
        .map(|handle| handle.callback.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale event callback handle"))
}

fn make_dispatch_future(
    context: Context,
    mode: &str,
    routing: Routing,
) -> Result<GuestDispatchFuture> {
    match mode {
        "emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<EventModes>(routing, ()).await)
        })),
        "parallel" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<EventModes>(routing, ()).await,
            )
        })),
        "serial" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<EventModes>(routing, ()).await)
        })),
        "bail" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<BailModes>(routing, ()).await)
        })),
        "waterfall" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<WaterfallModes, _, _, GuestListenerFailure>(
                        routing,
                        (),
                        |()| async { Ok(()) },
                    )
                    .await,
            )
        })),
        "listener-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<ListenerRouting>(routing, ()).await)
        })),
        "listener-parallel" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<ListenerRouting>(routing, ()).await,
            )
        })),
        "mutation-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<MutationEmit>(routing, ()).await)
        })),
        "mutation-parallel" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<MutationParallel>(routing, ()).await,
            )
        })),
        "mutation-query" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<MutationQuery>(routing, ()).await)
        })),
        "mutation-waterfall" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<MutationWaterfall, _, _, GuestListenerFailure>(
                        routing,
                        (),
                        |()| async { Ok(()) },
                    )
                    .await,
            )
        })),
        "around-next" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<AroundNext, _, _, GuestListenerFailure>(routing, (), |()| async {
                        Ok(())
                    })
                    .await,
            )
        })),
        "r5-event-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<R5Event>(routing, ()).await)
        })),
        "r5-event-query" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<R5Event>(routing, ()).await)
        })),
        "r5-nested-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<R5Nested>(routing, ()).await)
        })),
        "r5-mutation-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<R5Mutation>(routing, ()).await)
        })),
        "r5-parallel-error" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<R5ParallelError>(routing, ()).await,
            )
        })),
        "r5-flow" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<R5Flow, _, _, GuestListenerFailure>(routing, (), |()| async {
                        Ok(())
                    })
                    .await,
            )
        })),
        "r5-double-next" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<R5DoubleNext, _, _, GuestListenerFailure>(
                        routing,
                        (),
                        |()| async { Ok(()) },
                    )
                    .await,
            )
        })),
        _ => anyhow::bail!("unsupported fixed-fixture dispatch mode: {mode}"),
    }
}

fn drive_dispatch(
    state: &mut DomainState,
    session_id: u32,
    mut session: GuestDispatchSession,
) -> Result<GuestDispatchStep> {
    match session.session.drive() {
        Ok(GuestDispatchCompletion::Emit(result))
        | Ok(GuestDispatchCompletion::Parallel(result))
        | Ok(GuestDispatchCompletion::Waterfall(result)) => Ok(GuestDispatchStep {
            session: session_id,
            status: if result.is_ok() { "complete" } else { "failed" },
            invocations: Vec::new(),
            continuation: None,
        }),
        Ok(GuestDispatchCompletion::ForeignEmit(succeeded)) => Ok(GuestDispatchStep {
            session: session_id,
            status: if succeeded { "complete" } else { "failed" },
            invocations: Vec::new(),
            continuation: None,
        }),
        Ok(GuestDispatchCompletion::Serial(result)) => Ok(GuestDispatchStep {
            session: session_id,
            status: match result {
                Ok(QueryOutcome::Miss) => "complete",
                Ok(QueryOutcome::Answer(())) => "answer",
                Err(_) => "failed",
            },
            invocations: Vec::new(),
            continuation: None,
        }),
        Err(SyncDispatchError::Pending) => {
            let hub = state
                .event_hubs
                .get(&session.runtime)
                .ok_or_else(|| anyhow::anyhow!("dispatch runtime retired"))?;
            let requests = hub.drain();
            let invocations = requests
                .into_iter()
                .map(|request| {
                    let invocation = GuestInvocation {
                        id: request.id(),
                        callback: request.callback(),
                        kind: request.kind(),
                    };
                    state.pending_invocations.insert(request.id(), request);
                    invocation
                })
                .collect::<Vec<_>>();
            let mut continuations = hub.drain_continuations();
            if !invocations.is_empty() && !continuations.is_empty() {
                anyhow::bail!("dispatch yielded callbacks and continuations together");
            }
            if continuations.len() > 1 {
                anyhow::bail!("dispatch yielded multiple waterfall continuations");
            }
            let continuation = continuations.pop().map(|continuation| {
                let (failed, diagnostic) = match continuation.result {
                    Ok(()) => (false, String::new()),
                    Err(error) => (true, error.to_string()),
                };
                GuestContinuation {
                    id: continuation.id,
                    failed,
                    diagnostic,
                }
            });
            if invocations.is_empty() && continuation.is_none() {
                anyhow::bail!("pending dispatch produced no guest work");
            }
            state.dispatch_sessions.insert(session_id, session);
            Ok(GuestDispatchStep {
                session: session_id,
                status: if continuation.is_some() {
                    "next"
                } else {
                    "pending"
                },
                invocations,
                continuation,
            })
        }
        Err(SyncDispatchError::Completed) => {
            anyhow::bail!("completed dispatch session was driven again")
        }
        Err(error) => anyhow::bail!(error.to_string()),
    }
}

#[op2]
#[serde]
fn op_event_start(
    state: &mut OpState,
    handle: u32,
    #[string] mode: String,
    routing_handle: u32,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    state.event_profile_observed = true;
    let entry = state
        .handles
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale Context handle"))?;
    let runtime = GuestEventRuntime::Fixture(entry.runtime);
    let context = entry.context.clone();
    let routing = if routing_handle == 0 {
        Routing::Unscoped
    } else {
        let route = state
            .handles
            .get(&routing_handle)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale routing Context handle"))?;
        if GuestEventRuntime::Fixture(route.runtime) != runtime {
            return Err(deno_error::JsErrorBox::type_error(
                "routing Context belongs to another Runtime",
            ));
        }
        Routing::Scoped(route.context.scope())
    };
    let future = make_dispatch_future(context, &mode, routing)
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))?;
    start_guest_dispatch(state, runtime, future)
}

fn start_guest_dispatch(
    state: &mut DomainState,
    runtime: GuestEventRuntime,
    future: GuestDispatchFuture,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    state.next_dispatch_session = state
        .next_dispatch_session
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("dispatch session overflow"))?;
    let session_id = state.next_dispatch_session;
    drive_dispatch(
        state,
        session_id,
        GuestDispatchSession {
            runtime,
            // This synchronous V8 turn can suspend only for a guest callback.
            // Tokio's task budget cannot yield through the op boundary.
            session: SyncDispatchSession::new(Box::pin(tokio::task::unconstrained(future))),
        },
    )
    .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
#[serde]
fn op_event_resume(
    state: &mut OpState,
    session: u32,
    #[serde] outcomes: Vec<GuestInvocationOutcome>,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    for outcome in outcomes {
        let request = state
            .pending_invocations
            .remove(&outcome.id)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("unknown event invocation"))?;
        let callback = request.callback();
        // Selection consumes the Core once registration. Retire its guest
        // handle even if the dispatch drops its response receiver.
        if state
            .event_callbacks
            .get(&callback)
            .is_some_and(|entry| entry.once)
        {
            state.event_callbacks.remove(&callback);
        }
        match request {
            GuestInvocationRequest::Responder(request) => {
                let result = if outcome.failed {
                    Err(GuestListenerFailure(outcome.diagnostic))
                } else {
                    Ok(outcome.answered)
                };
                request
                    .reply
                    .send(result)
                    .map_err(|_| deno_error::JsErrorBox::generic("dispatch invocation retired"))?;
            }
            GuestInvocationRequest::Around(request) => {
                let result = if outcome.failed {
                    Err(GuestListenerFailure(outcome.diagnostic))
                } else {
                    Ok(())
                };
                request
                    .commands
                    .send(GuestAroundCommand::Complete(result))
                    .map_err(|_| deno_error::JsErrorBox::generic("dispatch invocation retired"))?;
            }
        }
    }
    let session_state = state
        .dispatch_sessions
        .remove(&session)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("unknown dispatch session"))?;
    drive_dispatch(state, session, session_state)
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
#[serde]
fn op_event_next(
    state: &mut OpState,
    session: u32,
    invocation: u32,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    if state
        .consumed_next_tokens
        .contains_key(&(session, invocation))
    {
        return Err(deno_error::JsErrorBox::generic(
            "next() called multiple times",
        ));
    }
    let owner = state.active_instance.unwrap_or(0);
    let commands = match state
        .pending_invocations
        .get(&invocation)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("unknown event invocation"))?
    {
        GuestInvocationRequest::Around(request) => request.commands.clone(),
        GuestInvocationRequest::Responder(_) => {
            return Err(deno_error::JsErrorBox::type_error(
                "event invocation has no waterfall continuation",
            ));
        }
    };
    if !state.dispatch_sessions.contains_key(&session) {
        return Err(deno_error::JsErrorBox::type_error(
            "unknown dispatch session",
        ));
    }
    commands
        .send(GuestAroundCommand::Next)
        .map_err(|_| deno_error::JsErrorBox::generic("dispatch invocation retired"))?;
    state
        .consumed_next_tokens
        .insert((session, invocation), owner);
    let session_state = state
        .dispatch_sessions
        .remove(&session)
        .expect("dispatch session was checked before removal");
    drive_dispatch(state, session, session_state)
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
fn op_record_trace(state: &mut OpState, #[serde] trace: serde_json::Value) {
    state.borrow_mut::<DomainState>().trace = Some(trace);
}

#[op2]
fn op_host_pending_child_retirement_set(
    state: &mut OpState,
    #[scoped] callback: v8::Global<v8::Function>,
) {
    state
        .borrow_mut::<DomainState>()
        .host_pending_child_retirement = Some(callback);
}

#[op2]
fn op_timer_ownership_install(
    state: &mut OpState,
    #[scoped] retire: v8::Global<v8::Function>,
    #[scoped] inventory: v8::Global<v8::Function>,
) {
    let domain = state.borrow_mut::<DomainState>();
    domain.timer_ownership_retirement = Some(retire);
    domain.node_timer_inventory = Some(inventory);
    domain.timer_owner_count = Some(0);
}

#[op2(fast)]
fn op_timer_owner_count(state: &mut OpState, #[smi] owners: u32, cancelled: bool) {
    let domain = state.borrow_mut::<DomainState>();
    domain.timer_owner_count = Some(owners as usize);
    domain.cancelled_environment_timers += usize::from(cancelled);
}

pub(crate) async fn retire_node_environment(runtime: &mut JsRuntime) -> Result<()> {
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
    let timer_result = if let Some(retire) = retire_timers {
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
fn op_host_context_factory_set(state: &mut OpState, #[scoped] factory: v8::Global<v8::Function>) {
    state.borrow_mut::<DomainState>().host_context_factory = Some(factory);
}

#[op2]
fn op_host_context_factory(state: &mut OpState) -> v8::Global<v8::Function> {
    state
        .borrow::<DomainState>()
        .host_context_factory
        .clone()
        .expect("Cordis Host Context factory is absent")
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
fn op_foreign_context_root_projection(state: &mut OpState, #[bigint] instance: u64) -> u32 {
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
        .expect("foreign Context is absent")
}

/// Resolve and retain one exact Core-owned portable Service occurrence.
///
/// The returned adapter handle is not availability truth: it owns the exact
/// Core reference, so withdrawal or replacement makes later calls stale.
#[op2]
#[serde]
fn op_context_portable_resolve(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableContractProjection,
) -> Result<PortableResolveProjection, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let (service, contract) = descriptor.into_core()?;
    let reference = match context.try_portable(&service, &contract) {
        Ok(reference) => reference,
        Err(error) => {
            return Ok(PortableResolveProjection::Error {
                error: error.into(),
            });
        }
    };
    state.next_portable_reference = state
        .next_portable_reference
        .checked_add(1)
        .expect("portable reference handle overflow");
    let handle = state.next_portable_reference;
    let previous = state.portable_references.insert(
        handle,
        PortableReferenceRecord {
            instance,
            reference: Arc::new(reference),
        },
    );
    assert!(previous.is_none(), "portable reference handle collision");
    Ok(PortableResolveProjection::Ok { reference: handle })
}

/// Invoke one previously resolved exact Core portable occurrence.
#[op2]
#[serde]
async fn op_context_portable_invoke(
    state: Rc<RefCell<OpState>>,
    reference: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableInvokeProjection, deno_error::JsErrorBox> {
    let (reference, cancelled) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        let record = domain
            .portable_references
            .get(&reference)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable reference handle"))?;
        let cancelled = domain
            .portable_activation_cancellation
            .as_ref()
            .filter(|(instance, _)| *instance == record.instance)
            .map(|(_, cancelled)| cancelled.clone());
        (Arc::clone(&record.reference), cancelled)
    };
    let packet = ValuePacket::try_from(packet)?;
    let invocation = reference.invoke(packet);
    let result = if let Some(mut cancelled) = cancelled {
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|cancelled| *cancelled) => {
                return Ok(PortableInvokeProjection::Cancelled);
            }
            result = invocation => result,
        }
    } else {
        invocation.await
    };
    match result {
        Ok(response) => Ok(PortableInvokeProjection::Ok {
            packet: PortablePacketProjection::try_from(response)?,
        }),
        Err(error) => {
            let receipt = match &error {
                PortableServiceError::Provider(failure) => failure.receipt.clone(),
                _ => None,
            };
            Ok(PortableInvokeProjection::Error {
                error: error.into(),
                receipt: receipt.map(Into::into),
            })
        }
    }
}

/// Invoke one exact portable Service occurrence with move-only capability
/// claims. Actor-local integers identify representations only; Core performs
/// the atomic generation/occurrence admission and returns intact pre-commit
/// claims on refusal.
#[op2]
#[serde]
async fn op_context_portable_invoke_call(
    state: Rc<RefCell<OpState>>,
    reference: u32,
    #[serde] packet: PortablePacketProjection,
    #[serde] owners: Vec<u32>,
    #[serde] borrows: Vec<u32>,
    #[serde] senders: Vec<u32>,
    #[serde] receivers: Vec<u32>,
) -> Result<PortableCallProjection, deno_error::JsErrorBox> {
    let packet = ValuePacket::try_from(packet)?;
    let (reference, instance, owner_records, borrow_records, sender_records, receiver_records) = {
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<DomainState>();
        let reference_record = domain
            .portable_references
            .get(&reference)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable reference handle"))?;
        let instance = reference_record.instance;
        let reference = Arc::clone(&reference_record.reference);
        let mut all_handles = BTreeSet::new();
        if owners
            .iter()
            .chain(borrows.iter())
            .chain(senders.iter())
            .chain(receivers.iter())
            .any(|handle| !all_handles.insert(*handle))
        {
            return Err(deno_error::JsErrorBox::type_error(
                "portable call repeats an actor-local representation",
            ));
        }
        let mut occurrences = HashSet::new();
        for handle in &owners {
            let record = domain
                .portable_capability_owned
                .get(handle)
                .ok_or_else(|| {
                    deno_error::JsErrorBox::type_error("stale capability owner handle")
                })?;
            if record.instance != instance || !occurrences.insert(record.owned.occurrence()) {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call owner is foreign or repeats an occurrence",
                ));
            }
        }
        for handle in &borrows {
            let record = domain
                .portable_capability_refs
                .get(handle)
                .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
            if record.instance != instance || !occurrences.insert(record.reference.occurrence()) {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call borrow is foreign or repeats an occurrence",
                ));
            }
        }
        for handle in &senders {
            let Some(record) = domain.portable_capability_senders.get(handle) else {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call sender is stale or foreign",
                ));
            };
            if record.instance != instance || Arc::strong_count(&record.sender) != 1 {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call sender is foreign or already active",
                ));
            }
        }
        for handle in &receivers {
            let Some(record) = domain.portable_capability_receivers.get(handle) else {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call receiver is stale or foreign",
                ));
            };
            if record.instance != instance || Arc::strong_count(&record.receiver) != 1 {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call receiver is foreign or already active",
                ));
            }
        }
        let owner_records = owners
            .iter()
            .map(|handle| {
                (
                    *handle,
                    domain.portable_capability_owned.remove(handle).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let borrow_records = borrows
            .iter()
            .map(|handle| {
                let reference = &domain
                    .portable_capability_refs
                    .get(handle)
                    .unwrap()
                    .reference;
                reference
                    .stage_borrow()
                    .map(|claim| (*handle, claim))
                    .map_err(|error| {
                        deno_error::JsErrorBox::generic(format!(
                            "portable borrow staging failed: {error}"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let sender_records = senders
            .iter()
            .map(|handle| {
                (
                    *handle,
                    domain.portable_capability_senders.remove(handle).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let receiver_records = receivers
            .iter()
            .map(|handle| {
                (
                    *handle,
                    domain.portable_capability_receivers.remove(handle).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        (
            reference,
            instance,
            owner_records,
            borrow_records,
            sender_records,
            receiver_records,
        )
    };

    let mut envelope = PortableCallEnvelope::new(packet.clone());
    let mut owner_metadata = Vec::with_capacity(owner_records.len());
    for (handle, record) in owner_records {
        owner_metadata.push((handle, record.provider, record.descriptor));
        envelope = match envelope.attach_transfer(record.owned.stage_transfer(packet.clone())) {
            Ok(envelope) => envelope,
            Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
        };
    }
    for (_, claim) in borrow_records {
        envelope = match envelope.attach_borrow(claim) {
            Ok(envelope) => envelope,
            Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
        };
    }
    let mut sender_metadata = Vec::with_capacity(sender_records.len());
    for (handle, record) in sender_records {
        let sender = match Arc::try_unwrap(record.sender) {
            Ok(sender) => sender,
            Err(_) => unreachable!("sender uniqueness was checked before removal"),
        };
        sender_metadata.push((handle, record.pair));
        envelope = envelope.attach_stream_sender(sender.stage_transfer());
    }
    let mut receiver_metadata = Vec::with_capacity(receiver_records.len());
    for (handle, record) in receiver_records {
        let receiver = match Arc::try_unwrap(record.receiver) {
            Ok(receiver) => receiver.into_inner(),
            Err(_) => unreachable!("receiver uniqueness was checked before removal"),
        };
        receiver_metadata.push((handle, record.pair));
        envelope = envelope.attach_stream_receiver(receiver.stage_transfer());
    }

    match reference.invoke_call(envelope).await {
        Ok(response) => Ok(PortableCallProjection::Ok {
            packet: PortablePacketProjection::try_from(response)?,
        }),
        Err(failure) => {
            let (error, recovery) = failure.into_recovery();
            let receipt = match &error {
                PortableServiceError::Provider(failure) => failure.receipt.clone(),
                _ => None,
            };
            let committed = recovery.is_none();
            if let Some(recovery) = recovery {
                let (_, owners, _, senders, receivers) = recovery.into_all_parts();
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                for ((handle, provider, descriptor), transfer) in
                    owner_metadata.into_iter().zip(owners)
                {
                    let (_, owned) = transfer.rollback();
                    domain.portable_capability_owned.insert(
                        handle,
                        PortableCapabilityOwnedRecord {
                            instance,
                            provider,
                            descriptor,
                            owned,
                        },
                    );
                }
                for ((handle, pair), sender) in sender_metadata.into_iter().zip(senders) {
                    domain.portable_capability_senders.insert(
                        handle,
                        PortableCapabilitySenderRecord {
                            instance,
                            pair,
                            sender: Arc::new(sender.rollback()),
                        },
                    );
                }
                for ((handle, pair), receiver) in receiver_metadata.into_iter().zip(receivers) {
                    domain.portable_capability_receivers.insert(
                        handle,
                        PortableCapabilityReceiverRecord {
                            instance,
                            pair,
                            receiver: Arc::new(PortableStreamReceiverLock::new(
                                receiver.rollback(),
                            )),
                        },
                    );
                }
            }
            Ok(PortableCallProjection::Error {
                error: error.into(),
                committed,
                receipt: receipt.map(Into::into),
            })
        }
    }
}

fn next_capability_handle(state: &DomainState) -> Result<u32, deno_error::JsErrorBox> {
    state
        .next_portable_capability
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
            value.checked_add(1)
        })
        .map(|previous| previous + 1)
        .map_err(|_| deno_error::JsErrorBox::generic("portable capability handle overflow"))
}

/// Issue one Core-owned move-only capability from an exact V8 generation.
#[op2]
#[serde]
fn op_context_portable_capability_issue(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let stored_descriptor = descriptor.clone();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let commands = match state
        .effect_generations
        .get(&instance)
        .map(|generation| &generation.target)
    {
        Some(EffectDispatchTarget::Actor { commands, .. }) => commands.clone(),
        _ => {
            return Err(deno_error::JsErrorBox::type_error(
                "portable JavaScript capabilities require the V8 actor",
            ));
        }
    };
    let (_, contract) = descriptor.into_core()?;
    state.next_portable_provider = state
        .next_portable_provider
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable provider handle overflow"))?;
    let provider = state.next_portable_provider;
    let handle = next_capability_handle(state)?;
    state
        .portable_providers
        .insert(provider, PortableProviderRecord { instance, callback });
    let endpoint = Arc::new(V8PortableEndpoint {
        instance,
        provider,
        commands,
        invocations: Arc::clone(
            state
                .portable_invocations
                .as_ref()
                .expect("portable invocation registry is absent"),
        ),
        capability_handles: Arc::clone(&state.next_portable_capability),
    });
    let owned = match context.issue_portable_capability(contract, endpoint) {
        Ok(owned) => owned,
        Err(error) => {
            state.portable_providers.remove(&provider);
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    state.portable_capability_owned.insert(
        handle,
        PortableCapabilityOwnedRecord {
            instance,
            provider,
            descriptor: stored_descriptor,
            owned,
        },
    );
    Ok(PortableCapabilityHandleProjection::Ok { handle })
}

/// Move one guest-owned representation through Core's non-cloneable envelope.
#[op2]
#[serde]
fn op_context_portable_capability_move(
    state: &mut OpState,
    #[bigint] instance: u64,
    handle: u32,
    #[serde] descriptor: PortableContractProjection,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .portable_capability_owned
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability owner handle"))?;
    if record.instance != instance {
        return Err(deno_error::JsErrorBox::type_error(
            "capability owner belongs to another V8 instance",
        ));
    }
    let (_, contract) = descriptor.into_core()?;
    if record.owned.contract() != &contract {
        return Ok(PortableCapabilityHandleProjection::Error {
            error: PortableCapabilityError::ContractMismatch.into(),
        });
    }
    let packet = ValuePacket::try_from(packet)?;
    if let Err(error) = packet.validate() {
        return Ok(PortableCapabilityHandleProjection::Error {
            error: PortableCapabilityError::InvalidPacket(error).into(),
        });
    }
    let replacement = next_capability_handle(state)?;
    let record = state
        .portable_capability_owned
        .remove(&handle)
        .expect("owner was validated while holding actor state");
    let envelope: PortableCapabilityEnvelope = match record.owned.into_envelope(packet) {
        Ok(envelope) => envelope,
        Err(failure) => {
            let (error, owned) = failure.into_parts();
            state.portable_capability_owned.insert(
                handle,
                PortableCapabilityOwnedRecord {
                    instance,
                    provider: record.provider,
                    descriptor: record.descriptor.clone(),
                    owned,
                },
            );
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    let (_, owned) = match envelope.take_one(&contract) {
        Ok(result) => result,
        Err(failure) => {
            let (error, envelope) = failure.into_parts();
            let (_, mut claims) = envelope.recover();
            let owned = claims
                .pop()
                .expect("V8 capability conversion starts with one owner claim");
            debug_assert!(claims.is_empty());
            state.portable_capability_owned.insert(
                handle,
                PortableCapabilityOwnedRecord {
                    instance,
                    provider: record.provider,
                    descriptor: record.descriptor.clone(),
                    owned,
                },
            );
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    state.portable_capability_owned.insert(
        replacement,
        PortableCapabilityOwnedRecord {
            instance,
            provider: record.provider,
            descriptor: record.descriptor,
            owned,
        },
    );
    Ok(PortableCapabilityHandleProjection::Ok {
        handle: replacement,
    })
}

/// Borrow one exact occurrence for the calling V8 generation.
#[op2]
#[serde]
fn op_context_portable_capability_borrow(
    state: &mut OpState,
    #[bigint] instance: u64,
    handle: u32,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let owned = state
        .portable_capability_owned
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability owner handle"))?;
    if owned.instance != instance {
        return Err(deno_error::JsErrorBox::type_error(
            "capability owner belongs to another V8 instance",
        ));
    }
    let reference = match context.borrow_portable_capability(&owned.owned) {
        Ok(reference) => reference,
        Err(error) => {
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    let reference = Arc::new(reference);
    let result = next_capability_handle(state)?;
    state.portable_capability_refs.insert(
        result,
        PortableCapabilityRefRecord {
            instance,
            reference,
        },
    );
    Ok(PortableCapabilityHandleProjection::Ok { handle: result })
}

#[op2]
#[serde]
async fn op_context_portable_capability_invoke(
    state: Rc<RefCell<OpState>>,
    reference: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableCapabilityInvokeProjection, deno_error::JsErrorBox> {
    let reference_handle = reference;
    let (reference, invocation) = {
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<DomainState>();
        domain.next_portable_capability_invocation = domain
            .next_portable_capability_invocation
            .checked_add(1)
            .ok_or_else(|| deno_error::JsErrorBox::generic("capability invocation overflow"))?;
        let invocation = domain.next_portable_capability_invocation;
        let reference = domain
            .portable_capability_refs
            .get(&reference)
            .map(|record| Arc::clone(&record.reference))
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
        (reference, invocation)
    };
    match reference.invoke(ValuePacket::try_from(packet)?).await {
        Ok(packet) => Ok(PortableCapabilityInvokeProjection::Ok {
            packet: PortablePacketProjection::try_from(packet)?,
        }),
        Err(error) => {
            let receipt = match &error {
                PortableCapabilityError::Provider(failure) => failure.receipt.clone(),
                _ => None,
            };
            Ok(PortableCapabilityInvokeProjection::Error {
                error: error.into(),
                receipt: Some(
                    receipt
                        .unwrap_or(PortableFailureReceipt {
                            invocation,
                            provider: None,
                            reference: Some(u64::from(reference_handle)),
                        })
                        .into(),
                ),
            })
        }
    }
}

#[op2]
async fn op_context_portable_capability_callback_checkpoint(
    state: Rc<RefCell<OpState>>,
) -> Result<bool, deno_error::JsErrorBox> {
    #[cfg(not(feature = "test-support"))]
    {
        let _ = state;
        return Ok(false);
    }
    #[cfg(feature = "test-support")]
    {
        let checkpoint = state
            .borrow_mut()
            .borrow_mut::<DomainState>()
            .portable_capability_callback_checkpoint
            .take();
        let Some(checkpoint) = checkpoint else {
            return Ok(false);
        };
        checkpoint.mark_entered();
        checkpoint.wait_released().await;
        Ok(true)
    }
}

#[op2]
#[serde]
async fn op_context_portable_capability_release(
    state: Rc<RefCell<OpState>>,
    handle: u32,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let record = state
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .portable_capability_owned
        .remove(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability owner handle"))?;
    let outcome = record.owned.release().await;
    state
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .portable_providers
        .remove(&record.provider);
    match outcome {
        Ok(()) => Ok(PortableCapabilityHandleProjection::Ok { handle: 0 }),
        Err(error) => Ok(PortableCapabilityHandleProjection::Error {
            error: error.into(),
        }),
    }
}

#[op2]
#[serde]
fn op_context_portable_capability_open_stream(
    state: &mut OpState,
    reference: u32,
    initial_credit: u32,
) -> Result<PortableCapabilityStreamProjection, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let (instance, reference) = state
        .portable_capability_refs
        .get(&reference)
        .map(|record| (record.instance, Arc::clone(&record.reference)))
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
    let sender_handle = next_capability_handle(state)?;
    let receiver_handle = next_capability_handle(state)?;
    state.next_portable_stream_pair = state
        .next_portable_stream_pair
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable stream pair overflow"))?;
    let pair = state.next_portable_stream_pair;
    let (sender, receiver) = match reference.open_stream(initial_credit as usize) {
        Ok(stream) => stream,
        Err(error) => {
            return Ok(PortableCapabilityStreamProjection::Error {
                error: error.into(),
            });
        }
    };
    state.portable_capability_senders.insert(
        sender_handle,
        PortableCapabilitySenderRecord {
            instance,
            pair,
            sender: Arc::new(sender),
        },
    );
    state.portable_capability_receivers.insert(
        receiver_handle,
        PortableCapabilityReceiverRecord {
            instance,
            pair,
            receiver: Arc::new(PortableStreamReceiverLock::new(receiver)),
        },
    );
    Ok(PortableCapabilityStreamProjection::Ok {
        sender: sender_handle,
        receiver: receiver_handle,
    })
}

/// Explicitly retire one actor-local borrow representation. Core occurrence
/// authority is unchanged; dropping the representation cannot release its
/// provider-owned occurrence.
#[op2(fast)]
fn op_context_portable_capability_drop_ref(
    state: &mut OpState,
    reference: u32,
) -> Result<(), deno_error::JsErrorBox> {
    state
        .borrow_mut::<DomainState>()
        .portable_capability_refs
        .remove(&reference)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
    Ok(())
}

#[op2]
#[serde]
fn op_context_portable_capability_snapshot(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<PortableCapabilitySnapshotProjection, deno_error::JsErrorBox> {
    let state = state.borrow::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let adapter_providers = state
        .portable_providers
        .values()
        .filter(|provider| provider.instance == instance)
        .count();
    context
        .portable_capability_snapshot()
        .map(|snapshot| PortableCapabilitySnapshotProjection::new(snapshot, adapter_providers))
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
async fn op_context_portable_capability_wait_checkpoint(
    state: Rc<RefCell<OpState>>,
    #[bigint] instance: u64,
    waiting_senders: u32,
    waiting_receivers: u32,
) -> Result<(), deno_error::JsErrorBox> {
    let context = state
        .borrow()
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    context
        .wait_portable_capability_checkpoint(waiting_senders as usize, waiting_receivers as usize)
        .await
        .map(|_| ())
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
#[serde]
async fn op_context_portable_capability_send(
    state: Rc<RefCell<OpState>>,
    sender: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let sender = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        let record = domain
            .portable_capability_senders
            .get(&sender)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability sender"))?;
        Arc::clone(&record.sender)
    };
    match sender.send(ValuePacket::try_from(packet)?).await {
        Ok(()) => Ok(PortableCapabilityHandleProjection::Ok { handle: 0 }),
        Err(error) => Ok(PortableCapabilityHandleProjection::Error {
            error: error.into(),
        }),
    }
}

#[op2]
#[serde]
fn op_context_portable_capability_grant(
    state: &mut OpState,
    receiver: u32,
    amount: u32,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let state = state.borrow::<DomainState>();
    let receiver = state
        .portable_capability_receivers
        .get(&receiver)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?;
    let receiver = receiver.receiver.try_lock().map_err(|_| {
        deno_error::JsErrorBox::generic("capability receiver operation is already active")
    })?;
    match receiver.grant(amount as usize) {
        Ok(()) => Ok(PortableCapabilityHandleProjection::Ok { handle: 0 }),
        Err(error) => Ok(PortableCapabilityHandleProjection::Error {
            error: error.into(),
        }),
    }
}

#[op2]
#[serde]
async fn op_context_portable_capability_recv(
    state: Rc<RefCell<OpState>>,
    receiver: u32,
) -> Result<PortableCapabilityReceiveProjection, deno_error::JsErrorBox> {
    let receiver = {
        let state = state.borrow();
        state
            .borrow::<DomainState>()
            .portable_capability_receivers
            .get(&receiver)
            .map(|record| Arc::clone(&record.receiver))
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?
    };
    let mut receiver = receiver.lock().await;
    match receiver.recv().await {
        Ok(Some(packet)) => Ok(PortableCapabilityReceiveProjection::Item {
            packet: PortablePacketProjection::try_from(packet)?,
        }),
        Ok(None) => Ok(PortableCapabilityReceiveProjection::Closed),
        Err(error) => Ok(PortableCapabilityReceiveProjection::Error {
            error: error.into(),
        }),
    }
}

fn validate_portable_stream_pair(
    state: &DomainState,
    sender: u32,
    receiver: u32,
) -> Result<(), deno_error::JsErrorBox> {
    let sender_record = state
        .portable_capability_senders
        .get(&sender)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability sender"))?;
    let receiver_record = state
        .portable_capability_receivers
        .get(&receiver)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?;
    if sender_record.instance != receiver_record.instance
        || sender_record.pair != receiver_record.pair
    {
        return Err(deno_error::JsErrorBox::type_error(
            "portable capability stream handles belong to different stream pairs",
        ));
    }
    Ok(())
}

#[cfg(feature = "test-support")]
#[op2]
#[serde]
fn op_context_portable_capability_pair_refusals(
    state: &mut OpState,
) -> Result<PortableStreamPairRefusalProjection, deno_error::JsErrorBox> {
    let state = state.borrow::<DomainState>();
    let mut pairs =
        state
            .portable_capability_senders
            .iter()
            .filter_map(|(sender, sender_record)| {
                state
                    .portable_capability_receivers
                    .iter()
                    .find(|(_, receiver)| {
                        receiver.instance == sender_record.instance
                            && receiver.pair == sender_record.pair
                    })
                    .map(|(receiver, _)| (*sender, *receiver))
            });
    let (first_sender, _) = pairs
        .next()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("first live stream pair is absent"))?;
    let (_, second_receiver) = pairs
        .next()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("second live stream pair is absent"))?;
    let cross_pair_rejected = validate_portable_stream_pair(state, first_sender, second_receiver)
        .is_err_and(|error| error.to_string().contains("different stream pairs"));
    let missing_pair_rejected = validate_portable_stream_pair(state, u32::MAX, second_receiver)
        .is_err_and(|error| error.to_string().contains("stale capability sender"));
    Ok(PortableStreamPairRefusalProjection {
        cross_pair_rejected,
        missing_pair_rejected,
    })
}

#[op2]
#[serde]
async fn op_context_portable_capability_close_stream(
    state: Rc<RefCell<OpState>>,
    sender: u32,
    receiver: u32,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let receiver = {
        let mut state = state.borrow_mut();
        let state = state.borrow_mut::<DomainState>();
        validate_portable_stream_pair(state, sender, receiver)?;
        state.portable_capability_senders.remove(&sender);
        state
            .portable_capability_receivers
            .remove(&receiver)
            .expect("stream pair was validated while holding actor state")
            .receiver
    };
    let receiver = receiver.lock().await;
    match receiver.close().await {
        Ok(()) => Ok(PortableCapabilityHandleProjection::Ok { handle: 0 }),
        Err(error) => Ok(PortableCapabilityHandleProjection::Error {
            error: error.into(),
        }),
    }
}

/// Close one transferred receiver half. A transferred sender is an
/// independent move-only claim, so no actor-local pair lookup is involved.
#[op2]
#[serde]
async fn op_context_portable_capability_close_receiver(
    state: Rc<RefCell<OpState>>,
    receiver: u32,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let receiver = state
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .portable_capability_receivers
        .remove(&receiver)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?
        .receiver;
    let receiver = Arc::try_unwrap(receiver)
        .map_err(|_| deno_error::JsErrorBox::generic("capability receiver is already active"))?
        .into_inner();
    match receiver.close().await {
        Ok(()) => Ok(PortableCapabilityHandleProjection::Ok { handle: 0 }),
        Err(error) => Ok(PortableCapabilityHandleProjection::Error {
            error: error.into(),
        }),
    }
}

/// Dispatch one generated JavaScript query through Core's authoritative EventStore.
#[op2]
#[serde]
async fn op_context_portable_event_query(
    state: Rc<RefCell<OpState>>,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableEventQueryProjection, deno_error::JsErrorBox> {
    let context = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        let Some(context) = domain
            .foreign_contexts
            .get(&instance)
            .map(|record| record.context.clone())
        else {
            return Ok(PortableEventQueryProjection::Error {
                error: PortableEventErrorProjection::stale(),
            });
        };
        context
    };
    let contract = descriptor.into_core()?;
    let packet = ValuePacket::try_from(packet)?;
    match context
        .query_portable(contract, Routing::Unscoped, packet)
        .await
    {
        Ok(QueryOutcome::Miss) => Ok(PortableEventQueryProjection::Miss),
        Ok(QueryOutcome::Answer(packet)) => Ok(PortableEventQueryProjection::Answer {
            packet: PortablePacketProjection::try_from(packet)?,
        }),
        Err(error) => {
            let registration = match &error {
                PortableEventDispatchError::Dispatch(DispatchError::Invocation(failure)) => {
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
            Ok(PortableEventQueryProjection::Error { error: projection })
        }
    }
}

/// Suspend one generated JavaScript waterfall at its invocation-owned guest tail.
#[op2]
#[serde]
async fn op_context_portable_event_waterfall_start(
    state: Rc<RefCell<OpState>>,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableEventWaterfallProjection, deno_error::JsErrorBox> {
    let context = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        let Some(context) = domain
            .foreign_contexts
            .get(&instance)
            .map(|record| record.context.clone())
        else {
            return Ok(PortableEventWaterfallProjection::Error {
                error: PortableEventErrorProjection::stale(),
            });
        };
        context
    };
    let suspension = context
        .suspend_portable_waterfall(
            descriptor.into_core()?,
            Routing::Unscoped,
            ValuePacket::try_from(packet)?,
        )
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    match suspension.drive().await {
        Ok(ForeignPortableWaterfallProgress::Tail(tail)) => {
            let packet = PortablePacketProjection::try_from(tail.args().clone())?;
            let suspension = {
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                domain.next_portable_event_waterfall = domain
                    .next_portable_event_waterfall
                    .checked_add(1)
                    .ok_or_else(|| {
                        deno_error::JsErrorBox::generic("portable waterfall identity overflow")
                    })?;
                let id = domain.next_portable_event_waterfall;
                assert!(
                    domain
                        .portable_event_waterfalls
                        .insert(id, (instance, tail))
                        .is_none()
                );
                id
            };
            Ok(PortableEventWaterfallProjection::Tail { suspension, packet })
        }
        Ok(ForeignPortableWaterfallProgress::Complete(packet)) => {
            Ok(PortableEventWaterfallProjection::Complete {
                packet: PortablePacketProjection::try_from(packet)?,
            })
        }
        Err(error) => Ok(PortableEventWaterfallProjection::Error {
            error: error.into(),
        }),
    }
}

/// Resume one exact suspended JavaScript waterfall after its generated tail ran.
#[op2]
#[serde]
async fn op_context_portable_event_waterfall_resume(
    state: Rc<RefCell<OpState>>,
    suspension: u32,
    #[serde] outcome: PortableWaterfallTailOutcomeProjection,
) -> Result<PortableEventWaterfallProjection, deno_error::JsErrorBox> {
    let tail = {
        let mut state = state.borrow_mut();
        let tail = state
            .borrow_mut::<DomainState>()
            .portable_event_waterfalls
            .remove(&suspension);
        let Some(tail) = tail else {
            return Ok(PortableEventWaterfallProjection::Error {
                error: PortableEventErrorProjection {
                    kind: "adapter",
                    message: "portable waterfall suspension is stale or already resumed".into(),
                    code: Some("portable/already-used".into()),
                    diagnostic: "opaque waterfall suspension was already consumed".into(),
                    receipt: None,
                },
            });
        };
        tail
    };
    let outcome = match outcome {
        PortableWaterfallTailOutcomeProjection::Ok { packet } => Ok(ValuePacket::try_from(packet)?),
        PortableWaterfallTailOutcomeProjection::Error { code, message } => {
            Err(PortableEventFailure { code, message })
        }
        PortableWaterfallTailOutcomeProjection::Next { receipt } => {
            let failure = {
                let mut state = state.borrow_mut();
                state
                    .borrow_mut::<DomainState>()
                    .portable_event_next_failures
                    .remove(&receipt)
                    .ok_or_else(|| {
                        deno_error::JsErrorBox::type_error(
                            "stale portable Event Next failure receipt",
                        )
                    })?
            };
            return match failure {
                PortableAroundFailure::Invocation(failure) => {
                    match tail.1.resume_invocation(failure).await {
                        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                            packet: PortablePacketProjection::try_from(packet)?,
                        }),
                        Err(error) => Ok(PortableEventWaterfallProjection::Error {
                            error: project_waterfall_error(&state, tail.0, error)?,
                        }),
                    }
                }
                PortableAroundFailure::Domain(domain) => match tail.1.resume(Err(domain)).await {
                    Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                        packet: PortablePacketProjection::try_from(packet)?,
                    }),
                    Err(error) => Ok(PortableEventWaterfallProjection::Error {
                        error: project_waterfall_error(&state, tail.0, error)?,
                    }),
                },
                PortableAroundFailure::RuntimePanic(diagnostic) => {
                    match tail.1.resume_panic(diagnostic).await {
                        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                            packet: PortablePacketProjection::try_from(packet)?,
                        }),
                        Err(error) => Ok(PortableEventWaterfallProjection::Error {
                            error: project_waterfall_error(&state, tail.0, error)?,
                        }),
                    }
                }
                PortableAroundFailure::ExecutorLifecycle(diagnostic) => {
                    match tail.1.resume_panic(diagnostic).await {
                        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                            packet: PortablePacketProjection::try_from(packet)?,
                        }),
                        Err(error) => Ok(PortableEventWaterfallProjection::Error {
                            error: project_waterfall_error(&state, tail.0, error)?,
                        }),
                    }
                }
            };
        }
        PortableWaterfallTailOutcomeProjection::Panic { diagnostic } => {
            return match tail.1.resume_panic(diagnostic).await {
                Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                    packet: PortablePacketProjection::try_from(packet)?,
                }),
                Err(error) => Ok(PortableEventWaterfallProjection::Error {
                    error: project_waterfall_error(&state, tail.0, error)?,
                }),
            };
        }
    };
    match tail.1.resume(outcome).await {
        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
            packet: PortablePacketProjection::try_from(packet)?,
        }),
        Err(error) => Ok(PortableEventWaterfallProjection::Error {
            error: project_waterfall_error(&state, tail.0, error)?,
        }),
    }
}

#[op2(fast)]
fn op_context_portable_event_consume_failure_receipt(
    state: &mut OpState,
    #[bigint] instance: u64,
    receipt: u32,
) -> bool {
    let domain = state.borrow_mut::<DomainState>();
    let Some((owner, identity)) = domain.event_failure_receipts.remove(&receipt) else {
        return false;
    };
    if owner != instance {
        domain
            .event_failure_receipts
            .insert(receipt, (owner, identity));
        return false;
    }
    domain.last_consumed_event_failure_receipt = Some((receipt, identity));
    true
}

fn register_portable_event_callback(
    state: &mut DomainState,
    instance: u64,
    descriptor: PortableEventContractProjection,
    callback: v8::Global<v8::Function>,
    kind: PortableEventCallbackKind,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let commands = match state
        .effect_generations
        .get(&instance)
        .map(|generation| &generation.target)
    {
        Some(EffectDispatchTarget::Actor { commands, .. }) => commands.clone(),
        _ => {
            return Err(deno_error::JsErrorBox::type_error(
                "portable JavaScript Event listeners require the V8 actor",
            ));
        }
    };
    #[cfg(feature = "test-support")]
    let commands = if state
        .portable_event_unavailable_instances
        .contains(&instance)
    {
        let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
        drop(receiver);
        commands
    } else {
        commands
    };
    let contract = descriptor.into_core()?;
    let actor_callback_active = state
        .portable_event_actor_callback_active
        .clone()
        .ok_or_else(|| deno_error::JsErrorBox::generic("V8 Event actor state is absent"))?;
    let registration_handle = state
        .next_portable_event_registration
        .checked_add(1)
        .ok_or_else(|| {
            deno_error::JsErrorBox::generic("portable Event registration handle overflow")
        })?;
    state.next_portable_event_callback = state
        .next_portable_event_callback
        .checked_add(1)
        .ok_or_else(|| {
            deno_error::JsErrorBox::generic("portable Event callback handle overflow")
        })?;
    let callback_id = state.next_portable_event_callback;
    let previous = state.portable_event_callbacks.insert(
        callback_id,
        PortableEventCallbackRecord {
            instance,
            callback,
            registration: None,
        },
    );
    assert!(
        previous.is_none(),
        "portable Event callback handle collision"
    );
    let registration = match kind {
        PortableEventCallbackKind::Query => context.on_portable_query(
            contract,
            Arc::new(V8PortableEventQueryEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
        PortableEventCallbackKind::Observer => context.on_portable_observer(
            contract,
            Arc::new(V8PortableEventQueryEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
        PortableEventCallbackKind::Mapper => context.on_portable_mapper(
            contract,
            Arc::new(V8PortableEventQueryEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
        PortableEventCallbackKind::Around => context.on_portable_around(
            contract,
            Arc::new(V8PortableEventAroundEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
    };
    match registration {
        Ok(registration) => {
            state.next_portable_event_registration = registration_handle;
            state
                .portable_event_callbacks
                .get_mut(&callback_id)
                .expect("portable Event callback record")
                .registration = Some(registration.correlation_id());
            let previous = state.portable_event_registrations.insert(
                registration_handle,
                PortableEventRegistrationRecord {
                    instance,
                    callback: callback_id,
                    registration: Some(registration),
                },
            );
            assert!(
                previous.is_none(),
                "portable Event registration handle collision"
            );
            Ok(PortableEventRegistrationProjection::Ok {
                registration: registration_handle,
            })
        }
        Err(error) => {
            state.portable_event_callbacks.remove(&callback_id);
            let projection = match error {
                ForeignEventRegistrationError::StaleGeneration
                | ForeignEventRegistrationError::Registration(
                    ListenerRegistrationError::InactiveContext,
                ) => PortableEventErrorProjection::stale(),
                ForeignEventRegistrationError::Registration(
                    ListenerRegistrationError::EventContractMismatch { event },
                ) => PortableEventErrorProjection {
                    kind: "contractMismatch",
                    message: format!(
                        "event `{event}` is already bound to an incompatible contract"
                    ),
                    code: None,
                    diagnostic: format!(
                        "event `{event}` is already bound to an incompatible contract"
                    ),
                    receipt: None,
                },
                ForeignEventRegistrationError::Registration(
                    ListenerRegistrationError::RuntimeEventContractMismatch { event },
                ) => PortableEventErrorProjection {
                    kind: "contractMismatch",
                    message: format!(
                        "event `{event}` is already bound to an incompatible contract"
                    ),
                    code: None,
                    diagnostic: format!(
                        "event `{event}` is already bound to an incompatible contract"
                    ),
                    receipt: None,
                },
                other => PortableEventErrorProjection {
                    kind: "registration",
                    message: other.to_string(),
                    code: None,
                    diagnostic: other.to_string(),
                    receipt: None,
                },
            };
            Ok(PortableEventRegistrationProjection::Error { error: projection })
        }
    }
}

#[op2]
#[string]
fn op_context_portable_event_registration_remove(
    state: &mut OpState,
    #[bigint] instance: u64,
    registration: u32,
) -> String {
    let domain = state.borrow_mut::<DomainState>();
    let Some(record) = domain.portable_event_registrations.get_mut(&registration) else {
        return "staleRegistration".into();
    };
    if record.instance != instance || !domain.foreign_contexts.contains_key(&instance) {
        return "staleRegistration".into();
    }
    let callback = record.callback;
    let Some(control) = record.registration.take() else {
        return "alreadyRemoved".into();
    };
    let removed = control.remove();
    domain.portable_event_callbacks.remove(&callback);
    if removed {
        "removed".into()
    } else {
        "staleRegistration".into()
    }
}

#[op2]
#[serde]
fn op_context_portable_event_on_query(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state.borrow_mut::<DomainState>(),
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Query,
    )
}

#[op2]
#[serde]
fn op_context_portable_event_on_observer(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state.borrow_mut::<DomainState>(),
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Observer,
    )
}

#[op2]
#[serde]
fn op_context_portable_event_on_mapper(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state.borrow_mut::<DomainState>(),
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Mapper,
    )
}

#[op2]
#[serde]
fn op_context_portable_event_on_around(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state.borrow_mut::<DomainState>(),
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Around,
    )
}

/// Publish one generated JavaScript callback through Core's authoritative
/// portable Service occurrence. The actor command is only the executor
/// adapter; Core remains the publication and callback-lifecycle authority.
#[op2]
#[serde]
fn op_context_portable_provide(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableProvideProjection, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let commands = match state
        .effect_generations
        .get(&instance)
        .map(|generation| &generation.target)
    {
        Some(EffectDispatchTarget::Actor { commands, .. }) => commands.clone(),
        _ => {
            return Err(deno_error::JsErrorBox::type_error(
                "portable JavaScript providers require the V8 actor",
            ));
        }
    };
    let (service, contract) = descriptor.into_core()?;
    state.next_portable_provider = state
        .next_portable_provider
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable provider handle overflow"))?;
    let provider = state.next_portable_provider;
    let previous = state
        .portable_providers
        .insert(provider, PortableProviderRecord { instance, callback });
    assert!(previous.is_none(), "portable provider handle collision");
    let endpoint = Arc::new(V8PortableEndpoint {
        instance,
        provider,
        commands,
        invocations: Arc::clone(
            state
                .portable_invocations
                .as_ref()
                .expect("portable invocation registry is absent"),
        ),
        capability_handles: Arc::clone(&state.next_portable_capability),
    });
    match context.provide_portable(service, contract, endpoint) {
        Ok(_publication) => Ok(PortableProvideProjection::Ok),
        Err(error) => {
            state.portable_providers.remove(&provider);
            Ok(PortableProvideProjection::Error {
                error: error.into(),
            })
        }
    }
}

#[op2]
fn op_context_portable_provider_dispatcher_set(
    state: &mut OpState,
    #[scoped] dispatcher: v8::Global<v8::Function>,
) {
    let previous = state
        .borrow_mut::<DomainState>()
        .portable_provider_dispatcher
        .replace(dispatcher);
    assert!(
        previous.is_none(),
        "portable provider dispatcher installed twice"
    );
}

#[op2]
#[serde]
fn op_context_portable_provider_take(
    state: &mut OpState,
) -> Result<PortableProviderInvocationProjection, deno_error::JsErrorBox> {
    state
        .borrow_mut::<DomainState>()
        .portable_provider_invocation
        .take()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("portable provider invocation is absent"))
}

#[op2]
fn op_context_portable_provider_callback(
    state: &mut OpState,
    provider: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    state
        .borrow::<DomainState>()
        .portable_providers
        .get(&provider)
        .map(|provider| provider.callback.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable provider handle"))
}

#[op2]
#[serde]
fn op_context_portable_provider_finish(
    state: &mut OpState,
    #[bigint] invocation: u64,
    #[serde] outcome: PortableProviderOutcomeProjection,
) -> Result<(), deno_error::JsErrorBox> {
    let domain = state.borrow_mut::<DomainState>();
    // A guest Promise can resolve after the actor has joined its cancelled call.
    if !domain
        .portable_invocations
        .as_ref()
        .is_some_and(|registry| registry.accepts_outcome(invocation))
    {
        return Ok(());
    }
    let outcome = match outcome {
        PortableProviderOutcomeProjection::Ok { packet } => Ok(ValuePacket::try_from(packet)?),
        PortableProviderOutcomeProjection::Error {
            code,
            message,
            receipt,
        } => Err(PortableServiceFailure {
            code,
            message,
            receipt: receipt.map(TryInto::try_into).transpose()?,
        }),
    };
    let previous = domain
        .portable_provider_outcomes
        .insert(invocation, outcome);
    if previous.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "portable provider invocation completed twice",
        ));
    }
    Ok(())
}

#[op2]
fn op_context_portable_event_dispatcher_set(
    state: &mut OpState,
    #[scoped] dispatcher: v8::Global<v8::Function>,
) {
    let previous = state
        .borrow_mut::<DomainState>()
        .portable_event_dispatcher
        .replace(dispatcher);
    assert!(
        previous.is_none(),
        "portable Event dispatcher installed twice"
    );
}

#[op2]
#[serde]
fn op_context_portable_event_take(
    state: &mut OpState,
) -> Result<PortableEventInvocationProjection, deno_error::JsErrorBox> {
    let domain = state.borrow_mut::<DomainState>();
    let invocation = domain
        .portable_event_invocation
        .take()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("portable Event invocation is absent"))?;
    domain.portable_event_active_invocation = Some(invocation.invocation);
    Ok(invocation)
}

#[op2]
fn op_context_portable_event_callback(
    state: &mut OpState,
    callback: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    let domain = state.borrow_mut::<DomainState>();
    domain.portable_event_active_callback = Some(callback);
    domain
        .portable_event_callbacks
        .get(&callback)
        .map(|callback| callback.callback.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable Event callback handle"))
}

#[op2(fast)]
fn op_context_portable_event_checkpoint(state: &mut OpState) -> bool {
    let domain = state.borrow::<DomainState>();
    let Some(callback) = domain.portable_event_active_callback else {
        return false;
    };
    let Some(instance) = domain
        .portable_event_callbacks
        .get(&callback)
        .map(|callback| callback.instance)
    else {
        return false;
    };
    let Some(checkpoint) = domain.portable_event_checkpoints.get(&instance) else {
        return false;
    };
    checkpoint.mark_entered();
    true
}

#[op2(fast)]
#[cfg(feature = "test-support")]
fn op_context_portable_pending_provider_checkpoint(state: &mut OpState, #[bigint] instance: u64) {
    state.borrow::<DomainState>().portable_event_checkpoints[&instance].mark_entered();
}

#[op2(fast)]
#[cfg(feature = "test-support")]
fn op_context_portable_waterfall_checkpoint(state: &mut OpState, #[bigint] instance: u64) -> bool {
    let domain = state.borrow::<DomainState>();
    let Some(checkpoint) = domain.portable_event_checkpoints.get(&instance) else {
        return false;
    };
    if let Some(invocations) = &domain.portable_invocations {
        invocations.snapshot.lock().live_portable_event_waterfalls =
            domain.portable_event_waterfalls.len();
    }
    checkpoint.block_actor();
    true
}

#[op2(fast)]
#[cfg(feature = "test-support")]
fn op_t109_guest_checkpoint(state: &mut OpState) -> bool {
    let domain = state.borrow::<DomainState>();
    let Some(checkpoint) = &domain.t109_guest_checkpoint else {
        return false;
    };
    checkpoint.mark_entered();
    true
}

#[op2]
#[serde]
fn op_context_portable_event_finish(
    state: &mut OpState,
    invocation: u32,
    #[serde] outcome: PortableEventCallbackOutcomeProjection,
) -> Result<(), deno_error::JsErrorBox> {
    let domain = state.borrow_mut::<DomainState>();
    if domain.portable_event_active_invocation != Some(invocation) {
        return Ok(());
    }
    let outcome = match outcome {
        PortableEventCallbackOutcomeProjection::Miss => PortableEventCallbackOutcome::Miss,
        PortableEventCallbackOutcomeProjection::Ok { packet } => {
            PortableEventCallbackOutcome::Ok(ValuePacket::try_from(packet)?)
        }
        PortableEventCallbackOutcomeProjection::Error { code, message } => {
            PortableEventCallbackOutcome::Domain(PortableEventFailure { code, message })
        }
        PortableEventCallbackOutcomeProjection::Panic { diagnostic } => {
            PortableEventCallbackOutcome::RuntimePanic(diagnostic)
        }
        PortableEventCallbackOutcomeProjection::Next { receipt } => {
            let failure = domain
                .portable_event_next_failures
                .remove(&receipt)
                .ok_or_else(|| {
                    deno_error::JsErrorBox::type_error("stale portable Event Next failure receipt")
                })?;
            PortableEventCallbackOutcome::Next(failure)
        }
    };
    if domain.portable_event_outcome.replace(outcome).is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "portable Event invocation completed twice",
        ));
    }
    Ok(())
}

#[op2]
#[serde]
async fn op_context_portable_event_next(
    state: Rc<RefCell<OpState>>,
    next: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableEventNextProjection, deno_error::JsErrorBox> {
    let capability = {
        let state = state.borrow();
        state
            .borrow::<DomainState>()
            .portable_event_next
            .get(&next)
            .cloned()
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable Event Next handle"))?
    };
    let packet = ValuePacket::try_from(packet)?;
    match capability.call(packet).await {
        Ok(packet) => Ok(PortableEventNextProjection::Ok {
            packet: PortablePacketProjection::try_from(packet)?,
        }),
        Err(PortableNextError::AlreadyUsed) => Ok(PortableEventNextProjection::Error {
            error: PortableEventErrorProjection {
                kind: "nextAlreadyUsed",
                message: "portable Event continuation was already used".into(),
                code: None,
                diagnostic: "portable Event continuation was already used".into(),
                receipt: None,
            },
            receipt: None,
        }),
        Err(PortableNextError::InvalidPacket(error)) => Ok(PortableEventNextProjection::Error {
            error: PortableEventErrorProjection {
                kind: "invalidPacket",
                message: error.to_string(),
                code: None,
                diagnostic: error.to_string(),
                receipt: None,
            },
            receipt: None,
        }),
        Err(PortableNextError::Invocation(failure)) => {
            let projection = if let Some(domain) = failure.portable_failure() {
                PortableEventErrorProjection {
                    kind: "listenerDomain",
                    message: domain.message.clone(),
                    code: Some(domain.code.clone()),
                    diagnostic: failure.diagnostic().into(),
                    receipt: None,
                }
            } else {
                PortableEventErrorProjection {
                    kind: "downstreamInvocation",
                    message: failure.to_string(),
                    code: None,
                    diagnostic: failure.diagnostic().into(),
                    receipt: None,
                }
            };
            let receipt = {
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                domain.next_portable_event_next_failure = domain
                    .next_portable_event_next_failure
                    .checked_add(1)
                    .ok_or_else(|| {
                        deno_error::JsErrorBox::generic("Next failure receipt overflow")
                    })?;
                let receipt = domain.next_portable_event_next_failure;
                let previous = domain
                    .portable_event_next_failures
                    .insert(receipt, PortableAroundFailure::Invocation(failure));
                assert!(previous.is_none(), "Next failure receipt collision");
                receipt
            };
            Ok(PortableEventNextProjection::Error {
                error: projection,
                receipt: Some(receipt),
            })
        }
        Err(error) => Ok(PortableEventNextProjection::Error {
            error: PortableEventErrorProjection {
                kind: "next",
                message: error.to_string(),
                code: None,
                diagnostic: error.to_string(),
                receipt: None,
            },
            receipt: None,
        }),
    }
}

#[op2(fast)]
fn op_context_service_has(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    strict: bool,
) -> i32 {
    let state = state.borrow::<DomainState>();
    let Some(record) = state.foreign_contexts.get(&instance) else {
        return -1;
    };
    let name = ServiceName::new(name);
    match record
        .context
        .try_executor_local(&name, &service_contract())
        .and_then(|reference| reference.value())
    {
        Ok(value) if state.service_values.contains_key(&value) => {
            let provider = &state.service_values[&value];
            if strict
                && service_provider_state(state, provider.instance) != Some(FiberState::Active)
            {
                0
            } else {
                1
            }
        }
        Ok(_) => -1,
        Err(ExecutorLocalLookupError::Unavailable { .. }) => 0,
        Err(_) => -1,
    }
}

#[op2]
fn op_context_service_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    strict: bool,
) -> v8::Local<'s, v8::Value> {
    let state = state.borrow::<DomainState>();
    let value = state
        .foreign_contexts
        .get(&instance)
        .and_then(|record| {
            record
                .context
                .try_executor_local(&ServiceName::new(name), &service_contract())
                .and_then(|reference| reference.value())
                .ok()
        })
        .and_then(|value| state.service_values.get(&value))
        .filter(|provider| {
            !strict || service_provider_state(state, provider.instance) == Some(FiberState::Active)
        });
    match value {
        Some(value) => v8::Local::new(scope, &value.value),
        None => v8::undefined(scope).into(),
    }
}

#[op2]
fn op_context_service_provide(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> i32 {
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return -1;
        };
        record.context.clone()
    };
    let name = ServiceName::new(name);
    let contract = service_contract();
    let bound = match context.bind_executor_local_value(contract.clone()) {
        Ok(bound) => bound,
        Err(_) => return -1,
    };
    match context.provide_executor_local(name, contract, bound.clone()) {
        Ok(_publication) => {
            state
                .borrow_mut::<DomainState>()
                .service_values
                .insert(bound, ServiceValueRecord { instance, value });
            0
        }
        Err(ExecutorLocalPublishError::DuplicatePublication { .. }) => 1,
        Err(ExecutorLocalPublishError::ContractMismatch { .. }) => 2,
        Err(_) => -1,
    }
}

#[op2]
fn op_context_service_set(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> i32 {
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return -1;
        };
        record.context.clone()
    };
    let name = ServiceName::new(name);
    let contract = service_contract();
    let bound = match context.bind_executor_local_value(contract.clone()) {
        Ok(bound) => bound,
        Err(_) => return -1,
    };
    match context.set_executor_local(name, contract, bound.clone()) {
        Ok(previous) => {
            let state = state.borrow_mut::<DomainState>();
            state.service_values.remove(&previous);
            state
                .service_values
                .insert(bound, ServiceValueRecord { instance, value });
            0
        }
        Err(ExecutorLocalSetError::Unavailable { .. }) => 1,
        Err(ExecutorLocalSetError::ForeignProvider { .. }) => 2,
        Err(ExecutorLocalSetError::ContractMismatch { .. }) => 3,
        Err(_) => -1,
    }
}

#[op2]
fn op_foreign_root_service_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &mut OpState,
    root_projection: u32,
    #[string] name: String,
) -> v8::Local<'s, v8::Value> {
    let state = state.borrow::<DomainState>();
    let name = ServiceName::new(name);
    let contract = service_contract();
    let value = state
        .foreign_contexts
        .values()
        .filter(|record| record.root_projection == root_projection)
        .find_map(|record| {
            record
                .context
                .capability()
                .try_root_executor_local(&name, &contract)
                .ok()
        })
        .and_then(|value| state.service_values.get(&value));
    match value {
        Some(value) => v8::Local::new(scope, &value.value),
        None => v8::undefined(scope).into(),
    }
}

#[op2(fast)]
fn op_context_root_service_has(
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
    _strict: bool,
) -> i32 {
    let state = state.borrow::<DomainState>();
    let Some(record) = state.handles.get(&handle) else {
        return -1;
    };
    let Ok(context) = capture_foreign_context(&record.context) else {
        return -1;
    };
    let name = ServiceName::new(name);
    match context
        .try_executor_local(&name, &service_contract())
        .and_then(|reference| reference.value())
    {
        Ok(value) if state.service_values.contains_key(&value) => 1,
        Ok(_) => -1,
        Err(ExecutorLocalLookupError::Unavailable { .. }) => 0,
        Err(_) => -1,
    }
}

#[op2]
fn op_context_root_service_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
) -> v8::Local<'s, v8::Value> {
    let state = state.borrow::<DomainState>();
    let value = state
        .handles
        .get(&handle)
        .and_then(|record| capture_foreign_context(&record.context).ok())
        .and_then(|context| {
            context
                .try_executor_local(&ServiceName::new(name), &service_contract())
                .and_then(|reference| reference.value())
                .ok()
        })
        .and_then(|value| state.service_values.get(&value));
    match value {
        Some(value) => v8::Local::new(scope, &value.value),
        None => v8::undefined(scope).into(),
    }
}

#[op2]
fn op_context_root_service_provide(
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> u32 {
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.handles.get(&handle) else {
            return 0;
        };
        let Ok(context) = capture_foreign_context(&record.context) else {
            return 0;
        };
        context
    };
    let contract = service_contract();
    let Ok(bound) = context.bind_executor_local_value(contract.clone()) else {
        return 0;
    };
    let Ok(publication) =
        context.provide_executor_local(ServiceName::new(name), contract, bound.clone())
    else {
        return 0;
    };
    let state = state.borrow_mut::<DomainState>();
    state.next_root_service_publication = state
        .next_root_service_publication
        .checked_add(1)
        .expect("root Service publication token overflow");
    let token = state.next_root_service_publication;
    state.service_values.insert(
        bound,
        ServiceValueRecord {
            instance: u64::from(handle),
            value,
        },
    );
    state.root_service_publications.insert(token, publication);
    token
}

#[op2(fast)]
fn op_context_root_service_remove(state: &mut OpState, token: u32) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(publication) = state.root_service_publications.remove(&token) else {
        return false;
    };
    publication.remove().is_ok()
}

#[op2]
fn op_context_root_service_set(
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> i32 {
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.handles.get(&handle) else {
            return -1;
        };
        let Ok(context) = capture_foreign_context(&record.context) else {
            return -1;
        };
        context
    };
    let contract = service_contract();
    let Ok(bound) = context.bind_executor_local_value(contract.clone()) else {
        return -1;
    };
    match context.set_executor_local(ServiceName::new(name), contract, bound.clone()) {
        Ok(previous) => {
            let state = state.borrow_mut::<DomainState>();
            state.service_values.remove(&previous);
            state.service_values.insert(
                bound,
                ServiceValueRecord {
                    instance: u64::from(handle),
                    value,
                },
            );
            0
        }
        Err(ExecutorLocalSetError::Unavailable { .. }) => 1,
        Err(ExecutorLocalSetError::ForeignProvider { .. }) => 2,
        Err(ExecutorLocalSetError::ContractMismatch { .. }) => 3,
        Err(_) => -1,
    }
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
) -> bool {
    let domain = state.borrow_mut::<DomainState>();
    if domain.loader_entries.contains_key(&id)
        || (!domain.child_records.contains_key(&child)
            && !domain.pending_child_records.contains_key(&child))
    {
        return false;
    }
    domain
        .loader_entries
        .insert(id, LoaderEntryRecord { child, name });
    true
}

#[op2]
#[serde]
fn op_loader_entry_resolve(
    state: &mut OpState,
    #[string] id: String,
) -> Option<LoaderEntryProjection> {
    state
        .borrow::<DomainState>()
        .loader_entries
        .get(&id)
        .map(|entry| LoaderEntryProjection {
            id,
            name: entry.name.clone(),
            child: entry.child,
        })
}

#[op2]
#[serde]
fn op_loader_entry_entries(state: &mut OpState) -> Vec<LoaderEntryProjection> {
    state
        .borrow::<DomainState>()
        .loader_entries
        .iter()
        .map(|(id, entry)| LoaderEntryProjection {
            id: id.clone(),
            name: entry.name.clone(),
            child: entry.child,
        })
        .collect()
}

#[op2(fast)]
fn op_loader_entry_remove(state: &mut OpState, #[string] id: String) -> bool {
    state
        .borrow_mut::<DomainState>()
        .loader_entries
        .remove(&id)
        .is_some()
}

#[op2]
#[serde]
fn op_context_mixin_register(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] source: String,
    #[serde] entries: Vec<(String, String)>,
) -> ForeignMixinRegisterOutcome {
    let projection_count = entries.len();
    let context = state
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .expect("foreign Context is absent")
        .context
        .clone();
    let registration = match context.register_mixin(source, entries) {
        Ok(registration) => registration,
        Err(ForeignMixinError::TargetOccupied { target }) => {
            return ForeignMixinRegisterOutcome {
                token: 0,
                conflict: Some(target),
            };
        }
        Err(error) => panic!("core refused mixin registration: {error}"),
    };
    let state = state.borrow_mut::<DomainState>();
    state.next_mixin = state
        .next_mixin
        .checked_add(1)
        .expect("mixin token overflow");
    let token = state.next_mixin;
    state
        .foreign_mixin_registrations
        .insert(token, (instance, projection_count, registration));
    ForeignMixinRegisterOutcome {
        token,
        conflict: None,
    }
}

#[op2(fast)]
fn op_context_mixin_remove(state: &mut OpState, #[bigint] instance: u64, token: u32) -> bool {
    let registration = state
        .borrow_mut::<DomainState>()
        .foreign_mixin_registrations
        .remove(&token);
    match registration {
        Some((owner, _, registration)) if owner == instance => registration.dispose(),
        Some(registration) => {
            state
                .borrow_mut::<DomainState>()
                .foreign_mixin_registrations
                .insert(token, registration);
            false
        }
        None => false,
    }
}

#[op2]
#[serde]
fn op_context_mixin_resolve(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] target: String,
) -> Option<ForeignMixinProjection> {
    let context = state
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)?
        .context
        .clone();
    context
        .resolve_mixin(&target)
        .ok()?
        .map(|mixin| ForeignMixinProjection {
            source: mixin.source().to_owned(),
            key: mixin.key().to_owned(),
        })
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
) -> v8::Global<v8::Function> {
    state
        .borrow_mut::<DomainState>()
        .function_plugin_effects
        .remove(&instance)
        .expect("function Plugin effect is absent")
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
fn op_prepared_config_get(state: &mut OpState, #[bigint] prepared: u64) -> v8::Global<v8::Value> {
    state
        .borrow::<DomainState>()
        .prepared_config_values
        .get(&prepared)
        .cloned()
        .expect("prepared config value is absent")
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
        op_host_exception_observe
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
        vec![cordis_js_exact_domain::init(), cordis_core_bridge::init()]
    }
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
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    domain.retire_foreign_event_context(instance);
    domain.remove_portable_references(instance);
    domain.remove_portable_providers(instance);
    domain.remove_portable_capabilities(instance);
    domain.remove_portable_event_callbacks(instance);
    domain
        .portable_event_waterfalls
        .retain(|_, (owner, _)| *owner != instance);
    domain
        .service_values
        .retain(|_, value| value.instance != instance);
    domain
        .foreign_mixin_registrations
        .retain(|_, (owner, _, _)| *owner != instance);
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

#[derive(Default)]
struct CompatibilityModuleLoader {
    node_t059: bool,
    node_resolver: Option<Arc<node_host::Resolver>>,
    cjs_support: Option<Arc<node_host::CjsSupport>>,
    host_modules: BTreeMap<String, ModuleSpecifier>,
}

thread_local! {
    static ACTIVE_PACKAGE_GRAPHS: RefCell<Vec<(PreparedPackageGraph, usize)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn install_package_graph(graph: Option<PreparedPackageGraph>) -> anyhow::Result<()> {
    ACTIVE_PACKAGE_GRAPHS.with(|active| {
        let Some(graph) = graph else { return Ok(()) };
        let mut active = active.borrow_mut();
        if let Some(url) = active
            .iter()
            .find_map(|(existing, _)| existing.conflicts_with(&graph))
        {
            anyhow::bail!("prepared graph URL collision has mismatched immutable source: {url}");
        }
        if let Some((_, owners)) = active.iter_mut().find(|(existing, _)| existing == &graph) {
            *owners += 1;
        } else {
            active.push((graph, 1));
        }
        Ok(())
    })
}

pub(crate) fn uninstall_package_graph(graph: &PreparedPackageGraph) {
    ACTIVE_PACKAGE_GRAPHS.with(|active| {
        let mut active = active.borrow_mut();
        if let Some(index) = active.iter().position(|(existing, _)| existing == graph) {
            if active[index].1 == 1 {
                active.remove(index);
            } else {
                active[index].1 -= 1;
            }
        }
    });
}

impl ModuleLoader for CompatibilityModuleLoader {
    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        let resolved = self.resolve_module(specifier, referrer, kind)?;
        #[cfg(all(test, feature = "dsh-host"))]
        d07::record_edge(referrer, specifier, resolved.as_str());
        Ok(resolved)
    }

    fn load(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        let response = self.load_module(module_specifier, maybe_referrer, options);
        #[cfg(all(test, feature = "dsh-host"))]
        let response = d07::record_load(module_specifier, response);
        response
    }
}

#[cfg(all(test, feature = "dsh-host"))]
mod d07;

impl CompatibilityModuleLoader {
    fn resolve_module(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        if self.node_t059 && specifier.starts_with("node:") {
            return ModuleSpecifier::parse(specifier).map_err(ModuleLoaderError::from_err);
        }
        if !self.node_t059
            && let Some(result) = ACTIVE_PACKAGE_GRAPHS.with(|active| {
                active.borrow().iter().find_map(|(graph, _)| {
                    if graph.source(referrer).is_some() {
                        Some(graph.resolve(specifier, referrer))
                    } else {
                        None
                    }
                })
            })
        {
            return result.map_err(|error| ModuleLoaderError::type_error(error.to_string()));
        }
        if specifier == "cordis" {
            return ModuleSpecifier::parse(PUBLIC_SPECIFIER).map_err(ModuleLoaderError::from_err);
        }
        if specifier == "@cordisjs/loader" {
            return ModuleSpecifier::parse(LOADER_SPECIFIER).map_err(ModuleLoaderError::from_err);
        }
        if let Some(module) = self.host_modules.get(specifier) {
            return Ok(module.clone());
        }
        if let Some(resolver) = &self.node_resolver
            && referrer.starts_with("file:")
        {
            let referrer = ModuleSpecifier::parse(referrer).map_err(ModuleLoaderError::from_err)?;
            return resolver
                .resolve(
                    specifier,
                    &referrer,
                    node_resolver::ResolutionMode::Import,
                    node_resolver::NodeResolutionKind::Execution,
                )
                .map_err(ModuleLoaderError::from_err)?
                .into_url()
                .map_err(ModuleLoaderError::from_err);
        }
        if specifier.starts_with("node:") {
            return Err(ModuleLoaderError::type_error(format!(
                "environment profile \"{MINIMAL_ENVIRONMENT_PROFILE}\" does not provide module \"{specifier}\""
            )));
        }
        resolve_import(specifier, referrer).map_err(ModuleLoaderError::from_err)
    }

    fn load_module(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        if !self.node_t059
            && let Some(source) = ACTIVE_PACKAGE_GRAPHS.with(|active| {
                active
                    .borrow()
                    .iter()
                    .find_map(|(graph, _)| graph.source(module_specifier.as_str()))
            })
        {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::Bytes(source.into()),
                module_specifier,
                None,
            )));
        }
        if let Some(source) = match module_specifier.as_str() {
            PUBLIC_SPECIFIER => Some(PUBLIC_SOURCE),
            PORTABLE_SPECIFIER => Some(PORTABLE_SOURCE),
            _ => None,
        } {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(source.to_owned().into()),
                module_specifier,
                None,
            )));
        }
        if module_specifier.as_str() == HOST_SPECIFIER {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(host_source().into_owned().into()),
                module_specifier,
                None,
            )));
        }
        if module_specifier.as_str() == LOADER_SPECIFIER {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(LOADER_SOURCE.to_owned().into()),
                module_specifier,
                None,
            )));
        }
        if let Some(cjs) = &self.cjs_support
            && module_specifier.scheme() == "file"
        {
            match cjs.is_cjs(module_specifier) {
                Ok(true) => {
                    let specifier = module_specifier.clone();
                    let cjs = cjs.clone();
                    return ModuleLoadResponse::Async(Box::pin(async move {
                        let path = specifier
                            .to_file_path()
                            .map_err(|_| ModuleLoaderError::type_error("invalid file URL"))?;
                        let source = std::fs::read(path).map_err(ModuleLoaderError::from_err)?;
                        let source = String::from_utf8_lossy(&source).into_owned();
                        let translated = cjs
                            .translate(&specifier, source)
                            .await
                            .map_err(ModuleLoaderError::from_err)?;
                        Ok(ModuleSource::new(
                            ModuleType::JavaScript,
                            ModuleSourceCode::String(translated.into()),
                            &specifier,
                            None,
                        ))
                    }));
                }
                Ok(false) => {}
                Err(error) => {
                    return ModuleLoadResponse::Sync(Err(ModuleLoaderError::from_err(error)));
                }
            }
        }
        FsModuleLoader.load(module_specifier, maybe_referrer, options)
    }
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
    JsRuntime::new(RuntimeOptions {
        module_loader: Some(Rc::new(CompatibilityModuleLoader::default())),
        extensions: domain_extensions(),
        ..Default::default()
    })
}

pub(crate) fn compatibility_node_worker(
    host_modules: BTreeMap<String, ModuleSpecifier>,
) -> (deno_runtime::worker::MainWorker, node_host::PackageResolver) {
    use deno_runtime::worker::{MainWorker, WorkerOptions, WorkerServiceOptions};
    let main_module = ModuleSpecifier::parse("cordis:compatibility-domain")
        .expect("compatibility domain main module is a URL");
    let mut options = WorkerOptions::default();
    options.bootstrap.argv0 = std::env::args().next();
    options.bootstrap.args = std::env::args().skip(1).collect();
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
    let resolver = node_services.node_resolver.clone();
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
        module_loader: Rc::new(CompatibilityModuleLoader {
            node_t059: true,
            node_resolver: Some(resolver),
            cjs_support: Some(cjs_support),
            host_modules,
        }),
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
    (
        MainWorker::bootstrap_from_options(&main_module, services, options),
        package_resolver,
    )
}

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
        cleanup_us: domain.cleanup_us.clone(),
    };
    domain.cleanup_us.clear();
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
) {
    let replaced = state
        .borrow_mut::<DomainState>()
        .correlated_traces
        .insert(correlation, trace);
    assert!(replaced.is_none(), "trace correlation is already settled");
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
fn op_loader_managed_enabled(state: &mut OpState) -> bool {
    state.borrow::<DomainState>().managed_loader.is_some()
}

#[op2]
#[string]
async fn op_loader_managed_begin_update(
    state: Rc<RefCell<OpState>>,
    #[string] id: String,
    #[serde] config: serde_json::Value,
) -> Result<String, deno_error::JsErrorBox> {
    let bridge = state
        .borrow()
        .borrow::<DomainState>()
        .managed_loader
        .clone()
        .ok_or_else(|| deno_error::JsErrorBox::generic("managed Loader authority is absent"))?;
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

/// Retire disposed pending children and release the closed Domain's projection caches.
/// The actor calls this after it stops accepting commands.
pub(crate) fn retire_terminal_domain_projections(
    runtime: &mut JsRuntime,
) -> Option<v8::Global<v8::Function>> {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    let disposed = domain
        .child_records
        .iter()
        .filter_map(|(child, record)| record.context.dispose_complete().then_some(*child))
        .chain(
            domain
                .pending_child_records
                .iter()
                .filter_map(|(child, record)| {
                    cordis_core::__internal::foreign_dispose_complete(&record.handle)
                        .then_some(*child)
                }),
        )
        .collect::<Vec<_>>();
    for child in disposed {
        if let Some(outcome) = retire_child_projections(domain, child).outcome {
            domain
                .retired_children
                .registry_identities
                .extend(outcome.released_registry_identities);
            domain.retired_children.children.extend(
                outcome
                    .released_children
                    .into_iter()
                    .map(|id| id.to_string()),
            );
        }
    }
    if domain.child_records.is_empty()
        && domain.pending_child_records.is_empty()
        && domain.child_external_effect_pending.is_empty()
        && domain.child_effect_replies.is_empty()
        && domain
            .child_external_effect_rx
            .as_ref()
            .is_some_and(|receiver| {
                receiver
                    .try_lock()
                    .is_some_and(|receiver| receiver.is_empty())
            })
    {
        domain.child_external_effect_tx.take();
        domain.child_external_effect_rx.take();
    }
    // Foreign roots have no explicit-runtime release callback. Their caches
    // belong to the Domain and can be released after the last owner is gone.
    domain.retire_terminal_projections = domain.handles.is_empty()
        && domain.runtime_handles.is_empty()
        && domain.runtime_owners.is_empty()
        && domain.foreign_contexts.is_empty()
        && domain.child_records.is_empty()
        && domain.pending_child_records.is_empty();
    if domain.retire_terminal_projections {
        domain.registry_identities.clear();
        domain.root_projections.clear();
        domain.child_realms.clear();
        domain.fiber_projections.clear();
    }
    if domain.retired_children.children.is_empty() && !domain.retire_terminal_projections {
        None
    } else {
        domain.host_pending_child_retirement.clone()
    }
}

pub(crate) fn observe_domain_ledger(runtime: &mut JsRuntime) -> Value {
    let state = runtime.op_state();
    let state = state.borrow();
    let domain = state.borrow::<DomainState>();
    let mut ledger = domain.terminal_ledger();
    let timer_owners = domain.timer_owner_count;
    let node_timer_inventory = domain.node_timer_inventory.clone();
    let mut fetch_bodies = 0;
    let mut fetch_readers = 0;
    let mut fetch_requests = 0;
    for (id, name) in state.resource_table.names() {
        match name.as_ref() {
            "fetchResponse" => {
                fetch_bodies += 1;
                let response = state
                    .resource_table
                    .get::<deno_fetch::FetchResponseResource>(id)
                    .expect("Deno fetchResponse resource type");
                let reader = deno_core::RcRef::map(&response, |response| &response.response_reader);
                // A read holds the exclusive borrow while it drives the body stream.
                if reader.try_borrow().is_none_or(|reader| {
                    matches!(*reader, deno_fetch::FetchResponseReader::BodyReader(_))
                }) {
                    fetch_readers += 1;
                }
            }
            // Sending takes the request resource out of the table. The cancel
            // handle remains owned by fetch until that request has settled.
            "fetchRequest" | "fetchCancelHandle" => fetch_requests += 1,
            _ => {}
        }
    }
    ledger.fetch_bodies = Some(fetch_bodies);
    ledger.fetch_readers = Some(fetch_readers);
    drop(state);

    use deno_core::stats::{RuntimeActivity, RuntimeActivityStatsFilter};
    let activity = runtime
        .runtime_activity_stats_factory()
        .capture(
            &RuntimeActivityStatsFilter::default()
                .with_timers()
                .with_ops(),
        )
        .dump();
    let mut environment_timers = BTreeSet::new();
    for entry in activity.active {
        match entry {
            RuntimeActivity::Timer(id, _) | RuntimeActivity::Interval(id, _) => {
                environment_timers.insert(id);
            }
            RuntimeActivity::AsyncOp(_, _, "op_fetch_send") => fetch_requests += 1,
            _ => {}
        }
    }
    // Deno's activity stats omit Node system timeouts. Merge their IDs with
    // the stats, leaving the count unknown if the inventory cannot be read.
    ledger.environment_timers = match node_timer_inventory {
        Some(inventory) => {
            use futures::FutureExt;
            runtime
                .call(&inventory)
                .now_or_never()
                .and_then(Result::ok)
                .and_then(|ids| {
                    deno_core::scope!(scope, runtime);
                    let ids = v8::Local::new(scope, ids);
                    deno_core::serde_v8::from_v8::<Vec<usize>>(scope, ids).ok()
                })
                .map(|ids| {
                    environment_timers.extend(ids);
                    environment_timers.len()
                })
        }
        None => Some(environment_timers.len()),
    };
    ledger.fetch_requests = Some(fetch_requests);
    let mut receipt = serde_json::to_value(ledger).expect("resource ledger serializes");
    receipt["environmentTimerOwners"] = serde_json::json!(timer_owners);
    receipt["nativeDescriptorReaders"] = Value::Null;
    receipt["nativeDescriptorWriters"] = Value::Null;
    #[cfg(target_os = "linux")]
    if let Some(registry) = native_descriptors::registry(runtime) {
        receipt["nativeDescriptorReaders"] = Value::from(registry.len());
        receipt["nativeDescriptorWriters"] = Value::from(registry.writer_len());
    }
    receipt
}

#[cfg(feature = "test-support")]
pub(crate) fn observe_verifier_resources(runtime: &mut JsRuntime) -> Value {
    use deno_core::stats::{RuntimeActivity, RuntimeActivityStatsFilter};
    let mut ledger = observe_domain_ledger(runtime);
    if !ledger["environmentTimerOwners"].is_null() {
        let state = runtime.op_state();
        let state = state.borrow();
        ledger["cancelledEnvironmentTimers"] = state
            .borrow::<DomainState>()
            .cancelled_environment_timers
            .into();
    }
    let activity = runtime
        .runtime_activity_stats_factory()
        .capture(&RuntimeActivityStatsFilter::default().with_ops())
        .dump();
    ledger["filesystemInFlight"] = activity
        .active
        .iter()
        .filter(
            |entry| matches!(entry, RuntimeActivity::AsyncOp(_, _, op) if op.starts_with("op_fs_")),
        )
        .count()
        .into();
    ledger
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
