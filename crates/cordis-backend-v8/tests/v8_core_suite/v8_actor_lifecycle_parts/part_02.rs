
cordis_test! {
    timeout_ms = 60_000,
    async fn denied_environment_import_reports_profile_phase_and_terminal() {
    let official: Value =
        serde_json::from_str(include_str!("../../../artifacts/official-tla-dynamic.json")).unwrap();
    let expected = &official["failure"];
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-tla-dynamic-denied", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::tla_dynamic_denied()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(expected["phase"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["name"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["message"].as_str().unwrap()));
    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_domains(), 1);
    assert_eq!(failed.live_instances(), 0);
    assert!(failed.events().iter().any(|event| {
        event.phase() == V8ActorPhase::TaskFailed
            && event
                .diagnostic()
                .is_some_and(|value| value.contains(expected["message"].as_str().unwrap()))
    }));
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );
    assert_eq!(
        expected["terminal"].as_str(),
        Some("instance-closed-domain-running")
    );

    executor.shutdown().await.unwrap();
    assert_actor_resources_zero(&executor);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn unsupported_private_cordis_source_import_fails_at_module_resolution() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-private-cordis-import", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::private_cordis_import()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("module-resolution"));
    assert!(diagnostic.contains("cordis/lib/index.js"));
    assert!(!diagnostic.contains("unexpectedly resolved"));

    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_domains(), 1);
    assert_eq!(failed.live_instances(), 0);
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );

    executor.shutdown().await.unwrap();
    assert_actor_resources_zero(&executor);
}
}

fn assert_actor_resources_zero(executor: &V8ActorExecutor) {
    let terminal = executor.snapshot();
    assert!(matches!(
        terminal.terminal(),
        V8ActorTerminal::Closed | V8ActorTerminal::Interrupted
    ));
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

fn actor_identity() -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(
        "r5-v8-actor",
        "@r5/cordis-exact-fixtures",
        None,
        Sha256Digest::parse_hex(
            "2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824",
        )
            .unwrap(),
        "<t025-selected-fixture-probe>",
        selected_fixture_digest(),
        "v8-actor",
        "cordis-js-v8@1",
        "cordis@4.0.0-rc.13-selected",
        "minimal-ecmascript",
    )
    .unwrap()
}

fn selected_fixture_digest() -> Sha256Digest {
    let mut bytes = Vec::new();
    for source in [
        include_bytes!("../../../fixtures/scenarios/context.mjs").as_slice(),
        include_bytes!("../../../fixtures/scenarios/modules.mjs").as_slice(),
        include_bytes!("../../../fixtures/modules/cycle-a.mjs").as_slice(),
        include_bytes!("../../../fixtures/modules/cycle-b.mjs").as_slice(),
        include_bytes!("../../../fixtures/modules/singleton.mjs").as_slice(),
        include_bytes!("../../../fixtures/modules/tla.mjs").as_slice(),
    ] {
        bytes.extend_from_slice(&(source.len() as u64).to_be_bytes());
        bytes.extend_from_slice(source);
    }
    cordis_package::sha256_of(&bytes)
}

async fn wait_for_admitted_then_removed(
    observed: &mut tokio::sync::mpsc::UnboundedReceiver<(ResidencyChange, cordis_core::FiberId)>,
) {
    let mut admitted = Vec::new();
    let mut removed = Vec::new();
    loop {
        let (change, fiber) = observed.recv().await.unwrap();
        match change {
            ResidencyChange::Admitted => admitted.push(fiber),
            ResidencyChange::Removed => removed.push(fiber),
        }
        if admitted
            .iter()
            .any(|admitted| removed.iter().any(|removed| removed == admitted))
        {
            return;
        }
    }
}
