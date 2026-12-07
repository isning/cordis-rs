//! Official Around/`next()` single-use behavior through core-owned sessions.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorTerminal, V8GuestConfig};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-around-next.json")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unhandled_double_and_stale_next_fail_at_the_same_activation_phase() {
    let official = oracle();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();

    for (label, config, oracle_key) in [
        (
            "double",
            V8GuestConfig::around_next_double_failure(),
            "listener",
        ),
        (
            "stale",
            V8GuestConfig::around_next_stale_failure(),
            "after-dispose",
        ),
    ] {
        let plugin = ForeignPlugin::new(
            format!("fixture/v8-around-next-{label}"),
            Arc::clone(&executor),
        );
        let definition = Plugin::prepare(&plugin, config).unwrap();
        let error = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap_err();
        let diagnostic = error.to_string();
        let expected = &official["failures"][oracle_key];
        assert!(diagnostic.contains("activate"), "{diagnostic}");
        assert!(
            diagnostic.contains(expected["name"].as_str().unwrap())
                && diagnostic.contains(expected["message"].as_str().unwrap()),
            "{diagnostic}"
        );
        assert_eq!(executor.snapshot().live_instances(), 0);
        assert_eq!(executor.snapshot().live_next_tokens(), 0);
    }

    let healthy = ForeignPlugin::new("fixture/v8-around-next-recovery", Arc::clone(&executor));
    let definition = Plugin::prepare(&healthy, V8GuestConfig::around_next()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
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
    assert_eq!(snapshot.live_next_tokens(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_and_stale_next_match_official_without_guest_cursor_authority() {
    let official = oracle();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/around-next.mjs")).to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );

    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-around-next", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::around_next()).unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_eq!(executor.snapshot().live_next_tokens(), 3);
    let generation = executor
        .take_generation_handles()
        .pop()
        .expect("Around workload publishes one generation handle");
    assert_eq!(generation.validate(), Ok(()));

    fiber.restart().await.unwrap();
    assert!(generation.validate().is_err());
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_eq!(executor.snapshot().live_next_tokens(), 3);
    let replacement = executor
        .take_generation_handles()
        .pop()
        .expect("restart publishes one fresh generation handle");
    assert_eq!(replacement.validate(), Ok(()));

    fiber.dispose().await.unwrap();
    assert!(replacement.validate().is_err());
    assert_eq!(executor.snapshot().live_next_tokens(), 0);
    executor.shutdown().await.unwrap();
    assert_terminal_zero(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
