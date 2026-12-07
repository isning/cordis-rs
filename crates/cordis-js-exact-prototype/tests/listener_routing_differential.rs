//! Official listener registration and routing behavior through core EventStore.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8GuestConfig};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-listener-routing.json")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_once_prepend_and_routing_match_official_and_close_every_resource() {
    let official = oracle();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/listener-routing.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-listener-routing", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::listener_routing()).unwrap();
    let root = Context::new();

    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let first = executor.snapshot();
    assert_eq!(first.last_trace(), Some(&official["trace"]));
    assert_eq!(first.live_dispatch_sessions(), 0);
    assert_eq!(first.live_event_callbacks(), 0);
    assert_eq!(first.live_event_registrations(), 0);

    let generation = executor
        .take_generation_handles()
        .pop()
        .expect("listener activation publishes one generation handle");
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
    assert_eq!(restarted.live_dispatch_sessions(), 0);
    assert_eq!(restarted.live_event_callbacks(), 0);
    assert_eq!(restarted.live_event_registrations(), 0);

    fiber.dispose().await.unwrap();
    assert!(replacement.validate().is_err());
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_dispatch_sessions(), 0);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_event_registrations(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throwing_once_listener_fails_activation_at_the_guest_phase_without_poisoning_v8() {
    let official = oracle();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let failing = ForeignPlugin::new("fixture/v8-listener-routing-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&failing, V8GuestConfig::listener_routing_failure()).unwrap();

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
    assert_eq!(failed.live_dispatch_sessions(), 0);
    assert_eq!(failed.live_event_callbacks(), 0);
    assert_eq!(failed.live_event_registrations(), 0);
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

    let healthy = ForeignPlugin::new("fixture/v8-after-listener-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&healthy, V8GuestConfig::listener_routing()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let recovered = executor.snapshot();
    assert_eq!(recovered.last_trace(), Some(&official["trace"]));
    assert_eq!(recovered.live_context_handles(), 0);
    assert_eq!(recovered.live_dispatch_sessions(), 0);
    assert_eq!(recovered.live_event_callbacks(), 0);
    assert_eq!(recovered.live_event_registrations(), 0);
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();

    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_dispatch_sessions(), 0);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_event_registrations(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(feature = "test-support")]
async fn closed_once_response_channels_return_the_original_error_and_retire_exact_metadata() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new(
        "fixture/v8-listener-routing-send-failure",
        Arc::clone(&executor),
    );
    let definition =
        Plugin::prepare(&plugin, V8GuestConfig::listener_routing_send_failure()).unwrap();
    let root = Context::new();

    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&serde_json::json!([
            {
                "kind": "responder",
                "name": "Error",
                "message": "dispatch invocation retired",
                "errorPrototype": true
            },
            {
                "kind": "around",
                "name": "Error",
                "message": "dispatch invocation retired",
                "errorPrototype": true
            }
        ]))
    );
    let active = executor.snapshot();
    assert_eq!(active.live_dispatch_sessions(), 0);
    assert_eq!(active.live_event_callbacks(), 0);
    assert_eq!(active.live_event_registrations(), 0);

    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_event_registrations(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
