//! FFI-safe host-driven async execution, generation-bound cancellation, and
//! panic containment for foreign plugin boundaries.
//!
//! Foreign plugins (native `cdylib`, `wasm32`, or `extern "C"`) must not run
//! an independent Tokio runtime or unwind panics across FFI boundaries. This
//! module provides:
//!
//! - [`catch_boundary_panic`] and [`PanicSafeFuture`] to contain synchronous,
//!   poll-time, and drop-time panics as structured [`BoundaryError`] values.
//! - [`HostDrivenFuture`] so foreign futures can be polled directly by the
//!   host executor with explicit cancellation/drop hooks.
//! - [`HostAsyncScope`] bound to a [`ForeignContext`] generation so all
//!   spawned tasks and guarded guest invocations are deterministically
//!   cancelled and drained when the owning `Fiber` generation disposes or
//!   restarts.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use parking_lot::Mutex;
use thiserror::Error;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use crate::foreign::{ForeignContext, ForeignHandleError};

/// Lifecycle or dispatch phase at which a boundary panic or fault occurred.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundaryPhase {
    /// Plugin `apply` / activation entrypoint.
    Apply,
    /// Service invocation handler.
    ServiceCall,
    /// Event listener or waterfall callback.
    EventCallback,
    /// Polling a host-driven guest future.
    FuturePoll,
    /// Plugin teardown or disposal hook.
    Dispose,
}

impl fmt::Display for BoundaryPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Apply => f.write_str("apply"),
            Self::ServiceCall => f.write_str("service_call"),
            Self::EventCallback => f.write_str("event_callback"),
            Self::FuturePoll => f.write_str("future_poll"),
            Self::Dispose => f.write_str("dispose"),
        }
    }
}

/// Structured error returned across the foreign async/panic execution boundary.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum BoundaryError {
    /// The owning `Fiber` generation is already closing or closed.
    #[error("foreign generation is closing or already closed")]
    StaleGeneration,
    /// The in-flight future or task was cancelled due to generation retirement
    /// or explicit cancellation.
    #[error("foreign async operation was cancelled")]
    Cancelled,
    /// A guest callback or future panicked at the boundary and was contained
    /// without unwinding across FFI.
    #[error("foreign guest panicked during {phase}: {diagnostic}")]
    Panicked {
        /// Phase where the panic occurred.
        phase: BoundaryPhase,
        /// Normalized panic payload message.
        diagnostic: String,
    },
    /// The guest returned a structured domain or protocol failure.
    #[error("foreign guest failed ({code}): {message}")]
    GuestFailed {
        /// Machine-readable error code.
        code: String,
        /// Human-readable error message.
        message: String,
    },
    /// Underlying `ForeignContext` handle validation or effect registration
    /// failed.
    #[error(transparent)]
    Context(#[from] ForeignHandleError),
}

/// Normalizes a panic payload caught by [`std::panic::catch_unwind`] into a
/// diagnostic string.
pub fn normalize_panic_payload(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Executes a synchronous guest closure behind a panic-containment boundary.
///
/// Any unwind is caught and converted into [`BoundaryError::Panicked`] tagged
/// with `phase`, preventing panics from crossing FFI boundaries.
pub fn catch_boundary_panic<F, T>(phase: BoundaryPhase, f: F) -> Result<T, BoundaryError>
where
    F: FnOnce() -> T,
{
    catch_unwind(AssertUnwindSafe(f)).map_err(|payload| BoundaryError::Panicked {
        phase,
        diagnostic: normalize_panic_payload(payload.as_ref()),
    })
}

/// Future wrapper that catches panics during every `poll()` and during `drop()`.
///
/// If the inner future panics while polled, `PanicSafeFuture` resolves to
/// `Err(BoundaryError::Panicked { .. })` and drops the inner future behind a
/// panic guard without unwinding into the host Tokio executor.
pub struct PanicSafeFuture<F> {
    phase: BoundaryPhase,
    future: Option<Pin<Box<F>>>,
}

impl<F> PanicSafeFuture<F> {
    /// Wraps `future` so poll-time and drop-time panics are contained under
    /// `phase`.
    pub fn new(phase: BoundaryPhase, future: F) -> Self {
        Self {
            phase,
            future: Some(Box::pin(future)),
        }
    }
}

impl<F> Future for PanicSafeFuture<F>
where
    F: Future,
{
    type Output = Result<F::Output, BoundaryError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let phase = self.phase;
        let Some(inner) = self.future.as_mut() else {
            return Poll::Ready(Err(BoundaryError::Cancelled));
        };

        match catch_boundary_panic(phase, || inner.as_mut().poll(cx)) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(value)) => {
                // Drop the completed future behind a panic guard before returning.
                let completed = self.future.take();
                let _ = catch_unwind(AssertUnwindSafe(move || drop(completed)));
                Poll::Ready(Ok(value))
            }
            Err(err) => {
                // Drop the panicked future safely so it cannot double-panic.
                let poisoned = self.future.take();
                let _ = catch_unwind(AssertUnwindSafe(move || drop(poisoned)));
                Poll::Ready(Err(err))
            }
        }
    }
}

impl<F> Drop for PanicSafeFuture<F> {
    fn drop(&mut self) {
        if let Some(future) = self.future.take() {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(future)));
        }
    }
}

/// Type-erased poll callback for a foreign future driven by the host executor.
pub type GuestPollFn<T> =
    Box<dyn FnMut(&mut TaskContext<'_>) -> Poll<Result<T, BoundaryError>> + Send>;

/// Type-erased cancellation/cleanup callback invoked if a [`HostDrivenFuture`]
/// is dropped before completing.
pub type GuestCancelFn = Box<dyn FnOnce() + Send>;

/// Host-driven future seam for foreign runtimes (e.g., `stabby` `DynFuture` or
/// Wasm/C async state machines).
///
/// The host Tokio executor drives [`Future::poll`] directly; the foreign
/// plugin never spawns its own Tokio runtime. Every poll and cancellation hook
/// is guarded against panics.
pub struct HostDrivenFuture<T> {
    poll_fn: Option<GuestPollFn<T>>,
    on_cancel: Option<GuestCancelFn>,
    completed: bool,
}

impl<T> HostDrivenFuture<T> {
    /// Creates a host-driven future from a foreign poll callback and an
    /// optional cancellation hook executed if the future is dropped before
    /// returning `Poll::Ready`.
    pub fn new(
        poll_fn: impl FnMut(&mut TaskContext<'_>) -> Poll<Result<T, BoundaryError>> + Send + 'static,
        on_cancel: Option<GuestCancelFn>,
    ) -> Self {
        Self {
            poll_fn: Some(Box::new(poll_fn)),
            on_cancel,
            completed: false,
        }
    }
}

impl<T> Future for HostDrivenFuture<T> {
    type Output = Result<T, BoundaryError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        if self.completed {
            return Poll::Ready(Err(BoundaryError::Cancelled));
        }
        let Some(poll_fn) = self.poll_fn.as_mut() else {
            self.completed = true;
            return Poll::Ready(Err(BoundaryError::Cancelled));
        };

        match catch_boundary_panic(BoundaryPhase::FuturePoll, || poll_fn(cx)) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(result)) => {
                self.completed = true;
                let poll_fn = self.poll_fn.take();
                let on_cancel = self.on_cancel.take();
                let _ = catch_unwind(AssertUnwindSafe(move || {
                    drop(poll_fn);
                    drop(on_cancel);
                }));
                Poll::Ready(result)
            }
            Err(panic_err) => {
                self.completed = true;
                let poll_fn = self.poll_fn.take();
                let _ = catch_unwind(AssertUnwindSafe(move || drop(poll_fn)));
                if let Some(on_cancel) = self.on_cancel.take() {
                    let _ = catch_boundary_panic(BoundaryPhase::Dispose, on_cancel);
                }
                Poll::Ready(Err(panic_err))
            }
        }
    }
}

impl<T> Drop for HostDrivenFuture<T> {
    fn drop(&mut self) {
        if !self.completed
            && let Some(on_cancel) = self.on_cancel.take()
        {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, on_cancel);
        }
        if let Some(poll_fn) = self.poll_fn.take() {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(poll_fn)));
        }
    }
}

static NEXT_SCOPE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

tokio::task_local! {
    static ACTIVE_SCOPE_IDS: Vec<u64>;
}

fn current_task_scope_depth(scope_id: u64) -> usize {
    ACTIVE_SCOPE_IDS
        .try_with(|ids| ids.iter().filter(|&&id| id == scope_id).count())
        .unwrap_or(0)
}

async fn with_active_scope<F: Future>(scope_id: u64, future: F) -> F::Output {
    let mut ids = ACTIVE_SCOPE_IDS
        .try_with(Clone::clone)
        .unwrap_or_default();
    ids.push(scope_id);
    ACTIVE_SCOPE_IDS.scope(ids, future).await
}

#[derive(Debug, Default)]
struct ScopeState {
    closing: bool,
    active_tasks: usize,
}

struct ScopeInner {
    id: u64,
    state: Mutex<ScopeState>,
    cancel_notify: Notify,
    drain_notify: Notify,
}

impl ScopeInner {
    fn new() -> Self {
        Self {
            id: NEXT_SCOPE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            state: Mutex::new(ScopeState::default()),
            cancel_notify: Notify::new(),
            drain_notify: Notify::new(),
        }
    }

    fn try_enter_arc(self: &Arc<Self>) -> Result<ActiveTaskGuard, BoundaryError> {
        let mut state = self.state.lock();
        if state.closing {
            return Err(BoundaryError::StaleGeneration);
        }
        state.active_tasks += 1;
        Ok(ActiveTaskGuard {
            inner: Some(Arc::clone(self)),
        })
    }

    async fn close_and_drain(&self) {
        {
            let mut state = self.state.lock();
            state.closing = true;
        }
        self.cancel_notify.notify_waiters();

        // If generation disposal is triggered reentrantly from inside a task or
        // guarded invocation owned by this scope, exclude this task's own active
        // guard count from the drain target so draining never self-deadlocks.
        let self_depth = current_task_scope_depth(self.id);

        loop {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().active_tasks <= self_depth {
                break;
            }
            notified.await;
        }
    }
}

struct ActiveTaskGuard {
    inner: Option<Arc<ScopeInner>>,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let should_notify = {
                let mut state = inner.state.lock();
                state.active_tasks = state.active_tasks.saturating_sub(1);
                state.closing || state.active_tasks == 0
            };
            if should_notify {
                inner.drain_notify.notify_waiters();
            }
        }
    }
}

/// Handle to a generation-owned async task spawned on the host runtime via
/// [`HostAsyncScope::spawn_task`].
pub struct HostTaskHandle<T> {
    result_rx: oneshot::Receiver<Result<T, BoundaryError>>,
    join: JoinHandle<()>,
}

impl<T> HostTaskHandle<T> {
    /// Awaits the task outcome, returning [`BoundaryError::Cancelled`] if the
    /// owning generation was retired or the task was aborted.
    pub async fn await_result(self) -> Result<T, BoundaryError> {
        let _ = self.join.await;
        match self.result_rx.await {
            Ok(result) => result,
            Err(_) => Err(BoundaryError::Cancelled),
        }
    }

    /// Explicitly aborts the task early.
    pub fn abort(&self) {
        self.join.abort();
    }
}

/// Generation-owned host async execution scope attached to a [`ForeignContext`].
///
/// Creating a `HostAsyncScope` registers a generation cleanup `effect` on the
/// underlying `Fiber`. When the `Fiber` generation disposes, updates, or
/// restarts, the scope:
/// 1. Marks itself closing so no new tasks or guarded calls can be admitted.
/// 2. Broadcasts cancellation to all in-flight tasks and guarded futures.
/// 3. Awaits until every active task/invocation has dropped and drained before
///    allowing generation teardown to complete.
#[derive(Clone)]
pub struct HostAsyncScope {
    context: ForeignContext,
    inner: Arc<ScopeInner>,
}

impl HostAsyncScope {
    /// Binds a new host async scope to `context` and attaches generation
    /// teardown draining via `context.effect(...)`.
    pub fn bind(context: &ForeignContext) -> Result<Self, BoundaryError> {
        context.validate()?;
        let inner = Arc::new(ScopeInner::new());
        let drain_inner = Arc::clone(&inner);
        let _effect = context.effect(move || async move {
            drain_inner.close_and_drain().await;
            Ok::<(), std::convert::Infallible>(())
        })?;
        Ok(Self {
            context: context.clone(),
            inner,
        })
    }

    /// Returns the number of currently active in-flight tasks and guarded
    /// invocations owned by this generation.
    pub fn active_tasks(&self) -> usize {
        self.inner.state.lock().active_tasks
    }

    /// Returns `true` once generation teardown has begun closing this scope.
    pub fn is_closing(&self) -> bool {
        self.inner.state.lock().closing
    }

    /// Spawns a generation-owned async task onto the host Tokio runtime with
    /// panic containment and deterministic cancellation on generation disposal.
    pub fn spawn_task<F, T>(&self, future: F) -> Result<HostTaskHandle<T>, BoundaryError>
    where
        F: Future<Output = Result<T, BoundaryError>> + Send + 'static,
        T: Send + 'static,
    {
        self.context.validate()?;
        let guard = self.inner.try_enter_arc()?;
        let inner = Arc::clone(&self.inner);
        let (tx, rx) = oneshot::channel();

        let scope_id = inner.id;
        let join = tokio::spawn(with_active_scope(scope_id, async move {
            let _guard = guard;
            let outcome = run_cancellable(&inner, BoundaryPhase::FuturePoll, future).await;
            let _ = tx.send(outcome);
        }));

        Ok(HostTaskHandle {
            result_rx: rx,
            join,
        })
    }

    /// Spawns a host-driven foreign future ([`HostDrivenFuture`]) onto the
    /// host Tokio runtime under this generation's lifecycle.
    pub fn spawn_host_driven<T>(
        &self,
        future: HostDrivenFuture<T>,
    ) -> Result<HostTaskHandle<T>, BoundaryError>
    where
        T: Send + 'static,
    {
        self.spawn_task(future)
    }

    /// Invokes a synchronous guest entrypoint (`apply`, service handler, or
    /// event callback) that returns an async future, enforcing generation
    /// admission, cancellation, draining, and panic containment across both
    /// synchronous setup and every subsequent `poll()`.
    pub async fn invoke_guarded<F, Fut, T>(
        &self,
        phase: BoundaryPhase,
        f: F,
    ) -> Result<T, BoundaryError>
    where
        F: FnOnce() -> Result<Fut, BoundaryError>,
        Fut: Future<Output = Result<T, BoundaryError>>,
    {
        self.context.validate()?;
        let _guard = self.inner.try_enter_arc()?;
        let future = catch_boundary_panic(phase, f)??;
        with_active_scope(
            self.inner.id,
            run_cancellable(&self.inner, phase, future),
        )
        .await
    }

    /// Invokes a synchronous guest callback behind generation validation and
    /// panic containment.
    pub fn invoke_sync<F, T>(&self, phase: BoundaryPhase, f: F) -> Result<T, BoundaryError>
    where
        F: FnOnce() -> Result<T, BoundaryError>,
    {
        self.context.validate()?;
        let _guard = self.inner.try_enter_arc()?;
        catch_boundary_panic(phase, f)?
    }
}

async fn run_cancellable<F, T>(
    inner: &Arc<ScopeInner>,
    phase: BoundaryPhase,
    future: F,
) -> Result<T, BoundaryError>
where
    F: Future<Output = Result<T, BoundaryError>>,
{
    let safe_future = PanicSafeFuture::new(phase, future);
    let cancelled = inner.cancel_notify.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();
    if inner.state.lock().closing {
        return Err(BoundaryError::Cancelled);
    }
    tokio::select! {
        biased;
        _ = &mut cancelled => Err(BoundaryError::Cancelled),
        polled = safe_future => match polled {
            Ok(inner_result) => inner_result,
            Err(boundary_err) => Err(boundary_err),
        },
    }
}
