//! Host source-map diagnostics never replace or mutate caller-visible V8 errors.

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig, V8SourceMapStatus,
};
use cordis_package::Sha256Digest;
use serde_json::Value;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/source-map-diagnostics").unwrap()
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../artifacts/official-source-map-diagnostics.json"
    ))
    .unwrap()
}

fn prepared(executor: &Arc<V8ActorExecutor>) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/source-map-diagnostics", Arc::clone(executor));
    let definition =
        Plugin::prepare(&plugin, V8GuestConfig::source_map_diagnostics(domain())).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn assert_quiescent(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
    assert_eq!(snapshot.live_next_tokens(), 0);
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_child_fibers(), 0);
    assert_eq!(snapshot.retained_child_records(), 0);
    assert_eq!(snapshot.retained_registry_identities(), 0);
    assert_eq!(snapshot.js_registry_runtime_projections(), 0);
    assert_eq!(snapshot.js_child_fiber_projections(), 0);
    assert_eq!(snapshot.live_prepared_configs(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_host_diagnostic_preserves_the_official_guest_error_contract() {
    let official = oracle();
    let digest = Sha256Digest::of(include_bytes!(
        "../fixtures/scenarios/source-map-diagnostics.mjs"
    ))
    .to_hex();
    assert_eq!(official["fixtureSha256"].as_str(), Some(digest.as_str()));

    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fiber = root.spawn(prepared(&executor)).await.unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["trace"]));
    assert_quiescent(&executor);

    let diagnostics = executor.snapshot().host_diagnostics().to_vec();
    assert_eq!(diagnostics.len(), 3);
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.label(), "mapped");
    assert_eq!(diagnostic.domain(), &domain());
    assert_eq!(diagnostic.fiber_id(), &fiber.id());
    assert_eq!(diagnostic.mapping_status(), V8SourceMapStatus::Mapped);
    assert_eq!(diagnostic.error_name(), Some("Error"));
    assert_eq!(diagnostic.error_message(), Some("mapped async rejection"));
    let generated = diagnostic.generated().unwrap();
    assert!(generated.source_url().ends_with("/mapped-valid.mjs"));
    assert_eq!(generated.line(), 3);
    assert_eq!(generated.column(), 9);
    let original = diagnostic.original().unwrap();
    assert!(original.source_url().ends_with("/mapped-original.ts"));
    assert_eq!(original.line(), 7);
    assert_eq!(original.column(), 5);
    assert_eq!(original.name(), Some("originalAsyncFailure"));

    assert_eq!(diagnostics[1].label(), "missing");
    assert_eq!(diagnostics[1].mapping_status(), V8SourceMapStatus::Missing);
    assert!(diagnostics[1].original().is_none());
    assert_eq!(diagnostics[2].label(), "malformed");
    assert_eq!(
        diagnostics[2].mapping_status(),
        V8SourceMapStatus::Malformed
    );
    assert!(diagnostics[2].original().is_none());

    let first_generation = diagnostics[0].generation_correlation();
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.generation_correlation() == first_generation)
    );
    let stale = executor.take_generation_handles().pop().unwrap();
    fiber.restart().await.unwrap();
    assert!(stale.validate().is_err());
    assert_eq!(fiber.state(), FiberState::Active);
    let restarted = executor.snapshot();
    assert_eq!(restarted.last_trace(), Some(&official["trace"]));
    assert_eq!(restarted.host_diagnostics().len(), 6);
    assert_quiescent(&executor);
    let second = &restarted.host_diagnostics()[3..];
    assert!(
        second
            .iter()
            .all(|diagnostic| diagnostic.fiber_id() == &fiber.id())
    );
    assert!(second.iter().all(|diagnostic| {
        diagnostic.generation_correlation() != first_generation
            && diagnostic.generation_correlation() == second[0].generation_correlation()
    }));

    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_quiescent(&executor);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
