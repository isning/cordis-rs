
cordis_test! {
    timeout_ms = 60_000,
    async fn same_domain_v8_around_reentry_is_refused_instead_of_deadlocking() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-reentry").unwrap();
    let executor = start_v8(domain.clone());
    let mut fibers = Vec::new();
    for name in ["outer", "inner"] {
        let plugin = ForeignPlugin::new(format!("fixture/v8-{name}"), executor.clone());
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_event_around_listener(domain.clone(), false),
        )
        .unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
                .unwrap(),
        );
    }
    let registrations = executor.portable_event_registrations().await.unwrap();
    assert_eq!(registrations.len(), 2);

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        Lookup::waterfall(&root, "same-domain".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        }),
    )
    .await
    .expect("same-domain V8 reentry must resolve without actor deadlock")
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected a Core invocation failure for unsupported actor reentry")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert_eq!(
        failure.portable_failure().unwrap().code,
        "execution-domain-reentry-unsupported"
    );
    assert_eq!(failure.registration_id(), Some(&registrations[1]));

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_around_preserves_the_original_downstream_invocation_failure() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-receipt").unwrap();
    let executor = start_v8(domain.clone());

    let downstream = root
        .spawn(PreparedPlugin::from_input(FailingNativeAround, ()))
        .await
        .unwrap();

    let direct = Lookup::waterfall(&root, "direct".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(direct_failure)) = direct
    else {
        panic!("expected the direct downstream InvocationFailure")
    };
    let direct_registration = direct_failure
        .registration_id()
        .expect("native listener failure has an exact occurrence")
        .clone();

    let outer_plugin = ForeignPlugin::new("fixture/v8-around-receipt", executor.clone());
    let outer_definition = Plugin::prepare(
        &outer_plugin,
        V8GuestConfig::portable_event_around_listener(domain, false),
    )
    .unwrap();
    let outer = root
        .spawn(PreparedPlugin::from_input(outer_plugin, outer_definition))
        .await
        .unwrap();

    let error = Lookup::waterfall(&root, "receipt".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the downstream InvocationFailure to cross V8 unchanged")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(
        failure.registration_id(),
        Some(&direct_registration),
        "the exact downstream listener occurrence identity must survive V8"
    );
    assert_eq!(failure.diagnostic(), "native downstream invocation panic");

    downstream.dispose().await.unwrap();
    outer.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_observer_and_mapper_follow_the_provider_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-plain").unwrap();
    let executor = start_v8(domain.clone());
    for mapper in [false, true] {
        let plugin = ForeignPlugin::new("fixture/portable-event-plain", executor.clone());
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_event_plain_listener(domain.clone(), mapper),
        )
        .unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        let original = executor.portable_event_registrations().await.unwrap();
        assert_eq!(original.len(), 1);
        for restart in [false, true] {
            if restart {
                fiber.restart().await.unwrap();
            }
            let registrations = executor.portable_event_registrations().await.unwrap();
            assert_eq!(registrations.len(), 1);
            if restart {
                assert_ne!(original, registrations);
            }
            if mapper {
                assert_eq!(
                    Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
                        .await
                        .unwrap(),
                    "value:v8-mapped"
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
                    "lookup/v8-observed"
                );
                assert_eq!(failure.registration_id(), Some(&registrations[0]));
            }
        }
        fiber.dispose().await.unwrap();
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

        assert!(
            executor
                .portable_event_registrations()
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    executor.release_owner_lease().await.unwrap();
    executor.shutdown().await.unwrap();
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn late_shutdown_joins_retirement_after_initiating_runtime_exits() {
    let domain = V8CompatibilityDomainId::new("fixture/retirement-runtime-exit").unwrap();
    let executor = start_v8(domain.clone());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/retirement-runtime-exit", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_service_provider(domain, "retiring"),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let publication = executor.block_retirement_publication_for_test();
    let initiating_executor = executor.clone();
    tokio::task::spawn_blocking(move || {
        futures::executor::block_on(async {
            let mut shutdown = Box::pin(initiating_executor.shutdown());
            assert!(futures::poll!(&mut shutdown).is_pending());
        });
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), publication.wait_entered())
        .await
        .expect("retirement survives initiating runtime exit");
    let mut late_shutdown = Box::pin(executor.shutdown());
    assert!(futures::poll!(&mut late_shutdown).is_pending());
    publication.release();
    tokio::time::timeout(Duration::from_secs(5), late_shutdown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}
