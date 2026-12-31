//! Mixin and configured/optional JavaScript dependencies use core authority.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/mixin-configured-inject").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../artifacts/official-mixin-configured-inject.json"
    ))
    .unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor)).with_inject(config.inject());
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixin_required_optional_and_configured_inject_match_official_lifecycle() {
    let official = oracle();
    assert_eq!(
        official["cordis"]["commit"].as_str(),
        Some("911b19dc13d7c48475ac015682be4d6677d31491")
    );
    let source_sha = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/mixin-configured-inject.mjs"
    ))
    .to_hex();
    assert_eq!(
        official["fixtureSha256"].as_str(),
        Some(source_sha.as_str())
    );
    assert_eq!(official["pendingBeforeRequired"].as_bool(), Some(true));

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();

    let mixin = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_mixin(domain()),
            "fixture/mixin-configured-inject-mixin",
        ))
        .await
        .unwrap();
    assert_eq!(mixin.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_mixin_registrations(), 3);

    let consumer = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_consumer(domain()),
            "fixture/mixin-configured-inject-consumer",
        ))
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Pending);
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Pending);

    let provider = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_provider(domain()),
            "fixture/mixin-configured-inject-provider",
        ))
        .await
        .unwrap();
    assert_eq!(provider.state(), FiberState::Active);
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

    let array_consumer = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_array_consumer(domain()),
            "fixture/mixin-configured-inject-array-consumer",
        ))
        .await
        .unwrap();
    assert_eq!(array_consumer.state(), FiberState::Active);
    array_consumer.dispose().await.unwrap();

    let optional = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_optional_provider(domain()),
            "fixture/mixin-configured-inject-optional",
        ))
        .await
        .unwrap();
    assert_eq!(optional.state(), FiberState::Active);
    consumer.restart().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Active);

    mixin.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_mixin_registrations(), 0);
    let error = consumer.restart().await.unwrap_err();
    let failure = &official["failure"];
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(failure["name"].as_str().unwrap()));
    assert!(diagnostic.contains(failure["message"].as_str().unwrap()));
    assert_eq!(consumer.state(), FiberState::Failed);
    consumer.dispose().await.unwrap();

    let replacement_mixin = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_mixin(domain()),
            "fixture/mixin-configured-inject-mixin-recovery",
        ))
        .await
        .unwrap();
    let conflict_error = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_conflicting_mixin(domain()),
            "fixture/mixin-configured-inject-conflict",
        ))
        .await
        .unwrap_err();
    let expected_conflict = &official["mixinConflictFailure"];
    let conflict_diagnostic = conflict_error.to_string();
    assert!(conflict_diagnostic.contains(expected_conflict["name"].as_str().unwrap()));
    assert!(conflict_diagnostic.contains(expected_conflict["message"].as_str().unwrap()));
    assert_eq!(executor.snapshot().live_mixin_registrations(), 3);
    let recovered = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_consumer(domain()),
            "fixture/mixin-configured-inject-consumer-recovery",
        ))
        .await
        .unwrap();
    assert_eq!(recovered.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["observations"]["mixin"]["temporaryAbsent"]
            .as_bool(),
        Some(true)
    );
    recovered.dispose().await.unwrap();
    optional.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    replacement_mixin.dispose().await.unwrap();

    let manual_mixin = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_manual_mixin(domain()),
            "fixture/mixin-configured-inject-manual",
        ))
        .await
        .unwrap();
    assert_eq!(manual_mixin.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_mixin_registrations(), 0);
    let post_manual_mixin = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_mixin(domain()),
            "fixture/mixin-configured-inject-post-manual",
        ))
        .await
        .unwrap();
    assert_eq!(post_manual_mixin.state(), FiberState::Active);
    post_manual_mixin.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_mixin_registrations(), 0);
    manual_mixin.dispose().await.unwrap();

    let mixin_failure = root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_failing_mixin(domain()),
            "fixture/mixin-configured-inject-failure",
        ))
        .await
        .unwrap_err();
    let expected_mixin_failure = &official["mixinActivationFailure"];
    let mixin_failure_diagnostic = mixin_failure.to_string();
    assert!(mixin_failure_diagnostic.contains(expected_mixin_failure["name"].as_str().unwrap()));
    assert!(mixin_failure_diagnostic.contains(expected_mixin_failure["message"].as_str().unwrap()));
    assert_eq!(executor.snapshot().live_mixin_registrations(), 0);

    assert_eq!(
        executor.snapshot().completed_traces(),
        official["checkpoints"].as_array().unwrap()
    );
    assert!(root.runtime_snapshot().services().is_empty());
    let open = executor.snapshot();
    assert_eq!(open.live_instances(), 0);
    assert_eq!(open.live_foreign_contexts(), 0);
    assert_eq!(open.live_service_values(), 0);
    assert_eq!(open.live_mixin_registrations(), 0);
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
    assert_eq!(terminal.live_mixin_registrations(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixins_are_isolated_by_runtime_root_and_never_follow_a_replaced_generation() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let first_root = Context::new();
    let second_root = Context::new();

    let mixin = first_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_mixin(domain()),
            "fixture/mixin-runtime-one",
        ))
        .await
        .unwrap();
    let isolated_consumer = second_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_consumer(domain()),
            "fixture/consumer-runtime-two",
        ))
        .await
        .unwrap();
    assert_eq!(isolated_consumer.state(), FiberState::Pending);
    let second_provider = second_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_provider(domain()),
            "fixture/provider-runtime-two",
        ))
        .await
        .unwrap();
    let isolated_error = isolated_consumer.ready().await.unwrap_err();
    assert_eq!(isolated_consumer.state(), FiberState::Failed);
    assert!(
        isolated_error
            .to_string()
            .contains("cannot get property \"mixedEcho\" without inject")
    );
    isolated_consumer.dispose().await.unwrap();
    second_provider.dispose().await.unwrap();

    let first_provider = first_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_provider(domain()),
            "fixture/provider-runtime-one",
        ))
        .await
        .unwrap();
    let first_consumer = first_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_consumer(domain()),
            "fixture/consumer-runtime-one",
        ))
        .await
        .unwrap();
    assert_eq!(first_consumer.state(), FiberState::Active);

    mixin.restart().await.unwrap();
    assert_eq!(mixin.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_mixin_registrations(), 3);

    mixin.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_mixin_registrations(), 0);
    assert!(first_consumer.restart().await.is_err());
    assert_eq!(first_consumer.state(), FiberState::Failed);
    first_consumer.dispose().await.unwrap();

    let replacement = first_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_mixin(domain()),
            "fixture/mixin-runtime-one-replacement",
        ))
        .await
        .unwrap();
    let recovered = first_root
        .spawn(prepared(
            &executor,
            V8GuestConfig::mixin_configured_inject_consumer(domain()),
            "fixture/consumer-runtime-one-recovered",
        ))
        .await
        .unwrap();
    assert_eq!(recovered.state(), FiberState::Active);

    recovered.dispose().await.unwrap();
    first_provider.dispose().await.unwrap();
    replacement.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_mixin_registrations(), 0);
    executor.release_owner_lease().await.unwrap();
}
