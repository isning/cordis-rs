//! Effects — generation-owned cleanup obligations with exact at-most-once
//! claims.
//!
//! Every side effect (listener registration, service publication, a
//! fiber-bound task, a plain cleanup) registers exactly one cleanup
//! obligation into the **current open generation** of the selected fiber.
//! The generation owns its obligations: when the generation closes —
//! unload, restart/update replacement, failed-apply rollback, or disposal —
//! the framework claims every remaining obligation and runs it in strict
//! sequential reverse-commit order, attempting all of them even when some
//! fail.
//!
//! Registration returns a move-only [`EffectRegistration`]: the exact
//! capability for claiming that one occurrence early. Manual control and
//! the generation drain arbitrate one exact claim — whichever removes the
//! occurrence first owns it, and the loser observes `false`. A winning
//! [`EffectRegistration::dispose`] transfers completion to framework
//! ownership: the cleanup reaches its end independently of caller polling.
//! A cleanup that returns an error or panics permanently consumes the
//! occurrence; the failure normalizes once into [`EffectFailure`].
//!
//! Cleanups are `FnOnce + Send + 'static` (never reusable callbacks) whose
//! result adapts through the sealed [`CleanupResult`]: `()` for infallible
//! cleanup, `Result<(), E>` for a fallible one. Async cleanups return Send
//! futures. Registering through a context whose fiber generation is closed
//! (stable Pending or Failed, draining, or disposed) fails fast with
//! [`EffectRegistrationError::InactiveContext`] and runs nothing.

use crate::context::Context;
use crate::fiber::Fiber;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// A boxed, owned, sendable future — the erased currency of listener and
/// tail signatures.
///
/// Crate-private boxed-future representation used only across internal owner seams.
/// Public semantic operations expose their concrete `impl Future` forms instead.
pub(crate) type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

type CleanupAction = Box<dyn FnOnce() -> BoxFuture<Result<(), EffectFailure>> + Send>;

/// One stored cleanup obligation: a one-shot closure whose execution
/// resolves to its already-normalized failure, if any. Async cleanup starts
/// on Cordis's completion runtime so runtime-bound futures are never first
/// polled on an executor that may later disappear; synchronous bookkeeping
/// stays on the owning lifecycle executor to preserve commit ordering.
pub(crate) struct Cleanup {
    run: Option<CleanupAction>,
    async_cleanup: bool,
    completion: Arc<CleanupCompletion>,
    complete_on_drop: bool,
}

impl Cleanup {
    pub(crate) fn async_cleanup(&self) -> bool {
        self.async_cleanup
    }

    pub(crate) fn completion_receipt(&self) -> EffectCleanupReceipt {
        EffectCleanupReceipt {
            completion: self.completion.clone(),
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.complete_on_drop {
            self.completion.signal();
        }
    }
}

/// One contained cleanup outcome returned to its framework owner. Finishing
/// this value publishes the retained cleanup-return acknowledgement. Drop is
/// a cancellation-safe fallback and publishes the same acknowledgement once.
pub(crate) struct ExecutedCleanup {
    outcome: Option<Option<EffectFailure>>,
    completion: Arc<CleanupCompletion>,
}

impl ExecutedCleanup {
    pub(crate) async fn finish(mut self) -> Option<EffectFailure> {
        #[cfg(test)]
        let completion_hook = { self.completion.before_complete.lock().clone() };
        #[cfg(test)]
        if let Some(hook) = completion_hook {
            hook.reached.notify_one();
            hook.proceed.notified().await;
        }
        self.completion.signal();
        self.outcome.take().expect("cleanup outcome finishes once")
    }
}

impl Drop for ExecutedCleanup {
    fn drop(&mut self) {
        self.completion.signal();
    }
}

/// Race-free, idempotent, lazily-allocated completion signal for one cleanup
/// occurrence. Avoids allocating a `tokio::sync::Notify` or taking the waiter
/// mutex on the 99.99% fast path where no caller awaits the receipt.
pub(crate) struct CleanupCompletion {
    done: AtomicBool,
    has_waiter: AtomicBool,
    waiter: parking_lot::Mutex<Option<Arc<tokio::sync::Notify>>>,
    #[cfg(feature = "experimental-foreign")]
    on_complete: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_complete: parking_lot::Mutex<Option<Arc<EffectTestCompletionHook>>>,
}

impl CleanupCompletion {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            has_waiter: AtomicBool::new(false),
            waiter: parking_lot::Mutex::new(None),
            #[cfg(feature = "experimental-foreign")]
            on_complete: parking_lot::Mutex::new(None),
            #[cfg(test)]
            before_complete: parking_lot::Mutex::new(None),
        })
    }

    /// Idempotently mark completion and wake any registered waiters.
    ///
    /// Uses a Dekker `SeqCst` handshake (`done.swap(true, SeqCst)` followed by
    /// `has_waiter.load(SeqCst)`) paired with `wait()` (`has_waiter.store(true, SeqCst)`
    /// followed by `done.load(SeqCst)` under the `waiter` lock) so the fast path
    /// takes zero locks and performs zero allocations while guaranteeing zero
    /// lost wakeups.
    pub(crate) fn signal(&self) {
        if self.done.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.has_waiter.load(Ordering::SeqCst) {
            let notify = self.waiter.lock().clone();
            if let Some(notify) = notify {
                notify.notify_waiters();
            }
        }
        #[cfg(feature = "experimental-foreign")]
        {
            let callback = self.on_complete.lock().take();
            if let Some(callback) = callback {
                callback();
            }
        }
    }

    pub(crate) async fn wait(&self) {
        if self.done.load(Ordering::Acquire) {
            return;
        }
        let notify = {
            let mut guard = self.waiter.lock();
            let notify = guard
                .get_or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                .clone();
            self.has_waiter.store(true, Ordering::SeqCst);
            notify
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        {
            let _guard = self.waiter.lock();
            notified.as_mut().enable();
            if self.done.load(Ordering::SeqCst) {
                return;
            }
        }
        notified.await;
    }
}

/// Read-only acknowledgement that one Effect cleanup occurrence has returned
/// to its framework owner or has been retired without execution.
#[derive(Clone)]
pub struct EffectCleanupReceipt {
    completion: Arc<CleanupCompletion>,
}

#[cfg(test)]
pub(crate) struct EffectTestCompletionHook {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) proceed: tokio::sync::Notify,
}

impl EffectCleanupReceipt {
    /// Wait for the retained exactly-once cleanup-return acknowledgement.
    pub async fn wait(self) {
        self.completion.wait().await;
    }

    // Only Core-owned bookkeeping may be attached. Completion can run from
    // Drop, so the callback must stay synchronous and off the cleanup locks.
    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn on_complete(&self, callback: impl FnOnce() + Send + 'static) {
        let mut slot = self.completion.on_complete.lock();
        if self.completion.done.load(Ordering::SeqCst) {
            drop(slot);
            callback();
        } else {
            assert!(slot.is_none(), "one completion observer per cleanup");
            *slot = Some(Box::new(callback));
        }
    }

    #[cfg(test)]
    pub(crate) fn install_test_completion_hook(&self, hook: Arc<EffectTestCompletionHook>) {
        self.completion.before_complete.lock().replace(hook);
    }
}

/// Adapt an infallible synchronous cleanup (resource bookkeeping: store
/// withdrawal, hook removal) into the journal's shape.
pub(crate) fn sync_cleanup<F>(f: F) -> Cleanup
where
    F: FnOnce() + Send + 'static,
{
    normalized_sync_cleanup(f)
}

fn normalized_sync_cleanup<F, R>(cleanup: F) -> Cleanup
where
    F: FnOnce() -> R + Send + 'static,
    R: CleanupResult,
{
    Cleanup {
        run: Some(Box::new(move || {
            Box::pin(async move { cleanup().into_outcome(sealed::OutcomeToken) })
        })),
        async_cleanup: false,
        completion: CleanupCompletion::new(),
        complete_on_drop: true,
    }
}

/// Adapt an infallible async cleanup into the journal's shape. The call
/// happens on the first poll of the returned future, so a panic at call
/// time is inside the containment boundary, not at the adapter.
pub(crate) fn fut_cleanup<F>(f: F) -> Cleanup
where
    F: FnOnce() -> BoxFuture<()> + Send + 'static,
{
    Cleanup {
        run: Some(Box::new(move || {
            Box::pin(async move {
                f().await;
                Ok(())
            })
        })),
        async_cleanup: true,
        completion: CleanupCompletion::new(),
        complete_on_drop: true,
    }
}

/// Run one claimed cleanup to completion: invoke, await, contain.
///
/// The closure call itself is inside the caught future — a synchronous
/// cleanup panics at call time (before any future exists to await) and an
/// async one panics on poll, so both phases must be within the boundary.
/// A returned error arrives already normalized by [`CleanupResult`]; a
/// panic is caught here and normalized into the same [`EffectFailure`].
/// Either way the occurrence is consumed: nothing restores it.
pub(crate) async fn execute_cleanup(mut cleanup: Cleanup) -> ExecutedCleanup {
    let run = cleanup.run.take().expect("cleanup executes at most once");
    let outcome = match crate::contained::catch_contained(async move { run().await }).await {
        Ok(Ok(())) => None,
        Ok(Err(failure)) => Some(failure),
        Err(payload) => Some(EffectFailure::panicked(payload)),
    };
    cleanup.complete_on_drop = false;
    ExecutedCleanup {
        outcome: Some(outcome),
        completion: cleanup.completion.clone(),
    }
}

/// Build one async cleanup using the same sealed result normalization as an
/// ordinary Context effect. Experimental core-owned groups reuse this adapter
/// instead of defining a second error or panic boundary.
pub(crate) fn normalized_async_cleanup<F, Fut, R>(cleanup: F) -> Cleanup
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = R> + Send,
    R: CleanupResult,
{
    Cleanup {
        run: Some(Box::new(move || {
            Box::pin(async move { cleanup().await.into_outcome(sealed::OutcomeToken) })
        })),
        async_cleanup: true,
        completion: CleanupCompletion::new(),
        complete_on_drop: true,
    }
}

/// Report one claimed cleanup's failure through the containment
/// boundary's single routing (`cordis:`-prefixed warn record, stderr
/// fallback). Used when nobody is left to receive the failure: the
/// generation drain, and a winning manual dispose whose caller abandoned
/// the wait. A failure is delivered exactly once — returned to a waiting
/// caller, or reported here; never both.
pub(crate) fn report_cleanup_failure(
    logger: Option<&crate::logger::Logger>,
    failure: &EffectFailure,
) {
    crate::contained::report_text(logger, format!("cordis: effect cleanup {failure}"));
}

/// Race-free disposable-slot reclaimer for `.once()` listeners and update hooks (`AP-64`).
#[derive(Default)]
pub(crate) struct OnceDisposableSlot {
    state: parking_lot::Mutex<OnceDisposableState>,
}

#[derive(Default)]
enum OnceDisposableState {
    #[default]
    Empty,
    Armed(Weak<Fiber>, DisposableToken),
    Claimed,
}

impl OnceDisposableSlot {
    pub(crate) fn arm(&self, fiber: &Arc<Fiber>, token: DisposableToken) {
        let reclaim_now = {
            let mut state = self.state.lock();
            match *state {
                OnceDisposableState::Empty => {
                    *state = OnceDisposableState::Armed(Arc::downgrade(fiber), token);
                    false
                }
                OnceDisposableState::Claimed => true,
                OnceDisposableState::Armed(..) => unreachable!("once slot armed at most once"),
            }
        };
        if reclaim_now {
            drop(fiber.remove_disposable(token));
        }
    }

    pub(crate) fn reclaim(&self) {
        let armed = {
            let mut state = self.state.lock();
            match std::mem::replace(&mut *state, OnceDisposableState::Claimed) {
                OnceDisposableState::Armed(fiber, token) => Some((fiber, token)),
                OnceDisposableState::Empty | OnceDisposableState::Claimed => None,
            }
        };
        if let Some((fiber, token)) = armed
            && let Some(fiber) = fiber.upgrade()
        {
            drop(fiber.remove_disposable(token));
        }
    }
}

/// Opaque key of one journal occurrence, handed to the matching
/// [`EffectRegistration`] claim capability. Crate-internal: nothing public
/// constructs or consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DisposableToken(u64);

/// The per-generation cleanup journal: a keyed list of cleanup obligations
/// preserving insertion (commit) order. `tokens()` returns keys in forward
/// order and the owning fiber's drain runs cleanups LIFO by reversing it;
/// `remove` is the exact one-time claim both manual control and the drain
/// compete on. The journal holds no labels and answers no introspection —
/// presence of a resource is observed through that resource's own semantic
/// interface, never through cleanup bookkeeping.
#[derive(Default)]
pub(crate) struct DisposableList {
    sn: u64,
    map: BTreeMap<u64, Cleanup>,
}

impl DisposableList {
    /// An empty journal.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Commit one cleanup obligation; returns its exact claim token.
    pub(crate) fn push(&mut self, cleanup: Cleanup) -> DisposableToken {
        self.sn = self
            .sn
            .checked_add(1)
            .expect("DisposableList sequence counter overflow");
        let sn = self.sn;
        self.map.insert(sn, cleanup);
        DisposableToken(sn)
    }

    /// Claim a previously pushed occurrence, returning its cleanup if it
    /// was still owned by the generation — the remove-returns-ownership
    /// two-phase shape (ADR 0010): the caller runs or drops the cleanup
    /// *after* releasing the lock, so user-controlled destruction never
    /// executes inside the critical section.
    pub(crate) fn remove(&mut self, token: DisposableToken) -> Option<Cleanup> {
        self.map.remove(&token.0)
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn contains(&self, token: DisposableToken) -> bool {
        self.map.contains_key(&token.0)
    }

    /// Atomically transfer one owned cleanup to its caller while retaining a
    /// replacement obligation under the same generation token.
    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn replace(
        &mut self,
        token: DisposableToken,
        replacement: Cleanup,
    ) -> Result<Cleanup, Cleanup> {
        let Some(cleanup) = self.map.get_mut(&token.0) else {
            return Err(replacement);
        };
        Ok(std::mem::replace(cleanup, replacement))
    }

    /// Snapshot of every still-owned token, in commit order — the drain's
    /// worklist (it reverses this for LIFO).
    pub(crate) fn tokens(&self) -> Vec<DisposableToken> {
        self.map.keys().map(|k| DisposableToken(*k)).collect()
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for () {}
    impl<E: std::error::Error> Sealed for Result<(), E> {}

    /// Crate-only capability for `CleanupResult::into_outcome`. The type is
    /// unnameable outside this crate, so no downstream code can produce
    /// one — even through a generic `R: CleanupResult` bound.
    pub struct OutcomeToken;
}

/// What an effect cleanup may return. Sealed: exactly `()` (infallible)
/// and `Result<(), E>` for `E: Error` (fallible) are adapted — the last
/// boundary that still knows the error's type, so a failure normalizes
/// exactly once into the opaque [`EffectFailure`] and the original error
/// object, `Any` access, and downcasts never escape.
pub trait CleanupResult: sealed::Sealed {
    // Takes a crate-private token so the method is uncallable downstream:
    // a bare call, or one through a generic `R: CleanupResult` bound, has
    // no way to name the token and so cannot forge an `EffectFailure`.
    #[doc(hidden)]
    fn into_outcome(self, token: sealed::OutcomeToken) -> std::result::Result<(), EffectFailure>;
}

impl CleanupResult for () {
    fn into_outcome(self, _: sealed::OutcomeToken) -> std::result::Result<(), EffectFailure> {
        Ok(())
    }
}

impl<E: std::error::Error> CleanupResult for Result<(), E> {
    fn into_outcome(self, _: sealed::OutcomeToken) -> std::result::Result<(), EffectFailure> {
        self.map_err(|e| EffectFailure::returned(e.to_string()))
    }
}

/// The semantic kind of an [`EffectFailure`]: the cleanup returned an
/// error, or it panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EffectFailureKind {
    /// The cleanup returned `Err(_)` from its `Result<(), E>` form.
    ReturnedError,
    /// The cleanup panicked (at call time or while its future was
    /// polled); the panic was contained at the cleanup boundary.
    Panic,
}

/// One cleanup's normalized failure: its semantic [`EffectFailureKind`]
/// plus owned diagnostic text. Opaque on purpose — no public constructor,
/// no original error object, no downcast: the failure is reported and
/// matched by kind, never re-thrown or inspected by type.
#[derive(PartialEq, Eq)]
pub struct EffectFailure {
    kind: EffectFailureKind,
    diagnostic: String,
}

impl EffectFailure {
    pub(crate) fn returned(diagnostic: String) -> Self {
        Self {
            kind: EffectFailureKind::ReturnedError,
            diagnostic,
        }
    }

    pub(crate) fn panicked(payload: String) -> Self {
        Self {
            kind: EffectFailureKind::Panic,
            diagnostic: payload,
        }
    }

    /// Whether the cleanup returned an error or panicked.
    pub fn kind(&self) -> EffectFailureKind {
        self.kind
    }

    /// The owned diagnostic text: the returned error's `Display`, or the
    /// rendered panic payload.
    pub fn diagnostic(&self) -> &str {
        &self.diagnostic
    }
}

impl std::fmt::Debug for EffectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectFailure")
            .field("kind", &self.kind)
            .field("diagnostic", &self.diagnostic)
            .finish()
    }
}

impl std::fmt::Display for EffectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            EffectFailureKind::ReturnedError => {
                write!(f, "returned an error: {}", self.diagnostic)
            }
            EffectFailureKind::Panic => write!(f, "panicked: {}", self.diagnostic),
        }
    }
}

impl std::error::Error for EffectFailure {}

/// Why an effect registration was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EffectRegistrationError {
    /// The selected fiber's generation is not open: it is stably Pending
    /// or Failed, draining, or disposed. Nothing was registered and the
    /// cleanup stays with the caller for rollback.
    #[error("the context's fiber generation is closed to new cleanup")]
    InactiveContext,
}

/// Why a task registration was refused.
///
/// Both refusal arms are pre-commit: nothing was registered into the
/// generation and no task was started — the would-be task future drops
/// with the caller, outside every lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TaskRegistrationError {
    /// The selected fiber's generation is not open: it is stably Pending
    /// or Failed, draining, or disposed.
    #[error("the context's fiber generation is closed to new tasks")]
    InactiveContext,
    /// No async runtime is current on this thread to drive the task.
    #[error("no async runtime is current")]
    ExecutorUnavailable,
}

/// The exact, move-only claim capability for one registered cleanup
/// occurrence.
///
/// Both operations consume the registration, so the two manual operations
/// cannot race each other; each races only the generation drain:
///
/// - [`disarm`](Self::disarm) releases the occurrence *without* running
///   the cleanup — for resources that finished naturally;
/// - [`dispose`](Self::dispose) runs the cleanup now, under framework
///   ownership: once the claim is won, completion no longer depends on
///   the caller polling the returned future.
///
/// Whichever side — manual control or the generation drain — claims the
/// occurrence first owns it; the consumed loser reports `false` and runs
/// nothing again. Dropping the registration is inert: the occurrence stays
/// generation-owned and the drain runs it when the generation closes.
pub struct EffectRegistration {
    token: DisposableToken,
    owner: Weak<Fiber>,
    completion: EffectCleanupReceipt,
}

impl EffectRegistration {
    /// Read-only retained acknowledgement for this exact cleanup occurrence.
    pub fn completion_receipt(&self) -> EffectCleanupReceipt {
        self.completion.clone()
    }
    /// Release this cleanup occurrence **without running it**. `true` when
    /// the claim was won here; `false` when the generation drain (or an
    /// earlier claim) already owns or consumed the occurrence.
    pub fn disarm(self) -> bool {
        let Some(fiber) = self.owner.upgrade() else {
            return false;
        };
        // the claimed cleanup is dropped here, in the caller's frame —
        // `remove_disposable` has already released the journal lock, so
        // captures whose Drop re-enters the fiber cannot deadlock
        // (ADR 0010 two-phase)
        fiber.remove_disposable(self.token).is_some()
    }

    /// Run this cleanup now and keep the generation drain from running it
    /// again. `Ok(true)` when this call claimed the occurrence and the
    /// cleanup completed; `Ok(false)` when the drain already claimed it
    /// (nothing runs twice); `Err(EffectFailure)` when this call claimed
    /// the occurrence and the cleanup returned an error or panicked — the
    /// occurrence is permanently consumed either way.
    ///
    /// Once the claim wins, the cleanup's completion is framework-owned:
    /// dropping this future after the claim abandons only the wait, and a
    /// failure nobody is left to receive is reported through the fiber's
    /// diagnostics instead. A live settle attribution at the claim site is
    /// carried into the detached cleanup task, so an apply/disposer awaiting
    /// this manual cleanup cannot lose same-Fiber recursion refusal across the
    /// task boundary. An ordinary external caller carries no such attribution.
    /// Dropping the future *before* its first poll changes nothing — the
    /// occurrence stays generation-owned.
    pub async fn dispose(self) -> std::result::Result<bool, EffectFailure> {
        let Some(fiber) = self.owner.upgrade() else {
            return Ok(false);
        };
        let Some(cleanup) = fiber.remove_disposable(self.token) else {
            return Ok(false);
        };
        // The claim is won: from here completion is framework-owned. Async
        // cleanup starts on Cordis's completion runtime so runtime-bound work
        // created by the callback never migrates between Tokio drivers. Sync
        // cleanup preserves lifecycle-executor ordering and may transfer only
        // if executor shutdown drops its pending Cordis wrapper. The outcome
        // travels back through one-shot; caller cancellation abandons only the
        // wait. Runtime-bound resources captured earlier from an external
        // runtime remain that runtime's responsibility. Capture any live
        // settle dependency before crossing the task boundary; an ordinary
        // external manual-dispose call captures the empty attribution.
        let async_cleanup = cleanup.async_cleanup();
        let attribution = crate::fiber::capture_settle_attribution();
        let logger = fiber.fiber_ctx().map(|ctx| ctx.logger());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let work = crate::fiber::with_settle_attribution(attribution, async move {
            let outcome = execute_cleanup(cleanup).await.finish().await;
            if let Err(outcome) = tx.send(outcome)
                && let Some(failure) = outcome
            {
                // the caller abandoned the wait — the failure still gets
                // its exactly-one diagnostic report
                report_cleanup_failure(logger.as_ref(), &failure);
            }
        });
        let runtime = fiber.runtime_binding();
        if async_cleanup {
            runtime.detach_cleanup(work);
        } else {
            runtime.detach(work);
        }
        match rx.await {
            Ok(None) => Ok(true),
            Ok(Some(failure)) => Err(failure),
            // Only unexpected framework-task termination can close without
            // publishing; the exact claim remains consumed either way.
            Err(_closed) => Ok(true),
        }
    }
}

impl Context {
    /// Register an async cleanup as one obligation of this context's
    /// current fiber generation — the path for cleanups with something to
    /// await. The closure runs at most once: claimed by the generation
    /// drain (LIFO) or early by the returned [`EffectRegistration`]. A
    /// cleanup with nothing to await belongs on
    /// [`Context::effect_sync`] instead. Framework-owned execution starts on
    /// this Runtime's completion runtime (the explicit handle configured on
    /// [`RootConfig`](crate::RootConfig) or the Root-bound fallback completion
    /// runtime), so Tokio time/IO primitives created by the cleanup bind there
    /// and are independent of the caller's ephemeral runtime lifetime.
    /// Runtime-bound resources captured before cleanup execution remain tied
    /// to the external runtime that created them.
    ///
    /// Fails with [`EffectRegistrationError::InactiveContext`] when the
    /// generation is closed (stable Pending or Failed, draining, or
    /// disposed); nothing is registered then and the cleanup drops with
    /// the caller, outside every lock.
    pub fn effect<F, Fut, R>(
        &self,
        cleanup: F,
    ) -> std::result::Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send,
        R: CleanupResult,
    {
        self.register_cleanup(normalized_async_cleanup(cleanup))
    }

    /// Register a **synchronous** cleanup as one obligation of this
    /// context's current fiber generation — the spelling for cleanups
    /// with nothing to await, so no call site needs a `Box::pin(async {})`
    /// stub. Claim and failure semantics match [`Context::effect`], while
    /// synchronous execution keeps lifecycle-executor ordering. The callback
    /// must remain short and must not block indefinitely: off-runtime or
    /// shutdown-resilient completion, or a disposal handed off from a
    /// `current_thread` or off-runtime caller after its first wait, may run it
    /// on Cordis's shared completion runtime, where blocking a worker can delay
    /// unrelated framework cleanup.
    /// For blocking work, register an async [`Context::effect`] and offload the
    /// blocking section with `tokio::task::spawn_blocking`.
    pub fn effect_sync<F, R>(
        &self,
        cleanup: F,
    ) -> std::result::Result<EffectRegistration, EffectRegistrationError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: CleanupResult,
    {
        self.register_cleanup(normalized_sync_cleanup(cleanup))
    }

    /// The one registration path both spellings share: the closure is
    /// already wrapped into the journal's normalized shape (construction
    /// of the closure happened at the call site, conversion of its result
    /// happens at execution — neither under the journal lock).
    fn register_cleanup(
        &self,
        cleanup: Cleanup,
    ) -> std::result::Result<EffectRegistration, EffectRegistrationError> {
        // a plain effect publishes nothing but its cleanup obligation, so
        // the gated seam can only refuse on admission — map it onto the
        // operation's one variant
        let completion = cleanup.completion_receipt();
        let (token, ()) =
            crate::gated::push_gated(self.fiber(), cleanup, &mut crate::gated::NoPublish)
                .map_err(|_| EffectRegistrationError::InactiveContext)?;
        Ok(EffectRegistration {
            token,
            owner: Arc::downgrade(self.fiber()),
            completion,
        })
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn register_cleanup_generation(
        &self,
        generation: &crate::fiber::GenerationId,
        cleanup: Cleanup,
    ) -> std::result::Result<EffectRegistration, EffectRegistrationError> {
        let completion = cleanup.completion_receipt();
        let (token, ()) = crate::gated::push_gated_generation(
            self.fiber(),
            generation,
            cleanup,
            &mut crate::gated::NoPublish,
        )
        .map_err(|_| EffectRegistrationError::InactiveContext)?;
        Ok(EffectRegistration {
            token,
            owner: Arc::downgrade(self.fiber()),
            completion,
        })
    }
}

#[cfg(feature = "internal-api")]
impl crate::context::ForeignContextCapability {
    /// Register an asynchronous cleanup on this exact foreign generation.
    #[doc(hidden)]
    pub fn effect<F, Fut, R>(
        &self,
        cleanup: F,
    ) -> std::result::Result<
        std::result::Result<EffectRegistration, EffectRegistrationError>,
        crate::context::StaleForeignGeneration,
    >
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send,
        R: CleanupResult,
    {
        let (context, generation) = self.semantic_context()?;
        Ok(context.register_cleanup_generation(&generation, normalized_async_cleanup(cleanup)))
    }

    /// Register a synchronous cleanup on this exact foreign generation.
    #[doc(hidden)]
    pub fn effect_sync<F, R>(
        &self,
        cleanup: F,
    ) -> std::result::Result<
        std::result::Result<EffectRegistration, EffectRegistrationError>,
        crate::context::StaleForeignGeneration,
    >
    where
        F: FnOnce() -> R + Send + 'static,
        R: CleanupResult,
    {
        let (context, generation) = self.semantic_context()?;
        Ok(context.register_cleanup_generation(&generation, normalized_sync_cleanup(cleanup)))
    }
}

type OwnerFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type OwnerOutcome = std::result::Result<(), Box<dyn std::any::Any + Send>>;

/// Framework-owned committed work whose synchronous prefix is driven inline by
/// the caller that committed it, handing off to the owning [`RuntimeBinding`]
/// at its first `Pending` or on premature `Drop` (`AP-47`, `AP-18`).
pub(crate) struct CallerDriven {
    stage: CallerDrivenStage,
}

type PanicObserved = std::sync::Arc<dyn Fn(&Box<dyn std::any::Any + Send>) + Send + Sync + 'static>;
type OrphanedPanic = std::sync::Arc<
    dyn Fn(Box<dyn std::any::Any + Send>, Option<crate::framework_task::PanicReport>)
        + Send
        + Sync
        + 'static,
>;

enum CallerDrivenStage {
    /// Not handed off yet. `transfer_on_drop` is cleared by an unwinding poll.
    Inline {
        binding: Arc<crate::runtime::RuntimeBinding>,
        work: OwnerFuture,
        report: Option<crate::framework_task::PanicReport>,
        panic_observed: Option<PanicObserved>,
        orphaned_panic: Option<OrphanedPanic>,
        transfer_on_drop: bool,
    },
    /// Handed off at its first `Pending`; the caller awaits the relayed outcome.
    HandedOff(tokio::sync::oneshot::Receiver<OwnerOutcome>),
    Finished,
}

impl CallerDriven {
    pub(crate) fn new(
        binding: Arc<crate::runtime::RuntimeBinding>,
        report: Option<crate::framework_task::PanicReport>,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            stage: CallerDrivenStage::Inline {
                binding,
                work: Box::pin(crate::fiber::with_settle_attribution(
                    Default::default(),
                    work,
                )),
                report,
                panic_observed: None,
                orphaned_panic: None,
                transfer_on_drop: true,
            },
        }
    }

    #[cfg(feature = "internal-api")]
    fn new_observed(
        binding: Arc<crate::runtime::RuntimeBinding>,
        report: Option<crate::framework_task::PanicReport>,
        panic_observed: PanicObserved,
        orphaned_panic: OrphanedPanic,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            stage: CallerDrivenStage::Inline {
                binding,
                work: Box::pin(crate::fiber::with_settle_attribution(
                    Default::default(),
                    work,
                )),
                report,
                panic_observed: Some(panic_observed),
                orphaned_panic: Some(orphaned_panic),
                transfer_on_drop: true,
            },
        }
    }
}

/// Hand pending committed work to framework completion and return the relay
/// its caller awaits.
fn hand_off(
    binding: Arc<crate::runtime::RuntimeBinding>,
    work: OwnerFuture,
    report: Option<crate::framework_task::PanicReport>,
    panic_observed: Option<PanicObserved>,
    orphaned_panic: Option<OrphanedPanic>,
) -> tokio::sync::oneshot::Receiver<OwnerOutcome> {
    use futures::FutureExt;

    let (relay, outcome) = tokio::sync::oneshot::channel();
    binding.detach(async move {
        let result = std::panic::AssertUnwindSafe(work).catch_unwind().await;
        if let Err(payload) = &result
            && let Some(observe) = panic_observed
        {
            observe(payload);
        }
        if let Err(Err(payload)) = relay.send(result) {
            if let Some(orphaned) = orphaned_panic {
                orphaned(payload, report);
                return;
            }
            if let Some(report) = report {
                report.report(&payload);
            }
            std::panic::resume_unwind(payload);
        }
    });
    outcome
}

impl Future for CallerDriven {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let this = self.get_mut();
        if let CallerDrivenStage::Inline {
            work,
            transfer_on_drop,
            ..
        } = &mut this.stage
        {
            *transfer_on_drop = false;
            let polled =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.as_mut().poll(cx)));
            if let Err(payload) = polled {
                if let CallerDrivenStage::Inline {
                    panic_observed: Some(observe),
                    ..
                } = &this.stage
                {
                    observe(&payload);
                }
                this.stage = CallerDrivenStage::Finished;
                std::panic::resume_unwind(payload);
            }
            if polled.expect("the panic branch returned above").is_ready() {
                this.stage = CallerDrivenStage::Finished;
                return std::task::Poll::Ready(());
            }
            let CallerDrivenStage::Inline {
                binding,
                work,
                report,
                panic_observed,
                orphaned_panic,
                ..
            } = std::mem::replace(&mut this.stage, CallerDrivenStage::Finished)
            else {
                unreachable!("the inline stage was matched above");
            };
            this.stage = CallerDrivenStage::HandedOff(hand_off(
                binding,
                work,
                report,
                panic_observed,
                orphaned_panic,
            ));
        }
        let CallerDrivenStage::HandedOff(outcome) = &mut this.stage else {
            return std::task::Poll::Ready(());
        };
        let outcome = std::task::ready!(Pin::new(outcome).poll(cx));
        this.stage = CallerDrivenStage::Finished;
        match outcome {
            Ok(Ok(())) => std::task::Poll::Ready(()),
            Ok(Err(payload)) => std::panic::resume_unwind(payload),
            Err(_) => panic!("handed-off committed lifecycle work ended without an outcome"),
        }
    }
}

impl Drop for CallerDriven {
    fn drop(&mut self) {
        // Reuse `hand_off(...)` so panic reporting and coalesced observers
        // remain intact if the caller drops before first poll (`AP-47`).
        if let CallerDrivenStage::Inline {
            transfer_on_drop: true,
            ..
        } = self.stage
            && let CallerDrivenStage::Inline {
                binding,
                work,
                report,
                panic_observed,
                orphaned_panic,
                ..
            } = std::mem::replace(&mut self.stage, CallerDrivenStage::Finished)
        {
            drop(hand_off(
                binding,
                work,
                report,
                panic_observed,
                orphaned_panic,
            ));
        }
    }
}

/// Coalesce observers onto one canonical `CallerDriven` owner of output `T` (`AP-14`).
#[cfg(feature = "internal-api")]
pub struct CoalescedCallerDriven<T: Clone + Send + Sync + 'static> {
    started: std::sync::atomic::AtomicBool,
    state: std::sync::Arc<CoalescedState<T>>,
}

#[cfg(feature = "internal-api")]
struct CoalescedState<T> {
    inner: parking_lot::Mutex<CoalescedInner<T>>,
    changed: tokio::sync::Notify,
}

#[cfg(feature = "internal-api")]
impl<T> Default for CoalescedState<T> {
    fn default() -> Self {
        Self {
            inner: parking_lot::Mutex::new(CoalescedInner::default()),
            changed: tokio::sync::Notify::new(),
        }
    }
}

#[cfg(feature = "internal-api")]
struct CoalescedInner<T> {
    observers: usize,
    terminal: Option<Result<T, String>>,
    failure_delivered: bool,
    orphan: Option<(
        Box<dyn std::any::Any + Send>,
        Option<crate::framework_task::PanicReport>,
    )>,
}

#[cfg(feature = "internal-api")]
impl<T> Default for CoalescedInner<T> {
    fn default() -> Self {
        Self {
            observers: 0,
            terminal: None,
            failure_delivered: false,
            orphan: None,
        }
    }
}

#[cfg(feature = "internal-api")]
impl<T: Clone + Send + Sync + 'static> Default for CoalescedCallerDriven<T> {
    fn default() -> Self {
        Self {
            started: std::sync::atomic::AtomicBool::new(false),
            state: Default::default(),
        }
    }
}

#[cfg(feature = "internal-api")]
impl<T: Clone + Send + Sync + 'static> CoalescedCallerDriven<T> {
    /// Create a fresh unstarted coalesced owner.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether one caller has committed the canonical owner.
    pub fn started(&self) -> bool {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Count currently registered coalesced observers.
    #[doc(hidden)]
    pub fn observer_count(&self) -> usize {
        self.state.inner.lock().observers
    }

    /// Commit `work` through canonical `CallerDriven` if unstarted, otherwise
    /// observe the already-committed owner's outcome.
    pub async fn start_or_observe(&self, work: impl Future<Output = T> + Send + 'static) -> T {
        self.start_or_observe_with_binding(
            crate::runtime::RuntimeBinding::shared_unattached(),
            None,
            work,
        )
        .await
    }

    /// Commit or observe with a Runtime-owned foreign-generation panic report.
    pub async fn start_or_observe_foreign(
        &self,
        capability: &crate::context::ForeignContextCapability,
        operation: &'static str,
        context: String,
        work: impl Future<Output = T> + Send + 'static,
    ) -> T {
        self.start_or_observe_with_binding(
            capability.runtime_binding(),
            capability.panic_report(operation, context),
            work,
        )
        .await
    }

    /// Observe the outcome of an already-started canonical owner without
    /// supplying work.
    pub async fn observe(&self) -> T {
        self.observe_terminal(true).await
    }

    async fn start_or_observe_with_binding(
        &self,
        binding: Arc<crate::runtime::RuntimeBinding>,
        report: Option<crate::framework_task::PanicReport>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> T {
        if self
            .started
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            let state = self.state.clone();
            let observed = self.state.clone();
            let orphaned = self.state.clone();
            CallerDriven::new_observed(
                binding,
                report,
                std::sync::Arc::new(move |payload| {
                    let mut inner = observed.inner.lock();
                    inner.terminal = Some(Err(crate::contained::payload_text(payload)));
                    drop(inner);
                    observed.changed.notify_waiters();
                }),
                std::sync::Arc::new(move |payload, report| {
                    let mut inner = orphaned.inner.lock();
                    if inner.failure_delivered {
                        drop(inner);
                        let _ = crate::contained::consume_panic_payload(
                            payload,
                            "non-string panic payload",
                        );
                        return;
                    }
                    if inner.observers == 0 {
                        drop(inner);
                        match report {
                            Some(report) => {
                                report.report(&payload);
                                let _ = crate::contained::consume_panic_payload(
                                    payload,
                                    "non-string panic payload",
                                );
                            }
                            None => std::panic::resume_unwind(payload),
                        }
                    } else {
                        inner.orphan = Some((payload, report));
                    }
                }),
                async move {
                    let result = work.await;
                    state.inner.lock().terminal = Some(Ok(result));
                    state.changed.notify_waiters();
                },
            )
            .await;
            return self.observe_terminal(false).await;
        }
        self.observe_terminal(true).await
    }

    async fn observe_terminal(&self, register: bool) -> T {
        let mut observer = CoalescedObserver {
            state: self.state.clone(),
            registered: register,
            delivered: false,
        };
        if register {
            let mut inner = self.state.inner.lock();
            inner.observers = inner
                .observers
                .checked_add(1)
                .expect("CoalescedCallerDriven observer count overflow");
        }
        loop {
            let changed = self.state.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let terminal = self.state.inner.lock().terminal.clone();
            if let Some(terminal) = terminal {
                observer.delivered = true;
                return match terminal {
                    Ok(value) => value,
                    Err(diagnostic) => std::panic::panic_any(format!(
                        "coalesced caller-driven owner failed: {diagnostic}"
                    )),
                };
            }
            changed.await;
        }
    }
}

#[cfg(feature = "internal-api")]
struct CoalescedObserver<T> {
    state: std::sync::Arc<CoalescedState<T>>,
    registered: bool,
    delivered: bool,
}

#[cfg(feature = "internal-api")]
impl<T> Drop for CoalescedObserver<T> {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let mut inner = self.state.inner.lock();
        inner.observers = inner
            .observers
            .checked_sub(1)
            .expect("CoalescedCallerDriven observer count underflow");
        if self.delivered {
            inner.failure_delivered = true;
            let orphan = inner.orphan.take();
            drop(inner);
            if let Some((payload, _report)) = orphan {
                let _ =
                    crate::contained::consume_panic_payload(payload, "non-string panic payload");
            }
            return;
        }
        let orphan = (inner.observers == 0)
            .then(|| inner.orphan.take())
            .flatten();
        drop(inner);
        // Never `resume_unwind` inside `Drop` (`AP-14`): report and consume
        // the payload under a bounded unwind boundary so a panicking payload
        // destructor cannot abort an active unwind.
        if let Some((payload, report)) = orphan {
            match report {
                Some(report) => report.report(&payload),
                None => crate::contained::report_text(
                    None,
                    format!(
                        "cordis: orphaned coalesced caller-driven panic: {}",
                        crate::contained::payload_text(&payload)
                    ),
                ),
            }
            let _ = crate::contained::consume_panic_payload(payload, "non-string panic payload");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CallerDriven, DisposableList, EffectFailureKind, EffectTestCompletionHook, execute_cleanup,
        normalized_async_cleanup, sync_cleanup,
    };
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    struct PollPanic(std::sync::mpsc::Sender<()>);

    impl Future for PollPanic {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
            self.0.send(()).unwrap();
            panic!("detached poll probe");
        }
    }

    #[test]
    fn detached_poll_panic_is_not_retried_by_fallback() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut detached = Box::pin(crate::runtime::DetachedWork {
            work: Some(Box::pin(PollPanic(tx))),
            binding: crate::runtime::RuntimeBinding::new(None),
            transfer_on_drop: true,
        });
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            detached.as_mut().poll(&mut cx)
        }));
        assert!(outcome.is_err());
        rx.recv_timeout(std::time::Duration::from_secs(1))
            .expect("probe reached its first poll");

        drop(detached);
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "poll panic must not transfer the same future to fallback"
        );
    }

    fn current_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    async fn assert_receipt_waits_for_outer_return(
        cleanup: super::Cleanup,
        expected: Option<EffectFailureKind>,
    ) {
        let receipt = cleanup.completion_receipt();
        let hook = Arc::new(EffectTestCompletionHook {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        receipt.install_test_completion_hook(hook.clone());
        let waiter = tokio::spawn(receipt.clone().wait());
        let execution = tokio::spawn(async move { execute_cleanup(cleanup).await.finish().await });

        hook.reached.notified().await;
        assert!(
            !receipt.completion.done.load(Ordering::Acquire),
            "the read-only receipt must remain pending until execute_cleanup returns"
        );
        assert!(!waiter.is_finished());
        hook.proceed.notify_one();

        let outcome = execution.await.unwrap();
        assert_eq!(outcome.as_ref().map(|failure| failure.kind()), expected);
        waiter.await.unwrap();
        // Completion is retained and idempotent: later and concurrent waiters
        // observe the same one terminal acknowledgement without owning cleanup.
        receipt.wait().await;
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_receipt_publishes_once_after_success_returns() {
        assert_receipt_waits_for_outer_return(normalized_async_cleanup(|| async {}), None).await;
    }
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_receipt_publishes_once_after_error_returns() {
        assert_receipt_waits_for_outer_return(
            normalized_async_cleanup(|| async {
                Err::<(), _>(std::io::Error::other("effect receipt error probe"))
            }),
            Some(EffectFailureKind::ReturnedError),
        )
        .await;
    }
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_receipt_publishes_once_after_panic_is_contained() {
        assert_receipt_waits_for_outer_return(
            normalized_async_cleanup(|| async {
                panic!("effect receipt panic probe");
                #[allow(unreachable_code)]
                ()
            }),
            Some(EffectFailureKind::Panic),
        )
        .await;
    }
    }

    crate::test_harness::cordis_test! {
    async fn dropping_an_unexecuted_claim_retires_its_receipt() {
        let cleanup = sync_cleanup(|| panic!("unexecuted cleanup must not run"));
        let receipt = cleanup.completion_receipt();
        drop(cleanup);
        receipt.wait().await;
    }
    }

    /// The synchronous prefix runs in the caller's poll; after the owner's
    /// first `Pending` it progresses without another caller poll (issue #232).
    #[test]
    fn caller_driven_owner_progresses_after_first_pending_without_caller_polls() {
        crate::run_serialized_core_test(
            "caller_driven_owner_progresses_after_first_pending_without_caller_polls",
            || {
                let caller = std::thread::current().id();
                let (prefix_tx, prefix_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                let mut owner = Box::pin(CallerDriven::new(
                    crate::runtime::RuntimeBinding::new(None),
                    None,
                    async move {
                        prefix_tx.send(std::thread::current().id()).unwrap();
                        let _ = release_rx.await;
                        done_tx.send(()).unwrap();
                    },
                ));
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());

                assert!(owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(prefix_rx.try_recv(), Ok(caller), "prefix ran inline");
                release_tx.send(()).unwrap();
                done_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the owner completes while its caller future is held unpolled");

                let completed = current_thread().block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(10), owner).await
                });
                assert!(completed.is_ok(), "the held caller observes completion");
            },
        );
    }

    /// An owner panic after the hand-off still resumes in the caller that
    /// awaits it, with the original payload.
    #[test]
    fn caller_driven_relays_an_owner_panic_after_first_pending() {
        crate::run_serialized_core_test(
            "caller_driven_relays_an_owner_panic_after_first_pending",
            || {
                let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                let mut owner = Box::pin(CallerDriven::new(
                    crate::runtime::RuntimeBinding::new(None),
                    None,
                    async move {
                        let _ = release_rx.await;
                        std::panic::panic_any("caller-driven owner probe");
                    },
                ));
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(owner.as_mut().poll(&mut cx).is_pending());
                release_tx.send(()).unwrap();

                let runtime = current_thread();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    runtime.block_on(async {
                        tokio::time::timeout(std::time::Duration::from_secs(10), owner.as_mut())
                            .await
                    })
                }));
                let payload = outcome.expect_err("the owner panic reaches the caller");
                assert_eq!(
                    payload.downcast_ref::<&str>(),
                    Some(&"caller-driven owner probe")
                );
            },
        );
    }

    /// With nobody left to relay to, a handed-off owner panic is reported
    /// through the owner's Runtime logger before its task ends as panicked.
    #[test]
    fn caller_driven_reports_an_owner_panic_after_its_caller_left() {
        crate::run_serialized_core_test(
            "caller_driven_reports_an_owner_panic_after_its_caller_left",
            || {
                use crate::logger::{BufferExporter, Level, Logger, LoggerService};

                let service = LoggerService::new();
                let buffer = std::sync::Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
                let id = service.reserve_exporter();
                service.insert_reserved(id, buffer.clone());
                let report = crate::framework_task::PanicReport {
                    logger: Logger::new_for_test(std::sync::Arc::new(service)),
                    operation: "probe owner",
                    context: "caller gone".to_owned(),
                };
                let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                let mut owner = Box::pin(CallerDriven::new(
                    crate::runtime::RuntimeBinding::new(None),
                    Some(report),
                    async move {
                        let _ = release_rx.await;
                        std::panic::panic_any("orphaned owner probe");
                    },
                ));
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(owner.as_mut().poll(&mut cx).is_pending());
                drop(owner);
                release_tx.send(()).unwrap();

                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while buffer.snapshot().is_empty() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "orphaned owner panic was not reported"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                let records = buffer.snapshot();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].level(), Level::Error);
                assert_eq!(
                    records[0].text(),
                    "cordis: framework task probe owner panicked (caller gone): orphaned owner probe"
                );
            },
        );
    }

    crate::test_harness::cordis_test! {
    #[cfg(feature = "internal-api")]
    async fn coalesced_caller_driven_preserves_canonical_string_panic() {
        let owner = std::sync::Arc::new(super::CoalescedCallerDriven::<bool>::default());
        let (release, pending) = tokio::sync::oneshot::channel::<()>();
        let first_owner = owner.clone();
        let first = tokio::spawn(async move {
            first_owner
                .start_or_observe(async move {
                    let _ = pending.await;
                    std::panic::panic_any("shared string panic".to_owned());
                })
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !owner.started() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let second_owner = owner.clone();
        let second = tokio::spawn(async move { second_owner.observe().await });
        release.send(()).unwrap();
        let canonical = tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            canonical.into_panic().downcast_ref::<String>(),
            Some(&"shared string panic".to_owned())
        );
        let observer = tokio::time::timeout(std::time::Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            observer
                .into_panic()
                .downcast_ref::<String>()
                .map(String::as_str),
            Some("coalesced caller-driven owner failed: shared string panic")
        );
    }
    }

    #[cfg(feature = "internal-api")]
    #[derive(Debug, PartialEq)]
    struct NonStringOwnerPanic(u64);

    #[cfg(feature = "internal-api")]
    struct OrphanDropPayload(Option<tokio::sync::oneshot::Sender<u64>>);

    #[cfg(feature = "internal-api")]
    impl Drop for OrphanDropPayload {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(73);
            }
        }
    }

    crate::test_harness::cordis_test! {
    #[cfg(feature = "internal-api")]
    async fn coalesced_caller_driven_preserves_original_non_string_panic() {
        let owner = super::CoalescedCallerDriven::<bool>::default();
        let failure = tokio::spawn(async move {
            owner
                .start_or_observe(async {
                    tokio::task::yield_now().await;
                    std::panic::panic_any(NonStringOwnerPanic(42));
                })
                .await
        })
        .await
        .unwrap_err();
        assert_eq!(
            failure.into_panic().downcast_ref::<NonStringOwnerPanic>(),
            Some(&NonStringOwnerPanic(42))
        );
    }
    }

    crate::test_harness::cordis_test! {
    #[cfg(feature = "internal-api")]
    async fn coalesced_caller_driven_reports_orphan_after_every_waiter_cancels() {
        use crate::logger::{BufferExporter, Level, Logger, LoggerService};

        let service = LoggerService::new();
        let buffer = std::sync::Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
        let id = service.reserve_exporter();
        service.insert_reserved(id, buffer.clone());
        let report = crate::framework_task::PanicReport {
            logger: Logger::new_for_test(std::sync::Arc::new(service)),
            operation: "shared probe owner",
            context: "all callers gone".to_owned(),
        };
        let owner = std::sync::Arc::new(super::CoalescedCallerDriven::<bool>::default());
        let (release, pending) = tokio::sync::oneshot::channel::<()>();
        let caller_owner = owner.clone();
        let caller = tokio::spawn(async move {
            caller_owner
                .start_or_observe_with_binding(
                    crate::runtime::RuntimeBinding::new(None),
                    Some(report),
                    async move {
                        let _ = pending.await;
                        panic!("orphaned shared owner");
                    },
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !owner.started() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let second_owner = owner.clone();
        let second = tokio::spawn(async move { second_owner.observe().await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while owner.observer_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both callers subscribe before cancellation");
        caller.abort();
        second.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(second.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while buffer.snapshot().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Core reports an owner panic after all waiters cancel");
        assert_eq!(buffer.snapshot().len(), 1);
        assert!(
            buffer.snapshot()[0]
                .text()
                .contains("orphaned shared owner")
        );
    }
    }

    crate::test_harness::cordis_test! {
    #[cfg(feature = "internal-api")]
    async fn coalesced_owner_without_reporter_resumes_original_orphan_panic() {
        let owner = std::sync::Arc::new(super::CoalescedCallerDriven::<bool>::default());
        let (release, pending) = tokio::sync::oneshot::channel::<()>();
        let (dropped, dropped_rx) = tokio::sync::oneshot::channel();
        let canonical_owner = owner.clone();
        let canonical = tokio::spawn(async move {
            canonical_owner
                .start_or_observe(async move {
                    let _ = pending.await;
                    std::panic::panic_any(OrphanDropPayload(Some(dropped)));
                })
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !owner.started() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let observer_owner = owner.clone();
        let observer = tokio::spawn(async move { observer_owner.observe().await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while owner.observer_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        canonical.abort();
        observer.abort();
        assert!(canonical.await.unwrap_err().is_cancelled());
        assert!(observer.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx)
                .await
                .expect("the original orphan payload is resumed and dropped")
                .unwrap(),
            73
        );
    }
    }

    /// A panic in the inline prefix unwinds through the caller's poll and is
    /// never handed off, so dropping the caller afterwards runs nothing.
    #[test]
    fn caller_driven_prefix_panic_unwinds_inline_without_handoff() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut owner = Box::pin(CallerDriven::new(
            crate::runtime::RuntimeBinding::new(None),
            None,
            PollPanic(tx),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            owner.as_mut().poll(&mut cx)
        }));
        assert!(outcome.is_err());
        rx.recv_timeout(std::time::Duration::from_secs(1))
            .expect("probe reached its first poll");

        drop(owner);
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "a poll unwind must not hand the owner off"
        );
    }

    // The claim seam the drain and manual control compete on: `remove`
    // hands the cleanup out instead of dropping it in place — the
    // lock-side half of the discipline the owner's call sites complete
    // (ADR 0010), and exactly-once by construction.
    #[test]
    fn remove_claims_the_occurrence_exactly_once() {
        let mut list = DisposableList::new();
        let token = list.push(sync_cleanup(|| {}));
        assert!(list.remove(token).is_some(), "first claim hands it out");
        assert!(
            list.remove(token).is_none(),
            "a token resolves exactly once"
        );
        assert!(list.tokens().is_empty());
    }

    // The drain's worklist is commit order; the fiber reverses it for
    // LIFO — pinned here so the journal and the drain cannot drift apart.
    #[test]
    fn tokens_snapshot_commit_order() {
        let mut list = DisposableList::new();
        let a = list.push(sync_cleanup(|| {}));
        let b = list.push(sync_cleanup(|| {}));
        assert_eq!(
            list.tokens(),
            vec![a, b],
            "forward order — the drain reverses it"
        );
        list.remove(a);
        assert_eq!(list.tokens(), vec![b]);
    }

    #[test]
    fn cleanup_result_normalizes_once() {
        use super::{CleanupResult, sealed::OutcomeToken};
        assert!(().into_outcome(OutcomeToken).is_ok());
        #[derive(Debug, thiserror::Error)]
        #[error("cleanup boom")]
        struct Boom;
        let failure = Err::<(), Boom>(Boom)
            .into_outcome(OutcomeToken)
            .unwrap_err();
        assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
        assert_eq!(failure.diagnostic(), "cleanup boom");
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_can_reenter_same_generation_registration() {
        use crate::Context;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let ctx = Context::new();
        let reentered = Arc::new(AtomicBool::new(false));
        let cleanup_ctx = ctx.clone();
        let cleanup_reentered = reentered.clone();
        let registration = ctx
            .effect_sync(move || {
                cleanup_ctx
                    .effect_sync(|| {})
                    .expect("cleanup may reenter the same generation journal");
                cleanup_reentered.store(true, Ordering::SeqCst);
            })
            .unwrap();

        let dispose = registration.dispose();
        tokio::pin!(dispose);
        let watchdog =
            crate::deadline::watchdog(Duration::from_secs(2)).expect("test deadline arms");
        tokio::pin!(watchdog);
        tokio::select! {
            result = &mut dispose => assert_eq!(result.unwrap(), true),
            _ = &mut watchdog => panic!("cleanup reentry deadlocked generation bookkeeping"),
        }
        assert!(reentered.load(Ordering::SeqCst));
    }
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_error_conversion_can_reenter_generation_bookkeeping() {
        use crate::Context;
        use std::fmt;
        use std::time::Duration;

        struct ReentrantError(Context);

        impl fmt::Debug for ReentrantError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ReentrantError")
            }
        }

        impl fmt::Display for ReentrantError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0
                    .effect_sync(|| {})
                    .expect("cleanup error conversion may reenter the generation journal");
                f.write_str("issue55 reentrant cleanup error")
            }
        }

        impl std::error::Error for ReentrantError {}

        let ctx = Context::new();
        let conversion_ctx = ctx.clone();
        let registration = ctx
            .effect_sync(move || -> Result<(), ReentrantError> {
                Err(ReentrantError(conversion_ctx))
            })
            .unwrap();

        let dispose = registration.dispose();
        tokio::pin!(dispose);
        let watchdog =
            crate::deadline::watchdog(Duration::from_secs(2)).expect("test deadline arms");
        tokio::pin!(watchdog);
        let failure = tokio::select! {
            result = &mut dispose => result.expect_err("cleanup returns the probe error"),
            _ = &mut watchdog => panic!("cleanup error conversion deadlocked generation bookkeeping"),
        };
        assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
        assert_eq!(failure.diagnostic(), "issue55 reentrant cleanup error");
    }
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_completion_fast_path_skips_waiter_allocation_and_is_idempotent() {
        let completion = super::CleanupCompletion::new();
        assert!(!completion.done.load(Ordering::SeqCst));
        assert!(!completion.has_waiter.load(Ordering::SeqCst));
        assert!(completion.waiter.lock().is_none());

        #[cfg(feature = "experimental-foreign")]
        let callback_count = {
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let receipt = super::EffectCleanupReceipt {
                completion: completion.clone(),
            };
            let count_cb = count.clone();
            receipt.on_complete(move || {
                count_cb.fetch_add(1, Ordering::SeqCst);
            });
            count
        };

        // Fast-path signal (and idempotent duplicate signal) must never allocate `Notify`.
        completion.signal();
        completion.signal();
        assert!(completion.done.load(Ordering::SeqCst));
        assert!(!completion.has_waiter.load(Ordering::SeqCst));
        assert!(completion.waiter.lock().is_none());

        #[cfg(feature = "experimental-foreign")]
        assert_eq!(callback_count.load(Ordering::SeqCst), 1);

        // Waiting after signal hits the fast path without allocating `Notify`.
        completion.wait().await;
        assert!(completion.waiter.lock().is_none());
    }
    }

    crate::test_harness::cordis_test! {
    async fn cleanup_completion_dekker_stress_zero_lost_wakeups() {
        use std::time::Duration;

        for _ in 0..2_000 {
            let completion = super::CleanupCompletion::new();
            let c_wait_1 = completion.clone();
            let c_wait_2 = completion.clone();
            let c_sig = completion.clone();

            let w1 = tokio::spawn(async move {
                c_wait_1.wait().await;
            });
            let w2 = tokio::spawn(async move {
                c_wait_2.wait().await;
            });
            let s = tokio::spawn(async move {
                c_sig.signal();
                // Idempotent duplicate signal must remain safe under contention.
                c_sig.signal();
            });

            let joined = tokio::time::timeout(Duration::from_secs(5), async {
                let (r1, r2, r3) = tokio::join!(w1, w2, s);
                r1.unwrap();
                r2.unwrap();
                r3.unwrap();
            })
            .await;
            assert!(
                joined.is_ok(),
                "lost wakeup detected in CleanupCompletion Dekker handshake"
            );
            assert!(completion.done.load(Ordering::SeqCst));
        }
    }
    }
}
