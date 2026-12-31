//! Public guest Error values remain V8-local across Event, Config and cleanup paths.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/error-shapes").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-error-shapes.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::error_shapes(domain())).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn assert_quiescent(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
    assert_eq!(snapshot.live_next_tokens(), 0);
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_child_fibers(), 0);
    assert_eq!(snapshot.retained_child_records(), 0);
    assert_eq!(snapshot.retained_registry_identities(), 0);
    assert_eq!(snapshot.js_registry_runtime_projections(), 0);
    assert_eq!(snapshot.js_child_fiber_projections(), 0);
    assert_eq!(snapshot.live_prepared_configs(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_error_descriptors_identity_and_containment_match_official() {
    let official = oracle();
    let digest =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/error-shapes.mjs")).to_hex();
    assert_eq!(official["fixtureSha256"].as_str(), Some(digest.as_str()));

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fiber = root
        .spawn(prepared(&executor, "fixture/error-shapes"))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_quiescent(&executor);

    let stale = executor.take_generation_handles().pop().unwrap();
    fiber.restart().await.unwrap();
    assert!(stale.validate().is_err());
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_quiescent(&executor);

    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_quiescent(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
