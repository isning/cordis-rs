//! Official bail/waterfall values remain V8-local while core owns dispatch.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8GuestConfig};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-bail-waterfall.json")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bail_uses_core_query_answer_and_miss_without_value_cloning() {
    let official = oracle();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/bail-waterfall.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-bail", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::bail()).unwrap();
    let root = Context::new();

    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["bail"]));
    assert_eq!(executor.snapshot().live_dispatch_sessions(), 0);
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
    assert_eq!(executor.snapshot().live_event_registrations(), 0);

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
async fn waterfall_uses_core_around_cursor_while_values_remain_v8_local() {
    let official = oracle();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-waterfall", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::waterfall()).unwrap();
    let root = Context::new();

    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&official["waterfall"])
    );
    assert_eq!(executor.snapshot().live_dispatch_sessions(), 0);
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
    assert_eq!(executor.snapshot().live_event_registrations(), 0);

    let generation = executor
        .take_generation_handles()
        .pop()
        .expect("waterfall activation publishes one generation handle");
    assert_eq!(generation.validate(), Ok(()));
    fiber.restart().await.unwrap();
    assert!(generation.validate().is_err());
    let replacement = executor
        .take_generation_handles()
        .pop()
        .expect("replacement publishes one fresh generation handle");
    assert_eq!(replacement.validate(), Ok(()));
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&official["waterfall"])
    );
    assert_eq!(executor.snapshot().live_instances(), 1);
    assert_eq!(executor.snapshot().live_dispatch_sessions(), 0);
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
    assert_eq!(executor.snapshot().live_event_registrations(), 0);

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
    assert_eq!(
        terminal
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
async fn unhandled_waterfall_rejection_fails_activation_without_poisoning_the_domain() {
    let official = oracle();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let failing = ForeignPlugin::new("fixture/v8-waterfall-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&failing, V8GuestConfig::waterfall_failure()).unwrap();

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

    let healthy = ForeignPlugin::new("fixture/v8-after-waterfall-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&healthy, V8GuestConfig::bail()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["bail"]));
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
