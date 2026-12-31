
cordis_test! {
    timeout_ms = 60_000,
    async fn post_registration_guest_error_and_trap_roll_back_all_resources() {
    for command in ["register-then-error", "register-then-trap"] {
        let ctx = Context::new();
        let executor = Arc::new(WasmExecutor::new().unwrap());
        let mut failing = config(RUST);
        failing.initial_config = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(command.into())],
            resources: vec![],
        };
        assert!(
            ctx.spawn(prepared(executor.clone(), failing, command))
                .await
                .is_err()
        );
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
        assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
    }
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelled_activation_reclaims_its_store_and_does_not_poison_peer() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let healthy = ctx
        .spawn(prepared(executor.clone(), config(C), "healthy-cancel-peer"))
        .await
        .unwrap();
    let mut spinning = config(RUST);
    spinning.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("spin".into())],
        resources: vec![],
    };
    let plugin = prepared(executor.clone(), spinning, "cancelled");
    let task = tokio::spawn({
        let ctx = ctx.clone();
        async move { ctx.spawn(plugin).await }
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        executor.observer().wait_for_live_stores_at_least(2),
    )
    .await
    .expect("the cancelled activation creates its Store");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        Duration::from_secs(2),
        executor.observer().wait_for_live_stores_at_most(1),
    )
    .await
    .expect("cancellation reclaims the target Store");
    assert_eq!(executor.observer().resources().streams, 1);
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    assert_eq!(
        executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelled_close_and_disposer_error_reclaim_the_actor_runtime() {
    for command in ["close-spin", "disposer-error"] {
        let ctx = Context::new();
        let capture = Arc::new(ContextCapture::default());
        let donor = ctx.spawn(context_donor(capture.clone())).await.unwrap();
        let foreign = capture
            .context
            .lock()
            .take()
            .expect("executor activation captured its operational Context");
        let executor = Arc::new(WasmExecutor::new().unwrap());
        let mut failing = config(RUST);
        failing.initial_config = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(command.into())],
            resources: vec![],
        };
        let definition = PluginExecutor::prepare(executor.as_ref(), failing).unwrap();
        let mut instance = PluginExecutor::instantiate(executor.as_ref(), definition)
            .await
            .unwrap();
        ForeignInstance::activate(&mut instance, foreign)
            .await
            .unwrap();
        donor.dispose().await.unwrap();
        let disposal = tokio::spawn(ForeignInstance::close(instance));

        if command == "close-spin" {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let resources = executor.observer().resources();
                    if resources.futures == 1 && resources.streams == 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("close call starts after the actor command stream terminates");
            disposal.abort();
            assert!(disposal.await.unwrap_err().is_cancelled());
        } else {
            let result = disposal.await.unwrap();
            assert!(
                result.is_err(),
                "disposer-error unexpectedly succeeded: trace={:?}",
                executor.observer().trace()
            );
            let trace = executor.observer().trace();
            let disposer_7 = trace
                .iter()
                .position(|entry| entry == "guest-disposer-error:g1:c7")
                .expect("latest disposer is attempted");
            let disposer_8 = trace
                .iter()
                .position(|entry| entry == "guest-disposer-error:g1:c8")
                .expect("earlier disposer is still attempted after an error");
            let close = trace
                .iter()
                .position(|entry| entry == "guest-close:g1")
                .expect("guest close still runs after disposer errors");
            let resource = trace
                .iter()
                .position(|entry| entry == "resource-drop:g1")
                .expect("guest resource is explicitly dropped");
            let store = trace
                .iter()
                .position(|entry| entry == "store-drop:g1")
                .expect("Store is dropped before the barrier returns");
            assert!(
                disposer_7 < disposer_8
                    && disposer_8 < close
                    && close < resource
                    && resource < store,
                "trace={trace:?}"
            );
            assert_eq!(
                executor.observer().resources(),
                WasmResourceSnapshot::default(),
                "disposer failure returns only after terminal cleanup"
            );
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.observer().resources() != WasmResourceSnapshot::default() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{command} terminal close retained {:?}",
                executor.observer().resources()
            )
        });
    }
}
}
