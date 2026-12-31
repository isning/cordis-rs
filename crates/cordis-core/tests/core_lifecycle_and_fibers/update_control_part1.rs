use super::*;

cordis_test! {
    async fn era_swap_never_invokes_update_control() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let _policy = ctx
            .on_update::<Probe, _>(
                mapper_sync::<Probe, _>(move |_ctx, v| {
                    h.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(v)
                }),
                ListenerOptions::default(),
            )
            .unwrap();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        let old_id = fiber_handle.id();
        let replacement = fiber_handle
            .era_swap(PreparedChange::from_input::<Probe>(2))
            .await
            .unwrap();
        assert_ne!(replacement.id(), old_id);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(*seen.lock(), vec![1, 2]);
    }
}

cordis_test! {
    async fn unrecovered_control_error_preserves_old_generation() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _policy = ctx
            .on_update::<Probe, _>(
                mapper_sync::<Probe, _>(|_ctx, _v| Err::<u8, _>(std::io::Error::other("no"))),
                ListenerOptions::default(),
            )
            .unwrap();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        let id = fiber_handle.id();
        assert!(matches!(
            fiber_handle
                .update(PreparedChange::from_input::<Probe>(2))
                .await,
            Err(UpdateError::Control(_))
        ));
        assert_eq!(fiber_handle.id(), id);
        assert_eq!(fiber_handle.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![1]);
    }
}

#[derive(Clone)]
struct ReentrantProbe {
    fiber_handle: Arc<Mutex<Option<cordis_core::FiberHandle>>>,
    result: Arc<Mutex<Option<Result<UpdateOutcome, UpdateError>>>>,
}
impl Plugin for ReentrantProbe {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, v: u8) -> Result<u8, Infallible> {
        Ok(v)
    }
    async fn apply(&self, _: Context, _: &u8) -> Result<(), Infallible> {
        let fiber_handle = self.fiber_handle.lock().clone();
        if let Some(fiber_handle) = fiber_handle {
            let outcome = fiber_handle
                .update(PreparedChange::from_input::<ReentrantProbe>(2))
                .await;
            *self.result.lock() = Some(outcome);
        }
        Ok(())
    }
}

cordis_test! {
    async fn same_fiber_update_recursion_is_refused_before_control() {
        let ctx = Context::new();
        let fiber_handle_cell = Arc::new(Mutex::new(None));
        let result = Arc::new(Mutex::new(None));
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let _policy = ctx
            .on_update::<ReentrantProbe, _>(
                mapper_sync::<ReentrantProbe, _>(move |_ctx, v| {
                    h.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(v)
                }),
                ListenerOptions::default(),
            )
            .unwrap();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(
                ReentrantProbe {
                    fiber_handle: fiber_handle_cell.clone(),
                    result: result.clone(),
                },
                1,
            ))
            .await
            .unwrap();
        *fiber_handle_cell.lock() = Some(fiber_handle.clone());
        fiber_handle.restart().await.unwrap();
        let outcome = result
            .lock()
            .take()
            .expect("restart apply attempted update");
        match outcome {
            Err(UpdateError::Recursion(recursion)) => {
                assert_eq!(
                    recursion.operation(),
                    cordis_core::lifecycle::LifecycleOperation::Update
                );
                assert_eq!(recursion.fiber_id(), &fiber_handle.id());
            }
            other => panic!("expected typed update recursion refusal, got {other:?}"),
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "recursion refusal precedes update control"
        );
    }
}

#[derive(Clone)]
struct PendingProbe {
    applies: Arc<AtomicUsize>,
}
impl Plugin for PendingProbe {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, v: u8) -> Result<u8, Infallible> {
        Ok(v)
    }
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require("issue35/missing")
    }
    async fn apply(&self, _: Context, _: &u8) -> Result<(), Infallible> {
        self.applies.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

cordis_test! {
    async fn accepted_update_can_commit_to_stable_pending_without_apply() {
        let ctx = Context::new();
        let applies = Arc::new(AtomicUsize::new(0));
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(
                PendingProbe {
                    applies: applies.clone(),
                },
                1,
            ))
            .await
            .unwrap();
        assert_eq!(fiber_handle.ready().await.unwrap(), FiberState::Pending);
        let id = fiber_handle.id();
        assert_eq!(
            fiber_handle
                .update(PreparedChange::from_input::<PendingProbe>(2))
                .await
                .unwrap(),
            UpdateOutcome::Committed(FiberState::Pending)
        );
        assert_eq!(fiber_handle.id(), id);
        assert_eq!(applies.load(Ordering::SeqCst), 0);
    }
}

cordis_test! {
    async fn prepend_and_once_fix_typed_transformation_order() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _append = ctx
            .on_update::<Probe, _>(
                mapper_sync::<Probe, _>(|_, v| Ok::<_, Infallible>(v + 1)),
                ListenerOptions::default(),
            )
            .unwrap();
        let _prepend_once = ctx
            .on_update::<Probe, _>(
                mapper_sync::<Probe, _>(|_, v| Ok::<_, Infallible>(v * 10)),
                ListenerOptions::default().prepend().once(),
            )
            .unwrap();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        fiber_handle
            .update(PreparedChange::from_input::<Probe>(2))
            .await
            .unwrap();
        fiber_handle
            .update(PreparedChange::from_input::<Probe>(2))
            .await
            .unwrap();
        assert_eq!(*seen.lock(), vec![1, 21, 3]);
    }
}

cordis_test! {
    async fn mapper_panic_is_contained_precommit_and_preserves_the_old_generation() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _registration = ctx
            .on_update::<Probe, _>(
                mapper_sync::<Probe, _>(|_, _v| -> Result<u8, Infallible> { panic!("mapper panic") }),
                ListenerOptions::default(),
            )
            .unwrap();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        let id = fiber_handle.id();

        match fiber_handle
            .update(PreparedChange::from_input::<Probe>(2))
            .await
        {
            Err(UpdateError::Control(failure)) => {
                assert_eq!(failure.kind(), InvocationFailureKind::Panic);
                assert!(failure.diagnostic().contains("mapper panic"));
                assert!(failure.registration_id().is_some());
            }
            other => panic!("expected contained mapper panic, got {other:?}"),
        }

        assert_eq!(fiber_handle.id(), id);
        assert_eq!(fiber_handle.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![1]);
    }
}

cordis_test! {
    async fn mapper_failure_is_correlated_to_a_claimed_update_occurrence() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _registration = ctx
            .on_update::<Probe, _>(
                mapper_sync::<Probe, _>(|_, _v| Err::<u8, _>(std::io::Error::other("mapper failed"))),
                ListenerOptions::default(),
            )
            .unwrap();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        match fiber_handle
            .update(PreparedChange::from_input::<Probe>(2))
            .await
        {
            Err(UpdateError::Control(failure)) => assert!(failure.registration_id().is_some()),
            other => panic!("expected correlated mapper control failure, got {other:?}"),
        }
        assert_eq!(*seen.lock(), vec![1]);
    }
}
