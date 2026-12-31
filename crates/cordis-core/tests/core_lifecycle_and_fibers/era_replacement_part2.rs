use super::part_1::LateEraValue;
use super::*;

cordis_test! {
    async fn later_dispose_waits_only_old_fiber_not_the_winners_successor() {
        let root = Context::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let source = root
            .spawn(PreparedPlugin::from_input(
                GatedEraProvider {
                    entered: entered.clone(),
                    release: release.clone(),
                },
                1,
            ))
            .await
            .unwrap();

        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<GatedEraProvider>(2))
                    .await
            }
        });
        entered.notified().await;
        assert_eq!(source.state(), FiberState::Disposed);

        common::bounded(1_000, source.dispose())
            .await
            .expect("later disposal completes while successor apply remains blocked")
            .unwrap();
        assert!(
            !swap.is_finished(),
            "old disposal must not wait on or own successor progress"
        );

        release.notify_one();
        let successor = common::bounded(2_000, swap)
            .await
            .expect("swap completes")
            .unwrap()
            .unwrap();
        successor.dispose().await.unwrap();
    }
}

struct CancelableEra {
    old_cleanup_started: Arc<tokio::sync::Notify>,
    old_cleanup_release: Arc<tokio::sync::Notify>,
    successor_apply_started: Arc<tokio::sync::Notify>,
    successor_apply_release: Arc<tokio::sync::Notify>,
    successor_cleaned: Arc<tokio::sync::Notify>,
    applies: Arc<AtomicUsize>,
}
impl Plugin for CancelableEra {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }
    async fn apply(&self, ctx: Context, value: &u8) -> Result<(), Infallible> {
        self.applies.fetch_add(1, Ordering::SeqCst);
        if *value == 1 {
            let started = self.old_cleanup_started.clone();
            let release = self.old_cleanup_release.clone();
            ctx.effect(move || async move {
                started.notify_one();
                release.notified().await;
            })
            .unwrap();
        } else {
            self.successor_apply_started.notify_one();
            self.successor_apply_release.notified().await;
            let cleaned = self.successor_cleaned.clone();
            ctx.effect_sync(move || cleaned.notify_one()).unwrap();
        }
        Ok(())
    }
}

async fn cancelable_source() -> (
    Context,
    FiberHandle,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<AtomicUsize>,
) {
    let root = Context::new();
    let old_started = Arc::new(tokio::sync::Notify::new());
    let old_release = Arc::new(tokio::sync::Notify::new());
    let successor_started = Arc::new(tokio::sync::Notify::new());
    let successor_release = Arc::new(tokio::sync::Notify::new());
    let successor_cleaned = Arc::new(tokio::sync::Notify::new());
    let applies = Arc::new(AtomicUsize::new(0));
    let source = root
        .spawn(PreparedPlugin::from_input(
            CancelableEra {
                old_cleanup_started: old_started.clone(),
                old_cleanup_release: old_release.clone(),
                successor_apply_started: successor_started.clone(),
                successor_apply_release: successor_release.clone(),
                successor_cleaned: successor_cleaned.clone(),
                applies: applies.clone(),
            },
            1,
        ))
        .await
        .unwrap();
    (
        root,
        source,
        old_started,
        old_release,
        successor_started,
        successor_release,
        successor_cleaned,
        applies,
    )
}

cordis_test! {
    async fn old_ready_waiter_completes_at_source_barrier_before_successor_handoff() {
        let (
            _root,
            source,
            old_started,
            old_release,
            successor_started,
            successor_release,
            _successor_cleaned,
            _applies,
        ) = cancelable_source().await;
        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<CancelableEra>(2))
                    .await
            }
        });
        old_started.notified().await;

        let mut ready = Box::pin(source.ready());
        assert!(matches!(
            futures::poll!(&mut ready),
            std::task::Poll::Pending
        ));

        old_release.notify_one();
        successor_started.notified().await;
        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(
            common::bounded(1_000, ready)
                .await
                .expect("old ready waiter completes at the old terminal barrier")
                .unwrap(),
            FiberState::Disposed
        );
        assert!(
            !swap.is_finished(),
            "old ready must not follow or wait for successor handoff progress"
        );

        successor_release.notify_one();
        let successor = common::bounded(2_000, swap)
            .await
            .expect("successor handoff completes after its own apply is released")
            .unwrap()
            .unwrap();
        successor.dispose().await.unwrap();
    }
}

cordis_test! {
    async fn cancellation_during_old_cleanup_cannot_stop_committed_replacement_completion() {
        let (
            _root,
            source,
            old_started,
            old_release,
            successor_started,
            successor_release,
            successor_cleaned,
            applies,
        ) = cancelable_source().await;
        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<CancelableEra>(2))
                    .await
            }
        });
        old_started.notified().await;
        swap.abort();
        let _ = swap.await;
        old_release.notify_one();
        successor_started.notified().await;
        successor_release.notify_one();
        common::bounded(2_000, successor_cleaned.notified())
            .await
            .expect("undelivered successor is cleaned after old-cleanup cancellation");
        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(
            applies.load(Ordering::SeqCst),
            2,
            "committed owner still attempts exactly one successor"
        );
    }
}

cordis_test! {
    async fn cancellation_during_successor_settle_cleans_the_undelivered_successor() {
        let (
            _root,
            source,
            old_started,
            old_release,
            successor_started,
            successor_release,
            successor_cleaned,
            applies,
        ) = cancelable_source().await;
        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<CancelableEra>(2))
                    .await
            }
        });
        old_started.notified().await;
        old_release.notify_one();
        successor_started.notified().await;
        swap.abort();
        let _ = swap.await;
        successor_release.notify_one();
        common::bounded(2_000, successor_cleaned.notified())
            .await
            .expect("settled successor is terminally cleaned when caller vanished");
        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(applies.load(Ordering::SeqCst), 2);
    }
}

struct CancelableFailureEra {
    cleanup_started: Arc<tokio::sync::Notify>,
    cleanup_release: Arc<tokio::sync::Notify>,
    cleanup_finished: Arc<tokio::sync::Notify>,
    behavior_dropped: Arc<tokio::sync::Notify>,
}
impl Drop for CancelableFailureEra {
    fn drop(&mut self) {
        self.behavior_dropped.notify_one();
    }
}
impl Plugin for CancelableFailureEra {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;
    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }
    async fn apply(&self, ctx: Context, value: &u8) -> Result<(), std::io::Error> {
        if *value == 1 {
            return Ok(());
        }
        let started = self.cleanup_started.clone();
        let release = self.cleanup_release.clone();
        let finished = self.cleanup_finished.clone();
        ctx.effect(move || async move {
            started.notify_one();
            release.notified().await;
            finished.notify_one();
        })
        .unwrap();
        let _ = ctx.provide(Arc::new(LateEraValue(7))).unwrap();
        Err(std::io::Error::other("issue38 successor failure"))
    }
}

cordis_test! {
    async fn cancellation_during_failed_successor_cleanup_cannot_interrupt_terminal_unlink() {
        let root = Context::new();
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let cleanup_finished = Arc::new(tokio::sync::Notify::new());
        let behavior_dropped = Arc::new(tokio::sync::Notify::new());
        let source = root
            .spawn(PreparedPlugin::from_input(
                CancelableFailureEra {
                    cleanup_started: cleanup_started.clone(),
                    cleanup_release: cleanup_release.clone(),
                    cleanup_finished: cleanup_finished.clone(),
                    behavior_dropped: behavior_dropped.clone(),
                },
                1,
            ))
            .await
            .unwrap();

        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<CancelableFailureEra>(2))
                    .await
            }
        });
        cleanup_started.notified().await;
        assert!(
            root.try_service::<LateEraValue>().is_err(),
            "failed successor publication was withdrawn before its blocking cleanup"
        );
        swap.abort();
        let _ = swap.await;
        cleanup_release.notify_one();
        common::bounded(2_000, cleanup_finished.notified())
            .await
            .expect("failed successor cleanup completes after caller cancellation");
        common::bounded(2_000, behavior_dropped.notified())
            .await
            .expect("failed attempted successor is fully unlinked and dropped");
        assert_eq!(source.state(), FiberState::Disposed);
    }
}

struct BlockingFinalDependent {
    entered_successor: Arc<tokio::sync::Notify>,
    release_successor: Arc<tokio::sync::Notify>,
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Plugin for BlockingFinalDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(EraValue::NAME)
    }
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let value = ctx.try_service::<EraValue>().unwrap().0;
        self.seen.lock().push(value);
        if value == 2 {
            self.entered_successor.notify_one();
            self.release_successor.notified().await;
        }
        Ok(())
    }
}

async fn blocking_final_convergence_fixture() -> (
    FiberHandle,
    FiberHandle,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<Mutex<Vec<u8>>>,
    Arc<AtomicUsize>,
) {
    let root = Context::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let source = root
        .spawn(PreparedPlugin::from_input(
            EraProbe {
                contexts: Arc::new(Mutex::new(Vec::new())),
                hits: Arc::new(AtomicUsize::new(0)),
                cleanups: cleanups.clone(),
                publications: Arc::new(Mutex::new(Vec::new())),
                child: Arc::new(Mutex::new(None)),
                spawned_child: Arc::new(AtomicBool::new(true)),
            },
            1,
        ))
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let dependent = root
        .spawn(PreparedPlugin::from_input(
            BlockingFinalDependent {
                entered_successor: entered.clone(),
                release_successor: release.clone(),
                seen: seen.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    assert_eq!(*seen.lock(), vec![1]);
    (source, dependent, entered, release, seen, cleanups)
}

cordis_test! {
    async fn successful_handoff_waits_for_blocked_final_dependent_recheck() {
        let (source, dependent, entered, release, seen, _cleanups) =
            blocking_final_convergence_fixture().await;

        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<EraProbe>(2))
                    .await
            }
        });
        entered.notified().await;
        assert_eq!(source.state(), FiberState::Disposed);
        assert!(
            !swap.is_finished(),
            "successful handoff cannot outrun final current-target convergence"
        );

        release.notify_one();
        let successor = common::bounded(2_000, swap)
            .await
            .expect("handoff completes after the final dependent recheck")
            .unwrap()
            .unwrap();
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(dependent.state(), FiberState::Active);
        assert_eq!(seen.lock().last().copied(), Some(2));
        successor.dispose().await.unwrap();
    }
}

cordis_test! {
    async fn cancellation_during_final_dependent_recheck_finishes_no_handoff_convergence() {
        let (source, dependent, entered, release, seen, cleanups) =
            blocking_final_convergence_fixture().await;

        let swap = tokio::spawn({
            let source = source.clone();
            async move {
                source
                    .era_swap(PreparedChange::from_input::<EraProbe>(2))
                    .await
            }
        });
        entered.notified().await;
        swap.abort();
        let _ = swap.await;
        release.notify_one();

        common::bounded(2_000, async {
            loop {
                if cleanups.load(Ordering::SeqCst) == 2
                    && dependent.state() == FiberState::Pending
                    && matches!(dependent.ready().await, Ok(FiberState::Pending))
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("no-handoff cleanup reaches successor cleanup and final missing quiescence");
        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(cleanups.load(Ordering::SeqCst), 2);
        assert_eq!(seen.lock().last().copied(), Some(2));
    }
}
