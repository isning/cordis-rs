//! Public JavaScript `use` and `inject` project real core-owned child Fibers.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/child-registry").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-child-registry.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>) -> PreparedPlugin {
    prepared_with(executor, V8GuestConfig::child_registry(domain()))
}

fn prepared_with(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/child-registry", Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_child_apply_matches_the_official_failed_fiber_and_terminal_cleanup() {
    let official = oracle();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fiber = root
        .spawn(prepared_with(
            &executor,
            V8GuestConfig::child_registry_failure(domain()),
        ))
        .await
        .unwrap();

    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&official["failureTrace"])
    );
    assert_eq!(executor.snapshot().created_child_fibers(), 1);
    assert_eq!(executor.snapshot().live_child_fibers(), 0);
    assert_projection_resources_released(&executor);

    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

fn assert_terminal_zero(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_child_fibers(), 0);
    assert_eq!(snapshot.retained_child_records(), 0);
    assert_eq!(snapshot.retained_registry_identities(), 0);
    assert_eq!(snapshot.js_registry_runtime_projections(), 0);
    assert_eq!(snapshot.js_child_fiber_projections(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

fn assert_projection_resources_released(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_child_fibers(), 0);
    assert_eq!(snapshot.retained_child_records(), 0);
    assert_eq!(snapshot.retained_registry_identities(), 0);
    assert_eq!(snapshot.js_registry_runtime_projections(), 0);
    assert_eq!(snapshot.js_child_fiber_projections(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn use_and_inject_match_the_official_registry_trace_with_real_child_fibers() {
    let official = oracle();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/child-registry.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fiber = root.spawn(prepared(&executor)).await.unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_eq!(executor.snapshot().created_child_fibers(), 3);
    assert_projection_resources_released(&executor);

    for cycle in 1..=16 {
        fiber.restart().await.unwrap();
        assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
        assert_eq!(executor.snapshot().created_child_fibers(), 3 * (cycle + 1));
        assert_projection_resources_released(&executor);
    }

    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_bound_registry_owns_nested_start_and_disposal() {
    use cordis_js_exact_prototype::{V8EnvironmentProfile, V8PackageModulePlugin};
    use deno_core::ModuleSpecifier;

    let domain = domain();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let package = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/context-bound-registry");
    let package = ModuleSpecifier::from_directory_path(package).unwrap();
    let config = V8GuestConfig::package_module_plugin(
        domain,
        V8PackageModulePlugin::from_filesystem_package(package.to_string()),
    );
    let root = Context::new();
    let fiber = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        root.spawn(prepared_with(&executor, config)),
    )
    .await
    .expect("nested registry activation must settle")
    .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().created_child_fibers(), 8);
    assert_projection_resources_released(&executor);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_terminal_zero(&executor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_rolls_back_pending_children_orders_updates_and_retires_realms() {
    use cordis_js_exact_prototype::{V8EnvironmentProfile, V8PackageModulePlugin};
    use deno_core::ModuleSpecifier;

    let domain = domain();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let package = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/registry-lifecycle");
    let package = ModuleSpecifier::from_directory_path(package).unwrap();
    let config = V8GuestConfig::package_module_plugin(
        domain,
        V8PackageModulePlugin::from_filesystem_package(package.to_string()),
    );
    let root = Context::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let fiber = root.spawn(prepared_with(&executor, config)).await.unwrap();
        assert_eq!(fiber.state(), FiberState::Active);
        assert_eq!(executor.snapshot().created_child_fibers(), 65);
        assert_projection_resources_released(&executor);
        assert_eq!(
            executor
                .call_service_json(&fiber, "registry-spawner", "spawn", Vec::new())
                .await
                .unwrap(),
            2,
        );
        assert_eq!(root.runtime_snapshot().fibers().len(), 4);
        fiber.dispose().await.unwrap();
        executor.release_owner_lease().await.unwrap();
    })
    .await
    .expect("registry lifecycle must settle");

    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    let snapshot = executor.snapshot();
    let ledger = snapshot.terminal_domain_ledger();
    for field in [
        "childRealms",
        "childFibers",
        "foreignContexts",
        "effectGenerations",
        "effectCallbacks",
        "effectChildren",
        "eventCallbacks",
        "eventHubs",
        "environmentTimerOwners",
        "jsChildProjections",
        "jsRegistryProjections",
    ] {
        assert_eq!(ledger[field], 0, "{field}: {ledger}");
    }
}
