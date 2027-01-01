
cordis_test! {
    timeout_ms = 60_000,
    async fn active_generated_v8_waterfall_second_resume_is_typed_already_used() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-double").unwrap();
    let executor = start_v8(domain.clone());
    let plugin = ForeignPlugin::new("fixture/v8-active-double", executor.clone());
    let (config, checkpoint) =
        V8GuestConfig::portable_service_provider_checkpoint(domain, "active-waterfall-double");
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let reference = Arc::new(root.try_native::<GeneratedEcho>().unwrap());
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "twice".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    checkpoint.release();
    let answer = invoking.await.unwrap().unwrap();
    assert_eq!(
        answer.text,
        "native-before:twice:v8-active-tail:native-after"
    );
    let snapshot = executor.snapshot();
    let second = &snapshot
        .completed_traces()
        .iter()
        .find(|trace| !trace["portableEventSecondResume"].is_null())
        .expect("second resume trace is retained")["portableEventSecondResume"];
    assert_eq!(second["status"], "error");
    assert_eq!(second["error"]["kind"], "adapter");
    assert_eq!(second["error"]["code"], "portable/already-used");
    fiber.dispose().await.unwrap();
    assert_eq!(healthy_peer.state(), FiberState::Active);
    healthy_peer.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_waterfall_tail_failure_resumes_and_releases_the_suspension() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-tail-failure").unwrap();
    let executor = start_v8(domain.clone());
    for (name, config, diagnostic, kind, code) in [
        (
            "runtime",
            V8GuestConfig::portable_event_waterfall_failure(domain.clone()),
            "generated V8 tail runtime throw",
            "listenerPanic",
            None,
        ),
        (
            "domain",
            V8GuestConfig::portable_event_waterfall_domain_failure(domain.clone()),
            "generated V8 tail domain refusal",
            "listenerDomain",
            Some("fixture/v8-tail-domain"),
        ),
        (
            "codec",
            V8GuestConfig::portable_event_waterfall_codec_failure(domain.clone()),
            "output violates the generated schema",
            "listenerDomain",
            Some("lookup/invalid-output"),
        ),
    ] {
        let failing = ForeignPlugin::new(format!("fixture/v8-tail-{name}"), executor.clone());
        let definition = Plugin::prepare(&failing, config).unwrap();
        let error = root
            .spawn(PreparedPlugin::from_input(failing, definition))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
        let snapshot = executor.snapshot();
        assert_eq!(snapshot.live_instances(), 0);
        assert_eq!(snapshot.live_portable_event_waterfalls(), 0);
        let projected = &snapshot.last_trace().unwrap()["portableEventWaterfallError"];
        assert_eq!(projected["kind"], kind);
        assert_eq!(projected["code"].as_str(), code);
        assert!(
            projected["receipt"].is_null(),
            "the mandatory tail is not a listener occurrence"
        );
    }

    let healthy = ForeignPlugin::new("fixture/v8-after-tail-failure", executor.clone());
    let definition = Plugin::prepare(
        &healthy,
        V8GuestConfig::portable_event_waterfall_consumer(domain),
    )
    .unwrap();
    let healthy = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_eq!(terminal.live_portable_event_waterfalls(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_receives_structured_contract_domain_and_panic_failures() {
    let root = Context::new();
    let calls = Arc::new(ListenerCalls::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(NativeListeners(calls), ()))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-errors").unwrap();
    let executor = start_v8(domain.clone());

    let mismatch = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_contract_mismatch(domain.clone()),
    )
    .await;
    assert_eq!(mismatch["portableEventError"]["kind"], "contractMismatch");
    assert_eq!(
        mismatch["portableEventError"]["message"],
        "event `cordis.test.lookup` is already bound to an incompatible contract"
    );
    assert_eq!(
        mismatch["portableEventError"]["diagnostic"],
        mismatch["portableEventError"]["message"]
    );

    let (domain_failure, first_failure_identity, first_receipt) =
        run_domain_failure_scenario(&root, &executor, domain.clone()).await;
    assert_eq!(
        domain_failure["portableEventError"]["kind"],
        "listenerDomain"
    );
    assert_eq!(
        domain_failure["portableEventError"]["code"],
        "lookup/rejected"
    );
    assert_eq!(
        domain_failure["portableEventError"]["message"],
        "native lookup rejected the request"
    );
    assert_eq!(
        domain_failure["portableEventError"]["diagnostic"],
        "lookup/rejected: native lookup rejected the request"
    );
    let (_, second_failure_identity, second_receipt) =
        run_domain_failure_scenario(&root, &executor, domain.clone()).await;
    assert_eq!(first_failure_identity, second_failure_identity);
    assert_ne!(first_receipt, second_receipt);
    assert!(
        executor
            .resolved_event_failure_receipt(first_receipt)
            .await
            .unwrap()
            .is_none(),
        "the actor retains only the latest consumed diagnostic receipt"
    );

    let panic = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_listener_panic(domain.clone()),
    )
    .await;
    assert_eq!(panic["portableEventError"]["kind"], "listenerPanic");
    assert_eq!(
        panic["portableEventError"]["diagnostic"],
        "native lookup responder panicked"
    );

    let codec = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_codec_failure(domain.clone()),
    )
    .await;
    assert_eq!(
        codec["portableEventError"]["name"],
        "PortableEventCodecError"
    );
    assert_eq!(codec["portableEventError"]["code"], "lookup/invalid-args");
    assert_eq!(
        codec["portableEventError"]["message"],
        "expected text Event arguments"
    );

    provider.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_projects_core_packet_and_missing_context_without_reclassification() {
    let root = Context::new();
    let calls = Arc::new(ListenerCalls::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(
            NativeListeners(calls.clone()),
            (),
        ))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-lifecycle").unwrap();
    let executor = start_v8(domain.clone());

    let invalid = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_core_packet_failure(domain.clone()),
    )
    .await;
    assert_eq!(invalid["portableEventError"]["kind"], "invalidPacket");
    assert_eq!(
        invalid["portableEventError"]["message"],
        "invalid portable Event packet: portable value packet contains an invalid reference"
    );
    assert_eq!(
        invalid["portableEventError"]["diagnostic"],
        "portable value packet contains an invalid reference"
    );
    assert_eq!(calls.first.load(Ordering::SeqCst), 0);

    let missing = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_missing_context(domain.clone()),
    )
    .await;
    let expected_stale = json!({
        "name": "PortableEventError",
        "kind": "staleGeneration",
        "message": "foreign handle generation is stale",
        "diagnostic": "the issuing plugin generation no longer admits Event operations"
    });
    assert_eq!(missing["portableEventError"], expected_stale);

    assert_eq!(calls.first.load(Ordering::SeqCst), 0);

    provider.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_listeners_use_core_query_waterfall_and_single_use_next() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-listeners").unwrap();
    let executor = start_v8(domain.clone());

    let query_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-query-listener", executor.clone());
    let query_definition = Plugin::prepare(
        &query_plugin,
        V8GuestConfig::portable_event_query_listener(domain.clone()),
    )
    .unwrap();
    let query = root
        .spawn(PreparedPlugin::from_input(query_plugin, query_definition))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 1);
    assert_eq!(
        Lookup::query(&root, "native".into()).await.unwrap(),
        QueryOutcome::Answer("v8:native".into())
    );
    query.dispose().await.unwrap();
    assert_eq!(
        Lookup::query(&root, "after-query-dispose".into())
            .await
            .unwrap(),
        QueryOutcome::Miss
    );

    let around_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-around-listener",
        executor.clone(),
    );
    let around_definition = Plugin::prepare(
        &around_plugin,
        V8GuestConfig::portable_event_around_listener(domain.clone(), false),
    )
    .unwrap();
    let around = root
        .spawn(PreparedPlugin::from_input(around_plugin, around_definition))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 1);
    let output = Lookup::waterfall(&root, "start".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "start:v8:tail:return");
    around.dispose().await.unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "after-around-dispose".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "after-around-dispose:tail"
    );

    let controlled_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-controlled-around",
        executor.clone(),
    );
    let controlled_definition = Plugin::prepare(
        &controlled_plugin,
        V8GuestConfig::portable_event_controlled_around_listener(domain.clone()),
    )
    .unwrap();
    let controlled = root
        .spawn(PreparedPlugin::from_input(
            controlled_plugin,
            controlled_definition,
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "controlled".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "controlled:v8:tail:removed:alreadyRemoved"
    );
    assert_eq!(
        Lookup::waterfall(&root, "removed".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "removed:tail"
    );
    controlled.dispose().await.unwrap();

    let double_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-double-next", executor.clone());
    let double_definition = Plugin::prepare(
        &double_plugin,
        V8GuestConfig::portable_event_around_listener(domain, true),
    )
    .unwrap();
    let double = root
        .spawn(PreparedPlugin::from_input(double_plugin, double_definition))
        .await
        .unwrap();
    let error = Lookup::waterfall(&root, "double".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(cordis_core::event::DispatchError::Invocation(failure)) =
        error
    else {
        panic!("expected one Core invocation failure")
    };
    assert!(failure.diagnostic().contains("portable/nextAlreadyUsed"));
    assert!(
        failure
            .diagnostic()
            .contains("continuation was already used")
    );
    double.dispose().await.unwrap();

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_next_tokens(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_query_domain_and_plain_throw_keep_distinct_kinds_and_exact_receipts() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-query-panic").unwrap();
    let executor = start_v8(domain.clone());

    let domain_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-query-domain", executor.clone());
    let domain_definition = Plugin::prepare(
        &domain_plugin,
        V8GuestConfig::portable_event_query_listener(domain.clone()),
    )
    .unwrap();
    let domain_fiber = root
        .spawn(PreparedPlugin::from_input(domain_plugin, domain_definition))
        .await
        .unwrap();
    let domain_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(domain_registration.len(), 1);
    let domain_error = Lookup::query(&root, "domain-v8-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(domain_failure)) =
        domain_error
    else {
        panic!("V8 query domain error lost its Core invocation failure")
    };
    assert_eq!(domain_failure.kind(), InvocationFailureKind::ReturnedError);
    let portable = domain_failure
        .portable_failure()
        .expect("explicit V8 domain failure");
    assert_eq!(portable.code, "lookup/v8-refused");
    assert_eq!(portable.message, "V8 responder refused the lookup");
    assert_eq!(
        domain_failure.registration_id(),
        Some(&domain_registration[0])
    );
    domain_fiber.dispose().await.unwrap();

    let plugin = ForeignPlugin::new("fixture/portable-event-v8-query-panic", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_query_panic_listener(domain),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let registrations = executor.portable_event_registrations().await.unwrap();
    assert_eq!(registrations.len(), 1);

    let error = Lookup::query(&root, "panic".into()).await.unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("V8 query runtime throw lost its Core invocation failure")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.diagnostic().contains("V8 query provider panic"));
    assert_eq!(failure.registration_id(), Some(&registrations[0]));

    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-restart-control").unwrap();
    let executor = start_v8(domain.clone());
    let plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-restart-control",
        executor.clone(),
    );
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_restart_probe_listener(domain),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let first = executor.portable_event_registrations().await.unwrap();
    assert_eq!(first.len(), 1);

    fiber.restart().await.unwrap();
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&json!({
            "portableEventListener": "restart-probe",
            "previousRegistration": "staleRegistration",
        }))
    );
    let second = executor.portable_event_registrations().await.unwrap();
    assert_eq!(second.len(), 1);
    assert_ne!(first[0], second[0]);
    assert_eq!(
        Lookup::waterfall(&root, "restart".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "restart:v8:tail:return"
    );

    fiber.dispose().await.unwrap();
    assert!(
        executor
            .portable_event_registrations()
            .await
            .unwrap()
            .is_empty()
    );
    executor.release_owner_lease().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelling_an_in_flight_v8_listener_releases_the_actor_and_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-cancel").unwrap();
    let executor = start_v8(domain.clone());

    let pending_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-pending-listener",
        executor.clone(),
    );
    let (pending_config, checkpoint) =
        V8GuestConfig::portable_event_pending_query_listener(domain.clone());
    let pending_definition = Plugin::prepare(&pending_plugin, pending_config).unwrap();
    let pending = root
        .spawn(PreparedPlugin::from_input(
            pending_plugin,
            pending_definition,
        ))
        .await
        .unwrap();

    let dispatch_root = root.clone();
    let dispatch =
        tokio::spawn(async move { Lookup::query(&dispatch_root, "pending".into()).await });
    tokio::time::timeout(Duration::from_secs(5), checkpoint.wait_entered())
        .await
        .expect("the V8 callback must enter before cancellation");

    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), pending.dispose())
        .await
        .expect("listener disposal must not wait on the cancelled Promise")
        .unwrap();

    let healthy_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-after-cancel", executor.clone());
    let healthy_definition = Plugin::prepare(
        &healthy_plugin,
        V8GuestConfig::portable_event_query_listener(domain),
    )
    .unwrap();
    let healthy = root
        .spawn(PreparedPlugin::from_input(
            healthy_plugin,
            healthy_definition,
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::query(&root, "healthy".into()).await.unwrap(),
        QueryOutcome::Answer("v8:healthy".into())
    );
    healthy.dispose().await.unwrap();

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_next_tokens(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelling_an_in_flight_v8_around_listener_releases_its_continuation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-around-cancel").unwrap();
    let executor = start_v8(domain.clone());

    let pending_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-pending-around-listener",
        executor.clone(),
    );
    let (pending_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let pending_definition = Plugin::prepare(&pending_plugin, pending_config).unwrap();
    let pending = root
        .spawn(PreparedPlugin::from_input(
            pending_plugin,
            pending_definition,
        ))
        .await
        .unwrap();

    let dispatch_root = root.clone();
    let dispatch = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "pending".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), checkpoint.wait_entered())
        .await
        .expect("the V8 Around callback must enter before caller cancellation");

    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), pending.dispose())
        .await
        .expect("Around listener disposal must join the cancelled continuation")
        .unwrap();

    let healthy_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-around-after-cancel",
        executor.clone(),
    );
    let healthy_definition = Plugin::prepare(
        &healthy_plugin,
        V8GuestConfig::portable_event_around_listener(domain, false),
    )
    .unwrap();
    let healthy = root
        .spawn(PreparedPlugin::from_input(
            healthy_plugin,
            healthy_definition,
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "healthy".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "healthy:v8:tail:return"
    );
    healthy.dispose().await.unwrap();

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_next_tokens(), 0);
    assert_eq!(terminal.live_portable_event_waterfalls(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}
