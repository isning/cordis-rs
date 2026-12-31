//! Ordinary JavaScript Service values keep one V8 identity across real Fibers.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/service-object-identity").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../artifacts/official-service-object-identity.json"
    ))
    .unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor)).with_inject(config.inject());
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_and_consumer_share_one_core_backed_v8_object_identity() {
    let official = oracle();
    assert_eq!(
        official["cordis"]["commit"].as_str(),
        Some("911b19dc13d7c48475ac015682be4d6677d31491")
    );
    let source_sha = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/service-object-identity.mjs"
    ))
    .to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let provider = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::service_identity_provider(domain()),
            "fixture/service-identity-provider",
        ))
        .await
        .unwrap();
    assert_eq!(provider.state(), FiberState::Active);
    assert_eq!(root.runtime_snapshot().services().len(), 1);
    assert_eq!(executor.snapshot().live_service_values(), 1);

    let consumer = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::service_identity_consumer(domain(), false),
            "fixture/service-identity-consumer",
        ))
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_service_values(), 1);

    consumer.restart().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_service_values(), 1);
    consumer.dispose().await.unwrap();

    let error = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::service_identity_consumer(domain(), true),
            "fixture/service-identity-consumer-failure",
        ))
        .await
        .unwrap_err();
    let failure = &official["failure"];
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(failure["name"].as_str().unwrap()));
    assert!(diagnostic.contains(failure["message"].as_str().unwrap()));
    assert_eq!(executor.snapshot().live_instances(), 1);
    assert_eq!(executor.snapshot().live_foreign_contexts(), 1);
    assert_eq!(executor.snapshot().live_service_values(), 1);

    let recovered = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::service_identity_consumer(domain(), false),
            "fixture/service-identity-consumer-recovery",
        ))
        .await
        .unwrap();
    recovered.dispose().await.unwrap();
    provider.dispose().await.unwrap();

    assert_eq!(
        executor.snapshot().completed_traces(),
        official["checkpoints"].as_array().unwrap()
    );
    assert!(root.runtime_snapshot().services().is_empty());
    let open = executor.snapshot();
    assert_eq!(open.live_instances(), 0);
    assert_eq!(open.live_foreign_contexts(), 0);
    assert_eq!(open.live_service_values(), 0);
    assert_eq!(open.terminal(), V8ActorTerminal::Running);
    assert_eq!(
        open.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_domain_leases(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_component_effects(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_service_values(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
