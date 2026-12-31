use super::*;

cordis_test! {
    async fn replacement_losing_to_committed_dispose_refuses_before_successor_allocation() {
        let root = Context::new();
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let applies = Arc::new(AtomicUsize::new(0));
        let old = root
            .spawn(PreparedPlugin::from_input(
                BlockingCleanupEra {
                    cleanup_started: cleanup_started.clone(),
                    cleanup_release: cleanup_release.clone(),
                    applies: applies.clone(),
                },
                (),
            ))
            .await
            .unwrap();

        let disposing = tokio::spawn({
            let old = old.clone();
            async move {
                old.dispose().await.unwrap();
            }
        });
        cleanup_started.notified().await;
        let error = old
            .era_swap(PreparedChange::from_input::<BlockingCleanupEra>(()))
            .await
            .unwrap_err();
        assert!(matches!(error, EraSwapError::Closed));
        assert_eq!(
            applies.load(Ordering::SeqCst),
            1,
            "a losing replacement allocates no successor"
        );
        cleanup_release.notify_one();
        disposing.await.unwrap();
        assert_eq!(old.state(), FiberState::Disposed);
    }
}

struct SuccessorCleanupProbe {
    completed: AtomicBool,
    done: tokio::sync::Notify,
}

impl SuccessorCleanupProbe {
    fn new() -> Self {
        Self {
            completed: AtomicBool::new(false),
            done: tokio::sync::Notify::new(),
        }
    }

    fn complete(&self) {
        self.completed.store(true, Ordering::SeqCst);
        self.done.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.completed.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    fn completed(&self) -> bool {
        self.completed.load(Ordering::SeqCst)
    }
}

struct FailingEraProvider {
    successor_entered: Arc<tokio::sync::Notify>,
    fail_release: Arc<tokio::sync::Notify>,
    successor_cleaned: Arc<SuccessorCleanupProbe>,
}

impl Plugin for FailingEraProvider {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none()
    }

    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }

    fn apply(
        &self,
        ctx: Context,
        value: &u8,
    ) -> impl Future<Output = Result<(), std::io::Error>> + Send {
        let value = *value;
        let entered = self.successor_entered.clone();
        let fail_release = self.fail_release.clone();
        let cleaned = self.successor_cleaned.clone();
        async move {
            if value == 1 {
                let _ = ctx.provide(Arc::new(EraValue(1))).unwrap();
                return Ok(());
            }
            ctx.effect_sync(move || {
                cleaned.complete();
            })
            .unwrap();
            entered.notify_one();
            fail_release.notified().await;
            if value == 3 {
                panic!("successor panicked");
            }
            Err(std::io::Error::other("successor returned failure"))
        }
    }
}

struct ReplacementProvider;
impl Plugin for ReplacementProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let _ = ctx.provide(Arc::new(EraValue(9))).unwrap();
        Ok(())
    }
}

struct BlockingDependent {
    entered_nine: Arc<tokio::sync::Notify>,
    release_nine: Arc<tokio::sync::Notify>,
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Plugin for BlockingDependent {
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
        if value == 9 {
            self.entered_nine.notify_one();
            self.release_nine.notified().await;
        }
        Ok(())
    }
}

cordis_test! {
    async fn successor_apply_failure_keeps_primary_cause_cleans_successor_and_waits_final_dependents() {
        let root = Context::new();
        let successor_entered = Arc::new(tokio::sync::Notify::new());
        let fail_release = Arc::new(tokio::sync::Notify::new());
        let successor_cleaned = Arc::new(SuccessorCleanupProbe::new());
        let old = root
            .spawn(PreparedPlugin::from_input(
                FailingEraProvider {
                    successor_entered: successor_entered.clone(),
                    fail_release: fail_release.clone(),
                    successor_cleaned: successor_cleaned.clone(),
                },
                1,
            ))
            .await
            .unwrap();

        let entered_nine = Arc::new(tokio::sync::Notify::new());
        let release_nine = Arc::new(tokio::sync::Notify::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                BlockingDependent {
                    entered_nine: entered_nine.clone(),
                    release_nine: release_nine.clone(),
                    seen: seen.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        assert_eq!(*seen.lock(), vec![1]);

        let swap = tokio::spawn({
            let old = old.clone();
            async move {
                old.era_swap(PreparedChange::from_input::<FailingEraProvider>(2))
                    .await
            }
        });
        successor_entered.notified().await;
        assert_eq!(old.state(), FiberState::Disposed);

        let replacement = root
            .spawn(PreparedPlugin::from_input(ReplacementProvider, ()))
            .await
            .unwrap();
        entered_nine.notified().await;
        fail_release.notify_one();
        common::bounded(2_000, successor_cleaned.wait())
            .await
            .expect("failed successor cleanup completes before incomplete return");
        assert!(
            !swap.is_finished(),
            "incomplete replacement must wait for the dependent's final current target"
        );

        release_nine.notify_one();
        let error = swap.await.unwrap().unwrap_err();
        match error {
            EraSwapError::Incomplete(EraSwapFailure::SuccessorApply(failure)) => {
                assert_eq!(failure.kind(), PluginFailureKind::ReturnedError);
                assert!(failure.diagnostic().contains("successor returned failure"));
            }
            other => panic!("expected SuccessorApply, got {other:?}"),
        }
        assert_eq!(dependent.state(), FiberState::Active);
        assert_eq!(seen.lock().last().copied(), Some(9));
        replacement.dispose().await.unwrap();
    }
}

cordis_test! {
    async fn successor_apply_panic_remains_the_primary_incomplete_cause_after_cleanup() {
        let root = Context::new();
        let successor_entered = Arc::new(tokio::sync::Notify::new());
        let fail_release = Arc::new(tokio::sync::Notify::new());
        let successor_cleaned = Arc::new(SuccessorCleanupProbe::new());
        let old = root
            .spawn(PreparedPlugin::from_input(
                FailingEraProvider {
                    successor_entered: successor_entered.clone(),
                    fail_release: fail_release.clone(),
                    successor_cleaned: successor_cleaned.clone(),
                },
                1,
            ))
            .await
            .unwrap();

        let swap = tokio::spawn({
            let old = old.clone();
            async move {
                old.era_swap(PreparedChange::from_input::<FailingEraProvider>(3))
                    .await
            }
        });
        successor_entered.notified().await;
        fail_release.notify_one();
        let error = swap.await.unwrap().unwrap_err();

        assert_eq!(old.state(), FiberState::Disposed);
        assert!(successor_cleaned.completed());
        match error {
            EraSwapError::Incomplete(EraSwapFailure::SuccessorApply(failure)) => {
                assert_eq!(failure.kind(), PluginFailureKind::Panic);
                assert!(failure.diagnostic().contains("successor panicked"));
            }
            other => panic!("expected panicking SuccessorApply, got {other:?}"),
        }

        // No Failed successor is retained in the typed allocation: bulk removal is
        // an immediate no-op after the incomplete transaction has returned.
        root.remove_plugins::<FailingEraProvider>().await.unwrap();
    }
}

struct CaptureContext {
    slot: Arc<Mutex<Option<Context>>>,
}
impl Plugin for CaptureContext {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        *self.slot.lock() = Some(ctx);
        Ok(())
    }
}

cordis_test! {
    async fn replacement_replays_a_closed_spawn_origins_view_without_false_successor_lost() {
        let root = Context::new();
        let origin_ctx = Arc::new(Mutex::new(None));
        let origin = root
            .spawn(PreparedPlugin::from_input(
                CaptureContext {
                    slot: origin_ctx.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        let spawning_view = origin_ctx.lock().clone().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let source = spawning_view
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();

        origin.dispose().await.unwrap();
        assert_eq!(origin.state(), FiberState::Disposed);
        assert_eq!(source.state(), FiberState::Active);

        let successor = source
            .era_swap(PreparedChange::from_input::<Probe>(2))
            .await
            .unwrap();
        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![1, 2]);
    }
}

struct PreflightSwappingDependent {
    source: Arc<Mutex<Option<FiberHandle>>>,
    outcome: Arc<Mutex<Option<Result<FiberHandle, EraSwapError>>>>,
}
impl Plugin for PreflightSwappingDependent {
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
    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        let source = self.source.lock().clone();
        if let Some(source) = source {
            let result = source
                .era_swap(PreparedChange::from_input::<EraProbe>(2))
                .await;
            *self.outcome.lock() = Some(result);
        }
        Ok(())
    }
}

cordis_test! {
    async fn entry_dependent_allocation_is_preflighted_before_source_claim() {
        let root = Context::new();
        let source = root
            .spawn(PreparedPlugin::from_input(
                EraProbe {
                    contexts: Arc::new(Mutex::new(Vec::new())),
                    hits: Arc::new(AtomicUsize::new(0)),
                    cleanups: Arc::new(AtomicUsize::new(0)),
                    publications: Arc::new(Mutex::new(Vec::new())),
                    child: Arc::new(Mutex::new(None)),
                    spawned_child: Arc::new(AtomicBool::new(true)),
                },
                1,
            ))
            .await
            .unwrap();
        let source_id = source.id();
        let source_cell = Arc::new(Mutex::new(Some(source.clone())));
        let outcome = Arc::new(Mutex::new(None));

        let dependent = root
            .spawn(PreparedPlugin::from_input(
                PreflightSwappingDependent {
                    source: source_cell,
                    outcome: outcome.clone(),
                },
                (),
            ))
            .await
            .unwrap();

        let error = outcome
            .lock()
            .take()
            .expect("dependent apply attempted the swap")
            .unwrap_err();
        match error {
            EraSwapError::Recursion(recursion) => {
                assert_eq!(recursion.operation(), LifecycleOperation::EraSwap);
                assert_eq!(recursion.fiber_id(), &dependent.id());
            }
            other => panic!("expected dependent-allocation preflight refusal, got {other:?}"),
        }
        assert_eq!(source.id(), source_id);
        assert_eq!(source.state(), FiberState::Active);
        assert_eq!(dependent.state(), FiberState::Active);
    }
}

#[derive(Debug)]
pub(super) struct LateEraValue(pub(super) u8);
impl Service for LateEraValue {
    const NAME: &'static str = "issue38/late-era-value";
}

struct ForeignLateProvider;
impl Plugin for ForeignLateProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let _ = ctx.provide(Arc::new(LateEraValue(9))).unwrap();
        Ok(())
    }
}

struct LatePublishingEra {
    cleanup_started: Arc<tokio::sync::Notify>,
    cleanup_release: Arc<tokio::sync::Notify>,
}
impl Plugin for LatePublishingEra {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }
    async fn apply(&self, ctx: Context, value: &u8) -> Result<(), Infallible> {
        if *value == 1 {
            let started = self.cleanup_started.clone();
            let release = self.cleanup_release.clone();
            ctx.effect(move || async move {
                started.notify_one();
                release.notified().await;
            })
            .unwrap();
        } else {
            let _ = ctx.provide(Arc::new(LateEraValue(*value))).unwrap();
        }
        Ok(())
    }
}

struct LateDiscoveredSwapper {
    source: Arc<Mutex<Option<FiberHandle>>>,
    attempted: Arc<AtomicBool>,
    outcome: Arc<Mutex<Option<Result<FiberHandle, EraSwapError>>>>,
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Plugin for LateDiscoveredSwapper {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(LateEraValue::NAME)
    }
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        self.seen
            .lock()
            .push(ctx.try_service::<LateEraValue>().unwrap().0);
        if !self.attempted.swap(true, Ordering::SeqCst) {
            let source = self
                .source
                .lock()
                .clone()
                .expect("source installed before dependent spawn");
            let result = source
                .era_swap(PreparedChange::from_input::<LatePublishingEra>(2))
                .await;
            *self.outcome.lock() = Some(result);
        }
        Ok(())
    }
}

cordis_test! {
    async fn dependent_discovered_by_fresh_query_repeats_allocation_backstop() {
        let root = Context::new();
        let foreign = root
            .spawn(PreparedPlugin::from_input(ForeignLateProvider, ()))
            .await
            .unwrap();
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let cleanup_release = Arc::new(tokio::sync::Notify::new());
        let source = root
            .spawn(PreparedPlugin::from_input(
                LatePublishingEra {
                    cleanup_started: cleanup_started.clone(),
                    cleanup_release: cleanup_release.clone(),
                },
                1,
            ))
            .await
            .unwrap();
        let source_cell = Arc::new(Mutex::new(Some(source.clone())));
        let attempted = Arc::new(AtomicBool::new(false));
        let outcome = Arc::new(Mutex::new(None));
        let seen = Arc::new(Mutex::new(Vec::new()));

        let dependent_spawn = tokio::spawn({
            let root = root.clone();
            let source = source_cell.clone();
            let attempted = attempted.clone();
            let outcome = outcome.clone();
            let seen = seen.clone();
            async move {
                root.spawn(PreparedPlugin::from_input(
                    LateDiscoveredSwapper {
                        source,
                        attempted,
                        outcome,
                        seen,
                    },
                    (),
                ))
                .await
            }
        });

        cleanup_started.notified().await;
        foreign.dispose().await.unwrap();
        cleanup_release.notify_one();

        let dependent = common::bounded(2_000, dependent_spawn)
            .await
            .expect("late-dependent allocation backstop prevents a self-wait deadlock")
            .unwrap()
            .unwrap();
        let successor = outcome
            .lock()
            .take()
            .expect("the dependent attempted one era swap")
            .expect("late dependent is a dynamic wait backstop, not an entry refusal");

        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(dependent.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![9, 2]);
        successor.dispose().await.unwrap();
    }
}

struct RestartGateEra {
    applies: Arc<AtomicUsize>,
    restart_entered: Arc<tokio::sync::Notify>,
    restart_release: Arc<tokio::sync::Notify>,
}
impl Plugin for RestartGateEra {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        let round = self.applies.fetch_add(1, Ordering::SeqCst) + 1;
        if round == 2 {
            self.restart_entered.notify_one();
            self.restart_release.notified().await;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ConvergenceGateValue;
impl Service for ConvergenceGateValue {
    const NAME: &'static str = "phase3/convergence-gate-value";
}

struct ConvergenceGateEra {
    applies: Arc<AtomicUsize>,
    second_apply_entered: Arc<tokio::sync::Notify>,
    second_apply_release: Arc<tokio::sync::Notify>,
}
impl Plugin for ConvergenceGateEra {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(ConvergenceGateValue::NAME)
    }
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        let round = self.applies.fetch_add(1, Ordering::SeqCst) + 1;
        if round == 2 {
            self.second_apply_entered.notify_one();
            self.second_apply_release.notified().await;
        }
        Ok(())
    }
}

cordis_test! {
    async fn era_waits_for_inflight_dependency_convergence_before_source_claim() {
        let root = Context::new();
        let publication = root.provide(Arc::new(ConvergenceGateValue)).unwrap();
        let applies = Arc::new(AtomicUsize::new(0));
        let second_apply_entered = Arc::new(tokio::sync::Notify::new());
        let second_apply_release = Arc::new(tokio::sync::Notify::new());
        let source = root
            .spawn(PreparedPlugin::from_input(
                ConvergenceGateEra {
                    applies: applies.clone(),
                    second_apply_entered: second_apply_entered.clone(),
                    second_apply_release: second_apply_release.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 1);

        publication.remove().unwrap();
        assert_eq!(source.ready().await.unwrap(), FiberState::Pending);
        let _replacement = root.provide(Arc::new(ConvergenceGateValue)).unwrap();
        second_apply_entered.notified().await;
        assert_eq!(source.state(), FiberState::Loading);

        let mut swap = Box::pin(source.era_swap(PreparedChange::from_input::<ConvergenceGateEra>(())));
        assert!(matches!(
            futures::poll!(&mut swap),
            std::task::Poll::Pending
        ));
        assert_eq!(
            applies.load(Ordering::SeqCst),
            2,
            "waiting for source claim cannot allocate or apply a successor"
        );
        assert_eq!(source.state(), FiberState::Loading);

        second_apply_release.notify_one();
        let successor = common::bounded(2_000, swap)
            .await
            .expect("Era continues after dependency convergence releases the source slot")
            .unwrap();
        assert_eq!(source.state(), FiberState::Disposed);
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(applies.load(Ordering::SeqCst), 3);
        successor.dispose().await.unwrap();
    }
}

cordis_test! {
    async fn cancellation_while_waiting_for_source_claim_is_no_effect() {
        let root = Context::new();
        let applies = Arc::new(AtomicUsize::new(0));
        let restart_entered = Arc::new(tokio::sync::Notify::new());
        let restart_release = Arc::new(tokio::sync::Notify::new());
        let source = root
            .spawn(PreparedPlugin::from_input(
                RestartGateEra {
                    applies: applies.clone(),
                    restart_entered: restart_entered.clone(),
                    restart_release: restart_release.clone(),
                },
                (),
            ))
            .await
            .unwrap();

        let restart = tokio::spawn({
            let source = source.clone();
            async move { source.restart().await }
        });
        restart_entered.notified().await;

        let mut swap = Box::pin(source.era_swap(PreparedChange::from_input::<RestartGateEra>(())));
        assert!(matches!(
            futures::poll!(&mut swap),
            std::task::Poll::Pending
        ));
        drop(swap);

        restart_release.notify_one();
        common::bounded(2_000, restart)
            .await
            .expect("restart completes")
            .unwrap()
            .unwrap();
        assert_eq!(source.state(), FiberState::Active);
        assert_eq!(
            applies.load(Ordering::SeqCst),
            2,
            "canceled preclaim swap allocates no successor"
        );
    }
}

