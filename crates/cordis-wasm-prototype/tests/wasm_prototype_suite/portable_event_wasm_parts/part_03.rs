
cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_query_preserves_generated_listener_failure_identity() {
    let root = Context::new();
    let identity = Arc::new(Mutex::new(None));
    let responder = root
        .spawn(PreparedPlugin::from_input(
            NativeResponder {
                calls: None,
                identity: Some(identity.clone()),
            },
            (),
        ))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query-domain"))
        .await
        .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    let nodes = &output.0.nodes;
    let fields = match nodes.first() {
        Some(WasmValueNode::Fields(fields)) => fields,
        value => panic!("missing structured Wasm failure output: {value:?}"),
    };
    let field = |name: &str| {
        let (_, index) = fields
            .iter()
            .find(|(field, _)| field == name)
            .unwrap_or_else(|| panic!("missing Wasm failure field {name}"));
        nodes
            .get(*index as usize)
            .unwrap_or_else(|| panic!("invalid Wasm failure field {name}"))
    };
    assert!(matches!(field("kind"), WasmValueNode::Text(value) if value == "returned-error"));
    assert!(
        matches!(field("code"), WasmValueNode::Text(value) if value == "lookup/native-refused")
    );
    assert!(
        matches!(field("message"), WasmValueNode::Text(value) if value == "native responder refused the lookup")
    );
    assert!(
        matches!(field("diagnostic"), WasmValueNode::Text(value) if value == "lookup/native-refused: native responder refused the lookup")
    );
    let receipt = match field("receipt") {
        WasmValueNode::Unsigned(value) => u32::try_from(*value).unwrap(),
        value => panic!("bad Wasm failure receipt {value:?}"),
    };
    let expected = identity.lock().clone().expect("native listener identity");
    assert_eq!(observer.invocation_receipt(receipt), Some(expected.clone()));
    assert_eq!(observer.invocation_receipts(), vec![expected]);

    consumer.dispose().await.unwrap();
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_generated_codec_rejects_forbidden_output_with_exact_identity() {
    let root = Context::new();
    let responder = root.spawn(invalid_output_responder()).await.unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query-invalid-output"))
        .await
        .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.first(), Some(WasmValueNode::Text(text)) if text == "codec:lookup/invalid-output:output violates the generated schema")
    );

    consumer.dispose().await.unwrap();
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelling_wasm_query_releases_event_work_and_store_generation() {
    let root = Context::new();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let plugin = PendingResponder {
        entered: entered.clone(),
        cancelled: cancelled.clone(),
    };
    let input = plugin.prepare(()).unwrap();
    let responder = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let prepared = consumer(executor, "portable-event-query");
    let mut task = tokio::spawn({
        let root = root.clone();
        async move { root.spawn(prepared).await }
    });

    tokio::select! {
        ready = tokio::time::timeout(Duration::from_secs(5), entered.notified()) => {
            ready.expect("Wasm query reaches the Core-owned responder");
        }
        finished = &mut task => {
            panic!("Wasm query activation finished before responder admission: {finished:?}");
        }
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cancelled.load(Ordering::SeqCst) || observer.live_stores() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("query cancellation drops listener work and the Wasm Store");

    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    tokio::time::timeout(Duration::from_secs(2), async {
        while root.runtime_snapshot().fibers().len() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled consumer is removed from the Registry");
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_observer_and_mapper_follow_the_provider_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    for (command, mapper) in [
        ("portable-event-observer", false),
        ("portable-event-mapper", true),
    ] {
        let provider = root
            .spawn(consumer(executor.clone(), command))
            .await
            .unwrap();
        let original = observer.event_registrations();
        assert_eq!(original.len(), 1);
        for restart in [false, true] {
            if restart {
                provider.restart().await.unwrap();
            }
            let registrations = observer.event_registrations();
            assert_eq!(registrations.len(), 1);
            if restart {
                assert_ne!(original, registrations);
            }
            if mapper {
                assert_eq!(
                    Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
                        .await
                        .unwrap(),
                    "value:wasm-mapped"
                );
            } else {
                assert_eq!(
                    Lookup::query(&root, "value".into()).await.unwrap(),
                    QueryOutcome::Miss
                );
                let Err(NativePortableEventError::Dispatch(DispatchError::Invocation(failure))) =
                    Lookup::query(&root, "observe-error".into()).await
                else {
                    panic!("guest Observer must run in query");
                };
                assert_eq!(
                    failure.portable_failure().unwrap().code,
                    "lookup/wasm-observed"
                );
                assert_eq!(failure.registration_id(), Some(&registrations[0]));
            }
        }
        provider.dispose().await.unwrap();
        assert_eq!(
            Lookup::query(&root, "observe-error".into()).await.unwrap(),
            QueryOutcome::Miss
        );
        if mapper {
            assert_eq!(
                Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
                    .await
                    .unwrap(),
                "value"
            );
        }

        assert!(observer.event_registrations().is_empty());
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}
