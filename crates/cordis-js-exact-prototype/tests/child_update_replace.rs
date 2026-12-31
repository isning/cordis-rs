//! Public child lifecycle mutation matches the unchanged official Cordis oracle.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/child-update-replace").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../artifacts/official-child-update-replace.json"
    ))
    .unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/child-update-replace", Arc::clone(executor));
    let definition =
        Plugin::prepare(&plugin, V8GuestConfig::child_update_replace(domain())).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_restart_and_replace_match_official_identity_order_failure_and_recovery() {
    let official = oracle();
    let source_sha = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/child-update-replace.mjs"
    ))
    .to_hex();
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
    let parent = root.spawn(prepared(&executor)).await.unwrap();

    assert_eq!(parent.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_eq!(executor.snapshot().created_child_fibers(), 6);
    assert_eq!(executor.snapshot().live_child_fibers(), 0);
    assert_eq!(executor.snapshot().retained_child_records(), 0);
    assert!(executor.snapshot().retained_registry_identities() > 0);
    assert!(executor.snapshot().js_registry_runtime_projections() > 0);
    assert_eq!(executor.snapshot().js_child_fiber_projections(), 0);

    parent.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_domain_leases(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_child_fibers(), 0);
    assert_eq!(terminal.retained_child_records(), 0);
    assert_eq!(terminal.retained_registry_identities(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
