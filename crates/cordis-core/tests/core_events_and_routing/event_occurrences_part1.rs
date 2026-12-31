use super::*;

#[test]
fn listener_removal_drops_user_capture_outside_store_lock() {
    let ctx = Context::new();
    let sibling = ctx
        .on::<Ping, _>(observer_sync(|_, _| Ok::<(), Infallible>(())))
        .unwrap();
    let reentrant = RemoveOnDrop(Some(sibling));
    let victim = ctx
        .on::<Ping, _>(observer_sync(move |_, _| {
            let _ = &reentrant;
            Ok::<(), Infallible>(())
        }))
        .unwrap();

    assert!(common::deadlock_watchdog(
        "listener removal deadlocked while dropping a captured registration",
        move || victim.remove(),
    ));
}

harness::cordis_test! {
async fn remove_wins_against_an_unreached_once_snapshot() {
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

    let once_hits = Arc::new(AtomicUsize::new(0));
    let hits = once_hits.clone();
    let once = ctx
        .on_with::<Ping, _>(
            observer_sync(move |_, _| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    let emitter = ctx.clone();
    let dispatch = tokio::spawn(async move { emitter.emit::<Ping>(Routing::Unscoped, 1).await });
    block_started_rx.await.unwrap();
    assert!(once.remove());
    block_release.notify_one();
    dispatch.await.unwrap().unwrap();
    assert_eq!(once_hits.load(Ordering::SeqCst), 0);
}
}

struct DrainPlugin {
    hits: Arc<AtomicUsize>,
    cleanup_started: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    cleanup_release: Arc<tokio::sync::Notify>,
}

impl Plugin for DrainPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("issue32-drain")
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), std::io::Error> {
        let hits = self.hits.clone();
        ctx.on::<Ping, _>(observer_sync(move |_, _| {
            hits.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        }))
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        let started = self.cleanup_started.clone();
        let release = self.cleanup_release.clone();
        ctx.effect(move || async move {
            if let Some(tx) = started.lock().take() {
                let _ = tx.send(());
            }
            release.notified().await;
        })
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(())
    }
}

harness::cordis_test! {
async fn generation_close_keeps_occurrence_eligible_until_exact_cleanup_and_stale_cleanup_spares_duplicate()
 {
    let root = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let (cleanup_started_tx, cleanup_started_rx) = tokio::sync::oneshot::channel();
    let cleanup_release = Arc::new(tokio::sync::Notify::new());
    let fiber_handle = root
        .spawn(PreparedPlugin::from_input(
            DrainPlugin {
                hits: hits.clone(),
                cleanup_started: Arc::new(Mutex::new(Some(cleanup_started_tx))),
                cleanup_release: cleanup_release.clone(),
            },
            (),
        ))
        .await
        .unwrap();

    let disposal = tokio::spawn(async move { fiber_handle.dispose().await });
    cleanup_started_rx.await.unwrap();

    // The generation is closed, but its listener cleanup is still behind the
    // blocked later cleanup and therefore remains eligible.
    let duplicate_hits = hits.clone();
    let duplicate = root
        .on::<Ping, _>(observer_sync(move |_, _| {
            duplicate_hits.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        }))
        .unwrap();
    root.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    cleanup_release.notify_one();
    disposal.await.unwrap().unwrap();
    root.emit::<Ping>(Routing::Unscoped, 2).await.unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        3,
        "stale old-generation cleanup must spare the later duplicate"
    );
    assert!(duplicate.remove());
}
}

struct LoadingPlugin {
    hits: Arc<AtomicUsize>,
    registered: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    release: Arc<tokio::sync::Notify>,
}

impl Plugin for LoadingPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("issue32-loading")
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), std::io::Error> {
        let hits = self.hits.clone();
        ctx.on::<Ping, _>(observer_sync(move |_, _| {
            hits.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        }))
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        if let Some(tx) = self.registered.lock().take() {
            let _ = tx.send(());
        }
        self.release.notified().await;
        Ok(())
    }
}

harness::cordis_test! {
async fn committed_loading_registration_is_immediately_eligible_and_creator_cancellation_cleans_it()
{
    let root = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let (registered_tx, registered_rx) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let creator = {
        let root = root.clone();
        let hits = hits.clone();
        let release = release.clone();
        tokio::spawn(async move {
            root.spawn(PreparedPlugin::from_input(
                LoadingPlugin {
                    hits,
                    registered: Arc::new(Mutex::new(Some(registered_tx))),
                    release,
                },
                (),
            ))
            .await
        })
    };

    registered_rx.await.unwrap();
    root.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "Loading registration is eligible immediately after commit"
    );

    creator.abort();
    assert!(creator.await.unwrap_err().is_cancelled());
    let cleaned = common::bounded(2_000, async {
        loop {
            let before = hits.load(Ordering::SeqCst);
            root.emit::<Ping>(Routing::Unscoped, 2).await.unwrap();
            if hits.load(Ordering::SeqCst) == before {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        cleaned.is_some(),
        "creator cancellation must drive generation cleanup"
    );
}
}

struct DropProbe(Arc<AtomicUsize>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct RegistrationControlPlugin {
    slot: Arc<Mutex<Option<ListenerRegistration>>>,
    drops: Arc<AtomicUsize>,
}

impl Plugin for RegistrationControlPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("issue32-registration-control")
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let probe = DropProbe(self.drops.clone());
        let registration = ctx
            .on::<Ping, _>(observer_sync(move |_, _| {
                let _ = &probe;
                Ok::<(), Infallible>(())
            }))
            .expect("live plugin generation accepts registration");
        *self.slot.lock() = Some(registration);
        Ok(())
    }
}

harness::cordis_test! {
async fn manual_remove_and_generation_cleanup_arbitrate_one_exact_unregister() {
    for manual_first in [true, false] {
        let root = Context::new();
        let slot = Arc::new(Mutex::new(None));
        let drops = Arc::new(AtomicUsize::new(0));
        let fiber_handle = root
            .spawn(PreparedPlugin::from_input(
                RegistrationControlPlugin {
                    slot: slot.clone(),
                    drops: drops.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        let registration = slot.lock().take().unwrap();
        // Await the exact public transition before admitting the competing operation.
        if manual_first {
            assert!(registration.remove());
            fiber_handle.dispose().await.unwrap();
            println!("T106 schedule remove-before-cleanup observed");
        } else {
            fiber_handle.dispose().await.unwrap();
            assert!(!registration.remove());
            println!("T106 schedule cleanup-before-remove observed");
        }
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "manual remove and generation cleanup must destroy one exact hook once"
        );
        root.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(
            root.runtime_snapshot()
                .fibers()
                .iter()
                .all(|fiber| fiber.name() != "issue32-registration-control")
        );
    }
    println!("T106 terminal cleanup=1 owned_fibers=0");
}
}

// Terminal facts are emitted only after both forced cleanup schedules complete.
struct CaptureContextPlugin {
    slot: Arc<Mutex<Option<Context>>>,
}

impl Plugin for CaptureContextPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("issue32-capture")
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        *self.slot.lock() = Some(ctx);
        Ok(())
    }
}

harness::cordis_test! {
async fn closing_first_refuses_registration_without_a_listener_trace() {
    let root = Context::new();
    let slot = Arc::new(Mutex::new(None));
    let fiber_handle = root
        .spawn(PreparedPlugin::from_input(
            CaptureContextPlugin { slot: slot.clone() },
            (),
        ))
        .await
        .unwrap();
    let captured = slot.lock().take().unwrap();
    fiber_handle.dispose().await.unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let callback_hits = hits.clone();
    let error = match captured.on::<Ping, _>(observer_sync(move |_, _| {
        callback_hits.fetch_add(1, Ordering::SeqCst);
        Ok::<(), Infallible>(())
    })) {
        Ok(_) => panic!("closing-first registration must be refused"),
        Err(error) => error,
    };
    assert!(matches!(error, ListenerRegistrationError::InactiveContext));
    root.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    println!("T106 terminal refused_callbacks=0");
}

async fn registration_racing_generation_close_never_strands_an_occurrence() {
    for registration_first in [true, false] {
        let root = Context::new();
        let slot = Arc::new(Mutex::new(None));
        let fiber_handle = root
            .spawn(PreparedPlugin::from_input(
                CaptureContextPlugin { slot: slot.clone() },
                (),
            ))
            .await
            .unwrap();
        let captured = slot.lock().take().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        // Completion is the handshake at the public registration/close boundary.
        let register = || {
            let hits = hits.clone();
            captured.on::<Ping, _>(observer_sync(move |_, _| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }))
        };
        let registration = if registration_first {
            let registration = register().expect("registration commits before close");
            root.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
            assert_eq!(hits.swap(0, Ordering::SeqCst), 1);
            fiber_handle.dispose().await.unwrap();
            println!("T106 schedule registration-before-close observed");
            Ok(registration)
        } else {
            fiber_handle.dispose().await.unwrap();
            let result = register();
            assert!(matches!(
                result,
                Err(ListenerRegistrationError::InactiveContext)
            ));
            println!("T106 schedule close-before-registration observed");
            result
        };
        root.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "no listener may survive completed disposal"
        );

        match registration {
            Ok(registration) => {
                assert!(
                    !registration.remove(),
                    "commit-first was drained exactly once"
                );
            }
            Err(error) => assert!(matches!(error, ListenerRegistrationError::InactiveContext)),
        }
    }
    println!("T106 terminal stale_callbacks=0");
}

async fn concurrent_once_losses_are_neutral_for_responder_mapper_and_around() {
    let responder = Context::new();
    let responder_hits = Arc::new(AtomicUsize::new(0));
    let hits = responder_hits.clone();
    responder
        .on_with::<Ping, _>(
            responder_sync(move |_, value| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(Some(value + 10))
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    let start = Arc::new(tokio::sync::Barrier::new(3));
    let left = {
        let ctx = responder.clone();
        let start = start.clone();
        tokio::spawn(async move {
            start.wait().await;
            ctx.query::<Ping>(Routing::Unscoped, 1).await.unwrap()
        })
    };
    let right = {
        let ctx = responder.clone();
        let start = start.clone();
        tokio::spawn(async move {
            start.wait().await;
            ctx.query::<Ping>(Routing::Unscoped, 2).await.unwrap()
        })
    };
    start.wait().await;
    let (left, right) = (left.await.unwrap(), right.await.unwrap());
    assert_eq!(
        responder_hits.load(Ordering::SeqCst),
        1,
        "T106 once arbitration"
    );
    assert!(matches!(left, QueryOutcome::Miss) ^ matches!(right, QueryOutcome::Miss));
    assert!(matches!(left, QueryOutcome::Answer(_)) ^ matches!(right, QueryOutcome::Answer(_)));

    let mapper = Context::new();
    let mapper_hits = Arc::new(AtomicUsize::new(0));
    let hits = mapper_hits.clone();
    mapper
        .on_with::<Flow, _>(
            mapper_sync(move |_, value| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(value + 10)
            }),
            ListenerOptions::default().once(),
        )
        .unwrap();
    let start = Arc::new(tokio::sync::Barrier::new(3));
    let run = |ctx: Context, start: Arc<tokio::sync::Barrier>, value| {
        tokio::spawn(async move {
            start.wait().await;
            ctx.waterfall::<Flow, _, _, _>(Routing::Unscoped, value, |tail| async move {
                Ok::<_, Infallible>(tail)
            })
            .await
            .unwrap()
        })
    };
    let left = run(mapper.clone(), start.clone(), 1);
    let right = run(mapper.clone(), start.clone(), 2);
    start.wait().await;
    let mut outcomes = [left.await.unwrap(), right.await.unwrap()];
    outcomes.sort_unstable();
    assert_eq!(mapper_hits.load(Ordering::SeqCst), 1);
    assert!(matches!(outcomes.as_slice(), [1, 12] | [2, 11]));

    let around_ctx = Context::new();
    let around_hits = Arc::new(AtomicUsize::new(0));
    let hits = around_hits.clone();
    around_ctx
        .on_with::<Flow, _>(
            around(
                move |_, value: usize, next: cordis_core::event::Next<Flow>| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Infallible>(next.call(value).await.unwrap() + 10)
                    }
                },
            ),
            ListenerOptions::default().once(),
        )
        .unwrap();
    let start = Arc::new(tokio::sync::Barrier::new(3));
    let run = |ctx: Context, start: Arc<tokio::sync::Barrier>, value| {
        tokio::spawn(async move {
            start.wait().await;
            ctx.waterfall::<Flow, _, _, _>(Routing::Unscoped, value, |tail| async move {
                Ok::<_, Infallible>(tail)
            })
            .await
            .unwrap()
        })
    };
    let left = run(around_ctx.clone(), start.clone(), 1);
    let right = run(around_ctx.clone(), start.clone(), 2);
    start.wait().await;
    let mut outcomes = [left.await.unwrap(), right.await.unwrap()];
    outcomes.sort_unstable();
    assert_eq!(around_hits.load(Ordering::SeqCst), 1);
    assert!(matches!(outcomes.as_slice(), [1, 12] | [2, 11]));
}
}

harness::cordis_test! {
async fn nested_once_waterfall_consumes_each_continuation_once() {
    let ctx = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let tails = Arc::new(AtomicUsize::new(0));
    let observed = hits.clone();
    let nested_tails = tails.clone();
    let registration = ctx
        .on_with::<Flow, _>(
            around(
                move |ctx: Context, value: usize, next: cordis_core::event::Next<Flow>| {
                    let hits = observed.clone();
                    let tails = nested_tails.clone();
                    async move {
                        assert_eq!(hits.fetch_add(1, Ordering::SeqCst), 0);
                        let nested = ctx
                            .waterfall::<Flow, _, _, Infallible>(
                                Routing::Unscoped,
                                value,
                                move |value| async move {
                                    tails.fetch_add(1, Ordering::SeqCst);
                                    Ok(value + 1)
                                },
                            )
                            .await
                            .unwrap();
                        Ok::<_, Infallible>(next.call(nested).await.unwrap())
                    }
                },
            ),
            ListenerOptions::default().once(),
        )
        .unwrap();
    let outer_tails = tails.clone();
    let result = ctx
        .waterfall::<Flow, _, _, Infallible>(Routing::Unscoped, 1, move |value| async move {
            outer_tails.fetch_add(1, Ordering::SeqCst);
            Ok(value + 1)
        })
        .await
        .unwrap();
    assert_eq!(result, 3);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tails.load(Ordering::SeqCst),
        2,
        "T106 continuation consumption"
    );
    assert!(!registration.remove());
}
}
