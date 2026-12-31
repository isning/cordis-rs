
cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_closes_generated_operation_state() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let operation_control = WasmGenerationControlPort::new();
    let operation_destination = root
        .spawn(wasm_plugin_with_control(
            executor.clone(),
            "portable-interrupt-operation-destination",
            "portable-capability-provider-retain",
            Some(operation_control.clone()),
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let provider_plugin = ForeignPlugin::new(
        "portable-interrupt-native-provider",
        Arc::new(CaptureExecutor(capture.clone())),
    );
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let provider_context = capture.0.lock().clone().unwrap();
    let snapshot_capture = Arc::new(ForeignContextCapture::default());
    let snapshot_plugin = ForeignPlugin::new(
        "portable-interrupt-capability-observer",
        Arc::new(CaptureExecutor(snapshot_capture.clone())),
    );
    let snapshot_input = Plugin::prepare(&snapshot_plugin, ()).unwrap();
    let snapshot_owner = root
        .spawn(PreparedPlugin::from_input(snapshot_plugin, snapshot_input))
        .await
        .unwrap();
    let snapshot_context = snapshot_capture.0.lock().clone().unwrap();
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
    let owner_transfer = owner.stage_call_transfer();
    let owner_receipt = owner_transfer.completion_receipt();
    let envelope =
        match PortableCallEnvelope::new(unit_core_packet()).attach_transfer(owner_transfer) {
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
    .expect("the generated destination retains the owner, borrow and operation");
    let operation_wait = tokio::spawn({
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
        while observer.resources().futures != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the generated operation await becomes pending");
    let active_operation = snapshot_context.portable_capability_snapshot().unwrap();
    assert_eq!(active_operation.operations, 1);
    assert_eq!(active_operation.resources, 2);
    let mut queued_probe = operation_control
        .arm_actor_invocation_probe()
        .expect("one exact-generation actor probe can be armed");
    let queued_service = snapshot_context.try_native::<EchoCarrier>().unwrap();
    let queued_wait = tokio::spawn({
        async move {
            queued_service
                .invoke_call(PortableCallEnvelope::new(unit_core_packet()))
                .await
        }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        queued_probe.wait_for(|state| *state == WasmActorInvocationObservation::Queued),
    )
    .await
    .expect("the second generated call enters the actor queue")
    .expect("the exact-generation actor probe remains live");
    assert!(!queued_wait.is_finished());
    let mut filled_calls = Vec::new();
    for _ in 0..31 {
        let mut probe = operation_control
            .arm_actor_invocation_probe()
            .expect("the bounded actor probe set admits one queue slot");
        let service = snapshot_context.try_native::<EchoCarrier>().unwrap();
        filled_calls.push(tokio::spawn(async move {
            service
                .invoke_call(PortableCallEnvelope::new(unit_core_packet()))
                .await
        }));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            probe.wait_for(|state| *state == WasmActorInvocationObservation::Queued),
        )
        .await
        .expect("each actor queue slot is filled deterministically")
        .expect("the generation-scoped queue probe remains live");
    }
    let mut blocked_probe = operation_control
        .arm_actor_invocation_probe()
        .expect("one final bounded probe observes the blocked sender");
    let blocked_service = snapshot_context.try_native::<EchoCarrier>().unwrap();
    let blocked_sender = tokio::spawn(async move {
        blocked_service
            .invoke_call(PortableCallEnvelope::new(unit_core_packet()))
            .await
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        blocked_probe.wait_for(|state| *state == WasmActorInvocationObservation::Sending),
    )
    .await
    .expect("the full actor queue leaves the final sender blocked")
    .expect("the blocked sender probe remains live");
    assert_eq!(
        *blocked_probe.borrow(),
        WasmActorInvocationObservation::Sending
    );
    assert!(!blocked_sender.is_finished());
    let lifecycle_harness =
        cordis_wasm_prototype::test_support::lifecycle_harness(&operation_control)
            .expect("the explicit test-support feature exposes one lifecycle harness");
    let drain_lease = lifecycle_harness
        .hold_actor_admission()
        .expect("the test harness holds one real actor admission");
    let interrupt_control = operation_control.current().unwrap();
    let interrupt_caller = tokio::spawn(async move { interrupt_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !lifecycle_harness.hard_interrupt_committed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("hard interrupt commits before caller cancellation");
    assert!(!interrupt_caller.is_finished());
    assert!(
        lifecycle_harness.pending_actor_calls() > 0,
        "caller cancellation happens while actor admission is still pending"
    );
    interrupt_caller.abort();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), interrupt_caller)
            .await
            .expect("cancelling the hard-interrupt waiter cannot hang"),
        Err(error) if error.is_cancelled()
    ));
    let terminal_waiter = operation_control.current().unwrap();
    drop(drain_lease);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            terminal_waiter.hard_interrupt(),
        )
        .await
        .expect("a second waiter observes the shared Core terminal outcome")
    );
    let operation_failure = tokio::time::timeout(std::time::Duration::from_secs(2), operation_wait)
        .await
        .expect("the interrupted operation caller is woken")
        .unwrap()
        .expect_err("hard interruption terminates the pending generated operation");
    let operation_diagnostic = format!("{operation_failure:?}");
    assert!(
        operation_diagnostic.contains("InvocationFailure")
            && operation_diagnostic.contains("wasm trap: interrupt"),
        "operation interruption keeps a structured terminal diagnostic: {operation_diagnostic}"
    );
    let queued_failure = tokio::time::timeout(std::time::Duration::from_secs(2), queued_wait)
        .await
        .expect("the interrupted queued caller is woken")
        .unwrap()
        .expect_err("hard interruption refuses the queued generated call");
    let (queued_error, queued_envelope) = queued_failure.into_parts();
    assert!(queued_envelope.is_none());
    let queued_diagnostic = format!("{queued_error:?}");
    assert!(
        queued_diagnostic.contains("ProviderPanicked")
            && queued_diagnostic.contains("Trap: wasm trap: interrupt"),
        "queued caller keeps the same Wasmtime interrupt: {queued_diagnostic}"
    );
    assert_eq!(
        *queued_probe.borrow(),
        WasmActorInvocationObservation::Queued
    );
    assert_eq!(
        *blocked_probe.borrow(),
        WasmActorInvocationObservation::Sending
    );
    let blocked_failure = tokio::time::timeout(std::time::Duration::from_secs(2), blocked_sender)
        .await
        .expect("hard interruption cancels the blocked actor send")
        .unwrap()
        .expect_err("the blocked sender retains the interrupt");
    let (blocked_error, blocked_envelope) = blocked_failure.into_parts();
    assert!(blocked_envelope.is_none());
    assert!(format!("{blocked_error:?}").contains("Trap: wasm trap: interrupt"));
    for filled in filled_calls {
        let failure = tokio::time::timeout(std::time::Duration::from_secs(2), filled)
            .await
            .expect("hard interruption drains every admitted actor call")
            .unwrap()
            .expect_err("queued generated calls retain the interrupt");
        let (error, envelope) = failure.into_parts();
        assert!(envelope.is_none());
        assert!(matches!(
            error,
            PortableServiceError::ProviderPanicked { .. }
                | PortableServiceError::StaleOccurrence { .. }
        ));
    }
    assert_eq!(
        operation_destination.state(),
        cordis_core::FiberState::Disposed
    );
    assert!(matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            observer.wait_operation_terminal_receipt(0),
        )
        .await
        .expect("hard interruption publishes the operation terminal barrier"),
        Some(Ok(()))
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), owner_receipt.wait())
        .await
        .expect("the transferred owner receipt cannot hang")
        .expect("the transferred owner retires at the same Core barrier");
    assert_eq!(
        snapshot_context.portable_capability_snapshot().unwrap(),
        cordis_core::__internal::PortableCapabilitySnapshot {
            resources: 1,
            ..Default::default()
        }
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), borrowed_owner.release())
        .await
        .expect("borrow-provider owner release cannot hang")
        .unwrap();
    assert_eq!(
        snapshot_context.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    provider.dispose().await.unwrap();
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    snapshot_owner.dispose().await.unwrap();
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_owner_panic_wakes_every_waiter() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let fiber = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-interrupt-owner-panic",
            "portable-capability-provider-retain",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let harness = cordis_wasm_prototype::test_support::lifecycle_harness(&control).unwrap();
    let drain_lease = harness.hold_actor_admission().unwrap();
    harness.arm_owner_panic();
    let first_control = control.current().unwrap();
    let second_control = first_control.clone();
    let first = tokio::spawn(async move { first_control.hard_interrupt().await });
    let second = tokio::spawn(async move { second_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !harness.hard_interrupt_committed() || harness.hard_interrupt_observers() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the Core owner commits and its coalesced waiter registers before drain");
    assert!(harness.pending_actor_calls() > 0);
    drop(drain_lease);

    let mut diagnostics = Vec::new();
    for waiter in [first, second] {
        let failure = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("owner panic wakes every hard-interrupt waiter")
            .expect_err("each waiter re-receives the owner panic");
        assert!(failure.is_panic());
        let payload = failure.into_panic();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&'static str>().copied())
            .unwrap_or("non-string panic")
            .to_owned();
        assert!(message.contains("injected hard-interrupt owner panic"));
        diagnostics.push(message);
    }
    assert!(
        diagnostics
            .iter()
            .any(|message| { message == "injected hard-interrupt owner panic" })
    );
    assert!(diagnostics.iter().any(|message| {
        message == "coalesced caller-driven owner failed: injected hard-interrupt owner panic"
    }));
    assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_owner_panic_reports_after_all_wasm_waiters_cancel() {
    let root = Context::new();
    let reports = Arc::new(BufferExporter::new(8, Level::Debug).unwrap());
    let _report_registration = root.add_exporter(reports.clone()).unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let fiber = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-interrupt-orphan-panic",
            "portable-capability-provider-retain",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let harness = cordis_wasm_prototype::test_support::lifecycle_harness(&control).unwrap();
    let drain_lease = harness.hold_actor_admission().unwrap();
    harness.arm_owner_panic();
    let canonical_control = control.current().unwrap();
    let observer_control = canonical_control.clone();
    let canonical = tokio::spawn(async move { canonical_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !harness.hard_interrupt_committed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let coalesced = tokio::spawn(async move { observer_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while harness.hard_interrupt_observers() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the coalesced Wasm waiter registers before cancellation");
    canonical.abort();
    coalesced.abort();
    assert!(canonical.await.unwrap_err().is_cancelled());
    assert!(coalesced.await.unwrap_err().is_cancelled());
    drop(drain_lease);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !reports.snapshot().iter().any(|record| {
            record
                .text()
                .contains("injected hard-interrupt owner panic")
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Core reports the orphaned real-Wasm owner panic");
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_closes_generated_zero_credit_stream_state() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let snapshot_capture = Arc::new(ForeignContextCapture::default());
    let snapshot_plugin = ForeignPlugin::new(
        "portable-interrupt-stream-observer",
        Arc::new(CaptureExecutor(snapshot_capture.clone())),
    );
    let snapshot_input = Plugin::prepare(&snapshot_plugin, ()).unwrap();
    let snapshot_owner = root
        .spawn(PreparedPlugin::from_input(snapshot_plugin, snapshot_input))
        .await
        .unwrap();
    let snapshot_context = snapshot_capture.0.lock().clone().unwrap();
    let stream_control = WasmGenerationControlPort::new();
    let flow_destination = root
        .spawn(wasm_plugin_with_control(
            executor.clone(),
            "portable-interrupt-stream-destination",
            "portable-stream-destination-flow",
            Some(stream_control.clone()),
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-interrupt-stream-query",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-interrupt-stream-source",
            "portable-stream-source",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-interrupt-stream-origin",
            "portable-stream-origin",
        ))
        .await
        .unwrap();
    let blocked_send = tokio::spawn({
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
        loop {
            let snapshot = snapshot_context.portable_capability_snapshot().unwrap();
            if snapshot.waiting_senders == 1 && observer.resources().futures == 1 {
                assert_eq!(snapshot.resources, 1);
                assert_eq!(snapshot.streams, 2);
                assert_eq!(snapshot.stream_items, 0);
                assert_eq!(snapshot.stream_credits, 0);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the generated sender waits at zero credit");
    assert!(!blocked_send.is_finished());
    assert!(observer.resources().resources > 0);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stream_control.current().unwrap().hard_interrupt(),
        )
        .await
        .expect("stream hard interruption reaches the Core terminal barrier")
    );
    let stream_failure = tokio::time::timeout(std::time::Duration::from_secs(2), blocked_send)
        .await
        .expect("the interrupted zero-credit sender is woken")
        .unwrap()
        .expect_err("hard interruption wakes the zero-credit sender");
    let stream_diagnostic = format!("{stream_failure:?}");
    assert!(
        stream_diagnostic.contains("InvocationFailure")
            && stream_diagnostic.contains("wasm trap: interrupt"),
        "stream interruption keeps a structured terminal diagnostic: {stream_diagnostic}"
    );
    assert_eq!(flow_destination.state(), cordis_core::FiberState::Disposed);
    let interrupted_stream = snapshot_context.portable_capability_snapshot().unwrap();
    assert_eq!(interrupted_stream.resources, 1);
    // The interrupted Store owned the flow sender. Only the query Store's
    // stream may remain live after that exact generation retires.
    assert_eq!(interrupted_stream.streams, 1);
    assert_eq!(interrupted_stream.stream_items, 0);
    assert_eq!(interrupted_stream.stream_credits, 0);
    assert_eq!(interrupted_stream.waiting_senders, 0);
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    origin.dispose().await.unwrap();
    source.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    snapshot_owner.dispose().await.unwrap();
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn store_drain_keeps_the_owner_accounted_until_blocked_cleanup_finishes() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let source_control = WasmGenerationControlPort::new();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-drain-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-capability-drain-source",
            "portable-capability-cleanup-spin",
            Some(source_control.clone()),
        ))
        .await
        .unwrap();

    root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .expect("the owner moves into the destination Store");

    let dispose = tokio::spawn(async move { destination.dispose().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observer.resources().futures == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the production cleanup callback becomes blocked");
    assert!(
        observer.resources().resources > 0,
        "the Store resource ledger must remain nonzero while Core cleanup is blocked"
    );
    assert!(
        !observer
            .trace()
            .iter()
            .any(|entry| entry.starts_with("capability-owner-retire:")),
        "the generated owner ledger must remain live until cleanup completes"
    );

    assert!(source_control.current().unwrap().hard_interrupt().await);
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), dispose)
        .await
        .expect("interrupting the cleanup provider unblocks Store drain")
        .unwrap();
    result.expect("hard-interrupted provider teardown is an owned terminal outcome");
    assert!(
        observer
            .trace()
            .iter()
            .any(|entry| entry.starts_with("capability-owner-retire:")),
        "owner retirement must publish after cleanup completion"
    );
    assert_eq!(source.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_cleanup_error_reaches_the_core_terminal_receipt() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let source_control = WasmGenerationControlPort::new();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-cleanup-error-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let terminal_receipt = source_control
        .arm_capability_terminal_receipt(9, 0)
        .expect("one exact generated owner receipt handoff is armed");
    let source = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-capability-cleanup-error-source",
            "portable-capability-cleanup-error",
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
        .expect_err("the generated cleanup returns its domain failure");
    let PortableCapabilityError::Cleanup { failure } = error else {
        panic!("expected the Core cleanup classification, got {error:?}");
    };
    assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
    assert_eq!(
        failure.diagnostic(),
        "capability/cleanup-refused: requested generated cleanup failure"
    );
    assert_eq!(destination.state(), FiberState::Disposed);
    assert_eq!(source.state(), FiberState::Active);

    source.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}
