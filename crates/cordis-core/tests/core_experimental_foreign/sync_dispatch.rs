//! Public behavior of a core-owned synchronous Event-dispatch cursor.

use crate::harness::{self, cordis_test};

use cordis_core::event::{ListenerOptions, mapper_sync, observer, observer_sync, responder_sync};
use cordis_core::sync_dispatch::{SyncDispatchError, SyncDispatchSession};
use cordis_core::{Context, Event, QueryOutcome, Routing};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Ask;

impl Event for Ask {
    const NAME: &'static str = "experimental/sync-dispatch-ask";
    type Args = usize;
    type Output = usize;
}

struct Flow;

impl Event for Flow {
    const NAME: &'static str = "experimental/sync-dispatch-flow";
    type Args = usize;
    type Output = usize;
}

cordis_test! {
    async fn query_keeps_core_order_first_answer_and_once_claims() {
        let context = Context::new();
        context
            .on_with::<Ask, _>(
                responder_sync(|_, value| Ok::<_, Infallible>(Some(value + 1))),
                ListenerOptions::default().once(),
            )
            .unwrap();
        context
            .on_with::<Ask, _>(
                responder_sync(|_, value| Ok::<_, Infallible>(Some(value + 2))),
                ListenerOptions::default().once(),
            )
            .unwrap();

        let mut first = SyncDispatchSession::new(context.query::<Ask>(Routing::Unscoped, 4));
        assert_eq!(first.drive().unwrap().unwrap(), QueryOutcome::Answer(5));
        assert_eq!(first.drive().unwrap_err(), SyncDispatchError::Completed);

        let mut second = SyncDispatchSession::new(context.query::<Ask>(Routing::Unscoped, 4));
        assert_eq!(second.drive().unwrap().unwrap(), QueryOutcome::Answer(6));
    }
}

cordis_test! {
    async fn waterfall_keeps_the_core_owned_cursor_and_runs_callbacks_without_store_locks() {
        let context = Context::new();
        let reentered = Arc::new(AtomicUsize::new(0));
        context
            .on::<Flow, _>(mapper_sync({
                let context = context.clone();
                let reentered = reentered.clone();
                move |_, value| {
                    let registration = context
                        .on::<Ask, _>(observer_sync(|_, _| Ok::<_, Infallible>(())))
                        .expect("guest callback may reenter Event registration");
                    assert!(registration.remove());
                    reentered.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(value + 2)
                }
            }))
            .unwrap();
        context
            .on::<Flow, _>(mapper_sync(|_, value| Ok::<_, Infallible>(value * 3)))
            .unwrap();

        let dispatch =
            context.waterfall::<Flow, _, _, Infallible>(Routing::Unscoped, 2, |value| async move {
                Ok(value + 1)
            });
        let mut session = SyncDispatchSession::new(dispatch);
        assert_eq!(session.drive().unwrap().unwrap(), 13);
        assert_eq!(reentered.load(Ordering::SeqCst), 1);
    }
}

cordis_test! {
    async fn suspension_is_refused_until_progress_then_completion_is_one_shot() {
        let context = Context::new();
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        context
            .on::<Ask, _>(observer({
                let entered = entered.clone();
                let release = release.clone();
                move |_, _| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.fetch_add(1, Ordering::SeqCst);
                        release.acquire().await.unwrap().forget();
                        Ok::<(), Infallible>(())
                    }
                }
            }))
            .unwrap();

        let mut session = SyncDispatchSession::new(context.emit::<Ask>(Routing::Unscoped, 4));
        assert_eq!(session.drive().unwrap_err(), SyncDispatchError::Pending);
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        release.add_permits(1);
        assert!(session.drive().unwrap().is_ok());
        assert_eq!(session.drive().unwrap_err(), SyncDispatchError::Completed);
    }
}

#[test]
fn sync_dispatch_boundary_table_enforces_repeated_pending_and_panic_completion_latch() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};

    enum StubFutureMode {
        ImmediateReady(u32),
        StuckPending,
        PanicsOnce,
    }

    struct StubFuture {
        mode: StubFutureMode,
        polls: usize,
    }

    impl std::future::Future for StubFuture {
        type Output = u32;
        fn poll(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<u32> {
            self.polls += 1;
            match self.mode {
                StubFutureMode::ImmediateReady(v) => Poll::Ready(v),
                StubFutureMode::StuckPending => Poll::Pending,
                StubFutureMode::PanicsOnce => {
                    assert_eq!(
                        self.polls, 1,
                        "panicked future must never be polled a second time"
                    );
                    panic!("sync-dispatch-guest-panic");
                }
            }
        }
    }

    let mut ready_session = SyncDispatchSession::new(StubFuture {
        mode: StubFutureMode::ImmediateReady(42),
        polls: 0,
    });
    assert_eq!(ready_session.drive(), Ok(42));
    assert_eq!(ready_session.drive(), Err(SyncDispatchError::Completed));
    assert_eq!(ready_session.drive(), Err(SyncDispatchError::Completed));

    let mut pending_session = SyncDispatchSession::new(StubFuture {
        mode: StubFutureMode::StuckPending,
        polls: 0,
    });
    assert_eq!(pending_session.drive(), Err(SyncDispatchError::Pending));
    assert_eq!(pending_session.drive(), Err(SyncDispatchError::Pending));

    let mut panic_session = SyncDispatchSession::new(StubFuture {
        mode: StubFutureMode::PanicsOnce,
        polls: 0,
    });
    let caught = catch_unwind(AssertUnwindSafe(|| panic_session.drive()));
    assert!(caught.is_err(), "first drive propagates unwind");
    assert_eq!(
        panic_session.drive(),
        Err(SyncDispatchError::Completed),
        "caught unwind must leave session latched as Completed"
    );
}
