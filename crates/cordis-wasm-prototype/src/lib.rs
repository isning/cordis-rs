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
    trace: Arc<Mutex<Vec<String>>>,
    resources: Arc<Mutex<WasmResourceSnapshot>>,
    stores_changed: Arc<tokio::sync::watch::Sender<StoreObservation>>,
    invocation_receipt: Arc<Mutex<Option<(u32, ListenerRegistrationId)>>>,
    operation_terminal_receipt: Arc<Mutex<Option<PortableTerminalReceipt>>>,
    #[cfg(feature = "test-support")]
    stream_send_probe: Arc<Mutex<Option<WasmStreamSendProbe>>>,
    event_registrations: Arc<Mutex<BTreeMap<WasmGenerationId, Vec<ListenerRegistrationId>>>>,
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
            trace: Arc::new(Mutex::new(Vec::new())),
            resources: Arc::new(Mutex::new(WasmResourceSnapshot::default())),
            stores_changed: Arc::new(stores_changed),
            invocation_receipt: Arc::new(Mutex::new(None)),
            operation_terminal_receipt: Arc::new(Mutex::new(None)),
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
        self.invocation_receipt
            .lock()
            .as_ref()
            .map(|(_, identity)| vec![identity.clone()])
            .unwrap_or_default()
    }
    pub fn invocation_receipt(&self, receipt: u32) -> Option<ListenerRegistrationId> {
        self.invocation_receipt
            .lock()
            .as_ref()
            .filter(|(candidate, _)| *candidate == receipt)
            .map(|(_, identity)| identity.clone())
    }
    pub fn operation_terminal_receipt_count(&self) -> usize {
        usize::from(self.operation_terminal_receipt.lock().is_some())
    }
    pub async fn wait_operation_terminal_receipt(
        &self,
        index: usize,
    ) -> Option<Result<(), PortableCapabilityError>> {
        if index != 0 {
            return None;
        }
        let receipt = self.operation_terminal_receipt.lock().clone()?;
        Some(receipt.wait().await)
    }
    pub fn event_registrations(&self) -> Vec<ListenerRegistrationId> {
        self.event_registrations
            .lock()
            .values()
            .flatten()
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

/// Caller-owned port that binds one exact live generation at a time.
#[derive(Clone, Default)]
pub struct WasmGenerationControlPort {
    current: Arc<Mutex<Option<WasmGenerationControl>>>,
    capability_terminal_receipts:
        Arc<Mutex<BTreeMap<(u32, u32), CapabilityTerminalReceiptHandoff>>>,
    actor_invocation_probes: Arc<Mutex<Vec<ActorInvocationProbe>>>,
}

struct ActorInvocationProbe {
    generation: Option<WasmGenerationId>,
    invocation: Option<u64>,
    sender: tokio::sync::watch::Sender<WasmActorInvocationObservation>,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasmActorInvocationObservation {
    Armed,
    Sending,
    Queued,
    Started,
}

struct CapabilityTerminalReceiptHandoff {
    generation: Option<WasmGenerationId>,
    sender: tokio::sync::oneshot::Sender<PortableTerminalReceipt>,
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
    owner: cordis_core::__internal::CoalescedCallerDrivenBool,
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
        let generation = self
            .current
            .lock()
            .as_ref()
            .map(|control| control.generation);
        let mut receipts = self.capability_terminal_receipts.lock();
        let key = (callback, issuance);
        if receipts.contains_key(&key) {
            return None;
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        receipts.insert(key, CapabilityTerminalReceiptHandoff { generation, sender });
        Some(receiver)
    }

    /// Arm one bounded observation for the next actor invocation.
    #[doc(hidden)]
    pub fn arm_actor_invocation_probe(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<WasmActorInvocationObservation>> {
        let generation = self
            .current
            .lock()
            .as_ref()
            .map(|control| control.generation);
        let mut probes = self.actor_invocation_probes.lock();
        if probes.len() >= 64 {
            return None;
        }
        let (sender, receiver) = tokio::sync::watch::channel(WasmActorInvocationObservation::Armed);
        probes.push(ActorInvocationProbe {
            generation,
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
        let Some(probe) = probes.iter_mut().find(|probe| {
            probe.generation == Some(generation)
                && match probe.invocation {
                    None => observation == WasmActorInvocationObservation::Sending,
                    Some(expected) => expected == invocation,
                }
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
        probe.sender.send_replace(observation);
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
        for receipt in self.capability_terminal_receipts.lock().values_mut() {
            if receipt.generation.is_none() {
                receipt.generation = Some(generation);
            }
        }
        for probe in self.actor_invocation_probes.lock().iter_mut() {
            if probe.generation.is_none() {
                probe.generation = Some(generation);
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
            .retain(|_, receipt| receipt.generation != Some(generation));
        self.actor_invocation_probes
            .lock()
            .retain(|probe| probe.generation != Some(generation));
    }

    fn take_capability_terminal_receipt(
        &self,
        generation: WasmGenerationId,
        callback: u32,
        issuance: u32,
    ) -> Option<tokio::sync::oneshot::Sender<PortableTerminalReceipt>> {
        let mut receipts = self.capability_terminal_receipts.lock();
        let key = (callback, issuance);
        if receipts
            .get(&key)
            .is_some_and(|receipt| receipt.generation == Some(generation))
        {
            return receipts.remove(&key).map(|receipt| receipt.sender);
        }
        None
    }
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
            .run_or_observe_foreign(
                &capability,
                "Wasm hard interrupt",
                format!("generation={:?}", self.generation),
                Some(async move {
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
                }),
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
        Ok(Self {
            inner: Arc::new(WasmEngineInner {
                engine,
                generation: AtomicU64::new(0),
                observer: WasmObserver::default(),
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

    fn next_generation(&self) -> u64 {
        self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1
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
        let mut linker = Linker::<HostState>::new(self.engine.raw());
        Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::engine)?;
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(WasmError::engine)?;
        let instance_pre = linker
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
            let generation = self.engine.next_generation();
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
                resources.stores += 1;
                observer.publish_live_stores(resources.stores);
            }
            let actor = Arc::new(GuestActor {
                sender: Mutex::new(None),
                terminated: AtomicBool::new(false),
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
                let _guest_call = GuestCallGuard::new(store.engine().clone(), &observer);
                definition
                    .pre
                    .instantiate_async(&mut store)
                    .await
                    .map_err(WasmError::engine)?
            };
            store.data_mut().instance_accounted = true;
            observer.resources.lock().instances += 1;
            let descriptor = {
                let _guest_call = GuestCallGuard::new(store.engine().clone(), &observer);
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

struct WasmListenerRegistrationRecord {
    control: Option<cordis_core::event::ListenerRegistration>,
    registration_id: ListenerRegistrationId,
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
        self.resources.lock().resources -= 1;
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
        state.pending += 1;
        Some(ActorDrainLease {
            drain: Some(self.clone()),
        })
    }

    fn finish(&self) {
        let mut state = self.state.lock();
        state.pending -= 1;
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
        observer.resources.lock().streams += 1;
        Self {
            resources: observer.resources.clone(),
        }
    }
}

impl Drop for ActorStreamLease {
    fn drop(&mut self) {
        self.resources.lock().streams -= 1;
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
        let mut first = None;
        for (_, task) in pending {
            if let Err(error) = task.await {
                first.get_or_insert_with(|| {
                    WasmError::new(
                        FailureKind::Host,
                        format!("portable terminal task failed: {error}"),
                    )
                });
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
            state.resources -= passive;
            state.observer.resources.lock().resources -= passive;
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
                first.get_or_insert_with(|| {
                    WasmError::new(
                        FailureKind::Host,
                        format!("portable operation teardown failed: {error}"),
                    )
                });
            }
        }
        for (_, receiver) in receivers {
            let result = receiver.close().await;
            let state = self.store.data_mut();
            state.retire_capability_resource();
            state
                .observer
                .trace
                .lock()
                .push(format!("capability-receiver-retire:g{}", state.generation));
            if let Err(error) = result {
                first.get_or_insert_with(|| {
                    WasmError::new(
                        FailureKind::Host,
                        format!("portable stream teardown failed: {error}"),
                    )
                });
            }
        }
        for (_, owner) in owners {
            let result = owner.release().await;
            let state = self.store.data_mut();
            state.retire_capability_resource();
            state
                .observer
                .trace
                .lock()
                .push(format!("capability-owner-retire:g{}", state.generation));
            if let Err(error) = result {
                first.get_or_insert_with(|| {
                    WasmError::new(
                        FailureKind::Host,
                        format!("portable owner teardown failed: {error}"),
                    )
                });
            }
        }
        first
    }
}

struct EpochProgress {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EpochProgress {
    fn start(engine: Engine) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let driver_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            while !driver_stop.load(Ordering::SeqCst) {
                std::thread::park_timeout(std::time::Duration::from_millis(10));
                if !driver_stop.load(Ordering::SeqCst) {
                    engine.increment_epoch();
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for EpochProgress {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

struct GuestFutureGuard {
    resources: Arc<Mutex<WasmResourceSnapshot>>,
}

struct GuestCallGuard {
    _epoch: EpochProgress,
    _future: GuestFutureGuard,
}

impl GuestCallGuard {
    fn new(engine: Engine, observer: &WasmObserver) -> Self {
        Self {
            _epoch: EpochProgress::start(engine),
            _future: GuestFutureGuard::new(observer),
        }
    }
}

impl GuestFutureGuard {
    fn new(observer: &WasmObserver) -> Self {
        observer.resources.lock().futures += 1;
        Self {
            resources: observer.resources.clone(),
        }
    }
}

impl Drop for GuestFutureGuard {
    fn drop(&mut self) {
        self.resources.lock().futures -= 1;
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
    let _guest_call = GuestCallGuard::new(
        runtime.store.engine().clone(),
        &runtime.store.data().observer,
    );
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
    if state.next_waterfall_suspension_rep != 0 {
        *state.observer.waterfall_failure.lock() = Some(WasmWaterfallFailureObservation {
            kind: InvocationFailureKind::Panic,
            diagnostic: diagnostic.to_owned(),
            registration_id: None,
            code: None,
            message: None,
        });
    }
    let tails = {
        let tails = std::mem::take(&mut state.waterfall_suspensions);
        let count = tails.len();
        state.observer.resources.lock().waterfall_suspensions = 0;
        state.resources = state.resources.saturating_sub(count);
        let mut resources = state.observer.resources.lock();
        resources.resources = resources.resources.saturating_sub(count);
        tails
    };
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
    let _guest_call = GuestCallGuard::new(
        runtime.store.engine().clone(),
        &runtime.store.data().observer,
    );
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
            })
        })?;
    portable_request(result).map_err(|error| {
        WasmPortableInvocationError::Provider(PortableServiceFailure {
            code: "portable/invalid-response".into(),
            message: format!("{error:?}"),
            receipt: None,
        })
    })
}

async fn invoke_portable_around_runtime(
    runtime: &mut GuestRuntime,
    callback: u32,
    packet: ValuePacket,
    representation: u32,
) -> Result<CoreValuePacket, WasmAroundInvocationError> {
    let _guest_call = GuestCallGuard::new(
        runtime.store.engine().clone(),
        &runtime.store.data().observer,
    );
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
    let (packet, owners, borrows, senders, receivers) = call.into_all_parts();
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
    let packet = portable_response(packet).map_err(|message| {
        WasmPortableInvocationError::Provider(PortableServiceFailure {
            code: "portable/request-adapter".into(),
            message,
            receipt: None,
        })
    })?;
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
    let _guest_call = GuestCallGuard::new(
        runtime.store.engine().clone(),
        &runtime.store.data().observer,
    );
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
            })
        })?;
    portable_request(result).map_err(|error| {
        WasmPortableInvocationError::Provider(PortableServiceFailure {
            code: "portable/invalid-response".into(),
            message: format!("{error:?}"),
            receipt: None,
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
                if let Err(error) = &result {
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
                if let Err(error) = &result {
                    settle_trapped_waterfalls(runtime.store.data_mut(), &format!("{error:?}"))
                        .await;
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
    let _ = runtime.drain_portable_capabilities().await;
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
        self.next_invocation
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| WasmError::new(FailureKind::Host, "actor invocation identity exhausted"))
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
        resources.stores -= 1;
        resources.instances -= usize::from(self.instance_accounted);
        resources.handles -= self.handles.len();
        resources.resources -= self.resources;
        self.observer.publish_live_stores(resources.stores);
        drop(resources);
    }
}

impl cordis::plugin::types::Host for HostState {}
impl cordis::plugin::context::Host for HostState {}
impl cordis::plugin::portable_capability::Host for HostState {
    async fn issue(
        &mut self,
        ctx: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_capability::Contract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_capability::CapabilityOwner>,
            cordis::plugin::portable_capability::Error,
        >,
    > {
        self.verify_context(&ctx)?;
        let contract = match capability_contract(contract) {
            Ok(value) => value,
            Err(error) => return Ok(Err(error)),
        };
        let Some(foreign) = self.foreign.as_ref() else {
            return Err(host_error("host context unavailable"));
        };
        let endpoint_actor = self.actor.clone();
        let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
            Arc::new(move |request: CoreValuePacket| {
                let actor = endpoint_actor.clone();
                async move {
                    let actor = actor.upgrade().ok_or_else(|| PortableServiceFailure {
                        code: "portable/wasm-generation-stale".into(),
                        message: "Wasm provider generation is no longer active".into(),
                        receipt: None,
                    })?;
                    let request =
                        portable_response(request).map_err(|message| PortableServiceFailure {
                            code: "portable/request-adapter".into(),
                            message,
                            receipt: None,
                        })?;
                    match actor.invoke_portable(callback, request).await {
                        Ok(response) => Ok(response),
                        Err(WasmPortableInvocationError::Provider(error)) => Err(error),
                        Err(WasmPortableInvocationError::Runtime(error)) => {
                            panic!("Wasm portable provider failed: {error}")
                        }
                    }
                }
            });
        let cleanup_actor = self.actor.clone();
        let cleanup_lifecycle = foreign.clone();
        let cleanup = PortableCapabilityCleanup::new(move || async move {
            let actor = cleanup_actor
                .upgrade()
                .ok_or_else(|| std::io::Error::other("Wasm capability cleanup actor is stale"))?;
            let outcome = actor
                .invoke_portable(
                    callback,
                    ValuePacket {
                        root: 0,
                        nodes: vec![ValueNode::Unit],
                        resources: vec![],
                    },
                )
                .await;
            match outcome {
                Ok(_) => {}
                Err(WasmPortableInvocationError::Provider(error)) => {
                    return Err(std::io::Error::other(format!(
                        "{}: {}",
                        error.code, error.message
                    )));
                }
                Err(WasmPortableInvocationError::Runtime(error)) => {
                    cleanup_lifecycle.request_dispose();
                    panic!("Wasm portable capability cleanup trapped: {error}");
                }
            }
            Ok::<(), std::io::Error>(())
        });
        let owner =
            match foreign.issue_portable_capability_with_cleanup(contract, endpoint, cleanup) {
                Ok(value) => value,
                Err(error) => return Ok(Err(capability_error(error))),
            };
        let issuance = self.capability_issuances.entry(callback).or_default();
        let current_issuance = *issuance;
        *issuance = issuance
            .checked_add(1)
            .ok_or_else(|| host_error("capability issuance identity exhausted"))?;
        if let Some(sender) = self.control.as_ref().and_then(|control| {
            control.take_capability_terminal_receipt(self.generation_id, callback, current_issuance)
        }) {
            let _ = sender.send(owner.completion_receipt());
        }
        let rep = self.allocate_capability_rep()?;
        self.capability_owners.insert(rep, owner);
        self.account_capability_resource();
        Ok(Ok(Resource::new_own(rep)))
    }
}
impl cordis::plugin::portable_capability::HostCapabilityOwner for HostState {
    async fn borrow_reference(
        &mut self,
        owner: Resource<cordis::plugin::portable_capability::CapabilityOwner>,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_capability::CapabilityReference>,
            cordis::plugin::portable_capability::Error,
        >,
    > {
        let Some(owner) = self.capability_owners.get(&owner.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale owner representation".into(),
                ),
            ));
        };
        let Some(foreign) = self.foreign.as_ref() else {
            return Err(host_error("host context unavailable"));
        };
        let reference = match foreign.borrow_portable_capability(owner) {
            Ok(value) => value,
            Err(error) => return Ok(Err(capability_error(error))),
        };
        let rep = self.allocate_capability_rep()?;
        self.capability_references.insert(rep, reference);
        self.account_capability_resource();
        Ok(Ok(Resource::new_own(rep)))
    }
    async fn release(
        &mut self,
        owner: Resource<cordis::plugin::portable_capability::CapabilityOwner>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        if !self.capability_owners.contains_key(&owner.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale owner representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let owner = self.capability_owners.remove(&owner.rep()).unwrap();
        let result = self.begin_capability_terminal(terminal, "owner", owner.release());
        let result = self
            .finish_capability_terminal(result)
            .await?
            .map_err(capability_error);
        Ok(result)
    }
    async fn drop(
        &mut self,
        owner: Resource<cordis::plugin::portable_capability::CapabilityOwner>,
    ) -> wasmtime::Result<()> {
        if self.capability_owners.contains_key(&owner.rep()) {
            let terminal = self.reserve_capability_terminal()?;
            let owner = self.capability_owners.remove(&owner.rep()).unwrap();
            let result = self.begin_capability_terminal(terminal, "owner", owner.release());
            let _ = self.finish_capability_terminal(result).await?;
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityReference for HostState {
    async fn start(
        &mut self,
        reference: Resource<cordis::plugin::portable_capability::CapabilityReference>,
        request: ValuePacket,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_capability::CapabilityOperation>,
            cordis::plugin::portable_capability::Error,
        >,
    > {
        let request = match portable_packet_request(request) {
            Ok(value) => value,
            Err(error) => {
                return Ok(Err(
                    cordis::plugin::portable_capability::Error::MalformedPacket(error),
                ));
            }
        };
        let Some(reference) = self.capability_references.get(&reference.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale reference representation".into(),
                ),
            ));
        };
        let operation = match reference.start(request).await {
            Ok(value) => value,
            Err(error) => return Ok(Err(capability_error(error))),
        };
        let rep = self.allocate_capability_rep()?;
        *self.observer.operation_terminal_receipt.lock() = Some(operation.completion_receipt());
        self.capability_operations.insert(rep, operation);
        self.account_capability_resource();
        Ok(Ok(Resource::new_own(rep)))
    }
    async fn open_stream(
        &mut self,
        reference: Resource<cordis::plugin::portable_capability::CapabilityReference>,
        initial_credit: u32,
    ) -> wasmtime::Result<
        Result<
            (
                Resource<cordis::plugin::portable_capability::CapabilityStreamSender>,
                Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
            ),
            cordis::plugin::portable_capability::Error,
        >,
    > {
        let Some(reference) = self.capability_references.get(&reference.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale reference representation".into(),
                ),
            ));
        };
        let (sender, receiver) = match reference.open_stream(initial_credit as usize) {
            Ok(value) => value,
            Err(error) => return Ok(Err(capability_error(error))),
        };
        let sender_rep = self.allocate_capability_rep()?;
        let receiver_rep = self.allocate_capability_rep()?;
        self.capability_senders.insert(sender_rep, sender);
        self.capability_receivers.insert(receiver_rep, receiver);
        self.account_capability_resource();
        self.account_capability_resource();
        Ok(Ok((
            Resource::new_own(sender_rep),
            Resource::new_own(receiver_rep),
        )))
    }
    async fn drop(
        &mut self,
        reference: Resource<cordis::plugin::portable_capability::CapabilityReference>,
    ) -> wasmtime::Result<()> {
        if self
            .capability_references
            .remove(&reference.rep())
            .is_some()
        {
            self.retire_capability_resource();
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityOperation for HostState {
    async fn await_result(
        &mut self,
        operation: Resource<cordis::plugin::portable_capability::CapabilityOperation>,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_capability::Error>> {
        if !self.capability_operations.contains_key(&operation.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale operation representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let operation = self.capability_operations.remove(&operation.rep()).unwrap();
        let result =
            self.begin_capability_terminal(terminal, "operation", operation.await_result());
        let result = match self.finish_capability_terminal(result).await? {
            Ok(value) => portable_response(value)
                .map_err(cordis::plugin::portable_capability::Error::AdapterError),
            Err(error) => Err(capability_error(error)),
        };
        Ok(result)
    }
    async fn cancel(
        &mut self,
        operation: Resource<cordis::plugin::portable_capability::CapabilityOperation>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        if !self.capability_operations.contains_key(&operation.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale operation representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let operation = self.capability_operations.remove(&operation.rep()).unwrap();
        let result = self.begin_capability_terminal(terminal, "operation", operation.cancel());
        let result = self
            .finish_capability_terminal(result)
            .await?
            .map_err(capability_error);
        Ok(result)
    }
    async fn drop(
        &mut self,
        operation: Resource<cordis::plugin::portable_capability::CapabilityOperation>,
    ) -> wasmtime::Result<()> {
        if self.capability_operations.contains_key(&operation.rep()) {
            let terminal = self.reserve_capability_terminal()?;
            let operation = self.capability_operations.remove(&operation.rep()).unwrap();
            let result = self.begin_capability_terminal(terminal, "operation", operation.cancel());
            let _ = self.finish_capability_terminal(result).await?;
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityStreamSender for HostState {
    async fn send(
        &mut self,
        sender: Resource<cordis::plugin::portable_capability::CapabilityStreamSender>,
        item: ValuePacket,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        let item = match portable_packet_request(item) {
            Ok(value) => value,
            Err(error) => {
                return Ok(Err(
                    cordis::plugin::portable_capability::Error::MalformedPacket(error),
                ));
            }
        };
        let Some(sender) = self.capability_senders.get(&sender.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale sender representation".into(),
                ),
            ));
        };
        #[cfg(feature = "test-support")]
        let stale_generation = {
            let stale_generation = Arc::new(AtomicBool::new(false));
            if let Some(core_generation) = self
                .foreign
                .as_ref()
                .and_then(|foreign| foreign.capability().harness_generation().ok())
            {
                self.observer
                    .stream_send_probe
                    .lock()
                    .replace(WasmStreamSendProbe {
                        generation: self.generation,
                        core_generation,
                        terminal: sender.completion_receipt(),
                        stale_generation: stale_generation.clone(),
                    });
            }
            stale_generation
        };
        let result = sender.send(item).await;
        #[cfg(feature = "test-support")]
        stale_generation.store(
            matches!(&result, Err(PortableCapabilityError::StaleGeneration)),
            Ordering::Release,
        );
        Ok(result.map_err(capability_error))
    }
    async fn drop(
        &mut self,
        sender: Resource<cordis::plugin::portable_capability::CapabilityStreamSender>,
    ) -> wasmtime::Result<()> {
        if self.capability_senders.remove(&sender.rep()).is_some() {
            self.retire_capability_resource();
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityStreamReceiver for HostState {
    async fn receive(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> wasmtime::Result<Result<Option<ValuePacket>, cordis::plugin::portable_capability::Error>>
    {
        let Some(receiver) = self.capability_receivers.get_mut(&receiver.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale receiver representation".into(),
                ),
            ));
        };
        Ok(match receiver.recv().await {
            Ok(value) => value
                .map(portable_response)
                .transpose()
                .map_err(cordis::plugin::portable_capability::Error::AdapterError),
            Err(error) => Err(capability_error(error)),
        })
    }
    async fn grant(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
        credit: u32,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        let Some(receiver) = self.capability_receivers.get(&receiver.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale receiver representation".into(),
                ),
            ));
        };
        Ok(receiver.grant(credit as usize).map_err(capability_error))
    }
    async fn close(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        if !self.capability_receivers.contains_key(&receiver.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale receiver representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let receiver = self.capability_receivers.remove(&receiver.rep()).unwrap();
        let result = self
            .begin_capability_terminal(terminal, "receiver", async move { receiver.close().await });
        let result = self
            .finish_capability_terminal(result)
            .await?
            .map_err(capability_error);
        Ok(result)
    }
    async fn drop(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> wasmtime::Result<()> {
        if self.capability_receivers.contains_key(&receiver.rep()) {
            let terminal = self.reserve_capability_terminal()?;
            let receiver = self.capability_receivers.remove(&receiver.rep()).unwrap();
            let result = self.begin_capability_terminal(terminal, "receiver", async move {
                receiver.close().await
            });
            let _ = self.finish_capability_terminal(result).await?;
        }
        Ok(())
    }
}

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
        let generation = self.generation;
        let pending = self.pending_disposers.clone();
        foreign
            .effect_sync(move || {
                pending.lock().push((generation, contract, callback));
            })
            .map_err(|error| host_error(error.to_string()))?;
        let id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
        self.handles.push(id);
        self.observer.resources.lock().handles += 1;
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

fn portable_error(error: PortableServiceError) -> cordis::plugin::portable_service::Error {
    use cordis::plugin::portable_service::{Error, ProviderFailure};
    match error {
        PortableServiceError::ExecutionDomainUnbound => {
            Error::ExecutionDomainUnbound("portable execution domain is not bound".into())
        }
        PortableServiceError::Unavailable { service } => Error::Unavailable(service.to_string()),
        PortableServiceError::ContractMismatch { service } => {
            Error::ContractMismatch(service.to_string())
        }
        PortableServiceError::StaleGeneration => {
            Error::StaleGeneration("portable Service consumer generation is stale".into())
        }
        PortableServiceError::StaleOccurrence { service } => {
            Error::StaleOccurrence(service.to_string())
        }
        PortableServiceError::InvalidPacket(error) => Error::MalformedPacket(error.to_string()),
        PortableServiceError::Provider(error) => Error::ProviderFailure(ProviderFailure {
            code: error.code,
            message: error.message,
        }),
        PortableServiceError::ProviderPanicked { diagnostic } => {
            Error::ProviderPanicked(diagnostic)
        }
        PortableServiceError::DuplicatePublication { service } => {
            Error::DuplicatePublication(service.to_string())
        }
        PortableServiceError::ExecutionDomainReentryUnsupported { service } => {
            Error::ExecutionDomainReentryUnsupported(service.to_string())
        }
        error => Error::AdapterError(error.to_string()),
    }
}

fn capability_error(error: PortableCapabilityError) -> cordis::plugin::portable_capability::Error {
    use cordis::plugin::portable_capability::Error;
    match error {
        PortableCapabilityError::ExecutionDomainUnbound => {
            Error::ExecutionDomainUnbound(error.to_string())
        }
        PortableCapabilityError::ExecutionDomainReentryUnsupported => {
            Error::ExecutionDomainReentryUnsupported(error.to_string())
        }
        PortableCapabilityError::StaleGeneration => Error::StaleGeneration(error.to_string()),
        PortableCapabilityError::StaleOwnerGeneration => {
            Error::StaleOwnerGeneration(error.to_string())
        }
        PortableCapabilityError::StaleDestinationGeneration => {
            Error::StaleDestinationGeneration(error.to_string())
        }
        PortableCapabilityError::StaleOccurrence => Error::StaleOccurrence(error.to_string()),
        PortableCapabilityError::ContractMismatch => Error::ContractMismatch(error.to_string()),
        PortableCapabilityError::DuplicateOwnedClaim => {
            Error::DuplicateOwnedClaim(error.to_string())
        }
        PortableCapabilityError::MissingOwnedClaim => Error::MissingOwnedClaim(error.to_string()),
        PortableCapabilityError::ForeignRuntime => Error::ForeignRuntime(error.to_string()),
        PortableCapabilityError::InvalidPacket(_) => Error::MalformedPacket(error.to_string()),
        PortableCapabilityError::Provider(failure) => {
            Error::ProviderFailure(cordis::plugin::portable_capability::ProviderFailure {
                code: failure.code,
                message: failure.message,
            })
        }
        PortableCapabilityError::ProviderPanicked { diagnostic } => {
            Error::ProviderPanicked(diagnostic)
        }
        PortableCapabilityError::StreamClosed => Error::StreamClosed(error.to_string()),
        PortableCapabilityError::CreditOverflow => Error::CreditOverflow(error.to_string()),
        PortableCapabilityError::IdentityExhausted => Error::IdentityExhausted(error.to_string()),
        PortableCapabilityError::TransferExhausted => Error::TransferExhausted(error.to_string()),
        PortableCapabilityError::Cleanup { .. } => Error::Cleanup(error.to_string()),
        _ => Error::AdapterError(error.to_string()),
    }
}

fn capability_contract(
    contract: cordis::plugin::portable_capability::Contract,
) -> Result<CorePortableContract, cordis::plugin::portable_capability::Error> {
    CorePortableContract::new(
        contract.namespace,
        contract.package_name,
        contract.interface_name,
        contract.exact_version,
        contract.schema_sha256.try_into().map_err(|_| {
            cordis::plugin::portable_capability::Error::ContractMismatch(
                "schema SHA-256 must contain exactly 32 bytes".into(),
            )
        })?,
    )
    .map_err(|error| {
        cordis::plugin::portable_capability::Error::ContractMismatch(error.to_string())
    })
}

impl HostState {
    async fn register_portable_plain(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
        register: impl FnOnce(
            cordis_executor::ForeignPortableEventRegistrationAttempt,
            cordis_core::event::PortableEventContract,
            Arc<dyn cordis_core::event::PortableQueryEndpoint>,
            ListenerOptions,
        ) -> Result<
            cordis_core::event::ListenerRegistration,
            cordis_executor::ForeignEventRegistrationError,
        > + Send,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let attempt = match foreign.portable_event_registration_attempt() {
            Ok(attempt) => attempt,
            Err(error) => return Ok(Err(portable_event_registration_error(error))),
        };
        #[cfg(test)]
        if let Some(hook) = &self.portable_event_registration_hook {
            hook.snapshot_captured.wait().await;
            hook.resume_commit.wait().await;
        }
        let actor = self.actor.clone();
        #[cfg(feature = "test-support")]
        let callbacks = self.observer.successful_plain_event_callbacks.clone();
        let endpoint = Arc::new(move |args: CoreValuePacket| {
            let actor = actor.clone();
            #[cfg(feature = "test-support")]
            let callbacks = callbacks.clone();
            async move {
                let packet = portable_response(args).map_err(|message| PortableEventFailure {
                    code: "portable/wasm-event-arguments".into(),
                    message,
                })?;
                let actor = actor.upgrade().unwrap_or_else(|| {
                    panic!("Wasm Event listener generation is no longer callable")
                });
                match actor.invoke_portable(callback, packet).await {
                    Ok(output) => {
                        #[cfg(feature = "test-support")]
                        callbacks.fetch_add(1, Ordering::Relaxed);
                        Ok(Some(output))
                    }
                    Err(WasmPortableInvocationError::Provider(error)) => {
                        Err(PortableEventFailure {
                            code: error.code,
                            message: error.message,
                        })
                    }
                    Err(WasmPortableInvocationError::Runtime(error)) => {
                        panic!("Wasm Event callback failed: {error}")
                    }
                }
            }
        });
        match register(attempt, contract, endpoint, ListenerOptions::default()) {
            Ok(registration) => Ok(Ok(self.install_listener_registration(registration)?)),
            Err(error) => Ok(Err(portable_event_registration_error(error))),
        }
    }

    fn install_listener_registration(
        &mut self,
        registration: ListenerRegistration,
    ) -> wasmtime::Result<Resource<cordis::plugin::portable_event::ListenerRegistration>> {
        let Some(representation) = self.next_listener_registration_rep.checked_add(1) else {
            registration.remove();
            return Err(host_error(
                "portable listener registration identity overflow",
            ));
        };
        self.next_listener_registration_rep = representation;
        let registration_id = registration.correlation_id();
        self.observer
            .event_registrations
            .lock()
            .entry(self.generation_id)
            .or_default()
            .push(registration_id.clone());
        let accounting_id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
        self.handles.push(accounting_id);
        self.observer.resources.lock().handles += 1;
        #[cfg(feature = "test-support")]
        self.observer
            .event_registration_representations
            .lock()
            .entry(self.generation_id)
            .or_default()
            .push(representation);
        assert!(
            self.listener_registrations
                .insert(
                    representation,
                    WasmListenerRegistrationRecord {
                        control: Some(registration),
                        registration_id,
                        accounting_id,
                    },
                )
                .is_none()
        );
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
        Ok(Resource::new_own(representation))
    }

    fn reserve_capability_terminal(&self) -> wasmtime::Result<u32> {
        let mut pending = self.pending_capability_terminals.lock();
        pending.retain(|_, task| !task.is_finished());
        #[cfg(test)]
        let limit = self.capability_terminal_identity_limit;
        #[cfg(not(test))]
        let limit = u32::MAX;
        (1..=limit)
            .find(|identity| !pending.contains_key(identity))
            .ok_or_else(|| host_error("Wasm capability terminal identity space exhausted"))
    }

    fn begin_capability_terminal<T, F>(
        &mut self,
        identity: u32,
        kind: &'static str,
        future: F,
    ) -> tokio::sync::oneshot::Receiver<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        self.resources -= 1;
        let lease = PendingCapabilityResource {
            resources: self.observer.resources.clone(),
        };
        let trace = self.observer.trace.clone();
        let generation = self.generation;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let (start, started) = tokio::sync::oneshot::channel();
        let pending = self.pending_capability_terminals.clone();
        let task = tokio::spawn(async move {
            let _ = started.await;
            let result = future.await;
            drop(lease);
            trace
                .lock()
                .push(format!("capability-{kind}-terminal-retire:g{generation}"));
            let _ = sender.send(result);
            pending.lock().remove(&identity);
        });
        self.pending_capability_terminals
            .lock()
            .insert(identity, task);
        let _ = start.send(());
        receiver
    }

    async fn finish_capability_terminal<T>(
        &mut self,
        receiver: tokio::sync::oneshot::Receiver<T>,
    ) -> wasmtime::Result<T> {
        receiver
            .await
            .map_err(|_| host_error("Wasm capability terminal task ended without a result"))
    }

    fn allocate_capability_rep(&mut self) -> wasmtime::Result<u32> {
        self.next_capability_rep
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| host_error("Wasm capability representation space exhausted"))
    }

    fn account_capability_resource(&mut self) {
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
    }

    fn retire_capability_resource(&mut self) {
        self.resources -= 1;
        self.observer.resources.lock().resources -= 1;
    }
}

struct WasmPortableEndpoint {
    actor: Weak<GuestActor>,
    callback: u32,
    next_capability_rep: Arc<AtomicU32>,
}

impl PortableServiceEndpoint for WasmPortableEndpoint {
    fn invoke(&self, request: CoreValuePacket) -> PortableServiceFuture {
        let actor = self.actor.clone();
        let callback = self.callback;
        Box::pin(async move {
            let actor = actor.upgrade().ok_or_else(|| PortableServiceFailure {
                code: "portable/wasm-generation-stale".into(),
                message: "Wasm provider generation is no longer active".into(),
                receipt: None,
            })?;
            let request = portable_response(request).map_err(|message| PortableServiceFailure {
                code: "portable/request-adapter".into(),
                message,
                receipt: None,
            })?;
            match actor.invoke_portable(callback, request).await {
                Ok(response) => Ok(response),
                Err(WasmPortableInvocationError::Provider(error)) => Err(error),
                Err(WasmPortableInvocationError::Runtime(error)) => {
                    panic!("Wasm portable provider failed: {error}")
                }
            }
        })
    }

    fn reserve_call(
        &self,
        envelope: &PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        let allocate = |count: usize| -> Result<Vec<u32>, PortableServiceFailure> {
            (0..count)
                .map(|_| {
                    self.next_capability_rep
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                            value.checked_add(1)
                        })
                        .map(|previous| previous + 1)
                        .map_err(|_| PortableServiceFailure {
                            code: "portable/representation-exhausted".into(),
                            message: "Wasm capability representation space exhausted".into(),
                            receipt: None,
                        })
                })
                .collect()
        };
        let owner_reps = allocate(envelope.transfer_count())?;
        let borrow_reps = allocate(envelope.borrow_count())?;
        let sender_reps = allocate(envelope.stream_sender_count())?;
        let receiver_reps = allocate(envelope.stream_receiver_count())?;
        let actor = self.actor.clone();
        let callback = self.callback;
        Ok(PortableCallReservation::new(move |call| {
            Box::pin(async move {
                let actor = actor.upgrade().ok_or_else(|| PortableServiceFailure {
                    code: "portable/wasm-generation-stale".into(),
                    message: "Wasm provider generation is no longer active".into(),
                    receipt: None,
                })?;
                let invocation_id =
                    actor
                        .next_invocation()
                        .map_err(|error| PortableServiceFailure {
                            code: "portable/invocation-exhausted".into(),
                            message: error.to_string(),
                            receipt: None,
                        })?;
                let sender = actor
                    .sender
                    .lock()
                    .clone()
                    .ok_or_else(|| PortableServiceFailure {
                        code: "portable/wasm-generation-stale".into(),
                        message: "Wasm provider generation is no longer callable".into(),
                        receipt: None,
                    })?;
                let (reply, receive) = tokio::sync::oneshot::channel();
                let Some(lease) = actor.drain.begin() else {
                    return Err(PortableServiceFailure {
                        code: "portable/wasm-interrupted".into(),
                        message: hard_interrupt_error().to_string(),
                        receipt: None,
                    });
                };
                actor.observe_invocation(invocation_id, WasmActorInvocationObservation::Sending);
                let command = ActorCommand::InvokePortableCapabilities {
                    lease,
                    invocation_id,
                    callback,
                    call,
                    owner_reps,
                    borrow_reps,
                    sender_reps,
                    receiver_reps,
                    reply,
                };
                tokio::select! {
                    biased;
                    _ = wait_for_interrupt(&actor.interrupted, &actor.interrupt_signal) => {
                        return Err(PortableServiceFailure {
                            code: "portable/wasm-interrupted".into(),
                            message: hard_interrupt_error().to_string(),
                            receipt: None,
                        });
                    }
                    result = sender.send(command) => {
                        if result.is_err() {
                            return Err(PortableServiceFailure {
                                code: "portable/wasm-generation-stale".into(),
                                message: "Wasm provider actor closed before capability commit".into(),
                                receipt: None,
                            });
                        }
                    }
                }
                actor.observe_invocation(invocation_id, WasmActorInvocationObservation::Queued);
                match receive.await.map_err(|_| PortableServiceFailure {
                    code: "portable/wasm-generation-stale".into(),
                    message: "Wasm provider actor dropped capability reply".into(),
                    receipt: None,
                })? {
                    Ok(value) => Ok(value),
                    Err(WasmPortableInvocationError::Provider(error)) => Err(error),
                    Err(WasmPortableInvocationError::Runtime(error)) => {
                        panic!("Wasm portable provider failed: {error}")
                    }
                }
            })
        }))
    }
}

fn portable_request(
    packet: ValuePacket,
) -> Result<CoreValuePacket, cordis::plugin::portable_service::Error> {
    portable_packet_request(packet)
        .map_err(cordis::plugin::portable_service::Error::MalformedPacket)
}

fn portable_packet_request(packet: ValuePacket) -> Result<CoreValuePacket, String> {
    if !packet.resources.is_empty() {
        return Err("portable packets cannot carry executor-local attachments".into());
    }
    let nodes = packet
        .nodes
        .into_iter()
        .map(|node| -> Result<CorePortableValueNode, String> {
            match node {
                ValueNode::Unit => Ok(CorePortableValueNode::Unit),
                ValueNode::Boolean(value) => Ok(CorePortableValueNode::Boolean(value)),
                ValueNode::Signed(value) => Ok(CorePortableValueNode::Signed(value)),
                ValueNode::Unsigned(value) => Ok(CorePortableValueNode::Unsigned(value)),
                ValueNode::Float64(value) => Ok(CorePortableValueNode::Float64(value)),
                ValueNode::Text(value) => Ok(CorePortableValueNode::Text(value)),
                ValueNode::Bytes(value) => Ok(CorePortableValueNode::Bytes(value)),
                ValueNode::Sequence(value) => Ok(CorePortableValueNode::Sequence(value)),
                ValueNode::Fields(value) => Ok(CorePortableValueNode::Fields(value)),
                ValueNode::CaseValue((name, child)) => {
                    Ok(CorePortableValueNode::Variant(name, child))
                }
                ValueNode::Attachment(_) => Err(String::from(
                    "portable packets cannot reference executor-local attachments",
                )),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let packet = CoreValuePacket {
        root: packet.root,
        nodes,
    };
    packet.validate().map_err(|error| error.to_string())?;
    Ok(packet)
}

fn portable_response(packet: CoreValuePacket) -> Result<ValuePacket, String> {
    let nodes = packet
        .nodes
        .into_iter()
        .map(|node| match node {
            CorePortableValueNode::Unit => Ok(ValueNode::Unit),
            CorePortableValueNode::Boolean(value) => Ok(ValueNode::Boolean(value)),
            CorePortableValueNode::Signed(value) => Ok(ValueNode::Signed(value)),
            CorePortableValueNode::Unsigned(value) => Ok(ValueNode::Unsigned(value)),
            CorePortableValueNode::Float64(value) => Ok(ValueNode::Float64(value)),
            CorePortableValueNode::Text(value) => Ok(ValueNode::Text(value)),
            CorePortableValueNode::Bytes(value) => Ok(ValueNode::Bytes(value)),
            CorePortableValueNode::Sequence(value) => Ok(ValueNode::Sequence(value)),
            CorePortableValueNode::Fields(value) => Ok(ValueNode::Fields(value)),
            CorePortableValueNode::Variant(name, child) => Ok(ValueNode::CaseValue((name, child))),
            _ => Err(String::from(
                "portable Service response uses an unsupported value node",
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ValuePacket {
        root: packet.root,
        nodes,
        resources: Vec::new(),
    })
}

impl cordis::plugin::portable_service::HostServiceReference for HostState {
    async fn invoke(
        &mut self,
        reference: Resource<cordis::plugin::portable_service::ServiceReference>,
        request: ValuePacket,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_service::Error>> {
        let request = match portable_request(request) {
            Ok(request) => request,
            Err(error) => return Ok(Err(error)),
        };
        let reference = self
            .portable_references
            .get(&reference.rep())
            .cloned()
            .ok_or_else(|| host_error("stale portable Service reference"))?;
        let response = match reference.invoke(request).await {
            Ok(response) => response,
            Err(error) => return Ok(Err(portable_error(error))),
        };
        Ok(portable_response(response)
            .map_err(cordis::plugin::portable_service::Error::AdapterError))
    }

    async fn invoke_call(
        &mut self,
        reference: Resource<cordis::plugin::portable_service::ServiceReference>,
        request: ValuePacket,
        owners: Vec<Resource<cordis::plugin::portable_capability::CapabilityOwner>>,
        borrows: Vec<Resource<cordis::plugin::portable_capability::CapabilityReference>>,
        senders: Vec<Resource<cordis::plugin::portable_capability::CapabilityStreamSender>>,
        receivers: Vec<Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>>,
    ) -> wasmtime::Result<cordis::plugin::portable_service::CallResult> {
        use cordis::plugin::portable_service::CallResult;
        let request = match portable_request(request) {
            Ok(request) => request,
            Err(error) => return Ok(CallResult::Refused((error, owners, senders, receivers))),
        };
        let reference = self
            .portable_references
            .get(&reference.rep())
            .cloned()
            .ok_or_else(|| host_error("stale portable Service reference"))?;
        let owner_reps = owners.iter().map(Resource::rep).collect::<Vec<_>>();
        let borrow_reps = borrows.iter().map(Resource::rep).collect::<Vec<_>>();
        let sender_reps = senders.iter().map(Resource::rep).collect::<Vec<_>>();
        let receiver_reps = receivers.iter().map(Resource::rep).collect::<Vec<_>>();
        if owner_reps
            .iter()
            .any(|rep| !self.capability_owners.contains_key(rep))
            || borrow_reps
                .iter()
                .any(|rep| !self.capability_references.contains_key(rep))
            || sender_reps
                .iter()
                .any(|rep| !self.capability_senders.contains_key(rep))
            || receiver_reps
                .iter()
                .any(|rep| !self.capability_receivers.contains_key(rep))
        {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::StaleOccurrence(
                    "stale capability representation".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        let mut occurrences = HashSet::with_capacity(owner_reps.len() + borrow_reps.len());
        if owner_reps
            .iter()
            .any(|rep| !occurrences.insert(self.capability_owners.get(rep).unwrap().occurrence()))
            || borrow_reps.iter().any(|rep| {
                !occurrences.insert(self.capability_references.get(rep).unwrap().occurrence())
            })
        {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::AdapterError(
                    "duplicate capability claim in portable call".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        if sender_reps.iter().copied().collect::<HashSet<_>>().len() != sender_reps.len()
            || receiver_reps.iter().copied().collect::<HashSet<_>>().len() != receiver_reps.len()
        {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::AdapterError(
                    "duplicate stream-half representation in portable call".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        let mut envelope = PortableCallEnvelope::new(request);
        // Borrows are fallible to stage, so validate and attach all of them
        // before consuming any owned Store representation.
        for rep in &borrow_reps {
            let borrow = match self.capability_references.get(rep).unwrap().stage_borrow() {
                Ok(borrow) => borrow,
                Err(error) => {
                    return Ok(CallResult::Refused((
                        portable_error(PortableServiceError::Provider(PortableServiceFailure {
                            code: "portable/capability-borrow".into(),
                            message: error.to_string(),
                            receipt: None,
                        })),
                        owners,
                        senders,
                        receivers,
                    )));
                }
            };
            envelope = match envelope.attach_borrow(borrow) {
                Ok(envelope) => envelope,
                Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
            };
        }
        for rep in &owner_reps {
            let owner = self.capability_owners.remove(rep).unwrap();
            self.retire_capability_resource();
            let transfer = owner.stage_transfer(CoreValuePacket {
                root: 0,
                nodes: vec![CorePortableValueNode::Unit],
            });
            envelope = match envelope.attach_transfer(transfer) {
                Ok(envelope) => envelope,
                Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
            };
        }
        for rep in &sender_reps {
            let sender = self.capability_senders.remove(rep).unwrap();
            self.retire_capability_resource();
            envelope = envelope.attach_stream_sender(sender.stage_transfer());
        }
        for rep in &receiver_reps {
            let receiver = self.capability_receivers.remove(rep).unwrap();
            self.retire_capability_resource();
            envelope = envelope.attach_stream_receiver(receiver.stage_transfer());
        }
        match reference.invoke_call(envelope).await {
            Ok(response) => Ok(CallResult::Success(
                portable_response(response)
                    .map_err(cordis::plugin::portable_service::Error::AdapterError)?,
            )),
            Err(failure) => {
                let (error, recovery) = failure.into_recovery();
                let mut recovered = Vec::new();
                let mut recovered_senders = Vec::new();
                let mut recovered_receivers = Vec::new();
                if let Some(recovery) = recovery {
                    let (_, transfers, _, sender_transfers, receiver_transfers) =
                        recovery.into_all_parts();
                    for (rep, transfer) in owner_reps.iter().copied().zip(transfers) {
                        let (_, owner) = transfer.rollback();
                        self.capability_owners.insert(rep, owner);
                        self.account_capability_resource();
                        recovered.push(Resource::new_own(rep));
                    }
                    for (rep, transfer) in sender_reps.iter().copied().zip(sender_transfers) {
                        self.capability_senders.insert(rep, transfer.rollback());
                        self.account_capability_resource();
                        recovered_senders.push(Resource::new_own(rep));
                    }
                    for (rep, transfer) in receiver_reps.iter().copied().zip(receiver_transfers) {
                        self.capability_receivers.insert(rep, transfer.rollback());
                        self.account_capability_resource();
                        recovered_receivers.push(Resource::new_own(rep));
                    }
                }
                Ok(CallResult::Refused((
                    portable_error(error),
                    recovered,
                    recovered_senders,
                    recovered_receivers,
                )))
            }
        }
    }

    async fn drop(
        &mut self,
        reference: Resource<cordis::plugin::portable_service::ServiceReference>,
    ) -> wasmtime::Result<()> {
        if self.portable_references.remove(&reference.rep()).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

fn core_portable_identity(
    service: String,
    contract: cordis::plugin::portable_service::Contract,
) -> Result<(ServiceName, CorePortableContract), cordis::plugin::portable_service::Error> {
    let digest: [u8; 32] = contract
        .schema_sha256
        .try_into()
        .map_err(|_| cordis::plugin::portable_service::Error::ContractMismatch(service.clone()))?;
    let contract = CorePortableContract::new(
        contract.namespace,
        contract.package_name,
        contract.interface_name,
        contract.exact_version,
        digest,
    )
    .map_err(|_| cordis::plugin::portable_service::Error::ContractMismatch(service.clone()))?;
    Ok((ServiceName::new(service), contract))
}

impl cordis::plugin::portable_service::Host for HostState {
    async fn resolve(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        service: String,
        contract: cordis::plugin::portable_service::Contract,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_service::ServiceReference>,
            cordis::plugin::portable_service::Error,
        >,
    > {
        self.verify_context(&context)?;
        let (service, contract) = match core_portable_identity(service, contract) {
            Ok(identity) => identity,
            Err(error) => return Ok(Err(error)),
        };
        let reference = match self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?
            .try_portable(&service, &contract)
        {
            Ok(reference) => reference,
            Err(error) => return Ok(Err(portable_error(error))),
        };
        self.next_portable_reference = self
            .next_portable_reference
            .checked_add(1)
            .ok_or_else(|| host_error("portable Service reference identity overflow"))?;
        let representation = self.next_portable_reference;
        self.portable_references
            .insert(representation, Arc::new(reference));
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
        Ok(Ok(Resource::new_own(representation)))
    }

    async fn provide(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        service: String,
        contract: cordis::plugin::portable_service::Contract,
        callback: u32,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_service::Error>> {
        self.verify_context(&context)?;
        let (service, contract) = match core_portable_identity(service, contract) {
            Ok(identity) => identity,
            Err(error) => return Ok(Err(error)),
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let endpoint = Arc::new(WasmPortableEndpoint {
            actor: self.actor.clone(),
            callback,
            next_capability_rep: self.next_capability_rep.clone(),
        });
        match foreign.provide_portable(service, contract, endpoint) {
            Ok(_publication) => {
                let id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
                self.handles.push(id);
                self.observer.resources.lock().handles += 1;
                Ok(Ok(()))
            }
            Err(error) => Ok(Err(portable_error(error))),
        }
    }
}

fn core_portable_event_contract(
    contract: cordis::plugin::portable_event::EventContract,
) -> Result<CorePortableEventContract, cordis::plugin::portable_event::Error> {
    let side = |label: &str,
                contract: cordis::plugin::portable_service::Contract|
     -> Result<CorePortableContract, cordis::plugin::portable_event::Error> {
        let digest: [u8; 32] = contract
            .schema_sha256
            .try_into()
            .map_err(|_| cordis::plugin::portable_event::Error::ContractMismatch(label.into()))?;
        CorePortableContract::new(
            contract.namespace,
            contract.package_name,
            contract.interface_name,
            contract.exact_version,
            digest,
        )
        .map_err(|_| cordis::plugin::portable_event::Error::ContractMismatch(label.into()))
    };
    let args = side(&format!("{} arguments", contract.name), contract.args)?;
    let output = side(&format!("{} output", contract.name), contract.output)?;
    CorePortableEventContract::new(contract.name, args, output)
        .map_err(|error| cordis::plugin::portable_event::Error::ContractMismatch(error.to_string()))
}

fn portable_event_registration_error(
    error: cordis_executor::ForeignEventRegistrationError,
) -> cordis::plugin::portable_event::Error {
    match error {
        cordis_executor::ForeignEventRegistrationError::StaleGeneration
        | cordis_executor::ForeignEventRegistrationError::Registration(
            cordis_core::event::ListenerRegistrationError::InactiveContext,
        ) => cordis::plugin::portable_event::Error::StaleGeneration(
            "portable Event provider generation is stale".into(),
        ),
        cordis_executor::ForeignEventRegistrationError::Registration(
            cordis_core::event::ListenerRegistrationError::EventContractMismatch { event },
        ) => cordis::plugin::portable_event::Error::ContractMismatch(event.into()),
        cordis_executor::ForeignEventRegistrationError::Registration(
            cordis_core::event::ListenerRegistrationError::RuntimeEventContractMismatch { event },
        ) => cordis::plugin::portable_event::Error::ContractMismatch(event),
        other => cordis::plugin::portable_event::Error::AdapterError(other.to_string()),
    }
}

impl HostState {
    fn admit_continuation(&mut self, next: PortableNext) -> Result<u32, WasmAroundInvocationError> {
        self.next_continuation_rep =
            self.next_continuation_rep.checked_add(1).ok_or_else(|| {
                WasmAroundInvocationError::Runtime(WasmError::new(
                    FailureKind::Host,
                    "portable Event continuation identity overflow",
                ))
            })?;
        let representation = self.next_continuation_rep;
        self.continuations.insert(representation, next);
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
        Ok(representation)
    }

    fn retire_continuation(&mut self, representation: u32) {
        self.continuation_failures.remove(&representation);
        if self.continuations.remove(&representation).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
    }

    fn portable_invocation_failure(
        &mut self,
        failure: &CoreInvocationFailure,
    ) -> wasmtime::Result<cordis::plugin::portable_event::InvocationFailure> {
        use cordis::plugin::portable_event::{InvocationFailure, InvocationKind};
        let portable = failure.portable_failure();
        let occurrence = failure
            .registration_id()
            .cloned()
            .map(|identity| {
                self.next_invocation_receipt =
                    self.next_invocation_receipt.checked_add(1).ok_or_else(|| {
                        host_error("portable Event invocation receipt identity overflow")
                    })?;
                let representation = self.next_invocation_receipt;
                self.invocation_receipts
                    .insert(representation, identity.clone());
                self.resources += 1;
                self.observer.resources.lock().resources += 1;
                Ok::<_, wasmtime::Error>(Resource::new_own(representation))
            })
            .transpose()?;
        Ok(InvocationFailure {
            kind: match failure.kind() {
                InvocationFailureKind::ReturnedError => InvocationKind::ReturnedError,
                InvocationFailureKind::Panic => InvocationKind::Panic,
                _ => InvocationKind::Panic,
            },
            diagnostic: failure.diagnostic().into(),
            code: portable.map(|failure| failure.code.clone()),
            message: portable.map(|failure| failure.message.clone()),
            occurrence,
        })
    }

    fn portable_event_error(
        &mut self,
        error: PortableEventDispatchError,
    ) -> wasmtime::Result<cordis::plugin::portable_event::Error> {
        use cordis::plugin::portable_event::Error;
        Ok(match error {
            PortableEventDispatchError::StaleGeneration => {
                Error::StaleGeneration("portable Event consumer generation is stale".into())
            }
            PortableEventDispatchError::Dispatch(DispatchError::RuntimeEventContractMismatch {
                event,
            }) => Error::ContractMismatch(event),
            PortableEventDispatchError::Dispatch(DispatchError::InvalidPortablePacket {
                diagnostic,
            }) => Error::InvalidPacket(diagnostic),
            PortableEventDispatchError::Dispatch(DispatchError::Invocation(failure)) => {
                Error::InvocationFailure(self.portable_invocation_failure(&failure)?)
            }
            error => Error::AdapterError(error.to_string()),
        })
    }

    fn portable_waterfall_error(
        &mut self,
        error: PortableWaterfallSuspensionError,
    ) -> wasmtime::Result<cordis::plugin::portable_event::Error> {
        match error {
            PortableWaterfallSuspensionError::StaleGeneration => {
                Ok(cordis::plugin::portable_event::Error::StaleGeneration(
                    "portable Event consumer generation is stale".into(),
                ))
            }
            PortableWaterfallSuspensionError::Dispatch(error) => {
                if let DispatchError::Invocation(failure) = &error {
                    let portable = failure.portable_failure();
                    *self.observer.waterfall_failure.lock() =
                        Some(WasmWaterfallFailureObservation {
                            kind: failure.kind(),
                            diagnostic: failure.diagnostic().into(),
                            registration_id: failure.registration_id().cloned(),
                            code: portable.map(|failure| failure.code.clone()),
                            message: portable.map(|failure| failure.message.clone()),
                        });
                }
                self.portable_event_error(PortableEventDispatchError::Dispatch(error))
            }
            other => Ok(cordis::plugin::portable_event::Error::AdapterError(
                other.to_string(),
            )),
        }
    }
}

impl cordis::plugin::portable_event::HostInvocationReceipt for HostState {
    async fn drop(
        &mut self,
        receipt: Resource<cordis::plugin::portable_event::InvocationReceipt>,
    ) -> wasmtime::Result<()> {
        if self.invocation_receipts.remove(&receipt.rep()).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

impl cordis::plugin::portable_event::HostContinuation for HostState {
    async fn call(
        &mut self,
        continuation: Resource<cordis::plugin::portable_event::Continuation>,
        args: ValuePacket,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_event::ContinuationError>>
    {
        let args = match portable_packet_request(args) {
            Ok(args) => args,
            Err(error) => {
                return Ok(Err(
                    cordis::plugin::portable_event::ContinuationError::InvalidPacket(error),
                ));
            }
        };
        let Some(next) = self.continuations.get(&continuation.rep()).cloned() else {
            return Ok(Err(
                cordis::plugin::portable_event::ContinuationError::AdapterError(
                    "portable Event continuation is stale".into(),
                ),
            ));
        };
        Ok(match next.call(args).await {
            Ok(output) => portable_response(output)
                .map_err(cordis::plugin::portable_event::ContinuationError::AdapterError),
            Err(PortableNextError::AlreadyUsed) => {
                Err(cordis::plugin::portable_event::ContinuationError::AlreadyUsed)
            }
            Err(PortableNextError::InvalidPacket(error)) => Err(
                cordis::plugin::portable_event::ContinuationError::InvalidPacket(error.to_string()),
            ),
            Err(PortableNextError::Invocation(error)) => {
                let failure = self.portable_invocation_failure(&error)?;
                self.continuation_failures.insert(continuation.rep(), error);
                Err(cordis::plugin::portable_event::ContinuationError::InvocationFailure(failure))
            }
            Err(error) => Err(
                cordis::plugin::portable_event::ContinuationError::AdapterError(error.to_string()),
            ),
        })
    }

    async fn drop(
        &mut self,
        continuation: Resource<cordis::plugin::portable_event::Continuation>,
    ) -> wasmtime::Result<()> {
        if self.continuations.remove(&continuation.rep()).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

impl cordis::plugin::portable_event::HostWaterfallSuspension for HostState {
    async fn resume(
        &mut self,
        suspension: Resource<cordis::plugin::portable_event::WaterfallSuspension>,
        outcome: cordis::plugin::portable_event::WaterfallOutcome,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_event::Error>> {
        let Some(tail) = self.waterfall_suspensions.remove(&suspension.rep()) else {
            return Ok(Err(cordis::plugin::portable_event::Error::AlreadyUsed));
        };
        self.resources -= 1;
        {
            let mut resources = self.observer.resources.lock();
            resources.resources -= 1;
            resources.waterfall_suspensions -= 1;
        }
        let outcome = match outcome {
            cordis::plugin::portable_event::WaterfallOutcome::Success(output) => {
                match portable_packet_request(output) {
                    Ok(output) => Ok(output),
                    Err(error) => {
                        return Ok(Err(cordis::plugin::portable_event::Error::InvalidPacket(
                            error,
                        )));
                    }
                }
            }
            cordis::plugin::portable_event::WaterfallOutcome::Failure(error) => {
                Err(PortableEventFailure {
                    code: error.code,
                    message: error.message,
                })
            }
            cordis::plugin::portable_event::WaterfallOutcome::Panic(diagnostic) => {
                return Ok(match tail.resume_panic(diagnostic).await {
                    Ok(output) => portable_response(output)
                        .map_err(cordis::plugin::portable_event::Error::AdapterError),
                    Err(error) => Err(self.portable_waterfall_error(error)?),
                });
            }
        };
        Ok(match tail.resume(outcome).await {
            Ok(output) => portable_response(output)
                .map_err(cordis::plugin::portable_event::Error::AdapterError),
            Err(error) => Err(self.portable_waterfall_error(error)?),
        })
    }

    async fn drop(
        &mut self,
        suspension: Resource<cordis::plugin::portable_event::WaterfallSuspension>,
    ) -> wasmtime::Result<()> {
        if self
            .waterfall_suspensions
            .remove(&suspension.rep())
            .is_some()
        {
            self.resources -= 1;
            let mut resources = self.observer.resources.lock();
            resources.resources -= 1;
            resources.waterfall_suspensions -= 1;
        }
        Ok(())
    }
}

impl HostState {
    fn take_invocation_receipt(
        &mut self,
        receipt: Resource<cordis::plugin::portable_event::InvocationReceipt>,
    ) -> u32 {
        let representation = receipt.rep();
        if let Some(identity) = self.invocation_receipts.remove(&representation) {
            *self.observer.invocation_receipt.lock() = Some((representation, identity));
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        representation
    }
}

impl cordis::plugin::portable_event::HostListenerRegistration for HostState {
    async fn remove(
        &mut self,
        registration: Resource<cordis::plugin::portable_event::ListenerRegistration>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_event::ListenerRegistrationError>>
    {
        let Some(record) = self.listener_registrations.get_mut(&registration.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_event::ListenerRegistrationError::StaleGeneration,
            ));
        };
        let Some(control) = record.control.take() else {
            return Ok(Err(
                cordis::plugin::portable_event::ListenerRegistrationError::AlreadyRemoved,
            ));
        };
        let registration_id = record.registration_id.clone();
        let accounting_id = record.accounting_id;
        let removed = control.remove();
        self.handles.retain(|id| *id != accounting_id);
        self.observer.resources.lock().handles -= 1;
        {
            let mut registrations = self.observer.event_registrations.lock();
            if let Some(generation) = registrations.get_mut(&self.generation_id) {
                generation.retain(|id| id != &registration_id);
                if generation.is_empty() {
                    registrations.remove(&self.generation_id);
                }
            }
        }
        #[cfg(feature = "test-support")]
        if !removed {
            let checkpoint = self
                .observer
                .stale_listener_removal_checkpoint
                .lock()
                .clone();
            if let Some(checkpoint) = checkpoint {
                checkpoint.enter().await;
            }
        }
        if removed {
            Ok(Ok(()))
        } else {
            Ok(Err(
                cordis::plugin::portable_event::ListenerRegistrationError::StaleGeneration,
            ))
        }
    }

    async fn drop(
        &mut self,
        registration: Resource<cordis::plugin::portable_event::ListenerRegistration>,
    ) -> wasmtime::Result<()> {
        if self
            .listener_registrations
            .remove(&registration.rep())
            .is_some()
        {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

impl cordis::plugin::portable_event_registration::Host for HostState {
    async fn register_observer(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.register_portable_plain(
            context,
            contract,
            callback,
            cordis_executor::ForeignPortableEventRegistrationAttempt::on_observer,
        )
        .await
    }

    async fn register_mapper(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.register_portable_plain(
            context,
            contract,
            callback,
            cordis_executor::ForeignPortableEventRegistrationAttempt::on_mapper,
        )
        .await
    }
}

impl cordis::plugin::portable_event::Host for HostState {
    async fn consume_invocation_receipt(
        &mut self,
        receipt: Resource<cordis::plugin::portable_event::InvocationReceipt>,
    ) -> wasmtime::Result<u32> {
        Ok(self.take_invocation_receipt(receipt))
    }

    async fn query(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        args: ValuePacket,
    ) -> wasmtime::Result<
        Result<cordis::plugin::portable_event::QueryOutcome, cordis::plugin::portable_event::Error>,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let args = match portable_packet_request(args) {
            Ok(args) => args,
            Err(error) => {
                return Ok(Err(cordis::plugin::portable_event::Error::InvalidPacket(
                    error,
                )));
            }
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let outcome = match foreign
            .query_portable(contract, Routing::Unscoped, args)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => return Ok(Err(self.portable_event_error(error)?)),
        };
        Ok(match outcome {
            CoreQueryOutcome::Miss => Ok(cordis::plugin::portable_event::QueryOutcome::Unanswered),
            CoreQueryOutcome::Answer(packet) => portable_response(packet)
                .map(cordis::plugin::portable_event::QueryOutcome::Answer)
                .map_err(cordis::plugin::portable_event::Error::AdapterError),
        })
    }

    async fn start_waterfall(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        args: ValuePacket,
    ) -> wasmtime::Result<
        Result<
            cordis::plugin::portable_event::WaterfallTail,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let args = match portable_packet_request(args) {
            Ok(args) => args,
            Err(error) => {
                return Ok(Err(cordis::plugin::portable_event::Error::InvalidPacket(
                    error,
                )));
            }
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let suspension = match foreign.suspend_portable_waterfall(contract, Routing::Unscoped, args)
        {
            Ok(suspension) => suspension,
            Err(error) => return Ok(Err(self.portable_waterfall_error(error)?)),
        };
        let tail = match suspension.suspend().await {
            Ok(tail) => tail,
            Err(error) => return Ok(Err(self.portable_waterfall_error(error)?)),
        };
        let args = portable_response(tail.args().clone())
            .map_err(cordis::plugin::portable_event::Error::AdapterError)?;
        self.next_waterfall_suspension_rep = self
            .next_waterfall_suspension_rep
            .checked_add(1)
            .ok_or_else(|| host_error("portable waterfall suspension identity overflow"))?;
        let representation = self.next_waterfall_suspension_rep;
        assert!(
            self.waterfall_suspensions
                .insert(representation, tail)
                .is_none()
        );
        self.resources += 1;
        {
            let mut resources = self.observer.resources.lock();
            resources.resources += 1;
            resources.waterfall_suspensions += 1;
        }
        #[cfg(feature = "test-support")]
        let checkpoint = self.observer.waterfall_checkpoint.lock().clone();
        #[cfg(feature = "test-support")]
        if let Some(checkpoint) = checkpoint {
            checkpoint.enter().await;
        }
        Ok(Ok(cordis::plugin::portable_event::WaterfallTail {
            suspension: Resource::new_own(representation),
            args,
        }))
    }

    async fn register_query(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.register_portable_plain(
            context,
            contract,
            callback,
            cordis_executor::ForeignPortableEventRegistrationAttempt::on_query,
        )
        .await
    }

    async fn register_around(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let attempt = match foreign.portable_event_registration_attempt() {
            Ok(attempt) => attempt,
            Err(error) => return Ok(Err(portable_event_registration_error(error))),
        };
        let actor = self.actor.clone();
        let endpoint = Arc::new(move |args: CoreValuePacket, next: PortableNext| {
            let actor = actor.clone();
            async move {
                let packet = portable_response(args).map_err(|message| {
                    PortableAroundFailure::Domain(PortableEventFailure {
                        code: "portable/wasm-event-arguments".into(),
                        message,
                    })
                })?;
                let actor = actor.upgrade().unwrap_or_else(|| {
                    panic!("Wasm Event Around generation is no longer callable")
                });
                match actor.invoke_portable_around(callback, packet, next).await {
                    Ok(output) => Ok(output),
                    Err(WasmAroundInvocationError::Around(error)) => Err(error),
                    Err(WasmAroundInvocationError::Runtime(error)) => {
                        panic!("Wasm Event Around callback failed: {error}")
                    }
                }
            }
        });
        match attempt.on_around(contract, endpoint, ListenerOptions::default()) {
            Ok(registration) => Ok(Ok(self.install_listener_registration(registration)?)),
            Err(error) => Ok(Err(portable_event_registration_error(error))),
        }
    }
}

impl cordis::plugin::event::Host for HostState {
    async fn register(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        kind: cordis::plugin::types::EventListenerKind,
        contract: u32,
        callback: u32,
    ) -> wasmtime::Result<Result<u32, String>> {
        self.verify_context(&context)?;
        if let Err(error) = validate_event_registration(&self.event_contracts, contract, &kind) {
            return Ok(Err(error));
        }
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable before activation"))?;
        let actor = self.actor.clone();
        match kind {
            cordis::plugin::types::EventListenerKind::Responder => foreign
                .on::<WasmQueryEvent, _>(responder(move |_, packet| {
                    let actor = actor.clone();
                    async move {
                        let actor = actor
                            .upgrade()
                            .ok_or_else(|| std::io::Error::other("guest generation revoked"))?;
                        actor
                            .invoke(callback, packet)
                            .await
                            .map(Some)
                            .map_err(|error| std::io::Error::other(error.to_string()))
                    }
                }))
                .map_err(|error| host_error(error.to_string()))?,
            cordis::plugin::types::EventListenerKind::Mapper => foreign
                .on::<WasmFlowEvent, _>(mapper(move |_, packet| {
                    let actor = actor.clone();
                    async move {
                        let actor = actor
                            .upgrade()
                            .ok_or_else(|| std::io::Error::other("guest generation revoked"))?;
                        actor
                            .invoke(callback, packet)
                            .await
                            .map_err(|error| std::io::Error::other(error.to_string()))
                    }
                }))
                .map_err(|error| host_error(error.to_string()))?,
        };
        let id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
        self.handles.push(id);
        self.observer.resources.lock().handles += 1;
        Ok(Ok(id))
    }

    async fn dispatch(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: u32,
        packet: ValuePacket,
    ) -> wasmtime::Result<Result<ValuePacket, String>> {
        self.verify_context(&context)?;
        let operation = match validate_event_dispatch(&self.event_contracts, contract) {
            Ok(operation) => operation,
            Err(error) => return Ok(Err(error)),
        };
        if let Err(error) = validate_packet(&packet) {
            return Ok(Err(error.to_string()));
        }
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let result = match operation {
            EventDispatchContract::Query => match foreign.query::<WasmQueryEvent>(packet).await {
                Ok(cordis_core::event::QueryOutcome::Answer(packet)) => Ok(packet),
                Ok(cordis_core::event::QueryOutcome::Miss) => {
                    Err("event query had no answer".to_owned())
                }
                Err(error) => Err(error.to_string()),
            },
            EventDispatchContract::Flow => foreign
                .waterfall_identity::<WasmFlowEvent>(packet)
                .await
                .map_err(|error| error.to_string()),
        };
        if let Ok(packet) = &result {
            validate_packet(packet).map_err(|error| host_error(error.to_string()))?;
        }
        Ok(result)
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
            assert!(
                context.bind_portable_execution_domain(domain),
                "fresh Wasm Context already has a portable execution domain"
            );
            *self.lifecycle.lock() = Some(context.clone());
            let store = self
                .store
                .as_mut()
                .expect("Store lives until activation completes");
            let generation = store.data().generation;
            let context_rep = store.data().context_rep;
            store.data_mut().foreign = Some(context.clone());
            let _guest_call = GuestCallGuard::new(store.engine().clone(), &self.observer);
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
            store.data_mut().resources += 1;
            self.observer.resources.lock().resources += 1;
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
            let mut first_error = None;
            let disposers = std::mem::take(&mut *self.pending_disposers.lock());
            for (owner, contract, callback) in disposers {
                if let Err(error) = self.actor.invoke(callback, unit_packet()).await {
                    if self.actor.terminated.load(Ordering::SeqCst) {
                        self.observer
                            .trace
                            .lock()
                            .push(format!("guest-terminated:g{}", self.generation));
                        return Ok(());
                    }
                    self.observer
                        .trace
                        .lock()
                        .push(format!("guest-disposer-error:g{owner}:c{contract}"));
                    first_error.get_or_insert(error);
                    continue;
                }
                self.observer
                    .trace
                    .lock()
                    .push(format!("guest-disposer:g{owner}:c{contract}"));
            }
            let GuestShutdown::Runtime(runtime) = self.actor.shutdown().await? else {
                self.observer
                    .trace
                    .lock()
                    .push(format!("guest-terminated:g{}", self.generation));
                return Ok(());
            };
            let mut runtime = *runtime;
            let generation = runtime.store.data().generation;
            let _guest_call = GuestCallGuard::new(runtime.store.engine().clone(), &self.observer);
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
                    first_error.get_or_insert_with(|| {
                        WasmError::new(
                            FailureKind::Guest,
                            format!("{}: {}", error.code, error.message),
                        )
                    });
                }
                Err(error) => {
                    self.observer
                        .trace
                        .lock()
                        .push(format!("guest-close-error:g{generation}"));
                    first_error.get_or_insert_with(|| WasmError::engine(error));
                }
            }
            if let Err(error) = runtime
                .resource
                .resource_drop_async(&mut runtime.store)
                .await
            {
                first_error.get_or_insert_with(|| WasmError::engine(error));
            }
            runtime.store.data_mut().resources -= 1;
            self.observer.resources.lock().resources -= 1;
            self.observer
                .trace
                .lock()
                .push(format!("resource-drop:g{generation}"));
            if let Some(error) = runtime.drain_portable_capabilities().await {
                first_error.get_or_insert(error);
            }
            drop(runtime);
            drop(lifecycle);
            drop(hard_interrupt_completion);
            first_error.map_or(Ok(()), Err)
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
mod contract_registration_tests {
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
                cordis_core::event::ListenerRegistrationError::RuntimeEventContractMismatch {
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

    async fn captured_context(root: &Context) -> (cordis_core::FiberHandle, ForeignContext) {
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

    fn test_host_state(foreign: ForeignContext, observer: WasmObserver) -> HostState {
        observer.resources.lock().stores += 1;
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
        assert!(provider.bind_portable_execution_domain(PortableExecutionDomain::serialized()));
        assert!(consumer.bind_portable_execution_domain(PortableExecutionDomain::serialized()));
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
}
