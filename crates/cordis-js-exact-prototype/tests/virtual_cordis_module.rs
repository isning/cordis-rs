//! Bare `cordis` resolves to the Rust-owned Host facade, never the JS kernel.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/virtual-cordis").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-virtual-cordis.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_cordis_uses_one_host_facade_and_preserves_official_namespace_identity() {
    let oracle = oracle();
    let fixture_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/virtual-cordis.mjs")).to_hex();
    let facade_sha = Sha256Digest::of(include_bytes!("../src/host.js")).to_hex();
    assert_eq!(oracle["fixtureSha256"].as_str(), Some(fixture_sha.as_str()));
    assert_eq!(
        oracle["hostFacadeSha256"].as_str(),
        Some(facade_sha.as_str())
    );
    assert_ne!(oracle["hostFacadeSha256"], oracle["officialKernelSha256"]);

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fiber = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::virtual_cordis(domain()),
            "fixture/virtual-cordis",
        ))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&oracle["success"]));
    assert_eq!(executor.snapshot().host_facade_evaluations(), 1);
    assert_eq!(executor.snapshot().live_context_handles(), 1);
    assert_eq!(executor.snapshot().live_explicit_runtimes(), 1);
    let stale = executor.take_generation_handles().pop().unwrap();

    fiber.restart().await.unwrap();
    assert!(stale.validate().is_err());
    assert_eq!(executor.snapshot().host_facade_evaluations(), 1);
    assert_eq!(
        executor.snapshot().completed_traces(),
        &[oracle["success"].clone(), oracle["success"].clone()]
    );

    executor.release_owner_lease().await.unwrap();
    fiber.dispose().await.unwrap();
    assert_terminal_zero(&executor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn facade_guest_error_keeps_official_error_and_closes_only_its_instance() {
    let oracle = oracle();
    let expected = &oracle["failure"];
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
            V8GuestConfig::virtual_cordis_failure(domain()),
            "fixture/virtual-cordis-failure",
        ))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(expected["phase"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["name"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["message"].as_str().unwrap()));
    let failed = executor.snapshot();
    assert_eq!(failed.host_facade_evaluations(), 1);
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_instances(), 0);
    assert_eq!(failed.live_domain_leases(), 1);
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

    executor.release_owner_lease().await.unwrap();
    assert_terminal_zero(&executor);
}

fn assert_terminal_zero(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_explicit_runtimes(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
    assert_eq!(snapshot.host_facade_evaluations(), 1);
}
