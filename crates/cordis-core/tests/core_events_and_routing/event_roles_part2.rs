use super::*;

harness::cordis_test! {
async fn claimed_callback_continues_after_registering_fiber_closes_but_new_effect_is_refused() {
    let root = Context::new();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let refused = Arc::new(AtomicUsize::new(0));
    let fiber_handle = root
        .spawn(PreparedPlugin::from_input(
            ClaimedClosePlugin {
                started: Arc::new(Mutex::new(Some(started_tx))),
                release: release.clone(),
                late_registration_refused: refused.clone(),
            },
            (),
        ))
        .await
        .unwrap();

    let emitter = root.clone();
    let dispatch = tokio::spawn(async move { emitter.emit::<Ping>(Routing::Unscoped, 1).await });
    started_rx.await.unwrap();

    let disposed = common::bounded(1_000, fiber_handle.dispose())
        .await
        .expect("listener cleanup must not join an already-claimed callback");
    disposed.unwrap();
    release.notify_one();

    dispatch.await.unwrap().unwrap();
    assert_eq!(refused.load(Ordering::SeqCst), 1);
}
}

struct GlobalOwnershipPlugin {
    hits: Arc<AtomicUsize>,
}

impl Plugin for GlobalOwnershipPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("issue31-global-ownership")
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), std::io::Error> {
        let hits = self.hits.clone();
        ctx.on_with::<Ping, _>(
            observer_sync(move |_, _| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
            ListenerOptions::default().global(),
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(())
    }
}

harness::cordis_test! {
async fn global_routing_does_not_change_registration_cleanup_ownership() {
    let root = Context::new();
    let sibling = root.with_child_scope();
    let hits = Arc::new(AtomicUsize::new(0));
    let fiber_handle = root
        .spawn(PreparedPlugin::from_input(
            GlobalOwnershipPlugin { hits: hits.clone() },
            (),
        ))
        .await
        .unwrap();

    root.emit::<Ping>(Routing::Scoped(sibling.scope()), 1)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    fiber_handle.dispose().await.unwrap();
    root.emit::<Ping>(Routing::Scoped(sibling.scope()), 2)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

async fn event_contract_binding_is_runtime_local_and_checks_args_and_output() {
    let first = Context::new();
    first.emit::<Ping>(Routing::Unscoped, 1).await.unwrap();

    let output_mismatch = first
        .emit::<SameNameDifferentOutput>(Routing::Unscoped, 1)
        .await
        .unwrap_err();
    assert!(matches!(
        output_mismatch,
        DispatchError::EventContractMismatch {
            ref event
        } if event == "issue31/ping"
    ));

    let second = Context::new();
    second
        .emit::<SameNameDifferentContract>(Routing::Unscoped, "independent".to_owned())
        .await
        .unwrap();
}
}


#[path = "event_roles_part1.rs"]
mod part_1;
