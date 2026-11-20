//! Experimental Core-owned portable capability occurrences.
//!
//! Value packets remain cloneable values. Non-copyable authority crosses the
//! executor seam only as an owned claim in [`PortableCapabilityEnvelope`].

use crate::context::ForeignContextCapability;
use crate::fiber::{Fiber, GenerationId};
use crate::service::{PortableContract, PortableServiceFailure, ValuePacket, ValuePacketError};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

#[cfg(test)]
struct CapabilityIssueProbe {
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(test)]
thread_local! {
    static CAPABILITY_ISSUE_PROBE: std::cell::RefCell<Option<CapabilityIssueProbe>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn probe_capability_issue_admission() {
    CAPABILITY_ISSUE_PROBE.with_borrow(|probe| {
        if let Some(probe) = probe {
            probe.reached.wait();
            probe.resume.wait();
        }
    });
}

#[cfg(not(test))]
fn probe_capability_issue_admission() {}

/// Provider work returned by a portable capability operation.
pub type PortableCapabilityFuture =
    Pin<Box<dyn Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send>>;

/// Executor adapter invoked for one exact portable capability occurrence.
pub trait PortableCapabilityEndpoint: Send + Sync + 'static {
    /// Execute one operation after Core has admitted both generations.
    fn invoke(&self, request: ValuePacket) -> PortableCapabilityFuture;
}

/// One adapter-supplied fallible cleanup phase for a portable occurrence.
///
/// This unsupported sibling seam is intentionally move-only. Core contains
/// returned errors and panics through the ordinary Effect cleanup boundary,
/// then always runs its own infallible occurrence finalizer.
pub struct PortableCapabilityCleanup {
    cleanup: crate::effect::Cleanup,
}

impl PortableCapabilityCleanup {
    /// Build one asynchronous adapter cleanup without exposing Core's journal
    /// representation. Future V8/Wasm adapters use this same construction.
    pub fn new<F, Fut, E>(cleanup: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        Self {
            cleanup: crate::effect::normalized_async_cleanup(cleanup),
        }
    }
}

impl<F, Fut> PortableCapabilityEndpoint for F
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send + 'static,
{
    fn invoke(&self, request: ValuePacket) -> PortableCapabilityFuture {
        Box::pin(self(request))
    }
}

pub(crate) struct PortableCapabilityLedger {
    state: Mutex<PortableCapabilityLedgerState>,
    revision: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct PortableCapabilityLedgerState {
    next_occurrence: u64,
    resources: usize,
    operations: usize,
    streams: usize,
    stream_items: usize,
    stream_credits: usize,
    waiting_senders: usize,
    waiting_receivers: usize,
}

impl Default for PortableCapabilityLedger {
    fn default() -> Self {
        Self {
            state: Mutex::new(PortableCapabilityLedgerState::default()),
            revision: tokio::sync::watch::channel(0).0,
        }
    }
}

impl PortableCapabilityLedger {
    fn snapshot(&self) -> PortableCapabilitySnapshot {
        let state = self.state.lock();
        PortableCapabilitySnapshot {
            resources: state.resources,
            operations: state.operations,
            streams: state.streams,
            stream_items: state.stream_items,
            stream_credits: state.stream_credits,
            waiting_senders: state.waiting_senders,
            waiting_receivers: state.waiting_receivers,
        }
    }
    fn next_occurrence(&self) -> Option<PortableCapabilityOccurrenceId> {
        let mut state = self.state.lock();
        state.next_occurrence = state.next_occurrence.checked_add(1)?;
        Some(PortableCapabilityOccurrenceId(state.next_occurrence))
    }

    fn update(&self, update: impl FnOnce(&mut PortableCapabilityLedgerState)) {
        update(&mut self.state.lock());
        self.revision.send_modify(|revision| {
            *revision = revision
                .checked_add(1)
                .expect("portable capability readiness revision exhausted")
        });
    }

    async fn wait_checkpoint(
        &self,
        waiting_senders: usize,
        waiting_receivers: usize,
    ) -> PortableCapabilitySnapshot {
        let mut revision = self.revision.subscribe();
        loop {
            let snapshot = self.snapshot();
            if snapshot.waiting_senders == waiting_senders
                && snapshot.waiting_receivers == waiting_receivers
            {
                return snapshot;
            }
            revision
                .changed()
                .await
                .expect("the capability ledger retains its readiness sender");
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Read-only coherent accounting for the experimental capability store.
pub struct PortableCapabilitySnapshot {
    /// Live provider-owned resource occurrences.
    pub resources: usize,
    /// Live provider-owned callback operations.
    pub operations: usize,
    /// Live provider-owned streams.
    pub streams: usize,
    /// Items committed to live Core stream queues.
    pub stream_items: usize,
    /// Producer credits available in live Core streams.
    pub stream_credits: usize,
    /// Sends admitted by both generations and currently blocked on zero credit.
    pub waiting_senders: usize,
    /// Receives admitted by both generations and currently awaiting an item.
    pub waiting_receivers: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// Opaque Runtime-local identity of one portable capability occurrence.
pub struct PortableCapabilityOccurrenceId(u64);

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
/// Failure at the Core portable-capability seam.
pub enum PortableCapabilityError {
    /// The executor did not bind the capability generation to an execution domain.
    #[error("the portable capability execution domain is not bound")]
    ExecutionDomainUnbound,
    /// A serialized executor would have to re-enter its own active generation.
    #[error("the portable capability cannot re-enter its serialized provider generation")]
    ExecutionDomainReentryUnsupported,
    /// The calling generation is no longer open.
    #[error("the current Context generation is closed")]
    StaleGeneration,
    /// The generation currently owning the move-only claim has ended.
    #[error("the portable capability owner generation is closed")]
    StaleOwnerGeneration,
    /// The proposed destination generation has ended.
    #[error("the portable capability destination generation is closed")]
    StaleDestinationGeneration,
    /// The provider generation or exact occurrence has ended.
    #[error("the portable capability occurrence is stale")]
    StaleOccurrence,
    /// The expected and actual exact contracts differ.
    #[error("portable capability contract mismatch")]
    ContractMismatch,
    /// An envelope attempted to copy one owned authority.
    #[error("portable capability envelope has duplicate owned claims")]
    DuplicateOwnedClaim,
    /// A generated envelope omitted its required owned claim.
    #[error("portable capability envelope is missing its owned claim")]
    MissingOwnedClaim,
    /// The claim and consumer belong to different Runtimes.
    #[error("portable capability belongs to another Runtime")]
    ForeignRuntime,
    /// The value graph is malformed.
    #[error(transparent)]
    InvalidPacket(#[from] ValuePacketError),
    /// The provider returned a contract-defined domain failure.
    #[error(transparent)]
    Provider(#[from] PortableServiceFailure),
    /// The provider callback panicked.
    #[error("portable capability provider panicked: {diagnostic}")]
    ProviderPanicked {
        /// Normalized contained panic diagnostic.
        diagnostic: String,
    },
    /// The stream was closed or cancelled.
    #[error("portable stream is closed")]
    StreamClosed,
    /// The requested credit amount cannot be represented exactly.
    #[error("portable stream credit overflow")]
    CreditOverflow,
    /// The Runtime-local occurrence identity space is exhausted.
    #[error("portable capability occurrence identity exhausted")]
    IdentityExhausted,
    /// The occurrence's one-shot transfer identity space is exhausted.
    #[error("portable capability transfer identity exhausted")]
    TransferExhausted,
    /// Terminal cleanup failed after Core had claimed the occurrence.
    #[error("portable capability cleanup failed: {failure}")]
    Cleanup {
        /// Original normalized Core cleanup failure and category.
        #[source]
        failure: Arc<crate::effect::EffectFailure>,
    },
}

fn classify_bilateral(error: crate::gated::BilateralGatedError) -> PortableCapabilityError {
    match error {
        crate::gated::BilateralGatedError::ConsumerInactive => {
            PortableCapabilityError::StaleGeneration
        }
        crate::gated::BilateralGatedError::ProviderInactive
        | crate::gated::BilateralGatedError::PublishRefused => {
            PortableCapabilityError::StaleOccurrence
        }
    }
}

struct OccurrenceState {
    open: bool,
    owner_claim: u64,
    next_child: u64,
    operations: HashMap<u64, Arc<PortableOperationControl>>,
    streams: HashMap<u64, Arc<StreamState>>,
}

struct PortableCapabilityOccurrence {
    id: PortableCapabilityOccurrenceId,
    ledger: Weak<PortableCapabilityLedger>,
    provider: Weak<Fiber>,
    provider_generation: GenerationId,
    provider_domain: crate::service::PortableExecutionDomain,
    contract: PortableContract,
    endpoint: Arc<dyn PortableCapabilityEndpoint>,
    state: Mutex<OccurrenceState>,
    terminal: Arc<TerminalOccurrence>,
    #[cfg(test)]
    before_release_admission: Mutex<Option<Arc<TestAdmissionHook>>>,
    #[cfg(test)]
    after_release_consumer_inactive: Mutex<Option<Arc<TestAdmissionHook>>>,
}

#[derive(Default)]
struct TerminalClaimState {
    winner: Option<PortableTerminalClaim>,
    contenders: usize,
    finalizer_started: bool,
    admission_refused: bool,
    retained: Option<PortableTerminalOutcome>,
}

/// One Core-owned readiness and terminal barrier shared by resources and
/// their admitted children. Watch state avoids Notify's subscribe-after-send
/// race: every waiter observes the current state before awaiting a change.
struct TerminalOccurrence {
    token: Mutex<Option<crate::effect::DisposableToken>>,
    admission_done: tokio::sync::watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    task_ready: tokio::sync::watch::Sender<bool>,
    cleanup_done: tokio::sync::watch::Sender<Option<Result<(), Arc<crate::effect::EffectFailure>>>>,
    journal_released: tokio::sync::watch::Sender<bool>,
    barrier_done: tokio::sync::watch::Sender<Option<Result<(), Arc<crate::effect::EffectFailure>>>>,
    provider_cleanup_receipt: Mutex<Option<crate::effect::EffectCleanupReceipt>>,
    replacement_armed: AtomicBool,
    failure_reported: AtomicBool,
    terminal_claim: Mutex<TerminalClaimState>,
    #[cfg(test)]
    failure_reports: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    before_cleaned: Mutex<Option<Arc<TestTerminalHook>>>,
    #[cfg(test)]
    before_journal_released: Mutex<Option<Arc<TestTerminalHook>>>,
    cleanup_phase: Mutex<Option<crate::effect::Cleanup>>,
}

impl TerminalOccurrence {
    fn new() -> Self {
        let (admission_done, _) = tokio::sync::watch::channel(false);
        let (task_ready, _) = tokio::sync::watch::channel(false);
        let (cleanup_done, _) = tokio::sync::watch::channel(None);
        let (journal_released, _) = tokio::sync::watch::channel(false);
        let (barrier_done, _) = tokio::sync::watch::channel(None);
        Self {
            token: Mutex::new(None),
            admission_done,
            task: Mutex::new(None),
            task_ready,
            cleanup_done,
            journal_released,
            barrier_done,
            provider_cleanup_receipt: Mutex::new(None),
            replacement_armed: AtomicBool::new(false),
            failure_reported: AtomicBool::new(false),
            terminal_claim: Mutex::new(TerminalClaimState::default()),
            #[cfg(test)]
            failure_reports: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            before_cleaned: Mutex::new(None),
            #[cfg(test)]
            before_journal_released: Mutex::new(None),
            cleanup_phase: Mutex::new(None),
        }
    }

    fn finish_admission(&self, token: Option<crate::effect::DisposableToken>) {
        let absent = token.is_none();
        *self.token.lock() = token;
        self.admission_done.send_replace(true);
        if absent {
            self.mark_journal_released();
        }
    }

    fn request_finalizer(&self, contender: PortableTerminalClaim) {
        let mut state = self.terminal_claim.lock();
        if state.retained.is_some() {
            return;
        }
        state.contenders += 1;
        state.winner.get_or_insert(contender);
    }

    fn claim_finalizer_as(&self, default: PortableTerminalClaim) -> bool {
        let mut state = self.terminal_claim.lock();
        if state.finalizer_started || state.retained.is_some() {
            return false;
        }
        state.finalizer_started = true;
        if state.winner.is_none() {
            state.winner = Some(default);
            state.contenders += 1;
        }
        true
    }

    fn mark_admission_refused(&self) {
        let mut state = self.terminal_claim.lock();
        debug_assert!(state.winner.is_none());
        debug_assert!(!state.finalizer_started);
        state.admission_refused = true;
    }

    fn terminal_outcome(&self) -> PortableTerminalOutcome {
        self.terminal_claim
            .lock()
            .retained
            .expect("the terminal barrier freezes one retained claim outcome")
    }

    fn install_provider_cleanup_receipt(
        self: &Arc<Self>,
        receipt: crate::effect::EffectCleanupReceipt,
    ) {
        self.provider_cleanup_receipt
            .lock()
            .replace(receipt.clone());
        let terminal = self.clone();
        crate::effect::spawn_completion(async move {
            receipt.wait().await;
            if !terminal.replacement_armed.load(Ordering::Acquire) {
                terminal.mark_journal_released();
            }
        });
    }

    fn install_task(&self, task: tokio::task::JoinHandle<()>) {
        self.task.lock().replace(task);
        self.task_ready.send_replace(true);
    }

    async fn wait_true(sender: &tokio::sync::watch::Sender<bool>) {
        let mut receiver = sender.subscribe();
        if *receiver.borrow_and_update() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow_and_update() {
                return;
            }
        }
    }

    async fn take_token(&self) -> Option<crate::effect::DisposableToken> {
        Self::wait_true(&self.admission_done).await;
        self.token.lock().take()
    }

    async fn take_task(&self) -> Option<tokio::task::JoinHandle<()>> {
        Self::wait_true(&self.task_ready).await;
        self.task.lock().take()
    }

    async fn before_mark_cleaned(&self) {
        #[cfg(test)]
        let hook = self.before_cleaned.lock().clone();
        #[cfg(test)]
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.proceed.notified().await;
        }
    }

    async fn cleanup_phase(&self) -> Option<crate::effect::EffectFailure> {
        let cleanup = self.cleanup_phase.lock().take();
        if let Some(cleanup) = cleanup {
            return crate::effect::execute_cleanup(cleanup).await.finish().await;
        }
        None
    }

    fn install_cleanup(&self, cleanup: Option<PortableCapabilityCleanup>) {
        *self.cleanup_phase.lock() = cleanup.map(|cleanup| cleanup.cleanup);
    }

    #[cfg(test)]
    async fn mark_cleaned(&self) {
        self.before_mark_cleaned().await;
        if let Some(failure) = self.cleanup_phase().await {
            self.mark_failed(failure);
        } else {
            self.mark_cleaned_now();
        }
    }

    fn publish_outcome(&self, outcome: Result<(), Arc<crate::effect::EffectFailure>>) {
        if self.cleanup_done.borrow().is_none() {
            self.cleanup_done.send_replace(Some(outcome));
            self.try_publish_barrier();
        }
    }

    fn mark_journal_released(&self) {
        self.journal_released.send_replace(true);
        self.try_publish_barrier();
    }

    fn try_publish_barrier(&self) {
        if !*self.journal_released.borrow() {
            return;
        }
        if let Some(outcome) = self.cleanup_done.borrow().clone() {
            let mut state = self.terminal_claim.lock();
            if state.retained.is_some() {
                return;
            }
            let retained = PortableTerminalOutcome {
                winner: match state.winner {
                    Some(winner) => winner,
                    None if state.admission_refused => PortableTerminalClaim::AdmissionRefused,
                    None => panic!("cleanup cannot complete before a terminal disposition"),
                },
                contenders: state.contenders,
            };
            state.retained = Some(retained);
            self.barrier_done.send_replace(Some(outcome));
        }
    }

    async fn wait_barrier(&self) -> Result<(), Arc<crate::effect::EffectFailure>> {
        let mut receiver = self.barrier_done.subscribe();
        if let Some(outcome) = receiver.borrow_and_update().clone() {
            return outcome;
        }
        while receiver.changed().await.is_ok() {
            if let Some(outcome) = receiver.borrow_and_update().clone() {
                return outcome;
            }
        }
        unreachable!("TerminalOccurrence retains its barrier sender")
    }

    fn mark_cleaned_now(&self) {
        self.publish_outcome(Ok(()));
    }

    fn mark_failed(&self, failure: crate::effect::EffectFailure) {
        self.publish_outcome(Err(Arc::new(failure)));
    }

    fn mark_propagated_failure(&self, failure: Arc<crate::effect::EffectFailure>) {
        self.failure_reported.store(true, Ordering::Release);
        self.publish_outcome(Err(failure));
    }

    async fn wait_cleaned(&self) -> Result<(), Arc<crate::effect::EffectFailure>> {
        let mut receiver = self.cleanup_done.subscribe();
        if let Some(outcome) = receiver.borrow_and_update().clone() {
            return outcome;
        }
        while receiver.changed().await.is_ok() {
            if let Some(outcome) = receiver.borrow_and_update().clone() {
                return outcome;
            }
        }
        unreachable!("TerminalOccurrence retains its completion sender")
    }

    fn report_failure_once(&self, logger: Option<&crate::logger::Logger>) {
        let Some(Err(failure)) = self.cleanup_done.borrow().clone() else {
            return;
        };
        if !self.failure_reported.swap(true, Ordering::AcqRel) {
            #[cfg(test)]
            self.failure_reports.fetch_add(1, Ordering::Relaxed);
            crate::effect::report_cleanup_failure(logger, &failure);
        }
    }

    async fn remove_and_execute(
        self: &Arc<Self>,
        provider: &Arc<Fiber>,
    ) -> Result<bool, Arc<crate::effect::EffectFailure>> {
        let token = self.take_token().await;
        let mut won = false;
        if let Some(token) = token {
            let completion = self.clone();
            let replacement = crate::effect::normalized_async_cleanup(move || async move {
                let _ = completion.wait_cleaned().await;
            });
            match provider.replace_disposable(token, replacement) {
                Ok(cleanup) => {
                    won = true;
                    self.replacement_armed.store(true, Ordering::Release);
                    let owner = provider.clone();
                    let completed = self.clone();
                    let logger = provider.fiber_ctx().map(|ctx| ctx.logger());
                    crate::effect::detach_cleanup(async move {
                        if let Some(failure) =
                            crate::effect::execute_cleanup(cleanup).await.finish().await
                        {
                            completed.mark_failed(failure);
                        }
                        completed.report_failure_once(logger.as_ref());
                        #[cfg(test)]
                        let journal_hook = { completed.before_journal_released.lock().clone() };
                        #[cfg(test)]
                        if let Some(hook) = journal_hook {
                            hook.reached.notify_one();
                            hook.proceed.notified().await;
                        }
                        if let Some(replacement) = owner.remove_disposable(token) {
                            let failure = crate::effect::execute_cleanup(replacement)
                                .await
                                .finish()
                                .await;
                            debug_assert!(failure.is_none());
                        }
                        completed.mark_journal_released();
                        let _ = completed.wait_cleaned().await;
                    });
                }
                Err(_replacement) => {}
            }
        }
        let outcome = self.wait_cleaned().await;
        Self::wait_true(&self.journal_released).await;
        self.report_failure_once(provider.fiber_ctx().map(|ctx| ctx.logger()).as_ref());
        outcome.map(|()| won)
    }
}

/// Read-only receipt for one Core terminal barrier.
///
/// A receipt carries no occurrence identity and exposes no lifecycle control.
/// Keeping it alive cannot keep a capability, operation, or Fiber alive.
#[derive(Clone)]
pub struct PortableTerminalReceipt {
    terminal: Arc<TerminalOccurrence>,
}

/// Identity of the lifecycle contender that won one portable terminal claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortableTerminalClaim {
    /// Bilateral lifecycle admission was refused before an operation existed.
    AdmissionRefused,
    /// Provider-generation teardown claimed the occurrence.
    ProviderDisposal,
    /// The caller explicitly cancelled or dropped its operation.
    CallerCancellation,
    /// The provider returned and its result was consumed normally.
    Completed,
}

/// Retained Core result for all contenders of one terminal barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortableTerminalOutcome {
    /// The sole winning contender.
    pub winner: PortableTerminalClaim,
    /// Number of contenders that joined this exact terminal occurrence.
    pub contenders: usize,
}

impl PortableTerminalReceipt {
    /// Whether cleanup and release of the exact provider journal entry have completed.
    pub fn is_complete(&self) -> bool {
        self.terminal.barrier_done.borrow().is_some()
    }

    /// Wait until Core has published the exact terminal cleanup outcome.
    pub async fn wait(self) -> Result<(), PortableCapabilityError> {
        self.terminal
            .wait_barrier()
            .await
            .map_err(|failure| PortableCapabilityError::Cleanup { failure })
    }

    /// Wait for cleanup and return the retained authoritative claim outcome.
    pub async fn wait_outcome(self) -> Result<PortableTerminalOutcome, PortableCapabilityError> {
        self.terminal
            .wait_barrier()
            .await
            .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
        Ok(self.terminal.terminal_outcome())
    }
}

impl PortableCapabilityOccurrence {
    async fn close(&self) {
        let children = {
            let mut state = self.state.lock();
            if !state.open {
                None
            } else {
                state.open = false;
                Some((
                    std::mem::take(&mut state.operations),
                    std::mem::take(&mut state.streams),
                ))
            }
        };
        let Some((operations, streams)) = children else {
            let _ = self.terminal.wait_cleaned().await;
            return;
        };
        debug_assert!(
            self.terminal
                .claim_finalizer_as(PortableTerminalClaim::ProviderDisposal)
        );
        let mut failure = None;
        for (_, stream) in streams {
            if let Err(error) = stream.cancel_occurrence().await {
                failure.get_or_insert(error);
            }
        }
        for (_, operation) in operations {
            if let Err(error) = operation
                .cancel_occurrence(PortableTerminalClaim::ProviderDisposal)
                .await
            {
                failure.get_or_insert(error);
            }
        }
        self.terminal.before_mark_cleaned().await;
        let terminal_failure = self.terminal.cleanup_phase().await;
        if let Some(ledger) = self.ledger.upgrade() {
            ledger.update(|state| state.resources -= 1);
        }
        if let Some(failure) = terminal_failure {
            self.terminal.mark_failed(failure);
        } else if let Some(failure) = failure {
            self.terminal.mark_propagated_failure(failure);
        } else {
            self.terminal.mark_cleaned_now();
        }
    }

    fn remove_operation(&self, child: u64) {
        self.state.lock().operations.remove(&child);
    }

    fn remove_stream(&self, child: u64) {
        self.state.lock().streams.remove(&child);
    }

    fn validate_owner(&self, claim: u64) -> Result<(), PortableCapabilityError> {
        let state = self.state.lock();
        if !state.open || state.owner_claim != claim {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        Ok(())
    }
}

/// Move-only owner claim for one exact Core capability occurrence.
pub struct PortableCapabilityOwned {
    occurrence: Arc<PortableCapabilityOccurrence>,
    claim: u64,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
    owner_token: crate::effect::DisposableToken,
}

impl std::fmt::Debug for PortableCapabilityOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortableCapabilityOwned")
            .field("occurrence", &self.occurrence.id)
            .finish_non_exhaustive()
    }
}

fn owner_cleanup(occurrence: &Arc<PortableCapabilityOccurrence>) -> crate::effect::Cleanup {
    let occurrence = Arc::downgrade(occurrence);
    crate::effect::normalized_async_cleanup(move || async move {
        let Some(occurrence) = occurrence.upgrade() else {
            return;
        };
        let Some(provider) = occurrence.provider.upgrade() else {
            let _ = occurrence.terminal.wait_cleaned().await;
            return;
        };
        let _ = occurrence.terminal.remove_and_execute(&provider).await;
    })
}

impl PortableCapabilityOwned {
    /// Observe the single Core-owned terminal outcome without retaining authority.
    pub fn completion_receipt(&self) -> PortableTerminalReceipt {
        PortableTerminalReceipt {
            terminal: self.occurrence.terminal.clone(),
        }
    }
    /// Correlation-only occurrence identity.
    pub fn occurrence(&self) -> PortableCapabilityOccurrenceId {
        self.occurrence.id
    }
    /// Exact generated capability contract.
    pub fn contract(&self) -> &PortableContract {
        &self.occurrence.contract
    }

    fn owner_parts(&self) -> Result<(Arc<Fiber>, GenerationId), PortableCapabilityError> {
        let owner = self
            .owner
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOwnerGeneration)?;
        if !owner.admits_generation(&self.owner_generation) {
            return Err(PortableCapabilityError::StaleOwnerGeneration);
        }
        Ok((owner, self.owner_generation.clone()))
    }

    /// Move this claim into one non-cloneable transfer envelope.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the original move-only owner inline."
    )]
    pub fn into_envelope(
        mut self,
        value: ValuePacket,
    ) -> Result<PortableCapabilityEnvelope, PortableCapabilityIntoEnvelopeFailure> {
        if let Err(error) = self.rotate_for_envelope() {
            return Err(PortableCapabilityIntoEnvelopeFailure { error, owner: self });
        }
        Ok(PortableCapabilityEnvelope {
            value,
            claims: vec![self],
        })
    }

    fn rotate_for_envelope(&mut self) -> Result<(), PortableCapabilityError> {
        {
            let mut state = self.occurrence.state.lock();
            if !state.open || state.owner_claim != self.claim {
                return Err(PortableCapabilityError::StaleOccurrence);
            }
            let next = state
                .owner_claim
                .checked_add(1)
                .ok_or(PortableCapabilityError::TransferExhausted)?;
            state.owner_claim = next;
            self.claim = next;
        }
        Ok(())
    }

    /// Stage this owner for an exact cross-executor transfer.
    ///
    /// Staging consumes the adapter's source representation but does not
    /// rotate Core's owner claim. The destination must reserve its opaque
    /// representation before calling [`PortableCapabilityTransfer::commit`].
    /// A refused destination can return the unchanged owner with
    /// [`PortableCapabilityTransfer::rollback`].
    pub fn stage_transfer(self, value: ValuePacket) -> PortableCapabilityTransfer {
        PortableCapabilityTransfer {
            value,
            owner: Some(self),
        }
    }

    /// Stage a non-owning claim for one destination call. The owner and its
    /// cleanup obligation remain unchanged; admission revalidates this exact
    /// claim together with every transfer before callback work.
    pub fn stage_borrow(&self) -> PortableCapabilityBorrowClaim {
        PortableCapabilityBorrowClaim {
            occurrence: self.occurrence.clone(),
            claim: self.claim,
            owner: self.owner.clone(),
            owner_generation: self.owner_generation.clone(),
        }
    }

    /// Explicitly release this occurrence before provider teardown.
    pub async fn release(self) -> Result<(), PortableCapabilityError> {
        let owner = self.owner_parts()?.0;
        let occurrence_open = {
            let state = self.occurrence.state.lock();
            if state.owner_claim != self.claim {
                return Err(PortableCapabilityError::StaleOccurrence);
            }
            state.open
        };
        if !occurrence_open {
            self.occurrence
                .terminal
                .wait_barrier()
                .await
                .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        let Some(provider) = self.occurrence.provider.upgrade() else {
            self.occurrence
                .terminal
                .wait_barrier()
                .await
                .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
            return Err(PortableCapabilityError::StaleOccurrence);
        };
        if !provider.admits_generation(&self.occurrence.provider_generation)
            || !self.occurrence.state.lock().open
        {
            self.occurrence
                .terminal
                .wait_barrier()
                .await
                .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        let owner_domain = owner
            .portable_execution_domain(&self.owner_generation)
            .map_err(|_| PortableCapabilityError::StaleOwnerGeneration)?
            .ok_or(PortableCapabilityError::ExecutionDomainUnbound)?;
        #[cfg(test)]
        let release_hook = { self.occurrence.before_release_admission.lock().clone() };
        #[cfg(test)]
        if let Some(hook) = release_hook {
            hook.reached.notify_one();
            hook.proceed.notified().await;
        }
        let mut admission = CapabilityReleaseAdmission {
            occurrence: &self.occurrence,
            claim: self.claim,
            owner_domain: &owner_domain,
            reentry: false,
        };
        let owner_cleanup = match crate::gated::claim_gated_bilateral_generation(
            &owner,
            &self.owner_generation,
            &provider,
            &self.occurrence.provider_generation,
            self.owner_token,
            &mut admission,
        ) {
            Ok(cleanup) => cleanup,
            Err(crate::gated::BilateralGatedError::ConsumerInactive) => {
                if Arc::ptr_eq(&owner, &provider) {
                    self.occurrence
                        .terminal
                        .wait_barrier()
                        .await
                        .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
                    return Err(PortableCapabilityError::StaleOccurrence);
                }
                #[cfg(test)]
                let classification_hook = {
                    self.occurrence
                        .after_release_consumer_inactive
                        .lock()
                        .clone()
                };
                #[cfg(test)]
                if let Some(hook) = classification_hook {
                    hook.reached.notify_one();
                    hook.proceed.notified().await;
                }
                return Err(PortableCapabilityError::StaleOwnerGeneration);
            }
            Err(crate::gated::BilateralGatedError::ProviderInactive) => {
                self.occurrence
                    .terminal
                    .wait_barrier()
                    .await
                    .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
                return Err(PortableCapabilityError::StaleOccurrence);
            }
            Err(crate::gated::BilateralGatedError::PublishRefused) if admission.reentry => {
                return Err(PortableCapabilityError::ExecutionDomainReentryUnsupported);
            }
            Err(crate::gated::BilateralGatedError::PublishRefused) => {
                self.occurrence
                    .terminal
                    .wait_barrier()
                    .await
                    .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
                return Err(PortableCapabilityError::StaleOccurrence);
            }
        };
        drop(owner_cleanup);
        let won = self
            .occurrence
            .terminal
            .remove_and_execute(&provider)
            .await
            .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
        if won {
            Ok(())
        } else {
            Err(PortableCapabilityError::StaleOccurrence)
        }
    }

    /// Borrow the occurrence for one exact consumer generation.
    pub fn borrow(
        &self,
        consumer: &ForeignContextCapability,
    ) -> Result<PortableCapabilityRef, PortableCapabilityError> {
        self.owner_parts()?;
        self.occurrence.validate_owner(self.claim)?;
        let (fiber, generation) = consumer
            .generation_parts()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        let root = consumer
            .semantic_context()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?
            .0
            .root;
        let ledger = self
            .occurrence
            .ledger
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        if !Arc::ptr_eq(&root.capabilities, &ledger) {
            return Err(PortableCapabilityError::ForeignRuntime);
        }
        let consumer_domain =
            consumer
                .portable_execution_domain()
                .map_err(|error| match error {
                    crate::service::PortableServiceError::ExecutionDomainUnbound => {
                        PortableCapabilityError::ExecutionDomainUnbound
                    }
                    _ => PortableCapabilityError::StaleGeneration,
                })?;
        Ok(PortableCapabilityRef {
            occurrence: self.occurrence.clone(),
            consumer: Arc::downgrade(&fiber),
            consumer_generation: generation,
            consumer_domain,
            #[cfg(test)]
            before_admission: None,
            #[cfg(test)]
            before_stream_admission: None,
        })
    }
}

struct CapabilityReleaseAdmission<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    claim: u64,
    owner_domain: &'a crate::service::PortableExecutionDomain,
    reentry: bool,
}

impl crate::gated::PublishStep for CapabilityReleaseAdmission<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let state = self.occurrence.state.lock();
        if !state.open || state.owner_claim != self.claim {
            return Err(crate::gated::PublishRefused);
        }
        if !self.occurrence.provider_domain.admits(self.owner_domain) {
            self.reentry = true;
            return Err(crate::gated::PublishRefused);
        }
        Ok(())
    }
}

/// Refused initial envelope conversion with the exact owner intact.
pub struct PortableCapabilityIntoEnvelopeFailure {
    error: PortableCapabilityError,
    owner: PortableCapabilityOwned,
}

impl std::fmt::Debug for PortableCapabilityIntoEnvelopeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortableCapabilityIntoEnvelopeFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl PortableCapabilityIntoEnvelopeFailure {
    /// Exact refusal classification.
    pub fn error(&self) -> &PortableCapabilityError {
        &self.error
    }
    /// Recover the unrotated owner claim.
    pub fn into_parts(self) -> (PortableCapabilityError, PortableCapabilityOwned) {
        (self.error, self.owner)
    }
}

/// One move-only transfer staged between two executor-local representations.
///
/// The value graph carries no authority. Core rotates the owner claim only at
/// the exact destination-generation commit boundary.
pub struct PortableCapabilityTransfer {
    value: ValuePacket,
    owner: Option<PortableCapabilityOwned>,
}

impl std::fmt::Debug for PortableCapabilityTransfer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortableCapabilityTransfer")
            .field(
                "occurrence",
                &self.owner.as_ref().map(|owner| owner.occurrence.id),
            )
            .finish_non_exhaustive()
    }
}

/// A refused transfer together with the still-valid staged owner.
pub struct PortableCapabilityTransferFailure {
    error: PortableCapabilityError,
    transfer: PortableCapabilityTransfer,
}

impl PortableCapabilityTransferFailure {
    /// The exact Core refusal classification.
    pub fn error(&self) -> &PortableCapabilityError {
        &self.error
    }

    /// Recover the refusal and the unchanged staged transfer.
    pub fn into_parts(self) -> (PortableCapabilityError, PortableCapabilityTransfer) {
        (self.error, self.transfer)
    }
}

impl PortableCapabilityTransfer {
    /// Obtain a read-only cleanup receipt before this staged value is dropped.
    pub fn completion_receipt(&self) -> PortableTerminalReceipt {
        PortableTerminalReceipt {
            terminal: self
                .owner
                .as_ref()
                .expect("staged transfer retains its owner")
                .occurrence
                .terminal
                .clone(),
        }
    }
    fn refused(self, error: PortableCapabilityError) -> PortableCapabilityTransferFailure {
        PortableCapabilityTransferFailure {
            error,
            transfer: self,
        }
    }

    /// Restore the staged source representation without changing Core truth.
    pub fn rollback(mut self) -> (ValuePacket, PortableCapabilityOwned) {
        let owner = self
            .owner
            .take()
            .expect("staged transfer retains its owner");
        (self.value.clone(), owner)
    }

    /// Commit this transfer into one exact destination generation.
    ///
    /// Generated adapters reserve the destination representation first, call
    /// this operation, and publish that representation only after success.
    /// Every failure returns the unchanged transfer for source rollback.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the original transfer inline for source rollback."
    )]
    pub fn commit(
        mut self,
        destination: &ForeignContextCapability,
        contract: &PortableContract,
    ) -> Result<(ValuePacket, PortableCapabilityOwned), PortableCapabilityTransferFailure> {
        if let Err(error) = self.value.validate() {
            return Err(self.refused(PortableCapabilityError::InvalidPacket(error)));
        }
        let owner = self
            .owner
            .as_ref()
            .expect("staged transfer retains its owner");
        if owner.contract() != contract {
            return Err(self.refused(PortableCapabilityError::ContractMismatch));
        }
        let (destination_fiber, destination_generation) = match destination.generation_parts() {
            Ok(parts) => parts,
            Err(_) => {
                return Err(self.refused(PortableCapabilityError::StaleDestinationGeneration));
            }
        };
        let consumer_root = match destination.semantic_context() {
            Ok((context, _)) => context.root,
            Err(_) => {
                return Err(self.refused(PortableCapabilityError::StaleDestinationGeneration));
            }
        };
        let Some(ledger) = owner.occurrence.ledger.upgrade() else {
            return Err(self.refused(PortableCapabilityError::StaleOccurrence));
        };
        if !Arc::ptr_eq(&consumer_root.capabilities, &ledger) {
            return Err(self.refused(PortableCapabilityError::ForeignRuntime));
        }
        let Some(provider) = owner.occurrence.provider.upgrade() else {
            return Err(self.refused(PortableCapabilityError::StaleOccurrence));
        };
        let Some(source) = owner.owner.upgrade() else {
            return Err(self.refused(PortableCapabilityError::StaleOwnerGeneration));
        };

        struct TransferCommit<'a> {
            occurrence: &'a Arc<PortableCapabilityOccurrence>,
            claim: u64,
            next: Option<u64>,
            refused: Option<PortableCapabilityError>,
        }
        impl crate::gated::PublishStep for TransferCommit<'_> {
            fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
                let mut state = self.occurrence.state.lock();
                if !state.open || state.owner_claim != self.claim {
                    self.refused = Some(PortableCapabilityError::StaleOccurrence);
                    return Err(crate::gated::PublishRefused);
                }
                let Some(next) = state.owner_claim.checked_add(1) else {
                    self.refused = Some(PortableCapabilityError::TransferExhausted);
                    return Err(crate::gated::PublishRefused);
                };
                state.owner_claim = next;
                self.next = Some(next);
                Ok(())
            }
        }

        let mut step = TransferCommit {
            occurrence: &owner.occurrence,
            claim: owner.claim,
            next: None,
            refused: None,
        };
        let moved = crate::gated::transfer_gated_trilateral_generation(
            crate::gated::ExactGeneration {
                fiber: &source,
                generation: &owner.owner_generation,
            },
            owner.owner_token,
            crate::gated::ExactGeneration {
                fiber: &destination_fiber,
                generation: &destination_generation,
            },
            crate::gated::ExactGeneration {
                fiber: &provider,
                generation: &owner.occurrence.provider_generation,
            },
            &mut step,
        );
        let destination_token = match moved {
            Ok(token) => token,
            Err(error) => {
                let error = step.refused.unwrap_or(match error {
                    crate::gated::TransferGatedError::SourceInactive
                    | crate::gated::TransferGatedError::SourceObligationLost => {
                        PortableCapabilityError::StaleOwnerGeneration
                    }
                    crate::gated::TransferGatedError::DestinationInactive => {
                        PortableCapabilityError::StaleDestinationGeneration
                    }
                    crate::gated::TransferGatedError::ProviderInactive => {
                        PortableCapabilityError::StaleOccurrence
                    }
                    crate::gated::TransferGatedError::PublishRefused => {
                        PortableCapabilityError::StaleOccurrence
                    }
                });
                return Err(self.refused(error));
            }
        };
        let next_claim = step
            .next
            .expect("successful transfer commit rotates the owner claim");
        drop(step);
        let mut owner = self
            .owner
            .take()
            .expect("staged transfer retains its owner");
        owner.claim = next_claim;
        owner.owner = Arc::downgrade(&destination_fiber);
        owner.owner_generation = destination_generation;
        owner.owner_token = destination_token;
        Ok((self.value.clone(), owner))
    }
}

impl Drop for PortableCapabilityTransfer {
    fn drop(&mut self) {
        let Some(owner) = self.owner.take() else {
            return;
        };
        crate::effect::spawn_completion(async move {
            let _ = owner.release().await;
        });
    }
}

/// One move-only staged borrow for a portable call.
pub struct PortableCapabilityBorrowClaim {
    occurrence: Arc<PortableCapabilityOccurrence>,
    claim: u64,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

/// A non-cloneable call value plus explicit authority claims. Authority is
/// never encoded in the packet graph or an adapter-local integer.
pub struct PortableCallEnvelope {
    value: ValuePacket,
    transfers: Vec<PortableCapabilityTransfer>,
    borrows: Vec<PortableCapabilityBorrowClaim>,
    stream_senders: Vec<PortableStreamSenderTransfer>,
    stream_receivers: Vec<PortableStreamReceiverTransfer>,
}

/// Move-only pre-commit recovery returned by a refused portable call.
///
/// Consuming this value exposes the original packet and ordered claims so a
/// generated adapter can roll staged transfers back into the exact source
/// representations. Dropping it instead preserves the envelope's ordinary
/// drop-means-release behavior.
pub struct PortableCallRecovery {
    envelope: PortableCallEnvelope,
}

impl PortableCallRecovery {
    pub(crate) fn new(envelope: PortableCallEnvelope) -> Self {
        Self { envelope }
    }

    /// Original validated packet carried by the refused call.
    pub fn value(&self) -> &ValuePacket {
        self.envelope.value()
    }

    /// Consume the recovery into the packet and claims in attachment order.
    #[allow(
        clippy::result_large_err,
        reason = "The recovery retains its stream claims when this projection refuses it."
    )]
    pub fn into_parts(
        self,
    ) -> Result<
        (
            ValuePacket,
            Vec<PortableCapabilityTransfer>,
            Vec<PortableCapabilityBorrowClaim>,
        ),
        Self,
    > {
        if !self.envelope.stream_senders.is_empty() || !self.envelope.stream_receivers.is_empty() {
            return Err(self);
        }
        let PortableCallEnvelope {
            value,
            transfers,
            borrows,
            stream_senders: _,
            stream_receivers: _,
        } = self.envelope;
        Ok((value, transfers, borrows))
    }

    /// Consume recovery including stream-half claims in attachment order.
    pub fn into_all_parts(
        self,
    ) -> (
        ValuePacket,
        Vec<PortableCapabilityTransfer>,
        Vec<PortableCapabilityBorrowClaim>,
        Vec<PortableStreamSenderTransfer>,
        Vec<PortableStreamReceiverTransfer>,
    ) {
        let PortableCallEnvelope {
            value,
            transfers,
            borrows,
            stream_senders,
            stream_receivers,
        } = self.envelope;
        (value, transfers, borrows, stream_senders, stream_receivers)
    }
}

impl PortableCallEnvelope {
    /// Create a value-only call envelope.
    pub fn new(value: ValuePacket) -> Self {
        Self {
            value,
            transfers: Vec::new(),
            borrows: Vec::new(),
            stream_senders: Vec::new(),
            stream_receivers: Vec::new(),
        }
    }

    /// Attach one unique owned-transfer claim, returning both values on refusal.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns both move-only inputs inline."
    )]
    pub fn attach_transfer(
        mut self,
        transfer: PortableCapabilityTransfer,
    ) -> Result<Self, (Self, PortableCapabilityTransfer)> {
        let occurrence = transfer
            .owner
            .as_ref()
            .expect("staged transfer retains owner")
            .occurrence
            .id;
        if self.contains(occurrence) {
            return Err((self, transfer));
        }
        self.transfers.push(transfer);
        Ok(self)
    }

    /// Attach one unique borrow claim, returning both values on refusal.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns both move-only inputs inline."
    )]
    pub fn attach_borrow(
        mut self,
        borrow: PortableCapabilityBorrowClaim,
    ) -> Result<Self, (Self, PortableCapabilityBorrowClaim)> {
        if self.contains(borrow.occurrence.id) {
            return Err((self, borrow));
        }
        self.borrows.push(borrow);
        Ok(self)
    }

    /// Attach one move-only stream sender half.
    pub fn attach_stream_sender(mut self, sender: PortableStreamSenderTransfer) -> Self {
        self.stream_senders.push(sender);
        self
    }

    /// Attach one move-only stream receiver half.
    pub fn attach_stream_receiver(mut self, receiver: PortableStreamReceiverTransfer) -> Self {
        self.stream_receivers.push(receiver);
        self
    }

    /// Validated portable value graph carried by this call.
    pub fn value(&self) -> &ValuePacket {
        &self.value
    }
    /// Number of staged owned transfers.
    pub fn transfer_count(&self) -> usize {
        self.transfers.len()
    }
    /// Number of staged borrows.
    pub fn borrow_count(&self) -> usize {
        self.borrows.len()
    }
    /// Number of staged stream sender halves.
    pub fn stream_sender_count(&self) -> usize {
        self.stream_senders.len()
    }
    /// Number of staged stream receiver halves.
    pub fn stream_receiver_count(&self) -> usize {
        self.stream_receivers.len()
    }

    /// Exact generated contracts for owned transfers, in call order.
    pub fn transfer_contracts(&self) -> Vec<&PortableContract> {
        self.transfers
            .iter()
            .map(|transfer| transfer.owner.as_ref().unwrap().contract())
            .collect()
    }

    /// Correlation-only identities for staged transfers, in call order.
    pub fn transfer_occurrences(&self) -> Vec<PortableCapabilityOccurrenceId> {
        self.transfers
            .iter()
            .map(|transfer| transfer.owner.as_ref().unwrap().occurrence.id)
            .collect()
    }

    /// Exact generated contracts for borrows, in call order.
    pub fn borrow_contracts(&self) -> Vec<&PortableContract> {
        self.borrows
            .iter()
            .map(|borrow| &borrow.occurrence.contract)
            .collect()
    }

    fn contains(&self, occurrence: PortableCapabilityOccurrenceId) -> bool {
        self.transfers.iter().any(|transfer| {
            transfer
                .owner
                .as_ref()
                .is_some_and(|owner| owner.occurrence.id == occurrence)
        }) || self
            .borrows
            .iter()
            .any(|borrow| borrow.occurrence.id == occurrence)
    }
}

/// Destination-admitted call. Generated adapters consume the owned and
/// borrowed claims directly; no clone or numeric authority exists.
pub struct PortableAdmittedCall {
    value: ValuePacket,
    owned: Vec<PortableCapabilityOwned>,
    borrowed: Vec<PortableCapabilityRef>,
    stream_senders: Vec<PortableStreamSender>,
    stream_receivers: Vec<PortableStreamReceiver>,
}

impl PortableAdmittedCall {
    /// Validated request packet.
    pub fn value(&self) -> &ValuePacket {
        &self.value
    }
    /// Consume the call into its packet and destination-owned claims.
    #[allow(
        clippy::result_large_err,
        reason = "The admitted call retains its stream halves when this projection refuses it."
    )]
    pub fn into_parts(
        self,
    ) -> Result<
        (
            ValuePacket,
            Vec<PortableCapabilityOwned>,
            Vec<PortableCapabilityRef>,
        ),
        Self,
    > {
        if !self.stream_senders.is_empty() || !self.stream_receivers.is_empty() {
            return Err(self);
        }
        Ok((self.value, self.owned, self.borrowed))
    }

    /// Consume a call including admitted stream halves.
    pub fn into_all_parts(
        self,
    ) -> (
        ValuePacket,
        Vec<PortableCapabilityOwned>,
        Vec<PortableCapabilityRef>,
        Vec<PortableStreamSender>,
        Vec<PortableStreamReceiver>,
    ) {
        (
            self.value,
            self.owned,
            self.borrowed,
            self.stream_senders,
            self.stream_receivers,
        )
    }
}

pub(crate) struct PreparedPortableCall {
    envelope: PortableCallEnvelope,
    destination: Arc<Fiber>,
    destination_generation: GenerationId,
    destination_domain: crate::service::PortableExecutionDomain,
    sources: Vec<Arc<Fiber>>,
    providers: Vec<Arc<Fiber>>,
    borrow_owners: Vec<Arc<Fiber>>,
    borrow_providers: Vec<Arc<Fiber>>,
    rotated: Mutex<Vec<u64>>,
    stream_sender_sources: Vec<Arc<Fiber>>,
    stream_sender_providers: Vec<Arc<Fiber>>,
    stream_receiver_sources: Vec<Arc<Fiber>>,
    stream_receiver_providers: Vec<Arc<Fiber>>,
    rotated_stream_senders: Mutex<Vec<u64>>,
    rotated_stream_receivers: Mutex<Vec<u64>>,
}

impl PreparedPortableCall {
    #[allow(
        clippy::result_large_err,
        reason = "Admission preparation returns the intact envelope for rollback."
    )]
    pub(crate) fn prepare(
        envelope: PortableCallEnvelope,
        destination: Arc<Fiber>,
        destination_generation: GenerationId,
        destination_ledger: &Arc<PortableCapabilityLedger>,
    ) -> Result<Self, PortableCallEnvelope> {
        if envelope.value.validate().is_err() {
            return Err(envelope);
        }
        let destination_domain =
            match destination.portable_execution_domain(&destination_generation) {
                Ok(Some(domain)) => domain,
                _ => return Err(envelope),
            };
        let mut sources = Vec::with_capacity(envelope.transfers.len());
        let mut providers = Vec::with_capacity(envelope.transfers.len());
        for transfer in &envelope.transfers {
            let owner = transfer
                .owner
                .as_ref()
                .expect("staged transfer retains owner");
            let Some(source) = owner.owner.upgrade() else {
                return Err(envelope);
            };
            let Some(provider) = owner.occurrence.provider.upgrade() else {
                return Err(envelope);
            };
            if !owner
                .occurrence
                .ledger
                .upgrade()
                .is_some_and(|ledger| Arc::ptr_eq(&ledger, destination_ledger))
            {
                return Err(envelope);
            }
            sources.push(source);
            providers.push(provider);
        }
        let mut borrow_owners = Vec::with_capacity(envelope.borrows.len());
        let mut borrow_providers = Vec::with_capacity(envelope.borrows.len());
        for borrow in &envelope.borrows {
            let Some(owner) = borrow.owner.upgrade() else {
                return Err(envelope);
            };
            let Some(provider) = borrow.occurrence.provider.upgrade() else {
                return Err(envelope);
            };
            if !owner.admits_generation(&borrow.owner_generation)
                || !borrow
                    .occurrence
                    .ledger
                    .upgrade()
                    .is_some_and(|ledger| Arc::ptr_eq(&ledger, destination_ledger))
            {
                return Err(envelope);
            }
            borrow_owners.push(owner);
            borrow_providers.push(provider);
        }
        let prepare_sender = |transfer: &PortableStreamSenderTransfer| {
            let sender = transfer.sender.as_ref()?;
            if !sender
                .state
                .ledger
                .upgrade()
                .is_some_and(|ledger| Arc::ptr_eq(&ledger, destination_ledger))
            {
                return None;
            }
            Some((sender.owner.upgrade()?, sender.state.provider.upgrade()?))
        };
        let mut stream_sender_sources = Vec::with_capacity(envelope.stream_senders.len());
        let mut stream_sender_providers = Vec::with_capacity(envelope.stream_senders.len());
        for transfer in &envelope.stream_senders {
            let Some((source, provider)) = prepare_sender(transfer) else {
                return Err(envelope);
            };
            stream_sender_sources.push(source);
            stream_sender_providers.push(provider);
        }
        let prepare_receiver = |transfer: &PortableStreamReceiverTransfer| {
            let receiver = transfer.receiver.as_ref()?;
            if !receiver
                .state
                .ledger
                .upgrade()
                .is_some_and(|ledger| Arc::ptr_eq(&ledger, destination_ledger))
            {
                return None;
            }
            Some((
                receiver.owner.upgrade()?,
                receiver.state.provider.upgrade()?,
            ))
        };
        let mut stream_receiver_sources = Vec::with_capacity(envelope.stream_receivers.len());
        let mut stream_receiver_providers = Vec::with_capacity(envelope.stream_receivers.len());
        for transfer in &envelope.stream_receivers {
            let Some((source, provider)) = prepare_receiver(transfer) else {
                return Err(envelope);
            };
            stream_receiver_sources.push(source);
            stream_receiver_providers.push(provider);
        }
        Ok(Self {
            envelope,
            destination,
            destination_generation,
            destination_domain,
            sources,
            providers,
            borrow_owners,
            borrow_providers,
            rotated: Mutex::new(Vec::new()),
            stream_sender_sources,
            stream_sender_providers,
            stream_receiver_sources,
            stream_receiver_providers,
            rotated_stream_senders: Mutex::new(Vec::new()),
            rotated_stream_receivers: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn observers(&self) -> Vec<crate::gated::ExactGeneration<'_>> {
        let mut observers = Vec::with_capacity(
            self.envelope.borrows.len() * 2
                + self.envelope.stream_senders.len() * 2
                + self.envelope.stream_receivers.len() * 2,
        );
        for (index, borrow) in self.envelope.borrows.iter().enumerate() {
            observers.push(crate::gated::ExactGeneration {
                fiber: &self.borrow_owners[index],
                generation: &borrow.owner_generation,
            });
            observers.push(crate::gated::ExactGeneration {
                fiber: &self.borrow_providers[index],
                generation: &borrow.occurrence.provider_generation,
            });
        }
        for (index, transfer) in self.envelope.stream_senders.iter().enumerate() {
            let sender = transfer.sender.as_ref().unwrap();
            observers.push(crate::gated::ExactGeneration {
                fiber: &self.stream_sender_sources[index],
                generation: &sender.owner_generation,
            });
            observers.push(crate::gated::ExactGeneration {
                fiber: &self.stream_sender_providers[index],
                generation: &sender.state.provider_generation,
            });
        }
        for (index, transfer) in self.envelope.stream_receivers.iter().enumerate() {
            let receiver = transfer.receiver.as_ref().unwrap();
            observers.push(crate::gated::ExactGeneration {
                fiber: &self.stream_receiver_sources[index],
                generation: &receiver.owner_generation,
            });
            observers.push(crate::gated::ExactGeneration {
                fiber: &self.stream_receiver_providers[index],
                generation: &receiver.state.provider_generation,
            });
        }
        observers
    }

    pub(crate) fn transfer_sources(&self) -> Vec<crate::gated::TransferSource<'_>> {
        self.envelope
            .transfers
            .iter()
            .enumerate()
            .map(|(index, transfer)| {
                let owner = transfer
                    .owner
                    .as_ref()
                    .expect("staged transfer retains owner");
                crate::gated::TransferSource {
                    owner: crate::gated::ExactGeneration {
                        fiber: &self.sources[index],
                        generation: &owner.owner_generation,
                    },
                    token: owner.owner_token,
                    provider: crate::gated::ExactGeneration {
                        fiber: &self.providers[index],
                        generation: &owner.occurrence.provider_generation,
                    },
                }
            })
            .collect()
    }

    pub(crate) fn publish_claims(&self) -> Result<(), crate::gated::PublishRefused> {
        let mut occurrences: Vec<_> = self
            .envelope
            .transfers
            .iter()
            .map(|transfer| transfer.owner.as_ref().unwrap().occurrence.clone())
            .collect();
        occurrences.extend(
            self.envelope
                .borrows
                .iter()
                .map(|borrow| borrow.occurrence.clone()),
        );
        occurrences.extend(self.envelope.stream_senders.iter().filter_map(|transfer| {
            transfer
                .sender
                .as_ref()
                .and_then(|sender| sender.state.occurrence.upgrade())
        }));
        occurrences.extend(
            self.envelope
                .stream_receivers
                .iter()
                .filter_map(|transfer| {
                    transfer
                        .receiver
                        .as_ref()
                        .and_then(|receiver| receiver.state.occurrence.upgrade())
                }),
        );
        occurrences.sort_by_key(Arc::as_ptr);
        occurrences.dedup_by(|left, right| Arc::ptr_eq(left, right));
        let mut states: Vec<_> = occurrences
            .iter()
            .map(|occurrence| occurrence.state.lock())
            .collect();
        let mut rotated = self.rotated.lock();
        rotated.clear();
        for transfer in &self.envelope.transfers {
            let owner = transfer.owner.as_ref().unwrap();
            let index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &owner.occurrence))
                .unwrap();
            let state = &states[index];
            if !state.open || state.owner_claim != owner.claim {
                return Err(crate::gated::PublishRefused);
            }
            rotated.push(
                state
                    .owner_claim
                    .checked_add(1)
                    .ok_or(crate::gated::PublishRefused)?,
            );
        }
        for borrow in &self.envelope.borrows {
            let index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &borrow.occurrence))
                .unwrap();
            let state = &states[index];
            if !state.open
                || state.owner_claim != borrow.claim
                || !borrow.owner.upgrade().is_some_and(|owner| {
                    owner.admits_generation_while_gated(&borrow.owner_generation)
                })
            {
                return Err(crate::gated::PublishRefused);
            }
        }
        let mut sender_rotated = self.rotated_stream_senders.lock();
        sender_rotated.clear();
        for transfer in &self.envelope.stream_senders {
            let sender = transfer.sender.as_ref().unwrap();
            let Some(occurrence) = sender.state.occurrence.upgrade() else {
                return Err(crate::gated::PublishRefused);
            };
            let occurrence_index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &occurrence))
                .unwrap();
            if !states[occurrence_index].open {
                return Err(crate::gated::PublishRefused);
            }
            let halves = sender.state.halves.lock();
            if halves.sender.claim != sender.claim {
                return Err(crate::gated::PublishRefused);
            }
            let next = halves
                .sender
                .claim
                .checked_add(1)
                .ok_or(crate::gated::PublishRefused)?;
            sender_rotated.push(next);
        }
        let mut receiver_rotated = self.rotated_stream_receivers.lock();
        receiver_rotated.clear();
        for transfer in &self.envelope.stream_receivers {
            let receiver = transfer.receiver.as_ref().unwrap();
            let Some(occurrence) = receiver.state.occurrence.upgrade() else {
                return Err(crate::gated::PublishRefused);
            };
            let occurrence_index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &occurrence))
                .unwrap();
            if !states[occurrence_index].open {
                return Err(crate::gated::PublishRefused);
            }
            let halves = receiver.state.halves.lock();
            if halves.receiver.claim != receiver.claim {
                return Err(crate::gated::PublishRefused);
            }
            let next = halves
                .receiver
                .claim
                .checked_add(1)
                .ok_or(crate::gated::PublishRefused)?;
            receiver_rotated.push(next);
        }
        for (index, transfer) in self.envelope.transfers.iter().enumerate() {
            let owner = transfer.owner.as_ref().unwrap();
            let occurrence_index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &owner.occurrence))
                .unwrap();
            states[occurrence_index].owner_claim = rotated[index];
        }
        for (index, transfer) in self.envelope.stream_senders.iter().enumerate() {
            let sender = transfer.sender.as_ref().unwrap();
            let mut halves = sender.state.halves.lock();
            halves.sender.claim = sender_rotated[index];
            halves.sender.owner = Arc::downgrade(&self.destination);
            halves.sender.generation = self.destination_generation.clone();
        }
        for (index, transfer) in self.envelope.stream_receivers.iter().enumerate() {
            let receiver = transfer.receiver.as_ref().unwrap();
            let mut halves = receiver.state.halves.lock();
            halves.receiver.claim = receiver_rotated[index];
            halves.receiver.owner = Arc::downgrade(&self.destination);
            halves.receiver.generation = self.destination_generation.clone();
        }
        Ok(())
    }

    pub(crate) fn finish(
        mut self,
        tokens: Vec<crate::effect::DisposableToken>,
    ) -> PortableAdmittedCall {
        let rotated = self.rotated.lock().clone();
        let mut owned = Vec::with_capacity(self.envelope.transfers.len());
        for (index, mut transfer) in self.envelope.transfers.drain(..).enumerate() {
            let mut owner = transfer.owner.take().unwrap();
            owner.claim = rotated[index];
            owner.owner = Arc::downgrade(&self.destination);
            owner.owner_generation = self.destination_generation.clone();
            owner.owner_token = tokens[index];
            owned.push(owner);
        }
        let borrowed = self
            .envelope
            .borrows
            .drain(..)
            .map(|borrow| PortableCapabilityRef {
                occurrence: borrow.occurrence,
                consumer: Arc::downgrade(&self.destination),
                consumer_generation: self.destination_generation.clone(),
                consumer_domain: self.destination_domain.clone(),
                #[cfg(test)]
                before_admission: None,
                #[cfg(test)]
                before_stream_admission: None,
            })
            .collect();
        let sender_claims = self.rotated_stream_senders.lock().clone();
        let stream_senders = self
            .envelope
            .stream_senders
            .drain(..)
            .enumerate()
            .map(|(index, mut transfer)| {
                let mut sender = transfer.sender.take().unwrap();
                sender.claim = sender_claims[index];
                sender.owner = Arc::downgrade(&self.destination);
                sender.owner_generation = self.destination_generation.clone();
                sender
            })
            .collect();
        let receiver_claims = self.rotated_stream_receivers.lock().clone();
        let stream_receivers = self
            .envelope
            .stream_receivers
            .drain(..)
            .enumerate()
            .map(|(index, mut transfer)| {
                let mut receiver = transfer.receiver.take().unwrap();
                receiver.claim = receiver_claims[index];
                receiver.owner = Arc::downgrade(&self.destination);
                receiver.owner_generation = self.destination_generation.clone();
                receiver
            })
            .collect();
        PortableAdmittedCall {
            value: self.envelope.value,
            owned,
            borrowed,
            stream_senders,
            stream_receivers,
        }
    }

    pub(crate) fn recover(self) -> PortableCallEnvelope {
        self.envelope
    }
}

/// Non-cloneable value plus explicit owned capability-transfer claims.
pub struct PortableCapabilityEnvelope {
    value: ValuePacket,
    claims: Vec<PortableCapabilityOwned>,
}

/// Refused envelope attachment with both move-only inputs intact.
pub struct PortableCapabilityEnvelopeAttachFailure {
    error: PortableCapabilityError,
    envelope: PortableCapabilityEnvelope,
    claim: PortableCapabilityOwned,
}

impl std::fmt::Debug for PortableCapabilityEnvelopeAttachFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortableCapabilityEnvelopeAttachFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl PortableCapabilityEnvelopeAttachFailure {
    /// Exact refusal classification.
    pub fn error(&self) -> &PortableCapabilityError {
        &self.error
    }

    /// Recover both unmodified authorities.
    pub fn into_parts(
        self,
    ) -> (
        PortableCapabilityError,
        PortableCapabilityEnvelope,
        PortableCapabilityOwned,
    ) {
        (self.error, self.envelope, self.claim)
    }
}

/// Refused envelope consumption with the intact envelope.
pub struct PortableCapabilityEnvelopeTakeFailure {
    error: PortableCapabilityError,
    envelope: PortableCapabilityEnvelope,
}

impl std::fmt::Debug for PortableCapabilityEnvelopeTakeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortableCapabilityEnvelopeTakeFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl PortableCapabilityEnvelopeTakeFailure {
    /// Exact refusal classification.
    pub fn error(&self) -> &PortableCapabilityError {
        &self.error
    }

    /// Recover the unchanged move-only envelope.
    pub fn into_parts(self) -> (PortableCapabilityError, PortableCapabilityEnvelope) {
        (self.error, self.envelope)
    }
}

impl PortableCapabilityEnvelope {
    /// Recover the staged values without accepting them for callback work.
    ///
    /// This is the rollback path for generated adapters after a refused
    /// consumption attempt; it performs no authority transition.
    pub fn recover(self) -> (ValuePacket, Vec<PortableCapabilityOwned>) {
        (self.value, self.claims)
    }
    /// Attach another move-only owned claim without encoding it in the value graph.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the envelope and original owner inline."
    )]
    pub fn attach_owned(
        mut self,
        mut claim: PortableCapabilityOwned,
    ) -> Result<Self, PortableCapabilityEnvelopeAttachFailure> {
        let refused = |error, envelope, claim| PortableCapabilityEnvelopeAttachFailure {
            error,
            envelope,
            claim,
        };
        if let Err(error) = self.validate() {
            return Err(refused(error, self, claim));
        }
        if self
            .claims
            .iter()
            .any(|existing| existing.occurrence.id == claim.occurrence.id)
        {
            return Err(refused(
                PortableCapabilityError::DuplicateOwnedClaim,
                self,
                claim,
            ));
        }
        if let Err(error) = claim.owner_parts() {
            return Err(refused(error, self, claim));
        }
        if let Err(error) = claim.occurrence.validate_owner(claim.claim) {
            return Err(refused(error, self, claim));
        }
        if let Err(error) = claim.rotate_for_envelope() {
            return Err(refused(error, self, claim));
        }
        self.claims.push(claim);
        Ok(self)
    }

    /// Validate the complete value graph and every owned claim before callbacks.
    pub fn validate(&self) -> Result<(), PortableCapabilityError> {
        self.value.validate()?;
        let mut seen = HashSet::new();
        for claim in &self.claims {
            claim.owner_parts()?;
            claim.occurrence.validate_owner(claim.claim)?;
            if !seen.insert(claim.occurrence.id) {
                return Err(PortableCapabilityError::DuplicateOwnedClaim);
            }
        }
        Ok(())
    }

    /// Consume an envelope carrying exactly one claim of the requested contract.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the intact envelope to the caller."
    )]
    pub fn take_one(
        mut self,
        contract: &PortableContract,
    ) -> Result<(ValuePacket, PortableCapabilityOwned), PortableCapabilityEnvelopeTakeFailure> {
        if let Err(error) = self.validate() {
            return Err(PortableCapabilityEnvelopeTakeFailure {
                error,
                envelope: self,
            });
        }
        if self.claims.len() != 1 {
            return Err(PortableCapabilityEnvelopeTakeFailure {
                error: PortableCapabilityError::MissingOwnedClaim,
                envelope: self,
            });
        }
        if self.claims[0].contract() != contract {
            return Err(PortableCapabilityEnvelopeTakeFailure {
                error: PortableCapabilityError::ContractMismatch,
                envelope: self,
            });
        }
        let claim = self.claims.pop().expect("one checked claim");
        Ok((self.value, claim))
    }

    /// Consume all claims after exact generated contracts have been matched.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the intact envelope to the caller."
    )]
    pub fn take_all(
        mut self,
        contracts: &[PortableContract],
    ) -> Result<(ValuePacket, Vec<PortableCapabilityOwned>), PortableCapabilityEnvelopeTakeFailure>
    {
        if let Err(error) = self.validate() {
            return Err(PortableCapabilityEnvelopeTakeFailure {
                error,
                envelope: self,
            });
        }
        if self.claims.len() != contracts.len() {
            return Err(PortableCapabilityEnvelopeTakeFailure {
                error: PortableCapabilityError::MissingOwnedClaim,
                envelope: self,
            });
        }
        for (claim, contract) in self.claims.iter().zip(contracts) {
            if claim.contract() != contract {
                return Err(PortableCapabilityEnvelopeTakeFailure {
                    error: PortableCapabilityError::ContractMismatch,
                    envelope: self,
                });
            }
        }
        Ok((self.value, std::mem::take(&mut self.claims)))
    }
}

/// Generation-scoped borrow of one exact portable capability occurrence.
pub struct PortableCapabilityRef {
    occurrence: Arc<PortableCapabilityOccurrence>,
    consumer: Weak<Fiber>,
    consumer_generation: GenerationId,
    consumer_domain: crate::service::PortableExecutionDomain,
    #[cfg(test)]
    before_admission: Option<Arc<TestAdmissionHook>>,
    #[cfg(test)]
    before_stream_admission: Option<Arc<TestStreamAdmissionHook>>,
}

#[cfg(test)]
struct TestAdmissionHook {
    reached: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
}

#[cfg(test)]
struct TestStreamAdmissionHook {
    reached: std::sync::Barrier,
    proceed: std::sync::Barrier,
    terminal: Mutex<Option<Arc<TerminalOccurrence>>>,
}

#[cfg(test)]
struct TestTerminalHook {
    reached: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
}

struct PortableOperationControl {
    occurrence: Weak<PortableCapabilityOccurrence>,
    child: Mutex<Option<u64>>,
    provider: Weak<Fiber>,
    terminal: Arc<TerminalOccurrence>,
    ledger: Weak<PortableCapabilityLedger>,
}

impl PortableOperationControl {
    async fn run_cleanup(&self) {
        if !self
            .terminal
            .claim_finalizer_as(PortableTerminalClaim::ProviderDisposal)
        {
            let _ = self.terminal.wait_cleaned().await;
            return;
        }
        if let Some(task) = self.terminal.take_task().await {
            task.abort();
            crate::contained::contain_join("portable capability operation", None, task).await;
        }
        self.terminal.before_mark_cleaned().await;
        let terminal_failure = self.terminal.cleanup_phase().await;
        if let (Some(occurrence), Some(child)) = (self.occurrence.upgrade(), *self.child.lock()) {
            occurrence.remove_operation(child);
        }
        if let Some(ledger) = self.ledger.upgrade() {
            ledger.update(|state| state.operations -= 1);
        }
        if let Some(failure) = terminal_failure {
            self.terminal.mark_failed(failure);
        } else {
            self.terminal.mark_cleaned_now();
        }
    }

    async fn cancel_occurrence(
        &self,
        contender: PortableTerminalClaim,
    ) -> Result<(), Arc<crate::effect::EffectFailure>> {
        self.terminal.request_finalizer(contender);
        if let Some(provider) = self.provider.upgrade() {
            self.terminal
                .remove_and_execute(&provider)
                .await
                .map(|_| ())
        } else {
            self.terminal.wait_cleaned().await
        }
    }
}

struct PortableOperationGuard(Option<Arc<PortableOperationControl>>);

impl PortableOperationGuard {
    async fn finish(
        mut self,
        contender: PortableTerminalClaim,
    ) -> Result<(), Arc<crate::effect::EffectFailure>> {
        if let Some(control) = self.0.take() {
            control.cancel_occurrence(contender).await
        } else {
            Ok(())
        }
    }
}

/// One Core-owned portable operation after exact-generation admission.
///
/// The handle is deliberately move-only.  Await, explicit cancellation,
/// provider teardown, and dropping the handle all converge on the same
/// provider-journal occurrence; an executor may keep only an opaque local
/// representation of this value.
pub struct PortableStartedOperation {
    guard: Option<PortableOperationGuard>,
    result: Option<tokio::sync::oneshot::Receiver<Result<ValuePacket, PortableCapabilityError>>>,
}

impl std::fmt::Debug for PortableStartedOperation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortableStartedOperation")
            .finish_non_exhaustive()
    }
}

impl PortableStartedOperation {
    /// Obtain a read-only terminal receipt before dropping this handle.
    pub fn completion_receipt(&self) -> PortableTerminalReceipt {
        PortableTerminalReceipt {
            terminal: self
                .guard
                .as_ref()
                .expect("started operation retains its terminal guard")
                .0
                .as_ref()
                .expect("started operation guard retains its control")
                .terminal
                .clone(),
        }
    }
    /// Await the provider result and then cross the exact cleanup barrier.
    pub async fn await_result(mut self) -> Result<ValuePacket, PortableCapabilityError> {
        let result = self
            .result
            .take()
            .expect("started operation retains its result receiver")
            .await
            .map_err(|_| PortableCapabilityError::StaleOccurrence);
        self.finish(PortableTerminalClaim::Completed).await?;
        result?
    }

    /// Cancel this operation and wait until its exact occurrence is reclaimed.
    pub async fn cancel(mut self) -> Result<(), PortableCapabilityError> {
        self.result.take();
        self.finish(PortableTerminalClaim::CallerCancellation).await
    }

    async fn finish(
        &mut self,
        contender: PortableTerminalClaim,
    ) -> Result<(), PortableCapabilityError> {
        let Some(guard) = self.guard.take() else {
            return Ok(());
        };
        guard
            .finish(contender)
            .await
            .map_err(|failure| PortableCapabilityError::Cleanup { failure })
    }
}

impl Drop for PortableOperationGuard {
    fn drop(&mut self) {
        let Some(control) = self.0.take() else {
            return;
        };
        crate::effect::spawn_completion(async move {
            let _ = control
                .cancel_occurrence(PortableTerminalClaim::CallerCancellation)
                .await;
        });
    }
}

impl PortableCapabilityRef {
    /// Correlation-only occurrence identity.
    pub fn occurrence(&self) -> PortableCapabilityOccurrenceId {
        self.occurrence.id
    }

    /// Stage this exact generation-scoped borrow for one portable call.
    ///
    /// The returned claim carries no independent authority: call admission
    /// revalidates this consumer generation, the provider generation, and the
    /// occurrence's current owner claim atomically before callback work.
    pub fn stage_borrow(&self) -> Result<PortableCapabilityBorrowClaim, PortableCapabilityError> {
        let consumer = self
            .consumer
            .upgrade()
            .ok_or(PortableCapabilityError::StaleGeneration)?;
        if !consumer.admits_generation(&self.consumer_generation) {
            return Err(PortableCapabilityError::StaleGeneration);
        }
        let provider = self
            .occurrence
            .provider
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        if !provider.admits_generation(&self.occurrence.provider_generation) {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        let claim = {
            let state = self.occurrence.state.lock();
            if !state.open {
                return Err(PortableCapabilityError::StaleOccurrence);
            }
            state.owner_claim
        };
        Ok(PortableCapabilityBorrowClaim {
            occurrence: self.occurrence.clone(),
            claim,
            owner: Arc::downgrade(&consumer),
            owner_generation: self.consumer_generation.clone(),
        })
    }
    /// Run one provider-owned future operation through the original generation.
    pub async fn invoke(
        &self,
        request: ValuePacket,
    ) -> Result<ValuePacket, PortableCapabilityError> {
        self.start(request).await?.await_result().await
    }

    /// Run one operation with adapter-owned cleanup attached to its exact occurrence.
    pub async fn invoke_with_cleanup(
        &self,
        request: ValuePacket,
        cleanup: PortableCapabilityCleanup,
    ) -> Result<ValuePacket, PortableCapabilityError> {
        self.start_with_cleanup(request, cleanup)
            .await?
            .await_result()
            .await
    }

    /// Admit and start one operation without awaiting its result.
    pub async fn start(
        &self,
        request: ValuePacket,
    ) -> Result<PortableStartedOperation, PortableCapabilityError> {
        self.start_inner(request, None).await
    }

    /// Admit and start one operation with exact adapter cleanup attached.
    pub async fn start_with_cleanup(
        &self,
        request: ValuePacket,
        cleanup: PortableCapabilityCleanup,
    ) -> Result<PortableStartedOperation, PortableCapabilityError> {
        self.start_inner(request, Some(cleanup)).await
    }

    async fn start_inner(
        &self,
        request: ValuePacket,
        cleanup: Option<PortableCapabilityCleanup>,
    ) -> Result<PortableStartedOperation, PortableCapabilityError> {
        request.validate()?;
        let consumer = self
            .consumer
            .upgrade()
            .ok_or(PortableCapabilityError::StaleGeneration)?;
        if !consumer.admits_generation(&self.consumer_generation) {
            return Err(PortableCapabilityError::StaleGeneration);
        }
        let provider = self
            .occurrence
            .provider
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        if !provider.admits_generation(&self.occurrence.provider_generation) {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        if !self.occurrence.state.lock().open {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        if !self
            .occurrence
            .provider_domain
            .admits(&self.consumer_domain)
        {
            return Err(PortableCapabilityError::ExecutionDomainReentryUnsupported);
        }
        let ledger = self
            .occurrence
            .ledger
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        let control = Arc::new(PortableOperationControl {
            occurrence: Arc::downgrade(&self.occurrence),
            child: Mutex::new(None),
            provider: Arc::downgrade(&provider),
            terminal: Arc::new(TerminalOccurrence::new()),
            ledger: Arc::downgrade(&ledger),
        });
        control.terminal.install_cleanup(cleanup);
        #[cfg(test)]
        if let Some(hook) = &self.before_admission {
            hook.reached.notify_one();
            hook.proceed.notified().await;
        }
        let cleanup_control = control.clone();
        let cleanup = crate::effect::normalized_async_cleanup(move || async move {
            cleanup_control.run_cleanup().await;
            let logger = cleanup_control
                .provider
                .upgrade()
                .and_then(|fiber| fiber.fiber_ctx().map(|ctx| ctx.logger()));
            cleanup_control
                .terminal
                .report_failure_once(logger.as_ref());
        });
        control
            .terminal
            .install_provider_cleanup_receipt(cleanup.completion_receipt());
        let mut step = CapabilityAdmission {
            occurrence: &self.occurrence,
            operation: &control,
            admitted: false,
        };
        let admission = crate::gated::push_gated_bilateral_generation_classified(
            &consumer,
            &self.consumer_generation,
            &provider,
            &self.occurrence.provider_generation,
            cleanup,
            &mut step,
        );
        let token = match admission {
            Ok(token) => token,
            Err(error) => {
                control.terminal.mark_admission_refused();
                control.terminal.finish_admission(None);
                control.terminal.mark_cleaned_now();
                return Err(classify_bilateral(error));
            }
        };
        control.terminal.finish_admission(Some(token));
        if !step.admitted {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        let guard = PortableOperationGuard(Some(control.clone()));
        let endpoint = self.occurrence.endpoint.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = crate::effect::spawn_completion(async move {
            let result =
                match crate::contained::catch_contained(
                    async move { endpoint.invoke(request).await },
                )
                .await
                {
                    Ok(Ok(value)) => value
                        .validate()
                        .map(|()| value)
                        .map_err(PortableCapabilityError::from),
                    Ok(Err(error)) => Err(PortableCapabilityError::from(error)),
                    Err(diagnostic) => {
                        Err(PortableCapabilityError::ProviderPanicked { diagnostic })
                    }
                };
            let _ = tx.send(result);
        });
        control.terminal.install_task(task);
        Ok(PortableStartedOperation {
            guard: Some(guard),
            result: Some(rx),
        })
    }

    /// Open one provider-owned stream with explicit initial producer credit.
    pub fn open_stream(
        &self,
        initial_credit: usize,
    ) -> Result<(PortableStreamSender, PortableStreamReceiver), PortableCapabilityError> {
        self.open_stream_inner(initial_credit, None)
    }

    /// Open one stream with adapter-owned cleanup attached to its exact occurrence.
    pub fn open_stream_with_cleanup(
        &self,
        initial_credit: usize,
        cleanup: PortableCapabilityCleanup,
    ) -> Result<(PortableStreamSender, PortableStreamReceiver), PortableCapabilityError> {
        self.open_stream_inner(initial_credit, Some(cleanup))
    }

    fn open_stream_inner(
        &self,
        initial_credit: usize,
        cleanup: Option<PortableCapabilityCleanup>,
    ) -> Result<(PortableStreamSender, PortableStreamReceiver), PortableCapabilityError> {
        let consumer = self
            .consumer
            .upgrade()
            .ok_or(PortableCapabilityError::StaleGeneration)?;
        if !consumer.admits_generation(&self.consumer_generation) {
            return Err(PortableCapabilityError::StaleGeneration);
        }
        let provider = self
            .occurrence
            .provider
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        if !provider.admits_generation(&self.occurrence.provider_generation)
            || !self.occurrence.state.lock().open
        {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        if !self
            .occurrence
            .provider_domain
            .admits(&self.consumer_domain)
        {
            return Err(PortableCapabilityError::ExecutionDomainReentryUnsupported);
        }
        let ledger = self
            .occurrence
            .ledger
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        let state = Arc::new(StreamState {
            occurrence: Arc::downgrade(&self.occurrence),
            child: Mutex::new(None),
            flow: Mutex::new(StreamFlow {
                closed: false,
                credits: initial_credit,
                queue: VecDeque::new(),
                next_waiter: Some(0),
                vacant_waiters: Vec::new(),
                send_waiters: VecDeque::new(),
            }),
            credit_changed: tokio::sync::Notify::new(),
            item_changed: tokio::sync::Notify::new(),
            ledger: Arc::downgrade(&ledger),
            provider: Arc::downgrade(&provider),
            provider_generation: self.occurrence.provider_generation.clone(),
            terminal: Arc::new(TerminalOccurrence::new()),
            closing: AtomicBool::new(false),
            halves: Mutex::new(StreamHalfAuthority {
                sender: StreamHalfOwner {
                    claim: 1,
                    owner: Arc::downgrade(&consumer),
                    generation: self.consumer_generation.clone(),
                },
                receiver: StreamHalfOwner {
                    claim: 1,
                    owner: Arc::downgrade(&consumer),
                    generation: self.consumer_generation.clone(),
                },
            }),
        });
        state.terminal.install_cleanup(cleanup);
        let cleanup_state = state.clone();
        let cleanup = crate::effect::normalized_async_cleanup(move || async move {
            cleanup_state.run_cleanup().await;
            let logger = cleanup_state
                .provider
                .upgrade()
                .and_then(|fiber| fiber.fiber_ctx().map(|ctx| ctx.logger()));
            cleanup_state.terminal.report_failure_once(logger.as_ref());
        });
        state
            .terminal
            .install_provider_cleanup_receipt(cleanup.completion_receipt());
        #[cfg(test)]
        if let Some(hook) = &self.before_stream_admission {
            hook.terminal.lock().replace(state.terminal.clone());
            hook.reached.wait();
            hook.proceed.wait();
        }
        let mut step = StreamAdmission {
            occurrence: &self.occurrence,
            stream: &state,
            initial_credit,
            admitted: false,
            overflow: false,
        };
        let admission = crate::gated::push_gated_bilateral_generation_classified(
            &consumer,
            &self.consumer_generation,
            &provider,
            &self.occurrence.provider_generation,
            cleanup,
            &mut step,
        );
        let token = match admission {
            Ok(token) => token,
            Err(error) => {
                state.terminal.mark_admission_refused();
                state.terminal.finish_admission(None);
                state.terminal.mark_cleaned_now();
                return Err(if step.overflow {
                    PortableCapabilityError::CreditOverflow
                } else {
                    classify_bilateral(error)
                });
            }
        };
        state.terminal.finish_admission(Some(token));
        Ok((
            PortableStreamSender {
                state: state.clone(),
                claim: 1,
                owner: Arc::downgrade(&consumer),
                owner_generation: self.consumer_generation.clone(),
            },
            PortableStreamReceiver {
                state,
                claim: 1,
                owner: Arc::downgrade(&consumer),
                owner_generation: self.consumer_generation.clone(),
            },
        ))
    }
}

struct CapabilityAdmission<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    operation: &'a Arc<PortableOperationControl>,
    admitted: bool,
}

impl crate::gated::PublishStep for CapabilityAdmission<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let mut state = self.occurrence.state.lock();
        if !state.open {
            return Err(crate::gated::PublishRefused);
        }
        let Some(ledger) = self.occurrence.ledger.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let mut counts = ledger.state.lock();
        let Some(operations) = counts.operations.checked_add(1) else {
            return Err(crate::gated::PublishRefused);
        };
        state.next_child = state
            .next_child
            .checked_add(1)
            .ok_or(crate::gated::PublishRefused)?;
        let child = state.next_child;
        self.operation.child.lock().replace(child);
        state.operations.insert(child, self.operation.clone());
        counts.operations = operations;
        self.admitted = true;
        Ok(())
    }
}

struct StreamAdmission<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    stream: &'a Arc<StreamState>,
    initial_credit: usize,
    admitted: bool,
    overflow: bool,
}

impl crate::gated::PublishStep for StreamAdmission<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let mut occurrence = self.occurrence.state.lock();
        if !occurrence.open {
            return Err(crate::gated::PublishRefused);
        }
        let Some(ledger) = self.occurrence.ledger.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let mut counts = ledger.state.lock();
        let Some(credits) = counts.stream_credits.checked_add(self.initial_credit) else {
            self.overflow = true;
            return Err(crate::gated::PublishRefused);
        };
        let Some(streams) = counts.streams.checked_add(1) else {
            self.overflow = true;
            return Err(crate::gated::PublishRefused);
        };
        occurrence.next_child = occurrence
            .next_child
            .checked_add(1)
            .ok_or(crate::gated::PublishRefused)?;
        let child = occurrence.next_child;
        self.stream.child.lock().replace(child);
        occurrence.streams.insert(child, self.stream.clone());
        counts.streams = streams;
        counts.stream_credits = credits;
        self.admitted = true;
        Ok(())
    }
}

struct StreamFlow {
    closed: bool,
    credits: usize,
    queue: VecDeque<ValuePacket>,
    next_waiter: Option<u64>,
    vacant_waiters: Vec<u64>,
    send_waiters: VecDeque<u64>,
}

struct StreamState {
    occurrence: Weak<PortableCapabilityOccurrence>,
    child: Mutex<Option<u64>>,
    flow: Mutex<StreamFlow>,
    credit_changed: tokio::sync::Notify,
    item_changed: tokio::sync::Notify,
    ledger: Weak<PortableCapabilityLedger>,
    provider: Weak<Fiber>,
    provider_generation: GenerationId,
    terminal: Arc<TerminalOccurrence>,
    closing: AtomicBool,
    halves: Mutex<StreamHalfAuthority>,
}

struct StreamHalfOwner {
    claim: u64,
    owner: Weak<Fiber>,
    generation: GenerationId,
}

struct StreamHalfAuthority {
    sender: StreamHalfOwner,
    receiver: StreamHalfOwner,
}

struct WaitingReceiver(Option<Arc<PortableCapabilityLedger>>);

impl WaitingReceiver {
    fn new(ledger: &Weak<PortableCapabilityLedger>) -> Self {
        let ledger = ledger.upgrade();
        if let Some(ledger) = &ledger {
            ledger.update(|state| state.waiting_receivers += 1);
        }
        Self(ledger)
    }
}

impl Drop for WaitingReceiver {
    fn drop(&mut self) {
        if let Some(ledger) = &self.0 {
            ledger.update(|state| state.waiting_receivers -= 1);
        }
    }
}

impl StreamState {
    fn is_live_in(&self, occurrence: &OccurrenceState) -> bool {
        let Some(child) = *self.child.lock() else {
            return false;
        };
        occurrence.open
            && occurrence
                .streams
                .get(&child)
                .is_some_and(|stream| std::ptr::eq(Arc::as_ptr(stream), self))
    }

    async fn run_cleanup(&self) {
        if !self
            .terminal
            .claim_finalizer_as(PortableTerminalClaim::ProviderDisposal)
        {
            let _ = self.terminal.wait_cleaned().await;
            return;
        }
        let (credits, items) = {
            let mut flow = self.flow.lock();
            if flow.closed {
                (0, 0)
            } else {
                flow.closed = true;
                let credits = std::mem::take(&mut flow.credits);
                let items = flow.queue.len();
                flow.queue.clear();
                (credits, items)
            }
        };
        self.credit_changed.notify_waiters();
        self.item_changed.notify_waiters();
        self.terminal.before_mark_cleaned().await;
        let terminal_failure = self.terminal.cleanup_phase().await;
        if let (Some(occurrence), Some(child)) = (self.occurrence.upgrade(), *self.child.lock()) {
            occurrence.remove_stream(child);
        }
        if let Some(ledger) = self.ledger.upgrade() {
            ledger.update(|state| {
                state.stream_credits -= credits;
                state.stream_items -= items;
                state.streams -= 1;
            });
        }
        if let Some(failure) = terminal_failure {
            self.terminal.mark_failed(failure);
        } else {
            self.terminal.mark_cleaned_now();
        }
    }

    async fn cancel_occurrence(&self) -> Result<(), Arc<crate::effect::EffectFailure>> {
        if let Some(provider) = self.provider.upgrade() {
            self.terminal
                .remove_and_execute(&provider)
                .await
                .map(|_| ())
        } else {
            self.terminal.wait_cleaned().await
        }
    }
}

struct StreamSend<'a> {
    state: &'a StreamState,
    claim: u64,
    item: Option<ValuePacket>,
    waiter: &'a mut Option<u64>,
    committed: bool,
    closed: bool,
    exhausted: bool,
}

impl crate::gated::PublishStep for StreamSend<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        if self.state.closing.load(Ordering::Acquire) {
            self.closed = true;
            return Err(crate::gated::PublishRefused);
        }
        let Some(occurrence) = self.state.occurrence.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let occurrence = occurrence.state.lock();
        if !self.state.is_live_in(&occurrence) {
            return Err(crate::gated::PublishRefused);
        }
        if self.state.halves.lock().sender.claim != self.claim {
            return Err(crate::gated::PublishRefused);
        }
        let mut flow = self.state.flow.lock();
        if flow.closed {
            self.closed = true;
            return Err(crate::gated::PublishRefused);
        }
        let is_front = self
            .waiter
            .is_none_or(|waiter| flow.send_waiters.front() == Some(&waiter));
        if flow.credits == 0 || !is_front {
            if self.waiter.is_none() {
                let waiter = if let Some(waiter) = flow.vacant_waiters.pop() {
                    waiter
                } else if let Some(waiter) = flow.next_waiter.take() {
                    flow.next_waiter = waiter.checked_add(1);
                    waiter
                } else {
                    self.exhausted = true;
                    return Err(crate::gated::PublishRefused);
                };
                flow.send_waiters.push_back(waiter);
                *self.waiter = Some(waiter);
            }
            return Ok(());
        }
        if let Some(waiter) = self.waiter.take() {
            debug_assert_eq!(flow.send_waiters.pop_front(), Some(waiter));
            flow.vacant_waiters.push(waiter);
        }
        flow.credits -= 1;
        flow.queue
            .push_back(self.item.take().expect("uncommitted stream item"));
        if let Some(ledger) = self.state.ledger.upgrade() {
            ledger.update(|state| {
                state.stream_credits -= 1;
                state.stream_items += 1;
            });
        }
        self.committed = true;
        Ok(())
    }
}

struct StreamSendWaiter {
    state: Arc<StreamState>,
    waiter: Option<u64>,
}

impl StreamSendWaiter {
    fn finish(&mut self) {
        self.waiter = None;
    }
}

impl Drop for StreamSendWaiter {
    fn drop(&mut self) {
        let Some(waiter) = self.waiter.take() else {
            return;
        };
        let mut flow = self.state.flow.lock();
        flow.send_waiters.retain(|id| *id != waiter);
        flow.vacant_waiters.push(waiter);
        drop(flow);
        self.state.credit_changed.notify_waiters();
    }
}

struct StreamGrant<'a> {
    state: &'a StreamState,
    claim: u64,
    amount: usize,
    closed: bool,
    overflow: bool,
}

impl crate::gated::PublishStep for StreamGrant<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        if self.state.closing.load(Ordering::Acquire) {
            self.closed = true;
            return Err(crate::gated::PublishRefused);
        }
        let Some(occurrence) = self.state.occurrence.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let occurrence = occurrence.state.lock();
        if !self.state.is_live_in(&occurrence) {
            return Err(crate::gated::PublishRefused);
        }
        if self.state.halves.lock().receiver.claim != self.claim {
            return Err(crate::gated::PublishRefused);
        }
        let mut flow = self.state.flow.lock();
        if flow.closed {
            self.closed = true;
            return Err(crate::gated::PublishRefused);
        }
        let Some(next) = flow.credits.checked_add(self.amount) else {
            self.overflow = true;
            return Err(crate::gated::PublishRefused);
        };
        let Some(ledger) = self.state.ledger.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let mut counts = ledger.state.lock();
        let Some(total) = counts.stream_credits.checked_add(self.amount) else {
            self.overflow = true;
            return Err(crate::gated::PublishRefused);
        };
        flow.credits = next;
        counts.stream_credits = total;
        Ok(())
    }
}

struct StreamReceive<'a> {
    state: &'a StreamState,
    claim: u64,
    item: Option<ValuePacket>,
    closed: bool,
}

struct StreamClose<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    state: &'a Arc<StreamState>,
    committed: bool,
    claim: u64,
}

impl crate::gated::PublishStep for StreamClose<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let occurrence = self.occurrence.state.lock();
        let Some(child) = *self.state.child.lock() else {
            return Err(crate::gated::PublishRefused);
        };
        if !occurrence.open
            || !occurrence
                .streams
                .get(&child)
                .is_some_and(|stream| Arc::ptr_eq(stream, self.state))
        {
            return Err(crate::gated::PublishRefused);
        }
        if self.state.halves.lock().receiver.claim != self.claim {
            return Err(crate::gated::PublishRefused);
        }
        self.state.closing.store(true, Ordering::Release);
        self.committed = true;
        Ok(())
    }
}

impl crate::gated::PublishStep for StreamReceive<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        if self.state.closing.load(Ordering::Acquire) {
            self.closed = true;
            return Err(crate::gated::PublishRefused);
        }
        let Some(occurrence) = self.state.occurrence.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let occurrence = occurrence.state.lock();
        if !self.state.is_live_in(&occurrence) {
            return Err(crate::gated::PublishRefused);
        }
        if self.state.halves.lock().receiver.claim != self.claim {
            return Err(crate::gated::PublishRefused);
        }
        let mut flow = self.state.flow.lock();
        self.item = flow.queue.pop_front();
        self.closed = flow.closed;
        if self.item.is_some()
            && let Some(ledger) = self.state.ledger.upgrade()
        {
            ledger.update(|state| state.stream_items -= 1);
        }
        Ok(())
    }
}

/// Provider-side stream capability; each send consumes one Core-owned credit.
pub struct PortableStreamSender {
    state: Arc<StreamState>,
    claim: u64,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

/// Move-only staged transfer of a stream sender half.
pub struct PortableStreamSenderTransfer {
    sender: Option<PortableStreamSender>,
}

impl PortableStreamSenderTransfer {
    /// Recover the exact source sender after a refused call.
    pub fn rollback(mut self) -> PortableStreamSender {
        self.sender
            .take()
            .expect("staged sender remains recoverable")
    }
}

impl PortableStreamSender {
    /// Observe the same Core terminal barrier as the paired receiver.
    pub fn completion_receipt(&self) -> PortableTerminalReceipt {
        PortableTerminalReceipt {
            terminal: self.state.terminal.clone(),
        }
    }

    /// Stage this exact sender half for atomic call admission.
    pub fn stage_transfer(self) -> PortableStreamSenderTransfer {
        PortableStreamSenderTransfer { sender: Some(self) }
    }
    /// Commit one item only after consuming explicit receiver credit.
    pub async fn send(&self, item: ValuePacket) -> Result<(), PortableCapabilityError> {
        item.validate()?;
        let mut item = Some(item);
        let mut waiter = None;
        let mut waiter_guard: Option<StreamSendWaiter> = None;
        loop {
            let notified = self.state.credit_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let consumer = self
                .owner
                .upgrade()
                .ok_or(PortableCapabilityError::StaleOwnerGeneration)?;
            let provider = self
                .state
                .provider
                .upgrade()
                .ok_or(PortableCapabilityError::StaleOccurrence)?;
            let mut step = StreamSend {
                state: &self.state,
                claim: self.claim,
                item,
                waiter: &mut waiter,
                committed: false,
                closed: false,
                exhausted: false,
            };
            let admission = crate::gated::publish_gated_bilateral_generation(
                &consumer,
                &self.owner_generation,
                &provider,
                &self.state.provider_generation,
                &mut step,
            );
            let closed = step.closed;
            let exhausted = step.exhausted;
            let committed = step.committed;
            item = step.item.take();
            drop(step);
            if let Err(error) = admission {
                return Err(if closed {
                    PortableCapabilityError::StreamClosed
                } else if exhausted {
                    PortableCapabilityError::TransferExhausted
                } else {
                    classify_bilateral(error)
                });
            }
            if waiter_guard.is_none()
                && let Some(waiter) = waiter
            {
                waiter_guard = Some(StreamSendWaiter {
                    state: self.state.clone(),
                    waiter: Some(waiter),
                });
            }
            if committed {
                if let Some(guard) = waiter_guard.as_mut() {
                    guard.finish();
                }
                self.state.credit_changed.notify_waiters();
                self.state.item_changed.notify_one();
                return Ok(());
            }
            let waiting_on_zero_credit = self.state.flow.lock().credits == 0;
            if waiting_on_zero_credit && let Some(ledger) = self.state.ledger.upgrade() {
                ledger.update(|state| state.waiting_senders += 1);
            }
            struct CreditWaiter<'a>(&'a StreamState);
            impl Drop for CreditWaiter<'_> {
                fn drop(&mut self) {
                    if let Some(ledger) = self.0.ledger.upgrade() {
                        ledger.update(|state| state.waiting_senders -= 1);
                    }
                }
            }
            let waiter = waiting_on_zero_credit.then(|| CreditWaiter(&self.state));
            notified.await;
            drop(waiter);
        }
    }
}

/// Consumer-side stream capability owning credit and receive operations.
pub struct PortableStreamReceiver {
    state: Arc<StreamState>,
    claim: u64,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

/// Move-only staged transfer of a stream receiver half.
pub struct PortableStreamReceiverTransfer {
    receiver: Option<PortableStreamReceiver>,
}

impl PortableStreamReceiverTransfer {
    /// Recover the exact source receiver after a refused call.
    pub fn rollback(mut self) -> PortableStreamReceiver {
        self.receiver
            .take()
            .expect("staged receiver remains recoverable")
    }
}

impl Drop for PortableStreamReceiverTransfer {
    fn drop(&mut self) {
        let Some(receiver) = self.receiver.take() else {
            return;
        };
        crate::effect::spawn_completion(async move {
            let _ = receiver.close().await;
        });
    }
}

impl PortableStreamReceiver {
    /// Observe the single Core-owned terminal outcome for this stream pair.
    pub fn completion_receipt(&self) -> PortableTerminalReceipt {
        PortableTerminalReceipt {
            terminal: self.state.terminal.clone(),
        }
    }
    /// Stage this exact receiver half for atomic call admission.
    pub fn stage_transfer(self) -> PortableStreamReceiverTransfer {
        PortableStreamReceiverTransfer {
            receiver: Some(self),
        }
    }
    /// Grant explicit producer credit.
    pub fn grant(&self, credit: usize) -> Result<(), PortableCapabilityError> {
        let consumer = self
            .owner
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOwnerGeneration)?;
        let provider = self
            .state
            .provider
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        let mut step = StreamGrant {
            state: &self.state,
            claim: self.claim,
            amount: credit,
            closed: false,
            overflow: false,
        };
        let admission = crate::gated::publish_gated_bilateral_generation(
            &consumer,
            &self.owner_generation,
            &provider,
            &self.state.provider_generation,
            &mut step,
        );
        if let Err(error) = admission {
            return Err(if step.closed {
                PortableCapabilityError::StreamClosed
            } else if step.overflow {
                PortableCapabilityError::CreditOverflow
            } else {
                classify_bilateral(error)
            });
        }
        self.state.credit_changed.notify_waiters();
        Ok(())
    }
    /// Receive the next committed item, or `None` after close.
    pub async fn recv(&mut self) -> Result<Option<ValuePacket>, PortableCapabilityError> {
        self.recv_shared().await
    }

    /// Receive behind an executor-owned receive gate while allowing concurrent close.
    #[doc(hidden)]
    pub async fn recv_shared(&self) -> Result<Option<ValuePacket>, PortableCapabilityError> {
        loop {
            let notified = self.state.item_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let consumer = self
                .owner
                .upgrade()
                .ok_or(PortableCapabilityError::StaleOwnerGeneration)?;
            let provider = self
                .state
                .provider
                .upgrade()
                .ok_or(PortableCapabilityError::StaleOccurrence)?;
            let mut step = StreamReceive {
                state: &self.state,
                claim: self.claim,
                item: None,
                closed: false,
            };
            let admission = crate::gated::publish_gated_bilateral_generation(
                &consumer,
                &self.owner_generation,
                &provider,
                &self.state.provider_generation,
                &mut step,
            );
            if let Err(error) = admission {
                return Err(if step.closed {
                    PortableCapabilityError::StreamClosed
                } else {
                    classify_bilateral(error)
                });
            }
            if let Some(item) = step.item.take() {
                return Ok(Some(item));
            }
            if step.closed {
                return Ok(None);
            }
            let waiting = WaitingReceiver::new(&self.state.ledger);
            notified.await;
            drop(waiting);
        }
    }
    /// Close the stream and wake blocked producers/consumers.
    pub async fn close(&self) -> Result<(), PortableCapabilityError> {
        let consumer = self
            .owner
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOwnerGeneration)?;
        let provider = self
            .state
            .provider
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        let Some(occurrence) = self.state.occurrence.upgrade() else {
            return Err(PortableCapabilityError::StaleOccurrence);
        };
        let mut step = StreamClose {
            occurrence: &occurrence,
            state: &self.state,
            committed: false,
            claim: self.claim,
        };
        crate::gated::publish_gated_bilateral_generation(
            &consumer,
            &self.owner_generation,
            &provider,
            &self.state.provider_generation,
            &mut step,
        )
        .map_err(classify_bilateral)?;
        if !step.committed {
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        self.state
            .cancel_occurrence()
            .await
            .map_err(|failure| PortableCapabilityError::Cleanup { failure })
    }
}

impl ForeignContextCapability {
    pub fn issue_portable_capability(
        &self,
        contract: PortableContract,
        endpoint: Arc<dyn PortableCapabilityEndpoint>,
    ) -> Result<PortableCapabilityOwned, PortableCapabilityError> {
        self.issue_portable_capability_inner(contract, endpoint, None)
    }

    /// Issue a resource with adapter cleanup owned by the exact occurrence.
    pub fn issue_portable_capability_with_cleanup(
        &self,
        contract: PortableContract,
        endpoint: Arc<dyn PortableCapabilityEndpoint>,
        cleanup: PortableCapabilityCleanup,
    ) -> Result<PortableCapabilityOwned, PortableCapabilityError> {
        self.issue_portable_capability_inner(contract, endpoint, Some(cleanup))
    }

    fn issue_portable_capability_inner(
        &self,
        contract: PortableContract,
        endpoint: Arc<dyn PortableCapabilityEndpoint>,
        cleanup: Option<PortableCapabilityCleanup>,
    ) -> Result<PortableCapabilityOwned, PortableCapabilityError> {
        let (context, generation) = self
            .semantic_context()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        let provider_domain = self
            .portable_execution_domain()
            .map_err(|error| match error {
                crate::service::PortableServiceError::ExecutionDomainUnbound => {
                    PortableCapabilityError::ExecutionDomainUnbound
                }
                _ => PortableCapabilityError::StaleGeneration,
            })?;
        let provider = context.fiber.clone();
        let ledger = context.root.capabilities.clone();
        let id = ledger
            .next_occurrence()
            .ok_or(PortableCapabilityError::IdentityExhausted)?;
        let claim = 1;
        let terminal = Arc::new(TerminalOccurrence::new());
        terminal.install_cleanup(cleanup);
        let occurrence = Arc::new(PortableCapabilityOccurrence {
            id,
            ledger: Arc::downgrade(&ledger),
            provider: Arc::downgrade(&provider),
            provider_generation: generation.clone(),
            provider_domain,
            contract,
            endpoint,
            state: Mutex::new(OccurrenceState {
                open: false,
                owner_claim: claim,
                next_child: 0,
                operations: HashMap::new(),
                streams: HashMap::new(),
            }),
            terminal,
            #[cfg(test)]
            before_release_admission: Mutex::new(None),
            #[cfg(test)]
            after_release_consumer_inactive: Mutex::new(None),
        });
        let cleanup_occurrence = occurrence.clone();
        let resource_cleanup = crate::effect::normalized_async_cleanup(move || async move {
            cleanup_occurrence.close().await;
            let logger = cleanup_occurrence
                .provider
                .upgrade()
                .and_then(|fiber| fiber.fiber_ctx().map(|ctx| ctx.logger()));
            cleanup_occurrence
                .terminal
                .report_failure_once(logger.as_ref());
        });
        occurrence
            .terminal
            .install_provider_cleanup_receipt(resource_cleanup.completion_receipt());
        struct Issue<'a> {
            occurrence: &'a Arc<PortableCapabilityOccurrence>,
            ledger: &'a Arc<PortableCapabilityLedger>,
        }
        impl crate::gated::PublishStep for Issue<'_> {
            fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
                self.occurrence.state.lock().open = true;
                self.ledger.update(|state| state.resources += 1);
                Ok(())
            }
        }
        let mut step = Issue {
            occurrence: &occurrence,
            ledger: &ledger,
        };
        // Test-only scheduling point immediately before the authoritative
        // exact-generation gate/journal commit. It owns no framework lock.
        probe_capability_issue_admission();
        let (owner_token, resource_token) = crate::gated::push_gated_generation_pair(
            &provider,
            &generation,
            owner_cleanup(&occurrence),
            resource_cleanup,
            &mut step,
        )
        .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        occurrence.terminal.finish_admission(Some(resource_token));
        Ok(PortableCapabilityOwned {
            occurrence,
            claim,
            owner: Arc::downgrade(&provider),
            owner_generation: generation,
            owner_token,
        })
    }

    pub fn portable_capability_snapshot(
        &self,
    ) -> Result<PortableCapabilitySnapshot, PortableCapabilityError> {
        let (context, _) = self
            .semantic_context()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        Ok(context.root.capabilities.snapshot())
    }

    /// Await one exact retained stream-waiter checkpoint without polling.
    #[doc(hidden)]
    pub async fn wait_for_portable_stream_waiters(
        &self,
        waiting_senders: usize,
        waiting_receivers: usize,
    ) -> Result<PortableCapabilitySnapshot, PortableCapabilityError> {
        let (context, _) = self
            .semantic_context()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        Ok(context
            .root
            .capabilities
            .wait_checkpoint(waiting_senders, waiting_receivers)
            .await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::PortableValueNode;
    use crate::{Context, Plugin, PreparedPlugin};
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct StreamCarrierEndpoint {
        admitted: Arc<Mutex<Option<PortableStreamSender>>>,
        admitted_receiver: Arc<Mutex<Option<PortableStreamReceiver>>>,
        reject_sender_once: AtomicBool,
        reject_receiver_once: AtomicBool,
    }

    impl crate::service::PortableServiceEndpoint for StreamCarrierEndpoint {
        fn invoke(&self, request: ValuePacket) -> crate::service::PortableServiceFuture {
            Box::pin(async move { Ok(request) })
        }

        fn reserve_call(
            &self,
            envelope: &PortableCallEnvelope,
        ) -> Result<crate::service::PortableCallReservation, crate::service::PortableServiceFailure>
        {
            assert_eq!(
                envelope.stream_sender_count() + envelope.stream_receiver_count(),
                1
            );
            let reject = (envelope.stream_sender_count() == 1
                && self.reject_sender_once.swap(false, Ordering::SeqCst))
                || (envelope.stream_receiver_count() == 1
                    && self.reject_receiver_once.swap(false, Ordering::SeqCst));
            if reject {
                return Err(crate::service::PortableServiceFailure {
                    code: "test/refused".into(),
                    message: "refuse before Core commit".into(),
                    receipt: None,
                });
            }
            let admitted = self.admitted.clone();
            let admitted_receiver = self.admitted_receiver.clone();
            Ok(crate::service::PortableCallReservation::new(move |call| {
                let call = match call.into_parts() {
                    Ok(_) => panic!("legacy parts must refuse a stream-bearing call"),
                    Err(call) => call,
                };
                let (value, owned, borrowed, mut senders, receivers) = call.into_all_parts();
                assert!(owned.is_empty());
                assert!(borrowed.is_empty());
                if let Some(sender) = senders.pop() {
                    admitted.lock().replace(sender);
                }
                if let Some(receiver) = receivers.into_iter().next() {
                    admitted_receiver.lock().replace(receiver);
                }
                Box::pin(async move { Ok(value) })
            }))
        }
    }

    struct CaptureContext(Arc<Mutex<Vec<Context>>>);

    impl Plugin for CaptureContext {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, context: Context, _prepared: &()) -> Result<(), Infallible> {
            self.0.lock().push(context);
            Ok(())
        }
    }

    fn contract(name: &str, digest: u8) -> PortableContract {
        PortableContract::new("cordis.test", "capability", name, "1.0.0", [digest; 32]).unwrap()
    }

    fn packet() -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        }
    }

    fn text_packet(value: &str) -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Text(value.into())],
        }
    }

    fn issued(context: &Context, calls: Arc<AtomicUsize>) -> PortableCapabilityOwned {
        let capability = ForeignContextCapability::capture(context).unwrap();
        if matches!(
            capability.portable_execution_domain(),
            Err(crate::service::PortableServiceError::ExecutionDomainUnbound)
        ) {
            assert!(capability.bind_portable_execution_domain(
                crate::service::PortableExecutionDomain::reentrant()
            ));
        }
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request)
            }
        });
        capability
            .issue_portable_capability(contract("counter", 1), endpoint)
            .unwrap()
    }

    fn bound(context: &Context) -> ForeignContextCapability {
        let capability = ForeignContextCapability::capture(context).unwrap();
        assert!(
            capability.bind_portable_execution_domain(
                crate::service::PortableExecutionDomain::reentrant()
            )
        );
        capability
    }

    async fn t111_close_wins_at_issue_admission(restart: bool) {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureContext(captures.clone()),
                (),
            ))
            .await
            .unwrap();
        let capability = bound(&captures.lock()[0]);
        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        let probe = CapabilityIssueProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        };
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let issuing = std::thread::spawn(move || {
            CAPABILITY_ISSUE_PROBE.set(Some(probe));
            capability.issue_portable_capability(contract("t111-boundary", 111), endpoint)
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();

        if restart {
            fiber.restart().await.unwrap();
        } else {
            fiber.dispose().await.unwrap();
        }
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();
        assert!(matches!(
            issuing.join().unwrap(),
            Err(PortableCapabilityError::StaleGeneration)
        ));

        let current_context = if restart {
            captures.lock().last().cloned().unwrap()
        } else {
            root.clone()
        };
        let current = ForeignContextCapability::capture(&current_context).unwrap();
        assert_eq!(
            current.portable_capability_snapshot().unwrap(),
            PortableCapabilitySnapshot::default(),
            "losing admission cannot publish a capability occurrence"
        );
        if restart {
            fiber.dispose().await.unwrap();
        }
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        println!(
            "T111 boundary={} stale_generation=1 resources=0 ordinary_fibers=0",
            if restart { "restart" } else { "dispose" }
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t111_restart_closes_generation_at_capability_issue_admission() {
        t111_close_wins_at_issue_admission(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t111_dispose_closes_generation_at_capability_issue_admission() {
        t111_close_wins_at_issue_admission(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t111_mutation_accepting_stale_issue_is_detected() {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureContext(captures.clone()),
                (),
            ))
            .await
            .unwrap();
        let capability = bound(&captures.lock()[0]);
        fiber
            .fiber
            .t111_mutate_admit_stale_generation
            .store(true, Ordering::SeqCst);
        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        let probe = CapabilityIssueProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        };
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let issuing = std::thread::spawn(move || {
            CAPABILITY_ISSUE_PROBE.set(Some(probe));
            capability.issue_portable_capability(contract("t111-mutant", 112), endpoint)
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();
        fiber.restart().await.unwrap();
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();
        let _prohibited = issuing
            .join()
            .unwrap()
            .expect("the explicit stale-admission mutant must publish");
        let current_context = captures.lock().last().cloned().unwrap();
        let current = ForeignContextCapability::capture(&current_context).unwrap();
        assert_eq!(current.portable_capability_snapshot().unwrap().resources, 1);
        fiber.dispose().await.unwrap();
        assert_eq!(
            ForeignContextCapability::capture(&root)
                .unwrap()
                .portable_capability_snapshot()
                .unwrap(),
            PortableCapabilitySnapshot::default()
        );
    }

    #[tokio::test]
    async fn serialized_capability_refuses_same_domain_before_callback_work() {
        let context = Context::new();
        let capability = { ForeignContextCapability::capture(&context).unwrap() };
        let domain = crate::service::PortableExecutionDomain::serialized();
        assert!(capability.bind_portable_execution_domain(domain));
        let calls = Arc::new(AtomicUsize::new(0));
        let endpoint_calls = calls.clone();
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
            let calls = endpoint_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request)
            }
        });
        let owned = capability
            .issue_portable_capability(contract("serialized", 42), endpoint)
            .unwrap();
        let reference = owned.borrow(&capability).unwrap();

        assert!(matches!(
            reference.start(packet()).await,
            Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
        ));
        assert!(matches!(
            reference.open_stream(1),
            Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            owned.release().await,
            Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
        ));

        context.fiber.dispose().await;
    }

    #[tokio::test]
    async fn stale_serialized_generation_wins_over_reentry_for_start_and_stream() {
        let context = Context::new();
        let capability = ForeignContextCapability::capture(&context).unwrap();
        assert!(
            capability.bind_portable_execution_domain(
                crate::service::PortableExecutionDomain::serialized()
            )
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let endpoint_calls = calls.clone();
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
            let calls = endpoint_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request)
            }
        });
        let owned = capability
            .issue_portable_capability(contract("stale-serialized", 43), endpoint)
            .unwrap();
        let reference = owned.borrow(&capability).unwrap();

        context.fiber.dispose().await;

        assert!(matches!(
            reference.start(packet()).await,
            Err(PortableCapabilityError::StaleGeneration)
        ));
        assert!(matches!(
            reference.open_stream(1),
            Err(PortableCapabilityError::StaleGeneration)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn envelope_rejects_contract_mismatch_before_callback_work() {
        let context = Context::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let envelope = issued(&context, calls.clone())
            .into_envelope(packet())
            .unwrap();
        let failure = match envelope.take_one(&contract("different", 2)) {
            Ok(_) => panic!("contract mismatch must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::ContractMismatch
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn envelope_rejects_duplicate_and_missing_owned_claims() {
        let context = Context::new();
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let duplicate = PortableCapabilityOwned {
            occurrence: owned.occurrence.clone(),
            claim: owned.claim,
            owner: owned.owner.clone(),
            owner_generation: owned.owner_generation.clone(),
            owner_token: owned.owner_token,
        };
        let duplicate_envelope = PortableCapabilityEnvelope {
            value: packet(),
            claims: vec![owned, duplicate],
        };
        assert!(matches!(
            duplicate_envelope.validate(),
            Err(PortableCapabilityError::DuplicateOwnedClaim)
        ));
        let missing = PortableCapabilityEnvelope {
            value: packet(),
            claims: Vec::new(),
        };
        let failure = match missing.take_one(&contract("counter", 1)) {
            Ok(_) => panic!("missing claim must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::MissingOwnedClaim
        ));
    }

    #[tokio::test]
    async fn envelope_failures_return_every_move_only_authority_intact() {
        let context = Context::new();
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let duplicate = PortableCapabilityOwned {
            occurrence: owned.occurrence.clone(),
            claim: owned.claim,
            owner: owned.owner.clone(),
            owner_generation: owned.owner_generation.clone(),
            owner_token: owned.owner_token,
        };
        let original_claim = owned.claim;
        let envelope = owned.into_envelope(packet()).unwrap();
        let failure = match envelope.attach_owned(duplicate) {
            Ok(_) => panic!("duplicate authority must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::DuplicateOwnedClaim
        ));
        let (_, envelope, duplicate) = failure.into_parts();
        assert_eq!(duplicate.claim, original_claim);

        let failure = match envelope.take_all(&[]) {
            Ok(_) => panic!("missing generated contracts must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::MissingOwnedClaim
        ));
        let (_, envelope) = failure.into_parts();
        let failure = match envelope.take_all(&[contract("different", 2)]) {
            Ok(_) => panic!("contract mismatch must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::ContractMismatch
        ));
        let (_, envelope) = failure.into_parts();
        let (_, mut claims) = envelope.take_all(&[contract("counter", 1)]).unwrap();
        claims.pop().unwrap().release().await.unwrap();
        drop(duplicate);
        assert_eq!(context.root.capabilities.snapshot(), Default::default());
    }

    #[tokio::test]
    async fn initial_envelope_rotation_refusal_returns_a_releasable_owner() {
        let context = Context::new();
        let mut owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        owned.claim = u64::MAX;
        owned.occurrence.state.lock().owner_claim = u64::MAX;
        let occurrence = owned.occurrence();
        let failure = match owned.into_envelope(packet()) {
            Ok(_) => panic!("exhausted claim rotation must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::TransferExhausted
        ));
        let (_, recovered) = failure.into_parts();
        assert_eq!(recovered.occurrence(), occurrence);
        recovered.release().await.unwrap();
        assert_eq!(context.root.capabilities.snapshot(), Default::default());
    }

    #[test]
    fn envelope_rejects_malformed_unreachable_nodes_before_callback_work() {
        let context = Context::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let malformed = ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Unit,
                PortableValueNode::Sequence(vec![u32::MAX]),
            ],
        };
        let envelope = issued(&context, calls.clone())
            .into_envelope(malformed)
            .unwrap();
        let failure = match envelope.take_one(&contract("counter", 1)) {
            Ok(_) => panic!("malformed packet must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::InvalidPacket(_)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn staged_transfer_rejects_contract_mismatch_and_rolls_back_the_same_owner() {
        let context = Context::new();
        let destination = ForeignContextCapability::capture(&context).unwrap();
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let occurrence = owned.occurrence();
        let failure = owned
            .stage_transfer(packet())
            .commit(&destination, &contract("different", 2))
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::ContractMismatch
        ));
        let (_, restored) = failure.into_parts().1.rollback();
        assert_eq!(restored.occurrence(), occurrence);
        assert!(restored.occurrence.validate_owner(restored.claim).is_ok());
    }

    #[test]
    fn staged_transfer_rejects_the_complete_malformed_graph_before_commit() {
        let context = Context::new();
        let destination = ForeignContextCapability::capture(&context).unwrap();
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let occurrence = owned.occurrence();
        let malformed = ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Unit,
                PortableValueNode::Sequence(vec![u32::MAX]),
            ],
        };
        let failure = owned
            .stage_transfer(malformed)
            .commit(&destination, &contract("counter", 1))
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            PortableCapabilityError::InvalidPacket(_)
        ));
        let (_, restored) = failure.into_parts().1.rollback();
        assert_eq!(restored.occurrence(), occurrence);
        assert!(restored.occurrence.validate_owner(restored.claim).is_ok());
    }

    #[tokio::test]
    async fn repeated_operations_and_streams_return_to_exact_child_and_journal_baseline() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("repeated", 3), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let (semantic, _) = capability.semantic_context().unwrap();
        let baseline = semantic.fiber.disposables.lock().tokens().len();
        assert_eq!(
            baseline, 2,
            "the resource and its exact owner generation each own one journal token"
        );

        for _ in 0..64 {
            assert_eq!(borrowed.invoke(packet()).await.unwrap(), packet());
            let state = owned.occurrence.state.lock();
            assert!(state.operations.is_empty());
            drop(state);
            assert_eq!(semantic.fiber.disposables.lock().tokens().len(), baseline);
        }

        for _ in 0..64 {
            let (sender, mut receiver) = borrowed.open_stream(1).unwrap();
            sender.send(packet()).await.unwrap();
            assert_eq!(receiver.recv().await.unwrap(), Some(packet()));
            receiver.close().await.unwrap();
            let state = owned.occurrence.state.lock();
            assert!(state.streams.is_empty());
            drop(state);
            assert_eq!(semantic.fiber.disposables.lock().tokens().len(), baseline);
        }
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            PortableCapabilitySnapshot {
                resources: 1,
                ..Default::default()
            }
        );
        owned.release().await.unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
        assert!(semantic.fiber.disposables.lock().tokens().is_empty());
    }

    #[tokio::test]
    async fn portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send() {
        let root = Context::new();
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let mut fibers = Vec::new();
        for _ in 0..3 {
            let plugin = CaptureContext(contexts.clone());
            plugin.prepare(()).unwrap();
            fibers.push(
                root.spawn(PreparedPlugin::from_input(plugin, ()))
                    .await
                    .unwrap(),
            );
        }
        let contexts = contexts.lock().clone();
        let provider = bound(&contexts[0]);
        let source = bound(&contexts[1]);
        let destination = bound(&contexts[2]);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = provider
            .issue_portable_capability(contract("stream-move", 31), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&source).unwrap();
        let (sender, mut receiver) = borrowed.open_stream(0).unwrap();

        let admitted = Arc::new(Mutex::new(None));
        let admitted_receiver = Arc::new(Mutex::new(None));
        let service = crate::service::ServiceName::new("cordis.test.stream-carrier");
        let service_contract = PortableContract::new(
            "cordis.test",
            "service",
            "stream-carrier",
            "1.0.0",
            [32; 32],
        )
        .unwrap();
        let _publication = destination
            .provide_portable(
                service.clone(),
                service_contract.clone(),
                Arc::new(StreamCarrierEndpoint {
                    admitted: admitted.clone(),
                    admitted_receiver: admitted_receiver.clone(),
                    reject_sender_once: AtomicBool::new(true),
                    reject_receiver_once: AtomicBool::new(true),
                }),
            )
            .unwrap();
        let reference = source.try_portable(&service, &service_contract).unwrap();
        let refused = reference
            .invoke_call(
                PortableCallEnvelope::new(packet()).attach_stream_sender(sender.stage_transfer()),
            )
            .await;
        let failure = match refused {
            Ok(_) => panic!("first call must be refused before Core commit"),
            Err(failure) => failure,
        };
        let (_, recovery) = failure.into_recovery();
        let recovery = recovery.expect("refused call retains move-only recovery");
        let recovery = match recovery.into_parts() {
            Ok(_) => panic!("legacy parts must refuse stream recovery"),
            Err(recovery) => recovery,
        };
        let (_, owners, borrows, mut senders, receivers) = recovery.into_all_parts();
        assert!(owners.is_empty());
        assert!(borrows.is_empty());
        assert!(receivers.is_empty());
        let sender = senders.remove(0).rollback();
        let result = reference
            .invoke_call(
                PortableCallEnvelope::new(packet()).attach_stream_sender(sender.stage_transfer()),
            )
            .await;
        assert!(result.is_ok());
        let moved = admitted.lock().take().expect("destination owns sender");
        let send = tokio::spawn(async move { moved.send(packet()).await });
        assert_eq!(
            source
                .wait_for_portable_stream_waiters(1, 0)
                .await
                .unwrap()
                .waiting_senders,
            1
        );
        receiver.grant(1).unwrap();
        send.await.unwrap().unwrap();
        assert_eq!(receiver.recv().await.unwrap(), Some(packet()));
        receiver.close().await.unwrap();
        drop(receiver);

        let (source_sender, destination_receiver) = borrowed.open_stream(1).unwrap();
        let refused = reference
            .invoke_call(
                PortableCallEnvelope::new(packet())
                    .attach_stream_receiver(destination_receiver.stage_transfer()),
            )
            .await;
        let failure = refused.expect_err("receiver must be refused before Core commit");
        assert!(matches!(
            failure.error(),
            crate::service::PortableServiceError::Provider(failure)
                if failure.code == "test/refused"
        ));
        let (_, recovery) = failure.into_recovery();
        let (_, owners, borrows, senders, mut receivers) = recovery
            .expect("refused receiver retains move-only recovery")
            .into_all_parts();
        assert!(owners.is_empty());
        assert!(borrows.is_empty());
        assert!(senders.is_empty());
        let mut restored_receiver = receivers.remove(0).rollback();
        let restored_send = tokio::spawn(async move { source_sender.send(packet()).await });
        restored_send.await.unwrap().unwrap();
        assert_eq!(restored_receiver.recv().await.unwrap(), Some(packet()));
        restored_receiver.close().await.unwrap();
        drop(restored_receiver);

        let (source_sender, destination_receiver) = borrowed.open_stream(1).unwrap();
        let result = reference
            .invoke_call(
                PortableCallEnvelope::new(packet())
                    .attach_stream_receiver(destination_receiver.stage_transfer()),
            )
            .await;
        assert!(result.is_ok());
        let moved_send = tokio::spawn(async move { source_sender.send(packet()).await });
        moved_send.await.unwrap().unwrap();
        let mut moved_receiver = admitted_receiver
            .lock()
            .take()
            .expect("destination owns receiver");
        assert_eq!(moved_receiver.recv().await.unwrap(), Some(packet()));
        moved_receiver.close().await.unwrap();
        drop(moved_receiver);
        drop(reference);
        drop(borrowed);
        assert_eq!(
            provider.portable_capability_snapshot().unwrap(),
            PortableCapabilitySnapshot {
                resources: 1,
                ..Default::default()
            },
            "every transferred stream task and half joins before provider release"
        );
        owned.release().await.unwrap();
        for fiber in fibers.into_iter().rev() {
            fiber.dispose().await.unwrap();
        }
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }

    #[tokio::test]
    async fn stream_close_and_provider_release_publish_one_terminal_outcome() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("stream-terminal", 33), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_proceed = Arc::new(tokio::sync::Notify::new());
        let cleanup_count = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = borrowed
            .open_stream_with_cleanup(
                0,
                PortableCapabilityCleanup::new({
                    let started = cleanup_started.clone();
                    let proceed = cleanup_proceed.clone();
                    let count = cleanup_count.clone();
                    move || async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        started.notify_one();
                        proceed.notified().await;
                        Ok::<(), Infallible>(())
                    }
                }),
            )
            .unwrap();
        let receipt = receiver.completion_receipt();
        let blocked = tokio::spawn(async move { sender.send(packet()).await });
        let close = tokio::spawn(async move { receiver.close().await });
        cleanup_started.notified().await;
        let release = tokio::spawn(async move { owned.release().await });
        let receipt_waiter = tokio::spawn(receipt.wait());
        tokio::task::yield_now().await;
        assert!(!close.is_finished());
        assert!(!release.is_finished());
        assert!(!receipt_waiter.is_finished());
        assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
        cleanup_proceed.notify_one();
        close.await.unwrap().unwrap();
        release.await.unwrap().unwrap();
        receipt_waiter.await.unwrap().unwrap();
        assert!(matches!(
            blocked.await.unwrap(),
            Err(PortableCapabilityError::StreamClosed)
        ));
        assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn one_stream_releases_exactly_one_of_two_ordered_sends_per_credit() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("stream-one-credit", 34), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let (sender, mut receiver) = borrowed.open_stream(0).unwrap();
        let sender = Arc::new(sender);

        let first = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(text_packet("first")).await }
        });
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 1
        {
            tokio::task::yield_now().await;
        }
        let second = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(text_packet("second")).await }
        });
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 2
        {
            tokio::task::yield_now().await;
        }

        receiver.grant(1).unwrap();
        first.await.unwrap().unwrap();
        assert!(!second.is_finished());
        assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("first")));
        assert_eq!(
            capability
                .portable_capability_snapshot()
                .unwrap()
                .stream_items,
            0
        );

        receiver.grant(1).unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("second")));
        assert_eq!(
            capability
                .portable_capability_snapshot()
                .unwrap()
                .stream_items,
            0
        );

        receiver.close().await.unwrap();
        owned.release().await.unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn cancelling_the_head_stream_waiter_promotes_the_exact_tail_item() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("stream-cancel-head", 35), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let (sender, mut receiver) = borrowed.open_stream(0).unwrap();
        let sender = Arc::new(sender);
        let head = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(text_packet("cancelled-head")).await }
        });
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 1
        {
            tokio::task::yield_now().await;
        }
        let tail = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(text_packet("surviving-tail")).await }
        });
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 2
        {
            tokio::task::yield_now().await;
        }

        head.abort();
        assert!(head.await.unwrap_err().is_cancelled());
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 1
        {
            tokio::task::yield_now().await;
        }
        receiver.grant(1).unwrap();
        tail.await.unwrap().unwrap();
        assert_eq!(
            receiver.recv().await.unwrap(),
            Some(text_packet("surviving-tail"))
        );
        assert_eq!(
            capability
                .portable_capability_snapshot()
                .unwrap()
                .waiting_senders,
            0
        );
        receiver.close().await.unwrap();
        owned.release().await.unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn exhausted_fresh_waiter_identity_leaves_stream_state_unchanged_and_reuses_a_slot() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("stream-waiter-reuse", 36), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let (sender, mut receiver) = borrowed.open_stream(0).unwrap();
        {
            let mut flow = sender.state.flow.lock();
            flow.next_waiter = None;
            flow.vacant_waiters.push(41);
        }
        let sender = Arc::new(sender);
        let occupying = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(text_packet("occupying")).await }
        });
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 1
        {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            sender.send(text_packet("refused-input-is-consumed")).await,
            Err(PortableCapabilityError::TransferExhausted)
        ));
        assert_eq!(
            capability
                .portable_capability_snapshot()
                .unwrap()
                .stream_items,
            0
        );

        occupying.abort();
        assert!(occupying.await.unwrap_err().is_cancelled());
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 0
        {
            tokio::task::yield_now().await;
        }
        let retry = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(text_packet("retry")).await }
        });
        while capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders
            != 1
        {
            tokio::task::yield_now().await;
        }
        receiver.grant(1).unwrap();
        retry.await.unwrap().unwrap();
        assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("retry")));
        receiver.close().await.unwrap();
        owned.release().await.unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn release_winning_between_precheck_and_child_admission_refuses_the_child() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("release-race", 4), endpoint)
            .unwrap();
        let mut borrowed = owned.borrow(&capability).unwrap();
        let hook = Arc::new(TestAdmissionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        borrowed.before_admission = Some(hook.clone());
        let invocation = tokio::spawn(async move { borrowed.invoke(packet()).await });
        hook.reached.notified().await;

        owned.release().await.unwrap();
        hook.proceed.notify_one();
        assert!(matches!(
            invocation.await.unwrap(),
            Err(PortableCapabilityError::StaleOccurrence)
        ));
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
        let (semantic, _) = capability.semantic_context().unwrap();
        let state = semantic.root.capabilities.state.lock();
        assert_eq!(state.operations, 0);
        assert_eq!(state.streams, 0);
        drop(state);
        assert!(semantic.fiber.disposables.lock().tokens().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_bilateral_admission_refusal_retains_typed_zero_contender_terminal() {
        let root = Context::new();
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let mut fibers = Vec::new();
        for _ in 0..2 {
            let plugin = CaptureContext(contexts.clone());
            fibers.push(
                root.spawn(PreparedPlugin::from_input(plugin, ()))
                    .await
                    .unwrap(),
            );
        }
        let contexts = contexts.lock().clone();
        let provider = bound(&contexts[0]);
        let consumer = bound(&contexts[1]);
        let calls = Arc::new(AtomicUsize::new(0));
        let endpoint_calls = calls.clone();
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
            let calls = endpoint_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request)
            }
        });
        let owned = provider
            .issue_portable_capability(contract("stream-admission-race", 44), endpoint)
            .unwrap();
        let mut borrowed = owned.borrow(&consumer).unwrap();
        let hook = Arc::new(TestStreamAdmissionHook {
            reached: std::sync::Barrier::new(2),
            proceed: std::sync::Barrier::new(2),
            terminal: Mutex::new(None),
        });
        borrowed.before_stream_admission = Some(hook.clone());

        let open = tokio::task::spawn_blocking(move || borrowed.open_stream(1));
        let reached = hook.clone();
        tokio::task::spawn_blocking(move || reached.reached.wait())
            .await
            .unwrap();
        let terminal = hook
            .terminal
            .lock()
            .clone()
            .expect("StreamState and its terminal receipt exist before bilateral admission");

        fibers[1].dispose().await.unwrap();
        let proceed = hook.clone();
        tokio::task::spawn_blocking(move || proceed.proceed.wait())
            .await
            .unwrap();

        assert!(matches!(
            open.await.unwrap(),
            Err(PortableCapabilityError::StaleGeneration)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let outcome = PortableTerminalReceipt {
            terminal: terminal.clone(),
        }
        .wait_outcome()
        .await
        .unwrap();
        assert_eq!(outcome.winner, PortableTerminalClaim::AdmissionRefused);
        assert_eq!(outcome.contenders, 0);
        assert!(*terminal.journal_released.borrow());
        assert!(terminal.barrier_done.borrow().is_some());
        assert_eq!(
            root.root.capabilities.snapshot(),
            PortableCapabilitySnapshot {
                resources: 1,
                ..Default::default()
            }
        );

        owned.release().await.unwrap();
        fibers[0].dispose().await.unwrap();
        assert_eq!(root.root.capabilities.snapshot(), Default::default());
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }

    #[tokio::test]
    async fn terminal_readiness_observed_after_publication_cannot_lose_wakeup() {
        let terminal = TerminalOccurrence::new();
        terminal.mark_admission_refused();
        terminal.finish_admission(None);
        terminal.install_task(tokio::spawn(async {}));
        terminal.mark_cleaned().await;
        let receipt = PortableTerminalReceipt {
            terminal: Arc::new(terminal),
        };
        tokio::time::timeout(std::time::Duration::from_millis(50), async {
            assert!(receipt.terminal.take_token().await.is_none());
            receipt.terminal.take_task().await.unwrap().await.unwrap();
            receipt.terminal.wait_cleaned().await.unwrap();
            let outcome = receipt.wait_outcome().await.unwrap();
            assert_eq!(outcome.winner, PortableTerminalClaim::AdmissionRefused);
            assert_eq!(outcome.contenders, 0);
        })
        .await
        .expect("published readiness and cleanup state remain observable");
    }

    #[test]
    fn terminal_finalizer_claim_has_exactly_one_winner() {
        let terminal = TerminalOccurrence::new();
        assert!(terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
        assert!(!terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
        assert!(!terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
    }

    #[tokio::test]
    async fn terminal_receipt_freezes_at_barrier_and_ignores_late_contenders() {
        let terminal = Arc::new(TerminalOccurrence::new());
        terminal.finish_admission(None);
        terminal.request_finalizer(PortableTerminalClaim::Completed);
        assert!(terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
        terminal.mark_cleaned_now();
        let receipt = PortableTerminalReceipt {
            terminal: terminal.clone(),
        };
        let first = receipt.clone().wait_outcome().await.unwrap();
        terminal.request_finalizer(PortableTerminalClaim::CallerCancellation);
        assert!(!terminal.claim_finalizer_as(PortableTerminalClaim::CallerCancellation));
        let late = receipt.wait_outcome().await.unwrap();
        assert_eq!(first, late);
        assert_eq!(late.winner, PortableTerminalClaim::Completed);
        assert_eq!(late.contenders, 1);
    }

    #[tokio::test]
    async fn concurrent_terminal_publishers_freeze_one_interleaved_claim_snapshot() {
        let terminal = Arc::new(TerminalOccurrence::new());
        terminal.request_finalizer(PortableTerminalClaim::Completed);
        assert!(terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
        let cleanup_published = Arc::new(tokio::sync::Notify::new());
        let publish_again = Arc::new(tokio::sync::Notify::new());
        let cleanup = {
            let terminal = terminal.clone();
            let cleanup_published = cleanup_published.clone();
            let publish_again = publish_again.clone();
            tokio::spawn(async move {
                terminal.publish_outcome(Ok(()));
                cleanup_published.notify_one();
                publish_again.notified().await;
                terminal.try_publish_barrier();
            })
        };
        cleanup_published.notified().await;
        terminal.request_finalizer(PortableTerminalClaim::CallerCancellation);
        let receipt = PortableTerminalReceipt {
            terminal: terminal.clone(),
        };
        let cloned = receipt.clone();
        terminal.mark_journal_released();
        publish_again.notify_one();
        cleanup.await.unwrap();
        let first = receipt.wait_outcome().await.unwrap();
        terminal.request_finalizer(PortableTerminalClaim::ProviderDisposal);
        let late = cloned.wait_outcome().await.unwrap();
        assert_eq!(first, late);
        assert_eq!(first.winner, PortableTerminalClaim::Completed);
        assert_eq!(first.contenders, 2);
        let state = terminal.terminal_claim.lock();
        assert!(state.finalizer_started);
        assert_eq!(state.retained, Some(first));
    }

    #[tokio::test]
    async fn caller_cancel_and_release_join_the_same_blocked_operation_cleanup() {
        let context = Context::new();
        let capability = bound(&context);
        let started = Arc::new(tokio::sync::Notify::new());
        let endpoint_started = started.clone();
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |_| {
            let started = endpoint_started.clone();
            async move {
                started.notify_one();
                std::future::pending().await
            }
        });
        let owned = capability
            .issue_portable_capability(contract("blocked-operation", 5), endpoint)
            .unwrap();
        let occurrence = owned.occurrence.clone();
        let borrowed = owned.borrow(&capability).unwrap();
        let invocation = tokio::spawn(async move { borrowed.invoke(packet()).await });
        started.notified().await;
        let operation = occurrence
            .state
            .lock()
            .operations
            .values()
            .next()
            .unwrap()
            .clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        operation
            .terminal
            .before_cleaned
            .lock()
            .replace(hook.clone());
        invocation.abort();
        let _ = invocation.await;
        hook.reached.notified().await;
        let release = tokio::spawn(async move { owned.release().await });
        tokio::task::yield_now().await;
        assert!(
            !release.is_finished(),
            "release must join operation cleanup"
        );
        assert_eq!(
            capability.portable_capability_snapshot().unwrap().resources,
            1
        );
        hook.proceed.notify_one();
        release.await.unwrap().unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn stream_close_and_release_join_the_same_blocked_stream_cleanup() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("blocked-stream", 6), endpoint)
            .unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let (_sender, receiver) = borrowed.open_stream(1).unwrap();
        let stream = receiver.state.clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        stream.terminal.before_cleaned.lock().replace(hook.clone());
        let close = tokio::spawn(async move { receiver.close().await });
        hook.reached.notified().await;
        close.abort();
        let _ = close.await;
        let release = tokio::spawn(async move { owned.release().await });
        tokio::task::yield_now().await;
        assert!(!release.is_finished(), "release must join stream cleanup");
        assert_eq!(
            capability.portable_capability_snapshot().unwrap().resources,
            1
        );
        hook.proceed.notify_one();
        release.await.unwrap().unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn explicit_release_and_provider_cleanup_share_one_resource_barrier() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("blocked-resource", 7), endpoint)
            .unwrap();
        let occurrence = owned.occurrence.clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        occurrence
            .terminal
            .before_cleaned
            .lock()
            .replace(hook.clone());
        let (semantic, _) = capability.semantic_context().unwrap();
        let token = occurrence.terminal.take_token().await.unwrap();
        let cleanup = semantic.fiber.remove_disposable(token).unwrap();
        let provider_cleanup =
            tokio::spawn(
                async move { crate::effect::execute_cleanup(cleanup).await.finish().await },
            );
        hook.reached.notified().await;
        let release = tokio::spawn(async move { owned.release().await });
        tokio::task::yield_now().await;
        assert!(!release.is_finished());
        assert!(!provider_cleanup.is_finished());
        assert_eq!(
            capability.portable_capability_snapshot().unwrap().resources,
            1
        );
        hook.proceed.notify_one();
        assert!(matches!(
            release.await.unwrap(),
            Err(PortableCapabilityError::StaleOccurrence)
        ));
        assert!(provider_cleanup.await.unwrap().is_none());
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn release_drops_claimed_owner_cleanup_after_every_commit_guard() {
        struct DropProbe {
            owner: Arc<Fiber>,
            occurrence: Arc<PortableCapabilityOccurrence>,
            unlocked: Arc<AtomicBool>,
        }

        impl Drop for DropProbe {
            fn drop(&mut self) {
                let gate = self.owner.service_mutation_gate.try_lock();
                let journal = self.owner.disposables.try_lock();
                let state = self.occurrence.state.try_lock();
                self.unlocked.store(
                    gate.is_some() && journal.is_some() && state.is_some(),
                    Ordering::SeqCst,
                );
            }
        }

        let context = Context::new();
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let owner = owned.owner.upgrade().unwrap();
        let unlocked = Arc::new(AtomicBool::new(false));
        let probe = DropProbe {
            owner: owner.clone(),
            occurrence: owned.occurrence.clone(),
            unlocked: unlocked.clone(),
        };
        let replacement = crate::effect::sync_cleanup(move || {
            let _ = &probe;
        });
        let original = match owner.replace_disposable(owned.owner_token, replacement) {
            Ok(cleanup) => cleanup,
            Err(_) => panic!("owner cleanup must remain generation-owned"),
        };
        drop(original);

        owned.release().await.unwrap();
        assert!(
            unlocked.load(Ordering::SeqCst),
            "claimed cleanup destruction must run after gates, journal, and occurrence state unlock"
        );
    }

    #[tokio::test]
    async fn release_losing_final_commit_joins_the_occurrence_terminal_barrier() {
        let context = Context::new();
        let capability = bound(&context);
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let admission = Arc::new(TestAdmissionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        owned
            .occurrence
            .before_release_admission
            .lock()
            .replace(admission.clone());
        let terminal = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        owned
            .occurrence
            .terminal
            .before_cleaned
            .lock()
            .replace(terminal.clone());

        let release = tokio::spawn(async move { owned.release().await });
        admission.reached.notified().await;
        let close = tokio::spawn(async move { capability.dispose_generation().await });
        terminal.reached.notified().await;
        admission.proceed.notify_one();
        tokio::task::yield_now().await;
        assert!(
            !release.is_finished(),
            "a stale final commit must still join the exact terminal barrier"
        );
        assert!(!close.is_finished());

        terminal.proceed.notify_one();
        close.await.unwrap().unwrap();
        assert!(matches!(
            release.await.unwrap(),
            Err(PortableCapabilityError::StaleOccurrence)
        ));
    }

    #[tokio::test]
    async fn distinct_stale_owner_classification_survives_later_provider_close() {
        let root = Context::new();
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let mut fibers = Vec::new();
        for _ in 0..2 {
            let plugin = CaptureContext(contexts.clone());
            fibers.push(
                root.spawn(PreparedPlugin::from_input(plugin, ()))
                    .await
                    .unwrap(),
            );
        }
        let contexts = contexts.lock().clone();
        let provider = bound(&contexts[0]);
        let destination = bound(&contexts[1]);
        let contract = contract("distinct-stale-owner", 41);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = provider
            .issue_portable_capability(contract.clone(), endpoint)
            .unwrap();
        let (_, owned) = match owned
            .stage_transfer(packet())
            .commit(&destination, &contract)
        {
            Ok(value) => value,
            Err(_) => panic!("destination must accept the exact owner transfer"),
        };
        let classification = Arc::new(TestAdmissionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        owned
            .occurrence
            .after_release_consumer_inactive
            .lock()
            .replace(classification.clone());
        let before_commit = Arc::new(TestAdmissionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        owned
            .occurrence
            .before_release_admission
            .lock()
            .replace(before_commit.clone());

        let owner_cleanup = Arc::new(TestAdmissionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        let owner_cleanup_task = owner_cleanup.clone();
        let _owner_registration = contexts[1]
            .effect(move || {
                let hook = owner_cleanup_task.clone();
                async move {
                    hook.reached.notify_one();
                    hook.proceed.notified().await;
                }
            })
            .unwrap();
        let provider_cleanup = Arc::new(TestAdmissionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        let provider_cleanup_task = provider_cleanup.clone();
        let _provider_registration = contexts[0]
            .effect(move || {
                let hook = provider_cleanup_task.clone();
                async move {
                    hook.reached.notify_one();
                    hook.proceed.notified().await;
                }
            })
            .unwrap();

        let release = tokio::spawn(async move { owned.release().await });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            before_commit.reached.notified(),
        )
        .await
        .expect("release must finish its precheck before owner closure");
        let owner_dispose = tokio::spawn({
            let owner = fibers[1].clone();
            async move { owner.dispose().await }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            owner_cleanup.reached.notified(),
        )
        .await
        .expect("owner disposal must reach the later cleanup");
        before_commit.proceed.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            classification.reached.notified(),
        )
        .await
        .expect("release must observe authoritative ConsumerInactive");
        let provider_dispose = tokio::spawn({
            let provider = fibers[0].clone();
            async move { provider.dispose().await }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            provider_cleanup.reached.notified(),
        )
        .await
        .expect("provider disposal must reach the later cleanup");
        classification.proceed.notify_one();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), release)
                .await
                .expect("stale owner classification must not wait for provider cleanup")
                .unwrap(),
            Err(PortableCapabilityError::StaleOwnerGeneration)
        ));
        assert!(!provider_dispose.is_finished());

        provider_cleanup.proceed.notify_one();
        owner_cleanup.proceed.notify_one();
        provider_dispose.await.unwrap().unwrap();
        owner_dispose.await.unwrap().unwrap();
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }

    #[tokio::test]
    async fn abandoned_call_recovery_releases_every_staged_owner() {
        let context = Context::new();
        let capability = bound(&context);
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let completion = owned.completion_receipt();
        let envelope = match PortableCallEnvelope::new(packet())
            .attach_transfer(owned.stage_transfer(packet()))
        {
            Ok(envelope) => envelope,
            Err(_) => panic!("unique staged owner must attach"),
        };
        drop(PortableCallRecovery::new(envelope));

        tokio::time::timeout(std::time::Duration::from_secs(5), completion.wait())
            .await
            .expect("dropping refused-call recovery must complete cleanup")
            .unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default(),
            "dropping refused-call recovery must retain drop-means-release semantics"
        );
    }

    #[tokio::test]
    async fn call_recovery_preserves_ordered_transfer_and_borrow_claims() {
        let context = Context::new();
        let first = issued(&context, Arc::new(AtomicUsize::new(0)));
        let second = issued(&context, Arc::new(AtomicUsize::new(0)));
        let borrowed = issued(&context, Arc::new(AtomicUsize::new(0)));
        let expected = [
            first.occurrence(),
            second.occurrence(),
            borrowed.occurrence(),
        ];
        let envelope = PortableCallEnvelope::new(packet());
        let envelope = envelope
            .attach_transfer(first.stage_transfer(packet()))
            .ok()
            .unwrap();
        let envelope = envelope
            .attach_transfer(second.stage_transfer(packet()))
            .ok()
            .unwrap();
        let envelope = envelope
            .attach_borrow(borrowed.stage_borrow())
            .ok()
            .unwrap();

        let (_, transfers, borrows) = PortableCallRecovery::new(envelope)
            .into_parts()
            .ok()
            .expect("owner/borrow recovery has no stream halves");
        assert_eq!(
            transfers
                .iter()
                .map(|transfer| {
                    transfer
                        .owner
                        .as_ref()
                        .expect("recovery transfer retains owner")
                        .occurrence()
                })
                .collect::<Vec<_>>(),
            expected[..2]
        );
        assert_eq!(
            borrows
                .iter()
                .map(|claim| claim.occurrence.id)
                .collect::<Vec<_>>(),
            expected[2..]
        );
        for transfer in transfers {
            let (_, owner) = transfer.rollback();
            owner.release().await.unwrap();
        }
        borrowed.release().await.unwrap();
    }

    #[tokio::test]
    async fn release_winner_survives_caller_cancellation_and_publishes_cleanup() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability(contract("cancelled-release", 8), endpoint)
            .unwrap();
        let occurrence = owned.occurrence.clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        occurrence
            .terminal
            .before_cleaned
            .lock()
            .replace(hook.clone());
        let release = tokio::spawn(async move { owned.release().await });
        hook.reached.notified().await;
        release.abort();
        let _ = release.await;
        let waiter = tokio::spawn(async move { occurrence.close().await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        assert_eq!(
            capability.portable_capability_snapshot().unwrap().resources,
            1
        );
        hook.proceed.notify_one();
        waiter.await.unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn successful_operation_cleanup_survives_invoker_cancellation() {
        let context = Context::new();
        let capability = bound(&context);
        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let endpoint_entered = entered.clone();
        let endpoint_proceed = proceed.clone();
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
            let entered = endpoint_entered.clone();
            let proceed = endpoint_proceed.clone();
            async move {
                entered.notify_one();
                proceed.notified().await;
                Ok(request)
            }
        });
        let owned = capability
            .issue_portable_capability(contract("completed-operation", 9), endpoint)
            .unwrap();
        let occurrence = owned.occurrence.clone();
        let borrowed = owned.borrow(&capability).unwrap();
        let invocation = tokio::spawn(async move { borrowed.invoke(packet()).await });
        entered.notified().await;
        let operation = occurrence
            .state
            .lock()
            .operations
            .values()
            .next()
            .unwrap()
            .clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        operation
            .terminal
            .before_cleaned
            .lock()
            .replace(hook.clone());
        proceed.notify_one();
        hook.reached.notified().await;
        invocation.abort();
        let _ = invocation.await;
        let release = tokio::spawn(async move { owned.release().await });
        tokio::task::yield_now().await;
        assert!(!release.is_finished());
        assert_eq!(
            capability
                .portable_capability_snapshot()
                .unwrap()
                .operations,
            1
        );
        hook.proceed.notify_one();
        release.await.unwrap().unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn terminal_receipt_waits_for_cleanup_and_journal_replacement_release() {
        let context = Context::new();
        let capability = bound(&context);
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let borrowed = owned.borrow(&capability).unwrap();
        let started = borrowed.start(packet()).await.unwrap();
        let receipt = started.completion_receipt();
        let operation = owned
            .occurrence
            .state
            .lock()
            .operations
            .values()
            .next()
            .unwrap()
            .clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        operation
            .terminal
            .before_journal_released
            .lock()
            .replace(hook.clone());
        drop(started);
        hook.reached.notified().await;
        assert!(operation.terminal.cleanup_done.borrow().is_some());
        assert!(!*operation.terminal.journal_released.borrow());
        let receipt_waiter = tokio::spawn(receipt.wait());
        tokio::task::yield_now().await;
        assert!(!receipt_waiter.is_finished());
        let release = tokio::spawn(async move { owned.release().await });
        tokio::task::yield_now().await;
        assert!(!release.is_finished());
        hook.proceed.notify_one();
        receipt_waiter.await.unwrap().unwrap();
        release.await.unwrap().unwrap();
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn receipt_waits_until_provider_owned_cleanup_returns_to_its_drain() {
        let context = Context::new();
        let capability = bound(&context);
        let provider_control = capability.clone();
        let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
        let ledger = owned.occurrence.ledger.upgrade().unwrap();
        let borrowed = owned.borrow(&capability).unwrap();
        let started = borrowed.start(packet()).await.unwrap();
        let receipt = started.completion_receipt();
        let operation = owned
            .occurrence
            .state
            .lock()
            .operations
            .values()
            .next()
            .unwrap()
            .clone();
        let hook = Arc::new(crate::effect::EffectTestCompletionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        operation
            .terminal
            .provider_cleanup_receipt
            .lock()
            .as_ref()
            .unwrap()
            .install_test_completion_hook(hook.clone());
        let provider_cleanup =
            tokio::spawn(async move { provider_control.dispose_generation().await });
        hook.reached.notified().await;
        assert!(operation.terminal.cleanup_done.borrow().is_some());
        assert!(!*operation.terminal.journal_released.borrow());
        drop(started);
        let receipt_waiter = tokio::spawn(receipt.wait());
        tokio::task::yield_now().await;
        assert!(!receipt_waiter.is_finished());
        assert!(!provider_cleanup.is_finished());
        hook.proceed.notify_one();
        provider_cleanup.await.unwrap().unwrap();
        receipt_waiter.await.unwrap().unwrap();
        drop(owned);
        assert_eq!(ledger.snapshot(), Default::default());
    }

    #[tokio::test]
    async fn resource_cleanup_error_publishes_once_and_unblocks_every_waiter() {
        let context = Context::new();
        let capability = bound(&context);
        let endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|request| async move { Ok(request) });
        let owned = capability
            .issue_portable_capability_with_cleanup(
                contract("resource-error", 10),
                endpoint.clone(),
                PortableCapabilityCleanup::new(|| async {
                    Err::<(), _>(std::io::Error::other("resource cleanup refused"))
                }),
            )
            .unwrap();
        let occurrence = owned.occurrence.clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        occurrence
            .terminal
            .before_cleaned
            .lock()
            .replace(hook.clone());
        let release = tokio::spawn(async move { owned.release().await });
        hook.reached.notified().await;
        let competing = {
            let occurrence = occurrence.clone();
            tokio::spawn(async move { occurrence.close().await })
        };
        let outcome_waiter = {
            let terminal = occurrence.terminal.clone();
            tokio::spawn(async move { terminal.wait_cleaned().await })
        };
        tokio::task::yield_now().await;
        assert!(!release.is_finished());
        assert!(!competing.is_finished());
        hook.proceed.notify_one();
        let failure = match release.await.unwrap() {
            Err(PortableCapabilityError::Cleanup { failure }) => failure,
            other => panic!("unexpected resource cleanup result: {other:?}"),
        };
        assert_eq!(
            failure.kind(),
            crate::effect::EffectFailureKind::ReturnedError
        );
        assert_eq!(failure.diagnostic(), "resource cleanup refused");
        let waiter_failure = outcome_waiter.await.unwrap().unwrap_err();
        assert!(Arc::ptr_eq(&failure, &waiter_failure));
        competing.await.unwrap();
        assert_eq!(
            occurrence.terminal.failure_reports.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );

        let healthy = capability
            .issue_portable_capability(contract("healthy-peer", 11), endpoint)
            .unwrap();
        assert_eq!(
            healthy
                .borrow(&capability)
                .unwrap()
                .invoke(packet())
                .await
                .unwrap(),
            packet()
        );
        healthy.release().await.unwrap();
    }

    #[tokio::test]
    async fn child_cleanup_panic_publishes_once_and_provider_waiter_finishes() {
        let context = Context::new();
        let capability = bound(&context);
        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let endpoint_entered = entered.clone();
        let endpoint_proceed = proceed.clone();
        let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
            let entered = endpoint_entered.clone();
            let proceed = endpoint_proceed.clone();
            async move {
                entered.notify_one();
                proceed.notified().await;
                Ok(request)
            }
        });
        let owned = capability
            .issue_portable_capability(contract("child-panic", 12), endpoint)
            .unwrap();
        let occurrence = owned.occurrence.clone();
        let borrowed = owned.borrow(&capability).unwrap();
        let invocation = tokio::spawn(async move {
            borrowed
                .invoke_with_cleanup(
                    packet(),
                    PortableCapabilityCleanup::new(|| async {
                        panic!("child cleanup panic");
                        #[allow(unreachable_code)]
                        Ok::<(), std::io::Error>(())
                    }),
                )
                .await
        });
        entered.notified().await;
        let operation = occurrence
            .state
            .lock()
            .operations
            .values()
            .next()
            .unwrap()
            .clone();
        let hook = Arc::new(TestTerminalHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        operation
            .terminal
            .before_cleaned
            .lock()
            .replace(hook.clone());
        proceed.notify_one();
        hook.reached.notified().await;
        let release = tokio::spawn(async move { owned.release().await });
        // Closing takes the child work set under this same lock. Wait for
        // that claim before allowing the failed child to retire itself.
        while occurrence.state.lock().open {
            tokio::task::yield_now().await;
        }
        assert!(!invocation.is_finished());
        assert!(!release.is_finished());
        hook.proceed.notify_one();
        let failure = match invocation.await.unwrap() {
            Err(PortableCapabilityError::Cleanup { failure }) => failure,
            other => panic!("unexpected child cleanup result: {other:?}"),
        };
        assert_eq!(failure.kind(), crate::effect::EffectFailureKind::Panic);
        assert_eq!(failure.diagnostic(), "child cleanup panic");
        let release_failure = match release.await.unwrap() {
            Err(PortableCapabilityError::Cleanup { failure }) => failure,
            other => panic!("unexpected propagated child cleanup result: {other:?}"),
        };
        assert!(Arc::ptr_eq(&failure, &release_failure));
        assert_eq!(
            operation.terminal.failure_reports.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            occurrence.terminal.failure_reports.load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            capability.portable_capability_snapshot().unwrap(),
            Default::default()
        );
    }
}
