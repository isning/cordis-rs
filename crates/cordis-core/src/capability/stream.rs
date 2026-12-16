//! Own stream credit, queues, waiters, and generation-bound half authority.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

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
            hook.reached.wait();
            hook.proceed.wait();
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

enum StreamAdmissionError {
    Overflow,
    Stale,
}

struct StreamAdmission<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    stream: &'a Arc<StreamState>,
    initial_credit: usize,
}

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
        let Some(credits) = counts.stream_credits.checked_add(self.initial_credit) else {
            return Err(StreamAdmissionError::Overflow);
        };
        let Some(streams) = counts.streams.checked_add(1) else {
            return Err(StreamAdmissionError::Overflow);
        };
        occurrence.next_child = occurrence
            .next_child
            .checked_add(1)
            .ok_or(StreamAdmissionError::Stale)?;
        let child = occurrence.next_child;
        self.stream.child.lock().replace(child);
        // Keep the child joinable by parent release until its journal settles.
        let parent = Arc::downgrade(self.occurrence);
        self.stream.terminal.before_barrier(move || {
            if let Some(parent) = parent.upgrade() {
                parent.remove_stream(child);
            }
        });
        occurrence.streams.insert(child, self.stream.clone());
        counts.streams = streams;
        counts.stream_credits = credits;
        Ok(())
    }

    fn commit_owner_tokens(&mut self, tokens: &[crate::effect::DisposableToken]) {
        let mut halves = self.stream.halves.lock();
        halves.sender.token = Some(tokens[0]);
        halves.receiver.token = Some(tokens[1]);
    }
}

struct StreamFlow {
    closed: bool,
    sender_finished: bool,
    credits: usize,
    queue: VecDeque<ValuePacket>,
    next_waiter: Option<u64>,
    vacant_waiters: Vec<u64>,
    send_waiters: VecDeque<u64>,
}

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

struct StreamHalfOwner {
    claim: u64,
    token: Option<crate::effect::DisposableToken>,
    owner: Weak<Fiber>,
    generation: GenerationId,
}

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

/// Borrowed stream authority used by the call transaction. The transaction
/// orders the generation and occurrence gates before validating and publishing
/// any of its claims.
pub(super) struct StreamTransfer<'a> {
    state: &'a StreamState,
    claim: u64,
    owner: &'a Weak<Fiber>,
    generation: &'a GenerationId,
    pub(super) token: crate::effect::DisposableToken,
    authority: fn(&mut StreamHalfAuthority) -> &mut StreamHalfOwner,
}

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

enum StreamSendOutcome {
    Committed,
    Waiting,
}

enum StreamSendError {
    Closed,
    Exhausted,
    Stale,
}

struct StreamSend<'a> {
    state: &'a StreamState,
    claim: u64,
    item: Option<ValuePacket>,
    waiter: &'a mut Option<u64>,
}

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
        let is_front = flow.send_waiters.front().copied() == *self.waiter;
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
                flow.send_waiters.push_back(waiter);
                *self.waiter = Some(waiter);
            }
            return Ok(StreamSendOutcome::Waiting);
        }
        if let Some(waiter) = self.waiter.take() {
            let head = flow.send_waiters.pop_front();
            debug_assert_eq!(head, Some(waiter));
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
        Ok(StreamSendOutcome::Committed)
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

enum StreamGrantError {
    Closed,
    Overflow,
    Stale,
}

struct StreamGrant<'a> {
    state: &'a StreamState,
    claim: u64,
    amount: usize,
}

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
        let Some(next) = flow.credits.checked_add(self.amount) else {
            return Err(StreamGrantError::Overflow);
        };
        let Some(ledger) = self.state.ledger.upgrade() else {
            return Err(StreamGrantError::Stale);
        };
        let mut counts = ledger.state.lock();
        let Some(total) = counts.stream_credits.checked_add(self.amount) else {
            return Err(StreamGrantError::Overflow);
        };
        flow.credits = next;
        counts.stream_credits = total;
        Ok(())
    }
}

enum StreamReceiveOutcome {
    Item(ValuePacket),
    Closed,
    Pending,
}

struct StreamReceive<'a> {
    state: &'a StreamState,
    claim: u64,
}

struct StreamClose<'a> {
    occurrence: &'a Arc<PortableCapabilityOccurrence>,
    state: &'a Arc<StreamState>,
    claim: u64,
}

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
                ledger.update(|state| state.stream_items -= 1);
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

/// Provider-side stream capability; each send consumes one Core-owned credit.
pub struct PortableStreamSender {
    state: Arc<StreamState>,
    claim: u64,
    owner_token: crate::effect::DisposableToken,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

/// Move-only staged transfer of a stream sender half.
pub struct PortableStreamSenderTransfer {
    pub(super) sender: Option<PortableStreamSender>,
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
            if matches!(outcome, StreamSendOutcome::Committed) {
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
    owner_token: crate::effect::DisposableToken,
    owner: Weak<Fiber>,
    owner_generation: GenerationId,
}

/// Move-only staged transfer of a stream receiver half.
pub struct PortableStreamReceiverTransfer {
    pub(super) receiver: Option<PortableStreamReceiver>,
}

impl PortableStreamReceiverTransfer {
    /// Recover the exact source receiver after a refused call.
    pub fn rollback(mut self) -> PortableStreamReceiver {
        self.receiver
            .take()
            .expect("staged receiver remains recoverable")
    }
}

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

impl Drop for PortableStreamReceiver {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let _ = owner.remove_disposable(self.owner_token);
        }
        if self.state.halves.lock().receiver.claim == self.claim
            && !self.state.closing.swap(true, Ordering::AcqRel)
        {
            self.state
                .terminal
                .request_finalizer(PortableTerminalClaim::CallerCancellation);
            self.state.detach_cancel();
        }
    }
}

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
