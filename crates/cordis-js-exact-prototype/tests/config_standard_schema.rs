//! Official Config and Standard Schema behavior crosses the real Prepared target seam.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorError, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8ComponentShape,
    V8ConfigScenario, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/config-standard-schema").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../artifacts/official-config-standard-schema.json"
    ))
    .unwrap()
}

fn definition(
    plugin: &ForeignPlugin<V8ActorExecutor>,
    shape: V8ComponentShape,
    scenario: V8ConfigScenario,
) -> <ForeignPlugin<V8ActorExecutor> as Plugin>::Input {
    match prepare_result(plugin, shape, scenario) {
        Ok(definition) => definition,
        Err(error) => panic!("fixture config should prepare: {error}"),
    }
}

fn prepare_result(
    plugin: &ForeignPlugin<V8ActorExecutor>,
    shape: V8ComponentShape,
    scenario: V8ConfigScenario,
) -> Result<
    <ForeignPlugin<V8ActorExecutor> as Plugin>::Input,
    cordis_js_exact_prototype::V8ActorError,
> {
    Plugin::prepare(
        plugin,
        V8GuestConfig::config_standard_schema(domain(), shape, scenario),
    )
}

fn flattened_entries(traces: &[Value]) -> Vec<Value> {
    traces
        .iter()
        .flat_map(|trace| trace["entries"].as_array().unwrap().iter().cloned())
        .collect()
}

fn flattened_order(traces: &[Value]) -> Vec<Value> {
    traces
        .iter()
        .flat_map(|trace| trace["order"].as_array().unwrap().iter().cloned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_config_schema_values_errors_and_recovery_cross_one_core_lifecycle() {
    let oracle = oracle();
    let digest = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/config-standard-schema.mjs"
    ))
    .to_hex();
    assert_eq!(oracle["fixtureSha256"].as_str(), Some(digest.as_str()));

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let cases = [
        (V8ComponentShape::Function, "function"),
        (V8ComponentShape::Constructor, "constructor"),
        (V8ComponentShape::ObjectApply, "object"),
    ];

    for (shape, key) in cases {
        let expected = oracle["cases"][key].as_array().unwrap();
        let expected_traces = expected
            .iter()
            .map(|operation| operation["trace"].clone())
            .collect::<Vec<_>>();
        let expected_entries = flattened_entries(&expected_traces);
        let expected_order = flattened_order(&expected_traces);
        let name = oracle["pluginNames"][key].as_str().unwrap();
        let plugin = ForeignPlugin::new(name, Arc::clone(&executor));
        let start = executor.snapshot().completed_traces().len();
        let input = definition(&plugin, shape, V8ConfigScenario::Success);
        assert_eq!(executor.snapshot().live_prepared_configs(), 1);

        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        assert_eq!(fiber.state(), FiberState::Active);
        assert_eq!(executor.snapshot().live_prepared_configs(), 1);

        fiber.restart().await.unwrap();
        assert_eq!(fiber.state(), FiberState::Active);

        fiber.dispose().await.unwrap();
        drop(fiber);

        let default_plugin = ForeignPlugin::new(name, Arc::clone(&executor));
        let default_input = definition(&default_plugin, shape, V8ConfigScenario::Default);
        let defaulted = root
            .spawn(PreparedPlugin::from_input(default_plugin, default_input))
            .await
            .unwrap();
        assert_eq!(defaulted.state(), FiberState::Active);
        defaulted.dispose().await.unwrap();
        drop(defaulted);

        let invalid_expected = expected
            .iter()
            .find(|operation| operation["label"] == "invalid")
            .unwrap();
        let invalid_plugin = ForeignPlugin::new(name, Arc::clone(&executor));
        let invalid_error = match prepare_result(&invalid_plugin, shape, V8ConfigScenario::Invalid)
        {
            Ok(_) => panic!("invalid Standard Schema source unexpectedly prepared"),
            Err(error) => error,
        };
        let invalid_diagnostic = invalid_error.to_string();
        assert!(matches!(
            invalid_error,
            V8ActorError::Guest {
                phase: "prepare",
                ..
            }
        ));
        assert!(invalid_diagnostic.contains(invalid_expected["error"]["name"].as_str().unwrap()));
        assert!(
            invalid_diagnostic.contains(invalid_expected["error"]["message"].as_str().unwrap())
        );
        assert_eq!(
            executor.snapshot().last_trace().unwrap()["error"],
            invalid_expected["error"]
        );

        let recovery_plugin = ForeignPlugin::new(name, Arc::clone(&executor));
        let recovery_input = definition(&recovery_plugin, shape, V8ConfigScenario::Success);
        let recovered = root
            .spawn(PreparedPlugin::from_input(recovery_plugin, recovery_input))
            .await
            .unwrap();
        assert_eq!(recovered.state(), FiberState::Active);
        recovered.dispose().await.unwrap();
        drop(recovered);

        let async_plugin = ForeignPlugin::new(name, Arc::clone(&executor));
        let async_error = match prepare_result(&async_plugin, shape, V8ConfigScenario::Async) {
            Ok(_) => panic!("async Standard Schema validator unexpectedly prepared"),
            Err(error) => error,
        };
        let async_expected = expected
            .iter()
            .find(|operation| operation["label"] == "async-validation")
            .unwrap();
        assert!(
            async_error
                .to_string()
                .contains(async_expected["error"]["message"].as_str().unwrap())
        );
        assert!(matches!(
            async_error,
            V8ActorError::Guest {
                phase: "prepare",
                ..
            }
        ));
        assert_eq!(
            executor.snapshot().last_trace().unwrap()["error"],
            async_expected["error"]
        );

        let actual_entries = flattened_entries(&executor.snapshot().completed_traces()[start..]);
        assert_eq!(actual_entries, expected_entries);
        let actual_order = flattened_order(&executor.snapshot().completed_traces()[start..]);
        assert_eq!(actual_order, expected_order);

        let snapshot = executor.snapshot();
        assert_eq!(snapshot.live_instances(), 0);
        assert_eq!(snapshot.live_generation_handles(), 0);
        assert_eq!(snapshot.live_component_effects(), 0);
        assert_eq!(snapshot.live_foreign_contexts(), 0);
        assert_eq!(snapshot.live_prepared_configs(), 0);
        assert_eq!(
            root.runtime_snapshot()
                .fibers()
                .iter()
                .filter(|fiber| fiber.role() == cordis_core::lifecycle::FiberRole::Ordinary)
                .count(),
            0
        );
    }

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_domain_leases(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_component_effects(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_prepared_configs(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
