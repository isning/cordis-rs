//! Official event-mode behavior through a core-owned dispatch session on V8.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8GuestConfig};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emit_parallel_and_serial_match_the_official_runtime_and_close_every_resource() {
    let executor = Arc::new(V8ActorExecutor::start().expect("V8 actor starts"));
    let plugin = ForeignPlugin::new("fixture/v8-event-modes", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::event_modes())
        .expect("the event-mode fixture prepares");
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("the unchanged fixture activates");

    assert_eq!(fiber.state(), FiberState::Active);
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-event-modes-trace.json")).unwrap();
    let fixture_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/event-modes.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(fixture_sha.as_str())
    );
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.last_trace(), Some(&official["trace"]));
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
    assert_eq!(
        snapshot
            .events()
            .iter()
            .map(|event| event.phase())
            .collect::<Vec<_>>(),
        [
            V8ActorPhase::DomainStarted,
            V8ActorPhase::InstanceAllocated,
            V8ActorPhase::ActivationStarted,
            V8ActorPhase::TaskCompleted,
        ]
    );

    let generation = executor
        .take_generation_handles()
        .pop()
        .expect("activation issues one exact-generation probe");
    assert_eq!(generation.validate(), Ok(()));
    fiber
        .restart()
        .await
        .expect("restart creates a fresh generation");
    assert!(generation.validate().is_err());
    let replacement = executor
        .take_generation_handles()
        .pop()
        .expect("replacement activation issues one fresh probe");
    assert_eq!(replacement.validate(), Ok(()));
    let restarted = executor.snapshot();
    assert_eq!(restarted.last_trace(), Some(&official["trace"]));
    assert_eq!(restarted.live_instances(), 1);
    assert_eq!(restarted.live_dispatch_sessions(), 0);
    assert_eq!(restarted.live_event_callbacks(), 0);
    assert_eq!(restarted.live_event_registrations(), 0);

    fiber
        .dispose()
        .await
        .expect("Fiber disposal closes V8 instance");
    assert!(generation.validate().is_err());
    assert!(replacement.validate().is_err());
    executor
        .shutdown()
        .await
        .expect("actor reaches terminal close");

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
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(
        snapshot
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
