//! FFI-safe host-driven async execution, generation-bound cancellation, and
//! panic containment for foreign plugin boundaries.
//!
//! Foreign plugins (native `cdylib`, `wasm32`, or `extern "C"`) must not run
//! an independent Tokio runtime or unwind panics across FFI boundaries. This
//! module provides:
//!
//! - [`catch_boundary_panic`] and [`PanicSafeFuture`] to contain synchronous,
//!   poll-time, and drop-time panics as structured [`BoundaryError`] values
//!   with double-panic payload destruction containment via
//!   [`cordis_plugin_abi::ffi_util`].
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

use cordis_plugin_abi::ffi_util::{drop_panic_payload, normalize_and_drop_panic};
use cordis_plugin_abi::v1::IntoBoundedString;
use parking_lot::Mutex;
use thiserror::Error;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::foreign::{ForeignContext, ForeignHandleError};

/// Stack-inline small stack spilling to heap only above `N` elements.
///
/// Used by task-local reentrancy trackers (`ACTIVE_SCOPE_IDS` and Wasm slot
/// stacks) so common call depths `<= N` allocate zero heap memory while
/// preserving by-value `Clone` isolation across concurrent `join!`/`select!`
/// sub-futures within a single Tokio task.
#[derive(Clone, Debug)]
/// Small inline-first stack storing up to `N` `Copy` elements on the stack before spilling.
pub struct InlineStack<T: Copy, const N: usize> {
    inline: [Option<T>; N],
    inline_len: usize,
    spill: Vec<T>,
}

impl<T: Copy, const N: usize> Default for InlineStack<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> InlineStack<T, N> {
    /// Creates an empty stack with zero heap allocation.
    #[inline]
    /// Create an empty inline stack.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inline: [None; N],
            inline_len: 0,
            spill: Vec::new(),
        }
    }

    /// Pushes `item` onto the stack without heap allocation when `len < N`.
    #[inline]
    /// Push an element onto the stack.
    pub fn push(&mut self, item: T) {
        if self.inline_len < N {
            self.inline[self.inline_len] = Some(item);
            self.inline_len += 1;
        } else {
            self.spill.push(item);
        }
    }

    /// Pops the most recently pushed item.
    pub fn pop(&mut self) -> Option<T> {
        if let Some(spilled) = self.spill.pop() {
            return Some(spilled);
        }
        if self.inline_len == 0 {
            return None;
        }
        self.inline_len -= 1;
        self.inline[self.inline_len].take()
    }

    /// Total number of elements on the stack.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inline_len + self.spill.len()
    }

    /// Counts occurrences matching `predicate`.
    /// Return `true` when the stack contains zero elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Count elements matching `predicate`.
    pub fn count_matching(&self, mut predicate: impl FnMut(&T) -> bool) -> usize {
        let mut count = 0usize;
        for slot in &self.inline[..self.inline_len] {
            if let Some(val) = slot
                && predicate(val)
            {
                count += 1;
            }
        }
        for val in &self.spill {
            if predicate(val) {
                count += 1;
            }
        }
        count
    }
}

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
        /// Normalized `64 KiB`-bounded panic payload message.
        diagnostic: String,
    },
    /// Underlying `ForeignContext` handle validation or effect registration
    /// failed.
    #[error(transparent)]
    Context(#[from] ForeignHandleError),
}

/// Normalizes a borrowed panic payload caught by [`std::panic::catch_unwind`]
/// into a `64 KiB`-bounded diagnostic string.
pub fn normalize_panic_payload(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).into_bounded_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str().into_bounded_string()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[inline]
fn drop_guarded<T>(value: T) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(move || drop(value))) {
        drop_panic_payload(payload);
    }
}

/// Executes a synchronous guest closure behind a double-panic-safe containment
/// boundary.
///
/// Any unwind is caught, its payload is normalized and dropped inside an inner
/// unwind guard, and converted into [`BoundaryError::Panicked`] tagged with
/// `phase`.
pub fn catch_boundary_panic<F, T>(phase: BoundaryPhase, f: F) -> Result<T, BoundaryError>
where
    F: FnOnce() -> T,
{
    catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
        let diag = normalize_and_drop_panic(payload);
        BoundaryError::Panicked {
            phase,
            diagnostic: diag.as_str().to_owned(),
        }
    })
}

/// Future wrapper that catches panics during every `poll()` and during `drop()`.
///
/// If the inner future panics while polled, `PanicSafeFuture` resolves to
/// `Err(BoundaryError::Panicked { .. })` and drops the inner future behind a
/// double-panic-safe guard without unwinding into the host Tokio executor.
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
                let completed = self.future.take();
                drop_guarded(completed);
                Poll::Ready(Ok(value))
            }
            Err(err) => {
                let poisoned = self.future.take();
                drop_guarded(poisoned);
                Poll::Ready(Err(err))
            }
        }
    }
}

impl<F> Drop for PanicSafeFuture<F> {
    fn drop(&mut self) {
        if let Some(future) = self.future.take() {
            drop_guarded(future);
        }
    }
}

/// Type-erased poll callback for a foreign future driven by the host executor.
pub type GuestPollFn<T> =
    Box<dyn FnMut(&mut TaskContext<'_>) -> Poll<Result<T, BoundaryError>> + Send>;

/// Type-erased cancellation/cleanup callback invoked if a [`HostDrivenFuture`]
/// is dropped before completing.
pub type GuestCancelFn = Box<dyn FnOnce() + Send>;

/// Host-driven future seam for foreign runtimes (e.g., `stabby` or Wasm/C async
/// state machines).
///
/// The host Tokio executor drives [`Future::poll`] directly; the foreign
/// plugin never spawns its own Tokio runtime. Every poll and cancellation hook
/// is guarded against panics and double-panics on payload drop.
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
                drop_guarded((poll_fn, on_cancel));
                Poll::Ready(result)
            }
            Err(panic_err) => {
                self.completed = true;
                let poll_fn = self.poll_fn.take();
                drop_guarded(poll_fn);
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
            drop_guarded(poll_fn);
        }
    }
}

static NEXT_SCOPE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

tokio::task_local! {
    static ACTIVE_SCOPE_IDS: (InlineStack<u64, 8>, Arc<std::sync::atomic::AtomicU64>);
}

fn current_task_scope_depth(scope_id: u64) -> usize {
    ACTIVE_SCOPE_IDS
        .try_with(|(ids, _)| ids.count_matching(|&id| id == scope_id))
        .unwrap_or(0)
}

fn mark_current_task_self_draining(scope_id: u64) {
    let _ = ACTIVE_SCOPE_IDS.try_with(|(ids, draining_id)| {
        if ids.count_matching(|&id| id == scope_id) > 0 {
            draining_id.store(scope_id, std::sync::atomic::Ordering::Release);
        }
    });
}

fn is_current_task_self_draining(scope_id: u64) -> bool {
    ACTIVE_SCOPE_IDS
        .try_with(|(_, draining_id)| {
            draining_id.load(std::sync::atomic::Ordering::Acquire) == scope_id
        })
        .unwrap_or(false)
}

async fn with_active_scope<F: Future>(scope_id: u64, future: F) -> F::Output {
    let (mut ids, draining_id) = ACTIVE_SCOPE_IDS
        .try_with(|(ids, d)| (ids.clone(), Arc::clone(d)))
        .unwrap_or_else(|_| {
            (
                InlineStack::default(),
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
            )
        });
    ids.push(scope_id);
    ACTIVE_SCOPE_IDS.scope((ids, draining_id), future).await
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
        state.active_tasks = state
            .active_tasks
            .checked_add(1)
            .expect("HostAsyncScope active_tasks counter overflowed usize");
        Ok(ActiveTaskGuard {
            inner: Some(Arc::clone(self)),
        })
    }

    async fn close_and_drain(&self) {
        mark_current_task_self_draining(self.id);
        {
            let mut state = self.state.lock();
            state.closing = true;
        }
        self.cancel_notify.notify_waiters();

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
                state.active_tasks = state
                    .active_tasks
                    .checked_sub(1)
                    .expect("HostAsyncScope active_tasks counter underflowed");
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
///
/// Backed directly by a single [`JoinHandle<Result<T, BoundaryError>>`] with
/// zero auxiliary `oneshot` allocation.
pub struct HostTaskHandle<T> {
    join: JoinHandle<Result<T, BoundaryError>>,
}

impl<T> HostTaskHandle<T> {
    /// Awaits the task outcome, preserving any task panic as
    /// [`BoundaryError::Panicked`] and mapping explicit/generation cancellation
    /// to [`BoundaryError::Cancelled`].
    pub async fn await_result(self) -> Result<T, BoundaryError> {
        match self.join.await {
            Ok(result) => result,
            Err(join_err) if join_err.is_panic() => {
                let diag = normalize_and_drop_panic(join_err.into_panic());
                Err(BoundaryError::Panicked {
                    phase: BoundaryPhase::FuturePoll,
                    diagnostic: diag.as_str().to_owned(),
                })
            }
            Err(_) => Err(BoundaryError::Cancelled),
        }
    }

    /// Explicitly aborts the task early.
    pub fn abort(&self) {
        self.join.abort();
    }
}

/// Generation-owned host async execution scope attached to a [`ForeignContext`].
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

    /// Transitions this scope to closing, aborts all generation-owned tasks,
    /// and waits until all active tasks and guarded invocations finish dropping.
    pub async fn close_and_drain(&self) {
        self.inner.close_and_drain().await;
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
        let scope_id = inner.id;

        let join = tokio::spawn(with_active_scope(scope_id, async move {
            let _guard = guard;
            run_cancellable(&inner, BoundaryPhase::FuturePoll, future).await
        }));

        Ok(HostTaskHandle { join })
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
        with_active_scope(self.inner.id, run_cancellable(&self.inner, phase, future)).await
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
    tokio::pin!(safe_future);
    let cancelled = inner.cancel_notify.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();
    if inner.state.lock().closing && !is_current_task_self_draining(inner.id) {
        return Err(BoundaryError::Cancelled);
    }
    std::future::poll_fn(|cx| {
        if !is_current_task_self_draining(inner.id) && cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(BoundaryError::Cancelled));
        }
        match safe_future.as_mut().poll(cx) {
            Poll::Ready(Ok(inner_result)) => Poll::Ready(inner_result),
            Poll::Ready(Err(boundary_err)) => Poll::Ready(Err(boundary_err)),
            Poll::Pending => {
                if !is_current_task_self_draining(inner.id) && inner.state.lock().closing {
                    Poll::Ready(Err(BoundaryError::Cancelled))
                } else {
                    Poll::Pending
                }
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests;
