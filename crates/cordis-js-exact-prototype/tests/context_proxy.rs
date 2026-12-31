//! Official Context Proxy, static Symbol and root behavior remain projections
//! of core Service and Runtime truth.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8CompatibilityDomainId, V8ComponentShape,
    V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/context-proxy").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!("../artifacts/official-context-proxy.json")).unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_context_proxy_statics_and_root_project_core_owned_truth() {
    let oracle = oracle();
    assert_eq!(
        oracle["cordis"]["commit"].as_str(),
        Some("911b19dc13d7c48475ac015682be4d6677d31491")
    );
    let fixture_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/context-proxy.mjs")).to_hex();
    assert_eq!(oracle["fixtureSha256"].as_str(), Some(fixture_sha.as_str()));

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
        let expected = oracle["checkpoints"][key].as_array().unwrap();
        let start = executor.snapshot().completed_traces().len();
        let name = oracle["pluginNames"][key].as_str().unwrap();
        let fiber = root
            .spawn(prepared(
                &executor,
                V8GuestConfig::context_proxy_plugin(domain(), shape, false),
                name,
            ))
            .await
            .unwrap();

        assert_eq!(fiber.state(), FiberState::Active);
        assert_eq!(
            &executor.snapshot().completed_traces()[start..],
            &expected[..1]
        );
        assert_eq!(root.runtime_snapshot().services().len(), 8);
        assert_eq!(executor.snapshot().live_service_values(), 8);
        let stale = executor.take_generation_handles().pop().unwrap();

        fiber.restart().await.unwrap();
        assert!(stale.validate().is_err());
        assert_eq!(
            &executor.snapshot().completed_traces()[start..],
            &expected[..3]
        );
        assert_eq!(root.runtime_snapshot().services().len(), 8);
        assert_eq!(executor.snapshot().live_service_values(), 8);

        fiber.dispose().await.unwrap();
        assert_eq!(
            &executor.snapshot().completed_traces()[start..],
            &expected[..4]
        );
        assert!(root.runtime_snapshot().services().is_empty());
        assert_eq!(executor.snapshot().live_service_values(), 0);
        assert_eq!(executor.snapshot().live_instances(), 0);
        assert_eq!(executor.snapshot().live_foreign_contexts(), 0);

        let error = root
            .spawn(prepared(
                &executor,
                V8GuestConfig::context_proxy_plugin(domain(), shape, true),
                name,
            ))
            .await
            .unwrap_err();
        let failure = &oracle["failures"][key];
        assert_eq!(failure["typeErrorPrototype"].as_bool(), Some(true));
        let diagnostic = error.to_string();
        assert!(diagnostic.contains(failure["phase"].as_str().unwrap()));
        assert!(diagnostic.contains(failure["name"].as_str().unwrap()));
        assert!(diagnostic.contains(failure["message"].as_str().unwrap()));
        assert_eq!(&executor.snapshot().completed_traces()[start..], expected);
        assert!(root.runtime_snapshot().services().is_empty());
        assert_eq!(executor.snapshot().live_service_values(), 0);
        assert_eq!(executor.snapshot().live_instances(), 0);
        assert_eq!(executor.snapshot().live_foreign_contexts(), 0);
        assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Running);
        assert_eq!(
            executor.snapshot().events().last().unwrap().phase(),
            V8ActorPhase::InstanceClosed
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
    assert_eq!(terminal.live_service_values(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
