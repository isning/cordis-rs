//! 4-state `Copy`, destructor-free caller TLS isolation (`CallerTlsState`),
//! `HostCallerAuthority`, and poll-scoped `Send` `LocalServiceHopFuture`.

use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context as TaskContext, Poll};

/// Host-stamped authority describing the direct caller of a service hop.
///
/// Always `Copy` and destructor-free so native `cdylib` plugins register zero
/// `__cxa_thread_atexit` TLS destructors on host worker threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCallerAuthority {
    /// Opaque host token identifying the direct caller frame.
    pub token: u64,
    /// Stable monotonic generation for the active plugin/fiber instance.
    pub generation: u64,
}

impl HostCallerAuthority {
    /// Constructs a new [`HostCallerAuthority`].
    #[must_use]
    pub const fn new(token: u64, generation: u64) -> Self {
        Self { token, generation }
    }
}

/// 4-state `Copy`, destructor-free TLS state for caller isolation across
/// synchronous and asynchronous local service hops, events, and spawned tasks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallerTlsState {
    /// No explicit hop override is active; inherits ambient host state.
    #[default]
    Inherited,
    /// Outbound call frame stamped by the caller prior to entering a callee.
    Outbound(HostCallerAuthority),
    /// Inbound call frame visible inside a local service callee.
    Inbound(HostCallerAuthority),
    /// Explicitly cleared caller boundary (e.g. `Event` dispatch or `spawn_task`).
    Cleared,
}

thread_local! {
    static CALLER_TLS: Cell<CallerTlsState> = const { Cell::new(CallerTlsState::Inherited) };
}

/// Returns the current thread-local [`CallerTlsState`].
#[must_use]
pub fn current_caller_tls_state() -> CallerTlsState {
    CALLER_TLS.with(Cell::get)
}

/// Stack RAII guard restoring the prior [`CallerTlsState`] on normal return
/// **and** panic unwind.
pub struct TlsRestoreGuard {
    prev: CallerTlsState,
    _not_send_sync: core::marker::PhantomData<*mut ()>,
}

impl TlsRestoreGuard {
    /// Installs `next` and returns a guard that restores the previous state on drop.
    #[must_use]
    pub fn enter(next: CallerTlsState) -> Self {
        let prev = CALLER_TLS.with(|slot| {
            let old = slot.get();
            slot.set(next);
            old
        });
        Self {
            prev,
            _not_send_sync: core::marker::PhantomData,
        }
    }
}

impl Drop for TlsRestoreGuard {
    fn drop(&mut self) {
        let prev = self.prev;
        let _ = CALLER_TLS.try_with(|slot| slot.set(prev));
    }
}

/// Runs synchronous closure `f` with `state` installed for the duration of the call.
pub fn with_caller_tls_state<R>(state: CallerTlsState, f: impl FnOnce() -> R) -> R {
    let _guard = TlsRestoreGuard::enter(state);
    f()
}

/// Enters a synchronous local service hop: promotes `Outbound(auth)` to
/// `Inbound(auth)`, keeps explicit `Inbound(auth)`, and leaves `Cleared` /
/// `Inherited` isolated.
pub fn enter_local_service_hop_sync<R>(f: impl FnOnce() -> R) -> R {
    let next = match current_caller_tls_state() {
        CallerTlsState::Outbound(auth) | CallerTlsState::Inbound(auth) => {
            CallerTlsState::Inbound(auth)
        }
        CallerTlsState::Cleared => CallerTlsState::Cleared,
        CallerTlsState::Inherited => CallerTlsState::Inherited,
    };
    with_caller_tls_state(next, f)
}

/// Poll-scoped `Send` future wrapper that installs a [`CallerTlsState`] on every
/// `poll` and restores the previous state on return or panic unwind.
pub struct LocalServiceHopFuture<F> {
    state: CallerTlsState,
    inner: F,
}

impl<F> LocalServiceHopFuture<F> {
    /// Wraps `inner` so every poll executes under `state`.
    #[must_use]
    pub const fn new(state: CallerTlsState, inner: F) -> Self {
        Self { state, inner }
    }
}

impl<F: Future> Future for LocalServiceHopFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // SAFETY: We never move `inner` out of `self`; `state` is `Copy + Unpin`.
        let (state, inner) = unsafe {
            let this = self.get_unchecked_mut();
            (this.state, Pin::new_unchecked(&mut this.inner))
        };
        let _guard = TlsRestoreGuard::enter(state);
        inner.poll(cx)
    }
}

/// Wraps an async local service hop so every poll observes `Outbound(auth) -> Inbound(auth)`
/// (or preserves `Cleared` / `Inherited`), restoring the prior TLS state after each poll.
/// When `explicit` is `None`, the current thread's caller TLS state is captured eagerly when
/// the hop future is constructed.
#[must_use]
pub fn enter_local_service_hop_async<F>(
    explicit: Option<CallerTlsState>,
    inner: F,
) -> LocalServiceHopFuture<F> {
    let resolved = match explicit.unwrap_or_else(current_caller_tls_state) {
        CallerTlsState::Outbound(auth) | CallerTlsState::Inbound(auth) => {
            CallerTlsState::Inbound(auth)
        }
        CallerTlsState::Cleared => CallerTlsState::Cleared,
        CallerTlsState::Inherited => CallerTlsState::Inherited,
    };
    LocalServiceHopFuture::new(resolved, inner)
}
