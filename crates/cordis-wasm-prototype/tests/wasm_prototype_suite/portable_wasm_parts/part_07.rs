
cordis_test! {
    timeout_ms = 60_000,
    async fn real_wasm_operation_cancellation_and_provider_teardown_share_one_terminal_outcome() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-operation-race-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let provider_plugin = ForeignPlugin::new(
        "portable-operation-native-provider",
        Arc::new(CaptureExecutor(capture.clone())),
    );
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let provider_context = capture.0.lock().clone().unwrap();
    let cleanup_reached = Arc::new(AtomicBool::new(false));
    let cleanup_release = Arc::new((Mutex::new(false), Condvar::new()));
    let cleanup_guard = CleanupReleaseGuard(cleanup_release.clone());
    let owner = provider_context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>({
            let cleanup_reached = cleanup_reached.clone();
            let cleanup_release = cleanup_release.clone();
            move |_request| BlockingEndpointFuture {
                reached: cleanup_reached.clone(),
                release: cleanup_release.clone(),
            }
        })
        .unwrap();
    let borrowed_owner = provider_context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(
            |request| async move { Ok(request) },
        )
        .unwrap();
    let service = provider_context.try_native::<EchoCarrier>().unwrap();
    let envelope = match PortableCallEnvelope::new(unit_core_packet())
        .attach_transfer(owner.stage_call_transfer())
    {
        Ok(value) => value,
        Err(_) => panic!("unique owner transfer must attach"),
    };
    let envelope = match envelope.attach_borrow(borrowed_owner.stage_call_borrow()) {
        Ok(value) => value,
        Err(_) => panic!("unique borrow must attach"),
    };
    assert!(service.invoke_call(envelope).await.is_ok());
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let blocked = tokio::spawn({
        let root = root.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                unit_packet(),
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observer.operation_terminal_receipt_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the native endpoint is retained as one real generated Wasm operation");
    let mut terminal_receipt = tokio::spawn({
        let observer = observer.clone();
        async move { observer.wait_operation_terminal_receipt(0).await }
    });
    let mut provider_dispose = tokio::spawn(async move { provider.dispose().await });
    let mut destination_dispose = tokio::spawn(async move { destination.dispose().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !cleanup_reached.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider cancellation reaches the exact operation future drop");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut terminal_receipt)
            .await
            .is_err(),
        "the receipt must remain pending while exact operation cleanup is blocked"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut provider_dispose)
            .await
            .is_err(),
        "provider disposal must remain behind the same cleanup barrier"
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            &mut destination_dispose
        )
        .await
        .is_err(),
        "consumer disposal must remain behind the same cleanup barrier"
    );
    drop(cleanup_guard);
    let (provider_result, destination_result, receipt, blocked_result) =
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(
                provider_dispose,
                destination_dispose,
                terminal_receipt,
                blocked
            )
        })
        .await
        .expect("all participants settle after exact operation cleanup is released");
    provider_result.unwrap().unwrap();
    destination_result.unwrap().unwrap();
    assert!(matches!(receipt.unwrap(), Some(Ok(()))));
    let failure = blocked_result
        .unwrap()
        .expect_err("terminal race cancels the operation");
    let diagnostic = format!("{failure:?}");
    assert!(
        diagnostic.contains("capability/await")
            && diagnostic.contains("Error::StaleOccurrence")
            && diagnostic.contains("the portable capability occurrence is stale"),
        "the losing generated operation keeps a structured Core terminal identity: {diagnostic}"
    );
    assert_eq!(
        observer
            .trace()
            .iter()
            .filter(|entry| entry.starts_with("capability-operation-terminal-retire:"))
            .count(),
        1,
        "one Store-owned terminal task retires the generated operation: {:?}",
        observer.trace()
    );
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn provider_restart_stales_retained_wasm_capability_representations_without_rebinding() {
    retired_provider_stales_retained_wasm_capabilities(true).await;
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn provider_disposal_stales_retained_wasm_capability_representations() {
    retired_provider_stales_retained_wasm_capabilities(false).await;
}
}

async fn retired_provider_stales_retained_wasm_capabilities(restart: bool) {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-restart-destination",
            "portable-capability-provider-retain",
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let provider_plugin = ForeignPlugin::new(
        "portable-restart-native-provider",
        Arc::new(CaptureExecutor(capture.clone())),
    );
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let provider_context = capture.0.lock().clone().unwrap();
    let pending = Arc::new(tokio::sync::Notify::new());
    let owner = provider_context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>({
            let pending = pending.clone();
            move |_request| {
                let pending = pending.clone();
                async move {
                    pending.notified().await;
                    Ok(unit_core_packet())
                }
            }
        })
        .unwrap();
    let borrowed_owner = provider_context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(
            |request| async move { Ok(request) },
        )
        .unwrap();
    let service = provider_context.try_native::<EchoCarrier>().unwrap();
    let envelope = match PortableCallEnvelope::new(unit_core_packet())
        .attach_transfer(owner.stage_call_transfer())
    {
        Ok(value) => value,
        Err(_) => panic!("unique owner transfer must attach"),
    };
    let envelope = match envelope.attach_borrow(borrowed_owner.stage_call_borrow()) {
        Ok(value) => value,
        Err(_) => panic!("unique borrow must attach"),
    };
    assert!(service.invoke_call(envelope).await.is_ok());
    root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
        Routing::Unscoped,
        unit_packet(),
        |packet| async move { Ok(packet) },
    )
    .await
    .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observer.operation_terminal_receipt_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("destination retains one pending operation from the native provider");
    if restart {
        provider.restart().await.unwrap();
    } else {
        provider.dispose().await.unwrap();
    }
    let operation_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("retained old-generation operation must be stale");
    let operation_diagnostic = format!("{operation_failure:?}");
    assert!(
        operation_diagnostic.contains("capability/retained-operation")
            && operation_diagnostic.contains("Error::StaleOccurrence")
            && operation_diagnostic.contains("the portable capability occurrence is stale"),
        "old operation retains the exact Core stale identity: {operation_diagnostic}"
    );
    let reference_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("retained old-generation reference must not rebind");
    let reference_diagnostic = format!("{reference_failure:?}");
    assert!(
        reference_diagnostic.contains("capability/retained-reference")
            && reference_diagnostic.contains("Error::StaleOccurrence")
            && reference_diagnostic.contains("the portable capability occurrence is stale"),
        "old reference retains the exact Core stale identity: {reference_diagnostic}"
    );
    let owner_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("retained old-generation owner/reference must not rebind");
    let owner_diagnostic = format!("{owner_failure:?}");
    assert!(
        owner_diagnostic.contains("capability/borrow")
            && owner_diagnostic.contains("StaleOccurrence"),
        "old owner remains tied to the original occurrence: {owner_diagnostic}"
    );

    if restart {
        let replacement_context = capture.0.lock().clone().unwrap();
        let replacement_owner = replacement_context
            .issue_native_capability::<GeneratedCapabilityOwner, _, _>(|request| async move {
                Ok(request)
            })
            .unwrap();
        let replacement_borrow = replacement_context
            .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(|request| async move {
                Ok(request)
            })
            .unwrap();
        let replacement_service = replacement_context.try_native::<EchoCarrier>().unwrap();
        let replacement = match PortableCallEnvelope::new(unit_core_packet())
            .attach_transfer(replacement_owner.stage_call_transfer())
        {
            Ok(value) => value,
            Err(_) => panic!("replacement owner transfer must attach"),
        };
        let replacement = match replacement.attach_borrow(replacement_borrow.stage_call_borrow()) {
            Ok(value) => value,
            Err(_) => panic!("replacement borrow must attach"),
        };
        assert!(replacement_service.invoke_call(replacement).await.is_ok());
        root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect("replacement owner starts a new exact-generation operation");
        root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect("replacement operation completes through the new provider occurrence");
        provider.dispose().await.unwrap();
    }

    destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

cordis_test! {
    timeout_ms = 60_000,
    async fn provider_restart_stales_retained_wasm_stream_halves_without_rebinding() {
    retired_provider_stales_retained_wasm_stream_halves(true).await;
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn provider_disposal_stales_retained_wasm_stream_halves() {
    retired_provider_stales_retained_wasm_stream_halves(false).await;
}
}

async fn retired_provider_stales_retained_wasm_stream_halves(restart: bool) {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let flow_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-restart-flow",
            "portable-stream-destination-flow-retain",
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-restart-query",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-restart-source",
            "portable-stream-source-retain",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-stream-restart-origin",
            "portable-stream-origin",
        ))
        .await
        .unwrap();
    let control = root.try_native::<StreamControl>().unwrap();

    if restart {
        origin.restart().await.unwrap();
    } else {
        origin.dispose().await.unwrap();
    }
    let sender_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            wasm_text_packet("old-sender"),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("old sender must remain tied to the original provider occurrence");
    let sender_diagnostic = format!("{sender_failure:?}");
    assert!(
        sender_diagnostic.contains("stream/send") && sender_diagnostic.contains("StaleOccurrence"),
        "old sender retains structured stale identity: {sender_diagnostic}"
    );
    let receiver_failure = control
        .invoke(text_packet("old-receiver"))
        .await
        .expect_err("old receiver must not bind to the replacement occurrence");
    assert!(matches!(
        receiver_failure,
        NativePortableCallError::Core(PortableServiceError::Provider(PortableServiceFailure { code, message, .. }))
            if code == "stream/grant" && message.contains("StaleOccurrence")
    ));

    if restart {
        origin.dispose().await.unwrap();
    }
    source.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    flow_destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
