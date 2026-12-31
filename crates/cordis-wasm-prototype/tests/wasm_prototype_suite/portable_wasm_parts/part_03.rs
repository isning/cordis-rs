
cordis_test! {
    timeout_ms = 60_000,
    async fn generated_capability_adapters_complete_all_nine_provider_consumer_cells() {
    let root = Context::new();
    let mut ordinal = 0;
    for source_language in MatrixLanguage::ALL {
        for destination_language in MatrixLanguage::ALL {
            ordinal += 1;
            let cell = root.with_child_scope();
            let retained = Arc::new(NativeMatrixRetained::default());
            let mut provider_v8 = None;
            let mut source_v8 = None;
            let mut stream_controller_v8 = None;
            let mut provider_wasm = None;
            let mut source_wasm = None;
            let mut stream_controller = None;
            let source_capture = Arc::new(ForeignContextCapture::default());

            let provider = match destination_language {
                MatrixLanguage::Rust => cell
                    .spawn(native_matrix_provider(Arc::clone(&retained)))
                    .await
                    .unwrap(),
                MatrixLanguage::V8 => {
                    let domain = V8CompatibilityDomainId::new(format!(
                        "capability-matrix/{ordinal}/provider"
                    ))
                    .unwrap();
                    let executor = start_v8(domain.clone());
                    let fiber = cell
                        .spawn(matrix_v8(
                            &executor,
                            "capability-matrix-v8-provider",
                            V8GuestConfig::portable_capability_matrix_provider(domain),
                        ))
                        .await
                        .unwrap();
                    provider_v8 = Some(executor);
                    fiber
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    let fiber = cell
                        .spawn(wasm_plugin(
                            Arc::clone(&executor),
                            "capability-matrix-wasm-provider",
                            "portable-capability-matrix-stream-destination",
                        ))
                        .await
                        .unwrap();
                    provider_wasm = Some(executor);
                    fiber
                }
            };

            let source = match source_language {
                MatrixLanguage::Rust => {
                    let plugin = ForeignPlugin::new(
                        "capability-matrix-native-source",
                        Arc::new(CaptureExecutor(Arc::clone(&source_capture))),
                    );
                    let input = Plugin::prepare(&plugin, ()).unwrap();
                    let fiber = cell
                        .spawn(PreparedPlugin::from_input(plugin, input))
                        .await
                        .unwrap();
                    let context = source_capture.0.lock().clone().unwrap();
                    invoke_native_matrix_source(
                        &context,
                        destination_language == MatrixLanguage::Wasm,
                        "standalone-native-source",
                        Arc::new(Mutex::new(Vec::new())),
                    )
                    .await;
                    fiber
                }
                MatrixLanguage::V8 => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("capability-matrix/{ordinal}/source"))
                            .unwrap();
                    let executor = start_v8(domain.clone());
                    let fiber = if destination_language == MatrixLanguage::Wasm {
                        let controller_domain = V8CompatibilityDomainId::new(format!(
                            "capability-matrix/{ordinal}/stream-controller"
                        ))
                        .unwrap();
                        let controller_executor = start_v8(controller_domain.clone());
                        stream_controller = Some(
                            cell.spawn(matrix_v8(
                                &controller_executor,
                                "capability-matrix-v8-stream-controller",
                                V8GuestConfig::portable_capability_matrix_stream_controller(
                                    controller_domain,
                                ),
                            ))
                            .await
                            .unwrap(),
                        );
                        stream_controller_v8 = Some(controller_executor);
                        cell.spawn(matrix_v8(
                            &executor,
                            "capability-matrix-v8-stream-bootstrap",
                            V8GuestConfig::portable_capability_matrix_stream_bootstrap(
                                domain,
                                "standalone-v8-stream-source",
                            ),
                        ))
                        .await
                        .unwrap()
                    } else {
                        cell.spawn(matrix_v8(
                            &executor,
                            "capability-matrix-v8-source",
                            V8GuestConfig::portable_capability_matrix_source(
                                domain,
                                "standalone-v8-source",
                            ),
                        ))
                        .await
                        .unwrap()
                    };
                    source_v8 = Some(executor);
                    fiber
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    let fiber = if destination_language == MatrixLanguage::Wasm {
                        stream_controller = Some(
                            cell.spawn(wasm_plugin(
                                Arc::clone(&executor),
                                "capability-matrix-wasm-stream-controller",
                                "portable-capability-matrix-stream-controller",
                            ))
                            .await
                            .unwrap(),
                        );
                        cell.spawn(wasm_plugin(
                            Arc::clone(&executor),
                            "capability-matrix-wasm-stream-bootstrap",
                            "portable-capability-matrix-stream-bootstrap",
                        ))
                        .await
                        .unwrap()
                    } else {
                        let fiber = cell
                            .spawn(wasm_plugin(
                                Arc::clone(&executor),
                                "capability-matrix-wasm-source",
                                "portable-capability-consume",
                            ))
                            .await
                            .unwrap();
                        let outcome = cell
                            .query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
                            .await
                            .unwrap();
                        assert!(matches!(outcome, QueryOutcome::Answer(_)));
                        fiber
                    };
                    source_wasm = Some(executor);
                    fiber
                }
            };

            match destination_language {
                MatrixLanguage::Rust | MatrixLanguage::V8 => {
                    let request_text = if source_language == MatrixLanguage::Wasm
                        && destination_language == MatrixLanguage::Rust
                    {
                        "trigger-double"
                    } else {
                        "trigger"
                    };
                    let response = cell
                        .try_native::<CapabilityTrigger>()
                        .unwrap()
                        .invoke(GeneratedEchoRequest {
                            text: request_text.into(),
                            suffix: vec![3, 2, 1],
                        })
                        .await
                        .unwrap();
                    let marker = match destination_language {
                        MatrixLanguage::Rust => "stream:native-provider:true",
                        MatrixLanguage::V8 => "stream:v8-provider:true",
                        MatrixLanguage::Wasm => unreachable!(),
                    };
                    assert_eq!(response.text, format!("{request_text}:{marker}"));
                    assert_eq!(response.bytes, vec![3, 2, 1]);
                    if source_language == MatrixLanguage::Wasm
                        && destination_language == MatrixLanguage::Rust
                    {
                        let ledger = cell.try_native::<GeneratedCallbackLedger>().unwrap();
                        let complete = ledger
                            .invoke(GeneratedCallbackLedgerRequest {
                                source_identity: "portable-capability-consume".into(),
                            })
                            .await
                            .unwrap();
                        assert_eq!(complete.entries.len(), 2);
                        assert!(
                            validate_single_matrix_callback_entry(
                                &complete.entries,
                                &complete.entries[0],
                            )
                            .is_err()
                        );
                        assert!(
                            ledger
                                .invoke(GeneratedCallbackLedgerRequest {
                                    source_identity: "wrong-cell".into(),
                                })
                                .await
                                .is_err()
                        );
                    }
                }
                MatrixLanguage::Wasm => {
                    let marker = match source_language {
                        MatrixLanguage::Rust => "stream:rust-source",
                        MatrixLanguage::V8 => "stream:v8-source",
                        MatrixLanguage::Wasm => "stream:wasm-source",
                    };
                    exercise_generated_wasm_stream(&cell, marker).await;
                }
            }

            source.dispose().await.unwrap();
            if let Some(controller) = stream_controller {
                controller.dispose().await.unwrap();
            }
            provider.dispose().await.unwrap();
            if let Some(executor) = source_v8 {
                executor.release_owner_lease().await.unwrap();
                assert_matrix_v8_zero(&executor);
            }
            if let Some(executor) = stream_controller_v8 {
                executor.release_owner_lease().await.unwrap();
                assert_matrix_v8_zero(&executor);
            }
            if let Some(executor) = provider_v8 {
                executor.release_owner_lease().await.unwrap();
                assert_matrix_v8_zero(&executor);
            }
            for executor in source_wasm.iter().chain(provider_wasm.iter()) {
                assert_eq!(
                    executor.observer().resources(),
                    WasmResourceSnapshot::default()
                );
            }
            assert!(retained.claims.lock().is_none());
            assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        }
    }
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_stream_waiting_sender_joins_provider_disposal() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-cancel-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-cancel-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-cancel-bootstrap",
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
                text: "stream:cancelled".into(),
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
    provider.dispose().await.unwrap();
    let blocked_sender_error = sending.await.unwrap().unwrap_err();
    let (blocked_kind, blocked_code, blocked_message) = call_error(blocked_sender_error);
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );

    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    for executor in [&bootstrap_executor, &controller_executor] {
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
            "case": "provider-disposal",
            "error": {"kind": blocked_kind, "code": blocked_code, "message": blocked_message},
            "stage": "postcommit-provider-disposal",
            "terminalOutcome": "provider-disposed-and-sender-joined",
            "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
            "rootOnly": root.runtime_snapshot().fibers().len() == 1,
        }))
        .unwrap()
    );
}
}

async fn run_harness_stream_shutdown(pending_receive: bool) {
    let root = Context::new();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());

    let mut builder = LoadPlanBuilder::new();
    let mut provider_entry = PluginEntry::new(Value::Null);
    provider_entry.key = Some("t131-provider".into());
    let provider_id = builder.add_plugin(None, provider_entry).unwrap();
    let mut controller_entry = PluginEntry::new(Value::Null);
    controller_entry.key = Some("t131-controller".into());
    controller_entry.inject.push(InjectEntry::Required(
        GeneratedEcho::service_name().as_str().into(),
    ));
    let controller_id = builder
        .add_plugin(Some(&provider_id), controller_entry)
        .unwrap();
    let mut bootstrap_entry = PluginEntry::new(Value::Null);
    bootstrap_entry.key = Some("t131-bootstrap".into());
    bootstrap_entry.inject.push(InjectEntry::Required(
        GeneratedStreamControl::service_name().as_str().into(),
    ));
    builder
        .add_plugin(Some(&controller_id), bootstrap_entry)
        .unwrap();

    let provider_for_resolver = Arc::clone(&provider_executor);
    let controller_for_resolver = Arc::clone(&controller_executor);
    let bootstrap_for_resolver = Arc::clone(&bootstrap_executor);
    let resolver = move |request: PluginRequest<'_>| {
        Ok::<_, Infallible>(Some(match request.resolve_key() {
            "t131-provider" => wasm_plugin(
                Arc::clone(&provider_for_resolver),
                "t131-provider",
                "portable-capability-matrix-stream-destination",
            ),
            "t131-controller" => wasm_plugin(
                Arc::clone(&controller_for_resolver),
                "t131-controller",
                "portable-capability-matrix-stream-controller",
            ),
            "t131-bootstrap" => wasm_plugin(
                Arc::clone(&bootstrap_for_resolver),
                "t131-bootstrap",
                "portable-capability-matrix-stream-bootstrap",
            ),
            _ => unreachable!(),
        }))
    };
    let outcome = builder.finish().unwrap().load(&root, &resolver).await;
    assert!(outcome.is_ok());

    let snapshot = capture_foreign_context(&root).unwrap();
    let sending_context = root.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:harness-shutdown".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before its zero-credit checkpoint: {result:?}");
        }
    }
    let controlling = if pending_receive {
        let control_context = root.clone();
        let mut controlling = tokio::spawn(async move {
            control_context
                .try_native::<GeneratedStreamControl>()
                .unwrap()
                .invoke(GeneratedEchoRequest {
                    text: "receive-without-grant".into(),
                    suffix: vec![3, 2, 1],
                })
                .await
        });
        tokio::select! {
            checkpoint = snapshot.wait_for_portable_stream_waiters(1, 1) => {
                checkpoint.unwrap();
            }
            result = &mut controlling => {
                panic!("source control completed before its receive checkpoint: {result:?}");
            }
        }
        Some(controlling)
    } else {
        None
    };

    let receipt = outcome.shutdown().await;
    assert_eq!(receipt.members.len(), 3);
    assert!(receipt.domains.is_empty());
    assert!(
        receipt.members.iter().all(|member| {
            member.final_state == FiberState::Disposed && member.cleanup.is_empty()
        })
    );
    assert!(sending.await.unwrap().is_err());
    let consumer_cancelled = if pending_receive {
        let error = controlling.unwrap().await.unwrap().unwrap_err();
        let cancelled = call_error(error);
        assert_eq!(cancelled.0, "provider");
        assert_eq!(cancelled.1, "capability/matrix-stream-receive");
        assert_eq!(
            cancelled.2,
            r#"Error::StaleGeneration("the current Context generation is closed")"#
        );
        Some(cancelled)
    } else {
        None
    };
    for executor in [
        &provider_executor,
        &controller_executor,
        &bootstrap_executor,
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
    assert_eq!(root.runtime_snapshot().fibers().len(), 2);
    let healthy_response = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("healthy"))
        .await
        .unwrap();
    assert_eq!(healthy_response, text_packet("healthy"));
    healthy.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    if pending_receive {
        println!(
            "T099_LIFECYCLE={}",
            serde_json::to_string(&json!({
                "case": "harness-consumer-cancel",
                "error": consumer_cancelled.as_ref().map(|(kind, code, message)| json!({"kind": kind, "code": code, "message": message})),
                "stage": "postcommit-harness-shutdown",
                "terminalOutcome": "consumer-receive-cancelled-and-members-joined",
                "memberCount": receipt.members.len(),
                "healthyPeer": healthy_response == text_packet("healthy"),
                "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
                "rootOnly": root.runtime_snapshot().fibers().len() == 1,
            }))
            .unwrap()
        );
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn harness_shutdown_joins_zero_credit_sender() {
    run_harness_stream_shutdown(false).await;
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint() {
    run_harness_stream_shutdown(true).await;
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer() {
    let root = Context::new();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let control = WasmGenerationControlPort::new();
    let provider = cell
        .spawn(wasm_plugin_with_control(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-interrupt-provider",
            "portable-capability-matrix-stream-destination",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-interrupt-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-interrupt-bootstrap",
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
                text: "stream:interrupted".into(),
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
    assert!(control.current().unwrap().hard_interrupt().await);
    let blocked_sender_error = sending.await.unwrap().unwrap_err();
    let (blocked_kind, blocked_code, blocked_message) = call_error(blocked_sender_error);
    assert_eq!(provider.state(), FiberState::Disposed);
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    healthy.dispose().await.unwrap();
    for executor in [&bootstrap_executor, &controller_executor] {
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
            "case": "hard-interrupt-peer",
            "error": {
                "kind": blocked_kind,
                "code": blocked_code,
                "message": blocked_message,
            },
            "stage": "postcommit-provider-hard-interrupt",
            "terminalOutcome": "provider-hard-interrupted-and-sender-joined",
            "healthyPeer": peer == text_packet("peer"),
            "providerState": format!("{:?}", provider.state()),
            "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
            "rootOnly": root.runtime_snapshot().fibers().len() == 1,
        }))
        .unwrap()
    );
}
}
