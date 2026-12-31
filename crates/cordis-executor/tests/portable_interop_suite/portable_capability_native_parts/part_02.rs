use super::*;

harness::cordis_test! {
async fn committed_owner_obligation_moves_between_generations_and_never_rebinds() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "first-owner", "second-owner"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let owner = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let (_, first) = match owner.stage_transfer(packet(30)).commit(&contexts[1]) {
        Ok(value) => value,
        Err(_) => panic!("first owner must accept the transfer"),
    };
    assert_eq!(
        first
            .borrow(&contexts[1])
            .unwrap()
            .invoke(31)
            .await
            .unwrap(),
        31
    );

    let (_, second) = match first.stage_transfer(packet(32)).commit(&contexts[2]) {
        Ok(value) => value,
        Err(_) => panic!("second owner must accept the transfer"),
    };
    fibers[1].restart().await.unwrap();
    assert_eq!(
        second
            .borrow(&contexts[2])
            .unwrap()
            .invoke(33)
            .await
            .unwrap(),
        33
    );

    fibers[2].restart().await.unwrap();
    assert!(matches!(
        second.borrow(&contexts[2]),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOwnerGeneration
        ))
    ));
    assert_eq!(
        contexts[0].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    for fiber in fibers {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn stale_provider_wins_over_same_domain_reentry_during_release() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["serialized-provider", "serialized-owner"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let domain = cordis_core::__internal::PortableExecutionDomain::serialized();
    assert!(
        contexts[0]
            .bind_portable_execution_domain(domain.clone())
            .is_ok()
    );
    assert!(contexts[1].bind_portable_execution_domain(domain).is_ok());
    let calls = Arc::new(AtomicUsize::new(0));
    let endpoint_calls = calls.clone();
    let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
        Arc::new(move |request| {
            let calls = endpoint_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request)
            }
        });
    let owner = contexts[0]
        .issue_portable_capability(Counter::contract(), endpoint)
        .unwrap();
    let transfer = owner.stage_transfer(packet(34));
    let (_, owner) =
        match contexts[1].accept_portable_capability_transfer(transfer, &Counter::contract()) {
            Ok(value) => value,
            Err(_) => panic!("destination must accept the exact transfer"),
        };

    fibers[0].restart().await.unwrap();

    assert!(matches!(
        owner.release().await,
        Err(cordis_core::__internal::PortableCapabilityError::StaleOccurrence)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    fibers[1].dispose().await.unwrap();
    fibers[0].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn generated_adapter_cleanup_uses_the_production_occurrence_seam() {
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
    let cleaned = Arc::new(AtomicUsize::new(0));
    let resource_cleaned = cleaned.clone();
    let owned = contexts[0]
        .issue_native_capability_with_cleanup::<Counter, _, _>(
            |value| async move { Ok(value) },
            NativePortableCapabilityCleanup::new(move || async move {
                resource_cleaned.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
        )
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let operation_cleaned = cleaned.clone();
    assert_eq!(
        borrowed
            .invoke_with_cleanup(
                7,
                NativePortableCapabilityCleanup::new(move || async move {
                    operation_cleaned.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }),
            )
            .await
            .unwrap(),
        7
    );
    let stream_cleaned = cleaned.clone();
    let (_sender, receiver) = borrowed
        .open_stream_with_cleanup(
            1,
            NativePortableCapabilityCleanup::new(move || async move {
                stream_cleaned.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
        )
        .unwrap();
    receiver.close().await.unwrap();
    owned.release().await.unwrap();
    assert_eq!(cleaned.load(Ordering::SeqCst), 3);
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn native_capability_move_future_stream_and_terminal_cleanup_are_core_owned() {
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
    let provider_ctx = contexts[0].clone();
    let consumer_ctx = contexts[1].clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();

    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(move |value| {
            callback_calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(value + 1) }
        })
        .unwrap();
    let occurrence = owned.occurrence();
    let envelope = owned.into_envelope(packet(7)).unwrap();
    let (payload, moved) = envelope.take_one().unwrap();
    assert_eq!(payload, packet(7));
    assert_eq!(moved.occurrence(), occurrence);
    let borrowed = moved.borrow(&consumer_ctx).unwrap();
    assert_eq!(borrowed.invoke(41).await.unwrap(), 42);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let (sender, mut receiver) = borrowed.open_stream(1).unwrap();
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        cordis_core::__internal::PortableCapabilitySnapshot {
            resources: 1,
            operations: 0,
            streams: 1,
            stream_items: 0,
            stream_credits: 1,
            waiting_senders: 0,
            waiting_receivers: 0,
        }
    );
    sender.send(1).await.unwrap();
    let after_first_send = consumer_ctx.portable_capability_snapshot().unwrap();
    assert_eq!(after_first_send.stream_items, 1);
    assert_eq!(after_first_send.stream_credits, 0);
    let mut blocked = std::pin::pin!(sender.send(2));
    let send_before_credit = poll_fn(|cx| Poll::Ready(blocked.as_mut().poll(cx))).await;
    assert!(
        send_before_credit.is_pending(),
        "second send must wait for explicit credit"
    );
    assert_eq!(receiver.recv().await.unwrap(), Some(1));
    receiver.grant(1).unwrap();
    assert_eq!(
        consumer_ctx
            .portable_capability_snapshot()
            .unwrap()
            .stream_credits,
        1
    );
    blocked.await.unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(2));
    let drained = consumer_ctx.portable_capability_snapshot().unwrap();
    assert_eq!(drained.stream_items, 0);
    assert_eq!(drained.stream_credits, 0);

    fibers[0].dispose().await.unwrap();
    assert!(matches!(
        borrowed.invoke(1).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        moved.borrow(&consumer_ctx),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOwnerGeneration
        ))
    ));
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn provider_teardown_cancels_and_joins_an_admitted_future() {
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
    let provider_ctx = contexts[0].clone();
    let consumer_ctx = contexts[1].clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&consumer_ctx).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(1).await });
    started.acquire().await.unwrap().forget();

    fibers[0].dispose().await.unwrap();
    assert!(matches!(
        invocation.await.unwrap(),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn caller_cancellation_retires_its_provider_journal_operation() {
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
    let provider_ctx = contexts[0].clone();
    let consumer_ctx = contexts[1].clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&consumer_ctx).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(1).await });
    started.acquire().await.unwrap().forget();
    invocation.abort();
    let _ = invocation.await;

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let snapshot = consumer_ctx.portable_capability_snapshot().unwrap();
        if snapshot.operations == 0 {
            assert_eq!(snapshot.resources, 1);
            break;
        }
        assert!(Instant::now() < deadline, "caller cancellation must drain");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        consumer_ctx
            .portable_capability_snapshot()
            .unwrap()
            .operations,
        0
    );
    fibers[0].dispose().await.unwrap();
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn caller_cancel_and_provider_teardown_have_one_terminal_winner() {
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
    let cleanup_entered = Arc::new(tokio::sync::Notify::new());
    let cleanup_release = Arc::new(tokio::sync::Notify::new());
    let cleanup = NativePortableCapabilityCleanup::new({
        let cleanup_entered = cleanup_entered.clone();
        let cleanup_release = cleanup_release.clone();
        move || async move {
            cleanup_entered.notify_one();
            cleanup_release.notified().await;
            Ok::<_, Infallible>(())
        }
    });
    let operation = borrowed.start_with_cleanup(1, cleanup).await.unwrap();
    let receipt = operation.completion_receipt();
    started.acquire().await.unwrap().forget();

    let provider = fibers.remove(0);
    let disposal = tokio::spawn(async move { provider.dispose().await });
    cleanup_entered.notified().await;
    let mut cancellation = std::pin::pin!(operation.cancel());
    let cancellation_before_cleanup =
        poll_fn(|cx| Poll::Ready(cancellation.as_mut().poll(cx))).await;
    let disposal_before_cleanup = disposal.is_finished();
    cleanup_release.notify_one();
    assert!(cancellation_before_cleanup.is_pending());
    assert!(!disposal_before_cleanup);
    assert!(cancellation.await.is_ok());
    let provider_disposal_joined = disposal.await.unwrap().is_ok();
    assert!(provider_disposal_joined);
    let outcome = receipt.wait_outcome().await.unwrap();
    assert_eq!(outcome.winner, PortableTerminalClaim::ProviderDisposal);
    assert_eq!(outcome.contenders, 2);
    let terminal = contexts[1].portable_capability_snapshot().unwrap();
    assert_eq!(terminal, Default::default());
    fibers.remove(0).dispose().await.unwrap();
    println!(
        "T099_LIFECYCLE={{\"case\":\"terminal-race\",\"winner\":\"provider-dispose\",\"winnerCount\":1,\"contenderCount\":{},\"loser\":\"caller-cancel\",\"loserOutcome\":\"joined-same-barrier\",\"providerDisposalJoined\":{},\"terminalZero\":{}}}",
        outcome.contenders,
        provider_disposal_joined,
        terminal == Default::default(),
    );
}
}

harness::cordis_test! {
async fn successful_provider_result_is_retained_as_completed_not_cancellation() {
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
        .issue_native_capability::<Counter, _, _>(|value| async move {
            Ok::<_, PortableServiceFailure>(value + 1)
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let operation = borrowed.start(41).await.unwrap();
    let receipt = operation.completion_receipt();
    let cloned = receipt.clone();
    assert_eq!(operation.await_result().await.unwrap(), 42);
    let first = receipt.wait_outcome().await.unwrap();
    let second = cloned.wait_outcome().await.unwrap();
    assert_eq!(first, second);
    assert_eq!(first.winner, PortableTerminalClaim::Completed);
    assert_eq!(first.contenders, 1);
    fibers.remove(0).dispose().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
}
}

harness::cordis_test! {
async fn provider_restart_stales_the_old_occurrence_without_rebinding() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider_plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let consumer_plugin = ForeignPlugin::new("consumer", Arc::new(Executor(captures.clone())));
    let consumer_input = Plugin::prepare(&consumer_plugin, ()).unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(consumer_plugin, consumer_input))
        .await
        .unwrap();
    let contexts = captures.0.lock().clone();
    let old_provider = contexts[0].clone();
    let consumer_context = contexts[1].clone();
    let old = old_provider
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let old_occurrence = old.occurrence();
    let old_borrow = old.borrow(&consumer_context).unwrap();
    let (old_sender, mut old_receiver) = old_borrow.open_stream(1).unwrap();

    provider.restart().await.unwrap();
    let replacement_provider = captures.0.lock().last().unwrap().clone();
    let replacement = replacement_provider
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value + 1) })
        .unwrap();
    assert_ne!(replacement.occurrence(), old_occurrence);
    assert!(matches!(
        old_borrow.invoke(1).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_sender.send(1).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_receiver.grant(1),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_receiver.recv().await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_receiver.close().await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert_eq!(
        replacement
            .borrow(&consumer_context)
            .unwrap()
            .invoke(1)
            .await
            .unwrap(),
        2
    );

    provider.dispose().await.unwrap();
    assert_eq!(
        consumer_context.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    consumer.dispose().await.unwrap();
}
}

