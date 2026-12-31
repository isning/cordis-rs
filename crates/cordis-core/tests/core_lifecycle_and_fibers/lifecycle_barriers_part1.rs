use crate::harness;
use super::*;

cordis_test! {
    async fn cancelled_precommit_dispose_waiter_leaves_the_fiber_live() {
        let root = Context::new();
        let applies = Arc::new(AtomicU32::new(0));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let fiber_handle = root
            .spawn(prepared(RestartCancellation {
                applies: applies.clone(),
                cleanup_started: cleanup_started.clone(),
                cleanup_release: cleanup_release.clone(),
            }))
            .await
            .unwrap();

        let restart = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.restart().await }
        });
        cleanup_started.notified().await;

        let mut dispose = Box::pin(fiber_handle.dispose());
        assert!(
            futures::poll!(&mut dispose).is_pending(),
            "dispose must still be waiting before its Open-to-Closing claim"
        );
        drop(dispose);

        cleanup_release.notify_one();
        restart.await.unwrap().unwrap();
        assert_eq!(fiber_handle.state(), FiberState::Active);
        assert_eq!(applies.load(Ordering::SeqCst), 2);

        fiber_handle
            .dispose()
            .await
            .expect("a later disposer can still win the terminal claim");
        assert_eq!(fiber_handle.state(), FiberState::Disposed);
    }
}

cordis_test! {
    async fn cancelled_postcommit_restart_waiter_does_not_stop_the_restart() {
        let root = Context::new();
        let applies = Arc::new(AtomicU32::new(0));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let fiber_handle = root
            .spawn(prepared(RestartCancellation {
                applies: applies.clone(),
                cleanup_started: cleanup_started.clone(),
                cleanup_release: cleanup_release.clone(),
            }))
            .await
            .unwrap();
        let id = fiber_handle.id();

        let waiter = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.restart().await }
        });
        cleanup_started.notified().await;
        assert_eq!(fiber_handle.state(), FiberState::Unloading);
        waiter.abort();
        cleanup_release.notify_one();

        assert_eq!(fiber_handle.ready().await.unwrap(), FiberState::Active);
        assert_eq!(fiber_handle.id(), id);
        assert_eq!(applies.load(Ordering::SeqCst), 2);
    }
}

cordis_test! {
    async fn committed_restart_serializes_terminal_dispose_behind_its_barrier() {
        let root = Context::new();
        let applies = Arc::new(AtomicU32::new(0));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let fiber_handle = root
            .spawn(prepared(RestartCancellation {
                applies: applies.clone(),
                cleanup_started: cleanup_started.clone(),
                cleanup_release: cleanup_release.clone(),
            }))
            .await
            .unwrap();

        let restart = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.restart().await }
        });
        cleanup_started.notified().await;

        let mut dispose = Box::pin(fiber_handle.dispose());
        assert!(
            futures::poll!(&mut dispose).is_pending(),
            "terminal dispose must not pass a committed restart that still owns the lifecycle slot"
        );

        cleanup_release.notify_one();
        restart.await.unwrap().unwrap();
        dispose.await.unwrap();

        assert_eq!(fiber_handle.state(), FiberState::Disposed);
        assert_eq!(applies.load(Ordering::SeqCst), 2);
    }
}

#[derive(Debug)]
struct RestartVersion(u32);
impl Service for RestartVersion {
    const NAME: &'static str = "t29-restart-version";
}

struct DriftDuringRestart {
    applies: Arc<AtomicU32>,
    seen: Arc<Mutex<Vec<u32>>>,
    second_apply_started: Arc<tokio::sync::Notify>,
    second_apply_release: Arc<tokio::sync::Notify>,
}
impl Plugin for DriftDuringRestart {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ApplyBoom;
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(RestartVersion::NAME)
    }
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), ApplyBoom> {
        let attempt = self.applies.fetch_add(1, Ordering::SeqCst) + 1;
        let version = ctx
            .try_service::<RestartVersion>()
            .map_err(|_| ApplyBoom)?
            .0;
        self.seen.lock().push(version);
        if attempt == 2 {
            self.second_apply_started.notify_one();
            self.second_apply_release.notified().await;
        }
        Ok(())
    }
}

cordis_test! {
    async fn restart_keeps_ownership_through_release_time_drift_until_latest_target_is_quiescent() {
        let root = Context::new();
        let first = root.provide(Arc::new(RestartVersion(1))).unwrap();
        let applies = Arc::new(AtomicU32::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let second_apply_started = Arc::new(tokio::sync::Notify::new());
        let second_apply_release = Arc::new(tokio::sync::Notify::new());
        let fiber_handle = root
            .spawn(prepared(DriftDuringRestart {
                applies: applies.clone(),
                seen: seen.clone(),
                second_apply_started: second_apply_started.clone(),
                second_apply_release: second_apply_release.clone(),
            }))
            .await
            .unwrap();

        let restart = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.restart().await }
        });
        second_apply_started.notified().await;
        first.remove().unwrap();
        let _second = root.provide(Arc::new(RestartVersion(2))).unwrap();
        second_apply_release.notify_one();

        restart.await.unwrap().unwrap();
        assert_eq!(fiber_handle.state(), FiberState::Active);
        assert_eq!(applies.load(Ordering::SeqCst), 3);
        assert_eq!(&*seen.lock(), &[1, 1, 2]);
    }
}

struct DisposeBarrier {
    cleanup_started: Arc<tokio::sync::Notify>,
    cleanup_release: Arc<tokio::sync::Notify>,
    cleanups: Arc<AtomicU32>,
}
impl Plugin for DisposeBarrier {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ApplyBoom;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), ApplyBoom> {
        let started = self.cleanup_started.clone();
        let release = self.cleanup_release.clone();
        let cleanups = self.cleanups.clone();
        ctx.effect(move || async move {
            cleanups.fetch_add(1, Ordering::SeqCst);
            started.notify_one();
            release.notified().await;
        })
        .map_err(|_| ApplyBoom)?;
        Ok(())
    }
}

#[test]
fn committed_dispose_survives_origin_runtime_shutdown() {
    let runtime = crate::harness::aux_multi_thread_runtime!(2);
    let root = Context::new();
    let cleanup_started = Arc::new(tokio::sync::Notify::new());
    let cleanup_release = Arc::new(tokio::sync::Notify::new());
    let cleanups = Arc::new(AtomicU32::new(0));
    let fiber_handle = runtime
        .block_on(root.spawn(prepared(DisposeBarrier {
            cleanup_started: cleanup_started.clone(),
            cleanup_release: cleanup_release.clone(),
            cleanups: cleanups.clone(),
        })))
        .unwrap();

    let handle = runtime.handle().clone();
    let disposing = fiber_handle.clone();
    let disposer = std::thread::spawn(move || handle.block_on(disposing.dispose()));

    runtime.block_on(cleanup_started.notified());
    assert_eq!(fiber_handle.state(), FiberState::Unloading);
    runtime.shutdown_background();
    cleanup_release.notify_one();

    disposer
        .join()
        .expect("runtime shutdown must not panic a committed disposal")
        .expect("committed disposal still reaches its terminal barrier");
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(fiber_handle.state(), FiberState::Disposed);
}

cordis_test! {
    async fn concurrent_disposals_coalesce_through_cleanup_disposed_and_unlink_after_winner_cancellation()
     {
        let root = Context::new();
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let cleanups = Arc::new(AtomicU32::new(0));
        let fiber_handle = root
            .spawn(prepared(DisposeBarrier {
                cleanup_started: cleanup_started.clone(),
                cleanup_release: cleanup_release.clone(),
                cleanups: cleanups.clone(),
            }))
            .await
            .unwrap();
        let winner_waiter = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.dispose().await }
        });
        cleanup_started.notified().await;
        let coalesced = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.dispose().await }
        });
        tokio::task::yield_now().await;
        assert!(
            !coalesced.is_finished(),
            "racing disposer must await the same terminal barrier"
        );
        winner_waiter.abort();
        cleanup_release.notify_one();

        coalesced.await.unwrap().unwrap();
        assert_eq!(cleanups.load(Ordering::SeqCst), 1);
        assert_eq!(fiber_handle.state(), FiberState::Disposed);
        fiber_handle
            .dispose()
            .await
            .expect("completed repeats coalesce successfully");
        tokio::task::yield_now().await;
        assert_eq!(cleanups.load(Ordering::SeqCst), 1);
        assert_eq!(fiber_handle.state(), FiberState::Disposed);
    }
}

struct DropOnlyCleanup {
    ran: Arc<AtomicBool>,
}
impl Plugin for DropOnlyCleanup {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ApplyBoom;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), ApplyBoom> {
        let ran = self.ran.clone();
        ctx.effect_sync(move || ran.store(true, Ordering::SeqCst))
            .map_err(|_| ApplyBoom)?;
        Ok(())
    }
}

cordis_test! {
    async fn dropping_context_handles_never_runs_root_cleanup_and_surviving_runtime_keeps_it_claimable()
    {
        let resident_ran = Arc::new(AtomicBool::new(false));
        {
            let root = Context::new();
            let fiber_handle = root
                .spawn(prepared(DropOnlyCleanup {
                    ran: resident_ran.clone(),
                }))
                .await
                .unwrap();
            drop(fiber_handle);
            drop(root);
        }
        tokio::task::yield_now().await;
        assert!(
            !resident_ran.load(Ordering::SeqCst),
            "dropping the last Context or FiberHandle clones is storage drop, not implicit resident teardown"
        );

        let ran = Arc::new(AtomicBool::new(false));
        {
            let root = Context::new();
            let ran_cleanup = ran.clone();
            let _registration = root
                .effect_sync(move || {
                    ran_cleanup.store(true, Ordering::SeqCst);
                })
                .unwrap();
        }
        tokio::task::yield_now().await;
        assert!(
            !ran.load(Ordering::SeqCst),
            "last Context drop is storage drop, not awaited Runtime/root teardown"
        );

        let root = Context::new();
        let survivor = root.root();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_cleanup = ran.clone();
        let registration = root
            .effect_sync(move || {
                ran_cleanup.store(true, Ordering::SeqCst);
            })
            .unwrap();
        drop(root);
        assert!(
            !ran.load(Ordering::SeqCst),
            "dropping a root handle does not drain root registrations"
        );

        let late_ran = Arc::new(AtomicBool::new(false));
        let late_probe = late_ran.clone();
        let late_registration = survivor
            .effect_sync(move || late_probe.store(true, Ordering::SeqCst))
            .expect("the permanent root generation remains open through surviving handles");
        assert!(!late_ran.load(Ordering::SeqCst));

        assert!(registration.dispose().await.unwrap());
        assert!(late_registration.dispose().await.unwrap());
        assert!(ran.load(Ordering::SeqCst));
        assert!(late_ran.load(Ordering::SeqCst));
        drop(survivor);
    }
}

cordis_test! {
    async fn disposed_fiber_ready_terminates_without_livelock() {
        struct NoopDisposePlugin;

        impl Plugin for NoopDisposePlugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, _config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
                Ok(())
            }

            async fn apply(&self, _ctx: Context, _input: &Self::Input) -> Result<(), Self::ApplyError> {
                Ok(())
            }
        }

        let root = Context::new();
        let fiber = root
            .spawn(PreparedPlugin::from_input(NoopDisposePlugin, ()))
            .await
            .expect("spawn fiber");
        fiber.dispose().await.expect("dispose fiber");

        let res = tokio::time::timeout(std::time::Duration::from_secs(2), fiber.ready())
            .await
            .expect("ready() on disposed fiber must not livelock");
        assert!(
            res.is_ok(),
            "ready() resolves cleanly on disposed fiber: {res:?}"
        );
        assert_eq!(fiber.state(), FiberState::Disposed);
    }
}
