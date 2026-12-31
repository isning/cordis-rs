//! Wasmtime Component Model lifecycle prototype for issue 105.
//!
//! Wasmtime owns guest allocation and ABI transport. Cordis remains the only
//! owner of Fibers, registrations, effects, rollback and terminal cleanup.

#![allow(missing_docs)]

use cordis_core::__internal::{
    PortableAdmittedCall, PortableCallEnvelope, PortableCapabilityCleanup, PortableCapabilityError,
    PortableCapabilityOwned, PortableCapabilityRef, PortableStartedOperation,
    PortableStreamReceiver, PortableStreamSender, PortableTerminalReceipt,
};
use cordis_core::Service;
use cordis_core::event::{
    DispatchError, Event, InvocationFailure as CoreInvocationFailure, InvocationFailureKind,
    ListenerOptions, ListenerRegistration, ListenerRegistrationId, PortableAroundFailure,
    PortableEventContract as CorePortableEventContract, PortableEventFailure, PortableNext,
    PortableNextError, QueryOutcome as CoreQueryOutcome, Routing, mapper, responder,
};
use cordis_core::service::{
    PortableCallReservation, PortableContract as CorePortableContract, PortableExecutionDomain,
    PortableServiceEndpoint, PortableServiceError, PortableServiceFailure, PortableServiceFuture,
    PortableServiceRef, PortableValueNode as CorePortableValueNode, ServiceName,
    ValuePacket as CoreValuePacket,
};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPortableWaterfallTail, PluginExecutor,
    PortableEventDispatchError, PortableWaterfallSuspensionError,
};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use wasmtime::component::{Component, HasSelf, Linker, Resource, ResourceTable};
use wasmtime::{Config, Engine, Store, Trap, UpdateDeadline};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxView, WasiView};

mod capability_host;
#[cfg(test)]
use capability_host::capability_error;

mod service_host;
#[cfg(test)]
use service_host::portable_error;
use service_host::{portable_packet_request, portable_request, portable_response};

mod event_host;
#[cfg(test)]
use event_host::portable_event_registration_error;

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
pub(crate) mod test_harness;

wasmtime::component::bindgen!({
    path: "wit",
    world: "plugin-with-event-registration",
    imports: { default: async | trappable },
    exports: { default: async },
});

use self::{PluginWithEventRegistration as Plugin, PluginWithEventRegistrationPre as PluginPre};

pub use cordis::plugin::types::{
    AttachmentEntry, AttachmentOwnership, EventDeclaration, PortableContract, ServiceDeclaration,
};
pub use cordis::plugin::types::{ValueNode, ValuePacket};

pub const WASMTIME_VERSION: &str = "50.0.1";
pub const WIT_PACKAGE: &str = "cordis:plugin@0.1.0";
pub const BASE_WORLD: &str = "cordis:plugin/plugin@0.1.0";
pub const TYPES_INTERFACE: &str = "cordis:plugin/types@0.1.0";
pub const CONTEXT_INTERFACE: &str = "cordis:plugin/context@0.1.0";
pub const SERVICE_INTERFACE: &str = "cordis:plugin/service@0.1.0";
pub const EVENT_INTERFACE: &str = "cordis:plugin/event@0.1.0";
pub const PORTABLE_EVENT_INTERFACE: &str = "cordis:plugin/portable-event@0.1.0";
pub const EFFECT_INTERFACE: &str = "cordis:plugin/effect@0.1.0";
pub const GUEST_INTERFACE: &str = "cordis:plugin/guest-plugin@0.1.0";
pub const VALUE_PACKET_SCHEMA: &str = "cordis:value-packet@0.1.0";

// WIT resources expose a Store-local `u32` representation. This opaque token
// must not encode the Engine-wide generation identity, which is a `u64`.
const CONTEXT_RESOURCE_REP: u32 = 1;

#[derive(Clone)]
pub struct WasmInputService(pub ValuePacket);
impl Service for WasmInputService {
    const NAME: &'static str = "cordis.wasm.input";
}
#[derive(Clone)]
pub struct WasmOutputService(pub ValuePacket);
impl Service for WasmOutputService {
    const NAME: &'static str = "cordis.wasm.output";
}
pub struct WasmQueryEvent;
impl Event for WasmQueryEvent {
    const NAME: &'static str = "cordis.wasm.query";
    type Args = ValuePacket;
    type Output = ValuePacket;
}
pub struct WasmFlowEvent;
impl Event for WasmFlowEvent {
    const NAME: &'static str = "cordis.wasm.flow";
    type Args = ValuePacket;
    type Output = ValuePacket;
}

#[derive(Clone, Debug)]
pub struct WasmOperationContracts {
    pub services: Vec<ServiceDeclaration>,
    pub events: Vec<EventDeclaration>,
    pub effects: Vec<u32>,
}

#[derive(Clone, Debug)]
pub struct WasmPluginConfig {
    pub bytes: Arc<[u8]>,
    pub plugin_id: String,
    pub world: String,
    pub value_schema: String,
    pub operations: WasmOperationContracts,
    pub initial_config: ValuePacket,
    pub control: Option<WasmGenerationControlPort>,
}

#[derive(Clone)]
pub struct WasmDefinition {
    pre: PluginPre<HostState>,
    declaration: Arc<Declaration>,
    engine: WasmEngine,
}

impl std::fmt::Debug for WasmDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WasmDefinition")
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct Declaration {
    plugin_id: String,
    operations: WasmOperationContracts,
    initial_config: ValuePacket,
    control: Option<WasmGenerationControlPort>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureKind {
    Guest,
    Trap,
    Abi,
    Host,
    Cancelled,
}

#[derive(Debug, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct WasmError {
    pub kind: FailureKind,
    pub message: String,
    #[source]
    source: Option<Box<WasmtimeSource>>,
}

#[derive(Debug)]
struct WasmtimeSource(wasmtime::Error);

impl fmt::Display for WasmtimeSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl StdError for WasmtimeSource {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.0.as_ref())
    }
}

impl WasmError {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
        }
    }

    fn engine(error: wasmtime::Error) -> Self {
        let message = format!("{error:#}");
        let kind = if error.downcast_ref::<HostCallError>().is_some() {
            FailureKind::Host
        } else if error.downcast_ref::<Trap>().is_some() {
            FailureKind::Trap
        } else {
            FailureKind::Abi
        };
        Self {
            kind,
            message,
            source: Some(Box::new(WasmtimeSource(error))),
        }
    }

    fn at_phase(mut self, phase: &str, terminal: &str) -> Self {
        self.message = format!("phase={phase} terminal={terminal}: {}", self.message);
        self
    }

    pub(crate) fn fold_teardown_errors<I>(errors: I) -> Option<Self>
    where
        I: IntoIterator<Item = Self>,
    {
        let mut iter = errors.into_iter();
        let mut first = iter.next()?;
        for next in iter {
            first
                .message
                .push_str(&format!("; {:?}: {}", next.kind, next.message));
        }
        Some(first)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct HostCallError(String);

fn host_error(message: impl Into<String>) -> wasmtime::Error {
    wasmtime::Error::new(HostCallError(message.into()))
}

fn hard_interrupt_error() -> WasmError {
    WasmError::engine(wasmtime::Error::new(Trap::Interrupt))
}

#[derive(Clone)]
pub struct WasmObserver {
    epoch_activity: Arc<EpochActivity>,
    trace: Arc<Mutex<Vec<String>>>,
    resources: Arc<Mutex<WasmResourceSnapshot>>,
    stores_changed: Arc<tokio::sync::watch::Sender<StoreObservation>>,
    invocation_receipts:
        Arc<Mutex<BTreeMap<WasmGenerationId, BTreeMap<u32, ListenerRegistrationId>>>>,
    operation_terminal_receipts: Arc<Mutex<Vec<PortableTerminalReceipt>>>,
    #[cfg(feature = "test-support")]
    stream_send_probe: Arc<Mutex<Option<WasmStreamSendProbe>>>,
    event_registrations:
        Arc<Mutex<BTreeMap<WasmGenerationId, BTreeMap<u32, ListenerRegistrationId>>>>,
    #[cfg(feature = "test-support")]
    event_registration_representations: Arc<Mutex<BTreeMap<WasmGenerationId, Vec<u32>>>>,
    waterfall_failure: Arc<Mutex<Option<WasmWaterfallFailureObservation>>>,
    #[cfg(feature = "test-support")]
    successful_plain_event_callbacks: Arc<AtomicU64>,
    #[cfg(feature = "test-support")]
    waterfall_checkpoint: Arc<Mutex<Option<WasmWaterfallCheckpoint>>>,
    #[cfg(feature = "test-support")]
    stale_listener_removal_checkpoint: Arc<Mutex<Option<WasmListenerRemovalCheckpoint>>>,
}

/// Exact Store generation and Core journal barrier for one observed stream send.
#[cfg(feature = "test-support")]
#[derive(Clone)]
pub struct WasmStreamSendProbe {
    pub generation: u64,
    pub core_generation: cordis_core::HarnessGenerationIdentity,
    pub terminal: PortableTerminalReceipt,
    stale_generation: Arc<AtomicBool>,
}

#[cfg(feature = "test-support")]
impl WasmStreamSendProbe {
    pub fn was_cancelled_by_generation(&self) -> bool {
        self.stale_generation.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StoreObservation {
    revision: u64,
    live: usize,
}

impl Default for WasmObserver {
    fn default() -> Self {
        let (stores_changed, _) = tokio::sync::watch::channel(StoreObservation::default());
        Self {
            epoch_activity: Arc::default(),
            trace: Arc::new(Mutex::new(Vec::new())),
            resources: Arc::new(Mutex::new(WasmResourceSnapshot::default())),
            stores_changed: Arc::new(stores_changed),
            invocation_receipts: Arc::new(Mutex::new(BTreeMap::new())),
            operation_terminal_receipts: Arc::new(Mutex::new(Vec::new())),
            #[cfg(feature = "test-support")]
            stream_send_probe: Arc::default(),
            event_registrations: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(feature = "test-support")]
            event_registration_representations: Arc::new(Mutex::new(BTreeMap::new())),
            waterfall_failure: Arc::new(Mutex::new(None)),
            #[cfg(feature = "test-support")]
            successful_plain_event_callbacks: Arc::default(),
            #[cfg(feature = "test-support")]
            waterfall_checkpoint: Arc::new(Mutex::new(None)),
            #[cfg(feature = "test-support")]
            stale_listener_removal_checkpoint: Arc::new(Mutex::new(None)),
        }
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
pub struct WasmWaterfallCheckpoint {
    entered: Arc<tokio::sync::watch::Sender<bool>>,
    released: Arc<tokio::sync::watch::Sender<bool>>,
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
pub struct WasmListenerRemovalCheckpoint {
    entered: Arc<tokio::sync::watch::Sender<bool>>,
    released: Arc<tokio::sync::watch::Sender<bool>>,
}

#[cfg(feature = "test-support")]
impl WasmListenerRemovalCheckpoint {
    pub async fn wait_entered(&self) {
        let mut entered = self.entered.subscribe();
        while !*entered.borrow_and_update() {
            entered.changed().await.expect("checkpoint owner lives");
        }
    }

    pub fn release(&self) {
        self.released.send_replace(true);
    }

    async fn enter(&self) {
        self.entered.send_replace(true);
        let mut released = self.released.subscribe();
        while !*released.borrow_and_update() {
            released.changed().await.expect("checkpoint owner lives");
        }
    }
}

#[cfg(feature = "test-support")]
impl WasmWaterfallCheckpoint {
    pub async fn wait_entered(&self) {
        let mut entered = self.entered.subscribe();
        while !*entered.borrow_and_update() {
            entered.changed().await.expect("checkpoint owner lives");
        }
    }

    pub fn release(&self) {
        self.released.send_replace(true);
    }

    async fn enter(&self) {
        self.entered.send_replace(true);
        let mut released = self.released.subscribe();
        while !*released.borrow_and_update() {
            released.changed().await.expect("checkpoint owner lives");
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WasmResourceSnapshot {
    pub stores: usize,
    pub instances: usize,
    pub futures: usize,
    pub streams: usize,
    pub handles: usize,
    pub resources: usize,
    pub waterfall_suspensions: usize,
}

impl WasmResourceSnapshot {
    pub(crate) fn inc_stores(&mut self) -> usize {
        self.stores = self
            .stores
            .checked_add(1)
            .expect("WasmResourceSnapshot.stores overflow");
        self.stores
    }

    pub(crate) fn dec_stores(&mut self) -> usize {
        self.stores = self
            .stores
            .checked_sub(1)
            .expect("WasmResourceSnapshot.stores underflow");
        self.stores
    }

    pub(crate) fn inc_instances(&mut self) {
        self.instances = self
            .instances
            .checked_add(1)
            .expect("WasmResourceSnapshot.instances overflow");
    }

    pub(crate) fn sub_instances(&mut self, count: usize) {
        self.instances = self
            .instances
            .checked_sub(count)
            .expect("WasmResourceSnapshot.instances underflow");
    }

    pub(crate) fn inc_futures(&mut self) {
        self.futures = self
            .futures
            .checked_add(1)
            .expect("WasmResourceSnapshot.futures overflow");
    }

    pub(crate) fn dec_futures(&mut self) {
        self.futures = self
            .futures
            .checked_sub(1)
            .expect("WasmResourceSnapshot.futures underflow");
    }

    pub(crate) fn inc_streams(&mut self) {
        self.streams = self
            .streams
            .checked_add(1)
            .expect("WasmResourceSnapshot.streams overflow");
    }

    pub(crate) fn dec_streams(&mut self) {
        self.streams = self
            .streams
            .checked_sub(1)
            .expect("WasmResourceSnapshot.streams underflow");
    }

    pub(crate) fn add_handles(&mut self, count: usize) {
        self.handles = self
            .handles
            .checked_add(count)
            .expect("WasmResourceSnapshot.handles overflow");
    }

    pub(crate) fn sub_handles(&mut self, count: usize) {
        self.handles = self
            .handles
            .checked_sub(count)
            .expect("WasmResourceSnapshot.handles underflow");
    }

    pub(crate) fn add_resources(&mut self, count: usize) {
        self.resources = self
            .resources
            .checked_add(count)
            .expect("WasmResourceSnapshot.resources overflow");
    }

    pub(crate) fn sub_resources(&mut self, count: usize) {
        self.resources = self
            .resources
            .checked_sub(count)
            .expect("WasmResourceSnapshot.resources underflow");
    }

    pub(crate) fn add_waterfall_suspensions(&mut self, count: usize) {
        self.waterfall_suspensions = self
            .waterfall_suspensions
            .checked_add(count)
            .expect("WasmResourceSnapshot.waterfall_suspensions overflow");
    }

    pub(crate) fn sub_waterfall_suspensions(&mut self, count: usize) {
        self.waterfall_suspensions = self
            .waterfall_suspensions
            .checked_sub(count)
            .expect("WasmResourceSnapshot.waterfall_suspensions underflow");
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WasmWaterfallFailureObservation {
    pub kind: InvocationFailureKind,
    pub diagnostic: String,
    pub registration_id: Option<ListenerRegistrationId>,
    pub code: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct WasmGenerationId(u64);

impl WasmObserver {
    #[cfg(feature = "test-support")]
    pub fn take_stream_send_probe(&self) -> Option<WasmStreamSendProbe> {
        self.stream_send_probe.lock().take()
    }

    pub fn trace(&self) -> Vec<String> {
        self.trace.lock().clone()
    }
    pub fn live_stores(&self) -> usize {
        self.resources.lock().stores
    }
    pub fn resources(&self) -> WasmResourceSnapshot {
        *self.resources.lock()
    }
    pub fn waterfall_failure(&self) -> Option<WasmWaterfallFailureObservation> {
        self.waterfall_failure.lock().clone()
    }
    #[cfg(feature = "test-support")]
    pub fn arm_waterfall_checkpoint(&self) -> WasmWaterfallCheckpoint {
        let (entered, _) = tokio::sync::watch::channel(false);
        let (released, _) = tokio::sync::watch::channel(false);
        let checkpoint = WasmWaterfallCheckpoint {
            entered: Arc::new(entered),
            released: Arc::new(released),
        };
        *self.waterfall_checkpoint.lock() = Some(checkpoint.clone());
        checkpoint
    }
    #[cfg(feature = "test-support")]
    pub fn arm_stale_listener_removal_checkpoint(&self) -> WasmListenerRemovalCheckpoint {
        let (entered, _) = tokio::sync::watch::channel(false);
        let (released, _) = tokio::sync::watch::channel(false);
        let checkpoint = WasmListenerRemovalCheckpoint {
            entered: Arc::new(entered),
            released: Arc::new(released),
        };
        *self.stale_listener_removal_checkpoint.lock() = Some(checkpoint.clone());
        checkpoint
    }
    /// Count successful plain Event callbacks completed by this Engine.
    #[cfg(feature = "test-support")]
    pub fn successful_plain_event_callbacks(&self) -> u64 {
        self.successful_plain_event_callbacks
            .load(Ordering::Relaxed)
    }

    pub fn invocation_receipts(&self) -> Vec<ListenerRegistrationId> {
        self.invocation_receipts
            .lock()
            .values()
            .flat_map(|entries| entries.values())
            .cloned()
            .collect()
    }
    pub fn invocation_receipt(&self, receipt: u32) -> Option<ListenerRegistrationId> {
        self.invocation_receipts
            .lock()
            .values()
            .rev()
            .find_map(|entries| entries.get(&receipt).cloned())
    }
    pub fn invocation_receipt_for_generation(
        &self,
        generation: u64,
        receipt: u32,
    ) -> Option<ListenerRegistrationId> {
        self.invocation_receipts
            .lock()
            .get(&WasmGenerationId(generation))
            .and_then(|entries| entries.get(&receipt).cloned())
    }
    pub fn operation_terminal_receipt_count(&self) -> usize {
        self.operation_terminal_receipts.lock().len()
    }
    pub async fn wait_operation_terminal_receipt(
        &self,
        index: usize,
    ) -> Option<Result<(), PortableCapabilityError>> {
        let receipt = self
            .operation_terminal_receipts
            .lock()
            .get(index)
            .cloned()?;
        Some(receipt.wait().await)
    }
    pub fn event_registrations(&self) -> Vec<ListenerRegistrationId> {
        self.event_registrations
            .lock()
            .values()
            .flat_map(|entries| entries.values())
            .cloned()
            .collect()
    }
    #[cfg(feature = "test-support")]
    pub fn event_registration_representations(&self) -> Vec<u32> {
        self.event_registration_representations
            .lock()
            .values()
            .flatten()
            .copied()
            .collect()
    }
    fn publish_live_stores(&self, live: usize) {
        self.stores_changed.send_modify(|observation| {
            observation.revision = observation
                .revision
                .checked_add(1)
                .expect("Store observation revision overflow");
            observation.live = live;
        });
    }

    /// Wait until Store creation reaches or crosses `minimum`.
    pub async fn wait_for_live_stores_at_least(&self, minimum: usize) {
        let mut observation = self.stores_changed.subscribe();
        loop {
            if observation.borrow().live >= minimum {
                return;
            }
            observation
                .changed()
                .await
                .expect("Wasm Store observer remains alive while waiting");
        }
    }

    /// Wait until Store destruction reaches or crosses `maximum`.
    pub async fn wait_for_live_stores_at_most(&self, maximum: usize) {
        let mut observation = self.stores_changed.subscribe();
        loop {
            if observation.borrow().live <= maximum {
                return;
            }
            observation
                .changed()
                .await
                .expect("Wasm Store observer remains alive while waiting");
        }
    }
}

/// Shared Wasmtime compilation and execution owner.
///
/// Clones retain the same Wasmtime [`Engine`], monotonically allocate adapter
/// generation identities, and publish one aggregate resource observation.
/// Every [`WasmExecutor`] created from this owner still allocates a fresh
/// [`Store`] and Component instance for every Cordis apply generation.
#[derive(Clone)]
pub struct WasmEngine {
    inner: Arc<WasmEngineInner>,
}

struct WasmEngineInner {
    engine: Engine,
    linker: Linker<HostState>,
    _epoch: EpochProgress,
    generation: AtomicU64,
    observer: WasmObserver,
    #[cfg(feature = "test-support")]
    t110_retain_failed_store: AtomicBool,
    #[cfg(feature = "test-support")]
    t110_retained_failed_stores: Mutex<Vec<Store<HostState>>>,
    #[cfg(feature = "test-support")]
    t110_poison_peers_on_interrupt: AtomicBool,
    #[cfg(feature = "test-support")]
    t110_peer_poisoned: AtomicBool,
}

type BucketedCapabilityReceiptMap = BTreeMap<
    Option<WasmGenerationId>,
    BTreeMap<(u32, u32), tokio::sync::oneshot::Sender<PortableTerminalReceipt>>,
>;

/// Caller-owned port that binds one exact live generation at a time.
#[derive(Clone, Default)]
pub struct WasmGenerationControlPort {
    current: Arc<Mutex<Option<WasmGenerationControl>>>,
    capability_terminal_receipts: Arc<Mutex<BucketedCapabilityReceiptMap>>,
    actor_invocation_probes:
        Arc<Mutex<BTreeMap<Option<WasmGenerationId>, Vec<ActorInvocationProbe>>>>,
}

struct ActorInvocationProbe {
    invocation: Option<u64>,
    sender: tokio::sync::watch::Sender<WasmActorInvocationObservation>,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WasmActorInvocationObservation {
    Armed,
    Sending,
    Queued,
    Started,
}

/// One opaque control capability for a currently live generation.
#[derive(Clone)]
pub struct WasmGenerationControl {
    generation: WasmGenerationId,
    inner: Weak<WasmEngineInner>,
    interrupted: Weak<AtomicBool>,
    interrupt_signal: Weak<tokio::sync::Notify>,
    actor_drain: Weak<ActorDrain>,
    completion: Weak<HardInterruptCompletion>,
    lifecycle: Weak<Mutex<Option<ForeignContext>>>,
}

#[derive(Default)]
struct HardInterruptCompletion {
    owner: cordis_core::__internal::CoalescedCallerDriven<bool>,
    #[cfg(feature = "test-support")]
    owner_panic: AtomicBool,
}

#[cfg(feature = "test-support")]
pub struct WasmLifecycleTestHarness {
    drain: Arc<ActorDrain>,
    completion: Arc<HardInterruptCompletion>,
    interrupted: Arc<AtomicBool>,
}

#[cfg(feature = "test-support")]
pub mod test_support {
    use super::{WasmGenerationControlPort, WasmLifecycleTestHarness};

    pub fn lifecycle_harness(port: &WasmGenerationControlPort) -> Option<WasmLifecycleTestHarness> {
        let current = port.current.lock();
        Some(WasmLifecycleTestHarness {
            drain: current.as_ref()?.actor_drain.upgrade()?,
            completion: current.as_ref()?.completion.upgrade()?,
            interrupted: current.as_ref()?.interrupted.upgrade()?,
        })
    }
}

#[cfg(feature = "test-support")]
impl WasmLifecycleTestHarness {
    pub fn pending_actor_calls(&self) -> usize {
        self.drain.state.lock().pending
    }

    pub fn hold_actor_admission(&self) -> Option<WasmActorDrainTestLease> {
        Some(WasmActorDrainTestLease {
            _lease: self.drain.begin()?,
        })
    }

    pub fn hard_interrupt_committed(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    pub fn hard_interrupt_observers(&self) -> usize {
        self.completion.owner.observer_count()
    }

    pub fn arm_owner_panic(&self) {
        self.completion.owner_panic.store(true, Ordering::SeqCst);
    }
}

#[cfg(feature = "test-support")]
pub struct WasmActorDrainTestLease {
    _lease: ActorDrainLease,
}

impl std::fmt::Debug for WasmGenerationControlPort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WasmGenerationControlPort")
            .finish_non_exhaustive()
    }
}

impl WasmGenerationControlPort {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the exact capability bound by this port, if its generation is live.
    pub fn current(&self) -> Option<WasmGenerationControl> {
        let mut current = self.current.lock();
        if current
            .as_ref()
            .is_some_and(|control| control.interrupted.upgrade().is_none())
        {
            *current = None;
        }
        current.clone()
    }

    /// Arm one bounded receipt handoff for one exact generated issuance.
    #[doc(hidden)]
    pub fn arm_capability_terminal_receipt(
        &self,
        callback: u32,
        issuance: u32,
    ) -> Option<tokio::sync::oneshot::Receiver<PortableTerminalReceipt>> {
        // Serialize arming with bind and clear so the handoff cannot miss
        // a generation transition between reading current and inserting.
        let current = self.current.lock();
        let generation = current.as_ref().map(|control| control.generation);
        let mut receipts = self.capability_terminal_receipts.lock();
        let key = (callback, issuance);
        if receipts.values().any(|bucket| bucket.contains_key(&key)) {
            return None;
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        receipts.entry(generation).or_default().insert(key, sender);
        Some(receiver)
    }

    /// Arm one bounded observation for the next actor invocation.
    #[doc(hidden)]
    pub fn arm_actor_invocation_probe(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<WasmActorInvocationObservation>> {
        // Serialize arming with bind and clear so the handoff cannot miss
        // a generation transition between reading current and inserting.
        let current = self.current.lock();
        let generation = current.as_ref().map(|control| control.generation);
        let mut probes = self.actor_invocation_probes.lock();
        let total_probes: usize = probes.values().map(Vec::len).sum();
        if total_probes >= 64 {
            return None;
        }
        let (sender, receiver) = tokio::sync::watch::channel(WasmActorInvocationObservation::Armed);
        probes
            .entry(generation)
            .or_default()
            .push(ActorInvocationProbe {
                invocation: None,
                sender,
            });
        Some(receiver)
    }

    fn observe_actor_invocation(
        &self,
        generation: WasmGenerationId,
        invocation: u64,
        observation: WasmActorInvocationObservation,
    ) {
        let mut probes = self.actor_invocation_probes.lock();
        let Some(bucket) = probes.get_mut(&Some(generation)) else {
            return;
        };
        let Some(probe) = bucket.iter_mut().find(|probe| match probe.invocation {
            None => observation == WasmActorInvocationObservation::Sending,
            Some(expected) => expected == invocation,
        }) else {
            return;
        };
        match probe.invocation {
            None if observation == WasmActorInvocationObservation::Sending => {
                probe.invocation = Some(invocation);
            }
            Some(expected) if expected == invocation => {}
            _ => return,
        }
        // The receiver may start before the sender publishes Queued.
        probe.sender.send_if_modified(|current| {
            if observation <= *current {
                return false;
            }
            *current = observation;
            true
        });
    }

    fn bind(&self, control: WasmGenerationControl) -> Result<(), WasmError> {
        let mut current = self.current.lock();
        if current
            .as_ref()
            .is_some_and(|existing| existing.interrupted.upgrade().is_some())
        {
            return Err(WasmError::new(
                FailureKind::Host,
                "generation control port is already bound",
            ));
        }
        *current = Some(control);
        let generation = current.as_ref().expect("control was just bound").generation;
        {
            let mut receipts = self.capability_terminal_receipts.lock();
            if let Some(unbound) = receipts.remove(&None) {
                receipts
                    .entry(Some(generation))
                    .or_default()
                    .extend(unbound);
            }
        }
        {
            let mut probes = self.actor_invocation_probes.lock();
            if let Some(unbound) = probes.remove(&None) {
                probes.entry(Some(generation)).or_default().extend(unbound);
            }
        }
        Ok(())
    }

    fn clear(&self, generation: WasmGenerationId) {
        let mut current = self.current.lock();
        if current
            .as_ref()
            .is_some_and(|control| control.generation == generation)
        {
            *current = None;
        }
        self.capability_terminal_receipts
            .lock()
            .remove(&Some(generation));
        self.actor_invocation_probes
            .lock()
            .remove(&Some(generation));
    }

    fn take_capability_terminal_receipt(
        &self,
        generation: WasmGenerationId,
        callback: u32,
        issuance: u32,
    ) -> Option<tokio::sync::oneshot::Sender<PortableTerminalReceipt>> {
        let mut receipts = self.capability_terminal_receipts.lock();
        let key = (callback, issuance);
        let sender = receipts
            .get_mut(&Some(generation))
            .and_then(|bucket| bucket.remove(&key));
        if receipts
            .get(&Some(generation))
            .is_some_and(BTreeMap::is_empty)
        {
            receipts.remove(&Some(generation));
        }
        sender
    }
}

#[cfg(test)]
#[test]
fn actor_invocation_observation_does_not_regress_after_start() {
    use WasmActorInvocationObservation::{Queued, Sending, Started};

    let port = WasmGenerationControlPort::new();
    let generation = WasmGenerationId(1);
    let mut receiver = port.arm_actor_invocation_probe().unwrap();
    {
        let mut probes = port.actor_invocation_probes.lock();
        let unbound = probes.remove(&None).unwrap();
        probes.insert(Some(generation), unbound);
    }

    port.observe_actor_invocation(generation, 1, Sending);
    port.observe_actor_invocation(generation, 1, Started);
    assert_eq!(*receiver.borrow_and_update(), Started);
    port.observe_actor_invocation(generation, 1, Queued);
    assert_eq!(*receiver.borrow(), Started);
    assert!(!receiver.has_changed().unwrap());
}

impl WasmGenerationControl {
    /// Terminate this generation and await its complete Core-owned Fiber barrier.
    pub async fn hard_interrupt(&self) -> bool {
        let (
            Some(inner),
            Some(interrupted),
            Some(interrupt_signal),
            Some(actor_drain),
            Some(completion),
            Some(lifecycle),
        ) = (
            self.inner.upgrade(),
            self.interrupted.upgrade(),
            self.interrupt_signal.upgrade(),
            self.actor_drain.upgrade(),
            self.completion.upgrade(),
            self.lifecycle.upgrade(),
        )
        else {
            return false;
        };
        let Some(context) = lifecycle.lock().clone() else {
            return false;
        };
        let capability = context.capability().clone();
        #[cfg(feature = "test-support")]
        let owner_completion = completion.clone();
        completion
            .owner
            .start_or_observe_foreign(
                &capability,
                "Wasm hard interrupt",
                format!("generation={:?}", self.generation),
                async move {
                    interrupted.store(true, Ordering::SeqCst);
                    #[cfg(feature = "test-support")]
                    if inner
                        .t110_poison_peers_on_interrupt
                        .swap(false, Ordering::SeqCst)
                    {
                        inner.t110_peer_poisoned.store(true, Ordering::SeqCst);
                    }
                    actor_drain.close();
                    interrupt_signal.notify_waiters();
                    inner.engine.increment_epoch();
                    actor_drain.wait_empty().await;
                    let _ = context.dispose_generation().await;
                    #[cfg(feature = "test-support")]
                    if owner_completion.owner_panic.swap(false, Ordering::SeqCst) {
                        panic!("injected hard-interrupt owner panic");
                    }
                    true
                },
            )
            .await
    }
}

impl WasmEngine {
    /// Create one shareable Wasmtime Engine for trusted Component execution.
    pub fn new() -> Result<Self, WasmError> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(WasmError::engine)?;
        let mut linker = Linker::<HostState>::new(&engine);
        Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::engine)?;
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(WasmError::engine)?;
        let observer = WasmObserver::default();
        let epoch = EpochProgress::start(engine.clone(), observer.epoch_activity.clone()).map_err(
            |error| WasmError::new(FailureKind::Host, format!("start epoch driver: {error}")),
        )?;
        Ok(Self {
            inner: Arc::new(WasmEngineInner {
                engine,
                linker,
                _epoch: epoch,
                generation: AtomicU64::new(0),
                observer,
                #[cfg(feature = "test-support")]
                t110_retain_failed_store: AtomicBool::new(false),
                #[cfg(feature = "test-support")]
                t110_retained_failed_stores: Mutex::new(Vec::new()),
                #[cfg(feature = "test-support")]
                t110_poison_peers_on_interrupt: AtomicBool::new(false),
                #[cfg(feature = "test-support")]
                t110_peer_poisoned: AtomicBool::new(false),
            }),
        })
    }

    /// Observe resources owned by every executor sharing this Engine.
    pub fn observer(&self) -> WasmObserver {
        self.inner.observer.clone()
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn arm_t110_retain_failed_store_mutation(&self) {
        self.inner
            .t110_retain_failed_store
            .store(true, Ordering::SeqCst);
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn release_t110_retained_failed_stores(&self) -> usize {
        let stores = std::mem::take(&mut *self.inner.t110_retained_failed_stores.lock());
        let count = stores.len();
        drop(stores);
        count
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn arm_t110_peer_poison_mutation(&self) {
        self.inner
            .t110_poison_peers_on_interrupt
            .store(true, Ordering::SeqCst);
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn clear_t110_peer_poison_mutation(&self) {
        self.inner.t110_peer_poisoned.store(false, Ordering::SeqCst);
    }

    fn raw(&self) -> &Engine {
        &self.inner.engine
    }

    fn next_generation(&self) -> Result<u64, WasmError> {
        let mut current = self.inner.generation.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(1).ok_or_else(|| {
                WasmError::new(
                    FailureKind::Host,
                    "Wasm Engine generation identity overflow",
                )
            })?;
            match self.inner.generation.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(next),
                Err(actual) => current = actual,
            }
        }
    }

    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// Component executor frontend backed by one shared [`WasmEngine`].
pub struct WasmExecutor {
    engine: WasmEngine,
}

impl WasmExecutor {
    /// Create an executor with its own shareable Engine owner.
    pub fn new() -> Result<Self, WasmError> {
        WasmEngine::new().map(Self::from_engine)
    }

    /// Create another executor frontend using an existing shared Engine.
    pub fn from_engine(engine: WasmEngine) -> Self {
        Self { engine }
    }

    /// Observe all generations using this executor's shared Engine.
    pub fn observer(&self) -> WasmObserver {
        self.engine.observer()
    }
}

impl PluginExecutor for WasmExecutor {
    type Config = WasmPluginConfig;
    type Definition = WasmDefinition;
    type Instance = WasmInstance;
    type Error = WasmError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        if config.plugin_id.is_empty() {
            return Err(WasmError::new(
                FailureKind::Abi,
                "phase=descriptor terminal=rejected: plugin id is empty",
            ));
        }
        if config.world != BASE_WORLD {
            return Err(WasmError::new(
                FailureKind::Abi,
                format!("world mismatch: {}", config.world),
            ));
        }
        if config.value_schema != VALUE_PACKET_SCHEMA {
            return Err(WasmError::new(
                FailureKind::Abi,
                format!("value schema mismatch: {}", config.value_schema),
            ));
        }
        validate_packet(&config.initial_config)?;
        validate_operation_contracts(&config.operations).map_err(|message| {
            WasmError::new(
                FailureKind::Abi,
                format!("phase=descriptor terminal=rejected: {message}"),
            )
        })?;
        let component =
            Component::from_binary(self.engine.raw(), &config.bytes).map_err(WasmError::engine)?;
        let instance_pre = self
            .engine
            .inner
            .linker
            .instantiate_pre(&component)
            .map_err(WasmError::engine)?;
        let pre = PluginPre::new(instance_pre).map_err(WasmError::engine)?;
        Ok(WasmDefinition {
            pre,
            engine: self.engine.clone(),
            declaration: Arc::new(Declaration {
                plugin_id: config.plugin_id,
                operations: config.operations,
                initial_config: config.initial_config,
                control: config.control,
            }),
        })
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        Box::pin(async move {
            if !self.engine.same(&definition.engine) {
                return Err(WasmError::new(
                    FailureKind::Host,
                    "phase=instantiate terminal=rejected: definition belongs to another Engine",
                ));
            }
            #[cfg(feature = "test-support")]
            if self.engine.inner.t110_peer_poisoned.load(Ordering::SeqCst) {
                return Err(WasmError::new(
                    FailureKind::Host,
                    "T110 injected shared-Engine peer poison",
                ));
            }
            let generation = self.engine.next_generation()?;
            let generation_id = WasmGenerationId(generation);
            let observer = self.engine.observer();
            let pending_disposers = Arc::new(Mutex::new(Vec::new()));
            let interrupted = Arc::new(AtomicBool::new(false));
            let interrupt_signal = Arc::new(tokio::sync::Notify::new());
            let actor_drain = Arc::new(ActorDrain::default());
            let hard_interrupt_completion = Arc::new(HardInterruptCompletion::default());
            let lifecycle = Arc::new(Mutex::new(None));
            let mut wasi = WasiCtx::builder();
            wasi.inherit_stdio()
                .inherit_env()
                .inherit_args()
                .inherit_network()
                .allow_ip_name_lookup(true);
            wasi.preopened_dir(std::path::MAIN_SEPARATOR_STR, "/", FsPerms::ReadWrite)
                .map_err(WasmError::engine)?;
            if let Some(control) = &definition.declaration.control {
                control.bind(WasmGenerationControl {
                    generation: generation_id,
                    inner: Arc::downgrade(&self.engine.inner),
                    interrupted: Arc::downgrade(&interrupted),
                    interrupt_signal: Arc::downgrade(&interrupt_signal),
                    actor_drain: Arc::downgrade(&actor_drain),
                    completion: Arc::downgrade(&hard_interrupt_completion),
                    lifecycle: Arc::downgrade(&lifecycle),
                })?;
            }
            {
                let mut resources = observer.resources.lock();
                let live = resources.inc_stores();
                observer.publish_live_stores(live);
            }
            let actor = Arc::new(GuestActor {
                sender: Mutex::new(None),
                terminated: AtomicBool::new(false),
                teardown_error: Mutex::new(None),
                next_invocation: AtomicU64::new(0),
                generation: generation_id,
                control: definition.declaration.control.clone(),
                drain: actor_drain,
                interrupted: interrupted.clone(),
                interrupt_signal: interrupt_signal.clone(),
            });
            let (actor_sender, actor_receiver) = tokio::sync::mpsc::channel(32);
            let state = HostState {
                generation,
                generation_id,
                context_rep: CONTEXT_RESOURCE_REP,
                foreign: None,
                next_registration: AtomicU32::new(0),
                pending_disposers: pending_disposers.clone(),
                observer: observer.clone(),
                actor: Arc::downgrade(&actor),
                portable_execution_domain: PortableExecutionDomain::serialized(),
                instance_accounted: false,
                handles: Vec::new(),
                resources: 0,
                control: definition.declaration.control.clone(),
                service_contracts: BTreeMap::new(),
                effect_contracts: BTreeSet::new(),
                event_contracts: BTreeMap::new(),
                wasi: wasi.build(),
                wasi_resources: ResourceTable::new(),
                next_portable_reference: 0,
                portable_references: BTreeMap::new(),
                next_capability_rep: Arc::new(AtomicU32::new(0)),
                capability_issuances: BTreeMap::new(),
                capability_owners: BTreeMap::new(),
                capability_references: BTreeMap::new(),
                capability_operations: BTreeMap::new(),
                capability_senders: BTreeMap::new(),
                capability_receivers: BTreeMap::new(),
                pending_capability_terminals: Arc::new(Mutex::new(BTreeMap::new())),
                next_capability_terminal_cursor: AtomicU32::new(0),
                #[cfg(test)]
                capability_terminal_identity_limit: u32::MAX,
                next_invocation_receipt: 0,
                invocation_receipts: BTreeMap::new(),
                next_continuation_rep: 0,
                continuations: BTreeMap::new(),
                next_listener_registration_rep: 0,
                listener_registrations: BTreeMap::new(),
                continuation_failures: BTreeMap::new(),
                next_waterfall_suspension_rep: 0,
                waterfall_suspensions: BTreeMap::new(),
                #[cfg(test)]
                portable_event_registration_hook: None,
            };
            let mut store = Store::new(self.engine.raw(), state);
            store.set_epoch_deadline(1);
            let deadline_observer = observer.clone();
            let epoch_interrupted = interrupted.clone();
            store.epoch_deadline_callback(move |_| {
                Ok(if epoch_interrupted.load(Ordering::SeqCst) {
                    deadline_observer
                        .trace
                        .lock()
                        .push(format!("hard-interrupt:g{generation}"));
                    UpdateDeadline::Interrupt
                } else {
                    UpdateDeadline::Yield(1)
                })
            });
            let bindings = {
                let _guest_call = GuestCallGuard::new(&observer);
                definition
                    .pre
                    .instantiate_async(&mut store)
                    .await
                    .map_err(WasmError::engine)?
            };
            store.data_mut().instance_accounted = true;
            observer.resources.lock().inc_instances();
            let descriptor = {
                let _guest_call = GuestCallGuard::new(&observer);
                bindings
                    .cordis_plugin_guest_plugin()
                    .call_descriptor(&mut store)
                    .await
                    .map_err(WasmError::engine)?
            };
            validate_descriptor(&descriptor, &definition.declaration)?;
            store.data_mut().service_contracts = descriptor
                .services
                .iter()
                .map(|service| (service.id, service.name.clone()))
                .collect();
            store.data_mut().effect_contracts =
                descriptor.effect_contracts.iter().copied().collect();
            store.data_mut().event_contracts = descriptor
                .events
                .iter()
                .map(|event| (event.id, event.name.clone()))
                .collect();
            observer.trace.lock().extend([
                format!("descriptor:g{generation}:{}", descriptor.id),
                format!("instantiate:g{generation}"),
            ]);
            let engine = definition.engine.clone();
            Ok(WasmInstance {
                store: Some(store),
                bindings: Some(bindings),
                actor,
                actor_sender: Some(actor_sender),
                actor_receiver: Some(actor_receiver),
                pending_disposers,
                definition: definition.declaration,
                _engine: engine,
                observer,
                generation,
                lifecycle,
                interrupted,
                interrupt_signal,
                _hard_interrupt_completion: hard_interrupt_completion,
            })
        })
    }
}

struct HostState {
    generation: u64,
    generation_id: WasmGenerationId,
    context_rep: u32,
    foreign: Option<ForeignContext>,
    next_registration: AtomicU32,
    pending_disposers: Arc<Mutex<Vec<(u64, u32, u32)>>>,
    observer: WasmObserver,
    actor: std::sync::Weak<GuestActor>,
    portable_execution_domain: PortableExecutionDomain,
    instance_accounted: bool,
    handles: Vec<u32>,
    resources: usize,
    control: Option<WasmGenerationControlPort>,
    service_contracts: BTreeMap<u32, String>,
    effect_contracts: BTreeSet<u32>,
    event_contracts: BTreeMap<u32, String>,
    wasi: WasiCtx,
    wasi_resources: ResourceTable,
    next_portable_reference: u32,
    portable_references: BTreeMap<u32, Arc<PortableServiceRef>>,
    next_capability_rep: Arc<AtomicU32>,
    capability_issuances: BTreeMap<u32, u32>,
    capability_owners: BTreeMap<u32, PortableCapabilityOwned>,
    capability_references: BTreeMap<u32, PortableCapabilityRef>,
    capability_operations: BTreeMap<u32, PortableStartedOperation>,
    capability_senders: BTreeMap<u32, PortableStreamSender>,
    capability_receivers: BTreeMap<u32, PortableStreamReceiver>,
    pending_capability_terminals: Arc<Mutex<BTreeMap<u32, tokio::task::JoinHandle<()>>>>,
    next_capability_terminal_cursor: AtomicU32,
    #[cfg(test)]
    capability_terminal_identity_limit: u32,
    next_invocation_receipt: u32,
    invocation_receipts: BTreeMap<u32, ListenerRegistrationId>,
    next_continuation_rep: u32,
    continuations: BTreeMap<u32, PortableNext>,
    next_listener_registration_rep: u32,
    listener_registrations: BTreeMap<u32, WasmListenerRegistrationRecord>,
    continuation_failures: BTreeMap<u32, CoreInvocationFailure>,
    next_waterfall_suspension_rep: u32,
    waterfall_suspensions: BTreeMap<u32, ForeignPortableWaterfallTail>,
    #[cfg(test)]
    portable_event_registration_hook: Option<Arc<PortableEventRegistrationTestHook>>,
}

impl HostState {
    pub(crate) fn ensure_registration_handle_capacity(&self) -> wasmtime::Result<()> {
        self.next_registration
            .load(Ordering::Acquire)
            .checked_add(1)
            .map(|_| ())
            .ok_or_else(|| host_error("Wasm registration handle identity space exhausted"))
    }

    pub(crate) fn alloc_registration_handle(&mut self) -> wasmtime::Result<u32> {
        let id = cordis_core::__internal::fetch_checked_add_one_u32(
            &self.next_registration,
            Ordering::SeqCst,
        )
        .map(|previous| previous + 1)
        .ok_or_else(|| host_error("Wasm registration handle identity space exhausted"))?;
        match self.handles.binary_search(&id) {
            Ok(_) => unreachable!("monotonic registration handle duplicate {id}"),
            Err(index) => self.handles.insert(index, id),
        }
        self.observer.resources.lock().add_handles(1);
        Ok(id)
    }

    pub(crate) fn remove_registration_handle(&mut self, id: u32) {
        if let Ok(index) = self.handles.binary_search(&id) {
            self.handles.remove(index);
            self.observer.resources.lock().sub_handles(1);
        }
    }

    pub(crate) fn account_resource(&mut self) {
        self.account_resources(1);
    }

    pub(crate) fn account_resources(&mut self, count: usize) {
        self.resources = self
            .resources
            .checked_add(count)
            .expect("HostState.resources overflow");
        self.observer.resources.lock().add_resources(count);
    }

    pub(crate) fn retire_resource(&mut self) {
        self.retire_resources(1);
    }

    pub(crate) fn retire_resources(&mut self, count: usize) {
        self.resources = self
            .resources
            .checked_sub(count)
            .expect("HostState.resources underflow");
        self.observer.resources.lock().sub_resources(count);
    }

    pub(crate) fn account_waterfall_suspension(&mut self) {
        self.resources = self
            .resources
            .checked_add(1)
            .expect("HostState.resources overflow");
        let mut resources = self.observer.resources.lock();
        resources.add_resources(1);
        resources.add_waterfall_suspensions(1);
    }

    pub(crate) fn retire_waterfall_suspension(&mut self) {
        self.retire_waterfall_suspensions(1);
    }

    pub(crate) fn retire_waterfall_suspensions(&mut self, count: usize) {
        self.resources = self
            .resources
            .checked_sub(count)
            .expect("HostState.resources underflow");
        let mut resources = self.observer.resources.lock();
        resources.sub_resources(count);
        resources.sub_waterfall_suspensions(count);
    }
}

struct WasmListenerRegistrationRecord {
    control: Option<cordis_core::event::ListenerRegistration>,
    accounting_id: u32,
}

#[cfg(test)]
struct PortableEventRegistrationTestHook {
    snapshot_captured: tokio::sync::Barrier,
    resume_commit: tokio::sync::Barrier,
}

struct PendingCapabilityResource {
    resources: Arc<Mutex<WasmResourceSnapshot>>,
}

impl Drop for PendingCapabilityResource {
    fn drop(&mut self) {
        self.resources.lock().sub_resources(1);
    }
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.wasi_resources,
        }
    }
}

struct GuestActor {
    sender: Mutex<Option<tokio::sync::mpsc::Sender<ActorCommand>>>,
    terminated: AtomicBool,
    teardown_error: Mutex<Option<WasmError>>,
    next_invocation: AtomicU64,
    generation: WasmGenerationId,
    control: Option<WasmGenerationControlPort>,
    drain: Arc<ActorDrain>,
    interrupted: Arc<AtomicBool>,
    interrupt_signal: Arc<tokio::sync::Notify>,
}

async fn wait_for_interrupt(interrupted: &AtomicBool, signal: &tokio::sync::Notify) {
    loop {
        let notified = signal.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if interrupted.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

#[derive(Default)]
struct ActorDrain {
    state: Mutex<ActorDrainState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct ActorDrainState {
    closed: bool,
    pending: usize,
}

impl ActorDrain {
    fn begin(self: &Arc<Self>) -> Option<ActorDrainLease> {
        let mut state = self.state.lock();
        if state.closed {
            return None;
        }
        state.pending = state
            .pending
            .checked_add(1)
            .expect("ActorDrainState.pending overflow");
        Some(ActorDrainLease {
            drain: Some(self.clone()),
        })
    }

    fn finish(&self) {
        let mut state = self.state.lock();
        state.pending = state
            .pending
            .checked_sub(1)
            .expect("ActorDrainState.pending underflow");
        if state.pending == 0 {
            self.changed.notify_waiters();
        }
    }

    fn close(&self) {
        self.state.lock().closed = true;
    }

    async fn wait_empty(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.state.lock().pending == 0 {
                return;
            }
            changed.await;
        }
    }
}

struct ActorDrainLease {
    drain: Option<Arc<ActorDrain>>,
}

impl Drop for ActorDrainLease {
    fn drop(&mut self) {
        if let Some(drain) = self.drain.take() {
            drain.finish();
        }
    }
}

struct ActorStreamLease {
    resources: Arc<Mutex<WasmResourceSnapshot>>,
}

impl ActorStreamLease {
    fn new(observer: &WasmObserver) -> Self {
        observer.resources.lock().inc_streams();
        Self {
            resources: observer.resources.clone(),
        }
    }
}

impl Drop for ActorStreamLease {
    fn drop(&mut self) {
        self.resources.lock().dec_streams();
    }
}

struct GuestRuntime {
    store: Store<HostState>,
    bindings: Plugin,
    resource: wasmtime::component::ResourceAny,
}

impl GuestRuntime {
    async fn drain_portable_capabilities(&mut self) -> Option<WasmError> {
        let pending = {
            let pending = self.store.data().pending_capability_terminals.clone();
            std::mem::take(&mut *pending.lock())
        };
        let mut errors = Vec::new();
        for (_, task) in pending {
            if let Err(error) = task.await {
                errors.push(WasmError::new(
                    FailureKind::Host,
                    format!("portable terminal task failed: {error}"),
                ));
            }
        }
        let (owners, operations, receivers) = {
            let state = self.store.data_mut();
            let owners = std::mem::take(&mut state.capability_owners);
            let operations = std::mem::take(&mut state.capability_operations);
            let receivers = std::mem::take(&mut state.capability_receivers);
            let passive = state.capability_references.len() + state.capability_senders.len();
            state.capability_references.clear();
            state.capability_senders.clear();
            state.retire_resources(passive);
            (owners, operations, receivers)
        };

        for (_, operation) in operations {
            let result = operation.cancel().await;
            let state = self.store.data_mut();
            state.retire_capability_resource();
            state
                .observer
                .trace
                .lock()
                .push(format!("capability-operation-retire:g{}", state.generation));
            if let Err(error) = result {
                errors.push(WasmError::new(
                    FailureKind::Host,
                    format!("portable operation teardown failed: {error}"),
                ));
            }
        }
        for (_, receiver) in receivers {
            let receipt = receiver.completion_receipt();
            let result = if receipt.is_complete() {
                receipt.wait().await
            } else {
                receiver.close().await
            };
            let state = self.store.data_mut();
            state.retire_capability_resource();
            state
                .observer
                .trace
                .lock()
                .push(format!("capability-receiver-retire:g{}", state.generation));
            if let Err(error) = result {
                errors.push(WasmError::new(
                    FailureKind::Host,
                    format!("portable stream teardown failed: {error}"),
                ));
            }
        }
        for (_, owner) in owners {
            let receipt = owner.completion_receipt();
            let result = if receipt.is_complete() {
                receipt.wait().await
            } else if owner.is_provided_by(&self.store.data().portable_execution_domain) {
                // This Store's earlier Core obligations must run before instance
                // close. Never enqueue a callback onto an actor we have joined.
                Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
            } else {
                owner.release().await
            };
            let state = self.store.data_mut();
            state.retire_capability_resource();
            state
                .observer
                .trace
                .lock()
                .push(format!("capability-owner-retire:g{}", state.generation));
            if let Err(error) = result {
                errors.push(WasmError::new(
                    FailureKind::Host,
                    format!("portable owner teardown failed: {error}"),
                ));
            }
        }
        WasmError::fold_teardown_errors(errors)
    }
}

#[derive(Default)]
struct EpochActivity {
    state: Mutex<EpochState>,
    changed: parking_lot::Condvar,
}

#[derive(Default)]
struct EpochState {
    active: usize,
    stopped: bool,
}

struct EpochProgress {
    activity: Arc<EpochActivity>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EpochProgress {
    fn start(engine: Engine, activity: Arc<EpochActivity>) -> std::io::Result<Self> {
        let driver = activity.clone();
        let thread = std::thread::Builder::new()
            .name("cordis-wasm-epoch".into())
            .spawn(move || {
                let mut state = driver.state.lock();
                while !state.stopped {
                    if state.active == 0 {
                        driver.changed.wait(&mut state);
                        continue;
                    }
                    let interval = std::time::Duration::from_millis(10);
                    if driver.changed.wait_for(&mut state, interval).timed_out()
                        && !state.stopped
                        && state.active != 0
                    {
                        engine.increment_epoch();
                    }
                }
            })?;
        Ok(Self {
            activity,
            thread: Some(thread),
        })
    }
}

impl Drop for EpochProgress {
    fn drop(&mut self) {
        self.activity.state.lock().stopped = true;
        self.activity.changed.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct GuestFutureGuard {
    resources: Arc<Mutex<WasmResourceSnapshot>>,
}

struct GuestCallGuard {
    activity: Arc<EpochActivity>,
    _future: GuestFutureGuard,
}

impl GuestCallGuard {
    fn new(observer: &WasmObserver) -> Self {
        let activity = observer.epoch_activity.clone();
        {
            let mut state = activity.state.lock();
            if state.active == 0 {
                activity.changed.notify_one();
            }
            state.active = state
                .active
                .checked_add(1)
                .expect("EpochState.active overflow");
        }
        Self {
            activity,
            _future: GuestFutureGuard::new(observer),
        }
    }
}

impl Drop for GuestCallGuard {
    fn drop(&mut self) {
        let mut state = self.activity.state.lock();
        state.active = state
            .active
            .checked_sub(1)
            .expect("EpochState.active underflow");
    }
}

impl GuestFutureGuard {
    fn new(observer: &WasmObserver) -> Self {
        observer.resources.lock().inc_futures();
        Self {
            resources: observer.resources.clone(),
        }
    }
}

impl Drop for GuestFutureGuard {
    fn drop(&mut self) {
        self.resources.lock().dec_futures();
    }
}

enum ActorCommand {
    Invoke {
        lease: ActorDrainLease,
        callback: u32,
        packet: ValuePacket,
        reply: tokio::sync::oneshot::Sender<Result<ValuePacket, WasmError>>,
    },
    InvokePortable {
        lease: ActorDrainLease,
        invocation_id: u64,
        callback: u32,
        packet: ValuePacket,
        reply: tokio::sync::oneshot::Sender<Result<CoreValuePacket, WasmPortableInvocationError>>,
    },
    InvokePortableAround {
        lease: ActorDrainLease,
        invocation_id: u64,
        callback: u32,
        packet: ValuePacket,
        next: PortableNext,
        reply: tokio::sync::oneshot::Sender<Result<CoreValuePacket, WasmAroundInvocationError>>,
    },
    InvokePortableCapabilities {
        lease: ActorDrainLease,
        invocation_id: u64,
        callback: u32,
        call: PortableAdmittedCall,
        owner_reps: Vec<u32>,
        borrow_reps: Vec<u32>,
        sender_reps: Vec<u32>,
        receiver_reps: Vec<u32>,
        reply: tokio::sync::oneshot::Sender<Result<CoreValuePacket, WasmPortableInvocationError>>,
    },
    Shutdown {
        reply: tokio::sync::oneshot::Sender<GuestRuntime>,
    },
}

#[derive(Debug)]
enum WasmPortableInvocationError {
    Provider(PortableServiceFailure),
    Runtime(WasmError),
}

enum WasmAroundInvocationError {
    Around(PortableAroundFailure),
    Runtime(WasmError),
}

async fn invoke_runtime(
    runtime: &mut GuestRuntime,
    callback: u32,
    packet: ValuePacket,
) -> Result<ValuePacket, WasmError> {
    let _guest_call = GuestCallGuard::new(&runtime.store.data().observer);
    let result = runtime
        .bindings
        .cordis_plugin_guest_plugin()
        .plugin_instance()
        .call_invoke(&mut runtime.store, runtime.resource, callback, &packet)
        .await
        .map_err(WasmError::engine)?
        .map_err(|error| {
            WasmError::new(
                FailureKind::Guest,
                format!("{}: {}", error.code, error.message),
            )
        })?;
    validate_packet(&result)?;
    Ok(result)
}

async fn settle_trapped_waterfalls(state: &mut HostState, diagnostic: &str) {
    let tails = std::mem::take(&mut state.waterfall_suspensions);
    if tails.is_empty() {
        return;
    }
    state.retire_waterfall_suspensions(tails.len());
    *state.observer.waterfall_failure.lock() = Some(WasmWaterfallFailureObservation {
        kind: InvocationFailureKind::Panic,
        diagnostic: diagnostic.to_owned(),
        registration_id: None,
        code: None,
        message: None,
    });
    for (_, tail) in tails {
        if let Err(PortableWaterfallSuspensionError::Dispatch(DispatchError::Invocation(failure))) =
            tail.resume_panic(diagnostic.to_owned()).await
        {
            let portable = failure.portable_failure();
            *state.observer.waterfall_failure.lock() = Some(WasmWaterfallFailureObservation {
                kind: failure.kind(),
                diagnostic: failure.diagnostic().into(),
                registration_id: failure.registration_id().cloned(),
                code: portable.map(|failure| failure.code.clone()),
                message: portable.map(|failure| failure.message.clone()),
            });
        }
    }
}

async fn invoke_portable_runtime(
    runtime: &mut GuestRuntime,
    callback: u32,
    packet: ValuePacket,
) -> Result<CoreValuePacket, WasmPortableInvocationError> {
    let _guest_call = GuestCallGuard::new(&runtime.store.data().observer);
    let result = runtime
        .bindings
        .cordis_plugin_guest_plugin()
        .plugin_instance()
        .call_invoke(&mut runtime.store, runtime.resource, callback, &packet)
        .await
        .map_err(|error| WasmPortableInvocationError::Runtime(WasmError::engine(error)))?
        .map_err(|error| {
            WasmPortableInvocationError::Provider(PortableServiceFailure {
                code: error.code,
                message: error.message,
                receipt: None,
                status: None,
            })
        })?;
    portable_request(result).map_err(|error| {
        WasmPortableInvocationError::Provider(PortableServiceFailure {
            code: "portable/invalid-response".into(),
            message: format!("{error:?}"),
            receipt: None,
            status: None,
        })
    })
}

async fn invoke_portable_around_runtime(
    runtime: &mut GuestRuntime,
    callback: u32,
    packet: ValuePacket,
    representation: u32,
) -> Result<CoreValuePacket, WasmAroundInvocationError> {
    let _guest_call = GuestCallGuard::new(&runtime.store.data().observer);
    let result = runtime
        .bindings
        .cordis_plugin_guest_plugin()
        .plugin_instance()
        .call_invoke_around(
            &mut runtime.store,
            runtime.resource,
            callback,
            &packet,
            Resource::new_own(representation),
        )
        .await
        .map_err(|error| WasmAroundInvocationError::Runtime(WasmError::engine(error)))?
        .map_err(|error| match error {
            cordis::plugin::portable_event::AroundError::Guest(error) => {
                WasmAroundInvocationError::Around(PortableAroundFailure::Domain(
                    PortableEventFailure {
                        code: error.code,
                        message: error.message,
                    },
                ))
            }
            cordis::plugin::portable_event::AroundError::Continuation(error) => {
                use cordis::plugin::portable_event::ContinuationError;
                match error {
                    ContinuationError::InvocationFailure(failure) => {
                        let state = runtime.store.data_mut();
                        if let Some(receipt) = failure.occurrence {
                            state.take_invocation_receipt(receipt);
                        }
                        state
                            .continuation_failures
                            .remove(&representation)
                            .map(PortableAroundFailure::Invocation)
                            .map(WasmAroundInvocationError::Around)
                            .unwrap_or_else(|| {
                                WasmAroundInvocationError::Runtime(WasmError::new(
                                    FailureKind::Host,
                                    "portable Event continuation lost its invocation failure",
                                ))
                            })
                    }
                    ContinuationError::CodecFailure(error) => WasmAroundInvocationError::Around(
                        PortableAroundFailure::Domain(PortableEventFailure {
                            code: error.code,
                            message: error.message,
                        }),
                    ),
                    other => WasmAroundInvocationError::Around(PortableAroundFailure::Domain(
                        PortableEventFailure {
                            code: "portable/wasm-next".into(),
                            message: format!("{other:?}"),
                        },
                    )),
                }
            }
        })?;
    runtime
        .store
        .data_mut()
        .continuation_failures
        .remove(&representation);
    portable_request(result).map_err(|error| {
        WasmAroundInvocationError::Around(PortableAroundFailure::Domain(PortableEventFailure {
            code: "portable/invalid-response".into(),
            message: format!("{error:?}"),
        }))
    })
}

async fn invoke_portable_capability_runtime(
    runtime: &mut GuestRuntime,
    callback: u32,
    call: PortableAdmittedCall,
    owner_reps: Vec<u32>,
    borrow_reps: Vec<u32>,
    sender_reps: Vec<u32>,
    receiver_reps: Vec<u32>,
) -> Result<CoreValuePacket, WasmPortableInvocationError> {
    let (packet, owners, borrows, senders, receivers) = call.into_parts();
    if owners.len() != owner_reps.len()
        || borrows.len() != borrow_reps.len()
        || senders.len() != sender_reps.len()
        || receivers.len() != receiver_reps.len()
    {
        return Err(WasmPortableInvocationError::Runtime(WasmError::new(
            FailureKind::Host,
            "portable capability reservation shape changed before destination commit",
        )));
    }
    let packet = portable_response(packet).map_err(|message| {
        WasmPortableInvocationError::Provider(PortableServiceFailure {
            code: "portable/request-adapter".into(),
            message,
            receipt: None,
            status: None,
        })
    })?;
    {
        let state = runtime.store.data_mut();
        for (rep, owner) in owner_reps.iter().copied().zip(owners) {
            state.capability_owners.insert(rep, owner);
            state.account_capability_resource();
        }
        for (rep, borrow) in borrow_reps.iter().copied().zip(borrows) {
            state.capability_references.insert(rep, borrow);
            state.account_capability_resource();
        }
        for (rep, sender) in sender_reps.iter().copied().zip(senders) {
            state.capability_senders.insert(rep, sender);
            state.account_capability_resource();
        }
        for (rep, receiver) in receiver_reps.iter().copied().zip(receivers) {
            state.capability_receivers.insert(rep, receiver);
            state.account_capability_resource();
        }
    }
    let owner_resources = owner_reps
        .iter()
        .copied()
        .map(Resource::new_own)
        .collect::<Vec<_>>();
    let borrow_resources = borrow_reps
        .iter()
        .copied()
        .map(Resource::new_own)
        .collect::<Vec<_>>();
    let sender_resources = sender_reps
        .iter()
        .copied()
        .map(Resource::new_own)
        .collect::<Vec<_>>();
    let receiver_resources = receiver_reps
        .iter()
        .copied()
        .map(Resource::new_own)
        .collect::<Vec<_>>();
    let _guest_call = GuestCallGuard::new(&runtime.store.data().observer);
    let result = runtime
        .bindings
        .cordis_plugin_guest_plugin()
        .plugin_instance()
        .call_invoke_capability(
            &mut runtime.store,
            runtime.resource,
            callback,
            &packet,
            &owner_resources,
            &borrow_resources,
            &sender_resources,
            &receiver_resources,
        )
        .await
        .map_err(|error| WasmPortableInvocationError::Runtime(WasmError::engine(error)))?
        .map_err(|error| {
            WasmPortableInvocationError::Provider(PortableServiceFailure {
                code: error.code,
                message: error.message,
                receipt: None,
                status: None,
            })
        })?;
    portable_request(result).map_err(|error| {
        WasmPortableInvocationError::Provider(PortableServiceFailure {
            code: "portable/invalid-response".into(),
            message: format!("{error:?}"),
            receipt: None,
            status: None,
        })
    })
}

async fn run_actor(
    mut runtime: GuestRuntime,
    mut receiver: tokio::sync::mpsc::Receiver<ActorCommand>,
    actor: std::sync::Weak<GuestActor>,
    interrupted: Arc<AtomicBool>,
    interrupt_signal: Arc<tokio::sync::Notify>,
    _stream: ActorStreamLease,
) {
    while let Some(command) = receiver.recv().await {
        match command {
            ActorCommand::Invoke {
                lease: _lease,
                callback,
                packet,
                reply,
            } => {
                let result = if interrupted.load(Ordering::SeqCst) {
                    Err(hard_interrupt_error())
                } else {
                    tokio::select! {
                        biased;
                        _ = wait_for_interrupt(&interrupted, &interrupt_signal) => Err(hard_interrupt_error()),
                        result = invoke_runtime(&mut runtime, callback, packet) => result,
                    }
                };
                if let Err(error) = &result
                    && error.kind != FailureKind::Guest
                {
                    settle_trapped_waterfalls(runtime.store.data_mut(), &error.to_string()).await;
                }
                let _ = reply.send(result);
            }
            ActorCommand::InvokePortable {
                lease: _lease,
                invocation_id,
                callback,
                packet,
                reply,
            } => {
                let result = if interrupted.load(Ordering::SeqCst) {
                    Err(WasmPortableInvocationError::Runtime(hard_interrupt_error()))
                } else {
                    if let Some(actor) = actor.upgrade() {
                        actor.observe_invocation(
                            invocation_id,
                            WasmActorInvocationObservation::Started,
                        );
                    }
                    tokio::select! {
                        biased;
                        _ = wait_for_interrupt(&interrupted, &interrupt_signal) => {
                            Err(WasmPortableInvocationError::Runtime(hard_interrupt_error()))
                        },
                        result = invoke_portable_runtime(&mut runtime, callback, packet) => result,
                    }
                };
                if let Err(WasmPortableInvocationError::Runtime(error)) = &result {
                    settle_trapped_waterfalls(runtime.store.data_mut(), &error.to_string()).await;
                }
                let _ = reply.send(result);
            }
            ActorCommand::InvokePortableAround {
                lease: _lease,
                invocation_id,
                callback,
                packet,
                next,
                mut reply,
            } => {
                let result = match runtime.store.data_mut().admit_continuation(next) {
                    Err(error) => Err(error),
                    Ok(representation) if interrupted.load(Ordering::SeqCst) => {
                        runtime.store.data_mut().retire_continuation(representation);
                        Err(WasmAroundInvocationError::Runtime(hard_interrupt_error()))
                    }
                    Ok(representation) => {
                        if let Some(actor) = actor.upgrade() {
                            actor.observe_invocation(
                                invocation_id,
                                WasmActorInvocationObservation::Started,
                            );
                        }
                        let result = tokio::select! {
                            biased;
                            _ = wait_for_interrupt(&interrupted, &interrupt_signal) => {
                                Err(WasmAroundInvocationError::Runtime(hard_interrupt_error()))
                            },
                            _ = reply.closed() => {
                                Err(WasmAroundInvocationError::Runtime(WasmError::new(
                                    FailureKind::Cancelled,
                                    "portable Event Around caller cancelled",
                                )))
                            },
                            result = invoke_portable_around_runtime(
                                &mut runtime,
                                callback,
                                packet,
                                representation,
                            ) => result,
                        };
                        runtime.store.data_mut().retire_continuation(representation);
                        result
                    }
                };
                if let Err(WasmAroundInvocationError::Runtime(error)) = &result {
                    settle_trapped_waterfalls(runtime.store.data_mut(), &error.to_string()).await;
                }
                let _ = reply.send(result);
            }
            ActorCommand::InvokePortableCapabilities {
                lease: _lease,
                invocation_id,
                callback,
                call,
                owner_reps,
                borrow_reps,
                sender_reps,
                receiver_reps,
                reply,
            } => {
                let result = if interrupted.load(Ordering::SeqCst) {
                    Err(WasmPortableInvocationError::Runtime(hard_interrupt_error()))
                } else {
                    if let Some(actor) = actor.upgrade() {
                        actor.observe_invocation(
                            invocation_id,
                            WasmActorInvocationObservation::Started,
                        );
                    }
                    tokio::select! {
                        biased;
                        _ = wait_for_interrupt(&interrupted, &interrupt_signal) => {
                            Err(WasmPortableInvocationError::Runtime(hard_interrupt_error()))
                        },
                        result = invoke_portable_capability_runtime(
                            &mut runtime,
                            callback,
                            call,
                            owner_reps,
                            borrow_reps,
                            sender_reps,
                            receiver_reps,
                        ) => result,
                    }
                };
                if let Err(WasmPortableInvocationError::Runtime(error)) = &result {
                    settle_trapped_waterfalls(runtime.store.data_mut(), &error.to_string()).await;
                }
                let _ = reply.send(result);
            }
            ActorCommand::Shutdown { reply } => {
                let _ = reply.send(runtime);
                if let Some(actor) = actor.upgrade() {
                    actor.finish();
                }
                return;
            }
        }
    }
    if let Some(error) = runtime.drain_portable_capabilities().await
        && let Some(actor) = actor.upgrade()
    {
        actor.record_teardown_error(error);
    }
    drop(runtime);
    if let Some(actor) = actor.upgrade() {
        actor.finish();
    }
}

enum GuestShutdown {
    Runtime(Box<GuestRuntime>),
    Terminated,
}

impl GuestActor {
    fn next_invocation(&self) -> Result<u64, WasmError> {
        cordis_core::__internal::fetch_checked_add_one_u64(&self.next_invocation, Ordering::SeqCst)
            .map(|previous| previous + 1)
            .ok_or_else(|| WasmError::new(FailureKind::Host, "actor invocation identity exhausted"))
    }

    fn observe_invocation(&self, invocation_id: u64, observation: WasmActorInvocationObservation) {
        if let Some(control) = &self.control {
            control.observe_actor_invocation(self.generation, invocation_id, observation);
        }
    }

    fn finish(&self) {
        self.sender.lock().take();
        self.terminated.store(true, Ordering::SeqCst);
    }

    fn record_teardown_error(&self, error: WasmError) {
        let mut slot = self.teardown_error.lock();
        *slot = match slot.take() {
            Some(existing) => WasmError::fold_teardown_errors([existing, error]),
            None => Some(error),
        };
    }

    fn take_teardown_error(&self) -> Option<WasmError> {
        self.teardown_error.lock().take()
    }

    async fn invoke(&self, callback: u32, packet: ValuePacket) -> Result<ValuePacket, WasmError> {
        validate_packet(&packet)?;
        let sender = self.sender.lock().clone().ok_or_else(|| {
            WasmError::new(FailureKind::Cancelled, "guest generation is not callable")
        })?;
        let (reply, receive) = tokio::sync::oneshot::channel();
        let Some(lease) = self.drain.begin() else {
            return Err(hard_interrupt_error());
        };
        let command = ActorCommand::Invoke {
            lease,
            callback,
            packet,
            reply,
        };
        tokio::select! {
            biased;
            _ = wait_for_interrupt(&self.interrupted, &self.interrupt_signal) => {
                return Err(hard_interrupt_error());
            }
            result = sender.send(command) => {
                if result.is_err() {
                    return Err(WasmError::new(FailureKind::Cancelled, "guest actor closed"));
                }
            }
        }
        receive
            .await
            .map_err(|_| WasmError::new(FailureKind::Cancelled, "guest actor dropped reply"))?
    }

    async fn invoke_portable(
        &self,
        callback: u32,
        packet: ValuePacket,
    ) -> Result<CoreValuePacket, WasmPortableInvocationError> {
        validate_packet(&packet).map_err(WasmPortableInvocationError::Runtime)?;
        let sender = self.sender.lock().clone().ok_or_else(|| {
            WasmPortableInvocationError::Runtime(WasmError::new(
                FailureKind::Cancelled,
                "guest generation is not callable",
            ))
        })?;
        let invocation_id = self
            .next_invocation()
            .map_err(WasmPortableInvocationError::Runtime)?;
        let (reply, receive) = tokio::sync::oneshot::channel();
        let Some(lease) = self.drain.begin() else {
            return Err(WasmPortableInvocationError::Runtime(hard_interrupt_error()));
        };
        self.observe_invocation(invocation_id, WasmActorInvocationObservation::Sending);
        let command = ActorCommand::InvokePortable {
            lease,
            invocation_id,
            callback,
            packet,
            reply,
        };
        tokio::select! {
            biased;
            _ = wait_for_interrupt(&self.interrupted, &self.interrupt_signal) => {
                return Err(WasmPortableInvocationError::Runtime(hard_interrupt_error()));
            }
            result = sender.send(command) => {
                if result.is_err() {
                    return Err(WasmPortableInvocationError::Runtime(WasmError::new(
                        FailureKind::Cancelled,
                        "guest actor closed",
                    )));
                }
            }
        }
        self.observe_invocation(invocation_id, WasmActorInvocationObservation::Queued);
        receive.await.map_err(|_| {
            WasmPortableInvocationError::Runtime(WasmError::new(
                FailureKind::Cancelled,
                "guest actor dropped portable reply",
            ))
        })?
    }

    async fn invoke_portable_around(
        &self,
        callback: u32,
        packet: ValuePacket,
        next: PortableNext,
    ) -> Result<CoreValuePacket, WasmAroundInvocationError> {
        validate_packet(&packet).map_err(WasmAroundInvocationError::Runtime)?;
        let sender = self.sender.lock().clone().ok_or_else(|| {
            WasmAroundInvocationError::Runtime(WasmError::new(
                FailureKind::Cancelled,
                "guest generation is not callable",
            ))
        })?;
        let invocation_id = self
            .next_invocation()
            .map_err(WasmAroundInvocationError::Runtime)?;
        let (reply, receive) = tokio::sync::oneshot::channel();
        let Some(lease) = self.drain.begin() else {
            return Err(WasmAroundInvocationError::Runtime(hard_interrupt_error()));
        };
        self.observe_invocation(invocation_id, WasmActorInvocationObservation::Sending);
        let command = ActorCommand::InvokePortableAround {
            lease,
            invocation_id,
            callback,
            packet,
            next,
            reply,
        };
        tokio::select! {
            biased;
            _ = wait_for_interrupt(&self.interrupted, &self.interrupt_signal) => {
                return Err(WasmAroundInvocationError::Runtime(hard_interrupt_error()));
            }
            result = sender.send(command) => {
                if result.is_err() {
                    return Err(WasmAroundInvocationError::Runtime(WasmError::new(
                        FailureKind::Cancelled,
                        "guest actor closed",
                    )));
                }
            }
        }
        self.observe_invocation(invocation_id, WasmActorInvocationObservation::Queued);
        receive.await.map_err(|_| {
            WasmAroundInvocationError::Runtime(WasmError::new(
                FailureKind::Cancelled,
                "guest actor dropped portable Around reply",
            ))
        })?
    }

    async fn shutdown(&self) -> Result<GuestShutdown, WasmError> {
        if self.terminated.load(Ordering::SeqCst) {
            self.sender.lock().take();
            return Ok(GuestShutdown::Terminated);
        }
        let sender =
            self.sender.lock().take().ok_or_else(|| {
                WasmError::new(FailureKind::Cancelled, "guest actor already closed")
            })?;
        let (reply, receive) = tokio::sync::oneshot::channel();
        if sender.send(ActorCommand::Shutdown { reply }).await.is_err()
            && self.terminated.load(Ordering::SeqCst)
        {
            return Ok(GuestShutdown::Terminated);
        }
        receive
            .await
            .map(Box::new)
            .map(GuestShutdown::Runtime)
            .or_else(|_| {
                if self.terminated.load(Ordering::SeqCst) {
                    Ok(GuestShutdown::Terminated)
                } else {
                    Err(WasmError::new(
                        FailureKind::Cancelled,
                        "guest actor dropped runtime",
                    ))
                }
            })
    }
}

impl Drop for HostState {
    fn drop(&mut self) {
        self.observer
            .invocation_receipts
            .lock()
            .remove(&self.generation_id);
        self.observer
            .event_registrations
            .lock()
            .remove(&self.generation_id);
        #[cfg(feature = "test-support")]
        self.observer
            .event_registration_representations
            .lock()
            .remove(&self.generation_id);
        if let Some(control) = &self.control {
            control.clear(self.generation_id);
        }
        let wasi_resources = self.wasi_resources.iter_mut().count();
        self.observer.trace.lock().extend([
            format!(
                "wasi-table-drop:g{}:resources={wasi_resources}",
                self.generation
            ),
            format!("store-drop:g{}", self.generation),
        ]);
        let mut resources = self.observer.resources.lock();
        let live = resources.dec_stores();
        resources.sub_instances(usize::from(self.instance_accounted));
        resources.sub_handles(self.handles.len());
        resources.sub_resources(self.resources);
        resources.sub_waterfall_suspensions(self.waterfall_suspensions.len());
        self.observer.publish_live_stores(live);
        drop(resources);
    }
}

impl cordis::plugin::types::Host for HostState {}
impl cordis::plugin::context::Host for HostState {}
fn validate_effect_registration(contracts: &BTreeSet<u32>, contract: u32) -> Result<(), String> {
    contracts
        .contains(&contract)
        .then_some(())
        .ok_or_else(|| format!("unknown effect contract {contract}"))
}

fn validate_service_operation(
    contracts: &BTreeMap<u32, String>,
    contract: u32,
    expected: &str,
) -> Result<(), String> {
    let Some(name) = contracts.get(&contract) else {
        return Err(format!("unknown service contract {contract}"));
    };
    (name == expected)
        .then_some(())
        .ok_or_else(|| format!("service contract {contract} names {name}, expected {expected}"))
}

fn validate_event_registration(
    contracts: &BTreeMap<u32, String>,
    contract: u32,
    kind: &cordis::plugin::types::EventListenerKind,
) -> Result<(), String> {
    let expected = match kind {
        cordis::plugin::types::EventListenerKind::Responder => WasmQueryEvent::NAME,
        cordis::plugin::types::EventListenerKind::Mapper => WasmFlowEvent::NAME,
    };
    let Some(name) = contracts.get(&contract) else {
        return Err(format!("unknown event contract {contract}"));
    };
    (name == expected)
        .then_some(())
        .ok_or_else(|| format!("event contract {contract} names {name}, expected {expected}"))
}

#[derive(Debug)]
enum EventDispatchContract {
    Query,
    Flow,
}

fn validate_event_dispatch(
    contracts: &BTreeMap<u32, String>,
    contract: u32,
) -> Result<EventDispatchContract, String> {
    let Some(name) = contracts.get(&contract) else {
        return Err(format!("unknown event contract {contract}"));
    };
    match name.as_str() {
        WasmQueryEvent::NAME => Ok(EventDispatchContract::Query),
        WasmFlowEvent::NAME => Ok(EventDispatchContract::Flow),
        _ => Err(format!(
            "event contract {contract} names unsupported event {name}"
        )),
    }
}

impl cordis::plugin::context::HostContext for HostState {
    async fn generation(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
    ) -> wasmtime::Result<u64> {
        self.verify_context(&context)?;
        let wasi_resources = self.wasi_resources.iter_mut().count();
        self.observer.trace.lock().push(format!(
            "context-generation:g{}:wasi-resources={wasi_resources}",
            self.generation
        ));
        Ok(self.generation)
    }

    async fn drop(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
    ) -> wasmtime::Result<()> {
        self.verify_context(&context)?;
        self.observer
            .trace
            .lock()
            .push(format!("context-drop:g{}", self.generation));
        Ok(())
    }
}

impl cordis::plugin::effect::Host for HostState {
    async fn register(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: u32,
        callback: u32,
    ) -> wasmtime::Result<Result<u32, String>> {
        self.verify_context(&context)?;
        if let Err(error) = validate_effect_registration(&self.effect_contracts, contract) {
            return Ok(Err(error));
        }
        let Some(foreign) = self.foreign.as_ref() else {
            return Err(host_error("host context unavailable before activation"));
        };
        self.ensure_registration_handle_capacity()?;
        let generation = self.generation;
        let pending = self.pending_disposers.clone();
        foreign
            .effect_sync(move || {
                pending.lock().push((generation, contract, callback));
            })
            .map_err(|error| host_error(error.to_string()))?;
        let id = self.alloc_registration_handle()?;
        Ok(Ok(id))
    }
}

impl cordis::plugin::service::Host for HostState {
    async fn provide(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: u32,
        packet: ValuePacket,
    ) -> wasmtime::Result<Result<(), String>> {
        self.verify_context(&context)?;
        if let Err(error) =
            validate_service_operation(&self.service_contracts, contract, WasmOutputService::NAME)
        {
            return Ok(Err(error));
        }
        validate_packet(&packet).map_err(|error| host_error(error.to_string()))?;
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        foreign
            .provide(Arc::new(WasmOutputService(packet)))
            .map(|_| Ok(()))
            .map_err(|error| host_error(error.to_string()))
    }

    async fn consume(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: u32,
    ) -> wasmtime::Result<Result<ValuePacket, String>> {
        self.verify_context(&context)?;
        if let Err(error) =
            validate_service_operation(&self.service_contracts, contract, WasmInputService::NAME)
        {
            return Ok(Err(error));
        }
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let value = foreign
            .try_service::<WasmInputService>()
            .map_err(|error| host_error(error.to_string()))?;
        validate_packet(&value.0).map_err(|error| host_error(error.to_string()))?;
        Ok(Ok(value.0.clone()))
    }
}

impl HostState {
    fn verify_context(
        &self,
        context: &Resource<cordis::plugin::context::Context>,
    ) -> wasmtime::Result<()> {
        if context.rep() == self.context_rep {
            Ok(())
        } else {
            Err(host_error("stale or foreign generation context"))
        }
    }
}

pub struct WasmInstance {
    store: Option<Store<HostState>>,
    bindings: Option<Plugin>,
    pending_disposers: Arc<Mutex<Vec<(u64, u32, u32)>>>,
    definition: Arc<Declaration>,
    _engine: WasmEngine,
    observer: WasmObserver,
    actor: Arc<GuestActor>,
    actor_sender: Option<tokio::sync::mpsc::Sender<ActorCommand>>,
    actor_receiver: Option<tokio::sync::mpsc::Receiver<ActorCommand>>,
    generation: u64,
    lifecycle: Arc<Mutex<Option<ForeignContext>>>,
    interrupted: Arc<AtomicBool>,
    interrupt_signal: Arc<tokio::sync::Notify>,
    _hard_interrupt_completion: Arc<HardInterruptCompletion>,
}

impl ForeignInstance for WasmInstance {
    type Error = WasmError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            let domain = self
                .store
                .as_ref()
                .expect("Store lives until activation completes")
                .data()
                .portable_execution_domain
                .clone();
            context
                .bind_portable_execution_domain(domain)
                .map_err(|err| WasmError::new(FailureKind::Host, err.to_string()))?;
            *self.lifecycle.lock() = Some(context.clone());
            let store = self
                .store
                .as_mut()
                .expect("Store lives until activation completes");
            let generation = store.data().generation;
            let context_rep = store.data().context_rep;
            store.data_mut().foreign = Some(context.clone());
            let _guest_call = GuestCallGuard::new(&self.observer);
            let call = self
                .bindings
                .as_ref()
                .expect("bindings live through activation")
                .cordis_plugin_guest_plugin()
                .call_activate(
                    &mut *store,
                    Resource::new_own(context_rep),
                    &self.definition.initial_config,
                );
            let result = match call.await {
                Ok(result) => result,
                Err(error) => {
                    let error = WasmError::engine(error).at_phase("activation", "rolled-back");
                    settle_trapped_waterfalls(store.data_mut(), &error.to_string()).await;
                    #[cfg(feature = "test-support")]
                    if self
                        ._engine
                        .inner
                        .t110_retain_failed_store
                        .swap(false, Ordering::SeqCst)
                    {
                        let retained = self
                            .store
                            .take()
                            .expect("T110 mutation retains the failed Store once");
                        self._engine
                            .inner
                            .t110_retained_failed_stores
                            .lock()
                            .push(retained);
                    }
                    return Err(error);
                }
            }
            .map_err(|error| {
                WasmError::new(
                    FailureKind::Guest,
                    format!("{}: {}", error.code, error.message),
                )
                .at_phase("activation", "rolled-back")
            })?;
            store.data_mut().account_resource();
            let store = self
                .store
                .take()
                .expect("activation transfers Store to actor");
            let bindings = self
                .bindings
                .take()
                .expect("activation transfers bindings to actor");
            let runtime = GuestRuntime {
                store,
                bindings,
                resource: result,
            };
            *self.actor.sender.lock() = self.actor_sender.take();
            let receiver = self
                .actor_receiver
                .take()
                .expect("actor receiver transfers once");
            let stream = ActorStreamLease::new(&self.observer);
            tokio::spawn(run_actor(
                runtime,
                receiver,
                Arc::downgrade(&self.actor),
                self.interrupted.clone(),
                self.interrupt_signal.clone(),
                stream,
            ));
            self.observer
                .trace
                .lock()
                .push(format!("activate:g{generation}"));
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            let lifecycle = self.lifecycle.clone();
            let hard_interrupt_completion = self._hard_interrupt_completion.clone();
            let mut errors = Vec::new();
            let disposers = std::mem::take(&mut *self.pending_disposers.lock());
            for (owner, contract, callback) in disposers {
                if let Err(error) = self.actor.invoke(callback, unit_packet()).await {
                    if self.actor.terminated.load(Ordering::SeqCst) {
                        self.observer
                            .trace
                            .lock()
                            .push(format!("guest-terminated:g{}", self.generation));
                        if let Some(teardown) = self.actor.take_teardown_error() {
                            errors.push(teardown);
                        }
                        drop(lifecycle);
                        drop(hard_interrupt_completion);
                        return WasmError::fold_teardown_errors(errors).map_or(Ok(()), Err);
                    }
                    self.observer
                        .trace
                        .lock()
                        .push(format!("guest-disposer-error:g{owner}:c{contract}"));
                    errors.push(error);
                    continue;
                }
                self.observer
                    .trace
                    .lock()
                    .push(format!("guest-disposer:g{owner}:c{contract}"));
            }
            let shutdown = match self.actor.shutdown().await {
                Ok(shutdown) => shutdown,
                Err(error) => {
                    errors.push(error);
                    if let Some(teardown) = self.actor.take_teardown_error() {
                        errors.push(teardown);
                    }
                    drop(lifecycle);
                    drop(hard_interrupt_completion);
                    return Err(WasmError::fold_teardown_errors(errors)
                        .expect("at least shutdown error was recorded"));
                }
            };
            let GuestShutdown::Runtime(runtime) = shutdown else {
                self.observer
                    .trace
                    .lock()
                    .push(format!("guest-terminated:g{}", self.generation));
                if let Some(teardown) = self.actor.take_teardown_error() {
                    errors.push(teardown);
                }
                drop(lifecycle);
                drop(hard_interrupt_completion);
                return WasmError::fold_teardown_errors(errors).map_or(Ok(()), Err);
            };
            if let Some(teardown) = self.actor.take_teardown_error() {
                errors.push(teardown);
            }
            let mut runtime = *runtime;
            let generation = runtime.store.data().generation;
            let _guest_call = GuestCallGuard::new(&self.observer);
            let guest_instance = runtime
                .bindings
                .cordis_plugin_guest_plugin()
                .plugin_instance();
            self.observer
                .trace
                .lock()
                .push(format!("guest-close-enter:g{generation}"));
            let close = guest_instance.call_close(
                &mut runtime.store,
                runtime.resource,
                cordis::plugin::types::CloseReason::Dispose,
            );
            match close.await {
                Ok(Ok(())) => self
                    .observer
                    .trace
                    .lock()
                    .push(format!("guest-close:g{generation}")),
                Ok(Err(error)) => {
                    errors.push(WasmError::new(
                        FailureKind::Guest,
                        format!("{}: {}", error.code, error.message),
                    ));
                }
                Err(error) => {
                    self.observer
                        .trace
                        .lock()
                        .push(format!("guest-close-error:g{generation}"));
                    errors.push(WasmError::engine(error));
                }
            }
            if let Err(error) = runtime
                .resource
                .resource_drop_async(&mut runtime.store)
                .await
            {
                errors.push(WasmError::engine(error));
            }
            runtime.store.data_mut().retire_resource();
            self.observer
                .trace
                .lock()
                .push(format!("resource-drop:g{generation}"));
            if let Some(error) = runtime.drain_portable_capabilities().await {
                errors.push(error);
            }
            drop(runtime);
            drop(lifecycle);
            drop(hard_interrupt_completion);
            WasmError::fold_teardown_errors(errors).map_or(Ok(()), Err)
        })
    }
}

fn validate_descriptor(
    descriptor: &cordis::plugin::types::PluginDescriptor,
    declaration: &Declaration,
) -> Result<(), WasmError> {
    let reject = |message: String| {
        WasmError::new(
            FailureKind::Abi,
            format!("phase=descriptor terminal=rejected: {message}"),
        )
    };
    if descriptor.id != declaration.plugin_id {
        return Err(reject(format!(
            "plugin id mismatch: expected {}, got {}",
            declaration.plugin_id, descriptor.id
        )));
    }
    if descriptor.world_coordinate != BASE_WORLD {
        return Err(reject(format!(
            "world mismatch: {}",
            descriptor.world_coordinate
        )));
    }
    if descriptor.value_schema != VALUE_PACKET_SCHEMA {
        return Err(reject(format!(
            "value schema mismatch: {}",
            descriptor.value_schema
        )));
    }

    let actual = WasmOperationContracts {
        services: descriptor.services.clone(),
        events: descriptor.events.clone(),
        effects: descriptor.effect_contracts.clone(),
    };
    validate_operation_contracts(&actual).map_err(reject)?;
    compare_operation_contracts(&declaration.operations, &actual).map_err(reject)?;
    Ok(())
}

fn validate_operation_contracts(operations: &WasmOperationContracts) -> Result<(), String> {
    let mut known_contracts = BTreeSet::new();
    for service in &operations.services {
        validate_contract(&service.contract)?;
        if service.name.is_empty() || !known_contracts.insert(service.id) {
            return Err(format!(
                "invalid or duplicate service contract {}",
                service.id
            ));
        }
    }
    for event in &operations.events {
        validate_contract(&event.args)?;
        validate_contract(&event.output)?;
        if event.name.is_empty() || !known_contracts.insert(event.id) {
            return Err(format!("invalid or duplicate event contract {}", event.id));
        }
    }
    for contract in &operations.effects {
        if !known_contracts.insert(*contract) {
            return Err(format!("duplicate effect contract {contract}"));
        }
    }
    Ok(())
}

fn compare_operation_contracts(
    expected: &WasmOperationContracts,
    actual: &WasmOperationContracts,
) -> Result<(), String> {
    let expected_services = expected
        .services
        .iter()
        .map(|service| (service.id, service))
        .collect::<BTreeMap<_, _>>();
    let actual_services = actual
        .services
        .iter()
        .map(|service| (service.id, service))
        .collect::<BTreeMap<_, _>>();
    if expected_services.len() != actual_services.len() {
        return Err(format!(
            "service contract count mismatch: expected {}, got {}",
            expected_services.len(),
            actual_services.len()
        ));
    }
    for (id, expected) in expected_services {
        let Some(actual) = actual_services.get(&id) else {
            return Err(format!("missing service contract {id}"));
        };
        if expected.name != actual.name || !same_contract(&expected.contract, &actual.contract) {
            return Err(format!("service contract {id} identity mismatch"));
        }
    }

    let expected_events = expected
        .events
        .iter()
        .map(|event| (event.id, event))
        .collect::<BTreeMap<_, _>>();
    let actual_events = actual
        .events
        .iter()
        .map(|event| (event.id, event))
        .collect::<BTreeMap<_, _>>();
    if expected_events.len() != actual_events.len() {
        return Err(format!(
            "event contract count mismatch: expected {}, got {}",
            expected_events.len(),
            actual_events.len()
        ));
    }
    for (id, expected) in expected_events {
        let Some(actual) = actual_events.get(&id) else {
            return Err(format!("missing event contract {id}"));
        };
        if expected.name != actual.name
            || !same_contract(&expected.args, &actual.args)
            || !same_contract(&expected.output, &actual.output)
        {
            return Err(format!("event contract {id} identity mismatch"));
        }
    }

    let expected_effects = expected.effects.iter().copied().collect::<BTreeSet<_>>();
    let actual_effects = actual.effects.iter().copied().collect::<BTreeSet<_>>();
    if expected_effects != actual_effects {
        return Err(format!(
            "effect contract identity mismatch: expected {expected_effects:?}, got {actual_effects:?}"
        ));
    }
    Ok(())
}

fn same_contract(left: &PortableContract, right: &PortableContract) -> bool {
    left.namespace == right.namespace
        && left.package_name == right.package_name
        && left.interface_name == right.interface_name
        && left.exact_version == right.exact_version
        && left.schema_sha256 == right.schema_sha256
}

fn validate_contract(contract: &PortableContract) -> Result<(), String> {
    if contract.namespace.is_empty()
        || contract.package_name.is_empty()
        || contract.interface_name.is_empty()
        || contract.exact_version.is_empty()
    {
        return Err("portable contract coordinate contains an empty segment".into());
    }
    if contract.schema_sha256.len() != 64
        || !contract
            .schema_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err("portable contract schema digest is not lower-case SHA-256".into());
    }
    Ok(())
}

pub fn validate_packet(packet: &ValuePacket) -> Result<(), WasmError> {
    let root = usize::try_from(packet.root)
        .map_err(|_| WasmError::new(FailureKind::Abi, "packet root overflow"))?;
    if root >= packet.nodes.len() {
        return Err(WasmError::new(
            FailureKind::Abi,
            "packet root is out of range",
        ));
    }
    let mut owned = BTreeSet::new();
    for attachment in &packet.resources {
        if attachment.ownership == AttachmentOwnership::Owned && !owned.insert(attachment.handle) {
            return Err(WasmError::new(
                FailureKind::Abi,
                "duplicate owned attachment",
            ));
        }
    }
    let mut edges = vec![Vec::<usize>::new(); packet.nodes.len()];
    for (index, node) in packet.nodes.iter().enumerate() {
        match node {
            ValueNode::Text(_) | ValueNode::Bytes(_) => {}
            ValueNode::Sequence(items) => {
                for target in items {
                    edges[index].push(packet_reference(*target, packet.nodes.len())?);
                }
            }
            ValueNode::Fields(fields) => {
                for (_, target) in fields {
                    edges[index].push(packet_reference(*target, packet.nodes.len())?);
                }
            }
            ValueNode::CaseValue((_, target)) => {
                edges[index].push(packet_reference(*target, packet.nodes.len())?);
            }
            ValueNode::Attachment(resource)
                if usize::try_from(*resource)
                    .ok()
                    .is_none_or(|i| i >= packet.resources.len()) =>
            {
                return Err(WasmError::new(
                    FailureKind::Abi,
                    "packet attachment is out of range",
                ));
            }
            _ => {}
        }
    }
    let mut states = vec![0_u8; packet.nodes.len()];
    for start in std::iter::once(root).chain((0..packet.nodes.len()).filter(|index| *index != root))
    {
        if states[start] != 0 {
            continue;
        }
        states[start] = 1;
        let mut stack = vec![(start, 0_usize)];
        while let Some((node, next)) = stack.last_mut() {
            if *next == edges[*node].len() {
                states[*node] = 2;
                stack.pop();
                continue;
            }
            let target = edges[*node][*next];
            *next += 1;
            match states[target] {
                0 => {
                    states[target] = 1;
                    stack.push((target, 0));
                }
                1 => return Err(WasmError::new(FailureKind::Abi, "packet contains a cycle")),
                2 => {}
                _ => unreachable!("packet traversal state is closed"),
            }
        }
    }
    Ok(())
}

fn packet_reference(reference: u32, node_count: usize) -> Result<usize, WasmError> {
    let target = usize::try_from(reference)
        .map_err(|_| WasmError::new(FailureKind::Abi, "packet reference overflow"))?;
    if target >= node_count {
        return Err(WasmError::new(
            FailureKind::Abi,
            "packet reference is out of range",
        ));
    }
    Ok(target)
}

pub fn unit_packet() -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Unit],
        resources: Vec::new(),
    }
}

#[cfg(test)]
pub(crate) mod contract_registration_tests {
    use super::*;

    #[tokio::test]
    async fn store_readiness_is_lossless_and_accepts_crossed_thresholds() {
        let observer = WasmObserver::default();

        // Publish before either waiter subscribes: watch retains the state.
        observer.publish_live_stores(3);
        observer.wait_for_live_stores_at_least(2).await;

        // Destruction may cross the requested count between observations.
        observer.publish_live_stores(0);
        observer.wait_for_live_stores_at_most(1).await;
    }

    #[tokio::test]
    async fn generated_guest_registration_projects_disposed_snapshot_as_wit_stale_generation() {
        let root = Context::new();
        let (fiber, context) = captured_context(&root).await;
        let contract = |interface_name: &str| PortableContract {
            namespace: "cordis.fixture".into(),
            package_name: "lifecycle".into(),
            interface_name: interface_name.into(),
            exact_version: "1.0.0".into(),
            schema_sha256: "4f6f92944c1cb61edca34bfdd74e7d30a6690decd44532c95a0ebc04355f1ca2"
                .into(),
        };
        let executor = WasmExecutor::new().unwrap();
        let definition = executor
            .prepare(WasmPluginConfig {
                bytes: Arc::from(
                    &include_bytes!("../tests/fixtures/rust-guest.component.wasm")[..],
                ),
                plugin_id: "cordis.fixture.rust".into(),
                world: BASE_WORLD.into(),
                value_schema: VALUE_PACKET_SCHEMA.into(),
                operations: WasmOperationContracts {
                    services: vec![
                        ServiceDeclaration {
                            id: 10,
                            name: "cordis.wasm.input".into(),
                            contract: contract("input"),
                        },
                        ServiceDeclaration {
                            id: 11,
                            name: "cordis.wasm.output".into(),
                            contract: contract("output"),
                        },
                    ],
                    events: vec![
                        EventDeclaration {
                            id: 20,
                            name: "cordis.wasm.query".into(),
                            args: contract("query-args"),
                            output: contract("query-output"),
                        },
                        EventDeclaration {
                            id: 21,
                            name: "cordis.wasm.flow".into(),
                            args: contract("flow-args"),
                            output: contract("flow-output"),
                        },
                    ],
                    effects: vec![7, 8],
                },
                initial_config: ValuePacket {
                    root: 0,
                    nodes: vec![ValueNode::Text("portable-event-provide".into())],
                    resources: Vec::new(),
                },
                control: None,
            })
            .unwrap();
        let mut instance = executor.instantiate(definition).await.unwrap();
        let hook = Arc::new(PortableEventRegistrationTestHook {
            snapshot_captured: tokio::sync::Barrier::new(2),
            resume_commit: tokio::sync::Barrier::new(2),
        });
        instance
            .store
            .as_mut()
            .unwrap()
            .data_mut()
            .portable_event_registration_hook = Some(hook.clone());

        let activate = instance.activate(context);
        let close_generation = async {
            hook.snapshot_captured.wait().await;
            fiber.dispose().await.unwrap();
            hook.resume_commit.wait().await;
        };
        let (result, ()) = tokio::join!(activate, close_generation);
        let error = result.expect_err("disposed registration snapshot must fail activation");
        assert!(
            error
                .to_string()
                .contains("portable-event/stale-generation")
        );
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }

    #[test]
    fn registration_contract_mismatch_retains_its_event_identity() {
        let error = portable_event_registration_error(
            cordis_executor::ForeignEventRegistrationError::Registration(
                cordis_core::event::ListenerRegistrationError::EventContractMismatch {
                    event: "cordis.test.lookup".into(),
                },
            ),
        );
        assert!(matches!(
            error,
            cordis::plugin::portable_event::Error::ContractMismatch(event)
                if event == "cordis.test.lookup"
        ));
    }
    use cordis_core::{Context, Plugin as CorePlugin, PreparedPlugin};
    use cordis_executor::{ForeignPlugin, PluginExecutor};
    use std::convert::Infallible;

    #[derive(Default)]
    struct ContextCapture {
        context: Arc<Mutex<Option<ForeignContext>>>,
    }

    struct ContextCaptureInstance {
        context: Arc<Mutex<Option<ForeignContext>>>,
    }

    impl PluginExecutor for ContextCapture {
        type Config = ();
        type Definition = ();
        type Instance = ContextCaptureInstance;
        type Error = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Self::Instance, Infallible>> {
            Box::pin(std::future::ready(Ok(ContextCaptureInstance {
                context: self.context.clone(),
            })))
        }
    }

    impl ForeignInstance for ContextCaptureInstance {
        type Error = Infallible;

        fn activate<'a>(
            &'a mut self,
            context: ForeignContext,
        ) -> ExecutorFuture<'a, Result<(), Infallible>> {
            *self.context.lock() = Some(context);
            Box::pin(std::future::ready(Ok(())))
        }

        fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
            Box::pin(std::future::ready(Ok(())))
        }
    }

    pub(crate) async fn captured_context(
        root: &Context,
    ) -> (cordis_core::FiberHandle, ForeignContext) {
        let capture = Arc::new(ContextCapture::default());
        let plugin = ForeignPlugin::new("event-dispatch-capture", capture.clone());
        let input = CorePlugin::prepare(&plugin, ()).unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = capture.context.lock().take().unwrap();
        (fiber, context)
    }

    pub(crate) fn test_host_state(foreign: ForeignContext, observer: WasmObserver) -> HostState {
        observer.resources.lock().inc_stores();
        HostState {
            generation: 1,
            generation_id: WasmGenerationId(1),
            context_rep: CONTEXT_RESOURCE_REP,
            foreign: Some(foreign),
            next_registration: AtomicU32::new(0),
            pending_disposers: Arc::new(Mutex::new(Vec::new())),
            observer,
            actor: Weak::new(),
            portable_execution_domain: PortableExecutionDomain::serialized(),
            instance_accounted: false,
            handles: Vec::new(),
            resources: 0,
            control: None,
            service_contracts: BTreeMap::new(),
            effect_contracts: BTreeSet::new(),
            event_contracts: BTreeMap::new(),
            wasi: WasiCtx::builder().build(),
            wasi_resources: ResourceTable::new(),
            next_portable_reference: 0,
            portable_references: BTreeMap::new(),
            next_capability_rep: Arc::new(AtomicU32::new(0)),
            capability_issuances: BTreeMap::new(),
            capability_owners: BTreeMap::new(),
            capability_references: BTreeMap::new(),
            capability_operations: BTreeMap::new(),
            capability_senders: BTreeMap::new(),
            capability_receivers: BTreeMap::new(),
            pending_capability_terminals: Arc::new(Mutex::new(BTreeMap::new())),
            next_capability_terminal_cursor: AtomicU32::new(0),
            capability_terminal_identity_limit: u32::MAX,
            next_invocation_receipt: 0,
            invocation_receipts: BTreeMap::new(),
            next_continuation_rep: 0,
            continuations: BTreeMap::new(),
            next_listener_registration_rep: 0,
            listener_registrations: BTreeMap::new(),
            continuation_failures: BTreeMap::new(),
            next_waterfall_suspension_rep: 0,
            waterfall_suspensions: BTreeMap::new(),
            portable_event_registration_hook: None,
        }
    }

    #[tokio::test]
    async fn exhausted_wit_owner_id_does_not_publish_an_issuance_receipt() {
        use cordis::plugin::portable_capability::{Contract, Host};

        let root = Context::new();
        let (fiber, foreign) = captured_context(&root).await;
        assert!(
            foreign
                .bind_portable_execution_domain(PortableExecutionDomain::serialized())
                .is_ok()
        );
        let mut state = test_host_state(foreign, WasmObserver::default());
        let control = WasmGenerationControlPort::new();
        let mut receipt = control.arm_capability_terminal_receipt(5, 0).unwrap();
        {
            let mut receipts = control.capability_terminal_receipts.lock();
            let unbound = receipts.remove(&None).unwrap();
            receipts.insert(Some(state.generation_id), unbound);
        }
        state.control = Some(control);
        state.next_capability_rep.store(u32::MAX, Ordering::SeqCst);

        let result = state
            .issue(
                Resource::new_borrow(CONTEXT_RESOURCE_REP),
                Contract {
                    namespace: "cordis.test".into(),
                    package_name: "wasm-terminal-ledger".into(),
                    interface_name: "issue".into(),
                    exact_version: "1.0.0".into(),
                    schema_sha256: vec![7; 32],
                },
                5,
            )
            .await;
        assert!(result.is_err());
        assert!(state.capability_issuances.is_empty());
        assert!(state.capability_owners.is_empty());
        assert!(matches!(
            receipt.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(state);
        fiber.dispose().await.unwrap();
    }

    fn test_capability_contract(name: &str) -> CorePortableContract {
        CorePortableContract::new(
            "cordis.test",
            "wasm-terminal-ledger",
            name,
            "1.0.0",
            [7; 32],
        )
        .unwrap()
    }

    fn blocking_cleanup() -> (
        PortableCapabilityCleanup,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let cleanup_entered = entered.clone();
        let cleanup_proceed = proceed.clone();
        let cleanup = PortableCapabilityCleanup::new(move || {
            let entered = cleanup_entered.clone();
            let proceed = cleanup_proceed.clone();
            async move {
                entered.notify_one();
                proceed.notified().await;
                Ok::<(), std::io::Error>(())
            }
        });
        (cleanup, entered, proceed)
    }

    async fn join_pending_capability_terminals(state: &mut HostState) {
        let pending = std::mem::take(&mut *state.pending_capability_terminals.lock());
        for (_, task) in pending {
            task.await.unwrap();
        }
    }

    async fn capability_test_contexts(
        root: &Context,
    ) -> (
        cordis_core::FiberHandle,
        ForeignContext,
        cordis_core::FiberHandle,
        ForeignContext,
    ) {
        let (provider_fiber, provider) = captured_context(root).await;
        let (consumer_fiber, consumer) = captured_context(root).await;
        assert!(
            provider
                .bind_portable_execution_domain(PortableExecutionDomain::serialized())
                .is_ok()
        );
        assert!(
            consumer
                .bind_portable_execution_domain(PortableExecutionDomain::serialized())
                .is_ok()
        );
        (provider_fiber, provider, consumer_fiber, consumer)
    }

    #[tokio::test]
    async fn explicit_wit_owner_release_retires_only_after_core_cleanup() {
        let root = Context::new();
        let (provider_fiber, provider, consumer_fiber, consumer) =
            capability_test_contexts(&root).await;
        let contract = test_capability_contract("owner");
        let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
            Arc::new(|packet| async move { Ok(packet) });
        let (cleanup, entered, proceed) = blocking_cleanup();
        let owner = provider
            .issue_portable_capability_with_cleanup(contract.clone(), endpoint, cleanup)
            .unwrap();
        let transfer = owner.stage_transfer(CoreValuePacket {
            root: 0,
            nodes: vec![CorePortableValueNode::Unit],
        });
        let (_, owner) = consumer
            .accept_portable_capability_transfer(transfer, &contract)
            .unwrap_or_else(|failure| panic!("transfer refused: {}", failure.error()));
        let observer = WasmObserver::default();
        let mut state = test_host_state(consumer, observer.clone());
        state.capability_owners.insert(1, owner);
        state.account_capability_resource();

        {
            let mut release = Box::pin(
                cordis::plugin::portable_capability::HostCapabilityOwner::release(
                    &mut state,
                    Resource::new_own(1),
                ),
            );
            tokio::select! {
                _ = entered.notified() => {}
                _ = &mut release => panic!("release completed before cleanup was permitted"),
            }
            assert_eq!(observer.resources().resources, 1);
        }
        assert_eq!(observer.resources().resources, 1);
        proceed.notify_one();
        join_pending_capability_terminals(&mut state).await;
        assert_eq!(observer.resources().resources, 0);
        drop(state);
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
        consumer_fiber.dispose().await.unwrap();
        provider_fiber.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn explicit_wit_operation_cancel_retires_only_after_core_cleanup() {
        let root = Context::new();
        let (provider_fiber, provider, consumer_fiber, consumer) =
            capability_test_contexts(&root).await;
        let contract = test_capability_contract("operation");
        let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
            Arc::new(|packet| async move { Ok(packet) });
        let owner = provider
            .issue_portable_capability(contract.clone(), endpoint)
            .unwrap();
        let transfer = owner.stage_transfer(CoreValuePacket {
            root: 0,
            nodes: vec![CorePortableValueNode::Unit],
        });
        let (_, owner) = consumer
            .accept_portable_capability_transfer(transfer, &contract)
            .unwrap_or_else(|failure| panic!("transfer refused: {}", failure.error()));
        let reference = consumer.borrow_portable_capability(&owner).unwrap();
        let (cleanup, entered, proceed) = blocking_cleanup();
        let operation = reference
            .start_with_cleanup(
                CoreValuePacket {
                    root: 0,
                    nodes: vec![CorePortableValueNode::Unit],
                },
                cleanup,
            )
            .await
            .unwrap();
        let observer = WasmObserver::default();
        let mut state = test_host_state(consumer, observer.clone());
        state.capability_operations.insert(1, operation);
        state.account_capability_resource();

        {
            let mut cancel = Box::pin(
                cordis::plugin::portable_capability::HostCapabilityOperation::cancel(
                    &mut state,
                    Resource::new_own(1),
                ),
            );
            tokio::select! {
                _ = entered.notified() => {}
                _ = &mut cancel => panic!("cancel completed before cleanup was permitted"),
            }
            assert_eq!(observer.resources().resources, 1);
        }
        assert_eq!(observer.resources().resources, 1);
        proceed.notify_one();
        join_pending_capability_terminals(&mut state).await;
        assert_eq!(observer.resources().resources, 0);
        drop(state);
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
        owner.release().await.unwrap();
        consumer_fiber.dispose().await.unwrap();
        provider_fiber.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn explicit_wit_stream_close_retires_only_after_core_cleanup() {
        let root = Context::new();
        let (provider_fiber, provider, consumer_fiber, consumer) =
            capability_test_contexts(&root).await;
        let contract = test_capability_contract("stream");
        let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
            Arc::new(|packet| async move { Ok(packet) });
        let owner = provider
            .issue_portable_capability(contract.clone(), endpoint)
            .unwrap();
        let transfer = owner.stage_transfer(CoreValuePacket {
            root: 0,
            nodes: vec![CorePortableValueNode::Unit],
        });
        let (_, owner) = consumer
            .accept_portable_capability_transfer(transfer, &contract)
            .unwrap_or_else(|failure| panic!("transfer refused: {}", failure.error()));
        let reference = consumer.borrow_portable_capability(&owner).unwrap();
        let (cleanup, entered, proceed) = blocking_cleanup();
        let (_sender, receiver) = reference.open_stream_with_cleanup(1, cleanup).unwrap();
        let observer = WasmObserver::default();
        let mut state = test_host_state(consumer, observer.clone());
        state.capability_receivers.insert(1, receiver);
        state.account_capability_resource();

        {
            let mut close = Box::pin(
                cordis::plugin::portable_capability::HostCapabilityStreamReceiver::close(
                    &mut state,
                    Resource::new_own(1),
                ),
            );
            tokio::select! {
                _ = entered.notified() => {}
                _ = &mut close => panic!("close completed before cleanup was permitted"),
            }
            assert_eq!(observer.resources().resources, 1);
        }
        assert_eq!(observer.resources().resources, 1);
        proceed.notify_one();
        join_pending_capability_terminals(&mut state).await;
        assert_eq!(observer.resources().resources, 0);
        drop(state);
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
        owner.release().await.unwrap();
        consumer_fiber.dispose().await.unwrap();
        provider_fiber.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_terminal_imports_reap_and_reuse_the_store_identity() {
        let root = Context::new();
        let (provider_fiber, provider, consumer_fiber, consumer) =
            capability_test_contexts(&root).await;
        let contract = test_capability_contract("reused-terminal");
        let observer = WasmObserver::default();
        let mut state = test_host_state(consumer, observer.clone());
        state.capability_terminal_identity_limit = 1;

        for cycle in 0..4 {
            let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
                Arc::new(|packet| async move { Ok(packet) });
            let (cleanup, entered, proceed) = blocking_cleanup();
            let owner = provider
                .issue_portable_capability_with_cleanup(contract.clone(), endpoint, cleanup)
                .unwrap();
            let transfer = owner.stage_transfer(CoreValuePacket {
                root: 0,
                nodes: vec![CorePortableValueNode::Unit],
            });
            let (_, owner) = state
                .foreign
                .as_ref()
                .unwrap()
                .accept_portable_capability_transfer(transfer, &contract)
                .unwrap_or_else(|failure| panic!("transfer refused: {}", failure.error()));
            state.capability_owners.insert(1, owner);
            state.account_capability_resource();
            {
                let mut release = Box::pin(
                    cordis::plugin::portable_capability::HostCapabilityOwner::release(
                        &mut state,
                        Resource::new_own(1),
                    ),
                );
                tokio::select! {
                    _ = entered.notified() => {}
                    _ = &mut release => panic!("cycle {cycle} completed before cancellation"),
                }
            }
            proceed.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if state.pending_capability_terminals.lock().is_empty() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("completed terminal tasks self-reap without caller ownership");
            assert_eq!(observer.resources().resources, 0);
        }

        drop(state);
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
        consumer_fiber.dispose().await.unwrap();
        provider_fiber.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn terminal_identity_refusal_preserves_every_active_representation() {
        let root = Context::new();
        let (provider_fiber, provider, consumer_fiber, consumer) =
            capability_test_contexts(&root).await;
        let contract = test_capability_contract("identity-refusal");
        let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
            Arc::new(|packet| async move { Ok(packet) });
        let owner = provider
            .issue_portable_capability(contract.clone(), endpoint)
            .unwrap();
        let transfer = owner.stage_transfer(CoreValuePacket {
            root: 0,
            nodes: vec![CorePortableValueNode::Unit],
        });
        let (_, owner) = consumer
            .accept_portable_capability_transfer(transfer, &contract)
            .unwrap_or_else(|failure| panic!("transfer refused: {}", failure.error()));
        let reference = consumer.borrow_portable_capability(&owner).unwrap();
        let operation = reference
            .start(CoreValuePacket {
                root: 0,
                nodes: vec![CorePortableValueNode::Unit],
            })
            .await
            .unwrap();
        let (_sender, receiver) = reference.open_stream(1).unwrap();
        let observer = WasmObserver::default();
        let mut state = test_host_state(consumer, observer.clone());
        state.capability_owners.insert(1, owner);
        state.capability_operations.insert(2, operation);
        state.capability_receivers.insert(3, receiver);
        for _ in 0..3 {
            state.account_capability_resource();
        }
        state.capability_terminal_identity_limit = 0;

        assert!(
            cordis::plugin::portable_capability::HostCapabilityOwner::release(
                &mut state,
                Resource::new_own(1),
            )
            .await
            .is_err()
        );
        assert!(
            cordis::plugin::portable_capability::HostCapabilityOperation::cancel(
                &mut state,
                Resource::new_own(2),
            )
            .await
            .is_err()
        );
        assert!(
            cordis::plugin::portable_capability::HostCapabilityStreamReceiver::close(
                &mut state,
                Resource::new_own(3),
            )
            .await
            .is_err()
        );
        assert!(state.capability_owners.contains_key(&1));
        assert!(state.capability_operations.contains_key(&2));
        assert!(state.capability_receivers.contains_key(&3));
        assert_eq!(observer.resources().resources, 3);

        state.capability_terminal_identity_limit = u32::MAX;
        cordis::plugin::portable_capability::HostCapabilityOperation::cancel(
            &mut state,
            Resource::new_own(2),
        )
        .await
        .unwrap()
        .unwrap();
        cordis::plugin::portable_capability::HostCapabilityStreamReceiver::close(
            &mut state,
            Resource::new_own(3),
        )
        .await
        .unwrap()
        .unwrap();
        cordis::plugin::portable_capability::HostCapabilityOwner::release(
            &mut state,
            Resource::new_own(1),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(observer.resources().resources, 0);
        drop(state);
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
        consumer_fiber.dispose().await.unwrap();
        provider_fiber.dispose().await.unwrap();
    }

    #[test]
    fn service_operations_follow_the_validated_descriptor_identity() {
        let contracts = BTreeMap::from([
            (41, WasmInputService::NAME.to_owned()),
            (99, WasmOutputService::NAME.to_owned()),
        ]);
        assert!(validate_service_operation(&contracts, 41, WasmInputService::NAME).is_ok());
        assert!(validate_service_operation(&contracts, 99, WasmOutputService::NAME).is_ok());
        assert!(validate_service_operation(&contracts, 10, WasmInputService::NAME).is_err());
        assert!(validate_service_operation(&contracts, 41, WasmOutputService::NAME).is_err());
    }

    #[test]
    fn effect_registration_requires_a_declared_identity() {
        let contracts = BTreeSet::from([7, 8]);
        assert!(validate_effect_registration(&contracts, 7).is_ok());
        assert_eq!(
            validate_effect_registration(&contracts, 999).unwrap_err(),
            "unknown effect contract 999"
        );
    }

    #[test]
    fn deeply_nested_packets_do_not_consume_the_native_call_stack() {
        const NODE_COUNT: usize = 100_000;
        let mut nodes = (1..NODE_COUNT)
            .map(|target| ValueNode::Sequence(vec![u32::try_from(target).unwrap()]))
            .collect::<Vec<_>>();
        nodes.push(ValueNode::Unit);
        validate_packet(&ValuePacket {
            root: 0,
            nodes,
            resources: Vec::new(),
        })
        .unwrap();
    }

    #[test]
    fn cycles_are_rejected_even_when_the_root_cannot_reach_them() {
        let error = validate_packet(&ValuePacket {
            root: 0,
            nodes: vec![
                ValueNode::Unit,
                ValueNode::Sequence(vec![2]),
                ValueNode::Sequence(vec![1]),
            ],
            resources: Vec::new(),
        })
        .unwrap_err();
        assert_eq!(error.kind, FailureKind::Abi);
        assert_eq!(error.message, "packet contains a cycle");
    }

    #[test]
    fn malformed_portable_packets_remain_structured_guest_errors() {
        let error = portable_request(ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Sequence(vec![99])],
            resources: Vec::new(),
        })
        .unwrap_err();
        let cordis::plugin::portable_service::Error::MalformedPacket(message) = error else {
            panic!("malformed packet lost its structured classification");
        };
        assert!(!message.is_empty());
    }

    #[test]
    fn stale_portable_generation_remains_a_structured_lifecycle_error() {
        let cordis::plugin::portable_service::Error::StaleGeneration(message) =
            portable_error(PortableServiceError::StaleGeneration)
        else {
            panic!("stale generation was flattened into an adapter error");
        };
        assert_eq!(message, "portable Service consumer generation is stale");
    }

    #[test]
    fn unbound_portable_domain_remains_a_structured_configuration_error() {
        let cordis::plugin::portable_service::Error::ExecutionDomainUnbound(message) =
            portable_error(PortableServiceError::ExecutionDomainUnbound)
        else {
            panic!("unbound execution domain was flattened into an adapter error");
        };
        assert_eq!(message, "portable execution domain is not bound");
    }

    #[test]
    fn event_registration_requires_the_declared_identity_and_shape() {
        let contracts = BTreeMap::from([
            (20, WasmQueryEvent::NAME.to_owned()),
            (21, WasmFlowEvent::NAME.to_owned()),
        ]);
        assert!(
            validate_event_registration(
                &contracts,
                20,
                &cordis::plugin::types::EventListenerKind::Responder,
            )
            .is_ok()
        );
        assert!(
            validate_event_registration(
                &contracts,
                21,
                &cordis::plugin::types::EventListenerKind::Mapper,
            )
            .is_ok()
        );
        assert_eq!(
            validate_event_registration(
                &contracts,
                999,
                &cordis::plugin::types::EventListenerKind::Responder,
            )
            .unwrap_err(),
            "unknown event contract 999"
        );
        assert_eq!(
            validate_event_registration(
                &contracts,
                21,
                &cordis::plugin::types::EventListenerKind::Responder,
            )
            .unwrap_err(),
            "event contract 21 names cordis.wasm.flow, expected cordis.wasm.query"
        );
        assert!(validate_event_dispatch(&contracts, 20).is_ok());
        assert!(validate_event_dispatch(&contracts, 21).is_ok());
        assert_eq!(
            validate_event_dispatch(&contracts, 0).unwrap_err(),
            "unknown event contract 0"
        );
    }

    #[test]
    fn capability_errors_preserve_core_semantic_identity_at_wit() {
        use cordis::plugin::portable_capability::Error;

        assert!(matches!(
            capability_error(PortableCapabilityError::Provider(PortableServiceFailure {
                code: "fixture/refused".into(),
                message: "fixture refusal".into(),
                receipt: None,
                status: None,
            })),
            Error::ProviderFailure(cordis::plugin::portable_capability::ProviderFailure {
                code,
                message,
            }) if code == "fixture/refused" && message == "fixture refusal"
        ));
        assert!(matches!(
            capability_error(PortableCapabilityError::ProviderPanicked {
                diagnostic: "fixture panic".into(),
            }),
            Error::ProviderPanicked(diagnostic) if diagnostic == "fixture panic"
        ));
        assert!(matches!(
            capability_error(PortableCapabilityError::StreamClosed),
            Error::StreamClosed(_)
        ));
        assert!(matches!(
            capability_error(PortableCapabilityError::CreditOverflow),
            Error::CreditOverflow(_)
        ));
        assert!(matches!(
            capability_error(PortableCapabilityError::ForeignRuntime),
            Error::ForeignRuntime(_)
        ));
    }

    #[tokio::test]
    async fn imported_event_dispatch_uses_the_authoritative_core_event_store() {
        let root = Context::new();
        let query_answer = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text("query-answer".into())],
            resources: Vec::new(),
        };
        let flow_answer = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text("flow-answer".into())],
            resources: Vec::new(),
        };
        let _query = root
            .on::<WasmQueryEvent, _>(responder(move |_, _| {
                let answer = query_answer.clone();
                async move { Ok::<_, Infallible>(Some(answer)) }
            }))
            .unwrap();
        let _flow = root
            .on::<WasmFlowEvent, _>(mapper(move |_, _| {
                let answer = flow_answer.clone();
                async move { Ok::<_, Infallible>(answer) }
            }))
            .unwrap();
        let (fiber, foreign) = captured_context(&root).await;
        let observer = WasmObserver::default();
        let generation = u64::from(u32::MAX) + 1;
        let mut state = test_host_state(foreign, observer);
        state.generation = generation;
        state.generation_id = WasmGenerationId(generation);
        state.event_contracts = BTreeMap::from([
            (20, WasmQueryEvent::NAME.to_owned()),
            (21, WasmFlowEvent::NAME.to_owned()),
        ]);
        let query = cordis::plugin::event::Host::dispatch(
            &mut state,
            Resource::new_borrow(CONTEXT_RESOURCE_REP),
            20,
            unit_packet(),
        )
        .await
        .unwrap()
        .unwrap();
        let flow = cordis::plugin::event::Host::dispatch(
            &mut state,
            Resource::new_borrow(CONTEXT_RESOURCE_REP),
            21,
            unit_packet(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(query.root, 0);
        assert!(matches!(
            query.nodes.as_slice(),
            [ValueNode::Text(value)] if value == "query-answer"
        ));
        assert_eq!(flow.root, 0);
        assert!(matches!(
            flow.nodes.as_slice(),
            [ValueNode::Text(value)] if value == "flow-answer"
        ));
        fiber.dispose().await.unwrap();
    }

    #[test]
    fn fold_teardown_errors_preserves_primary_kind_and_appends_secondary_diagnostics() {
        assert!(WasmError::fold_teardown_errors(Vec::<WasmError>::new()).is_none());

        let single = WasmError::fold_teardown_errors([WasmError::new(
            FailureKind::Guest,
            "disposer: failed",
        )])
        .expect("single error preserved");
        assert_eq!(single.kind, FailureKind::Guest);
        assert_eq!(single.message, "disposer: failed");

        let folded = WasmError::fold_teardown_errors([
            WasmError::new(FailureKind::Guest, "disposer-7: boom"),
            WasmError::new(FailureKind::Host, "portable owner teardown failed: stale"),
            WasmError::new(FailureKind::Trap, "unreachable"),
        ])
        .expect("multi-error fold");
        assert_eq!(folded.kind, FailureKind::Guest);
        assert_eq!(
            folded.message,
            "disposer-7: boom; Host: portable owner teardown failed: stale; Trap: unreachable"
        );
    }

    #[test]
    fn next_generation_cas_fails_closed_at_u64_max() {
        let engine = WasmEngine::new().expect("create engine");
        assert_eq!(engine.next_generation().unwrap(), 1);
        engine
            .inner
            .generation
            .store(u64::MAX - 1, Ordering::SeqCst);
        assert_eq!(engine.next_generation().unwrap(), u64::MAX);
        let err = engine
            .next_generation()
            .expect_err("overflow must fail closed");
        assert_eq!(err.kind, FailureKind::Host);
        assert_eq!(engine.inner.generation.load(Ordering::SeqCst), u64::MAX);
    }

    #[cfg(not(miri))]
    crate::test_harness::cordis_test! {
        async fn multi_generation_invocation_receipts_and_empty_waterfall_guard_hold() {
            use crate::test_harness as harness;
            let _ = std::any::type_name::<harness::FdLeakGuard>();
            let root = Context::new();
            let reg_a = root
                .on::<WasmQueryEvent, _>(responder(|_, packet| async move {
                    Ok::<_, Infallible>(Some(packet))
                }))
                .unwrap();
            let reg_b = root
                .on::<WasmFlowEvent, _>(mapper(|_, packet| async move {
                    Ok::<_, Infallible>(packet)
                }))
                .unwrap();
            let id_a = reg_a.correlation_id();
            let id_b = reg_b.correlation_id();

            let (fiber1, foreign1) = captured_context(&root).await;
            let (fiber2, foreign2) = captured_context(&root).await;
            let observer = WasmObserver::default();
            let mut state1 = test_host_state(foreign1, observer.clone());
            state1.generation = 10;
            state1.generation_id = WasmGenerationId(10);
            let mut state2 = test_host_state(foreign2, observer.clone());
            state2.generation = 20;
            state2.generation_id = WasmGenerationId(20);

            state1.invocation_receipts.insert(1, id_a.clone());
            state1.account_resource();
            state2.invocation_receipts.insert(1, id_b.clone());
            state2.account_resource();

            assert_eq!(state1.take_invocation_receipt(Resource::new_own(1)), 1);
            assert_eq!(state2.take_invocation_receipt(Resource::new_own(1)), 1);

            assert_eq!(
                observer.invocation_receipt_for_generation(10, 1),
                Some(id_a.clone())
            );
            assert_eq!(
                observer.invocation_receipt_for_generation(20, 1),
                Some(id_b.clone())
            );
            assert_eq!(observer.invocation_receipt_for_generation(99, 1), None);
            assert_eq!(observer.invocation_receipts(), vec![id_a, id_b.clone()]);

            // Previously completed waterfall counter with empty live table must NOT pollute waterfall_failure.
            state1.next_waterfall_suspension_rep = 3;
            settle_trapped_waterfalls(&mut state1, "unrelated-error").await;
            assert!(observer.waterfall_failure().is_none());

            // Exhausted registration handle counter fails closed without mutating handles.
            state1.next_registration.store(u32::MAX, Ordering::SeqCst);
            assert!(state1.ensure_registration_handle_capacity().is_err());
            assert!(state1.alloc_registration_handle().is_err());
            assert!(state1.handles.is_empty());

            drop(state1);
            assert_eq!(observer.invocation_receipt_for_generation(10, 1), None);
            assert_eq!(
                observer.invocation_receipt_for_generation(20, 1),
                Some(id_b)
            );
            drop(state2);
            assert!(observer.invocation_receipts().is_empty());
            assert_eq!(observer.resources(), WasmResourceSnapshot::default());

            reg_a.remove();
            reg_b.remove();
            fiber1.dispose().await.unwrap();
            fiber2.dispose().await.unwrap();
        }
    }
}
