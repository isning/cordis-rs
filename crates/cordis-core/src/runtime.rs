//! Independent reference-counted runtime binding for framework completion and
//! observation work (`AP-18`, `AP-73`, ADR 0029).
//!
//! Replaces the process-global `completion_runtime()` singleton with a per-Root
//! `Arc<RuntimeBinding>` shared by [`crate::context::Root`],
//! [`crate::observation::ObservationHub`], and every handed-off `DetachedWork`,
//! completion task, or observation task.
//!
//! - When [`crate::RootConfig::with_runtime`] supplies an explicit Tokio
//!   [`tokio::runtime::Handle`], all completion and observation tasks run on
//!   that handle with zero extra OS threads.
//! - Otherwise, multi-thread caller runtimes are captured opportunistically for
//!   [`RuntimeBinding::detach`], and a single-worker fallback Tokio runtime is
//!   lazily initialized in a [`std::sync::OnceLock`] only when needed.
//! - `fallback_rt.shutdown_background()` runs exclusively inside
//!   [`RuntimeBinding::drop`], guaranteeing that every submitted `DetachedWork`
//!   and observation task finishes before the fallback runtime is reclaimed.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

pub(crate) struct RuntimeBinding {
    /// Explicitly injected handle from `RootConfig::with_runtime(handle)`.
    explicit: Option<tokio::runtime::Handle>,
    /// Multi-thread handle opportunistically captured at `Root` creation when
    /// no explicit handle was configured.
    captured: Option<tokio::runtime::Handle>,
    /// Lazily constructed single-worker fallback runtime, shut down only in
    /// `RuntimeBinding::drop` after all `Arc<RuntimeBinding>` clones drop.
    fallback_rt: OnceLock<tokio::runtime::Runtime>,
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

static SHARED_UNATTACHED: OnceLock<Arc<RuntimeBinding>> = OnceLock::new();

impl RuntimeBinding {
    /// Reuse one lazily initialized unattached binding (with `captured: None`
    /// so it never poisons unrelated callers with an earlier caller's runtime)
    /// across unattached completion helpers, giving zero threads when unused
    /// and a fixed single-worker fallback runtime once needed (ADR 0029).
    pub(crate) fn shared_unattached() -> Arc<Self> {
        Arc::clone(SHARED_UNATTACHED.get_or_init(|| {
            Arc::new(Self {
                explicit: None,
                captured: None,
                fallback_rt: OnceLock::new(),
            })
        }))
    }

    pub(crate) fn new(explicit: Option<tokio::runtime::Handle>) -> Arc<Self> {
        let captured = if explicit.is_none() {
            tokio::runtime::Handle::try_current()
                .ok()
                .filter(|h| h.runtime_flavor() != tokio::runtime::RuntimeFlavor::CurrentThread)
        } else {
            None
        };
        Arc::new(Self {
            explicit,
            captured,
            fallback_rt: OnceLock::new(),
        })
    }

    /// Handle for completion/cleanup work: explicit injected handle if present,
    /// otherwise the lazily initialized single-worker fallback runtime.
    pub(crate) fn completion_handle(&self) -> &tokio::runtime::Handle {
        if let Some(handle) = &self.explicit {
            return handle;
        }
        self.fallback_rt
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_name("cordis-completion")
                    .enable_all()
                    .build()
                    .expect("Cordis completion runtime construction must succeed")
            })
            .handle()
    }

    /// Detach runtime-agnostic framework work from caller polling.
    pub(crate) fn detach(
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
        let target = tokio::runtime::Handle::try_current()
            .ok()
            .filter(|h| h.runtime_flavor() != tokio::runtime::RuntimeFlavor::CurrentThread)
            .or_else(|| self.captured.clone());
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
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _join = handle.spawn(work);
        } else {
            let _join = self.spawn_completion(work);
        }
    }
}
