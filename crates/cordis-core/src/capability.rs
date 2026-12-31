//! Experimental Core-owned portable capability occurrences.
//!
//! Value packets remain cloneable values. Non-copyable authority crosses the
//! executor seam only as an owned claim in [`PortableCapabilityEnvelope`].

use crate::context::ForeignContextCapability;
use crate::fiber::{Fiber, GenerationId};
use crate::service::{PortableContract, PortableServiceFailure, ValuePacket, ValuePacketError};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

mod call;
mod stream;
mod terminal;

pub(crate) use call::PreparedPortableCall;
pub use call::{
    PortableAdmittedCall, PortableCallEnvelope, PortableCallRecovery, PortableCapabilityBorrowClaim,
};
use stream::StreamState;
pub use stream::{
    PortableStreamReceiver, PortableStreamReceiverTransfer, PortableStreamSender,
    PortableStreamSenderTransfer,
};
use terminal::TerminalOccurrence;
pub use terminal::{PortableTerminalClaim, PortableTerminalOutcome, PortableTerminalReceipt};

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
            crate::test_barrier_wait(&probe.reached);
            crate::test_barrier_wait(&probe.resume);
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
    pub(crate) wait_graph: Arc<crate::service::PortableWaitGraph>,
    state: Mutex<PortableCapabilityLedgerState>,
    revision: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
pub(super) struct PortableCapabilityLedgerState {
    next_occurrence: u64,
    resources: usize,
    operations: usize,
    streams: usize,
    pub(super) stream_items: usize,
    pub(super) stream_credits: usize,
    waiting_senders: usize,
    waiting_receivers: usize,
}

impl PortableCapabilityLedgerState {
    pub(super) fn inc_resources(&mut self) {
        self.resources = self
            .resources
            .checked_add(1)
            .expect("portable capability resources counter overflow");
    }

    pub(super) fn dec_resources(&mut self) {
        self.resources = self
            .resources
            .checked_sub(1)
            .expect("portable capability resources counter underflow");
    }

    pub(super) fn try_inc_operations(&mut self) -> bool {
        let Some(next) = self.operations.checked_add(1) else {
            return false;
        };
        self.operations = next;
        true
    }

    pub(super) fn dec_operations(&mut self) {
        self.operations = self
            .operations
            .checked_sub(1)
            .expect("portable capability operations counter underflow");
    }

    pub(super) fn try_open_stream(&mut self, initial_credit: usize) -> bool {
        let Some(streams) = self.streams.checked_add(1) else {
            return false;
        };
        let Some(credits) = self.stream_credits.checked_add(initial_credit) else {
            return false;
        };
        self.streams = streams;
        self.stream_credits = credits;
        true
    }

    pub(super) fn close_stream(&mut self, credits: usize, items: usize) {
        let (_, next_credits, next_items) = stream::step_stream_credit_conservation(
            credits,
            self.stream_credits,
            self.stream_items,
            stream::STREAM_CREDIT_OP_CLOSE_DRAIN,
            items,
        )
        .expect("portable capability stream close drain underflow");
        self.stream_credits = next_credits;
        self.stream_items = next_items;
        self.streams = self
            .streams
            .checked_sub(1)
            .expect("portable capability streams counter underflow");
    }

    pub(super) fn consume_credit_for_item(&mut self) {
        let (_, next_credits, next_items) = stream::step_stream_credit_conservation(
            1,
            self.stream_credits,
            self.stream_items,
            stream::STREAM_CREDIT_OP_COMMIT_SEND,
            1,
        )
        .expect("portable capability stream credit conservation violated");
        self.stream_credits = next_credits;
        self.stream_items = next_items;
    }

    pub(super) fn dec_stream_items(&mut self) {
        let (_, next_credits, next_items) = stream::step_stream_credit_conservation(
            0,
            self.stream_credits,
            self.stream_items,
            stream::STREAM_CREDIT_OP_CONSUME_ITEM,
            1,
        )
        .expect("portable capability stream_items counter underflow");
        self.stream_credits = next_credits;
        self.stream_items = next_items;
    }

    pub(super) fn inc_waiting_senders(&mut self) {
        self.waiting_senders = self
            .waiting_senders
            .checked_add(1)
            .expect("portable capability waiting_senders counter overflow");
    }

    pub(super) fn dec_waiting_senders(&mut self) {
        self.waiting_senders = self
            .waiting_senders
            .checked_sub(1)
            .expect("portable capability waiting_senders counter underflow");
    }

    pub(super) fn inc_waiting_receivers(&mut self) {
        self.waiting_receivers = self
            .waiting_receivers
            .checked_add(1)
            .expect("portable capability waiting_receivers counter overflow");
    }

    pub(super) fn dec_waiting_receivers(&mut self) {
        self.waiting_receivers = self
            .waiting_receivers
            .checked_sub(1)
            .expect("portable capability waiting_receivers counter underflow");
    }
}

impl Default for PortableCapabilityLedger {
    fn default() -> Self {
        Self {
            wait_graph: Arc::default(),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
/// Opaque Runtime-local identity of one portable capability occurrence.
pub struct PortableCapabilityOccurrenceId(u64);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
/// Failure at the Core portable-capability seam.
pub enum PortableCapabilityError {
    /// The executor did not bind the capability generation to an execution domain.
    #[error("the portable capability execution domain is not bound")]
    ExecutionDomainUnbound,
    /// A serialized executor would have to re-enter its own active generation.
    #[error("the portable capability cannot re-enter its serialized provider generation")]
    ExecutionDomainReentryUnsupported,
    /// A native adapter requires a reentrant execution domain.
    #[error("the Context is already bound to a serialized execution domain")]
    ExecutionDomainBindingConflict,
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

fn classify_bilateral<E>(error: crate::gated::BilateralGatedError<E>) -> PortableCapabilityError {
    match error {
        crate::gated::BilateralGatedError::ConsumerInactive => {
            PortableCapabilityError::StaleGeneration
        }
        crate::gated::BilateralGatedError::ProviderInactive
        | crate::gated::BilateralGatedError::OwnerObligationLost
        | crate::gated::BilateralGatedError::PublishRefused(_) => {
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
        let claimed = self
            .terminal
            .claim_finalizer_as(PortableTerminalClaim::ProviderDisposal);
        debug_assert!(claimed);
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
            ledger.update(PortableCapabilityLedgerState::dec_resources);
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
    /// Check whether cleanup is owned by this exact executor domain.
    #[doc(hidden)]
    pub fn is_provided_by(&self, domain: &crate::service::PortableExecutionDomain) -> bool {
        self.occurrence.provider_domain.same_identity(domain)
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
        let mut claim_ids = BTreeSet::new();
        claim_ids.insert(self.occurrence.id);
        Ok(PortableCapabilityEnvelope {
            value,
            value_validated: AtomicBool::new(false),
            claims: vec![self],
            claim_ids,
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

    /// Stage this owner for a multi-claim [`PortableCallEnvelope`] without
    /// cloning or allocating a placeholder [`ValuePacket`].
    pub fn stage_call_transfer(self) -> PortableCapabilityTransfer {
        PortableCapabilityTransfer {
            value: ValuePacket {
                root: 0,
                nodes: Vec::new(),
            },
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
        if let Some(outcome) = self.occurrence.terminal.barrier_outcome() {
            outcome.map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        let owner_domain = self
            .owner_generation
            .portable_domain()
            .ok_or(PortableCapabilityError::ExecutionDomainUnbound)?;
        // A serialized caller cannot wait on its own executor, including when
        // provider retirement has already claimed the cleanup callback.
        if !self.occurrence.provider_domain.admits(owner_domain) {
            return Err(PortableCapabilityError::ExecutionDomainReentryUnsupported);
        }
        let _wait = self
            .occurrence
            .ledger
            .upgrade()
            .map(|ledger| {
                ledger
                    .wait_graph
                    .reserve(owner_domain, [self.occurrence.provider_domain.clone()])
            })
            .transpose()
            .map_err(|()| PortableCapabilityError::ExecutionDomainReentryUnsupported)?;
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
        };
        let owner_cleanup = match crate::gated::claim_gated_bilateral_generation(
            &owner,
            &self.owner_generation,
            &provider,
            &self.occurrence.provider_generation,
            self.owner_token,
            &mut admission,
        ) {
            Ok((cleanup, ())) => cleanup,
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
            Err(
                crate::gated::BilateralGatedError::OwnerObligationLost
                | crate::gated::BilateralGatedError::PublishRefused(_),
            ) => {
                self.occurrence
                    .terminal
                    .wait_barrier()
                    .await
                    .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
                return Err(PortableCapabilityError::StaleOccurrence);
            }
        };
        drop(owner_cleanup);
        self.occurrence
            .terminal
            .request_finalizer(PortableTerminalClaim::CallerCancellation);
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

    /// Detached release used by [`PortableCapabilityTransfer::drop`] (`AP-66`):
    /// runs on a framework completion task without the synchronous caller
    /// re-entry gate so serialized execution domains cannot stall cleanup.
    pub(crate) async fn release_detached(self) -> Result<(), PortableCapabilityError> {
        if let Some(outcome) = self.occurrence.terminal.barrier_outcome() {
            outcome.map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
            return Err(PortableCapabilityError::StaleOccurrence);
        }
        let Some(owner) = self.owner.upgrade() else {
            return Err(PortableCapabilityError::StaleOwnerGeneration);
        };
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
        let mut admission = CapabilityReleaseAdmission {
            occurrence: &self.occurrence,
            claim: self.claim,
        };
        let owner_cleanup = match crate::gated::claim_gated_bilateral_generation(
            &owner,
            &self.owner_generation,
            &provider,
            &self.occurrence.provider_generation,
            self.owner_token,
            &mut admission,
        ) {
            Ok((cleanup, ())) => cleanup,
            Err(_) => {
                self.occurrence
                    .terminal
                    .wait_barrier()
                    .await
                    .map_err(|failure| PortableCapabilityError::Cleanup { failure })?;
                return Err(PortableCapabilityError::StaleOccurrence);
            }
        };
        drop(owner_cleanup);
        self.occurrence
            .terminal
            .request_finalizer(PortableTerminalClaim::CallerCancellation);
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
        let (root, fiber, generation) = consumer
            .runtime_parts()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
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
}

impl crate::gated::PublishStep for CapabilityReleaseAdmission<'_> {
    type Output = ();
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let state = self.occurrence.state.lock();
        if !state.open || state.owner_claim != self.claim {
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
        let value = std::mem::replace(
            &mut self.value,
            ValuePacket {
                root: 0,
                nodes: Vec::new(),
            },
        );
        (value, owner)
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
        let (consumer_root, destination_fiber, destination_generation) =
            match destination.runtime_parts() {
                Ok(parts) => parts,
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
            type Output = ();
            type Error = crate::gated::PublishRefused;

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
            Ok((token, ())) => token,
            Err(error) => {
                let error = step.refused.unwrap_or(match error {
                    crate::gated::TransferGatedError::SourceInactive
                    | crate::gated::TransferGatedError::SourceObligationLost => {
                        PortableCapabilityError::StaleOwnerGeneration
                    }
                    crate::gated::TransferGatedError::CallerInactive
                    | crate::gated::TransferGatedError::DestinationInactive => {
                        PortableCapabilityError::StaleDestinationGeneration
                    }
                    crate::gated::TransferGatedError::ProviderInactive => {
                        PortableCapabilityError::StaleOccurrence
                    }
                    crate::gated::TransferGatedError::PublishRefused(_) => {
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
        let value = std::mem::replace(
            &mut self.value,
            ValuePacket {
                root: 0,
                nodes: Vec::new(),
            },
        );
        Ok((value, owner))
    }
}

impl Drop for PortableCapabilityTransfer {
    fn drop(&mut self) {
        let Some(owner) = self.owner.take() else {
            return;
        };
        let binding = owner
            .owner
            .upgrade()
            .map(|fiber| fiber.runtime_binding())
            .unwrap_or_else(crate::runtime::RuntimeBinding::shared_unattached);
        binding.spawn_completion(async move {
            let _ = owner.release_detached().await;
        });
    }
}

/// Non-cloneable value plus explicit owned capability-transfer claims.
pub struct PortableCapabilityEnvelope {
    value: ValuePacket,
    value_validated: AtomicBool,
    claims: Vec<PortableCapabilityOwned>,
    claim_ids: BTreeSet<PortableCapabilityOccurrenceId>,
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

    fn ensure_value_validated(&self) -> Result<(), PortableCapabilityError> {
        if !self.value_validated.load(Ordering::Acquire) {
            self.value.validate()?;
            self.value_validated.store(true, Ordering::Release);
        }
        Ok(())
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
        if self.claim_ids.contains(&claim.occurrence.id) {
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
        self.claim_ids.insert(claim.occurrence.id);
        self.claims.push(claim);
        Ok(self)
    }

    /// Validate the complete value graph and every owned claim before callbacks.
    pub fn validate(&self) -> Result<(), PortableCapabilityError> {
        self.ensure_value_validated()?;
        if self.claim_ids.len() != self.claims.len() {
            return Err(PortableCapabilityError::DuplicateOwnedClaim);
        }
        for claim in &self.claims {
            claim.owner_parts()?;
            claim.occurrence.validate_owner(claim.claim)?;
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
        self,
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
        Ok((self.value, self.claims))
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
        if let Some(ledger) = self.ledger.upgrade() {
            ledger.update(PortableCapabilityLedgerState::dec_operations);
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
        let binding = control
            .provider
            .upgrade()
            .map(|fiber| fiber.runtime_binding())
            .unwrap_or_else(crate::runtime::RuntimeBinding::shared_unattached);
        binding.spawn_completion(async move {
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
        let wait = ledger
            .wait_graph
            .reserve(
                &self.consumer_domain,
                [self.occurrence.provider_domain.clone()],
            )
            .map_err(|()| PortableCapabilityError::ExecutionDomainReentryUnsupported)?;
        let control = Arc::new(PortableOperationControl {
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
        };
        let admission = crate::gated::push_gated_bilateral_generation_classified(
            &consumer,
            &self.consumer_generation,
            &provider,
            &self.occurrence.provider_generation,
            cleanup,
            &mut step,
        );
        let (token, ()) = match admission {
            Ok(token) => token,
            Err(error) => {
                control.terminal.mark_admission_refused();
                control.terminal.finish_admission(None);
                control.terminal.mark_cleaned_now();
                return Err(classify_bilateral(error));
            }
        };
        control.terminal.finish_admission(Some(token));
        let guard = PortableOperationGuard(Some(control.clone()));
        let endpoint = self.occurrence.endpoint.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let binding = provider.runtime_binding();
        let task = binding.spawn_completion(async move {
            let _wait = wait;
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
}

struct CapabilityAdmission<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    operation: &'a Arc<PortableOperationControl>,
}

impl crate::gated::PublishStep for CapabilityAdmission<'_> {
    type Output = ();
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let mut state = self.occurrence.state.lock();
        if !state.open {
            return Err(crate::gated::PublishRefused);
        }
        let Some(ledger) = self.occurrence.ledger.upgrade() else {
            return Err(crate::gated::PublishRefused);
        };
        let mut counts = ledger.state.lock();
        let child = state
            .next_child
            .checked_add(1)
            .ok_or(crate::gated::PublishRefused)?;
        if !counts.try_inc_operations() {
            return Err(crate::gated::PublishRefused);
        }
        state.next_child = child;
        // Keep the child joinable by parent release until its journal settles.
        let parent = Arc::downgrade(self.occurrence);
        self.operation.terminal.before_barrier(move || {
            if let Some(parent) = parent.upgrade() {
                parent.remove_operation(child);
            }
        });
        state.operations.insert(child, self.operation.clone());
        Ok(())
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
        let (root, provider, generation) = self
            .runtime_parts()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        let provider_domain = self
            .portable_execution_domain()
            .map_err(|error| match error {
                crate::service::PortableServiceError::ExecutionDomainUnbound => {
                    PortableCapabilityError::ExecutionDomainUnbound
                }
                _ => PortableCapabilityError::StaleGeneration,
            })?;
        let ledger = &root.capabilities;
        let id = ledger
            .next_occurrence()
            .ok_or(PortableCapabilityError::IdentityExhausted)?;
        let claim = 1;
        let terminal = Arc::new(TerminalOccurrence::new());
        terminal.install_cleanup(cleanup);
        let occurrence = Arc::new(PortableCapabilityOccurrence {
            id,
            ledger: Arc::downgrade(ledger),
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
            type Output = ();
            type Error = crate::gated::PublishRefused;

            fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
                self.occurrence.state.lock().open = true;
                self.ledger
                    .update(PortableCapabilityLedgerState::inc_resources);
                Ok(())
            }
        }
        let mut step = Issue {
            occurrence: &occurrence,
            ledger,
        };
        // Test-only scheduling point immediately before the authoritative
        // exact-generation gate/journal commit. It owns no framework lock.
        probe_capability_issue_admission();
        let (owner_token, resource_token, ()) = crate::gated::push_gated_generation_pair(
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
        let (root, _, _) = self
            .runtime_parts()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        Ok(root.capabilities.snapshot())
    }

    /// Await one exact retained stream-waiter checkpoint without polling.
    #[doc(hidden)]
    pub async fn wait_for_portable_stream_waiters(
        &self,
        waiting_senders: usize,
        waiting_receivers: usize,
    ) -> Result<PortableCapabilitySnapshot, PortableCapabilityError> {
        let (root, _, _) = self
            .runtime_parts()
            .map_err(|_| PortableCapabilityError::StaleGeneration)?;
        Ok(root
            .capabilities
            .wait_checkpoint(waiting_senders, waiting_receivers)
            .await)
    }
}

#[cfg(test)]
mod invariant_tests;
#[cfg(test)]
mod tests;
