//! Issue 32 contract: exact listener occurrences, removal claims, and once consumption.


use event_occurrences_parts::harness;
use crate::common;
#[path = "../event_occurrences_parts/mod.rs"]
mod event_occurrences_parts;
use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    ListenerRegistrationError, around, mapper_sync, observer, observer_sync, responder_sync,
};
use cordis_core::{Context, Event, Plugin, PreparedPlugin, QueryOutcome, Routing};
use futures::FutureExt;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
struct Ping;
impl Event for Ping {
    const NAME: &'static str = "issue32/ping";
    type Args = usize;
    type Output = usize;
}

struct Flow;
impl Event for Flow {
    const NAME: &'static str = "issue32/flow";
    type Args = usize;
    type Output = usize;
}

struct DropAnswer;
impl Event for DropAnswer {
    const NAME: &'static str = "issue32/drop-answer";
    type Args = ();
    type Output = PanicOnLastCaptureDrop;
}

harness::cordis_test! {
async fn duplicate_occurrences_are_independent_and_registration_drop_is_inert() {
    let ctx = Context::new();
    static HITS: AtomicUsize = AtomicUsize::new(0);
    HITS.store(0, Ordering::SeqCst);
    fn callback(_: Context, _: usize) -> Result<(), Infallible> {
        HITS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    let first = ctx.on::<Ping, _>(observer_sync(callback)).unwrap();
    let second = ctx.on::<Ping, _>(observer_sync(callback)).unwrap();
    drop(first);

    ctx.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
    assert_eq!(HITS.load(Ordering::SeqCst), 2, "Drop must not unregister");

    assert!(
        second.remove(),
        "the second exact occurrence is still removable"
    );
    ctx.emit::<Ping>(Routing::Unscoped, 2).await.unwrap();
    assert_eq!(
        HITS.load(Ordering::SeqCst),
        3,
        "removing one duplicate leaves the other"
    );
}

async fn remove_before_snapshot_claim_skips_but_claim_before_remove_finishes_owned_work() {
    let ctx = Context::new();
    let (block_started_tx, block_started_rx) = tokio::sync::oneshot::channel();
    let block_started = Arc::new(Mutex::new(Some(block_started_tx)));
    let block_release = Arc::new(tokio::sync::Notify::new());
    let started = block_started.clone();
    let release = block_release.clone();
    ctx.on::<Ping, _>(observer(move |_, _| {
        let started = started.clone();
        let release = release.clone();
        async move {
            if let Some(tx) = started.lock().take() {
                let _ = tx.send(());
            }
            release.notified().await;
            Ok::<(), Infallible>(())
        }
    }))
    .unwrap();

    let skipped_hits = Arc::new(AtomicUsize::new(0));
    let skipped = skipped_hits.clone();
    let victim = ctx
        .on::<Ping, _>(observer_sync(move |_, _| {
            skipped.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        }))
        .unwrap();

    let emitter = ctx.clone();
    let dispatch = tokio::spawn(async move { emitter.emit::<Ping>(Routing::Unscoped, 1).await });
    block_started_rx.await.unwrap();
    assert!(victim.remove());
    block_release.notify_one();
    dispatch.await.unwrap().unwrap();
    assert_eq!(skipped_hits.load(Ordering::SeqCst), 0);

    let ctx = Context::new();
    let (owned_started_tx, owned_started_rx) = tokio::sync::oneshot::channel();
    let owned_started = Arc::new(Mutex::new(Some(owned_started_tx)));
    let owned_release = Arc::new(tokio::sync::Notify::new());
    let owned_hits = Arc::new(AtomicUsize::new(0));
    let started = owned_started.clone();
    let release = owned_release.clone();
    let hits = owned_hits.clone();
    let registration = ctx
        .on::<Ping, _>(observer(move |_, _| {
            let started = started.clone();
            let release = release.clone();
            let hits = hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = started.lock().take() {
                    let _ = tx.send(());
                }
                release.notified().await;
                Ok::<(), Infallible>(())
            }
        }))
        .unwrap();

    let emitter = ctx.clone();
    let dispatch = tokio::spawn(async move { emitter.emit::<Ping>(Routing::Unscoped, 2).await });
    owned_started_rx.await.unwrap();
    assert!(
        registration.remove(),
        "removal unregisters future claims without joining owned work"
    );
    owned_release.notify_one();
    dispatch.await.unwrap().unwrap();
    assert_eq!(owned_hits.load(Ordering::SeqCst), 1);
    ctx.emit::<Ping>(Routing::Unscoped, 3).await.unwrap();
    assert_eq!(owned_hits.load(Ordering::SeqCst), 1);
}

async fn once_is_consumed_before_callback_and_panic_never_restores_it() {
    let ctx = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let callback_hits = hits.clone();
    let registration = ctx
        .on_with::<Ping, _>(
            observer_sync(move |_, _| -> Result<(), Infallible> {
                callback_hits.fetch_add(1, Ordering::SeqCst);
                panic!("once panic")
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let first = ctx.emit::<Ping>(Routing::Unscoped, 1).await.unwrap_err();
    assert!(matches!(
        first,
        DispatchError::Invocation(ref failure) if failure.kind() == InvocationFailureKind::Panic
    ));
    ctx.emit::<Ping>(Routing::Unscoped, 2).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        !registration.remove(),
        "the winning once claim already unregistered the occurrence"
    );
}
}

struct PanicOnLastCaptureDrop(Arc<AtomicUsize>);

impl Drop for PanicOnLastCaptureDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("once listener capture destroyed");
    }
}

harness::cordis_test! {
async fn parallel_once_listener_capture_destruction_does_not_skip_claimed_sibling() {
    let ctx = Context::new();
    let drops = Arc::new(AtomicUsize::new(0));
    let later_hits = Arc::new(AtomicUsize::new(0));
    let capture = PanicOnLastCaptureDrop(drops.clone());
    let first = ctx
        .on_with::<Ping, _>(
            observer_sync(move |_, _| {
                let _ = &capture;
                Ok::<(), Infallible>(())
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    let hits = later_hits.clone();
    let second = ctx
        .on_with::<Ping, _>(
            observer_sync(move |_, _| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let dispatch = AssertUnwindSafe(ctx.emit_parallel::<Ping>(Routing::Unscoped, 1))
        .catch_unwind()
        .await;
    assert!(
        dispatch.is_ok(),
        "capture Drop escaped dispatch containment"
    );
    let Err(DispatchError::Parallel(failures)) = dispatch.unwrap() else {
        panic!("the first claimed listener's Drop should be reported");
    };
    assert_eq!(failures.failures().len(), 1);
    assert_eq!(failures.failures()[0].kind(), InvocationFailureKind::Panic);
    assert!(failures.failures()[0].registration_id().is_some());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(later_hits.load(Ordering::SeqCst), 1);
    assert!(!first.remove());
    assert!(!second.remove());
    ctx.emit_parallel::<Ping>(Routing::Unscoped, 2)
        .await
        .unwrap();
    assert_eq!(later_hits.load(Ordering::SeqCst), 1);
}

async fn once_around_capture_destruction_is_correlated_invocation_failure() {
    let ctx = Context::new();
    let drops = Arc::new(AtomicUsize::new(0));
    let capture = PanicOnLastCaptureDrop(drops.clone());
    let registration = ctx
        .on_with::<Flow, _>(
            around(
                move |_, value: usize, next: cordis_core::event::Next<Flow>| {
                    let _ = &capture;
                    async move { next.call(value).await }
                },
            ),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let dispatch = AssertUnwindSafe(ctx.waterfall::<Flow, _, _, _>(
        Routing::Unscoped,
        1,
        |value| async move { Ok::<_, Infallible>(value + 1) },
    ))
    .catch_unwind()
    .await;
    assert!(
        dispatch.is_ok(),
        "around capture Drop escaped dispatch containment"
    );
    let Err(DispatchError::Invocation(failure)) = dispatch.unwrap() else {
        panic!("the consumed around listener's Drop should be reported");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.registration_id().is_some());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(!registration.remove());
    assert_eq!(
        ctx.waterfall::<Flow, _, _, _>(Routing::Unscoped, 2, |value| async move {
            Ok::<_, Infallible>(value + 1)
        })
        .await
        .unwrap(),
        3
    );
}

async fn callback_drop_panic_discards_an_answer_even_if_its_drop_also_panics() {
    let ctx = Context::new();
    let callback_drops = Arc::new(AtomicUsize::new(0));
    let answer_drops = Arc::new(AtomicUsize::new(0));
    let capture = PanicOnLastCaptureDrop(callback_drops.clone());
    let answer_drops_for_callback = answer_drops.clone();
    let registration = ctx
        .on_with::<DropAnswer, _>(
            responder_sync(move |_, ()| {
                let _ = &capture;
                Ok::<_, Infallible>(Some(PanicOnLastCaptureDrop(
                    answer_drops_for_callback.clone(),
                )))
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let dispatch = AssertUnwindSafe(ctx.query::<DropAnswer>(Routing::Unscoped, ()))
        .catch_unwind()
        .await;
    assert!(dispatch.is_ok(), "answer Drop escaped dispatch containment");
    let Err(DispatchError::Invocation(failure)) = dispatch.unwrap() else {
        panic!("a callback destructor panic cannot deliver its answer");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.registration_id().is_some());
    assert!(
        failure
            .diagnostic()
            .contains("listener output destruction panicked")
    );
    assert_eq!(callback_drops.load(Ordering::SeqCst), 1);
    assert_eq!(answer_drops.load(Ordering::SeqCst), 1);
    assert!(!registration.remove());
}

async fn cancelling_dispatch_before_once_claim_leaves_the_occurrence_registered() {
    let ctx = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let callback_hits = hits.clone();
    let registration = ctx
        .on_with::<Ping, _>(
            observer_sync(move |_, _| -> Result<(), Infallible> {
                callback_hits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let dispatch = ctx.emit::<Ping>(Routing::Unscoped, 1);
    drop(dispatch);

    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(
        registration.remove(),
        "cancellation before the first invocation claim leaves the exact occurrence registered"
    );
}

async fn cancelling_dispatch_after_once_claim_does_not_restore_the_occurrence() {
    let ctx = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let callback_hits = hits.clone();
    let registration = ctx
        .on_with::<Ping, _>(
            observer(move |_, _| {
                let callback_hits = callback_hits.clone();
                async move {
                    callback_hits.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    Ok::<(), Infallible>(())
                }
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let mut dispatch = Box::pin(ctx.emit::<Ping>(Routing::Unscoped, 1));
    assert!(
        futures::poll!(&mut dispatch).is_pending(),
        "the claimed callback is in flight"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    drop(dispatch);

    ctx.emit::<Ping>(Routing::Unscoped, 2).await.unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "caller cancellation cannot restore an already-won once claim"
    );
    assert!(
        !registration.remove(),
        "the cancelled dispatch still consumed the exact once occurrence"
    );
}

async fn query_short_circuit_and_waterfall_veto_do_not_consume_unreached_once() {
    let query = Context::new();
    let first = query
        .on::<Ping, _>(responder_sync(|_, value| {
            Ok::<_, Infallible>(Some(value + 10))
        }))
        .unwrap();
    let once_hits = Arc::new(AtomicUsize::new(0));
    let hits = once_hits.clone();
    let once = query
        .on_with::<Ping, _>(
            responder_sync(move |_, value| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(Some(value + 20))
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    assert!(matches!(
        query.query::<Ping>(Routing::Unscoped, 1).await.unwrap(),
        QueryOutcome::Answer(11)
    ));
    assert_eq!(once_hits.load(Ordering::SeqCst), 0);
    assert!(first.remove());
    assert!(matches!(
        query.query::<Ping>(Routing::Unscoped, 2).await.unwrap(),
        QueryOutcome::Answer(22)
    ));
    assert_eq!(once_hits.load(Ordering::SeqCst), 1);
    assert!(!once.remove());

    let waterfall = Context::new();
    let veto = waterfall
        .on::<Flow, _>(around(|_, value, _next| async move {
            Ok::<usize, Infallible>(value + 100)
        }))
        .unwrap();
    let mapper_hits = Arc::new(AtomicUsize::new(0));
    let hits = mapper_hits.clone();
    let mapper = waterfall
        .on_with::<Flow, _>(
            mapper_sync(move |_, value| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<usize, Infallible>(value + 1)
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let out = waterfall
        .waterfall::<Flow, _, _, _>(Routing::Unscoped, 1, |value| async move {
            Ok::<usize, Infallible>(value)
        })
        .await
        .unwrap();
    assert_eq!(out, 101);
    assert_eq!(mapper_hits.load(Ordering::SeqCst), 0);
    assert!(veto.remove());

    let out = waterfall
        .waterfall::<Flow, _, _, _>(Routing::Unscoped, 1, |value| async move {
            Ok::<usize, Infallible>(value)
        })
        .await
        .unwrap();
    assert_eq!(out, 2);
    assert_eq!(mapper_hits.load(Ordering::SeqCst), 1);
    assert!(!mapper.remove());
}

async fn scope_skip_does_not_consume_once() {
    let root = Context::new();
    let child = root.with_child_scope();
    let sibling = root.with_child_scope();
    let hits = Arc::new(AtomicUsize::new(0));
    let callback_hits = hits.clone();
    let registration = child
        .on_with::<Ping, _>(
            observer_sync(move |_, _| {
                callback_hits.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    root.emit::<Ping>(Routing::Scoped(sibling.scope()), 1)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    root.emit::<Ping>(Routing::Scoped(child.scope()), 2)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(!registration.remove());
}

async fn prepend_order_is_semantic_for_notification_query_and_waterfall() {
    struct Notify;
    impl Event for Notify {
        const NAME: &'static str = "issue32/order-notify";
        type Args = ();
        type Output = ();
    }
    let ctx = Context::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    for (label, options) in [
        ("append-a", ListenerOptions::default()),
        ("prepend-b", ListenerOptions::default().prepend()),
        ("prepend-c", ListenerOptions::default().prepend()),
        ("append-d", ListenerOptions::default()),
    ] {
        let order = order.clone();
        ctx.on_with::<Notify, _>(
            observer_sync(move |_, ()| {
                order.lock().push(label);
                Ok::<(), Infallible>(())
            }),
            options,
        )
        .unwrap();
    }
    ctx.emit::<Notify>(Routing::Unscoped, ()).await.unwrap();
    assert_eq!(
        &*order.lock(),
        &["prepend-c", "prepend-b", "append-a", "append-d"]
    );

    struct Ask;
    impl Event for Ask {
        const NAME: &'static str = "issue32/order-query";
        type Args = ();
        type Output = usize;
    }
    let ctx = Context::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    for (label, options) in [
        ("append-a", ListenerOptions::default()),
        ("prepend-b", ListenerOptions::default().prepend()),
        ("prepend-c", ListenerOptions::default().prepend()),
        ("append-d", ListenerOptions::default()),
    ] {
        let order = order.clone();
        ctx.on_with::<Ask, _>(
            responder_sync(move |_, ()| {
                order.lock().push(label);
                Ok::<Option<usize>, Infallible>(None)
            }),
            options,
        )
        .unwrap();
    }
    assert!(matches!(
        ctx.query::<Ask>(Routing::Unscoped, ()).await.unwrap(),
        QueryOutcome::Miss
    ));
    assert_eq!(
        &*order.lock(),
        &["prepend-c", "prepend-b", "append-a", "append-d"]
    );

    struct MapOrder;
    impl Event for MapOrder {
        const NAME: &'static str = "issue32/order-waterfall";
        type Args = Vec<&'static str>;
        type Output = Vec<&'static str>;
    }
    let ctx = Context::new();
    for (label, options) in [
        ("append-a", ListenerOptions::default()),
        ("prepend-b", ListenerOptions::default().prepend()),
        ("prepend-c", ListenerOptions::default().prepend()),
        ("append-d", ListenerOptions::default()),
    ] {
        ctx.on_with::<MapOrder, _>(
            mapper_sync(move |_, mut value: Vec<&'static str>| {
                value.push(label);
                Ok::<_, Infallible>(value)
            }),
            options,
        )
        .unwrap();
    }
    let order = ctx
        .waterfall::<MapOrder, _, _, _>(Routing::Unscoped, Vec::new(), |value| async move {
            Ok::<_, Infallible>(value)
        })
        .await
        .unwrap();
    assert_eq!(order, ["prepend-c", "prepend-b", "append-a", "append-d"]);
}

async fn once_returned_failure_is_not_restored_for_responder_mapper_or_around() {
    let responder = Context::new();
    let responder_hits = Arc::new(AtomicUsize::new(0));
    let hits = responder_hits.clone();
    responder
        .on_with::<Ping, _>(
            responder_sync(move |_, _| -> Result<Option<usize>, std::io::Error> {
                hits.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::other("responder failed"))
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    assert!(matches!(
        responder.query::<Ping>(Routing::Unscoped, 1).await,
        Err(DispatchError::Invocation(_))
    ));
    assert!(matches!(
        responder.query::<Ping>(Routing::Unscoped, 2).await.unwrap(),
        QueryOutcome::Miss
    ));
    assert_eq!(
        responder_hits.load(Ordering::SeqCst),
        1,
        "T106 once arbitration"
    );

    let mapper = Context::new();
    let mapper_hits = Arc::new(AtomicUsize::new(0));
    let hits = mapper_hits.clone();
    mapper
        .on_with::<Flow, _>(
            mapper_sync(move |_, _| -> Result<usize, std::io::Error> {
                hits.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::other("mapper failed"))
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    assert!(matches!(
        mapper
            .waterfall::<Flow, _, _, _>(Routing::Unscoped, 1, |value| async move {
                Ok::<_, Infallible>(value)
            })
            .await,
        Err(DispatchError::Invocation(_))
    ));
    assert_eq!(
        mapper
            .waterfall::<Flow, _, _, _>(Routing::Unscoped, 2, |value| async move {
                Ok::<_, Infallible>(value)
            })
            .await
            .unwrap(),
        2
    );
    assert_eq!(mapper_hits.load(Ordering::SeqCst), 1);

    let around_ctx = Context::new();
    let around_hits = Arc::new(AtomicUsize::new(0));
    let hits = around_hits.clone();
    around_ctx
        .on_with::<Flow, _>(
            around(move |_, _, _next| {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Err::<usize, std::io::Error>(std::io::Error::other("around failed"))
                }
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    assert!(matches!(
        around_ctx
            .waterfall::<Flow, _, _, _>(Routing::Unscoped, 1, |value| async move {
                Ok::<_, Infallible>(value)
            })
            .await,
        Err(DispatchError::Invocation(_))
    ));
    assert_eq!(
        around_ctx
            .waterfall::<Flow, _, _, _>(Routing::Unscoped, 2, |value| async move {
                Ok::<_, Infallible>(value)
            })
            .await
            .unwrap(),
        2
    );
    assert_eq!(around_hits.load(Ordering::SeqCst), 1);
}
}

struct RemoveOnDrop(Option<ListenerRegistration>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(registration) = self.0.take() {
            let _ = registration.remove();
        }
    }
}


#[path = "event_occurrences_part1.rs"]
mod part_1;
