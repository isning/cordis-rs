//! Official Event error values remain V8-local while core owns dispatch truth.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8GuestConfig};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-event-errors.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn assert_dispatch_quiescent(executor: &V8ActorExecutor) {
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
    assert_dispatch_quiescent(executor);
    assert_eq!(snapshot.live_next_tokens(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synchronous_asynchronous_and_aggregate_event_failures_match_official() {
    let official = oracle();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/event-errors.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let fiber = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::event_errors(),
            "fixture/v8-event-errors",
        ))
        .await
        .unwrap();

    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_dispatch_quiescent(&executor);
    assert_eq!(executor.snapshot().live_next_tokens(), 1);
    let stale = executor.take_generation_handles().pop().unwrap();

    fiber.restart().await.unwrap();
    assert!(stale.validate().is_err());
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_dispatch_quiescent(&executor);
    assert_eq!(executor.snapshot().live_next_tokens(), 1);

    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unhandled_aggregate_rejection_fails_activation_and_a_peer_recovers() {
    let official = oracle();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let error = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::event_errors_failure(),
            "fixture/v8-event-errors-failure",
        ))
        .await
        .unwrap_err();
    let expected = &official["terminalFailure"];
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("activate"), "{diagnostic}");
    assert!(
        diagnostic.contains(expected["name"].as_str().unwrap())
            && diagnostic.contains(expected["message"].as_str().unwrap()),
        "{diagnostic}"
    );
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_dispatch_quiescent(&executor);
    assert_eq!(executor.snapshot().live_next_tokens(), 0);
    assert!(executor.snapshot().events().iter().any(|event| {
        event.phase() == V8ActorPhase::TaskFailed
            && event.diagnostic().is_some_and(|diagnostic| {
                diagnostic.contains(expected["message"].as_str().unwrap())
            })
    }));

    let healthy = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::event_errors(),
            "fixture/v8-event-errors-recovery",
        ))
        .await
        .unwrap();
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    healthy.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
