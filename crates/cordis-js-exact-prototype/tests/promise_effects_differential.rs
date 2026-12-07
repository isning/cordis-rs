//! Official disposer and Promise Effect semantics stay core-owned.

#[cfg(feature = "test-support")]
#[path = "support/t109.rs"]
mod t109;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8GuestConfig, V8PromiseEffectMode,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-promise-effects.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, mode: V8PromiseEffectMode) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/v8-promise-effects", Arc::clone(executor));
    let input = Plugin::prepare(&plugin, V8GuestConfig::promise_effects(mode)).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn trace_delta(executor: &V8ActorExecutor, offset: &mut usize) -> Value {
    let snapshot = executor.snapshot();
    let trace = snapshot
        .last_trace()
        .and_then(Value::as_array)
        .expect("the Promise Effect workload records one array trace");
    let delta = trace[*offset..].to_vec();
    *offset = trace.len();
    Value::Array(delta)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_disposer_and_promise_effect_trace_is_exact() {
    let oracle = oracle();
    let fixture_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/promise-effects.mjs")).to_hex();
    assert_eq!(oracle["fixtureSha256"].as_str(), Some(fixture_sha.as_str()));

    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let mut offset = 0;
    let active = root
        .spawn(prepared(&executor, V8PromiseEffectMode::Success))
        .await
        .unwrap();
    assert_eq!(active.state(), FiberState::Active);
    assert_eq!(
        trace_delta(&executor, &mut offset),
        oracle["checkpoints"][0]["trace"]
    );
    assert_eq!(executor.snapshot().live_effect_callbacks(), 5);
    assert_eq!(executor.snapshot().live_effect_children(), 4);
    assert_eq!(executor.snapshot().live_effect_tokens(), 5);

    active.restart().await.unwrap();
    assert_eq!(active.state(), FiberState::Active);
    assert_eq!(
        trace_delta(&executor, &mut offset),
        oracle["checkpoints"][1]["trace"]
    );
    assert_eq!(executor.snapshot().live_effect_callbacks(), 5);
    assert_eq!(executor.snapshot().live_effect_children(), 4);
    assert_eq!(executor.snapshot().live_effect_tokens(), 5);

    active.dispose().await.unwrap();
    assert_eq!(active.state(), FiberState::Disposed);
    assert_eq!(
        trace_delta(&executor, &mut offset),
        oracle["checkpoints"][2]["trace"]
    );
    assert_eq!(executor.snapshot().live_effect_callbacks(), 0);
    assert_eq!(executor.snapshot().live_effect_children(), 0);
    assert_eq!(executor.snapshot().live_effect_tokens(), 0);

    for (index, mode) in [V8PromiseEffectMode::Throw, V8PromiseEffectMode::Reject]
        .into_iter()
        .enumerate()
    {
        let failure = &oracle["failures"][index];
        let error = root.spawn(prepared(&executor, mode)).await.unwrap_err();
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("V8 guest activate failed")
                && diagnostic.contains(failure["message"].as_str().unwrap()),
            "{diagnostic}"
        );
        assert_eq!(trace_delta(&executor, &mut offset), failure["trace"]);
        assert_eq!(
            root.runtime_snapshot()
                .fibers()
                .iter()
                .filter(|fiber| fiber.role() == cordis_core::lifecycle::FiberRole::Ordinary)
                .count(),
            0
        );
        let snapshot = executor.snapshot();
        assert_eq!(snapshot.terminal(), V8ActorTerminal::Running);
        assert_eq!(snapshot.live_instances(), 0);
        assert_eq!(snapshot.live_effect_callbacks(), 0);
        assert_eq!(snapshot.live_effect_children(), 0);
        assert_eq!(snapshot.live_effect_tokens(), 0);
    }

    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_effect_tokens(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_after_dispose_commit_still_finishes_guest_effects() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let fiber = root
        .spawn(prepared(&executor, V8PromiseEffectMode::Success))
        .await
        .unwrap();
    let barrier = executor.block_next_effect();
    let disposing = tokio::spawn({
        let fiber = fiber.clone();
        async move { fiber.dispose().await }
    });

    barrier.wait_entered().await;
    disposing.abort();
    assert!(disposing.await.unwrap_err().is_cancelled());
    barrier.release();
    barrier.wait_cleaned().await;
    fiber
        .wait_state(FiberState::Disposed, std::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_effect_tokens(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_one_guest_keeps_a_peer_generation_and_its_effects_live() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let first = Context::new()
        .spawn(prepared(&executor, V8PromiseEffectMode::Success))
        .await
        .unwrap();
    let second = Context::new()
        .spawn(prepared(&executor, V8PromiseEffectMode::Success))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_instances(), 2);
    assert_eq!(executor.snapshot().live_effect_callbacks(), 10);
    assert_eq!(executor.snapshot().live_effect_children(), 8);

    first.dispose().await.unwrap();
    assert_eq!(second.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_instances(), 1);
    assert_eq!(executor.snapshot().live_effect_callbacks(), 5);
    assert_eq!(executor.snapshot().live_effect_children(), 4);

    second.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(executor.snapshot().live_effect_callbacks(), 0);
    assert_eq!(executor.snapshot().live_effect_children(), 0);
    executor.shutdown().await.unwrap();
}

#[cfg(feature = "test-support")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t109_disposer_interrupt_retires_poisoned_isolate_and_preserves_peer() {
    use cordis_core::logger::{BufferExporter, Level};

    let root = Context::new();
    let logs = Arc::new(BufferExporter::new(32, Level::Warn).unwrap());
    let _exporter = root.add_exporter(logs.clone()).unwrap();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let peer_executor = Arc::new(V8ActorExecutor::start().unwrap());
    let (config, checkpoint) = V8GuestConfig::t109_infinite_disposer();
    let plugin = ForeignPlugin::new("fixture/t109-infinite-disposer", executor.clone());
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let peer = root
        .spawn(prepared(&peer_executor, V8PromiseEffectMode::Success))
        .await
        .unwrap();

    let disposing = tokio::spawn({
        let target = target.clone();
        async move { target.dispose().await }
    });
    checkpoint.wait_entered().await;
    assert!(executor.actor_turn_active_for_test());
    executor
        .interrupt()
        .await
        .expect("hard interrupt retires the disposer isolate");
    disposing
        .await
        .unwrap()
        .expect("Fiber disposal contains cleanup failures");
    let records = logs.snapshot();
    let failures: Vec<_> = records
        .iter()
        .map(|record| record.text())
        .filter(|text| text.contains("effect cleanup"))
        .collect();
    assert_eq!(
        failures,
        [
            "cordis: effect cleanup returned an error: effect group cleanup failed: V8 guest was interrupted during cleanup"
        ]
    );
    println!("T109 disposer receipt: {}", failures[0]);

    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(peer.state(), FiberState::Active);
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_effect_callbacks(), 0);
    assert_eq!(terminal.live_effect_children(), 0);
    assert_eq!(terminal.live_effect_tokens(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);

    let retry = ForeignPlugin::new("fixture/t109-disposer-reuse", executor.clone());
    let retry_definition = Plugin::prepare(&retry, V8GuestConfig::selected_fixture()).unwrap();
    let stale = root
        .spawn(PreparedPlugin::from_input(retry, retry_definition))
        .await
        .unwrap_err();
    assert!(
        stale.to_string().contains(
            "foreign instance allocation failed: V8 Compatibility Domain owner lease is stale"
        ),
        "{stale}"
    );

    peer.restart().await.unwrap();
    assert_eq!(peer.state(), FiberState::Active);
    assert_eq!(peer_executor.snapshot().live_effect_callbacks(), 5);
    let mut offset = 0;
    let _activation_trace = trace_delta(&peer_executor, &mut offset);
    peer_executor.shutdown().await.unwrap();
    assert_eq!(peer.state(), FiberState::Disposed);
    assert_eq!(
        trace_delta(&peer_executor, &mut offset),
        oracle()["checkpoints"][2]["trace"],
        "ordinary shutdown still executes guest disposers"
    );
    executor.shutdown().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(peer_executor.snapshot().live_instances(), 0);
    assert_eq!(peer_executor.snapshot().unjoined_actor_threads(), 0);
    t109::assert_exact_instances_retired(&executor.snapshot(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    println!(
        "T109 disposer target=interrupted peer=healthy stale_admission=refused instance_closes=1 publications=0 resources=0"
    );
}
