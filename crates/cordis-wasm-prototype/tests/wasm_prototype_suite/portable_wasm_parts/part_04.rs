
cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_stream_restart_stales_old_sender_without_rebinding() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-restart-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-restart-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-restart-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();
    let snapshot = capture_foreign_context(&cell).unwrap();
    let sending_context = cell.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:restart".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before the zero-credit checkpoint: {result:?}");
        }
    }
    provider.restart().await.unwrap();
    assert!(sending.await.unwrap().is_err());
    assert_eq!(provider.state(), FiberState::Active);
    let replacement = cell
        .try_native::<GeneratedEcho>()
        .unwrap()
        .invoke(GeneratedEchoRequest {
            text: "replacement-must-not-inherit".into(),
            suffix: vec![1],
        })
        .await;
    assert!(replacement.is_err());

    provider.dispose().await.unwrap();
    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    for executor in [
        &provider_executor,
        &bootstrap_executor,
        &controller_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_stream_controller_restart_and_interrupt_require_fresh_bootstrap() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let control = WasmGenerationControlPort::new();
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-controller-lifecycle-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin_with_control(
            Arc::clone(&controller_executor),
            "generated-wasm-controller-lifecycle-controller",
            "portable-capability-matrix-stream-controller",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-controller-lifecycle-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();

    controller.restart().await.unwrap();
    assert!(
        cell.try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stale".into(),
                suffix: vec![]
            })
            .await
            .is_err()
    );
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:controller-restarted").await;

    assert!(control.current().unwrap().hard_interrupt().await);
    assert_eq!(controller.state(), FiberState::Disposed);
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let controller = cell
        .spawn(wasm_plugin_with_control(
            Arc::clone(&controller_executor),
            "generated-wasm-controller-lifecycle-controller-replacement",
            "portable-capability-matrix-stream-controller",
            Some(control),
        ))
        .await
        .unwrap();
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:controller-interrupted").await;

    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    for executor in [
        &bootstrap_executor,
        &controller_executor,
        &provider_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_rust_stream_controller_restart_and_interrupt_require_fresh_bootstrap() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-rust-controller-lifecycle-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let plugin = ForeignPlugin::new(
        "generated-rust-controller-lifecycle-source",
        Arc::new(CaptureExecutor(Arc::clone(&capture))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let source = cell
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let first = capture.0.lock().clone().unwrap();
    invoke_native_matrix_source(
        &first,
        true,
        "lifecycle-native-source",
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    exercise_generated_wasm_stream(&cell, "stream:rust-controller-initial").await;

    source.restart().await.unwrap();
    assert!(first.portable_capability_snapshot().is_err());
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let restarted = capture.0.lock().clone().unwrap();
    invoke_native_matrix_source(
        &restarted,
        true,
        "lifecycle-native-source-restarted",
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    exercise_generated_wasm_stream(&cell, "stream:rust-controller-restarted").await;

    assert!(restarted.dispose_generation().await);
    assert_eq!(source.state(), FiberState::Disposed);
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let plugin = ForeignPlugin::new(
        "generated-rust-controller-lifecycle-replacement",
        Arc::new(CaptureExecutor(Arc::clone(&capture))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let replacement = cell
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let replacement_context = capture.0.lock().clone().unwrap();
    invoke_native_matrix_source(
        &replacement_context,
        true,
        "lifecycle-native-source-replacement",
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    exercise_generated_wasm_stream(&cell, "stream:rust-controller-replacement").await;

    replacement.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_stream_controller_restart_and_interrupt_require_fresh_bootstrap() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-v8-controller-lifecycle-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller_domain = V8CompatibilityDomainId::new("generated-v8-controller").unwrap();
    let controller_executor = start_v8(controller_domain.clone());
    let bootstrap_domain = V8CompatibilityDomainId::new("generated-v8-bootstrap").unwrap();
    let bootstrap_executor = start_v8(bootstrap_domain.clone());
    let controller = cell
        .spawn(matrix_v8(
            &controller_executor,
            "generated-v8-controller-lifecycle-controller",
            V8GuestConfig::portable_capability_matrix_stream_controller(controller_domain.clone()),
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(matrix_v8(
            &bootstrap_executor,
            "generated-v8-controller-lifecycle-bootstrap",
            V8GuestConfig::portable_capability_matrix_stream_bootstrap(
                bootstrap_domain.clone(),
                "lifecycle-v8-stream-source",
            ),
        ))
        .await
        .unwrap();

    controller.restart().await.unwrap();
    assert!(
        cell.try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stale".into(),
                suffix: vec![]
            })
            .await
            .is_err()
    );
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:v8-controller-restarted").await;

    let waiting_cell = cell.clone();
    let waiting = tokio::spawn(async move {
        waiting_cell
            .try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "wait".into(),
                suffix: vec![],
            })
            .await
    });
    capture_foreign_context(&cell)
        .unwrap()
        .wait_for_portable_stream_waiters(0, 1)
        .await
        .unwrap();
    let interrupting = tokio::spawn({
        let executor = Arc::clone(&controller_executor);
        async move { executor.interrupt().await }
    });
    controller_executor.wait_interrupt_claimed_for_test().await;
    assert!(!interrupting.is_finished());
    provider.restart().await.unwrap();
    interrupting.await.unwrap().unwrap();
    assert!(waiting.await.unwrap().is_err());
    assert_eq!(controller.state(), FiberState::Disposed);
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());

    assert_eq!(
        controller_executor.snapshot().terminal(),
        V8ActorTerminal::Interrupted
    );
    assert_matrix_v8_zero(&controller_executor);
    let replacement_executor = start_v8(controller_domain.clone());
    assert!(replacement_executor.snapshot().owner_lease_live());
    let controller = cell
        .spawn(matrix_v8(
            &replacement_executor,
            "generated-v8-controller-lifecycle-replacement",
            V8GuestConfig::portable_capability_matrix_stream_controller(controller_domain),
        ))
        .await
        .unwrap();
    assert!(
        cell.try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "pre-bootstrap".into(),
                suffix: vec![]
            })
            .await
            .is_err()
    );
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:v8-controller-replacement").await;

    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    bootstrap_executor.release_owner_lease().await.unwrap();
    replacement_executor.release_owner_lease().await.unwrap();
    assert_matrix_v8_zero(&bootstrap_executor);
    assert_matrix_v8_zero(&replacement_executor);
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_stream_caller_cancel_releases_waiting_send() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-cancel-caller-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-cancel-caller-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-cancel-caller-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();
    let snapshot = capture_foreign_context(&cell).unwrap();
    let sending_context = cell.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:caller-cancel".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before the zero-credit checkpoint: {result:?}");
        }
    }
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    let retained_after_cancel = snapshot
        .portable_capability_snapshot()
        .unwrap()
        .waiting_senders;
    assert_eq!(
        retained_after_cancel, 1,
        "framework ownership keeps the admitted callback live after caller cancellation"
    );
    let provider_state_before_dispose = provider.state();
    assert_eq!(provider_state_before_dispose, FiberState::Active);

    provider.dispose().await.unwrap();
    assert_eq!(
        snapshot
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders,
        0
    );
    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    for executor in [
        &provider_executor,
        &bootstrap_executor,
        &controller_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!(
        "T099_LIFECYCLE={}",
        serde_json::to_string(&json!({
            "case": "caller-cancel",
            "coreRetainedAfterCallerCancel": retained_after_cancel == 1,
            "providerStateBeforeDispose": format!("{provider_state_before_dispose:?}"),
            "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
            "rootOnly": root.runtime_snapshot().fibers().len() == 1,
        }))
        .unwrap()
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn one_catalog_load_plan_owns_all_nine_generated_capability_cells() {
    let root = Context::new();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    let mut plan = LoadPlanBuilder::new();
    let cells = register_capability_matrix(&mut catalog, &mut plan);
    let catalog = catalog.finish();
    assert_eq!(catalog.bindings().len(), 20);
    let outcome = plan.finish().unwrap().load(&root, &catalog).await;
    assert_eq!(outcome.entries().len(), 20);
    let (receipts, rollback_owners) = verify_capability_matrix(&cells, &outcome, &root).await;
    let pending = arm_capability_shutdown(&cells, &catalog, &outcome).await;
    let shutdown = outcome.shutdown().await;
    pending.verify(&shutdown, &root).await;
    assert_eq!(shutdown.members.len(), 20);
    verify_capability_shutdown(cells, receipts, rollback_owners, &shutdown, &root).await;
}
}
