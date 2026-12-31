//! Child lifecycle cleanup matches the unchanged official Cordis oracle.

use cordis_core::{Context, FiberState, HarnessMember, HarnessShutdown, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/lifecycle-cleanup").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-lifecycle-cleanup.json")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_child_lifecycle_uses_core_owned_cleanup_and_matches_official() {
    let official = oracle();
    let source_sha = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/lifecycle-cleanup.mjs"
    ))
    .to_hex();
    assert_eq!(official["fixtureSha256"], source_sha);

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/lifecycle-cleanup", Arc::clone(&executor));
    let definition =
        Plugin::prepare(&plugin, V8GuestConfig::child_lifecycle_cleanup(domain())).unwrap();
    let parent = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    assert_eq!(parent.state(), FiberState::Active);
    let snapshot = executor.snapshot();
    let actual = snapshot
        .last_trace()
        .expect("guest publishes lifecycle evidence");
    for field in ["trace", "outcomes", "terminal"] {
        assert_eq!(actual[field], official["trace"][field], "{field}");
    }
    assert_eq!(snapshot.live_effect_callbacks(), 2);
    assert_eq!(snapshot.live_effect_children(), 2);
    assert_eq!(snapshot.live_child_fibers(), 0);

    let receipt = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        HarnessShutdown::new(vec![HarnessMember::new(0, parent)], vec![]).run(),
    )
    .await
    .expect("both cleanup children must start before either can finish");
    let [member] = receipt.members.as_slice() else {
        panic!("expected exactly one stopped Fiber: {receipt:?}");
    };
    assert_eq!(member.final_state, FiberState::Disposed);
    let [failure] = member.cleanup.as_slice() else {
        panic!(
            "expected the EffectGroup cleanup failure: {:?}",
            member.cleanup
        );
    };
    assert_eq!(
        failure.diagnostic,
        "effect group cleanup failed: V8 guest cleanup failed: concurrent-child-last; V8 guest cleanup failed: concurrent-child-first"
    );
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_effect_callbacks(), 0);
    assert_eq!(terminal.live_effect_children(), 0);
    assert_eq!(terminal.live_child_fibers(), 0);
    assert_eq!(terminal.retained_child_records(), 0);
    assert_eq!(terminal.retained_registry_identities(), 0);
    assert_eq!(terminal.js_registry_runtime_projections(), 0);
    assert_eq!(terminal.js_child_fiber_projections(), 0);
    println!(
        "oracle_outcomes={} cleanup={:?} terminal_domains=0",
        actual["outcomes"].as_array().unwrap().len(),
        failure.diagnostic,
    );
}
