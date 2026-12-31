//! Multiple ordinary Cordis Fibers lease one real V8 Compatibility Domain.

use cordis_core::event::observer_sync;
use cordis_core::observation::{ResidencyChange, RuntimeObservation};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{ForeignPlugin, PluginExecutor};
use cordis_js_exact_prototype::{
    V8ActorError, V8ActorExecutor, V8ActorPhase, V8ActorTerminal, V8CompatibilityDomainId,
    V8GuestConfig,
};
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/shared-v8-domain").unwrap()
}

async fn spawn_identity(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    label: &str,
) -> cordis_core::FiberHandle {
    let plugin = ForeignPlugin::new(format!("fixture/{label}"), Arc::clone(executor));
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::shared_module_identity(domain(), label),
    )
    .unwrap();
    root.spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_real_fibers_share_identity_and_only_the_last_lease_closes_the_domain() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let first = spawn_identity(&root, &executor, "first").await;
    let second = spawn_identity(&root, &executor, "second").await;
    let official: Value = serde_json::from_str(include_str!(
        "../artifacts/official-domain-lease-trace.json"
    ))
    .unwrap();

    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_domain_leases(), 3);
    assert!(snapshot.owner_lease_live());
    assert_eq!(
        snapshot.completed_traces(),
        official["activations"].as_array().unwrap()
    );
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().live_domain_leases(), 2);

    first.dispose().await.unwrap();
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_domains(), 1);
    assert_eq!(snapshot.live_instances(), 1);
    assert_eq!(snapshot.live_domain_leases(), 1);
    assert_eq!(
        snapshot.completed_traces().last(),
        official["disposals"].get(0)
    );

    second.dispose().await.unwrap();
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
    assert_eq!(
        snapshot.completed_traces().last(),
        official["disposals"].get(1)
    );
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
            V8ActorPhase::InstanceAllocated,
            V8ActorPhase::ActivationStarted,
            V8ActorPhase::TaskCompleted,
            V8ActorPhase::DomainOwnerReleased,
            V8ActorPhase::InstanceClosed,
            V8ActorPhase::InstanceClosed,
            V8ActorPhase::DomainClosed,
        ]
    );
    assert_no_ordinary_fibers(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_uses_a_fresh_generation_lease_without_replacing_module_identity() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fiber = spawn_identity(&root, &executor, "restart").await;
    let stale = executor.take_generation_handles().pop().unwrap();

    fiber.restart().await.unwrap();
    assert!(stale.validate().is_err());
    let replacement = executor.take_generation_handles().pop().unwrap();
    assert_eq!(replacement.validate(), Ok(()));
    let activations = executor
        .snapshot()
        .completed_traces()
        .iter()
        .filter(|trace| trace["kind"] == "activate")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(activations.len(), 2);
    assert_eq!(activations[0]["firstInDomain"], true);
    assert_eq!(activations[1]["firstInDomain"], false);
    assert_eq!(activations[1]["sameObjectIdentity"], true);
    assert_eq!(executor.snapshot().live_domain_leases(), 2);

    executor.release_owner_lease().await.unwrap();
    fiber.dispose().await.unwrap();
    assert!(replacement.validate().is_err());
    assert_terminal_zero(&executor.snapshot());
    assert_no_ordinary_fibers(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_activation_and_both_cancellation_windows_release_only_their_generation_lease() {
    const POST_DELIVERY: &str = "fixture/post-delivery";
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let (observations, mut observed) = tokio::sync::mpsc::unbounded_channel();
    root.observe_runtime(observer_sync(move |_, record| {
        if let RuntimeObservation::FiberResidency { change, fiber, .. } = record
            && fiber.name() == POST_DELIVERY
        {
            let _ = observations.send((change, fiber.id().clone()));
        }
        Ok::<_, Infallible>(())
    }))
    .unwrap();
    let survivor = spawn_identity(&root, &executor, "survivor").await;

    let failing = ForeignPlugin::new("fixture/failure", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &failing,
        V8GuestConfig::shared_module_identity_failure(domain()),
    )
    .unwrap();
    let error = root
        .spawn(PreparedPlugin::from_input(failing, definition))
        .await
        .unwrap_err();
    let official: Value = serde_json::from_str(include_str!(
        "../artifacts/official-domain-lease-trace.json"
    ))
    .unwrap();
    assert!(
        error
            .to_string()
            .contains(official["failure"]["message"].as_str().unwrap())
            && error
                .to_string()
                .contains(official["failure"]["name"].as_str().unwrap()),
        "{error}"
    );
    assert_eq!(executor.snapshot().live_domain_leases(), 2);

    let pre_delivery = executor.block_next_instantiate();
    let plugin = ForeignPlugin::new("fixture/pre-delivery", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::shared_module_identity(domain(), "pre-delivery"),
    )
    .unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });
    pre_delivery.wait_entered().await;
    assert_eq!(executor.snapshot().live_domain_leases(), 3);
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    pre_delivery.release();
    pre_delivery.wait_cleaned().await;
    assert_eq!(executor.snapshot().live_domain_leases(), 2);

    let post_delivery = executor.block_next_activation();
    let plugin = ForeignPlugin::new(POST_DELIVERY, Arc::clone(&executor));
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::shared_module_identity(domain(), "post-delivery"),
    )
    .unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });
    post_delivery.wait_entered().await;
    assert_eq!(executor.snapshot().live_domain_leases(), 3);
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    post_delivery.release();
    post_delivery.wait_cleaned().await;
    wait_for_admitted_then_removed(&mut observed).await;
    assert_eq!(executor.snapshot().live_domain_leases(), 2);

    executor.release_owner_lease().await.unwrap();
    survivor.dispose().await.unwrap();
    assert_terminal_zero(&executor.snapshot());
    assert_no_ordinary_fibers(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_domain_and_stale_owner_lease_fail_closed_without_engine_allocations() {
    let executor = V8ActorExecutor::start_compatibility_domain(
        domain(),
        cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
    )
    .unwrap();
    let wrong = V8CompatibilityDomainId::new("fixture/wrong-domain").unwrap();
    let error = executor
        .prepare(V8GuestConfig::shared_module_identity(wrong, "wrong"))
        .unwrap_err();
    assert!(matches!(error, V8ActorError::DomainMismatch { .. }));
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(executor.snapshot().live_domain_leases(), 1);

    executor.release_owner_lease().await.unwrap();
    assert_eq!(
        executor.release_owner_lease().await,
        Err(V8ActorError::StaleDomainLease)
    );
    assert_terminal_zero(&executor.snapshot());
}

fn assert_terminal_zero(snapshot: &cordis_js_exact_prototype::V8ActorSnapshot) {
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

fn assert_no_ordinary_fibers(root: &Context) {
    assert_eq!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .filter(|fiber| fiber.role() == cordis_core::lifecycle::FiberRole::Ordinary)
            .count(),
        0
    );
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
