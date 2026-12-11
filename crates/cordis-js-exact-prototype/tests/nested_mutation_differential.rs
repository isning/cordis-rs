//! Official nested dispatch and listener mutation through core-owned cursors.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8GuestConfig};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-nested-mutation.json")).unwrap()
}

fn assert_no_guest_resources(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
}

fn assert_terminal_zero(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_dispatch_and_listener_mutation_match_official_across_event_modes() {
    let official = oracle();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/nested-mutation.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-nested-mutation", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::nested_mutation()).unwrap();
    let root = Context::new();

    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let first = executor.snapshot();
    assert_eq!(first.last_trace(), Some(&official["trace"]));
    assert_no_guest_resources(&executor);

    let generation = executor
        .take_generation_handles()
        .pop()
        .expect("mutation activation publishes one generation handle");
    assert_eq!(generation.validate(), Ok(()));
    fiber.restart().await.unwrap();
    assert!(generation.validate().is_err());
    let replacement = executor
        .take_generation_handles()
        .pop()
        .expect("restart publishes one fresh generation handle");
    assert_eq!(replacement.validate(), Ok(()));
    let restarted = executor.snapshot();
    assert_eq!(
        restarted.completed_traces()[first.completed_traces().len()..].last(),
        Some(&official["trace"])
    );
    assert_eq!(restarted.live_instances(), 1);
    assert_no_guest_resources(&executor);

    fiber.dispose().await.unwrap();
    assert!(replacement.validate().is_err());
    executor.shutdown().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(
        executor
            .snapshot()
            .events()
            .iter()
            .map(|event| event.phase())
            .collect::<Vec<_>>(),
        [
            V8ActorPhase::DomainStarted,
            V8ActorPhase::InstanceAllocated,
            V8ActorPhase::ActivationStarted,
            V8ActorPhase::TaskCompleted,
            V8ActorPhase::InstanceClosed,
            V8ActorPhase::InstanceAllocated,
            V8ActorPhase::ActivationStarted,
            V8ActorPhase::TaskCompleted,
            V8ActorPhase::InstanceClosed,
            V8ActorPhase::DomainClosed,
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutation_failure_closes_the_instance_and_a_fresh_generation_recovers() {
    let official = oracle();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let failing = ForeignPlugin::new("fixture/v8-nested-mutation-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&failing, V8GuestConfig::nested_mutation_failure()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(failing, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("activate"), "{diagnostic}");
    assert!(
        diagnostic.contains(official["terminalFailure"]["name"].as_str().unwrap())
            && diagnostic.contains(official["terminalFailure"]["message"].as_str().unwrap()),
        "{diagnostic}"
    );
    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_domains(), 1);
    assert_eq!(failed.live_instances(), 0);
    assert_eq!(failed.live_context_handles(), 0);
    assert_no_guest_resources(&executor);
    assert!(failed.events().iter().any(|event| {
        event.phase() == V8ActorPhase::TaskFailed
            && event.diagnostic().is_some_and(|diagnostic| {
                diagnostic.contains(official["terminalFailure"]["message"].as_str().unwrap())
            })
    }));
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );

    let healthy = ForeignPlugin::new("fixture/v8-after-mutation-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&healthy, V8GuestConfig::nested_mutation()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_no_guest_resources(&executor);

    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
