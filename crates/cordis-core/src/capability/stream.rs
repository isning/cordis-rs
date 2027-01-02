//! Own stream credit, queues, waiters, and generation-bound half authority.

#[cfg(verus)]
use vstd::prelude::*;

/// Stream credit accounting operation: grant `delta` receiver credits.
pub(crate) const STREAM_CREDIT_OP_GRANT: u8 = 0;
/// Stream credit accounting operation: consume 1 credit and enqueue 1 item on send.
pub(crate) const STREAM_CREDIT_OP_COMMIT_SEND: u8 = 1;
/// Stream credit accounting operation: dequeue 1 item on receive.
pub(crate) const STREAM_CREDIT_OP_CONSUME_ITEM: u8 = 2;
/// Stream credit accounting operation: drain `local_credits` and `delta` queued items on close.
pub(crate) const STREAM_CREDIT_OP_CLOSE_DRAIN: u8 = 3;

#[cfg(verus)]
verus! {

/// Mathematical admissibility predicate for stream credit & item conservation transitions.
pub open spec fn spec_stream_credit_step_admissible(
    local_credits: usize,
    ledger_credits: usize,
    ledger_items: usize,
    op: u8,
    delta: usize,
) -> bool {
    if op == 0u8 {
        (local_credits as int) + (delta as int) <= (usize::MAX as int)
            && (ledger_credits as int) + (delta as int) <= (usize::MAX as int)
    } else if op == 1u8 {
        local_credits >= 1
            && ledger_credits >= 1
            && (ledger_items as int) + 1 <= (usize::MAX as int)
    } else if op == 2u8 {
        ledger_items >= 1
    } else if op == 3u8 {
        ledger_credits >= local_credits && ledger_items >= delta
    } else {
        false
    }
}

/// Mathematical post-state relation for stream credit & item conservation transitions.
pub open spec fn spec_stream_credit_step_post(
    local_credits: usize,
    ledger_credits: usize,
    ledger_items: usize,
    op: u8,
    delta: usize,
    next_local: usize,
    next_ledger_credits: usize,
    next_ledger_items: usize,
) -> bool {
    if op == 0u8 {
        (next_local as int) == (local_credits as int) + (delta as int)
            && (next_ledger_credits as int) == (ledger_credits as int) + (delta as int)
            && next_ledger_items == ledger_items
    } else if op == 1u8 {
        (next_local as int) == (local_credits as int) - 1
            && (next_ledger_credits as int) == (ledger_credits as int) - 1
            && (next_ledger_items as int) == (ledger_items as int) + 1
            && (next_ledger_credits as int) + (next_ledger_items as int)
                == (ledger_credits as int) + (ledger_items as int)
    } else if op == 2u8 {
        next_local == local_credits
            && next_ledger_credits == ledger_credits
            && (next_ledger_items as int) == (ledger_items as int) - 1
    } else if op == 3u8 {
        next_local == 0usize
            && (next_ledger_credits as int) == (ledger_credits as int) - (local_credits as int)
            && (next_ledger_items as int) == (ledger_items as int) - (delta as int)
    } else {
        false
    }
}

/// Verified stream credit and queued-item conservation transition kernel.
pub fn step_stream_credit_conservation(
    local_credits: usize,
    ledger_credits: usize,
    ledger_items: usize,
    op: u8,
    delta: usize,
) -> (res: Option<(usize, usize, usize)>)
    ensures
        (res.is_some()
            <==> spec_stream_credit_step_admissible(
                local_credits,
                ledger_credits,
                ledger_items,
                op,
                delta,
            ))
            && (match res {
                Some((nl, nlc, nli)) =>
                    spec_stream_credit_step_post(
                        local_credits,
                        ledger_credits,
                        ledger_items,
                        op,
                        delta,
                        nl,
                        nlc,
                        nli,
                    ),
                None => true,
            }),
{
    if op == 0u8 {
        if delta > usize::MAX - local_credits || delta > usize::MAX - ledger_credits {
            None
        } else {
            Some((local_credits + delta, ledger_credits + delta, ledger_items))
        }
    } else if op == 1u8 {
        if local_credits == 0 || ledger_credits == 0 || ledger_items == usize::MAX {
            None
        } else {
            Some((local_credits - 1, ledger_credits - 1, ledger_items + 1))
        }
    } else if op == 2u8 {
        if ledger_items == 0 {
            None
        } else {
            Some((local_credits, ledger_credits, ledger_items - 1))
        }
    } else if op == 3u8 {
        if ledger_credits < local_credits || ledger_items < delta {
            None
        } else {
            Some((0, ledger_credits - local_credits, ledger_items - delta))
        }
    } else {
        None
    }
}

} // verus!

#[cfg(not(verus))]
pub(crate) const fn step_stream_credit_conservation(
    local_credits: usize,
    ledger_credits: usize,
    ledger_items: usize,
    op: u8,
    delta: usize,
) -> Option<(usize, usize, usize)> {
    match op {
        STREAM_CREDIT_OP_GRANT => {
            let Some(next_local) = local_credits.checked_add(delta) else {
                return None;
            };
            let Some(next_ledger) = ledger_credits.checked_add(delta) else {
                return None;
            };
            Some((next_local, next_ledger, ledger_items))
        }
        STREAM_CREDIT_OP_COMMIT_SEND => {
            let Some(next_local) = local_credits.checked_sub(1) else {
                return None;
            };
            let Some(next_ledger) = ledger_credits.checked_sub(1) else {
                return None;
            };
            let Some(next_items) = ledger_items.checked_add(1) else {
                return None;
            };
            Some((next_local, next_ledger, next_items))
        }
        STREAM_CREDIT_OP_CONSUME_ITEM => {
            let Some(next_items) = ledger_items.checked_sub(1) else {
                return None;
            };
            Some((local_credits, ledger_credits, next_items))
        }
        STREAM_CREDIT_OP_CLOSE_DRAIN => {
            let Some(next_ledger) = ledger_credits.checked_sub(local_credits) else {
                return None;
            };
            let Some(next_items) = ledger_items.checked_sub(delta) else {
                return None;
            };
            Some((0, next_ledger, next_items))
        }
        _ => None,
    }
}

#[cfg(not(verus))]
use super::*;
#[cfg(not(verus))]
use std::collections::{BTreeMap, VecDeque};
#[cfg(not(verus))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(verus))]
/// Monotonic sequence-indexed backpressure waiter queue (`O(log W)` arbitrary-position
/// cancellation on [`StreamSendWaiter::drop`]).
#[derive(Default)]
#[cfg(not(verus))]
pub(super) struct SendWaiterQueue {
    by_seq: BTreeMap<u64, u64>,
    seq_by_waiter: HashMap<u64, u64>,
    next_seq: u64,
}

#[cfg(not(verus))]
impl SendWaiterQueue {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn front(&self) -> Option<u64> {
        self.by_seq.first_key_value().map(|(_, &waiter)| waiter)
    }

    pub(super) fn push_back(&mut self, waiter: u64) -> Result<(), ()> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.checked_add(1).ok_or(())?;
        let prev_waiter = self.by_seq.insert(seq, waiter);
        debug_assert!(prev_waiter.is_none());
        let prev_seq = self.seq_by_waiter.insert(waiter, seq);
        debug_assert!(prev_seq.is_none());
        Ok(())
    }

    pub(super) fn pop_front(&mut self) -> Option<u64> {
        let (_, waiter) = self.by_seq.pop_first()?;
        let removed = self.seq_by_waiter.remove(&waiter);
        debug_assert!(removed.is_some());
        Some(waiter)
    }

    pub(super) fn remove(&mut self, waiter: u64) -> bool {
        let Some(seq) = self.seq_by_waiter.remove(&waiter) else {
            return false;
        };
        let removed = self.by_seq.remove(&seq);
        debug_assert_eq!(removed, Some(waiter));
        true
    }
}

#[cfg(not(verus))]
impl PortableCapabilityRef {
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
            runs_guest_cleanup: cleanup.is_some(),
            child: Mutex::new(None),
            flow: Mutex::new(StreamFlow {
                closed: false,
                sender_finished: false,
                credits: initial_credit,
                queue: VecDeque::new(),
                next_waiter: Some(0),
                vacant_waiters: Vec::new(),
                send_waiters: SendWaiterQueue::new(),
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
                    token: None,
                    owner: Arc::downgrade(&consumer),
                    generation: self.consumer_generation.clone(),
                },
                receiver: StreamHalfOwner {
                    claim: 1,
                    token: None,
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
            crate::test_barrier_wait(&hook.reached);
            crate::test_barrier_wait(&hook.proceed);
        }
        let mut step = StreamAdmission {
            occurrence: &self.occurrence,
            stream: &state,
            initial_credit,
        };
        let mut owners = std::array::from_fn(|_| {
            let stream = state.clone();
            Some(crate::effect::normalized_async_cleanup(
                move || async move {
                    // The provider obligation stays claimable until its turn
                    // in the journal. Owner retirement joins that exact barrier.
                    let _ = stream.cancel_occurrence().await;
                },
            ))
        });
        let admission = crate::gated::publish_bilateral_cleanup(
            &consumer,
            &self.consumer_generation,
            &provider,
            &self.occurrence.provider_generation,
            cleanup,
            &mut owners,
            &mut step,
        );
        let (token, [sender_token, receiver_token], ()) = match admission {
            Ok(token) => token,
            Err(error) => {
                state.terminal.mark_admission_refused();
                state.terminal.finish_admission(None);
                state.terminal.mark_cleaned_now();
                return Err(match error {
                    crate::gated::BilateralGatedError::PublishRefused(
                        StreamAdmissionError::Overflow,
                    ) => PortableCapabilityError::CreditOverflow,
                    other => classify_bilateral(other),
                });
            }
        };
        state.terminal.finish_admission(Some(token));
        Ok((
            PortableStreamSender {
                state: state.clone(),
                claim: 1,
                owner_token: sender_token,
                owner: Arc::downgrade(&consumer),
                owner_generation: self.consumer_generation.clone(),
            },
            PortableStreamReceiver {
                state,
                claim: 1,
                owner_token: receiver_token,
                owner: Arc::downgrade(&consumer),
                owner_generation: self.consumer_generation.clone(),
            },
        ))
    }
}

#[cfg(not(verus))]
enum StreamAdmissionError {
    Overflow,
    Stale,
}

#[cfg(not(verus))]
struct StreamAdmission<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    stream: &'a Arc<StreamState>,
    initial_credit: usize,
}

#[cfg(not(verus))]
impl crate::gated::PublishStep for StreamAdmission<'_> {
    type Output = ();
    type Error = StreamAdmissionError;

    fn publish(&mut self) -> Result<(), StreamAdmissionError> {
        let mut occurrence = self.occurrence.state.lock();
        if !occurrence.open {
            return Err(StreamAdmissionError::Stale);
        }
        let Some(ledger) = self.occurrence.ledger.upgrade() else {
            return Err(StreamAdmissionError::Stale);
        };
        let mut counts = ledger.state.lock();
        let child = occurrence
            .next_child
            .checked_add(1)
            .ok_or(StreamAdmissionError::Stale)?;
        if !counts.try_open_stream(self.initial_credit) {
            return Err(StreamAdmissionError::Overflow);
        }
        occurrence.next_child = child;
        self.stream.child.lock().replace(child);
        // Keep the child joinable by parent release until its journal settles.
        let parent = Arc::downgrade(self.occurrence);
        self.stream.terminal.before_barrier(move || {
            if let Some(parent) = parent.upgrade() {
                parent.remove_stream(child);
            }
        });
        occurrence.streams.insert(child, self.stream.clone());
        Ok(())
    }

    fn commit_owner_tokens(&mut self, tokens: &[crate::effect::DisposableToken]) {
        let mut halves = self.stream.halves.lock();
        halves.sender.token = Some(tokens[0]);
        halves.receiver.token = Some(tokens[1]);
    }
}

#[cfg(not(verus))]
struct StreamFlow {
    closed: bool,
    sender_finished: bool,
    credits: usize,
    queue: VecDeque<ValuePacket>,
    next_waiter: Option<u64>,
    vacant_waiters: Vec<u64>,
    send_waiters: SendWaiterQueue,
}

#[cfg(not(verus))]
pub(super) struct StreamState {
    runs_guest_cleanup: bool,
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

#[cfg(not(verus))]
struct StreamHalfOwner {
    claim: u64,
    token: Option<crate::effect::DisposableToken>,
    owner: Weak<Fiber>,
    generation: GenerationId,
}

#[cfg(not(verus))]
impl StreamHalfOwner {
    fn next_claim(&self, expected: u64) -> Result<u64, crate::gated::PublishRefused> {
        if self.claim != expected {
            return Err(crate::gated::PublishRefused);
        }
        self.claim
            .checked_add(1)
            .ok_or(crate::gated::PublishRefused)
    }

    fn rebind(&mut self, claim: u64, owner: &Arc<Fiber>, generation: &GenerationId) {
        self.claim = claim;
        self.owner = Arc::downgrade(owner);
        self.generation = generation.clone();
    }
}

#[cfg(not(verus))]
/// Borrowed stream authority used by the call transaction. The transaction
/// orders the generation and occurrence gates before validating and publishing
/// any of its claims.
#[cfg(not(verus))]
pub(super) struct StreamTransfer<'a> {
    state: &'a StreamState,
    claim: u64,
    owner: &'a Weak<Fiber>,
    generation: &'a GenerationId,
    pub(super) token: crate::effect::DisposableToken,
    authority: fn(&mut StreamHalfAuthority) -> &mut StreamHalfOwner,
}

#[cfg(not(verus))]
impl<'a> StreamTransfer<'a> {
    pub(super) fn parties(
        &self,
        destination_ledger: &Arc<PortableCapabilityLedger>,
    ) -> Result<(Arc<Fiber>, Arc<Fiber>), PortableCapabilityError> {
        let ledger = self
            .state
            .ledger
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        if !Arc::ptr_eq(&ledger, destination_ledger) {
            return Err(PortableCapabilityError::ForeignRuntime);
        }
        let owner = self
            .owner
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOwnerGeneration)?;
        let provider = self
            .state
            .provider
            .upgrade()
            .ok_or(PortableCapabilityError::StaleOccurrence)?;
        Ok((owner, provider))
    }

    pub(super) fn owner_generation(&self) -> &'a GenerationId {
        self.generation
    }

    pub(super) fn provider_generation(&self) -> &'a GenerationId {
        &self.state.provider_generation
    }

    pub(super) fn occurrence(&self) -> Option<Arc<PortableCapabilityOccurrence>> {
        self.state.occurrence.upgrade()
    }

    pub(super) fn next_claim(&self) -> Result<u64, crate::gated::PublishRefused> {
        if self.state.closing.load(Ordering::Acquire) || self.state.flow.lock().closed {
            return Err(crate::gated::PublishRefused);
        }
        (self.authority)(&mut self.state.halves.lock()).next_claim(self.claim)
    }

    pub(super) fn commit_token(&self, token: crate::effect::DisposableToken) {
        (self.authority)(&mut self.state.halves.lock()).token = Some(token);
    }

    pub(super) fn publish(&self, claim: u64, owner: &Arc<Fiber>, generation: &GenerationId) {
        (self.authority)(&mut self.state.halves.lock()).rebind(claim, owner, generation);
    }
}

#[cfg(not(verus))]
struct StreamHalfAuthority {
    sender: StreamHalfOwner,
    receiver: StreamHalfOwner,
}

#[cfg(not(verus))]
struct WaitingReceiver(Option<Arc<PortableCapabilityLedger>>);

#[cfg(not(verus))]
impl WaitingReceiver {
    fn new(ledger: &Weak<PortableCapabilityLedger>) -> Self {
        let ledger = ledger.upgrade();
        if let Some(ledger) = &ledger {
            ledger.update(PortableCapabilityLedgerState::inc_waiting_receivers);
        }
        Self(ledger)
    }
}

#[cfg(not(verus))]
impl Drop for WaitingReceiver {
    fn drop(&mut self) {
        if let Some(ledger) = &self.0 {
            ledger.update(PortableCapabilityLedgerState::dec_waiting_receivers);
        }
    }
}

#[cfg(not(verus))]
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

    fn detach_cancel(self: &Arc<Self>) {
        self.credit_changed.notify_waiters();
        self.item_changed.notify_waiters();
        let binding = self
            .provider
            .upgrade()
            .map(|fiber| fiber.runtime_binding())
            .unwrap_or_else(crate::runtime::RuntimeBinding::shared_unattached);
        let stream = self.clone();
        binding.detach_cleanup(async move {
            let _ = stream.cancel_occurrence().await;
        });
    }

    fn retire_half_obligations(&self) {
        // A claim transfer moves the journal entries and updates the tokens
        // while holding the provider gate. Take the final owner snapshot there,
        // then drop the obligations outside all publication locks.
        let provider = self.provider.upgrade();
        let provider_gate = provider
            .as_ref()
            .map(|fiber| fiber.service_mutation_gate.lock());
        let owners = {
            let mut halves = self.halves.lock();
            [
                (halves.sender.owner.clone(), halves.sender.token.take()),
                (halves.receiver.owner.clone(), halves.receiver.token.take()),
            ]
        };
        drop(provider_gate);
        for (owner, token) in owners {
            if let (Some(owner), Some(token)) = (owner.upgrade(), token) {
                let _ = owner.remove_disposable(token);
            }
        }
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
        self.retire_half_obligations();
        self.terminal.before_mark_cleaned().await;
        let terminal_failure = self.terminal.cleanup_phase().await;
        if let Some(ledger) = self.ledger.upgrade() {
            ledger.update(|state| state.close_stream(credits, items));
        }
        if let Some(failure) = terminal_failure {
            self.terminal.mark_failed(failure);
        } else {
            self.terminal.mark_cleaned_now();
        }
    }

    pub(super) async fn cancel_occurrence(&self) -> Result<(), Arc<crate::effect::EffectFailure>> {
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

#[cfg(not(verus))]
enum StreamSendOutcome {
    Committed,
    Waiting { zero_credit: bool },
}

#[cfg(not(verus))]
enum StreamSendError {
    Closed,
    Exhausted,
    Stale,
}

#[cfg(not(verus))]
struct StreamSend<'a> {
    state: &'a StreamState,
    claim: u64,
    item: Option<ValuePacket>,
    waiter: &'a mut Option<u64>,
}

#[cfg(not(verus))]
impl crate::gated::PublishStep for StreamSend<'_> {
    type Output = StreamSendOutcome;
    type Error = StreamSendError;

    fn publish(&mut self) -> Result<StreamSendOutcome, StreamSendError> {
        if self.state.closing.load(Ordering::Acquire) {
            return Err(StreamSendError::Closed);
        }
        let Some(occurrence) = self.state.occurrence.upgrade() else {
            return Err(StreamSendError::Stale);
        };
        let occurrence = occurrence.state.lock();
        if !self.state.is_live_in(&occurrence) {
            return Err(StreamSendError::Stale);
        }
        if self.state.halves.lock().sender.claim != self.claim {
            return Err(StreamSendError::Stale);
        }
        let mut flow = self.state.flow.lock();
        if flow.closed {
            return Err(StreamSendError::Closed);
        }
        let is_front = flow.send_waiters.front() == *self.waiter;
        if flow.credits == 0 || !is_front {
            if self.waiter.is_none() {
                let waiter = if let Some(waiter) = flow.vacant_waiters.pop() {
                    waiter
                } else if let Some(waiter) = flow.next_waiter.take() {
                    flow.next_waiter = waiter.checked_add(1);
                    waiter
                } else {
                    return Err(StreamSendError::Exhausted);
                };
                if flow.send_waiters.push_back(waiter).is_err() {
                    flow.vacant_waiters.push(waiter);
                    return Err(StreamSendError::Exhausted);
                }
                *self.waiter = Some(waiter);
            }
            return Ok(StreamSendOutcome::Waiting {
                zero_credit: flow.credits == 0,
            });
        }
        if let Some(waiter) = self.waiter.take() {
            let head = flow.send_waiters.pop_front();
            debug_assert_eq!(head, Some(waiter));
            flow.vacant_waiters.push(waiter);
        }
        flow.credits = flow
            .credits
            .checked_sub(1)
            .expect("committed stream send requires positive credit");
        flow.queue
            .push_back(self.item.take().expect("uncommitted stream item"));
        if let Some(ledger) = self.state.ledger.upgrade() {
            ledger.update(PortableCapabilityLedgerState::consume_credit_for_item);
        }
        Ok(StreamSendOutcome::Committed)
    }
}

#[cfg(not(verus))]
struct StreamSendWaiter {
    state: Arc<StreamState>,
    waiter: Option<u64>,
}

#[cfg(not(verus))]
impl StreamSendWaiter {
    fn finish(&mut self) {
        self.waiter = None;
    }
}

#[cfg(not(verus))]
impl Drop for StreamSendWaiter {
    fn drop(&mut self) {
        let Some(waiter) = self.waiter.take() else {
            return;
        };
        let mut flow = self.state.flow.lock();
        if flow.send_waiters.remove(waiter) {
            flow.vacant_waiters.push(waiter);
        }
        drop(flow);
        self.state.credit_changed.notify_waiters();
    }
}

#[cfg(not(verus))]
enum StreamGrantError {
    Closed,
    Overflow,
    Stale,
}

#[cfg(not(verus))]
struct StreamGrant<'a> {
    state: &'a StreamState,
    claim: u64,
    amount: usize,
}

#[cfg(not(verus))]
impl crate::gated::PublishStep for StreamGrant<'_> {
    type Output = ();
    type Error = StreamGrantError;

    fn publish(&mut self) -> Result<(), StreamGrantError> {
        if self.state.closing.load(Ordering::Acquire) {
            return Err(StreamGrantError::Closed);
        }
        let Some(occurrence) = self.state.occurrence.upgrade() else {
            return Err(StreamGrantError::Stale);
        };
        let occurrence = occurrence.state.lock();
        if !self.state.is_live_in(&occurrence) {
            return Err(StreamGrantError::Stale);
        }
        if self.state.halves.lock().receiver.claim != self.claim {
            return Err(StreamGrantError::Stale);
        }
        let mut flow = self.state.flow.lock();
        if flow.closed {
            return Err(StreamGrantError::Closed);
        }
        let Some(ledger) = self.state.ledger.upgrade() else {
            return Err(StreamGrantError::Stale);
        };
        let mut counts = ledger.state.lock();
        let Some((next_local, next_ledger, _)) = step_stream_credit_conservation(
            flow.credits,
            counts.stream_credits,
            counts.stream_items,
            STREAM_CREDIT_OP_GRANT,
            self.amount,
        ) else {
            return Err(StreamGrantError::Overflow);
        };
        flow.credits = next_local;
        counts.stream_credits = next_ledger;
        Ok(())
    }
}

#[cfg(not(verus))]
enum StreamReceiveOutcome {
    Item(ValuePacket),
    Closed,
    Pending,
}

#[cfg(not(verus))]
struct StreamReceive<'a> {
    state: &'a StreamState,
    claim: u64,
}

#[cfg(not(verus))]
struct StreamClose<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    state: &'a Arc<StreamState>,
    claim: u64,
}

#[cfg(not(verus))]
impl crate::gated::PublishStep for StreamClose<'_> {
    type Output = ();
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        let occurrence = self.occurrence.state.lock();
        if self.state.halves.lock().receiver.claim != self.claim {
            return Err(crate::gated::PublishRefused);
        }
        if self.state.closing.load(Ordering::Acquire) {
            return Ok(());
        }
        if !self.state.is_live_in(&occurrence) {
            return Err(crate::gated::PublishRefused);
        }
        self.state.closing.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(not(verus))]
impl crate::gated::PublishStep for StreamReceive<'_> {
    type Output = StreamReceiveOutcome;
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> Result<StreamReceiveOutcome, crate::gated::PublishRefused> {
        if self.state.closing.load(Ordering::Acquire) {
            return Ok(StreamReceiveOutcome::Closed);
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
        if let Some(item) = flow.queue.pop_front() {
            if let Some(ledger) = self.state.ledger.upgrade() {
                ledger.update(PortableCapabilityLedgerState::dec_stream_items);
            }
            return Ok(StreamReceiveOutcome::Item(item));
        }
        if flow.closed || flow.sender_finished {
            Ok(StreamReceiveOutcome::Closed)
        } else {
            Ok(StreamReceiveOutcome::Pending)
        }
    }
}

#[cfg(not(verus))]
/// Provider-side stream capability; each send consumes one Core-owned credit.
#[cfg(not(verus))]
pub struct PortableStreamSender {
    state: Arc<StreamState>,
    claim: u64,
    owner_token: crate::effect::DisposableToken,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

#[cfg(not(verus))]
/// Move-only staged transfer of a stream sender half.
#[cfg(not(verus))]
pub struct PortableStreamSenderTransfer {
    pub(super) sender: Option<PortableStreamSender>,
}

#[cfg(not(verus))]
impl PortableStreamSenderTransfer {
    /// Recover the exact source sender after a refused call.
    pub fn rollback(mut self) -> PortableStreamSender {
        self.sender
            .take()
            .expect("staged sender remains recoverable")
    }
}

#[cfg(not(verus))]
impl PortableStreamSender {
    #[cfg(test)]
    pub(super) fn exhaust_waiter_ids(&self, vacant: u64) {
        let mut flow = self.state.flow.lock();
        flow.next_waiter = None;
        flow.vacant_waiters.push(vacant);
    }

    pub(super) fn transfer(&self) -> StreamTransfer<'_> {
        StreamTransfer {
            state: &self.state,
            claim: self.claim,
            owner: &self.owner,
            generation: &self.owner_generation,
            token: self.owner_token,
            authority: |halves| &mut halves.sender,
        }
    }

    pub(super) fn finish_transfer(
        mut self,
        claim: u64,
        token: crate::effect::DisposableToken,
        owner: &Arc<Fiber>,
        generation: &GenerationId,
    ) -> Self {
        self.claim = claim;
        self.owner_token = token;
        self.owner = Arc::downgrade(owner);
        self.owner_generation = generation.clone();
        self
    }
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
            };
            let admission = crate::gated::publish_gated_bilateral_generation(
                &consumer,
                &self.owner_generation,
                &provider,
                &self.state.provider_generation,
                &mut step,
            );
            item = step.item.take();
            drop(step);
            let outcome = match admission {
                Ok(outcome) => outcome,
                Err(crate::gated::BilateralGatedError::PublishRefused(StreamSendError::Closed)) => {
                    return Err(PortableCapabilityError::StreamClosed);
                }
                Err(crate::gated::BilateralGatedError::PublishRefused(
                    StreamSendError::Exhausted,
                )) => {
                    return Err(PortableCapabilityError::TransferExhausted);
                }
                Err(error) => return Err(classify_bilateral(error)),
            };
            if waiter_guard.is_none()
                && let Some(waiter) = waiter
            {
                waiter_guard = Some(StreamSendWaiter {
                    state: self.state.clone(),
                    waiter: Some(waiter),
                });
            }
            let waiting_on_zero_credit = match outcome {
                StreamSendOutcome::Committed => {
                    if let Some(guard) = waiter_guard.as_mut() {
                        guard.finish();
                    }
                    self.state.credit_changed.notify_waiters();
                    self.state.item_changed.notify_one();
                    return Ok(());
                }
                StreamSendOutcome::Waiting { zero_credit } => zero_credit,
            };
            struct CreditWaiter(Option<Arc<PortableCapabilityLedger>>);
            impl CreditWaiter {
                fn new(ledger: &Weak<PortableCapabilityLedger>) -> Self {
                    let ledger = ledger.upgrade();
                    if let Some(ledger) = &ledger {
                        ledger.update(PortableCapabilityLedgerState::inc_waiting_senders);
                    }
                    Self(ledger)
                }
            }
            impl Drop for CreditWaiter {
                fn drop(&mut self) {
                    if let Some(ledger) = &self.0 {
                        ledger.update(PortableCapabilityLedgerState::dec_waiting_senders);
                    }
                }
            }
            let credit_waiter =
                waiting_on_zero_credit.then(|| CreditWaiter::new(&self.state.ledger));
            notified.await;
            drop(credit_waiter);
        }
    }
}

#[cfg(not(verus))]
/// Consumer-side stream capability owning credit and receive operations.
#[cfg(not(verus))]
pub struct PortableStreamReceiver {
    state: Arc<StreamState>,
    claim: u64,
    owner_token: crate::effect::DisposableToken,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

#[cfg(not(verus))]
/// Move-only staged transfer of a stream receiver half.
#[cfg(not(verus))]
pub struct PortableStreamReceiverTransfer {
    pub(super) receiver: Option<PortableStreamReceiver>,
}

#[cfg(not(verus))]
impl PortableStreamReceiverTransfer {
    /// Recover the exact source receiver after a refused call.
    pub fn rollback(mut self) -> PortableStreamReceiver {
        self.receiver
            .take()
            .expect("staged receiver remains recoverable")
    }
}

#[cfg(not(verus))]
impl Drop for PortableStreamSender {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let _ = owner.remove_disposable(self.owner_token);
        }
        if self.state.halves.lock().sender.claim != self.claim {
            return;
        }
        self.state.flow.lock().sender_finished = true;
        self.state.item_changed.notify_waiters();
    }
}

#[cfg(not(verus))]
impl Drop for PortableStreamReceiver {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let _ = owner.remove_disposable(self.owner_token);
        }
        if self.state.halves.lock().receiver.claim == self.claim
            && !self.state.closing.swap(true, Ordering::AcqRel)
        {
            let provider_closing = self
                .state
                .provider
                .upgrade()
                .is_some_and(|p| !p.admits_generation(&self.state.provider_generation));
            if !provider_closing {
                self.state
                    .terminal
                    .request_finalizer(PortableTerminalClaim::CallerCancellation);
            }
            self.state.detach_cancel();
        }
    }
}

#[cfg(not(verus))]
impl PortableStreamReceiver {
    #[cfg(test)]
    pub(super) fn terminal_for_test(&self) -> &TerminalOccurrence {
        &self.state.terminal
    }

    pub(super) fn transfer(&self) -> StreamTransfer<'_> {
        StreamTransfer {
            state: &self.state,
            claim: self.claim,
            owner: &self.owner,
            generation: &self.owner_generation,
            token: self.owner_token,
            authority: |halves| &mut halves.receiver,
        }
    }

    pub(super) fn finish_transfer(
        mut self,
        claim: u64,
        token: crate::effect::DisposableToken,
        owner: &Arc<Fiber>,
        generation: &GenerationId,
    ) -> Self {
        self.claim = claim;
        self.owner_token = token;
        self.owner = Arc::downgrade(owner);
        self.owner_generation = generation.clone();
        self
    }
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
        };
        match crate::gated::publish_gated_bilateral_generation(
            &consumer,
            &self.owner_generation,
            &provider,
            &self.state.provider_generation,
            &mut step,
        ) {
            Ok(()) => {}
            Err(crate::gated::BilateralGatedError::PublishRefused(StreamGrantError::Closed)) => {
                return Err(PortableCapabilityError::StreamClosed);
            }
            Err(crate::gated::BilateralGatedError::PublishRefused(StreamGrantError::Overflow)) => {
                return Err(PortableCapabilityError::CreditOverflow);
            }
            Err(error) => return Err(classify_bilateral(error)),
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
            };
            match crate::gated::publish_gated_bilateral_generation(
                &consumer,
                &self.owner_generation,
                &provider,
                &self.state.provider_generation,
                &mut step,
            ) {
                Ok(StreamReceiveOutcome::Item(item)) => return Ok(Some(item)),
                Ok(StreamReceiveOutcome::Closed) => {
                    if !self.state.closing.swap(true, Ordering::AcqRel) {
                        self.state
                            .terminal
                            .request_finalizer(PortableTerminalClaim::Completed);
                        self.state.detach_cancel();
                    }
                    return Ok(None);
                }
                Ok(StreamReceiveOutcome::Pending) => {}
                Err(error) => return Err(classify_bilateral(error)),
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
        let _wait = if self.state.runs_guest_cleanup {
            let owner_domain = self
                .owner_generation
                .portable_domain()
                .ok_or(PortableCapabilityError::ExecutionDomainUnbound)?;
            self.state
                .ledger
                .upgrade()
                .map(|ledger| {
                    ledger
                        .wait_graph
                        .reserve(owner_domain, [occurrence.provider_domain.clone()])
                })
                .transpose()
                .map_err(|()| PortableCapabilityError::ExecutionDomainReentryUnsupported)?
        } else {
            None
        };
        let mut step = StreamClose {
            occurrence: &occurrence,
            state: &self.state,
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
        self.state.credit_changed.notify_waiters();
        self.state.item_changed.notify_waiters();
        self.state
            .terminal
            .request_finalizer(PortableTerminalClaim::CallerCancellation);
        self.state
            .cancel_occurrence()
            .await
            .map_err(|failure| PortableCapabilityError::Cleanup { failure })
    }
}

#[cfg(all(test, not(verus)))]
mod receiver_drop_tests {
    use crate::capability::{
        ForeignContextCapability, PortableCapabilityEndpoint, PortableTerminalClaim,
    };
    use crate::service::{PortableContract, PortableExecutionDomain};
    use crate::test_harness::{self as harness, cordis_test};
    use crate::{Context, Plugin, PreparedPlugin};
    use parking_lot::Mutex;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::time::Duration;

    struct CaptureCtx(Arc<Mutex<Option<Context>>>);
    impl Plugin for CaptureCtx {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
            *self.0.lock() = Some(ctx);
            Ok(())
        }
    }

    cordis_test! {
        async fn receiver_drop_distinguishes_active_caller_cancellation_from_closing_provider_disposal() {
            let root = Context::new();
            let spawn_fiber = |root: &Context| {
                let root = root.clone();
                async move {
                    let slot = Arc::new(Mutex::new(None));
                    let h = root
                        .spawn(PreparedPlugin::from_input(CaptureCtx(Arc::clone(&slot)), ()))
                        .await
                        .expect("spawn fiber");
                    let ctx = slot.lock().take().expect("captured context");
                    let fcap = ForeignContextCapability::capture(&ctx).expect("capture capability");
                    fcap.bind_portable_execution_domain(PortableExecutionDomain::reentrant())
                        .expect("bind domain");
                    (h, ctx, fcap)
                }
            };

            let (prov_h1, _prov_ctx1, prov_f1) = spawn_fiber(&root).await;
            let (cons_h, _cons_ctx, cons_f) = spawn_fiber(&root).await;
            let endpoint: Arc<dyn PortableCapabilityEndpoint> =
                Arc::new(|req| async move { Ok(req) });
            let contract1 =
                PortableContract::new("cordis.core", "stream", "rx.drop.active", "1.0.0", [1; 32])
                    .unwrap();
            let cap1 = prov_f1
                .issue_portable_capability(contract1, Arc::clone(&endpoint))
                .unwrap();
            let borrowed1 = cap1.borrow(&cons_f).unwrap();
            let (tx1, rx1) = borrowed1.open_stream(1).unwrap();
            let receipt1 = rx1.completion_receipt();
            drop(tx1);
            drop(rx1);

            let settled1 = tokio::time::timeout(Duration::from_millis(500), receipt1.wait_outcome())
                .await
                .expect("active receiver drop must detach stream cancellation promptly")
                .expect("active receiver drop terminal outcome");
            assert_eq!(settled1.winner, PortableTerminalClaim::CallerCancellation);

            // Case 2: Receiver dropped while provider generation is already closing must yield to ProviderDisposal.
            let (prov_h2, prov_ctx2, prov_f2) = spawn_fiber(&root).await;
            let contract2 =
                PortableContract::new("cordis.core", "stream", "rx.drop.closing", "1.0.0", [2; 32])
                    .unwrap();
            let cap2 = prov_f2.issue_portable_capability(contract2, endpoint).unwrap();
            let borrowed2 = cap2.borrow(&cons_f).unwrap();
            let (tx2, rx2) = borrowed2.open_stream(1).unwrap();
            let receipt2 = rx2.completion_receipt();
            drop(tx2);
            let rx2_holder = Arc::new(Mutex::new(Some(rx2)));
            let rx2_for_eff = Arc::clone(&rx2_holder);
            let _eff = prov_ctx2
                .effect(move || {
                    let rx2_for_eff = Arc::clone(&rx2_for_eff);
                    async move {
                        drop(rx2_for_eff.lock().take());
                        Ok::<(), Infallible>(())
                    }
                })
                .expect("register LIFO closing drop effect");

            prov_h2.dispose().await.expect("dispose closing provider");
            let settled2 = receipt2
                .wait_outcome()
                .await
                .expect("closing provider stream terminal outcome");
            assert_eq!(settled2.winner, PortableTerminalClaim::ProviderDisposal);

            cap1.release().await.unwrap();
            let _ = cap2.release().await;
            prov_h1.dispose().await.unwrap();
            cons_h.dispose().await.unwrap();
        }
    }
}
