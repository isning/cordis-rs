//! Sync and async iterator Effects preserve the official public trace.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8GuestConfig, V8IteratorEffectMode,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-iterator-effects.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, mode: V8IteratorEffectMode) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/v8-iterator-effects", Arc::clone(executor));
    let input = Plugin::prepare(&plugin, V8GuestConfig::iterator_effects(mode)).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn trace_delta(executor: &V8ActorExecutor, offset: &mut usize) -> Value {
    let snapshot = executor.snapshot();
    let trace = snapshot
        .last_trace()
        .and_then(Value::as_array)
        .expect("the iterator Effect workload records one array trace");
    let delta = trace[*offset..].to_vec();
    *offset = trace.len();
    Value::Array(delta)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_sync_and_async_iterator_effect_trace_is_exact() {
    let oracle = oracle();
    let fixture_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/iterator-effects.mjs")).to_hex();
    assert_eq!(oracle["fixtureSha256"].as_str(), Some(fixture_sha.as_str()));

    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let mut offset = 0;
    let active = root
        .spawn(prepared(&executor, V8IteratorEffectMode::Success))
        .await
        .unwrap();
    assert_eq!(active.state(), FiberState::Active);
    assert_eq!(
        trace_delta(&executor, &mut offset),
        oracle["checkpoints"][0]["trace"]
    );
    assert_eq!(executor.snapshot().live_effect_callbacks(), 3);
    assert_eq!(executor.snapshot().live_effect_children(), 6);

    active.restart().await.unwrap();
    assert_eq!(active.state(), FiberState::Active);
    assert_eq!(
        trace_delta(&executor, &mut offset),
        oracle["checkpoints"][1]["trace"]
    );
    assert_eq!(executor.snapshot().live_effect_callbacks(), 3);
    assert_eq!(executor.snapshot().live_effect_children(), 6);

    active.dispose().await.unwrap();
    assert_eq!(active.state(), FiberState::Disposed);
    assert_eq!(
        trace_delta(&executor, &mut offset),
        oracle["checkpoints"][2]["trace"]
    );
    assert_eq!(executor.snapshot().live_effect_callbacks(), 0);
    assert_eq!(executor.snapshot().live_effect_children(), 0);

    for (index, mode) in [
        V8IteratorEffectMode::SyncFailure,
        V8IteratorEffectMode::AsyncFailure,
    ]
    .into_iter()
    .enumerate()
    {
        let failure = &oracle["failures"][index];
        let error = root.spawn(prepared(&executor, mode)).await.unwrap_err();
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains(failure["message"].as_str().unwrap()),
            "{diagnostic}"
        );
        assert_eq!(trace_delta(&executor, &mut offset), failure["trace"]);
        let snapshot = executor.snapshot();
        assert_eq!(snapshot.terminal(), V8ActorTerminal::Running);
        assert_eq!(snapshot.live_instances(), 0);
        assert_eq!(snapshot.live_effect_callbacks(), 0);
        assert_eq!(snapshot.live_effect_children(), 0);
    }

    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_effect_callbacks(), 0);
    assert_eq!(terminal.live_effect_children(), 0);
    assert_eq!(terminal.live_effect_tokens(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[path = "support/runtime_packages.rs"]
mod runtime_packages;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn iterator_cleanup_attempts_every_disposer_and_preserves_failures() {
    use cordis_core::logger::{BufferExporter, Level};
    use cordis_js_exact_prototype::{V8CompatibilityDomainId, V8EnvironmentProfile};
    use runtime_packages::PackageFixture;

    let domain = V8CompatibilityDomainId::new("fixture/iterator-cleanup-errors").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let fixture = PackageFixture::new(
        br#"{"name":"iterator-cleanup-errors","type":"module","exports":"./index.js"}"#,
        "index.js",
        r#"
import { writeFileSync } from 'node:fs'
const marker = new URL('./entered', import.meta.url)
export async function apply(ctx) {
  const trace = []
  const sync = ctx.effect(function* () {
    yield () => trace.push('sync:last')
    yield () => { throw new Error('sync failure') }
  })
  let thrown
  try { sync() } catch (error) { thrown = error }
  if (thrown?.message !== 'sync failure' || trace.join() !== 'sync:last') {
    throw new Error('expected immediate single throw after synchronous drain')
  }

  const async = ctx.effect(async function* () {
    yield () => trace.push('manual:last')
    yield () => { throw new Error('manual throw') }
    yield async () => { throw new Error('manual rejection') }
  })
  const dispose = await async
  let failure
  try { await dispose() } catch (error) { failure = error }
  if (!(failure instanceof AggregateError) ||
      failure.errors.map(error => error.message).join() !== 'manual rejection,manual throw' ||
      trace.join() !== 'sync:last,manual:last') {
    throw new Error('expected ordered failures after asynchronous drain')
  }

  ctx.effect(function* () {
    yield () => writeFileSync(marker, trace.join())
    yield () => { trace.push('teardown:throw'); throw new Error('teardown throw') }
    yield async () => {
      await Promise.resolve()
      trace.push('teardown:reject')
      throw new Error('teardown rejection')
    }
    yield () => { trace.push('teardown:first'); throw new Error('teardown first') }
  })
}
"#,
    );
    let plugin = ForeignPlugin::new("fixture/iterator-cleanup-errors", Arc::clone(&executor));
    let input = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let root = Context::new();
    let logs = Arc::new(BufferExporter::new(32, Level::Warn).unwrap());
    let _exporter = root.add_exporter(logs.clone()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    fiber.dispose().await.unwrap();
    let records = logs.snapshot();
    let diagnostic = records
        .iter()
        .map(|record| record.text())
        .find(|text| text.contains("effect cleanup"))
        .expect("teardown reports a cleanup failure");
    assert!(diagnostic.contains("teardown first"), "{diagnostic}");
    assert!(diagnostic.contains("teardown rejection"), "{diagnostic}");
    assert!(diagnostic.contains("teardown throw"), "{diagnostic}");
    assert_eq!(
        std::fs::read_to_string(fixture.marker()).unwrap(),
        "sync:last,manual:last,teardown:first,teardown:reject,teardown:throw"
    );
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_tokens(), 0);
    executor.shutdown().await.unwrap();
}
