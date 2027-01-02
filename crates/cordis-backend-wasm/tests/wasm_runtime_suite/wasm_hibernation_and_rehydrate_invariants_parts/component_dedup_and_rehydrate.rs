use super::*;

cordis_test! {
async fn content_hash_weak_dedup_shares_compiled_component_and_releases_on_drop() {
    let executor = WasmtimeExecutor::new().expect("create executor");
    let bytes: Arc<[u8]> = Arc::from(build_stateful_wit_component("wasm.ded1", true));

    assert_eq!(executor.cached_component_count(), 0);

    let comp1 = executor
        .get_or_compile_component(Arc::clone(&bytes))
        .await
        .expect("first compile");
    assert_eq!(executor.cached_component_count(), 1);

    let comp2 = executor
        .get_or_compile_component(Arc::clone(&bytes))
        .await
        .expect("second compile should hit Weak<Component> dedup cache");
    assert!(
        Arc::ptr_eq(&comp1, &comp2),
        "identical Wasm bytes must share one compiled Arc<Component>"
    );
    assert_eq!(executor.cached_component_count(), 1);

    drop(comp1);
    assert_eq!(
        executor.cached_component_count(),
        1,
        "component must remain cached while one Arc<Component> is still alive"
    );

    drop(comp2);
    assert_eq!(
        executor.cached_component_count(),
        0,
        "Weak<Component> dedup entry must release once all instances drop"
    );
}

async fn opt_in_hibernation_and_rehydrate_preserves_host_bindings_while_protecting_stateful_plugins()
 {
    let executor = WasmtimeExecutor::new().expect("create executor");
    let root = CoreContext::new();

    // 1. Opt-in hibernatable plugin WITH WIT `rehydrate()` export.
    let hib_bytes = build_stateful_wit_component("wasm.hib1", true);
    let hib_def =
        WasmComponentDefinition::from_bytes("e4.hibernatable", "e4.hibernatable", hib_bytes)
            .expect("valid hibernatable def")
            .with_authority(standard_test_authority("e4.hibernatable", &[]))
            .with_hibernatable(true);

    // 2. Non-hibernatable stateful plugin (default `hibernatable = false`).
    let stateful_bytes = build_stateful_wit_component("wasm.stf1", true);
    let stateful_def =
        WasmComponentDefinition::from_bytes("e4.stateful", "e4.stateful", stateful_bytes)
            .expect("valid stateful def")
            .with_authority(standard_test_authority("e4.stateful", &[]));

    // 3. Plugin missing mandatory WIT 0.4.0 `rehydrate()` export MUST fail closed at instantiate time.
    let no_rehydrate_bytes = build_stateful_wit_component("wasm.nrh1", false);
    let no_rehydrate_def = WasmComponentDefinition::from_bytes(
        "e4.no-rehydrate",
        "e4.no-rehydrate",
        no_rehydrate_bytes,
    )
    .expect("valid no-rehydrate def")
    .with_authority(standard_test_authority("e4.no-rehydrate", &[]))
    .with_hibernatable(true);

    let hib_handle = root
        .spawn(executor.prepare_plugin(hib_def).expect("prepare hib"))
        .await
        .expect("spawn hib");
    let stateful_handle = root
        .spawn(
            executor
                .prepare_plugin(stateful_def)
                .expect("prepare stateful"),
        )
        .await
        .expect("spawn stateful");
    let missing_rehydrate_err = root
        .spawn(
            executor
                .prepare_plugin(no_rehydrate_def)
                .expect("prepare no_rehydrate"),
        )
        .await
        .expect_err("component missing mandatory WIT 0.4.0 rehydrate export must fail closed at instantiate time");
    assert!(
        missing_rehydrate_err.to_string().contains("rehydrate")
            || missing_rehydrate_err.to_string().contains("instantiate")
            || missing_rehydrate_err.to_string().contains("trapped"),
        "expected instantiate-time trap for missing rehydrate, got: {missing_rehydrate_err}"
    );

    assert_eq!(executor.live_store_count(), 2);
    assert_eq!(executor.hibernated_plugin_count(), 0);

    let (bridge_fiber, host_ctx) = capture_foreign_context(&root).await;
    let hib_contract = PortableContract::new(
        "cordis.portable",
        "codec-v1",
        "wasm.hib1",
        "1.0.0",
        [0u8; 32],
    )
    .expect("valid contract");
    let stf_contract = PortableContract::new(
        "cordis.portable",
        "codec-v1",
        "wasm.stf1",
        "1.0.0",
        [0u8; 32],
    )
    .expect("valid contract");
    let hib_svc = bind_codec_service(
        &host_ctx,
        &ServiceName::new("wasm.hib1"),
        &hib_contract,
        &CodecSet::new([CodecId::Json]),
    )
    .expect("bind hibernatable service");
    let stateful_svc = bind_codec_service(
        &host_ctx,
        &ServiceName::new("wasm.stf1"),
        &stf_contract,
        &CodecSet::new([CodecId::Json]),
    )
    .expect("bind stateful service");

    // Pre-hibernation calls: both are freshly activated (`rehydrated = 0`, `calls = 1`).
    assert_eq!(
        hib_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 1]
    );
    assert_eq!(
        stateful_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 1]
    );

    // Trigger idle hibernation: ONLY the opt-in plugin (`hibernatable = true`) is evicted.
    let evicted = executor.hibernate_idle_plugins(Duration::ZERO).await;
    assert_eq!(
        evicted, 1,
        "only plugins with hibernatable=true may be hibernated"
    );
    assert_eq!(executor.live_store_count(), 1);
    assert_eq!(executor.hibernated_plugin_count(), 1);

    // Non-hibernatable stateful plugin kept its in-memory state.
    assert_eq!(
        stateful_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 2],
        "non-hibernatable stateful plugin must NEVER be evicted"
    );

    // Invoking the hibernated plugin's existing host service binding wakes it via `rehydrate()`.
    assert_eq!(
        hib_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![1, 1],
        "waking hibernated plugin must invoke rehydrate() and preserve host service bindings"
    );
    assert_eq!(executor.live_store_count(), 2);
    assert_eq!(executor.hibernated_plugin_count(), 0);

    // Subsequent call runs against the now-live rehydrated Store.
    assert_eq!(
        hib_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![1, 2]
    );

    // Second hibernate -> wake cycle works cleanly as well.
    assert_eq!(executor.hibernate_idle_plugins(Duration::ZERO).await, 1);
    assert_eq!(executor.live_store_count(), 1);
    assert_eq!(
        hib_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![1, 1]
    );

    hib_handle.dispose().await.expect("dispose hib");
    stateful_handle.dispose().await.expect("dispose stateful");
    assert_eq!(executor.live_store_count(), 0);
    assert_eq!(executor.hibernated_plugin_count(), 0);
    bridge_fiber.dispose().await.expect("dispose bridge fiber");
}
}
