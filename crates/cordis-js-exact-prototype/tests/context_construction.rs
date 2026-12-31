//! Explicit JavaScript Context construction projects independent core Runtimes.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/context-construction").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../artifacts/official-context-construction.json"
    ))
    .unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, fail: bool, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let config = if fail {
        V8GuestConfig::context_construction_failure(domain())
    } else {
        V8GuestConfig::context_construction(domain())
    };
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn assert_terminal_zero(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_explicit_runtimes(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_contexts_are_distinct_core_runtimes_until_the_guest_generation_closes() {
    let official = oracle();
    let source_sha = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/context-construction.mjs"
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
    let fiber = root
        .spawn(prepared(&executor, false, "fixture/context-construction"))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let first = executor.snapshot();
    assert_eq!(first.last_trace(), Some(&official["success"]));
    assert_eq!(first.live_explicit_runtimes(), 3);
    assert_eq!(first.live_context_handles(), 9);
    assert_eq!(first.created_explicit_runtimes(), 3);
    let stale = executor.take_generation_handles().pop().unwrap();

    fiber.restart().await.unwrap();
    assert!(stale.validate().is_err());
    let restarted = executor.snapshot();
    assert_eq!(
        restarted.completed_traces()[first.completed_traces().len()..].last(),
        Some(&official["success"])
    );
    assert_eq!(restarted.live_explicit_runtimes(), 3);
    assert_eq!(restarted.live_context_handles(), 9);
    assert_eq!(restarted.created_explicit_runtimes(), 6);

    fiber.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_explicit_runtimes(), 0);
    assert_eq!(executor.snapshot().live_context_handles(), 0);
    executor.release_owner_lease().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn construction_failure_reclaims_owned_runtimes_and_a_fresh_instance_recovers() {
    let official = oracle();
    assert_eq!(official["recoveryMatches"].as_bool(), Some(true));
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();

    let error = root
        .spawn(prepared(
            &executor,
            true,
            "fixture/context-construction-failure",
        ))
        .await
        .unwrap_err();
    let expected = &official["failure"];
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(expected["phase"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["name"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["message"].as_str().unwrap()));
    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_instances(), 0);
    assert_eq!(failed.live_explicit_runtimes(), 0);
    assert_eq!(failed.live_context_handles(), 0);
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );

    let fiber = root
        .spawn(prepared(
            &executor,
            false,
            "fixture/context-construction-recovery",
        ))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().last_trace(), Some(&official["success"]));
    assert_eq!(executor.snapshot().live_explicit_runtimes(), 3);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
