//! Independent reference-counted runtime binding for framework completion,
//! execution-handle resolution, and checked-CAS primitives.
//!
//! Replaces the process-global `completion_runtime()` singleton with a per-Root
//! `Arc<RuntimeBinding>` shared by [`crate::context::Root`],
//! [`crate::observation::ObservationHub`], and every handed-off `DetachedWork`,
//! completion task, or observation task.
//!
//! - [`RuntimeBinding::completion_handle`] drives uncancellable lifecycle
//!   convergence and cleanup tasks: on native hosts it uses an explicit
//!   [`RootConfig::with_runtime`](crate::RootConfig::with_runtime) handle or a
//!   dedicated 1-worker multi-thread fallback runtime; on `wasm` targets it
//!   resolves `explicit -> try_current -> captured` (capturing `CurrentThread`
//!   handles and calling `enable_all()` only when `not(target_os = "unknown")`).
//! - [`RuntimeBinding::execution_handle`] resolves the non-ephemeral execution
//!   handle for host executors and loaders, filtering out transient
//!   `RuntimeFlavor::CurrentThread` handles on native hosts so `block_on`
//!   callers never deadlock or orphan background tasks.
//! - `fallback_rt.shutdown_background()` runs exclusively inside
//!   [`RuntimeBinding::drop`], guaranteeing that every submitted `DetachedWork`
//!   and completion task finishes before the fallback runtime is reclaimed.

use std::future::Future;
use std::pin::Pin;
#[cfg(any(test, feature = "internal-api"))]
use std::sync::atomic::AtomicUsize;
#[cfg(feature = "internal-api")]
use std::sync::atomic::{AtomicI32, AtomicU32};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::runtime as tokio_rt;
#[cfg(not(target_family = "wasm"))]
use tokio::runtime::RuntimeFlavor;
use tokio_rt::{Builder as TokioBuilder, Handle, Runtime as TokioRuntime};

#[inline]
const fn rmw_initial_load_order(order: Ordering) -> Ordering {
    match order {
        Ordering::Release => Ordering::Relaxed,
        Ordering::AcqRel => Ordering::Acquire,
        other => other,
    }
}

/// Atomically increments `atomic` by `1` using `compare_exchange_weak`,
/// returning `Some(previous)` on success or `None` at `u64::MAX` without
/// mutating the counter.
pub fn fetch_checked_add_one_u64(atomic: &AtomicU64, order: Ordering) -> Option<u64> {
    let mut current = atomic.load(rmw_initial_load_order(order));
    loop {
        let next = current.checked_add(1)?;
        match atomic.compare_exchange_weak(current, next, order, Ordering::Relaxed) {
            Ok(prev) => return Some(prev),
            Err(actual) => current = actual,
        }
    }
}

/// Atomically increments `atomic` by `1` using `compare_exchange_weak`,
/// returning `Some(previous)` on success or `None` at `usize::MAX` without
/// mutating the counter.
#[cfg(any(test, feature = "internal-api"))]
pub fn fetch_checked_add_one_usize(atomic: &AtomicUsize, order: Ordering) -> Option<usize> {
    let mut current = atomic.load(rmw_initial_load_order(order));
    loop {
        let next = current.checked_add(1)?;
        match atomic.compare_exchange_weak(current, next, order, Ordering::Relaxed) {
            Ok(prev) => return Some(prev),
            Err(actual) => current = actual,
        }
    }
}

/// Atomically increments `atomic` by `1` using `compare_exchange_weak`,
/// returning `Some(previous)` on success or `None` at `u32::MAX` without
/// mutating the counter.
#[cfg(feature = "internal-api")]
pub fn fetch_checked_add_one_u32(atomic: &AtomicU32, order: Ordering) -> Option<u32> {
    let mut current = atomic.load(rmw_initial_load_order(order));
    loop {
        let next = current.checked_add(1)?;
        match atomic.compare_exchange_weak(current, next, order, Ordering::Relaxed) {
            Ok(prev) => return Some(prev),
            Err(actual) => current = actual,
        }
    }
}

/// Atomically increments `atomic` by `1` using `compare_exchange_weak`,
/// returning `Some(previous)` on success or `None` at `i32::MAX` without
/// mutating the counter.
#[cfg(feature = "internal-api")]
pub fn fetch_checked_add_one_i32(atomic: &AtomicI32, order: Ordering) -> Option<i32> {
    let mut current = atomic.load(rmw_initial_load_order(order));
    loop {
        let next = current.checked_add(1)?;
        match atomic.compare_exchange_weak(current, next, order, Ordering::Relaxed) {
            Ok(prev) => return Some(prev),
            Err(actual) => current = actual,
        }
    }
}

/// Atomically increments `atomic` by `1` iff its value is strictly below
/// `limit` (`AcqRel` on commit, `Acquire` on load/retry), returning
/// `Some(previous)` or `None` when `current >= limit`.
#[cfg(feature = "internal-api")]
pub fn fetch_increment_below_usize(atomic: &AtomicUsize, limit: usize) -> Option<usize> {
    let mut current = atomic.load(Ordering::Acquire);
    loop {
        if current >= limit {
            return None;
        }
        match atomic.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(prev) => return Some(prev),
            Err(actual) => current = actual,
        }
    }
}

/// Atomically adds `delta` to `atomic` with saturation at `u64::MAX`
/// (`Ordering::Relaxed`), returning the previous value.
#[cfg(feature = "internal-api")]
pub fn fetch_saturating_add_u64(atomic: &AtomicU64, delta: u64) -> u64 {
    let mut current = atomic.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(delta);
        match atomic.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(prev) => return prev,
            Err(actual) => current = actual,
        }
    }
}

pub(crate) struct RuntimeBinding {
    /// Explicitly injected handle from `RootConfig::with_runtime(handle)`.
    explicit: Option<Handle>,
    /// Handle opportunistically captured at `Root` creation when no explicit
    /// handle was configured (multi-thread only on native; includes
    /// `CurrentThread` on `wasm`).
    captured: Option<Handle>,
    /// Lazily constructed fallback runtime, shut down only in
    /// `RuntimeBinding::drop` after all `Arc<RuntimeBinding>` clones drop.
    fallback_rt: OnceLock<TokioRuntime>,
}

impl Drop for RuntimeBinding {
    fn drop(&mut self) {
        if let Some(rt) = self.fallback_rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Wrapper used only for Cordis-owned lifecycle futures. A normal `Pending`
/// authorizes transfer to the fallback runtime if the origin executor drops
/// the task during shutdown; a poll unwind never does.
pub(crate) struct DetachedWork<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    pub(crate) work: Option<Pin<Box<F>>>,
    pub(crate) binding: Arc<RuntimeBinding>,
    pub(crate) transfer_on_drop: bool,
}

impl<F> Future for DetachedWork<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let this = self.get_mut();
        this.transfer_on_drop = false;
        let work = this
            .work
            .as_mut()
            .expect("live detached work owns its future");
        match work.as_mut().poll(cx) {
            std::task::Poll::Pending => {
                this.transfer_on_drop = true;
                std::task::Poll::Pending
            }
            std::task::Poll::Ready(()) => {
                this.work.take();
                std::task::Poll::Ready(())
            }
        }
    }
}

impl<F> Drop for DetachedWork<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    fn drop(&mut self) {
        if self.transfer_on_drop
            && let Some(work) = self.work.take()
        {
            let keepalive = Arc::clone(&self.binding);
            let _join = self.binding.completion_handle().spawn(async move {
                let _keepalive = keepalive;
                work.await;
            });
        }
    }
}

#[cfg(any(test, feature = "internal-api"))]
static SHARED_UNATTACHED: OnceLock<Arc<RuntimeBinding>> = OnceLock::new();

#[cfg(not(target_family = "wasm"))]
fn capture_ambient_handle() -> Option<Handle> {
    Handle::try_current()
        .ok()
        .filter(|h| h.runtime_flavor() != RuntimeFlavor::CurrentThread)
}

#[cfg(target_family = "wasm")]
fn capture_ambient_handle() -> Option<Handle> {
    Handle::try_current().ok()
}

#[cfg(not(target_family = "wasm"))]
fn build_fallback_runtime() -> TokioRuntime {
    TokioBuilder::new_multi_thread()
        .worker_threads(1)
        .thread_name("cordis-completion")
        .enable_all()
        .build()
        .expect("Cordis completion runtime construction must succeed")
}

#[cfg(target_family = "wasm")]
fn build_fallback_runtime() -> TokioRuntime {
    let mut builder = TokioBuilder::new_current_thread();
    #[cfg(not(target_os = "unknown"))]
    builder.enable_all();
    builder
        .build()
        .expect("Cordis wasm completion runtime construction must succeed")
}

impl RuntimeBinding {
    /// Reuse one lazily initialized unattached binding (with `captured: None`
    /// so it never poisons unrelated callers with an earlier caller's runtime)
    /// across unattached completion helpers, giving zero threads when unused
    /// and a fixed fallback runtime once needed (ADR 0029).
    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) fn shared_unattached() -> Arc<Self> {
        Arc::clone(SHARED_UNATTACHED.get_or_init(|| {
            Arc::new(Self {
                explicit: None,
                captured: None,
                fallback_rt: OnceLock::new(),
            })
        }))
    }

    pub(crate) fn new(explicit: Option<Handle>) -> Arc<Self> {
        let captured = if explicit.is_none() {
            capture_ambient_handle()
        } else {
            None
        };
        Arc::new(Self {
            explicit,
            captured,
            fallback_rt: OnceLock::new(),
        })
    }

    /// Handle for completion/cleanup work:
    /// - Native hosts: explicit injected handle if present, otherwise the
    ///   lazily initialized 1-worker multi-thread fallback runtime.
    /// - `wasm` targets: `explicit -> try_current -> captured -> current_thread`
    ///   fallback runtime so completion tasks never deadlock single-threaded guests.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn completion_handle(&self) -> Handle {
        if let Some(handle) = &self.explicit {
            return handle.clone();
        }
        self.fallback_rt
            .get_or_init(build_fallback_runtime)
            .handle()
            .clone()
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn has_live_driver(&self) -> bool {
        self.explicit.is_some() || Handle::try_current().is_ok() || self.captured.is_some()
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn completion_handle(&self) -> Handle {
        if let Some(handle) = &self.explicit {
            return handle.clone();
        }
        if let Ok(handle) = Handle::try_current() {
            return handle;
        }
        if let Some(handle) = &self.captured {
            return handle.clone();
        }
        self.fallback_rt
            .get_or_init(build_fallback_runtime)
            .handle()
            .clone()
    }

    /// Handle for general host-executor and loader tasks:
    /// - Native hosts: `explicit -> ambient non-CurrentThread -> captured -> completion_handle`,
    ///   filtering out ephemeral `RuntimeFlavor::CurrentThread` runtimes so
    ///   `block_on` callers cannot deadlock or strand tasks when the ephemeral
    ///   runtime drops.
    /// - `wasm` targets: delegates to [`Self::completion_handle`].
    #[cfg(all(not(target_family = "wasm"), any(test, feature = "internal-api")))]
    pub(crate) fn execution_handle(&self) -> Handle {
        if let Some(handle) = &self.explicit {
            return handle.clone();
        }
        if let Some(handle) = capture_ambient_handle() {
            return handle;
        }
        if let Some(handle) = &self.captured {
            return handle.clone();
        }
        self.completion_handle()
    }

    #[cfg(all(target_family = "wasm", any(test, feature = "internal-api")))]
    pub(crate) fn execution_handle(&self) -> Handle {
        self.completion_handle()
    }

    /// Detach runtime-agnostic framework work from caller polling.
    pub(crate) fn detach(self: &Arc<Self>, work: impl Future<Output = ()> + Send + 'static) {
        if let Some(handle) = &self.explicit {
            let keepalive = Arc::clone(self);
            let _join = handle.spawn(async move {
                let _keepalive = keepalive;
                work.await;
            });
            return;
        }
        let target = capture_ambient_handle().or_else(|| self.captured.clone());
        match target {
            Some(handle) => {
                let _join = handle.spawn(DetachedWork {
                    work: Some(Box::pin(work)),
                    binding: Arc::clone(self),
                    transfer_on_drop: true,
                });
            }
            None => {
                let _join = self.spawn_completion(work);
            }
        }
    }

    /// Spawn runtime-bound framework work so futures created during cleanup,
    /// Plugin apply, or dependent convergence do not migrate across Tokio
    /// drivers when a caller runtime shuts down.
    pub(crate) fn spawn_completion(
        self: &Arc<Self>,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let keepalive = Arc::clone(self);
        self.completion_handle().spawn(async move {
            let _keepalive = keepalive;
            work.await;
        })
    }

    /// Detach an async cleanup on the completion runtime from its first poll.
    pub(crate) fn detach_cleanup(
        self: &Arc<Self>,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        let _join = self.spawn_completion(work);
    }

    /// Spawn a best-effort observation callback task, keeping `self` alive
    /// until the observer completes if dispatched onto the fallback runtime.
    pub(crate) fn spawn_observation(
        self: &Arc<Self>,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        if let Some(handle) = &self.explicit {
            let keepalive = Arc::clone(self);
            let _join = handle.spawn(async move {
                let _keepalive = keepalive;
                work.await;
            });
            return;
        }
        if let Ok(handle) = Handle::try_current() {
            let _join = handle.spawn(work);
        } else {
            let _join = self.spawn_completion(work);
        }
    }
}

#[cfg(test)]
#[cfg(not(target_family = "wasm"))]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CreateScope {
        ExplicitMultiThread,
        AmbientMultiThread,
        EphemeralCurrentThread,
        SharedUnattached,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum QueryScope {
        OffRuntime,
        EphemeralCurrentThread,
        OtherMultiThread,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ExpectedHandle {
        Explicit,
        Captured,
        QueryOther,
        DedicatedFallback,
    }

    struct RuntimeCaptureCase {
        name: &'static str,
        create: CreateScope,
        query: QueryScope,
        expect_completion: ExpectedHandle,
        expect_execution: ExpectedHandle,
    }

    const RUNTIME_CAPTURE_CASES: &[RuntimeCaptureCase] = &[
        RuntimeCaptureCase {
            name: "explicit_mt_dominates_off_runtime",
            create: CreateScope::ExplicitMultiThread,
            query: QueryScope::OffRuntime,
            expect_completion: ExpectedHandle::Explicit,
            expect_execution: ExpectedHandle::Explicit,
        },
        RuntimeCaptureCase {
            name: "explicit_mt_dominates_other_ambient_mt",
            create: CreateScope::ExplicitMultiThread,
            query: QueryScope::OtherMultiThread,
            expect_completion: ExpectedHandle::Explicit,
            expect_execution: ExpectedHandle::Explicit,
        },
        RuntimeCaptureCase {
            name: "ambient_mt_captured_for_execution_while_completion_uses_fallback",
            create: CreateScope::AmbientMultiThread,
            query: QueryScope::OffRuntime,
            expect_completion: ExpectedHandle::DedicatedFallback,
            expect_execution: ExpectedHandle::Captured,
        },
        RuntimeCaptureCase {
            name: "ambient_mt_preserved_when_queried_inside_ephemeral_current_thread",
            create: CreateScope::AmbientMultiThread,
            query: QueryScope::EphemeralCurrentThread,
            expect_completion: ExpectedHandle::DedicatedFallback,
            expect_execution: ExpectedHandle::Captured,
        },
        RuntimeCaptureCase {
            name: "ambient_mt_yields_to_live_caller_mt_on_execution_handle",
            create: CreateScope::AmbientMultiThread,
            query: QueryScope::OtherMultiThread,
            expect_completion: ExpectedHandle::DedicatedFallback,
            expect_execution: ExpectedHandle::QueryOther,
        },
        RuntimeCaptureCase {
            name: "ephemeral_current_thread_at_creation_is_filtered_out",
            create: CreateScope::EphemeralCurrentThread,
            query: QueryScope::EphemeralCurrentThread,
            expect_completion: ExpectedHandle::DedicatedFallback,
            expect_execution: ExpectedHandle::DedicatedFallback,
        },
        RuntimeCaptureCase {
            name: "shared_unattached_filters_ephemeral_current_thread_to_fallback",
            create: CreateScope::SharedUnattached,
            query: QueryScope::EphemeralCurrentThread,
            expect_completion: ExpectedHandle::DedicatedFallback,
            expect_execution: ExpectedHandle::DedicatedFallback,
        },
        RuntimeCaptureCase {
            name: "shared_unattached_uses_caller_mt_for_execution_only",
            create: CreateScope::SharedUnattached,
            query: QueryScope::OtherMultiThread,
            expect_completion: ExpectedHandle::DedicatedFallback,
            expect_execution: ExpectedHandle::QueryOther,
        },
    ];

    fn make_mt() -> TokioRuntime {
        TokioBuilder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn make_ct() -> TokioRuntime {
        TokioBuilder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn runtime_binding_dual_handle_capture_and_filtering_table() {
        crate::run_serialized_core_test(
            "runtime_binding_dual_handle_capture_and_filtering_table",
            || {
                let mut failures = Vec::new();
                for c in RUNTIME_CAPTURE_CASES {
                    let explicit_rt = make_mt();
                    let ambient_mt = make_mt();
                    let create_ct = make_ct();
                    let query_ct = make_ct();
                    let other_mt = make_mt();

                    let binding = match c.create {
                        CreateScope::ExplicitMultiThread => {
                            let _g = create_ct.enter();
                            RuntimeBinding::new(Some(explicit_rt.handle().clone()))
                        }
                        CreateScope::AmbientMultiThread => {
                            let _g = ambient_mt.enter();
                            RuntimeBinding::new(None)
                        }
                        CreateScope::EphemeralCurrentThread => {
                            let _g = create_ct.enter();
                            RuntimeBinding::new(None)
                        }
                        CreateScope::SharedUnattached => RuntimeBinding::shared_unattached(),
                    };

                    let (comp, exec) = match c.query {
                        QueryScope::OffRuntime => {
                            (binding.completion_handle(), binding.execution_handle())
                        }
                        QueryScope::EphemeralCurrentThread => {
                            let _g = query_ct.enter();
                            (binding.completion_handle(), binding.execution_handle())
                        }
                        QueryScope::OtherMultiThread => {
                            let _g = other_mt.enter();
                            (binding.completion_handle(), binding.execution_handle())
                        }
                    };

                    if comp.runtime_flavor() != RuntimeFlavor::MultiThread {
                        failures.push(format!(
                            "[{}] completion_handle returned non-MultiThread {:?}",
                            c.name,
                            comp.runtime_flavor()
                        ));
                    }
                    if exec.runtime_flavor() != RuntimeFlavor::MultiThread {
                        failures.push(format!(
                            "[{}] execution_handle returned non-MultiThread {:?}",
                            c.name,
                            exec.runtime_flavor()
                        ));
                    }

                    let classify = |h: &Handle| -> ExpectedHandle {
                        if h.id() == explicit_rt.handle().id() {
                            ExpectedHandle::Explicit
                        } else if h.id() == ambient_mt.handle().id() {
                            ExpectedHandle::Captured
                        } else if h.id() == other_mt.handle().id() {
                            ExpectedHandle::QueryOther
                        } else {
                            assert_ne!(h.id(), create_ct.handle().id());
                            assert_ne!(h.id(), query_ct.handle().id());
                            ExpectedHandle::DedicatedFallback
                        }
                    };

                    let actual_comp = classify(&comp);
                    let actual_exec = classify(&exec);
                    if actual_comp != c.expect_completion || actual_exec != c.expect_execution {
                        failures.push(format!(
                            "[{}] expected (comp={:?}, exec={:?}), got (comp={:?}, exec={:?})",
                            c.name,
                            c.expect_completion,
                            c.expect_execution,
                            actual_comp,
                            actual_exec
                        ));
                    }
                }
                assert!(
                    failures.is_empty(),
                    "RuntimeCaptureCase table failures:\n{}",
                    failures.join("\n")
                );
            },
        );
    }

    struct CasStepCase {
        name: &'static str,
        initial: u64,
        expect_prev: Option<u64>,
        expect_after: u64,
    }

    const CAS_STEP_CASES: &[CasStepCase] = &[
        CasStepCase {
            name: "zero_increments_to_one",
            initial: 0,
            expect_prev: Some(0),
            expect_after: 1,
        },
        CasStepCase {
            name: "max_minus_one_reaches_max",
            initial: u64::MAX - 1,
            expect_prev: Some(u64::MAX - 1),
            expect_after: u64::MAX,
        },
        CasStepCase {
            name: "max_fails_closed_preserving_max",
            initial: u64::MAX,
            expect_prev: None,
            expect_after: u64::MAX,
        },
    ];

    #[test]
    fn checked_cas_helpers_preserve_boundary_and_contention_invariants() {
        let mut failures = Vec::new();
        for c in CAS_STEP_CASES {
            let cell = AtomicU64::new(c.initial);
            let got = fetch_checked_add_one_u64(&cell, Ordering::SeqCst);
            let after = cell.load(Ordering::SeqCst);
            if got != c.expect_prev || after != c.expect_after {
                failures.push(format!(
                    "[{}] expected ({:?}, {}), got ({:?}, {})",
                    c.name, c.expect_prev, c.expect_after, got, after
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));

        let usize_max = AtomicUsize::new(usize::MAX);
        assert_eq!(
            fetch_checked_add_one_usize(&usize_max, Ordering::Relaxed),
            None
        );
        assert_eq!(usize_max.load(Ordering::Relaxed), usize::MAX);
        let usize_ok = AtomicUsize::new(41);
        assert_eq!(
            fetch_checked_add_one_usize(&usize_ok, Ordering::Relaxed),
            Some(41)
        );
        assert_eq!(usize_ok.load(Ordering::Relaxed), 42);

        #[cfg(feature = "internal-api")]
        {
            let u32_max = AtomicU32::new(u32::MAX);
            assert_eq!(fetch_checked_add_one_u32(&u32_max, Ordering::SeqCst), None);
            let u32_ok = AtomicU32::new(7);
            assert_eq!(
                fetch_checked_add_one_u32(&u32_ok, Ordering::SeqCst),
                Some(7)
            );
            assert_eq!(u32_ok.load(Ordering::SeqCst), 8);

            let i32_max = AtomicI32::new(i32::MAX);
            assert_eq!(fetch_checked_add_one_i32(&i32_max, Ordering::Relaxed), None);
            let i32_ok = AtomicI32::new(1);
            assert_eq!(
                fetch_checked_add_one_i32(&i32_ok, Ordering::Relaxed),
                Some(1)
            );
            assert_eq!(i32_ok.load(Ordering::Relaxed), 2);

            let bounded = AtomicUsize::new(1);
            assert_eq!(fetch_increment_below_usize(&bounded, 2), Some(1));
            assert_eq!(fetch_increment_below_usize(&bounded, 2), None);
            assert_eq!(bounded.load(Ordering::Acquire), 2);

            let sat = AtomicU64::new(u64::MAX - 5);
            assert_eq!(fetch_saturating_add_u64(&sat, 3), u64::MAX - 5);
            assert_eq!(sat.load(Ordering::Relaxed), u64::MAX - 2);
            assert_eq!(fetch_saturating_add_u64(&sat, 10), u64::MAX - 2);
            assert_eq!(sat.load(Ordering::Relaxed), u64::MAX);
        }

        // Exercise multi-thread CAS retry loops deterministically across 4 workers.
        const THREADS: usize = 4;
        const STEPS: usize = 4_000;
        let shared_u64 = Arc::new(AtomicU64::new(0));
        let shared_usize = Arc::new(AtomicUsize::new(0));
        #[cfg(feature = "internal-api")]
        let shared_u32 = Arc::new(AtomicU32::new(0));
        #[cfg(feature = "internal-api")]
        let shared_i32 = Arc::new(AtomicI32::new(0));
        #[cfg(feature = "internal-api")]
        let shared_bounded = Arc::new(AtomicUsize::new(0));
        #[cfg(feature = "internal-api")]
        let shared_sat = Arc::new(AtomicU64::new(0));

        let start = Arc::new(Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let start = Arc::clone(&start);
                let shared_u64 = Arc::clone(&shared_u64);
                let shared_usize = Arc::clone(&shared_usize);
                #[cfg(feature = "internal-api")]
                let shared_u32 = Arc::clone(&shared_u32);
                #[cfg(feature = "internal-api")]
                let shared_i32 = Arc::clone(&shared_i32);
                #[cfg(feature = "internal-api")]
                let shared_bounded = Arc::clone(&shared_bounded);
                #[cfg(feature = "internal-api")]
                let shared_sat = Arc::clone(&shared_sat);
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..STEPS {
                        assert!(
                            fetch_checked_add_one_u64(&shared_u64, Ordering::Relaxed).is_some()
                        );
                        assert!(
                            fetch_checked_add_one_usize(&shared_usize, Ordering::Relaxed).is_some()
                        );
                        #[cfg(feature = "internal-api")]
                        {
                            assert!(
                                fetch_checked_add_one_u32(&shared_u32, Ordering::SeqCst).is_some()
                            );
                            assert!(
                                fetch_checked_add_one_i32(&shared_i32, Ordering::Relaxed).is_some()
                            );
                            let _ =
                                fetch_increment_below_usize(&shared_bounded, THREADS * STEPS / 2);
                            let _ = fetch_saturating_add_u64(&shared_sat, 2);
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(shared_u64.load(Ordering::SeqCst), (THREADS * STEPS) as u64);
        assert_eq!(shared_usize.load(Ordering::SeqCst), THREADS * STEPS);
        #[cfg(feature = "internal-api")]
        {
            assert_eq!(shared_u32.load(Ordering::SeqCst), (THREADS * STEPS) as u32);
            assert_eq!(shared_i32.load(Ordering::SeqCst), (THREADS * STEPS) as i32);
            assert_eq!(shared_bounded.load(Ordering::SeqCst), THREADS * STEPS / 2);
            assert_eq!(
                shared_sat.load(Ordering::SeqCst),
                (THREADS * STEPS * 2) as u64
            );
        }
    }

    #[test]
    fn fetch_checked_add_one_supports_release_and_acqrel_rmw_orderings() {
        for order in [Ordering::Release, Ordering::AcqRel] {
            let a64 = AtomicU64::new(41);
            assert_eq!(fetch_checked_add_one_u64(&a64, order), Some(41));
            assert_eq!(a64.load(Ordering::Acquire), 42);
            let max64 = AtomicU64::new(u64::MAX);
            assert_eq!(fetch_checked_add_one_u64(&max64, order), None);

            let ausize = AtomicUsize::new(7);
            assert_eq!(fetch_checked_add_one_usize(&ausize, order), Some(7));
            assert_eq!(ausize.load(Ordering::Acquire), 8);
            let max_usize = AtomicUsize::new(usize::MAX);
            assert_eq!(fetch_checked_add_one_usize(&max_usize, order), None);

            #[cfg(feature = "internal-api")]
            {
                let a32 = AtomicU32::new(9);
                assert_eq!(fetch_checked_add_one_u32(&a32, order), Some(9));
                assert_eq!(a32.load(Ordering::Acquire), 10);
                let max32 = AtomicU32::new(u32::MAX);
                assert_eq!(fetch_checked_add_one_u32(&max32, order), None);

                let ai32 = AtomicI32::new(-1);
                assert_eq!(fetch_checked_add_one_i32(&ai32, order), Some(-1));
                assert_eq!(ai32.load(Ordering::Acquire), 0);
                let maxi32 = AtomicI32::new(i32::MAX);
                assert_eq!(fetch_checked_add_one_i32(&maxi32, order), None);
            }
        }
    }
}
