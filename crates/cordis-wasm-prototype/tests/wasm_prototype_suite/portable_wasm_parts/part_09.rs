
cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_cleanup_trap_reaches_the_core_terminal_receipt() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let source_control = WasmGenerationControlPort::new();
    let stale_generation_receipt = source_control
        .arm_capability_terminal_receipt(9, 0)
        .expect("the old generation exact issuance hook is armed");
    let stale_generation = root
        .spawn(wasm_plugin_with_control(
            executor.clone(),
            "portable-capability-cleanup-trap-stale-hook",
            "noop",
            Some(source_control.clone()),
        ))
        .await
        .unwrap();
    stale_generation.dispose().await.unwrap();
    assert!(
        stale_generation_receipt.await.is_err(),
        "generation teardown closes an unconsumed exact issuance hook"
    );
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-cleanup-trap-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let remaining_cleanup_receipt = source_control
        .arm_capability_terminal_receipt(9, 1)
        .expect("the second exact generated owner receipt handoff is armed");
    let terminal_receipt = source_control
        .arm_capability_terminal_receipt(9, 0)
        .expect("one exact generated owner receipt handoff is armed");
    let source = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-capability-cleanup-trap-source",
            "portable-capability-cleanup-trap",
            Some(source_control),
        ))
        .await
        .unwrap();

    root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .expect("the generated owner moves into the destination Store");
    destination.dispose().await.unwrap();

    let error = terminal_receipt
        .await
        .expect("the armed receipt is handed directly to the test")
        .wait()
        .await
        .expect_err("the generated cleanup trap is contained by Core");
    let PortableCapabilityError::Cleanup { failure } = error else {
        panic!("expected the Core cleanup classification, got {error:?}");
    };
    assert_eq!(failure.kind(), EffectFailureKind::Panic);
    assert!(
        failure
            .diagnostic()
            .contains("Wasm portable capability cleanup trapped:")
            && failure
                .diagnostic()
                .contains("wasm `unreachable` instruction executed"),
        "the normalized cleanup panic preserves the Wasmtime trap: {failure}"
    );
    assert_eq!(destination.state(), FiberState::Disposed);

    source
        .wait_state(FiberState::Disposed, std::time::Duration::from_secs(2))
        .await
        .expect("the cleanup trap claims and completes the provider Fiber barrier");
    let remaining_cleanup = remaining_cleanup_receipt
        .await
        .expect("the second exact owner receipt is handed directly to the test")
        .wait()
        .await
        .expect_err("attempt-all reaches the remaining cleanup after the trap");
    let PortableCapabilityError::Cleanup { failure } = remaining_cleanup else {
        panic!("expected the remaining Core cleanup classification, got {remaining_cleanup:?}");
    };
    assert_eq!(failure.kind(), EffectFailureKind::Panic);
    assert!(
        failure
            .diagnostic()
            .contains("cannot enter component instance"),
        "the remaining cleanup preserves its exact poisoned-actor diagnostic: {failure}"
    );
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn refused_same_store_call_restores_the_component_owner() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = root
        .spawn(wasm_plugin(
            executor,
            "portable-capability-self-store",
            "portable-capability-self",
        ))
        .await
        .unwrap();

    for _ in 0..2 {
        let refusal = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet()),
        )
        .await
        .expect("same-Store refusal must not deadlock");
        let failure = match refusal {
            Err(cordis_core::event::DispatchError::Invocation(failure)) => failure,
            other => panic!("expected exact invocation refusal, got {other:?}"),
        };
        assert!(
            failure
                .diagnostic()
                .contains("ExecutionDomainReentryUnsupported"),
            "the exact Core reentry identity must survive WIT: {failure}"
        );
    }

    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn one_store_refuses_self_reentry_instead_of_deadlocking() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(wasm_plugin(
            executor,
            "portable-wasm-self-store",
            "portable-self-invoke",
        )),
    )
    .await
    .expect("same-Store reentry must be refused, not parked forever")
    .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(matches!(
        output.0.nodes.first(),
        Some(WasmValueNode::Text(text))
            if text == "execution-domain-reentry-unsupported:cordis.test.generated.echo"
    ));

    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}
