
cordis_test! {
    timeout_ms = 60_000,
    async fn active_generated_v8_waterfall_hard_interrupt_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-interrupt").unwrap();
    let executor = start_v8(domain.clone());
    let target_plugin = ForeignPlugin::new("fixture/v8-interrupt-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    // Keep the target and peer Service occurrences in separate Runtimes so
    // both can publish the same contract without competing for one slot.
    let target_services = Context::new();
    let target_provider = ForeignPlugin::new("fixture/v8-interrupt-provider", executor.clone());
    let provider_definition = Plugin::prepare(
        &target_provider,
        V8GuestConfig::portable_service_provider(domain, "interrupted-provider"),
    )
    .unwrap();
    let target_provider = target_services
        .spawn(PreparedPlugin::from_input(
            target_provider,
            provider_definition,
        ))
        .await
        .unwrap();
    let retained = target_services.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(target_services.runtime_snapshot().services().len(), 1);
    assert_eq!(
        retained
            .invoke(GeneratedEchoRequest {
                text: "before".into(),
                suffix: vec![]
            })
            .await
            .unwrap()
            .text,
        "before:interrupted-provider"
    );
    let peer_domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-peer").unwrap();
    let peer_executor = start_v8(peer_domain.clone());
    let peer_plugin = ForeignPlugin::new("fixture/v8-interrupt-peer", peer_executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(peer_domain, "healthy-peer"),
    )
    .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let before_interrupt = root.runtime_snapshot();
    let [peer_publication] = before_interrupt.services() else {
        panic!("expected one healthy peer Service publication");
    };
    assert!(peer_publication.visible());

    let target_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(target_registration.len(), 1);
    let finishing = executor.block_next_turn_completion();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "interrupt".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    assert!(executor.actor_turn_active_for_test());
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move { executor.interrupt().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            assert!(
                !interrupting.is_finished(),
                "interrupt refused the live turn"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("interrupt atomically claims the suspended generation turn");
    finishing.wait_entered().await;
    finishing.release();
    finishing.wait_cleaned().await;
    interrupting.await.unwrap().unwrap();
    let error = invoking.await.unwrap().unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("interrupted V8 Around callback lost its Core invocation failure")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(failure.registration_id(), Some(&target_registration[0]));
    // V8 termination and the released guest checkpoint can both wake the actor.
    assert!(
        matches!(
            failure.diagnostic(),
            "portable Event listener execution interrupted"
                | "evaluate portable Event listener invocation: Uncaught Error: execution terminated"
        ),
        "{failure:?}"
    );
    println!("T109 callback receipt: {failure:?}");
    let stale = ForeignPlugin::new("fixture/t109-callback-reuse", executor.clone());
    let definition = Plugin::prepare(&stale, V8GuestConfig::selected_fixture()).unwrap();
    let stale = root
        .spawn(PreparedPlugin::from_input(stale, definition))
        .await
        .unwrap_err();
    assert!(
        stale.to_string().contains(
            "foreign instance allocation failed: V8 Compatibility Domain owner lease is stale"
        ),
        "{stale}"
    );
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(target_provider.state(), FiberState::Disposed);
    assert!(target_services.runtime_snapshot().services().is_empty());
    let stale_call = retained
        .invoke(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .await;
    assert!(
        matches!(
            stale_call,
            Err(cordis_executor::NativePortableCallError::Core(
                cordis_core::service::PortableServiceError::StaleOccurrence { .. }
            ))
        ),
        "{stale_call:?}"
    );
    assert_eq!(healthy_peer.state(), FiberState::Active);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(
        peer_executor.snapshot().terminal(),
        V8ActorTerminal::Running
    );
    assert_eq!(peer_executor.snapshot().live_instances(), 1);
    let after_interrupt = root.runtime_snapshot();
    let [remaining_publication] = after_interrupt.services() else {
        panic!("expected only the healthy peer Service publication after retirement");
    };
    assert_eq!(remaining_publication.id(), peer_publication.id());
    assert_eq!(
        remaining_publication.provider(),
        peer_publication.provider()
    );
    assert!(remaining_publication.visible());

    let peer = root.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(
        peer.invoke(GeneratedEchoRequest {
            text: "healthy".into(),
            suffix: vec![1, 2, 3],
        })
        .await
        .unwrap(),
        GeneratedEchoResponse {
            text: "healthy:healthy-peer".into(),
            bytes: vec![3, 2, 1],
        }
    );
    assert_eq!(
        Lookup::waterfall(&root, "after".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "after:tail"
    );
    healthy_peer.dispose().await.unwrap();
    peer_executor.shutdown().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
    assert_eq!(executor.snapshot().live_event_registrations(), 0);
    assert_eq!(executor.snapshot().live_next_tokens(), 0);
    assert_eq!(executor.snapshot().live_isolate_handles(), 0);
    assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
    assert_eq!(executor.snapshot().live_generation_handles(), 0);
    assert_eq!(peer_executor.snapshot().live_isolate_handles(), 0);
    assert_eq!(peer_executor.snapshot().unjoined_actor_threads(), 0);
    t109::assert_exact_instances_retired(&executor.snapshot(), 2);
    assert!(root.runtime_snapshot().services().is_empty());
    println!(
        "T109 callback target=interrupted peer=healthy stale_admission=refused instance_closes=2 stale_publication=refused peer_publication=retained stale_callback=absent resources=0"
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn active_v8_query_actor_termination_keeps_panic_receipt_and_healthy_peer() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-query-interrupt").unwrap();
    let executor = start_v8(domain.clone());
    let target_plugin = ForeignPlugin::new("fixture/v8-query-interrupt-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_query_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    let peer_domain = V8CompatibilityDomainId::new("fixture/v8-query-interrupt-peer").unwrap();
    let peer_executor = start_v8(peer_domain.clone());
    let peer_plugin = ForeignPlugin::new("fixture/v8-query-interrupt-peer", peer_executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(peer_domain, "query-healthy-peer"),
    )
    .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(registration.len(), 1);

    let dispatch_root = root.clone();
    let invoking =
        tokio::spawn(async move { Lookup::query(&dispatch_root, "pending".into()).await });
    checkpoint.wait_entered().await;
    executor.interrupt().await.unwrap();

    let error = invoking.await.unwrap().unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("terminated V8 Query callback lost its Core invocation failure")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(failure.registration_id(), Some(&registration[0]));
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(healthy_peer.state(), FiberState::Active);
    assert_eq!(
        root.try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "healthy".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "healthy:query-healthy-peer"
    );

    healthy_peer.dispose().await.unwrap();
    peer_executor.shutdown().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn unavailable_and_closed_v8_query_around_ports_keep_lifecycle_diagnostics_and_receipts() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-event-unavailable").unwrap();
    let executor = start_v8(domain.clone());
    let peer_plugin = ForeignPlugin::new("fixture/v8-unavailable-peer", executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(domain.clone(), "unavailable-healthy-peer"),
    )
    .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();

    let query_plugin = ForeignPlugin::new("fixture/v8-unavailable-query", executor.clone());
    let query_definition = Plugin::prepare(
        &query_plugin,
        V8GuestConfig::portable_event_unavailable_query_listener(domain.clone()),
    )
    .unwrap();
    let query = root
        .spawn(PreparedPlugin::from_input(query_plugin, query_definition))
        .await
        .unwrap();
    let query_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(query_registration.len(), 1);
    let query_error = Lookup::query(&root, "unavailable".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(query_failure)) = query_error
    else {
        panic!("unavailable V8 Query port lost its Core invocation failure")
    };
    assert_eq!(query_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(query_failure.diagnostic(), "V8 Event actor is unavailable");
    assert_eq!(
        query_failure.registration_id(),
        Some(&query_registration[0])
    );
    query.dispose().await.unwrap();

    let around_plugin = ForeignPlugin::new("fixture/v8-unavailable-around", executor.clone());
    let around_definition = Plugin::prepare(
        &around_plugin,
        V8GuestConfig::portable_event_unavailable_around_listener(domain.clone()),
    )
    .unwrap();
    let around = root
        .spawn(PreparedPlugin::from_input(around_plugin, around_definition))
        .await
        .unwrap();
    let around_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(around_registration.len(), 1);
    let around_error = Lookup::waterfall(&root, "unavailable".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(around_failure)) =
        around_error
    else {
        panic!("unavailable V8 Around port lost its Core invocation failure")
    };
    assert_eq!(around_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(around_failure.diagnostic(), "V8 Event actor is unavailable");
    assert_eq!(
        around_failure.registration_id(),
        Some(&around_registration[0])
    );
    around.dispose().await.unwrap();

    let closed_query_plugin = ForeignPlugin::new("fixture/v8-closed-query", executor.clone());
    let closed_query_definition = Plugin::prepare(
        &closed_query_plugin,
        V8GuestConfig::portable_event_closed_query_listener(domain.clone()),
    )
    .unwrap();
    let closed_query = root
        .spawn(PreparedPlugin::from_input(
            closed_query_plugin,
            closed_query_definition,
        ))
        .await
        .unwrap();
    let closed_query_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(closed_query_registration.len(), 1);
    let closed_query_error = Lookup::query(&root, "closed".into()).await.unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(closed_query_failure)) =
        closed_query_error
    else {
        panic!("closed V8 Query completion lost its Core invocation failure")
    };
    assert_eq!(closed_query_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(
        closed_query_failure.diagnostic(),
        "V8 Event actor closed before completing the listener"
    );
    assert_eq!(
        closed_query_failure.registration_id(),
        Some(&closed_query_registration[0])
    );
    closed_query.dispose().await.unwrap();

    let closed_around_plugin = ForeignPlugin::new("fixture/v8-closed-around", executor.clone());
    let closed_around_definition = Plugin::prepare(
        &closed_around_plugin,
        V8GuestConfig::portable_event_closed_around_listener(domain),
    )
    .unwrap();
    let closed_around = root
        .spawn(PreparedPlugin::from_input(
            closed_around_plugin,
            closed_around_definition,
        ))
        .await
        .unwrap();
    let closed_around_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(closed_around_registration.len(), 1);
    let closed_around_error = Lookup::waterfall(&root, "closed".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(closed_around_failure)) =
        closed_around_error
    else {
        panic!("closed V8 Around completion lost its Core invocation failure")
    };
    assert_eq!(closed_around_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(
        closed_around_failure.diagnostic(),
        "V8 Event actor closed before completing the listener"
    );
    assert_eq!(
        closed_around_failure.registration_id(),
        Some(&closed_around_registration[0])
    );
    closed_around.dispose().await.unwrap();

    assert_eq!(healthy_peer.state(), FiberState::Active);
    assert_eq!(
        root.try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "healthy".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "healthy:unavailable-healthy-peer"
    );
    healthy_peer.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelling_interrupt_caller_does_not_cancel_the_claimed_generation_transaction() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-caller-cancel").unwrap();
    let executor = start_v8(domain.clone());
    let target_plugin = ForeignPlugin::new("fixture/v8-cancel-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    let peer_domain = V8CompatibilityDomainId::new("fixture/v8-cancel-peer").unwrap();
    let peer_executor = start_v8(peer_domain.clone());
    let peer_plugin = ForeignPlugin::new("fixture/v8-cancel-peer", peer_executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(peer_domain, "cancel-peer"),
    )
    .unwrap();
    let peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let finishing = executor.block_next_turn_completion();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "cancel".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move { executor.interrupt().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    finishing.wait_entered().await;
    interrupting.abort();
    assert!(interrupting.await.unwrap_err().is_cancelled());
    finishing.release();
    finishing.wait_cleaned().await;
    tokio::time::timeout(Duration::from_secs(2), executor.shutdown())
        .await
        .expect("framework supervisor completes the claimed interrupt transaction")
        .unwrap();
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(peer.state(), FiberState::Active);
    let reference = root.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "healthy".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "healthy:cancel-peer"
    );
    peer.dispose().await.unwrap();
    peer_executor.shutdown().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn actor_panic_after_interrupt_claim_finishes_the_supervisor_without_reopening() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-actor-panic").unwrap();
    let executor = start_v8(domain.clone());
    let plugin = ForeignPlugin::new("fixture/v8-interrupt-actor-panic", executor.clone());
    let (config, checkpoint) = V8GuestConfig::portable_event_pending_around_listener(domain);
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    executor.panic_next_turn_completion_for_test();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "panic".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    let interrupted = tokio::time::timeout(Duration::from_secs(2), executor.interrupt())
        .await
        .expect("actor panic closes the interrupt acknowledgement")
        .unwrap_err();
    assert_eq!(
        interrupted,
        cordis_js_exact_prototype::V8ActorError::Unavailable
    );
    // Do not wait for the failed invocation or poll terminal state first: the interrupt
    // receipt must be ordered after the actor publishes terminal truth, so shutdown joins
    // the dead actor instead of sending to its closed command channel.
    executor.shutdown().await.unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Crashed);
    assert!(executor.shutdown_claimed_for_test());

    let late_plugin = ForeignPlugin::new("fixture/v8-late-after-panic", executor.clone());
    let late_definition = Plugin::prepare(&late_plugin, V8GuestConfig::selected_fixture()).unwrap();
    assert!(
        root.spawn(PreparedPlugin::from_input(late_plugin, late_definition))
            .await
            .is_err()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn shutdown_supersedes_a_committed_interrupt_without_reopening_admission() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-shutdown").unwrap();
    let executor = start_v8(domain.clone());
    let target_plugin = ForeignPlugin::new("fixture/v8-shutdown-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    let peer_plugin = ForeignPlugin::new("fixture/v8-shutdown-peer", executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(domain, "shutdown-peer"),
    )
    .unwrap();
    let peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let finishing = executor.block_next_turn_completion();
    let publication = executor.block_retirement_publication_for_test();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "shutdown".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor.interrupt().await.unwrap();
            assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
            assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("interrupt commits before the paused actor retires");
    finishing.wait_entered().await;
    let mut duplicate = Box::pin(executor.interrupt());
    let duplicate_pending = futures::poll!(&mut duplicate).is_pending();
    let shutting_down = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor.shutdown().await.unwrap();
            assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
            assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.shutdown_claimed_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown commits before the paused actor retires");
    let late_plugin = ForeignPlugin::new("fixture/v8-late-after-shutdown", executor.clone());
    let late_definition = Plugin::prepare(&late_plugin, V8GuestConfig::selected_fixture()).unwrap();
    assert!(
        root.spawn(PreparedPlugin::from_input(late_plugin, late_definition))
            .await
            .is_err()
    );
    finishing.release();
    finishing.wait_cleaned().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while peer.state() != FiberState::Disposed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown drains the peer while the interrupted turn is blocked");
    publication.wait_entered().await;
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
    let mut release = Box::pin(executor.release_owner_lease());
    let release_pending = futures::poll!(&mut release).is_pending();
    publication.release();
    assert!(duplicate_pending);
    assert!(release_pending);
    release.await.unwrap();
    duplicate.await.unwrap();
    executor.interrupt().await.unwrap();
    assert!(peer.restart().await.is_err());
    interrupting.await.unwrap();
    shutting_down.await.unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(peer.state(), FiberState::Disposed);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}
}
