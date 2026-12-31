
pub(crate) async fn arm_capability_shutdown(
    cells: &[MatrixCell],
    catalog: &PreparedTargetCatalog,
    outcome: &cordis_loader::outcome::LoadOutcome,
) -> PendingCapabilityShutdown {
    let cell = cells
        .iter()
        .find(|cell| {
            cell.source == MatrixLanguage::Rust && cell.destination == MatrixLanguage::Wasm
        })
        .unwrap();
    let context = cell
        .source_target
        .lock()
        .as_ref()
        .unwrap()
        .context
        .clone();
    let snapshot = capture_foreign_context(&context).unwrap();
    let name = GeneratedEcho::service_name();
    let contract = GeneratedEcho::contract();
    let reference = snapshot.try_portable(&name, &contract).unwrap();
    assert_eq!(reference.contract(), &contract);
    let publication = reference.publication_id();
    let cordis_loader::outcome::EntryOutcome::Spawned {
        fiber_handle,
        resolve_key,
        ..
    } = outcome.entry(&cell.provider_id).unwrap()
    else {
        panic!("missing D7 Wasm provider");
    };
    let binding = catalog.binding(resolve_key).unwrap();
    assert_eq!(
        binding.identity(),
        &matrix_identity(resolve_key, MatrixLanguage::Wasm)
    );
    let fiber = fiber_handle.id();
    let (generation, domain) = fiber_handle.harness_identity();
    assert!(
        domain.is_none(),
        "the Wasm provider owns a generation-local Store"
    );
    let runtime = context.runtime_snapshot();
    let slot = runtime
        .services()
        .iter()
        .find(|slot| slot.id() == &publication)
        .unwrap();
    assert!(slot.visible());
    assert_eq!(slot.provider(), &fiber);
    assert_eq!(slot.service(), name.as_str());
    let observer = cell.provider_wasm.as_ref().unwrap().observer();
    let _ = observer.take_stream_send_probe();
    let request = GeneratedEcho::encode_request(GeneratedEchoRequest {
        text: "stream:d7-shutdown".into(),
        suffix: vec![7, 8, 9],
    })
    .unwrap();
    let mut sending = tokio::spawn(async move { reference.invoke(request).await.map(drop) });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            let checkpoint = checkpoint.unwrap();
            assert_eq!(checkpoint.waiting_senders, 1);
            assert_eq!(checkpoint.stream_credits, 0);
            assert_eq!(checkpoint.stream_items, 0);
        }
        result = &mut sending => {
            panic!("D7 sender completed before its shutdown checkpoint: {result:?}");
        }
    }
    assert_eq!(
        cell.provider_wasm
            .as_ref()
            .unwrap()
            .observer()
            .resources()
            .futures,
        1
    );
    let stream = observer.take_stream_send_probe().unwrap();
    assert_eq!(stream.core_generation, generation);
    assert!(!stream.terminal.is_complete());
    assert!(!stream.was_cancelled_by_generation());
    let trace = observer.trace();
    assert!(trace.contains(&format!("activate:g{}", stream.generation)));
    assert!(!trace.contains(&format!("store-drop:g{}", stream.generation)));
    PendingCapabilityShutdown {
        sending,
        publication,
        provider: cell.provider_id.clone(),
        fiber,
        generation: generation.into(),
        observer,
        stream,
    }
}

pub(crate) async fn verify_capability_shutdown(
    cells: Vec<MatrixCell>,
    mut receipts: Vec<MatrixAssertionReceipt>,
    rollback_owners: Vec<PortableCapabilityOwned>,
    shutdown: &cordis_loader::outcome::ShutdownReceipt,
    root: &Context,
) {
    assert!(
        shutdown
            .members
            .iter()
            .all(|member| member.cleanup.is_empty()),
        "{:#?}",
        shutdown.members
    );
    assert!(!shutdown.domains.is_empty());
    assert_eq!(cells.len(), receipts.len());
    assert_eq!(cells.len(), rollback_owners.len());

    for ((cell, receipt), stale_owner) in cells
        .iter()
        .zip(receipts.iter_mut())
        .zip(rollback_owners)
        .rev()
    {
        let member_ids = std::iter::once(&cell.source_id)
            .chain(std::iter::once(&cell.provider_id))
            .chain(cell.controller_id.iter())
            .collect::<Vec<_>>();
        let members = member_ids
            .iter()
            .map(|id| {
                shutdown
                    .members
                    .iter()
                    .find(|member| &member.entry == *id)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        receipt.prove(
            "harness-shutdown",
            "harness-member-receipts-all-disposed",
            "harness-member-receipts",
            members
                .iter()
                .all(|member| member.final_state == FiberState::Disposed),
        );
        receipt.prove(
            "stale-authority",
            "old-owner-release-typed-refusal",
            "core-old-owner-control",
            matches!(
                stale_owner.release().await,
                Err(PortableCapabilityError::StaleOwnerGeneration)
            ),
        );
        let mut terminal_zero = true;
        for executor in [&cell.source_v8, &cell.controller_v8, &cell.provider_v8]
            .into_iter()
            .flatten()
        {
            terminal_zero &= assert_matrix_v8_zero(executor);
        }
        for executor in [
            &cell.source_wasm,
            &cell.controller_wasm,
            &cell.provider_wasm,
        ]
        .into_iter()
        .flatten()
        {
            let snapshot = executor.observer().resources();
            assert_eq!(snapshot, WasmResourceSnapshot::default());
            terminal_zero &= snapshot == WasmResourceSnapshot::default();
        }
        terminal_zero &= cell.retained.claims.lock().is_none();
        receipt.prove(
            "terminal-zero",
            "cell-executor-and-retained-ledgers-zero",
            "cell-executor-ledgers",
            terminal_zero,
        );
    }
    let root_only = root.runtime_snapshot().fibers().len() == 1;
    assert!(root_only);
    let capability_zero = capture_foreign_context(root)
        .unwrap()
        .portable_capability_snapshot()
        .unwrap()
        == Default::default();
    assert!(capability_zero);
    println!(
        "T128_EVIDENCE_MANIFEST={}",
        serde_json::to_string(
            &json!({
                "cells": receipts.iter().map(|receipt| {
                        json!({
                            "source": receipt.source,
                            "destination": receipt.destination,
                            "assertions": receipt.assertions.iter().map(|item| json!({
                                "class": item.assertion,
                                "fact": item.fact,
                                "source": item.source,
                            })).collect::<Vec<_>>(),
                        })
                    }).collect::<Vec<_>>(),
                "matrix": [
                    {"class": "root-only", "fact": "runtime-snapshot-has-only-root", "passed": root_only},
                    {"class": "capability-zero", "fact": "core-capability-ledger-zero", "passed": capability_zero},
                ],
            })
        )
        .unwrap()
    );
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_consumer_retains_one_exact_native_occurrence() {
    let root = Context::new();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let first = root.spawn(provider(first_calls.clone())).await.unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root.spawn(consumer(executor)).await.unwrap();

    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 3,
            resources: 2,
            waterfall_suspensions: 0,
        },
        "one guest resource and one retained portable reference must be live"
    );

    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.get(1), Some(WasmValueNode::Text(text)) if text == "from-wasm!")
    );
    assert!(
        matches!(output.0.nodes.get(2), Some(WasmValueNode::Bytes(bytes)) if bytes == &[3, 2, 1])
    );

    let domain_failure = root
        .query::<WasmQueryEvent>(
            Routing::Unscoped,
            WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text("domain-error".into())],
                resources: vec![],
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        domain_failure,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.first(), Some(WasmValueNode::Text(text)) if text == "provider:echo/refused:requested Wasm domain failure")
    ));
    assert_eq!(first_calls.load(Ordering::SeqCst), 2);

    first.dispose().await.unwrap();
    let replacement_calls = Arc::new(AtomicUsize::new(0));
    let replacement = root
        .spawn(provider(replacement_calls.clone()))
        .await
        .unwrap();
    let stale = root
        .query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .unwrap();
    assert!(matches!(
        stale,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.first(), Some(WasmValueNode::Text(text)) if text == "portable:stale-occurrence")
    ));
    let disposal = consumer.dispose().await;
    assert!(
        disposal.is_ok(),
        "Fiber cleanup must complete: {disposal:?}"
    );
    assert_eq!(replacement_calls.load(Ordering::SeqCst), 0);
    assert!(
        observer
            .trace()
            .iter()
            .any(|entry| entry == "guest-close:g1"),
        "trace={:?}",
        observer.trace()
    );
    assert!(root.try_service::<WasmOutputService>().is_err());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());

    replacement.dispose().await.unwrap();
}
}

#[test]
fn generated_wasm_binding_matches_the_canonical_contract_digest() {
    let contract = GeneratedEcho::contract();
    let digest = contract.schema_sha256();
    let generated = include_str!("../../../fixtures/rust-guest/src/generated_echo.rs");
    let encoded = digest
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    assert!(generated.contains(&format!("schema_sha256: vec![{encoded}]")));
}

cordis_test! {
    timeout_ms = 60_000,
    async fn two_stores_share_one_executor_without_blocking_each_other() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-wasm-provider-store",
            "portable-provide",
        ))
        .await
        .unwrap();
    let consumer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(wasm_plugin(
            executor,
            "portable-wasm-consumer-store",
            "portable-consume",
        )),
    )
    .await
    .expect("the provider Store must run while the consumer Store awaits it")
    .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.get(1), Some(WasmValueNode::Text(text)) if text == "from-wasm!")
    );
    assert!(
        matches!(output.0.nodes.get(2), Some(WasmValueNode::Bytes(bytes)) if bytes == &[3, 2, 1])
    );

    let query = || async {
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet()),
        )
        .await
        .expect("the retained-reference call must settle")
        .unwrap()
    };
    let active = query().await;
    assert!(matches!(
        active,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.as_slice(), [WasmValueNode::Unit])
    ));

    provider.restart().await.unwrap();
    let retired = query().await;
    assert!(matches!(
        retired,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.as_slice(), [WasmValueNode::Text(text)] if text == "portable:stale-occurrence")
    ));

    consumer.restart().await.unwrap();
    let replacement = query().await;
    assert!(matches!(
        replacement,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.as_slice(), [WasmValueNode::Unit])
    ));

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    println!("active=success retired=stale-occurrence replacement=success stores=0");
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn two_real_components_transfer_one_capability_between_stores() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-provider-store",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let consumer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(wasm_plugin(
            executor,
            "portable-capability-consumer-store",
            "portable-capability-consume",
        )),
    )
    .await
    .expect("cross-Store capability invocation must make progress")
    .expect("real Component capability invocation must activate");

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet()),
    )
    .await
    .expect("cross-Store capability callback must make progress")
    .unwrap();
    assert!(matches!(response, QueryOutcome::Answer(_)));

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            wasm_matrix_callback_packet("cross-store"),
            |packet| async move { Ok(packet) },
        ),
    )
    .await
    .expect("transferred capability use must make progress")
    .expect("destination must use the original provider occurrence");

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn real_components_isolate_two_cross_store_zero_credit_streams() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let flow_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-flow-destination-store",
            "portable-stream-destination-flow",
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-query-destination-store",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-source-store",
            "portable-stream-source",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-stream-origin-store",
            "portable-stream-origin",
        ))
        .await
        .unwrap();

    let control = root.try_native::<StreamControl>().unwrap();
    let first = wasm_text_packet("first");
    let second = wasm_text_packet("second");
    let flow_send = tokio::spawn({
        let root = root.clone();
        let first = first.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                first,
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    let query_send = tokio::spawn({
        let root = root.clone();
        let second = second.clone();
        async move {
            root.query::<WasmQueryEvent>(Routing::Unscoped, second)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observer.resources().futures == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("two destination Stores must block on distinct zero-credit Core sends");
    assert!(!flow_send.is_finished());
    assert!(!query_send.is_finished());

    let received_first = control
        .invoke(text_packet("grant-first"))
        .await
        .expect("first receiver grants one credit and receives one item");
    assert_eq!(received_first, text_packet("first"));
    flow_send
        .await
        .unwrap()
        .expect("first credit releases exactly the flow send");
    assert!(
        !query_send.is_finished(),
        "second send remains blocked at zero credit"
    );

    let received_second = control
        .invoke(text_packet("grant-second"))
        .await
        .expect("second receiver grants one credit and receives one item");
    assert_eq!(received_second, text_packet("second"));
    assert!(matches!(
        query_send.await.unwrap().unwrap(),
        QueryOutcome::Answer(packet)
            if matches!(packet.nodes.first(), Some(WasmValueNode::Text(value)) if value == "second")
    ));
    origin.dispose().await.unwrap();
    source.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    flow_destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cross_store_stream_consumer_and_provider_cancellation_have_one_terminal_winner() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-cancel-destination",
            "portable-stream-destination-flow",
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-cancel-query-destination",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-cancel-source",
            "portable-stream-source",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-stream-cancel-origin",
            "portable-stream-origin",
        ))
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
        while observer.resources().futures != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the destination send reaches the zero-credit wait");

    let source_dispose = tokio::spawn(async move { source.dispose().await });
    let origin_dispose = tokio::spawn(async move { origin.dispose().await });
    source_dispose.await.unwrap().unwrap();
    origin_dispose.await.unwrap().unwrap();
    let failure = blocked
        .await
        .unwrap()
        .expect_err("the terminal winner must wake the blocked sender");
    let diagnostic = format!("{failure:?}");
    assert!(
        diagnostic.contains("stream/send")
            && diagnostic.contains("Error::StaleOccurrence")
            && diagnostic.contains("portable capability occurrence is stale"),
        "the losing Component observes the stable Core stream terminal identity: {diagnostic}"
    );
    destination.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}
