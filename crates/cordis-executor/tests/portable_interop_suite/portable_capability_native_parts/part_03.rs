use super::*;

harness::cordis_test! {
async fn consumer_retirement_refuses_every_retained_stream_operation() {
    for boundary in ["restart", "dispose"] {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let mut fibers = Vec::new();
        for name in ["provider", "consumer"] {
            let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
            let input = Plugin::prepare(&plugin, ()).unwrap();
            fibers.push(
                root.spawn(PreparedPlugin::from_input(plugin, input))
                    .await
                    .unwrap(),
            );
        }
        let contexts = captures.0.lock().clone();
        let owned = contexts[0]
            .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
            .unwrap();
        let borrowed = owned.borrow(&contexts[1]).unwrap();
        let (sender, mut receiver) = borrowed.open_stream(1).unwrap();

        if boundary == "restart" {
            fibers[1].restart().await.unwrap();
        } else {
            fibers[1].dispose().await.unwrap();
        }
        let retired = contexts[0].portable_capability_snapshot().unwrap();
        assert_eq!(retired.streams, 0);
        assert_eq!(retired.stream_items, 0);
        assert_eq!(retired.stream_credits, 0);
        assert_eq!(retired.operations, 0);
        assert!(matches!(
            borrowed.invoke(1).await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            receiver.grant(1),
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            sender.send(1).await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            receiver.recv().await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            receiver.close().await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));

        assert_eq!(contexts[0].portable_capability_snapshot().unwrap(), retired);
        owned.release().await.unwrap();
        assert_eq!(
            contexts[0].portable_capability_snapshot().unwrap(),
            Default::default()
        );
        fibers[0].dispose().await.unwrap();
        if boundary == "restart" {
            fibers[1].dispose().await.unwrap();
        }
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        println!("T111 boundary={boundary} stream=stale-generation ledger=empty");
    }
}
}

harness::cordis_test! {
async fn explicit_release_retires_the_occurrence_while_provider_stays_active() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let provider_ctx = captures.0.lock()[0].clone();
    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    assert_eq!(
        provider_ctx
            .portable_capability_snapshot()
            .unwrap()
            .resources,
        1
    );
    owned.release().await.unwrap();
    assert_eq!(
        provider_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(provider.state(), cordis_core::FiberState::Active);
    provider.dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn explicit_release_cancels_and_joins_pending_occurrence_work() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(1).await });
    started.acquire().await.unwrap().forget();

    owned.release().await.unwrap();
    assert!(matches!(
        invocation.await.unwrap(),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn explicit_stream_close_reclaims_items_and_credit_without_releasing_resource() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let (sender, receiver) = borrowed.open_stream(2).unwrap();
    sender.send(1).await.unwrap();
    receiver.close().await.unwrap();
    let snapshot = contexts[1].portable_capability_snapshot().unwrap();
    assert_eq!(snapshot.resources, 1);
    assert_eq!(snapshot.streams, 0);
    assert_eq!(snapshot.stream_items, 0);
    assert_eq!(snapshot.stream_credits, 0);
    assert!(matches!(
        sender.send(2).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StreamClosed
        ))
    ));

    fibers[0].dispose().await.unwrap();
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn a_claim_cannot_be_borrowed_into_another_runtime() {
    let first = Context::new();
    let first_captures = Arc::new(Captures::default());
    let provider_plugin =
        ForeignPlugin::new("provider", Arc::new(Executor(first_captures.clone())));
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = first
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let owned = first_captures.0.lock()[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();

    let second = Context::new();
    let second_captures = Arc::new(Captures::default());
    let consumer_plugin =
        ForeignPlugin::new("consumer", Arc::new(Executor(second_captures.clone())));
    let consumer_input = Plugin::prepare(&consumer_plugin, ()).unwrap();
    let consumer = second
        .spawn(PreparedPlugin::from_input(consumer_plugin, consumer_input))
        .await
        .unwrap();
    assert!(matches!(
        owned.borrow(&second_captures.0.lock()[0]),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::ForeignRuntime
        ))
    ));

    provider.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn started_operation_await_cancel_drop_and_restart_share_core_terminal_truth() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let endpoint_entered = entered.clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(move |value| {
            let entered = endpoint_entered.clone();
            async move {
                entered.fetch_add(1, Ordering::SeqCst);
                if value == 1 {
                    Ok(value + 1)
                } else {
                    std::future::pending::<Result<u64, PortableServiceFailure>>().await
                }
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();

    assert_eq!(
        borrowed
            .start(1)
            .await
            .unwrap()
            .await_result()
            .await
            .unwrap(),
        2
    );
    let cancelled = borrowed.start(2).await.unwrap();
    while entered.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    cancelled.cancel().await.unwrap();
    let dropped = borrowed.start(3).await.unwrap();
    while entered.load(Ordering::SeqCst) < 3 {
        tokio::task::yield_now().await;
    }
    let dropped_receipt = dropped.completion_receipt();
    drop(dropped);
    dropped_receipt.wait().await.unwrap();
    assert_eq!(
        contexts[1]
            .portable_capability_snapshot()
            .unwrap()
            .operations,
        0
    );

    let interrupted = borrowed.start(4).await.unwrap();
    while entered.load(Ordering::SeqCst) < 4 {
        tokio::task::yield_now().await;
    }
    fibers[0].restart().await.unwrap();
    assert!(matches!(
        interrupted.await_result().await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(entered.load(Ordering::SeqCst) >= 4);
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
}
}


harness::cordis_test! {
async fn retained_host_issue_refuses_after_restart_and_disposal() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("t111-host", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let callbacks = Arc::new(AtomicUsize::new(0));
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let expected_manifest = std::fs::read(&manifest).unwrap();
    for dispose in [false, true] {
        let host = captures.0.lock().last().unwrap().clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let attempted = tokio::spawn({
            let callbacks = callbacks.clone();
            let manifest = manifest.clone();
            let expected_manifest = expected_manifest.clone();
            async move {
                ready_tx.send(()).unwrap();
                resume_rx.await.unwrap();
                assert!(matches!(
                    host.issue_native_capability::<Counter, _, _>(move |value| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(value) }
                    }),
                    Err(NativePortableCapabilityError::Core(
                        cordis_core::__internal::PortableCapabilityError::StaleGeneration
                    ))
                ));
                // Retirement affects Cordis-owned handles while ordinary OS reads still work.
                assert_eq!(std::fs::read(manifest).unwrap(), expected_manifest);
            }
        });
        ready_rx.await.unwrap();
        if dispose {
            provider.dispose().await.unwrap();
        } else {
            provider.restart().await.unwrap();
        }
        resume_tx.send(()).unwrap();
        attempted.await.unwrap();
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        let boundary = if dispose { "dispose" } else { "restart" };
        println!("T111 boundary={boundary} host-os=read-succeeded");
        if !dispose {
            let fresh = captures.0.lock().last().unwrap().clone();
            let owned = fresh
                .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value + 1) })
                .unwrap();
            assert_eq!(owned.borrow(&fresh).unwrap().invoke(41).await.unwrap(), 42);
            owned.release().await.unwrap();
            assert_eq!(
                fresh.portable_capability_snapshot().unwrap(),
                Default::default()
            );
        }
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn retained_future_joins_exact_provider_terminal_barrier() {
    for boundary in ["restart", "dispose"] {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let mut fibers = Vec::new();
        for name in ["provider", "consumer"] {
            let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
            let input = Plugin::prepare(&plugin, ()).unwrap();
            fibers.push(
                root.spawn(PreparedPlugin::from_input(plugin, input))
                    .await
                    .unwrap(),
            );
        }
        let contexts = captures.0.lock().clone();
        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let owned = contexts[0]
            .issue_native_capability::<Counter, _, _>({
                let entered = entered.clone();
                let calls = calls.clone();
                move |_| {
                    let entered = entered.clone();
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        entered.add_permits(1);
                        std::future::pending::<Result<u64, PortableServiceFailure>>().await
                    }
                }
            })
            .unwrap();
        let operation = owned.borrow(&contexts[1]).unwrap().start(1).await.unwrap();
        let receipt = operation.completion_receipt();
        entered.acquire().await.unwrap().forget();
        assert_eq!(
            contexts[1]
                .portable_capability_snapshot()
                .unwrap()
                .operations,
            1
        );

        if boundary == "restart" {
            fibers[0].restart().await.unwrap();
        } else {
            fibers[0].dispose().await.unwrap();
        }
        let terminal = receipt.clone().wait_outcome().await.unwrap();
        assert_eq!(terminal.winner, PortableTerminalClaim::ProviderDisposal);
        assert_eq!(terminal.contenders, 1);
        assert!(matches!(
            operation.await_result().await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleOccurrence
            ))
        ));
        let joined = receipt.wait_outcome().await.unwrap();
        assert_eq!(joined.winner, terminal.winner);
        assert_eq!(joined.contenders, terminal.contenders);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            contexts[1].portable_capability_snapshot().unwrap(),
            Default::default()
        );
        if boundary == "restart" {
            fibers[0].dispose().await.unwrap();
        }
        fibers[1].dispose().await.unwrap();
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        println!(
            "T111 boundary={boundary} future=stale-occurrence winner=provider-disposal contenders=1 ledger=empty"
        );
    }
}
}
