//! Deterministic executor fixture shared by the foreign-lifecycle contracts.

use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignGenerationHandle, ForeignHandleError, ForeignInstance,
    PluginExecutor,
};
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FakeGuestConfig {
    pub(crate) guest: String,
    pub(crate) payload: u64,
}

#[derive(Clone)]
pub(crate) struct FakeGuestDefinition {
    guest: String,
    payload: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FakePhase {
    Prepare,
    InstantiateWait,
    Instantiate,
    Activate,
    Close,
    CancelBeforeDelivery,
    DropAfterDelivery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FakeEvent {
    pub(crate) phase: FakePhase,
    pub(crate) guest: String,
    pub(crate) generation: Option<usize>,
    pub(crate) payload: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FakeSnapshot {
    pub(crate) events: Vec<FakeEvent>,
    pub(crate) live_instances: usize,
    pub(crate) closed_instances: usize,
    pub(crate) cancelled_instances: usize,
}

#[derive(Default)]
struct FakeState {
    ledger: Mutex<FakeLedger>,
    generation_handles: Mutex<Vec<FakeGenerationHandles>>,
    next_generation: AtomicUsize,
    fail_next_instantiate: AtomicBool,
    fail_next_activate: AtomicBool,
    next_instantiate_barrier: Mutex<Option<(FakeInstantiateBarrier, Arc<FakeGate>)>>,
    next_activate_barrier: Mutex<Option<Arc<FakeGate>>>,
}

/// Generation guards retained by the fake guest exactly as engine wrappers
/// would retain Context, Service occurrence, callback, and resource handles.
#[derive(Clone)]
#[allow(dead_code)] // Only the T012 integration test reads the escaped probes.
pub(crate) struct FakeGenerationHandles {
    pub(crate) context: ForeignContext,
    pub(crate) service: FakeOpaqueHandle<FakeServiceOccurrence>,
    pub(crate) callback: FakeOpaqueHandle<FakeCallback>,
    pub(crate) resource: FakeOpaqueHandle<FakeResource>,
}

#[derive(Clone)]
#[allow(dead_code)] // Only the T012 integration test validates escaped wrappers.
pub(crate) struct FakeOpaqueHandle<K> {
    generation: ForeignGenerationHandle,
    _kind: std::marker::PhantomData<fn() -> K>,
}

#[allow(dead_code)] // Only the T012 integration test validates escaped wrappers.
impl<K> FakeOpaqueHandle<K> {
    fn new(generation: ForeignGenerationHandle) -> Self {
        Self {
            generation,
            _kind: std::marker::PhantomData,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ForeignHandleError> {
        self.generation.validate()
    }
}

#[derive(Clone)]
pub(crate) struct FakeServiceOccurrence;
#[derive(Clone)]
pub(crate) struct FakeCallback;
#[derive(Clone)]
pub(crate) struct FakeResource;

#[derive(Default)]
struct FakeLedger {
    events: Vec<FakeEvent>,
    live_generations: BTreeSet<usize>,
    closed_instances: usize,
    cancelled_instances: usize,
}

#[derive(Default)]
pub(crate) struct FakeExecutor {
    state: Arc<FakeState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Each integration test compiles this shared fixture separately.
pub(crate) enum FakeInstantiateBarrier {
    BeforeAllocation,
    AfterAllocation,
}

pub(crate) struct FakeGate {
    entered: AtomicBool,
    entered_notify: tokio::sync::Notify,
}

impl Default for FakeGate {
    fn default() -> Self {
        Self {
            entered: AtomicBool::new(false),
            entered_notify: tokio::sync::Notify::new(),
        }
    }
}

impl FakeGate {
    async fn stop(&self) {
        self.entered.store(true, Ordering::Release);
        self.entered_notify.notify_waiters();
        std::future::pending::<()>().await;
    }

    #[allow(dead_code)] // Used only by the cancellation contract crate.
    pub(crate) async fn wait_entered(&self) {
        while !self.entered.load(Ordering::Acquire) {
            self.entered_notify.notified().await;
        }
    }
}

impl FakeExecutor {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn snapshot(&self) -> FakeSnapshot {
        let ledger = self.state.ledger.lock();
        FakeSnapshot {
            events: ledger.events.clone(),
            live_instances: ledger.live_generations.len(),
            closed_instances: ledger.closed_instances,
            cancelled_instances: ledger.cancelled_instances,
        }
    }

    #[allow(dead_code)] // Only the T012 integration test drains escaped probes.
    pub(crate) fn take_generation_handles(&self) -> Vec<FakeGenerationHandles> {
        std::mem::take(&mut *self.state.generation_handles.lock())
    }

    #[allow(dead_code)] // Used only by the cancellation contract crate.
    pub(crate) fn block_next_instantiate(&self, barrier: FakeInstantiateBarrier) -> Arc<FakeGate> {
        let gate = Arc::new(FakeGate::default());
        let previous = self
            .state
            .next_instantiate_barrier
            .lock()
            .replace((barrier, gate.clone()));
        assert!(
            previous.is_none(),
            "only one instantiate barrier may be armed"
        );
        gate
    }

    #[allow(dead_code)] // Used only by the post-delivery cancellation contract.
    pub(crate) fn block_next_activate(&self) -> Arc<FakeGate> {
        let gate = Arc::new(FakeGate::default());
        let previous = self
            .state
            .next_activate_barrier
            .lock()
            .replace(gate.clone());
        assert!(previous.is_none(), "only one activate barrier may be armed");
        gate
    }

    #[allow(dead_code)]
    pub(crate) fn fail_next_instantiate(&self) {
        self.state
            .fail_next_instantiate
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .expect("only one unconsumed instantiate failure may be scheduled");
    }

    #[allow(dead_code)]
    pub(crate) fn fail_next_activate(&self) {
        self.state
            .fail_next_activate
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .expect("only one unconsumed activate failure may be scheduled");
    }
}

#[derive(Debug)]
pub(crate) struct FakeFailure {
    phase: FakePhase,
    guest: String,
    generation: Option<usize>,
}

impl FakeFailure {
    fn new(phase: FakePhase, guest: &str, generation: Option<usize>) -> Self {
        Self {
            phase,
            guest: guest.into(),
            generation,
        }
    }
}

impl std::fmt::Display for FakeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.generation {
            Some(generation) => write!(
                formatter,
                "fake {:?} failure for {} in generation {generation}",
                self.phase, self.guest
            ),
            None => write!(
                formatter,
                "fake {:?} failure for {} before instance delivery",
                self.phase, self.guest
            ),
        }
    }
}

impl std::error::Error for FakeFailure {}

impl PluginExecutor for FakeExecutor {
    type Config = FakeGuestConfig;
    type Definition = FakeGuestDefinition;
    type Instance = FakeInstance;
    type Error = FakeFailure;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        record(
            &self.state,
            FakePhase::Prepare,
            &config.guest,
            None,
            config.payload,
        );
        Ok(FakeGuestDefinition {
            guest: config.guest,
            payload: config.payload,
        })
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        Box::pin(async move {
            let barrier = self.state.next_instantiate_barrier.lock().take();
            if let Some((FakeInstantiateBarrier::BeforeAllocation, gate)) = &barrier {
                record(
                    &self.state,
                    FakePhase::InstantiateWait,
                    &definition.guest,
                    None,
                    definition.payload,
                );
                gate.stop().await;
            }
            if self
                .state
                .fail_next_instantiate
                .swap(false, Ordering::SeqCst)
            {
                record(
                    &self.state,
                    FakePhase::Instantiate,
                    &definition.guest,
                    None,
                    definition.payload,
                );
                return Err(FakeFailure::new(
                    FakePhase::Instantiate,
                    &definition.guest,
                    None,
                ));
            }
            let generation = self.state.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
            {
                let mut ledger = self.state.ledger.lock();
                ledger.events.push(event(
                    FakePhase::Instantiate,
                    &definition.guest,
                    Some(generation),
                    definition.payload,
                ));
                assert!(
                    ledger.live_generations.insert(generation),
                    "a fake generation becomes live once"
                );
            }
            let mut instance = FakeInstance {
                definition,
                generation,
                state: self.state.clone(),
                closed: false,
                delivered: false,
                generation_guard: None,
            };
            if let Some((FakeInstantiateBarrier::AfterAllocation, gate)) = &barrier {
                record(
                    &self.state,
                    FakePhase::InstantiateWait,
                    &instance.definition.guest,
                    Some(generation),
                    instance.definition.payload,
                );
                gate.stop().await;
            }
            instance.delivered = true;
            Ok(instance)
        })
    }
}

pub(crate) struct FakeInstance {
    definition: FakeGuestDefinition,
    generation: usize,
    state: Arc<FakeState>,
    closed: bool,
    delivered: bool,
    generation_guard: Option<ForeignGenerationHandle>,
}

impl Drop for FakeInstance {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        let mut ledger = self.state.ledger.lock();
        ledger.events.push(event(
            if self.delivered {
                FakePhase::DropAfterDelivery
            } else {
                FakePhase::CancelBeforeDelivery
            },
            &self.definition.guest,
            Some(self.generation),
            self.definition.payload,
        ));
        assert!(
            ledger.live_generations.remove(&self.generation),
            "an unclosed fake generation is terminally released once"
        );
        if !self.delivered {
            ledger.cancelled_instances += 1;
        }
    }
}

impl ForeignInstance for FakeInstance {
    type Error = FakeFailure;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            self.generation_guard = Some(context.generation_handle());
            self.state
                .generation_handles
                .lock()
                .push(FakeGenerationHandles {
                    service: FakeOpaqueHandle::new(context.generation_handle()),
                    callback: FakeOpaqueHandle::new(context.generation_handle()),
                    resource: FakeOpaqueHandle::new(context.generation_handle()),
                    context,
                });
            let barrier = self.state.next_activate_barrier.lock().take();
            self.state.ledger.lock().events.push(event(
                FakePhase::Activate,
                &self.definition.guest,
                Some(self.generation),
                self.definition.payload,
            ));
            if let Some(gate) = barrier {
                gate.stop().await;
            }
            if self.state.fail_next_activate.swap(false, Ordering::SeqCst) {
                return Err(FakeFailure::new(
                    FakePhase::Activate,
                    &self.definition.guest,
                    Some(self.generation),
                ));
            }
            Ok(())
        })
    }

    fn close(mut self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            assert_eq!(
                self.generation_guard
                    .as_ref()
                    .expect("activation installs one generation guard")
                    .validate(),
                Err(ForeignHandleError::StaleGeneration),
                "core revokes foreign authority before terminal executor close"
            );
            let mut ledger = self.state.ledger.lock();
            ledger.events.push(event(
                FakePhase::Close,
                &self.definition.guest,
                Some(self.generation),
                self.definition.payload,
            ));
            assert!(
                ledger.live_generations.remove(&self.generation),
                "a fake generation closes exactly once"
            );
            ledger.closed_instances += 1;
            self.closed = true;
            drop(ledger);
            drop(self);
            Ok(())
        })
    }
}

fn record(
    state: &FakeState,
    phase: FakePhase,
    guest: &str,
    generation: Option<usize>,
    payload: u64,
) {
    state
        .ledger
        .lock()
        .events
        .push(event(phase, guest, generation, payload));
}

fn event(phase: FakePhase, guest: &str, generation: Option<usize>, payload: u64) -> FakeEvent {
    FakeEvent {
        phase,
        guest: guest.into(),
        generation,
        payload,
    }
}
