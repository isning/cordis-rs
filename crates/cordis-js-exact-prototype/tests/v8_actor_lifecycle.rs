//! Real V8 actor instances remain ordinary Cordis-owned Fibers.

#[cfg(feature = "test-support")]
#[path = "support/t109.rs"]
mod t109;

use cordis_core::event::observer_sync;
use cordis_core::observation::{ResidencyChange, RuntimeObservation};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8GuestConfig};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{PreparedTargetIdentity, PreparedTargetSpec, Sha256Digest};
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_fixture_runs_on_the_actor_and_closes_with_its_fiber() {
    let executor = Arc::new(V8ActorExecutor::start().expect("V8 actor starts"));
    let plugin = ForeignPlugin::new("fixture/v8-actor", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture())
        .expect("the fixed fixture definition prepares");
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("the unchanged fixture activates");

    assert_eq!(fiber.state(), FiberState::Active);
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-selected-trace.json")).unwrap();
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.last_trace(), Some(&official["trace"]));
    assert_eq!(snapshot.live_instances(), 1);
    assert_eq!(snapshot.live_context_handles(), 5);
    assert_eq!(snapshot.live_explicit_runtimes(), 2);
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

    fiber
        .dispose()
        .await
        .expect("Fiber disposal closes V8 instance");
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(executor.snapshot().live_context_handles(), 0);
    assert_eq!(executor.snapshot().live_explicit_runtimes(), 0);
    executor
        .shutdown()
        .await
        .expect("actor reaches terminal close");
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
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
            V8ActorPhase::DomainClosed,
        ]
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_replaces_the_instance_and_stales_every_old_generation_handle() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-restart", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    let first = executor
        .take_generation_handles()
        .pop()
        .expect("first apply publishes one generation probe");
    assert_eq!(first.validate(), Ok(()));
    fiber.restart().await.unwrap();
    assert!(first.validate().is_err());
    let second = executor
        .take_generation_handles()
        .pop()
        .expect("replacement apply publishes a fresh generation probe");
    assert_eq!(second.validate(), Ok(()));
    assert_eq!(executor.snapshot().live_instances(), 1);

    fiber.dispose().await.unwrap();
    assert!(first.validate().is_err());
    assert!(second.validate().is_err());
    assert_eq!(executor.snapshot().live_instances(), 0);
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_before_instance_delivery_reclaims_the_actor_allocation() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let gate = executor.block_next_instantiate();
    let plugin = ForeignPlugin::new("fixture/v8-pre-delivery-cancel", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let root = Context::new();
    let (observations, mut observed) = tokio::sync::mpsc::unbounded_channel();
    root.observe_runtime(observer_sync(move |_, record| {
        if let RuntimeObservation::FiberResidency { change, fiber, .. } = record {
            observations.send((change, fiber.id().clone())).unwrap();
        }
        Ok::<_, Infallible>(())
    }))
    .unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });

    gate.wait_entered().await;
    assert_eq!(executor.snapshot().live_instances(), 1);
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    gate.release();
    gate.wait_cleaned().await;
    wait_for_admitted_then_removed(&mut observed).await;

    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .filter(|fiber| fiber.role() == cordis_core::lifecycle::FiberRole::Ordinary)
            .count(),
        0
    );
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_after_delivery_still_drains_the_actor_instance() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let gate = executor.block_next_activation();
    let root = Context::new();
    let (observations, mut observed) = tokio::sync::mpsc::unbounded_channel();
    root.observe_runtime(observer_sync(move |_, record| {
        if let RuntimeObservation::FiberResidency { change, fiber, .. } = record {
            observations.send((change, fiber.id().clone())).unwrap();
        }
        Ok::<_, Infallible>(())
    }))
    .unwrap();
    let plugin = ForeignPlugin::new("fixture/v8-post-delivery-cancel", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });

    gate.wait_entered().await;
    assert_eq!(executor.snapshot().live_instances(), 1);
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    gate.release();
    wait_for_admitted_then_removed(&mut observed).await;

    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .filter(|fiber| fiber.role() == cordis_core::lifecycle::FiberRole::Ordinary)
            .count(),
        0
    );
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_admission_and_joins_an_activation_at_its_commit_boundary() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let gate = executor.block_next_activation();
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-shutdown-activation-race", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });

    gate.wait_entered().await;
    assert_eq!(executor.snapshot().live_instances(), 1);
    let mut shutting_down = std::pin::pin!(executor.shutdown());
    // The first poll commits shutdown before waiting for the parked activation.
    assert!(futures::poll!(&mut shutting_down).is_pending());
    gate.release();
    shutting_down.await.unwrap();
    if let Ok(fiber) = spawning.await.unwrap() {
        assert_eq!(fiber.state(), FiberState::Disposed);
    }
    assert_eq!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .filter(|fiber| fiber.role() == cordis_core::lifecycle::FiberRole::Ordinary)
            .count(),
        0
    );
    assert_actor_resources_zero(&executor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_joins_a_replacement_generation_already_at_activation_commit() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-shutdown-restart-race", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let gate = executor.block_next_activation();
    let restarting = tokio::spawn({
        let fiber = fiber.clone();
        async move { fiber.restart().await }
    });

    gate.wait_entered().await;
    let mut shutting_down = std::pin::pin!(executor.shutdown());
    assert!(futures::poll!(&mut shutting_down).is_pending());
    gate.release();
    shutting_down.await.unwrap();
    let _ = restarting.await.unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_actor_resources_zero(&executor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guest_exception_keeps_its_phase_and_does_not_poison_the_actor() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let failing = ForeignPlugin::new("fixture/v8-guest-error", Arc::clone(&executor));
    let definition = Plugin::prepare(&failing, V8GuestConfig::guest_throw()).unwrap();
    let error = root
        .spawn(PreparedPlugin::from_input(failing, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-actor-trace.json")).unwrap();
    assert!(diagnostic.contains("activate"), "{diagnostic}");
    assert!(
        diagnostic.contains(official["guestError"]["name"].as_str().unwrap())
            && diagnostic.contains(official["guestError"]["message"].as_str().unwrap()),
        "{diagnostic}"
    );
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(executor.snapshot().live_domains(), 1);
    let snapshot = executor.snapshot();
    let failure = snapshot.events().last().unwrap();
    assert_eq!(failure.phase(), V8ActorPhase::InstanceClosed);
    assert!(
        snapshot.events().iter().any(|event| {
            event.phase() == V8ActorPhase::TaskFailed
                && event
                    .diagnostic()
                    .is_some_and(|diagnostic| diagnostic.contains("controlled guest failure"))
        }),
        "{:#?}",
        snapshot.events()
    );

    let healthy = ForeignPlugin::new("fixture/v8-after-guest-error", Arc::clone(&executor));
    let definition = Plugin::prepare(&healthy, V8GuestConfig::selected_fixture()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_retires_the_target_while_a_healthy_peer_still_runs() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let peer = Arc::new(V8ActorExecutor::start().unwrap());
    let gate = executor.block_next_activation();
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-infinite", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::infinite_loop()).unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });

    gate.wait_entered().await;
    gate.release();
    executor
        .interrupt()
        .await
        .expect("thread-safe V8 termination succeeds");
    let error = spawning.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("interrupted"), "{error}");
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert!(
        snapshot
            .events()
            .iter()
            .any(|event| event.phase() == V8ActorPhase::DomainInterrupted)
    );

    let plugin = ForeignPlugin::new("fixture/v8-after-interrupt", Arc::clone(&peer));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    fiber.dispose().await.unwrap();
    peer.shutdown().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_actor_resources_zero(&executor);
    assert_actor_resources_zero(&peer);
}

#[cfg(feature = "test-support")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t109_hard_interrupt_must_retire_the_poisoned_domain() {
    assert_noncooperative_guest_is_retired("apply", V8GuestConfig::t109_infinite_apply()).await;
}

#[cfg(feature = "test-support")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p5_interrupt_retires_an_executing_sync_listener() {
    assert_noncooperative_guest_is_retired(
        "sync-listener",
        V8GuestConfig::p5_infinite_sync_listener(),
    )
    .await;
}

#[cfg(feature = "test-support")]
async fn assert_noncooperative_guest_is_retired(
    phase: &str,
    (config, checkpoint): (V8GuestConfig, cordis_js_exact_prototype::V8ActorBarrier),
) {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let peer = Arc::new(V8ActorExecutor::start().unwrap());
    let plugin = ForeignPlugin::new("fixture/t109-apply-peer", peer.clone());
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let survivor = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(survivor.state(), FiberState::Active);
    let plugin = ForeignPlugin::new("fixture/v8-infinite", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let mut spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });

    tokio::select! {
        ready = tokio::time::timeout(std::time::Duration::from_secs(5), checkpoint.wait_entered()) => {
            ready.expect("the targeted guest body started before interruption");
        }
        early = &mut spawning => panic!("guest settled before its interruption checkpoint: {early:?}"),
    }
    assert!(executor.actor_turn_active_for_test());
    executor
        .interrupt()
        .await
        .expect("thread-safe V8 termination succeeds");
    let error = spawning.await.unwrap().unwrap_err();
    assert!(
        error.to_string().contains(
            "foreign instance activation failed: V8 guest was interrupted during activate"
        ),
        "{error}"
    );
    println!("T109 {phase} receipt: {error}");
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert!(
        snapshot
            .events()
            .iter()
            .any(|event| event.phase() == V8ActorPhase::DomainInterrupted)
    );

    let plugin = ForeignPlugin::new("fixture/v8-after-interrupt", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).unwrap();
    let stale = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    assert!(
        stale.to_string().contains(
            "foreign instance allocation failed: V8 Compatibility Domain owner lease is stale"
        ),
        "{stale}"
    );
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Interrupted);
    assert_actor_resources_zero(&executor);

    assert_eq!(survivor.state(), FiberState::Active);
    survivor.restart().await.unwrap();
    assert_eq!(peer.snapshot().live_instances(), 1);
    survivor.dispose().await.unwrap();
    peer.shutdown().await.unwrap();
    assert_actor_resources_zero(&peer);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    executor.shutdown().await.unwrap();
    t109::assert_exact_instances_retired(&executor.snapshot(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    println!(
        "T109 {phase} target=interrupted peer=healthy stale_admission=refused instance_closes=1 publications=0 resources=0"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_crash_has_its_own_terminal_state_and_releases_the_isolate() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-actor-crash", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::actor_crash()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("actor crashed during activate"),
        "{error}"
    );
    executor.shutdown().await.unwrap();
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Crashed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
    assert_eq!(
        snapshot.events().last().unwrap().phase(),
        V8ActorPhase::DomainCrashed
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_catalog_binding_admits_the_v8_actor_through_the_existing_load_plan() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog
        .add_ready(actor_identity(), {
            let executor = Arc::clone(&executor);
            move |_: PluginRequest<'_>| {
                let plugin = ForeignPlugin::new("fixture/catalog-v8", Arc::clone(&executor));
                let definition = Plugin::prepare(&plugin, V8GuestConfig::selected_fixture())
                    .expect("fixed V8 definition prepares");
                Ok(PreparedPlugin::from_input(plugin, definition))
            }
        })
        .unwrap();
    let catalog = catalog.finish();
    let mut plan = LoadPlanBuilder::new();
    let mut entry = PluginEntry::new(serde_json::Value::Null);
    entry.key = Some("r5-v8-actor".into());
    let entry_id = plan.add_plugin(None, entry).unwrap();
    let root = Context::new();
    let outcome = plan.finish().unwrap().load(&root, &catalog).await;

    let EntryOutcome::Spawned { fiber_handle, .. } = outcome.entry(&entry_id).unwrap() else {
        panic!("the prepared V8 target did not enter the existing Loader lifecycle")
    };
    assert_eq!(fiber_handle.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_instances(), 1);
    fiber_handle.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_domains(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn distinct_entries_share_exact_esm_singletons_and_cycle_identity() {
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-module-identity.json")).unwrap();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/module-identity.mjs")).to_hex();
    assert_eq!(official["sourceSha256"].as_str(), Some(source_sha.as_str()));
    let expected = official["runs"].as_array().unwrap();
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let mut fibers = Vec::new();

    for expected_trace in expected {
        let plugin = ForeignPlugin::new("fixture/v8-module-identity", Arc::clone(&executor));
        let definition = Plugin::prepare(&plugin, V8GuestConfig::module_identity()).unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        assert_eq!(executor.snapshot().last_trace(), Some(expected_trace));
        fibers.push(fiber);
    }

    assert_eq!(executor.snapshot().live_instances(), 2);
    for fiber in fibers {
        fiber.dispose().await.unwrap();
    }
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_identity_failure_retains_the_exact_phase_and_terminal_state() {
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-module-identity.json")).unwrap();
    let expected = &official["failure"];
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-module-identity-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::module_identity_failure()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(expected["phase"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["name"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["message"].as_str().unwrap()));
    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_domains(), 1);
    assert_eq!(failed.live_instances(), 0);
    assert!(failed.events().iter().any(|event| {
        event.phase() == V8ActorPhase::TaskFailed
            && event
                .diagnostic()
                .is_some_and(|value| value.contains(expected["message"].as_str().unwrap()))
    }));
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );
    assert_eq!(
        expected["terminal"].as_str(),
        Some("instance-closed-domain-running")
    );

    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_level_await_and_literal_dynamic_import_match_official_order() {
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-tla-dynamic.json")).unwrap();
    let source_sha =
        Sha256Digest::of(include_bytes!("../fixtures/scenarios/tla-dynamic.mjs")).to_hex();
    assert_eq!(official["sourceSha256"].as_str(), Some(source_sha.as_str()));
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-tla-dynamic", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::tla_dynamic()).unwrap();

    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace(), Some(&official["allowed"]));
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_actor_resources_zero(&executor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_environment_import_reports_profile_phase_and_terminal() {
    let official: Value =
        serde_json::from_str(include_str!("../artifacts/official-tla-dynamic.json")).unwrap();
    let expected = &official["failure"];
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-tla-dynamic-denied", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::tla_dynamic_denied()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(expected["phase"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["name"].as_str().unwrap()));
    assert!(diagnostic.contains(expected["message"].as_str().unwrap()));
    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_domains(), 1);
    assert_eq!(failed.live_instances(), 0);
    assert!(failed.events().iter().any(|event| {
        event.phase() == V8ActorPhase::TaskFailed
            && event
                .diagnostic()
                .is_some_and(|value| value.contains(expected["message"].as_str().unwrap()))
    }));
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );
    assert_eq!(
        expected["terminal"].as_str(),
        Some("instance-closed-domain-running")
    );

    executor.shutdown().await.unwrap();
    assert_actor_resources_zero(&executor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_private_cordis_source_import_fails_at_module_resolution() {
    let executor = Arc::new(V8ActorExecutor::start().unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/v8-private-cordis-import", Arc::clone(&executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::private_cordis_import()).unwrap();

    let error = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("module-resolution"));
    assert!(diagnostic.contains("cordis/lib/index.js"));
    assert!(!diagnostic.contains("unexpectedly resolved"));

    let failed = executor.snapshot();
    assert_eq!(failed.terminal(), V8ActorTerminal::Running);
    assert_eq!(failed.live_domains(), 1);
    assert_eq!(failed.live_instances(), 0);
    assert_eq!(
        failed.events().last().unwrap().phase(),
        V8ActorPhase::InstanceClosed
    );

    executor.shutdown().await.unwrap();
    assert_actor_resources_zero(&executor);
}

fn assert_actor_resources_zero(executor: &V8ActorExecutor) {
    let terminal = executor.snapshot();
    assert!(matches!(
        terminal.terminal(),
        V8ActorTerminal::Closed | V8ActorTerminal::Interrupted
    ));
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

fn actor_identity() -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: "r5-v8-actor",
        package_name: "@r5/cordis-exact-fixtures",
        package_version: None,
        artifact_sha256: "2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824"
            .parse::<Sha256Digest>()
            .unwrap(),
        entrypoint: "<t025-selected-fixture-probe>",
        module_graph_sha256: Some(selected_fixture_digest()),
        executor_id: "v8-actor",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-selected",
        environment_profile: "minimal-ecmascript",
    })
    .unwrap()
}

fn selected_fixture_digest() -> Sha256Digest {
    let mut bytes = Vec::new();
    for source in [
        include_bytes!("../fixtures/scenarios/context.mjs").as_slice(),
        include_bytes!("../fixtures/scenarios/modules.mjs").as_slice(),
        include_bytes!("../fixtures/modules/cycle-a.mjs").as_slice(),
        include_bytes!("../fixtures/modules/cycle-b.mjs").as_slice(),
        include_bytes!("../fixtures/modules/singleton.mjs").as_slice(),
        include_bytes!("../fixtures/modules/tla.mjs").as_slice(),
    ] {
        bytes.extend_from_slice(&(source.len() as u64).to_be_bytes());
        bytes.extend_from_slice(source);
    }
    Sha256Digest::of(&bytes)
}

async fn wait_for_admitted_then_removed(
    observed: &mut tokio::sync::mpsc::UnboundedReceiver<(ResidencyChange, cordis_core::FiberId)>,
) {
    let mut admitted = Vec::new();
    let mut removed = Vec::new();
    loop {
        let (change, fiber) = observed.recv().await.unwrap();
        match change {
            ResidencyChange::Admitted => admitted.push(fiber),
            ResidencyChange::Removed => removed.push(fiber),
        }
        if admitted
            .iter()
            .any(|admitted| removed.iter().any(|removed| removed == admitted))
        {
            return;
        }
    }
}
