//! Coordinate admission, cleanup, and publication of terminal receipts.

use super::PortableCapabilityCleanup;
use super::PortableCapabilityError;
#[cfg(test)]
use super::TestTerminalHook;
use crate::fiber::Fiber;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct TerminalClaimState {
    winner: Option<PortableTerminalClaim>,
    contenders: usize,
    finalizer_started: bool,
    admission_refused: bool,
    retained: Option<PortableTerminalOutcome>,
    before_barrier: Option<Box<dyn FnOnce() + Send>>,
}

/// One Core-owned readiness and terminal barrier shared by resources and
/// their admitted children. Watch state avoids Notify's subscribe-after-send
/// race: every waiter observes the current state before awaiting a change.
pub(super) struct TerminalOccurrence {
    token: Mutex<Option<crate::effect::DisposableToken>>,
    admission_done: tokio::sync::watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    task_ready: tokio::sync::watch::Sender<bool>,
    cleanup_done: tokio::sync::watch::Sender<Option<Result<(), Arc<crate::effect::EffectFailure>>>>,
    journal_released: tokio::sync::watch::Sender<bool>,
    barrier_done: tokio::sync::watch::Sender<Option<Result<(), Arc<crate::effect::EffectFailure>>>>,
    #[cfg(test)]
    provider_cleanup_receipt: Mutex<Option<crate::effect::EffectCleanupReceipt>>,
    replacement_armed: AtomicBool,
    failure_reported: AtomicBool,
    terminal_claim: Mutex<TerminalClaimState>,
    #[cfg(test)]
    pub(super) failure_reports: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(super) before_cleaned: Mutex<Option<Arc<TestTerminalHook>>>,
    #[cfg(test)]
    pub(super) before_journal_released: Mutex<Option<Arc<TestTerminalHook>>>,
    cleanup_phase: Mutex<Option<crate::effect::Cleanup>>,
}

impl TerminalOccurrence {

    pub(super) fn new() -> Self {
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
            #[cfg(test)]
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

    pub(super) fn finish_admission(&self, token: Option<crate::effect::DisposableToken>) {
        let absent = token.is_none();
        *self.token.lock() = token;
        self.admission_done.send_replace(true);
        if absent {
            self.mark_journal_released();
        }
    }

    pub(super) fn request_finalizer(&self, contender: PortableTerminalClaim) {
        let mut state = self.terminal_claim.lock();
        if state.retained.is_some() {
            return;
        }
        state.contenders = state
            .contenders
            .checked_add(1)
            .expect("terminal occurrence contenders counter overflow");
        state.winner.get_or_insert(contender);
    }

    pub(super) fn claim_finalizer_as(&self, default: PortableTerminalClaim) -> bool {
        let mut state = self.terminal_claim.lock();
        if state.finalizer_started || state.retained.is_some() {
            return false;
        }
        state.finalizer_started = true;
        if state.winner.is_none() {
            state.winner = Some(default);
            state.contenders = state
                .contenders
                .checked_add(1)
                .expect("terminal occurrence contenders counter overflow");
        }
        true
    }

    pub(super) fn mark_admission_refused(&self) {
        let mut state = self.terminal_claim.lock();
        debug_assert!(state.winner.is_none());
        debug_assert!(!state.finalizer_started);
        state.admission_refused = true;
    }

    #[cfg(test)]
    pub(super) fn finalized_outcome(&self) -> Option<PortableTerminalOutcome> {
        let claim = self.terminal_claim.lock();
        assert!(claim.finalizer_started);
        claim.retained
    }

    #[cfg(test)]
    pub(super) fn journal_released_for_test(&self) -> bool {
        *self.journal_released.borrow()
    }

    #[cfg(test)]
    pub(super) fn install_provider_completion_hook(
        &self,
        hook: Arc<crate::effect::EffectTestCompletionHook>,
    ) {
        self.provider_cleanup_receipt
            .lock()
            .as_ref()
            .unwrap()
            .install_test_completion_hook(hook);
    }

    #[cfg(test)]
    pub(super) fn cleanup_published_for_test(&self) -> bool {
        self.cleanup_done.borrow().is_some()
    }

    fn terminal_outcome(&self) -> PortableTerminalOutcome {
        self.terminal_claim
            .lock()
            .retained
            .expect("the terminal barrier freezes one retained claim outcome")
    }

    pub(super) fn install_provider_cleanup_receipt(
        self: &Arc<Self>,
        receipt: crate::effect::EffectCleanupReceipt,
    ) {
        #[cfg(test)]
        self.provider_cleanup_receipt
            .lock()
            .replace(receipt.clone());

        let terminal = Arc::downgrade(self);
        receipt.on_complete(move || {
            if let Some(terminal) = terminal.upgrade()
                && !terminal.replacement_armed.load(Ordering::Acquire)
            {
                terminal.mark_journal_released();
            }
        });
    }

    pub(super) fn install_task(&self, task: tokio::task::JoinHandle<()>) {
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

    pub(super) async fn take_token(&self) -> Option<crate::effect::DisposableToken> {
        Self::wait_true(&self.admission_done).await;
        self.token.lock().take()
    }

    pub(super) async fn take_task(&self) -> Option<tokio::task::JoinHandle<()>> {
        Self::wait_true(&self.task_ready).await;
        self.task.lock().take()
    }

    pub(super) async fn before_mark_cleaned(&self) {
        #[cfg(test)]
        let hook = self.before_cleaned.lock().clone();
        #[cfg(test)]
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.proceed.notified().await;
        }
    }

    pub(super) async fn cleanup_phase(&self) -> Option<crate::effect::EffectFailure> {
        let cleanup = self.cleanup_phase.lock().take();
        if let Some(cleanup) = cleanup {
            return crate::effect::execute_cleanup(cleanup).await.finish().await;
        }
        None
    }

    pub(super) fn install_cleanup(&self, cleanup: Option<PortableCapabilityCleanup>) {
        *self.cleanup_phase.lock() = cleanup.map(|cleanup| cleanup.cleanup);
    }

    #[cfg(test)]
    pub(super) async fn mark_cleaned(&self) {
        self.before_mark_cleaned().await;
        if let Some(failure) = self.cleanup_phase().await {
            self.mark_failed(failure);
        } else {
            self.mark_cleaned_now();
        }
    }

    pub(super) fn publish_outcome(&self, outcome: Result<(), Arc<crate::effect::EffectFailure>>) {
        let published = self.cleanup_done.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(outcome);
            true
        });
        if published {
            self.try_publish_barrier();
        }
    }

    pub(super) fn mark_journal_released(&self) {
        self.journal_released.send_replace(true);
        self.try_publish_barrier();
    }

    pub(super) fn before_barrier(&self, callback: impl FnOnce() + Send + 'static) {
        let mut state = self.terminal_claim.lock();
        debug_assert!(state.retained.is_none() && state.before_barrier.is_none());
        state.before_barrier = Some(Box::new(callback));
    }

    pub(super) fn try_publish_barrier(&self) {
        if !*self.journal_released.borrow() {
            return;
        }
        let Some(outcome) = self.cleanup_done.borrow().clone() else {
            return;
        };
        let before_barrier = {
            let mut state = self.terminal_claim.lock();
            if state.retained.is_some() {
                return;
            }
            state.retained = Some(PortableTerminalOutcome {
                winner: match state.winner {
                    Some(winner) => winner,
                    None if state.admission_refused => PortableTerminalClaim::AdmissionRefused,
                    None => panic!("cleanup cannot complete before a terminal disposition"),
                },
                contenders: state.contenders,
            });
            state.before_barrier.take()
        };
        if let Some(callback) = before_barrier {
            callback();
        }
        self.barrier_done.send_replace(Some(outcome));
    }

    pub(super) fn barrier_outcome(&self) -> Option<Result<(), Arc<crate::effect::EffectFailure>>> {
        self.barrier_done.borrow().clone()
    }

    pub(super) async fn wait_barrier(&self) -> Result<(), Arc<crate::effect::EffectFailure>> {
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

    pub(super) fn mark_cleaned_now(&self) {
        self.publish_outcome(Ok(()));
    }

    pub(super) fn mark_failed(&self, failure: crate::effect::EffectFailure) {
        self.publish_outcome(Err(Arc::new(failure)));
    }

    pub(super) fn mark_propagated_failure(&self, failure: Arc<crate::effect::EffectFailure>) {
        self.failure_reported.store(true, Ordering::Release);
        self.publish_outcome(Err(failure));
    }

    pub(super) async fn wait_cleaned(&self) -> Result<(), Arc<crate::effect::EffectFailure>> {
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

    pub(super) fn report_failure_once(&self, logger: Option<&crate::logger::Logger>) {
        let Some(Err(failure)) = self.cleanup_done.borrow().clone() else {
            return;
        };
        if !self.failure_reported.swap(true, Ordering::AcqRel) {
            #[cfg(test)]
            self.failure_reports.fetch_add(1, Ordering::Relaxed);
            crate::effect::report_cleanup_failure(logger, &failure);
        }
    }

    pub(super) async fn remove_and_execute(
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
            let replacement_receipt = replacement.completion_receipt();
            match provider.replace_disposable(token, replacement) {
                Ok(cleanup) => {
                    won = true;
                    self.replacement_armed.store(true, Ordering::Release);
                    // The provider drain may claim the replacement before we
                    // remove it ourselves. In either case only its completion
                    // receipt can acknowledge the journal obligation.
                    let terminal = Arc::downgrade(self);
                    replacement_receipt.on_complete(move || {
                        if let Some(terminal) = terminal.upgrade() {
                            terminal.mark_journal_released();
                        }
                    });
                    let owner = provider.clone();
                    let completed = self.clone();
                    let logger = provider.fiber_ctx().map(|ctx| ctx.logger());
                    provider.runtime_binding().detach_cleanup(async move {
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
                    });
                }
                Err(_replacement) => {}
            }
        }
        let outcome = self.wait_barrier().await;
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
    pub(super) terminal: Arc<TerminalOccurrence>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::{self as harness, cordis_test};

    struct TerminalContenderCase {
        name: &'static str,
        requests: &'static [PortableTerminalClaim],
        finalizer_claim: Option<PortableTerminalClaim>,
        admission_refused: bool,
        expected_winner: PortableTerminalClaim,
        expected_contenders: usize,
    }

    const TERMINAL_CONTENDER_CASES: &[TerminalContenderCase] = &[
        TerminalContenderCase {
            name: "direct_provider_disposal_without_prior_requests",
            requests: &[],
            finalizer_claim: Some(PortableTerminalClaim::ProviderDisposal),
            admission_refused: false,
            expected_winner: PortableTerminalClaim::ProviderDisposal,
            expected_contenders: 1,
        },
        TerminalContenderCase {
            name: "caller_cancellation_wins_over_later_provider_and_completed",
            requests: &[
                PortableTerminalClaim::CallerCancellation,
                PortableTerminalClaim::ProviderDisposal,
                PortableTerminalClaim::Completed,
            ],
            finalizer_claim: Some(PortableTerminalClaim::ProviderDisposal),
            admission_refused: false,
            expected_winner: PortableTerminalClaim::CallerCancellation,
            expected_contenders: 3,
        },
        TerminalContenderCase {
            name: "completed_first_among_two_requests",
            requests: &[
                PortableTerminalClaim::Completed,
                PortableTerminalClaim::CallerCancellation,
            ],
            finalizer_claim: Some(PortableTerminalClaim::ProviderDisposal),
            admission_refused: false,
            expected_winner: PortableTerminalClaim::Completed,
            expected_contenders: 2,
        },
        TerminalContenderCase {
            name: "admission_refused_without_finalizer_claim",
            requests: &[],
            finalizer_claim: None,
            admission_refused: true,
            expected_winner: PortableTerminalClaim::AdmissionRefused,
            expected_contenders: 0,
        },
    ];

    cordis_test! {
        async fn terminal_contender_arbitration_and_checked_count_table_holds() {
            let mut failures = Vec::new();
            for case in TERMINAL_CONTENDER_CASES {
                let terminal = Arc::new(TerminalOccurrence::new());
                if case.admission_refused {
                    terminal.mark_admission_refused();
                }
                for &req in case.requests {
                    terminal.request_finalizer(req);
                }
                if let Some(claim) = case.finalizer_claim {
                    if !terminal.claim_finalizer_as(claim) {
                        failures.push(format!("{}: first claim_finalizer_as returned false", case.name));
                    }
                    if terminal.claim_finalizer_as(PortableTerminalClaim::Completed) {
                        failures.push(format!("{}: second claim_finalizer_as must lose", case.name));
                    }
                }
                terminal.finish_admission(None);
                terminal.mark_cleaned_now();
                terminal.request_finalizer(PortableTerminalClaim::CallerCancellation);
                let receipt = PortableTerminalReceipt { terminal };
                let settled = receipt
                    .wait_outcome()
                    .await
                    .expect("terminal outcome must settle cleanly");
                if settled.winner != case.expected_winner
                    || settled.contenders != case.expected_contenders
                {
                    failures.push(format!(
                        "{}: expected ({:?}, {}), got ({:?}, {})",
                        case.name,
                        case.expected_winner,
                        case.expected_contenders,
                        settled.winner,
                        settled.contenders
                    ));
                }
            }
            assert!(failures.is_empty(), "{}", failures.join("\n"));
        }
    }
}
