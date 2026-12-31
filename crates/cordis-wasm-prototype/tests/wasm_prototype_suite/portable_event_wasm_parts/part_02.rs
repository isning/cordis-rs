
cordis_test! {
    timeout_ms = 60_000,
    async fn native_query_reaches_wasm_component_listener_through_core_event_store() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let answer = Lookup::query(&root, "from-native".into()).await.unwrap();
    assert_eq!(answer, QueryOutcome::Answer("from-native:wasm".into()));

    provider.dispose().await.unwrap();
    assert_eq!(
        Lookup::query(&root, "after-dispose".into()).await.unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_around_listener_uses_core_next_once_and_releases_its_continuation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around-retained"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);
    let baseline = observer.resources();

    let output = Lookup::waterfall(&root, "value".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "value:wasm-before:tail:wasm-after");
    assert_eq!(observer.resources(), baseline);

    let output = Lookup::waterfall(&root, "double-next".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "double-next:wasm-before:tail:second=AlreadyUsed");
    assert_eq!(observer.resources(), baseline);

    provider.restart().await.unwrap();
    let replacement = observer.event_registrations();
    assert_eq!(replacement.len(), 1);
    assert_ne!(original[0], replacement[0]);
    let replacement_baseline = observer.resources();
    let output = Lookup::waterfall(&root, "restart".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "restart:wasm-before:tail:wasm-after");
    assert_eq!(observer.resources(), replacement_baseline);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_listener_capability_removes_exact_occurrence_and_repeated_remove_is_typed() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around-controlled"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);

    let first = Lookup::waterfall(&root, "controlled".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(first, "controlled:wasm-before:tail:wasm-after");
    assert_eq!(provider.state(), cordis_core::FiberState::Active);
    assert!(observer.event_registrations().is_empty());

    let second = Lookup::waterfall(&root, "removed".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(second, "removed:tail");

    provider.restart().await.unwrap();
    let replacement = observer.event_registrations();
    assert_eq!(replacement.len(), 1);
    assert_ne!(replacement[0], original[0]);
    assert_eq!(provider.state(), cordis_core::FiberState::Active);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_retained_listener_is_stale_during_roster_shutdown_and_reaches_zero() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut roster = Roster::new();
    let fiber = roster.push(
        root.spawn(consumer(executor, "portable-event-around-retained"))
            .await
            .unwrap(),
    );

    assert_eq!(observer.event_registrations().len(), 1);
    roster.teardown().await;
    assert!(
        observer
            .trace()
            .iter()
            .any(|entry| entry == "guest-close:g1")
    );
    assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn stale_remove_withdraws_observation_before_the_store_drops() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around-retained"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);
    let checkpoint = observer.arm_stale_listener_removal_checkpoint();

    let disposing = tokio::spawn({
        let provider = provider.clone();
        async move { provider.dispose().await }
    });
    checkpoint.wait_entered().await;
    assert!(observer.event_registrations().is_empty());
    assert_eq!(observer.resources().stores, 1);
    checkpoint.release();

    disposing.await.unwrap().unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn store_local_listener_representation_cannot_remove_a_peer_store_registration() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let first = root
        .spawn(consumer(executor.clone(), "portable-event-around-retained"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);
    let second = root
        .spawn(consumer(executor, "portable-event-around-retained"))
        .await
        .unwrap();

    assert_eq!(observer.event_registration_representations(), vec![1, 1]);
    let registrations = observer.event_registrations();
    assert_eq!(registrations.len(), 2);
    let peer = registrations
        .into_iter()
        .find(|id| id != &original[0])
        .expect("second Store has its own registration");

    first.dispose().await.unwrap();
    assert_eq!(observer.event_registration_representations(), vec![1]);
    assert_eq!(observer.event_registrations(), vec![peer]);
    let output = Lookup::waterfall(&root, "peer".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "peer:wasm-before:tail:wasm-after");

    second.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_around_preserves_downstream_domain_panic_and_generated_codec_failures() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around"))
        .await
        .unwrap();
    let baseline = observer.resources();

    let domain = Lookup::waterfall(&root, "domain".into(), |_| async {
        Err(PortableEventFailure {
            code: "lookup/downstream-refused".into(),
            message: "downstream refused lookup".into(),
        })
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(domain)) = domain else {
        panic!("downstream domain failure must retain Core invocation identity")
    };
    assert_eq!(domain.kind(), InvocationFailureKind::ReturnedError);
    assert_eq!(
        domain.diagnostic(),
        "lookup/downstream-refused: downstream refused lookup"
    );
    assert_eq!(observer.resources(), baseline);

    let panic = Lookup::waterfall(&root, "panic".into(), |_| async {
        panic!("downstream tail panic")
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(panic)) = panic else {
        panic!("downstream panic must retain Core invocation identity")
    };
    assert_eq!(panic.kind(), InvocationFailureKind::Panic);
    assert!(panic.diagnostic().contains("downstream tail panic"));
    assert_eq!(observer.resources(), baseline);

    let codec = Lookup::waterfall(&root, "codec".into(), |_| async {
        Ok("invalid-output".into())
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(codec)) = codec else {
        panic!("generated codec failure must be a Core invocation failure")
    };
    assert_eq!(
        codec.diagnostic(),
        "lookup/invalid-output: output violates the generated schema"
    );
    assert_eq!(observer.resources(), baseline);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_reclaims_an_in_flight_wasm_continuation_and_tail() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let provider = root
        .spawn(consumer_with_control(
            executor,
            "portable-event-around",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let dispatch_root = root.clone();
    let dispatch_entered = entered.clone();
    let dispatch_cancelled = cancelled.clone();
    let dispatch = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "interrupt".into(), move |_| {
            let entered = dispatch_entered.clone();
            let guard = CancellationProbe(dispatch_cancelled.clone());
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, PortableEventFailure>>().await
            }
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("guest continuation reaches the real Core tail");
    assert!(observer.resources().resources > 1);

    assert!(control.current().unwrap().hard_interrupt().await);
    let result = tokio::time::timeout(Duration::from_secs(2), dispatch)
        .await
        .expect("hard interrupt settles the continuation")
        .unwrap();
    assert!(result.is_err());
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(provider.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn caller_cancellation_reclaims_the_wasm_continuation_without_disposing_its_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around"))
        .await
        .unwrap();
    let baseline = observer.resources();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let dispatch_root = root.clone();
    let dispatch_entered = entered.clone();
    let dispatch_cancelled = cancelled.clone();
    let dispatch = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "cancel".into(), move |_| {
            let entered = dispatch_entered.clone();
            let guard = CancellationProbe(dispatch_cancelled.clone());
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, PortableEventFailure>>().await
            }
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("guest continuation reaches the cancellable Core tail");
    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cancelled.load(Ordering::SeqCst) || observer.resources() != baseline {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("caller cancellation retires continuation and downstream tail");
    assert_eq!(provider.state(), cordis_core::FiberState::Active);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_registration_observation_tracks_only_the_live_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let first = observer.event_registrations();
    assert_eq!(first.len(), 1);
    let first = first[0].clone();
    let error = Lookup::query(&root, "domain-wasm-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("first generation failure identity")
    };
    assert_eq!(failure.registration_id(), Some(&first));

    provider.restart().await.unwrap();
    let second = observer.event_registrations();
    assert_eq!(second.len(), 1, "restart must retire the old registration");
    let second = second[0].clone();
    assert_ne!(first, second);
    let error = Lookup::query(&root, "domain-wasm-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("replacement generation failure identity")
    };
    assert_eq!(failure.registration_id(), Some(&second));

    provider.dispose().await.unwrap();
    assert!(observer.event_registrations().is_empty());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn native_query_preserves_wasm_listener_domain_failure() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let error = Lookup::query(&root, "domain-wasm-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the original listener invocation failure");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.registration_id().is_some());
    let portable = failure
        .portable_failure()
        .expect("Wasm listener preserves its portable domain error");
    assert_eq!(portable.code, "lookup/wasm-refused");
    assert_eq!(portable.message, "Wasm responder refused the lookup");

    let codec_error = Lookup::query(&root, "invalid-output-from-wasm".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(codec_failure)) = codec_error
    else {
        panic!("expected the generated output codec failure");
    };
    assert_eq!(codec_failure.kind(), InvocationFailureKind::ReturnedError);
    assert_eq!(
        codec_failure.registration_id(),
        failure.registration_id(),
        "both failures correlate with the same Core listener occurrence"
    );
    let portable = codec_failure
        .portable_failure()
        .expect("generated Wasm codec identity crosses Core");
    assert_eq!(portable.code, "lookup/invalid-output");
    assert_eq!(portable.message, "output violates the generated schema");

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_listener_trap_retains_core_panic_classification() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let error = Lookup::query(&root, "trap-wasm-event-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the contained Wasm callback trap");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.registration_id().is_some());
    assert!(failure.portable_failure().is_none());
    assert!(
        failure
            .diagnostic()
            .contains("wasm trap: wasm `unreachable` instruction executed")
    );

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_query_reaches_wasm_component_listener_through_core_event_store() {
    let root = Context::new();
    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let observer = wasm.observer();
    let provider = root
        .spawn(consumer(wasm, "portable-event-provide"))
        .await
        .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-to-wasm").unwrap();
    let v8 = start_v8(domain.clone());
    let plugin = ForeignPlugin::new("fixture/portable-event-v8-to-wasm", v8.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_query_consumer(domain),
    )
    .unwrap();
    let caller = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    assert_eq!(
        v8.snapshot().last_trace(),
        Some(&json!({ "portableEvent": "v8:wasm" }))
    );

    caller.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    v8.release_owner_lease().await.unwrap();
    let terminal = v8.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_reclaims_an_in_flight_wasm_event_listener() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let provider = root
        .spawn(consumer_with_control(
            executor,
            "portable-event-provide",
            Some(control.clone()),
        ))
        .await
        .unwrap();

    let query_root = root.clone();
    let invocation =
        tokio::spawn(
            async move { Lookup::query(&query_root, "spin-wasm-event-provider".into()).await },
        );
    tokio::time::timeout(Duration::from_secs(2), async {
        while observer.resources().futures != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real Wasm Event callback becomes resident");

    assert!(control.current().unwrap().hard_interrupt().await);
    let result = tokio::time::timeout(Duration::from_secs(2), invocation)
        .await
        .expect("hard interrupt settles the Core-owned Event invocation")
        .unwrap();
    assert!(result.is_err());
    assert_eq!(provider.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(
        Lookup::query(&root, "after-interrupt".into())
            .await
            .unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_generated_contract_mismatch_preserves_core_refusal() {
    let root = Context::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let responder = root
        .spawn(PreparedPlugin::from_input(
            NativeResponder {
                calls: Some(calls.clone()),
                identity: None,
            },
            (),
        ))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query-mismatch"))
        .await
        .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.first(), Some(WasmValueNode::Text(text)) if text == "contract-mismatch:cordis.test.lookup")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    consumer.dispose().await.unwrap();
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}
}
