//! Host-driven async execution, generation cancellation, and panic containment tests.

use crate::harness;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};

use cordis_core::{Context, FiberHandle, Plugin, PreparedPlugin};
use cordis_executor::{
    BoundaryError, BoundaryPhase, ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin,
    HostAsyncScope, HostDrivenFuture, PanicSafeFuture, PluginExecutor,
};
use parking_lot::Mutex;
use tokio::sync::Notify;

#[derive(Default)]
struct Captures(Mutex<Vec<ForeignContext>>);

impl Captures {
    fn latest(&self) -> Option<ForeignContext> {
        self.0.lock().last().cloned()
    }
}

struct CaptureExecutor(Arc<Captures>);

impl PluginExecutor for CaptureExecutor {
    type Config = ();
    type Definition = ();
    type Instance = CaptureInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<CaptureInstance, Infallible>> {
        let captures = Arc::clone(&self.0);
        Box::pin(async move { Ok(CaptureInstance(captures)) })
    }
}

struct CaptureInstance(Arc<Captures>);

impl ForeignInstance for CaptureInstance {
    type Error = Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        self.0.0.lock().push(context);
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

async fn mount_foreign(root: &Context, name: &str) -> (FiberHandle, ForeignContext, Arc<Captures>) {
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new(name, Arc::new(CaptureExecutor(Arc::clone(&captures))));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let foreign_ctx = captures
        .latest()
        .expect("foreign context should be delivered on activate");
    (handle, foreign_ctx, captures)
}

harness::cordis_test! {
async fn host_driven_future_and_spawned_tasks_drain_deterministically_on_dispose() {
    let root = Context::new();
    let (handle, foreign_ctx, _exec) = mount_foreign(&root, "async-host-driven").await;
    let scope = HostAsyncScope::bind(&foreign_ctx).unwrap();

    // 1. A host-driven foreign future polled directly by the host Tokio runtime.
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_ref = Arc::clone(&polls);
    let driven = HostDrivenFuture::new(
        move |cx| {
            let count = polls_ref.fetch_add(1, Ordering::SeqCst);
            if count < 2 {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(Ok(42usize))
            }
        },
        None,
    );
    let result = scope
        .spawn_host_driven(driven)
        .unwrap()
        .await_result()
        .await;
    assert_eq!(result, Ok(42));
    assert_eq!(polls.load(Ordering::SeqCst), 3);

    // 2. An in-flight host-driven future that stays pending until generation disposal.
    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let cancel_ref = Arc::clone(&cancel_count);

    let pending_future = HostDrivenFuture::<()>::new(
        move |_cx| {
            started_ref.notify_one();
            Poll::Pending
        },
        Some(Box::new(move || {
            cancel_ref.fetch_add(1, Ordering::SeqCst);
        })),
    );
    let pending_handle = scope.spawn_host_driven(pending_future).unwrap();
    started.notified().await;
    assert_eq!(scope.active_tasks(), 1);

    // Disposing the Fiber must cancel the in-flight future and wait for its
    // cancellation hook and task drain to complete BEFORE dispose() returns.
    handle.dispose().await.unwrap();
    assert!(scope.is_closing());
    assert_eq!(scope.active_tasks(), 0);
    assert_eq!(cancel_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        pending_handle.await_result().await,
        Err(BoundaryError::Cancelled)
    );

    // Post-disposal task admission must fail deterministically.
    assert!(
        scope
            .spawn_task(async { Ok::<(), BoundaryError>(()) })
            .is_err()
    );
}
}

harness::cordis_test! {
async fn restart_cancels_and_drains_old_generation_before_replacement_runs() {
    let root = Context::new();
    let (handle, old_ctx, executor) = mount_foreign(&root, "async-restart-drain").await;
    let old_scope = HostAsyncScope::bind(&old_ctx).unwrap();

    let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let events_ref = Arc::clone(&events);

    let task = old_scope
        .spawn_host_driven(HostDrivenFuture::<()>::new(
            move |_cx| {
                started_ref.notify_one();
                Poll::Pending
            },
            Some(Box::new(move || {
                events_ref.lock().push("old_generation_cancelled");
            })),
        ))
        .unwrap();
    started.notified().await;
    assert_eq!(old_scope.active_tasks(), 1);

    handle.restart().await.unwrap();
    events.lock().push("restart_returned");

    assert!(old_scope.is_closing());
    assert_eq!(old_scope.active_tasks(), 0);
    assert_eq!(task.await_result().await, Err(BoundaryError::Cancelled));
    assert_eq!(
        *events.lock(),
        vec!["old_generation_cancelled", "restart_returned"]
    );

    // New generation binds cleanly and runs its own tasks.
    let new_ctx = executor
        .latest()
        .expect("replacement generation context should exist");
    let new_scope = HostAsyncScope::bind(&new_ctx).unwrap();
    let out = new_scope
        .spawn_task(async { Ok::<&'static str, BoundaryError>("fresh-gen") })
        .unwrap()
        .await_result()
        .await;
    assert_eq!(out, Ok("fresh-gen"));

    handle.dispose().await.unwrap();
}
}

struct PanickingDropFuture {
    dropped: Arc<AtomicBool>,
    started: Arc<Notify>,
}

impl Future for PanickingDropFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        self.started.notify_one();
        Poll::Pending
    }
}

impl Drop for PanickingDropFuture {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
        panic!("boom in guest drop");
    }
}

harness::cordis_test! {
async fn panics_across_all_phases_are_contained_without_poisoning_sibling_fibers() {
    let root = Context::new();
    let (faulty_handle, faulty_ctx, _exec_a) = mount_foreign(&root, "faulty-guest").await;
    let (healthy_handle, healthy_ctx, _exec_b) = mount_foreign(&root, "healthy-sibling").await;

    let faulty_scope = HostAsyncScope::bind(&faulty_ctx).unwrap();
    let healthy_scope = HostAsyncScope::bind(&healthy_ctx).unwrap();

    // 1. Synchronous panic during `apply`.
    let apply_err = faulty_scope
        .invoke_sync(BoundaryPhase::Apply, || -> Result<(), BoundaryError> {
            panic!("apply exploded");
        })
        .unwrap_err();
    assert_eq!(
        apply_err,
        BoundaryError::Panicked {
            phase: BoundaryPhase::Apply,
            diagnostic: "apply exploded".to_owned(),
        }
    );

    // 2. Async poll-time panic during a service call.
    let service_err = faulty_scope
        .invoke_guarded(BoundaryPhase::ServiceCall, || {
            Ok(async {
                tokio::task::yield_now().await;
                if std::hint::black_box(true) { panic!("service poll exploded"); }
                Ok::<(), BoundaryError>(())
            })
        })
        .await
        .unwrap_err();
    assert_eq!(
        service_err,
        BoundaryError::Panicked {
            phase: BoundaryPhase::ServiceCall,
            diagnostic: "service poll exploded".to_owned(),
        }
    );

    // 3. Synchronous panic during an event callback.
    let event_err = faulty_scope
        .invoke_sync(
            BoundaryPhase::EventCallback,
            || -> Result<(), BoundaryError> {
                panic!("event listener exploded");
            },
        )
        .unwrap_err();
    assert_eq!(
        event_err,
        BoundaryError::Panicked {
            phase: BoundaryPhase::EventCallback,
            diagnostic: "event listener exploded".to_owned(),
        }
    );

    // 4. Poll panic inside a HostDrivenFuture whose cancel hook also panics.
    let cancel_ran = Arc::new(AtomicBool::new(false));
    let cancel_ran_ref = Arc::clone(&cancel_ran);
    let poll_err = faulty_scope
        .spawn_host_driven(HostDrivenFuture::<()>::new(
            |_cx| panic!("host driven poll exploded"),
            Some(Box::new(move || {
                cancel_ran_ref.store(true, Ordering::SeqCst);
                panic!("cancel hook also exploded");
            })),
        ))
        .unwrap()
        .await_result()
        .await
        .unwrap_err();
    assert_eq!(
        poll_err,
        BoundaryError::Panicked {
            phase: BoundaryPhase::FuturePoll,
            diagnostic: "host driven poll exploded".to_owned(),
        }
    );
    assert!(cancel_ran.load(Ordering::SeqCst));

    // 5. Panicking Drop on a guest future cancelled by disposal is contained.
    let drop_ran = Arc::new(AtomicBool::new(false));
    let drop_ran_ref = Arc::clone(&drop_ran);
    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let drop_task = faulty_scope
        .spawn_task(async move {
            let _ = PanicSafeFuture::new(
                BoundaryPhase::FuturePoll,
                PanickingDropFuture {
                    dropped: drop_ran_ref,
                    started: started_ref,
                },
            )
            .await;
            Ok::<(), BoundaryError>(())
        })
        .unwrap();
    started.notified().await;

    faulty_handle.dispose().await.unwrap();
    assert!(drop_ran.load(Ordering::SeqCst));
    assert_eq!(faulty_scope.active_tasks(), 0);
    assert_eq!(
        drop_task.await_result().await,
        Err(BoundaryError::Cancelled)
    );

    // 6. Unrelated sibling Fiber remains completely healthy and unaffected.
    let healthy_out = healthy_scope
        .spawn_task(async { Ok::<usize, BoundaryError>(777) })
        .unwrap()
        .await_result()
        .await;
    assert_eq!(healthy_out, Ok(777));
    assert_eq!(healthy_scope.active_tasks(), 0);

    healthy_handle.dispose().await.unwrap();
}
}
