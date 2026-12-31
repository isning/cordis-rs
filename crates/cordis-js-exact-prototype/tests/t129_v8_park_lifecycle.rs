//! Lifecycle transactions join a real parked V8 capability callback.

use cordis_core::__internal::{PortableExecutionDomain, capture_foreign_context};
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{ForeignPlugin, NativePortableCodecError, NativePortableService};
use cordis_js_exact_prototype::{
    V8ActorBarrier, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::plan::{LoadPlanBuilder, PluginEntry};
use cordis_loader::resolver::PluginRequest;
use std::convert::Infallible;
use std::sync::Arc;

mod echo {
    #![allow(dead_code)]
    use super::*;

    fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
        NativePortableCodecError {
            code: code.into(),
            message: message.into(),
        }
    }

    include!("../fixtures/portable/generated_echo.rs");

    pub(super) fn contract() -> PortableContract {
        GeneratedEcho::contract()
    }

    pub(super) fn request() -> ValuePacket {
        GeneratedEcho::encode_request(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .unwrap()
    }
}

fn prepared(
    name: &'static str,
    executor: &Arc<V8ActorExecutor>,
    config: V8GuestConfig,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

struct ParkedCycle {
    root: Context,
    provider_executor: Arc<V8ActorExecutor>,
    source_executor: Arc<V8ActorExecutor>,
    consumer_executor: Arc<V8ActorExecutor>,
    provider: FiberHandle,
    source: FiberHandle,
    unrelated: FiberHandle,
    barrier: V8ActorBarrier,
    consumer: Option<tokio::task::JoinHandle<Option<FiberHandle>>>,
}

impl ParkedCycle {
    async fn start() -> Self {
        let root = Context::new();
        let provider_domain = V8CompatibilityDomainId::new("t129/provider").unwrap();
        let source_domain = V8CompatibilityDomainId::new("t129/source").unwrap();
        let consumer_domain = V8CompatibilityDomainId::new("t129/consumer").unwrap();
        let provider_executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                provider_domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let source_executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                source_domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let consumer_executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                consumer_domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let provider = root
            .spawn(prepared(
                "t129/provider",
                &provider_executor,
                V8GuestConfig::portable_capability_call_provider(provider_domain),
            ))
            .await
            .unwrap();
        let source = root
            .spawn(prepared(
                "t129/source",
                &source_executor,
                V8GuestConfig::portable_capability_call_source(source_domain.clone()),
            ))
            .await
            .unwrap();
        let unrelated = root
            .spawn(prepared(
                "t129/unrelated-source-generation",
                &source_executor,
                V8GuestConfig::portable_capability_retained(source_domain.clone()),
            ))
            .await
            .unwrap();
        let barrier = source_executor.block_next_parked_callback();
        let consumer = tokio::spawn({
            let root = root.clone();
            let consumer_executor = Arc::clone(&consumer_executor);
            async move {
                root.spawn(prepared(
                    "t129/consumer",
                    &consumer_executor,
                    V8GuestConfig::portable_capability_call_consumer(consumer_domain),
                ))
                .await
                .ok()
            }
        });
        barrier.wait_entered().await;
        Self {
            root,
            provider_executor,
            source_executor,
            consumer_executor,
            provider,
            source,
            unrelated,
            barrier,
            consumer: Some(consumer),
        }
    }

    async fn join_consumer(&mut self) -> Option<FiberHandle> {
        self.consumer.take().unwrap().await.unwrap()
    }

    async fn replacement_roundtrip(&self) -> FiberHandle {
        let domain = V8CompatibilityDomainId::new("t129/replacement-consumer").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let consumer = self
            .root
            .spawn(prepared(
                "t129/replacement-consumer",
                &executor,
                V8GuestConfig::portable_capability_call_consumer(domain),
            ))
            .await
            .unwrap();
        consumer.dispose().await.unwrap();
        executor.release_owner_lease().await.unwrap();
        consumer
    }

    fn assert_core_zero(&self) {
        assert_eq!(
            capture_foreign_context(&self.root)
                .unwrap()
                .portable_capability_snapshot()
                .unwrap(),
            Default::default()
        );
    }

    async fn finish(self) {
        if self.source.state() != FiberState::Disposed {
            self.source.dispose().await.unwrap();
        }
        if self.provider.state() != FiberState::Disposed {
            self.provider.dispose().await.unwrap();
        }
        if self.unrelated.state() != FiberState::Disposed {
            self.unrelated.dispose().await.unwrap();
        }
        self.consumer_executor.release_owner_lease().await.unwrap();
        if self.source_executor.snapshot().terminal() == V8ActorTerminal::Running {
            self.source_executor.release_owner_lease().await.unwrap();
        }
        self.provider_executor.release_owner_lease().await.unwrap();
        self.assert_core_zero();
        for snapshot in [
            self.provider_executor.snapshot(),
            self.source_executor.snapshot(),
            self.consumer_executor.snapshot(),
        ] {
            assert_eq!(snapshot.live_portable_invocations(), 0);
            assert_eq!(snapshot.live_capability_owned(), 0);
            assert_eq!(snapshot.live_capability_refs(), 0);
            assert_eq!(snapshot.live_capability_senders(), 0);
            assert_eq!(snapshot.live_capability_receivers(), 0);
            assert_eq!(snapshot.unjoined_actor_threads(), 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_joins_parked_callback_and_replacement_remains_healthy() {
    let mut cycle = ParkedCycle::start().await;
    let restarting = tokio::spawn({
        let source = cycle.source.clone();
        async move { source.restart().await }
    });
    cycle
        .source_executor
        .wait_parked_generation_closing_for_test()
        .await;
    assert!(!restarting.is_finished());
    assert!(!cycle.consumer.as_ref().unwrap().is_finished());
    assert!(matches!(
        cycle.source.state(),
        FiberState::Active | FiberState::Unloading
    ));
    cycle.barrier.release();
    restarting.await.unwrap().unwrap();
    let _ = cycle.join_consumer().await;
    assert_eq!(cycle.source.state(), FiberState::Active);
    cycle.replacement_roundtrip().await;
    cycle.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispose_joins_parked_callback_and_new_source_replaces_stale_occurrence() {
    let mut cycle = ParkedCycle::start().await;
    let disposing = tokio::spawn({
        let source = cycle.source.clone();
        async move { source.dispose().await }
    });
    cycle
        .source_executor
        .wait_parked_dispose_claimed_for_test()
        .await;
    assert!(!disposing.is_finished());
    assert!(!cycle.consumer.as_ref().unwrap().is_finished());
    assert!(matches!(
        cycle.source.state(),
        FiberState::Active | FiberState::Unloading
    ));
    cycle.barrier.release();
    disposing.await.unwrap().unwrap();
    let _ = cycle.join_consumer().await;
    assert_eq!(cycle.source.state(), FiberState::Disposed);
    let domain = V8CompatibilityDomainId::new("t129/source").unwrap();
    cycle.source = cycle
        .root
        .spawn(prepared(
            "t129/source-replacement",
            &cycle.source_executor,
            V8GuestConfig::portable_capability_call_source(domain),
        ))
        .await
        .unwrap();
    cycle.replacement_roundtrip().await;
    cycle.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hard_interrupt_retires_parked_actor_and_replacement_remains_healthy() {
    let mut cycle = ParkedCycle::start().await;
    let old_executor = Arc::clone(&cycle.source_executor);
    let old_leases = old_executor.take_generation_handles();
    assert_eq!(old_leases.len(), 2);
    assert!(old_leases.iter().all(|lease| lease.validate().is_ok()));
    let context = capture_foreign_context(&cycle.root).unwrap();
    assert!(
        context
            .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
            .is_ok()
    );
    let service = ServiceName::new("cordis.test.generated.cycle-source");
    let old_occurrence = context.try_portable(&service, &echo::contract()).unwrap();
    // The interrupt command can wake the nested guest before its test checkpoint
    // is released. Keep the turn acknowledgement resident while checking the claim.
    let finishing = old_executor.block_next_turn_completion();
    let interrupting = tokio::spawn({
        let executor = Arc::clone(&cycle.source_executor);
        async move { executor.interrupt().await }
    });
    cycle
        .source_executor
        .wait_interrupt_claimed_for_test()
        .await;
    assert!(!interrupting.is_finished());
    assert!(!cycle.consumer.as_ref().unwrap().is_finished());
    assert!(matches!(
        cycle.source.state(),
        FiberState::Active | FiberState::Unloading
    ));
    cycle.barrier.release();
    finishing.wait_entered().await;
    finishing.release();
    interrupting.await.unwrap().unwrap();
    let _ = cycle.join_consumer().await;
    assert_eq!(cycle.source.state(), FiberState::Disposed);
    let domain = V8CompatibilityDomainId::new("t129/source").unwrap();
    assert_eq!(cycle.unrelated.state(), FiberState::Disposed);
    assert_eq!(
        old_executor.snapshot().terminal(),
        V8ActorTerminal::Interrupted
    );
    assert_eq!(old_executor.snapshot().unjoined_actor_threads(), 0);
    cycle.source_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    cycle.source = cycle
        .root
        .spawn(prepared(
            "t129/source-after-interrupt",
            &cycle.source_executor,
            V8GuestConfig::portable_capability_call_source(domain),
        ))
        .await
        .unwrap();
    assert!(old_leases.iter().all(|lease| lease.validate().is_err()));
    assert!(matches!(
        old_occurrence.invoke(echo::request()).await,
        Err(PortableServiceError::StaleOccurrence { service: stale }) if stale == service
    ));
    cycle.replacement_roundtrip().await;
    cycle.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_joins_parked_callback_before_actor_terminal_barrier() {
    let mut cycle = ParkedCycle::start().await;
    // Once shutdown claims the generation it can cancel the parked
    // Promise independently of the guest checkpoint.
    let finishing = cycle.source_executor.block_next_turn_completion();
    let shutting_down = tokio::spawn({
        let executor = Arc::clone(&cycle.source_executor);
        async move { executor.shutdown().await }
    });
    cycle.source_executor.wait_shutdown_claimed_for_test().await;
    assert!(!shutting_down.is_finished());
    assert!(!cycle.consumer.as_ref().unwrap().is_finished());
    // The terminal claim and Unloading publication are intentionally adjacent;
    // either may be visible while the parked callback still owns the barrier.
    assert!(matches!(
        cycle.source.state(),
        FiberState::Active | FiberState::Unloading
    ));
    cycle.barrier.release();
    finishing.wait_entered().await;
    finishing.release();
    shutting_down.await.unwrap().unwrap();
    let _ = cycle.join_consumer().await;
    assert_eq!(cycle.source.state(), FiberState::Disposed);
    assert_eq!(
        cycle.source_executor.snapshot().terminal(),
        V8ActorTerminal::Closed
    );
    assert_eq!(cycle.provider.state(), FiberState::Active);
    cycle.finish().await;
}

struct ExecutorInfrastructure {
    executors: [Arc<V8ActorExecutor>; 3],
    cleanup: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<[V8ActorTerminal; 3]>>>,
}

impl Plugin for ExecutorInfrastructure {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, _: &()) -> Result<(), Infallible> {
        let executors = self.executors.clone();
        let cleanup = self.cleanup.lock().take().unwrap();
        context
            .effect(move || async move {
                let terminals = executors.map(|executor| {
                    let snapshot = executor.snapshot();
                    assert_eq!(snapshot.live_instances(), 0);
                    assert_eq!(snapshot.unjoined_actor_threads(), 0);
                    snapshot.terminal()
                });
                cleanup.send(terminals).unwrap();
            })
            .unwrap();
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harness_shutdown_joins_real_parked_v8_callback_before_domain_shutdown() {
    let root = Context::new();
    let provider_domain = V8CompatibilityDomainId::new("t131/provider").unwrap();
    let source_domain = V8CompatibilityDomainId::new("t131/source").unwrap();
    let consumer_domain = V8CompatibilityDomainId::new("t131/consumer").unwrap();
    let provider_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            provider_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let source_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            source_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let consumer_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            consumer_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (cleanup, mut infrastructure_terminal) = tokio::sync::oneshot::channel();
    let infrastructure = root
        .spawn(PreparedPlugin::from_input(
            ExecutorInfrastructure {
                executors: [
                    provider_executor.clone(),
                    source_executor.clone(),
                    consumer_executor.clone(),
                ],
                cleanup: parking_lot::Mutex::new(Some(cleanup)),
            },
            (),
        ))
        .await
        .unwrap();
    let mut builder = LoadPlanBuilder::new();
    let mut provider_entry = PluginEntry::new(serde_json::Value::Null);
    provider_entry.key = Some("provider".into());
    let provider_entry = builder.add_plugin(None, provider_entry).unwrap();
    let mut source_entry = PluginEntry::new(serde_json::Value::Null);
    source_entry.key = Some("source".into());
    let source_entry = builder.add_plugin(None, source_entry).unwrap();
    let provider_for_resolver = Arc::clone(&provider_executor);
    let source_for_resolver = Arc::clone(&source_executor);
    let resolver = move |request: PluginRequest<'_>| {
        Ok::<_, Infallible>(Some(match request.resolve_key() {
            "provider" => prepared(
                "t131/provider",
                &provider_for_resolver,
                V8GuestConfig::portable_capability_call_provider(provider_domain.clone()),
            ),
            "source" => prepared(
                "t131/source",
                &source_for_resolver,
                V8GuestConfig::portable_capability_call_source(source_domain.clone()),
            ),
            _ => unreachable!(),
        }))
    };
    let outcome = builder.finish().unwrap().load(&root, &resolver).await;
    let expected: Vec<_> = [source_entry, provider_entry]
        .into_iter()
        .map(|entry| {
            let cordis_loader::outcome::EntryOutcome::Spawned { fiber_handle, .. } =
                outcome.entry(&entry).unwrap()
            else {
                panic!("expected a Loader-owned guest for {entry:?}");
            };
            let (generation, domain) = fiber_handle.harness_identity();
            (entry, fiber_handle.clone(), generation, domain.unwrap())
        })
        .collect();
    let barrier = source_executor.block_next_parked_callback();
    let consumer = tokio::spawn({
        let root = root.clone();
        let consumer_executor = Arc::clone(&consumer_executor);
        async move {
            root.spawn(prepared(
                "t131/consumer",
                &consumer_executor,
                V8GuestConfig::portable_capability_call_consumer(consumer_domain),
            ))
            .await
        }
    });
    barrier.wait_entered().await;
    let shutdown = tokio::spawn(outcome.shutdown());
    source_executor.wait_parked_dispose_claimed_for_test().await;
    assert!(!shutdown.is_finished());
    assert!(!consumer.is_finished());
    assert_eq!(infrastructure.state(), FiberState::Active);
    assert!(matches!(
        infrastructure_terminal.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    barrier.release();
    let receipt = shutdown.await.unwrap();
    assert_eq!(receipt.members.len(), expected.len());
    assert_eq!(receipt.domains.len(), expected.len());
    for ((entry, fiber, generation, domain), member) in expected.iter().zip(&receipt.members) {
        assert_eq!(&member.entry, entry);
        assert_eq!(member.fiber, fiber.id());
        assert_eq!(member.generation, generation.clone().into());
        assert_eq!(member.claim, cordis_loader::ShutdownClaim::Won);
        assert_eq!(member.final_state, FiberState::Disposed);
        assert_eq!(fiber.state(), FiberState::Disposed);
        assert!(member.cleanup.is_empty());
        assert!(receipt.domains.iter().any(|result| {
            result.identity == (*domain).into()
                && result.outcome == cordis_loader::ShutdownDomainOutcome::Shutdown
        }));
    }
    match consumer.await.unwrap() {
        Ok(consumer) => consumer.dispose().await.unwrap(),
        Err(cordis_core::lifecycle::SpawnError::InitialApply(failure)) => {
            assert_eq!(
                failure.kind(),
                cordis_core::lifecycle::PluginFailureKind::ReturnedError
            );
            assert!(
                failure
                    .diagnostic()
                    .starts_with("foreign instance activation failed:")
            );
            assert!(failure.diagnostic().contains(
                "PortableServiceError: service `cordis.test.generated.cycle-source` occurrence is stale"
            ));
        }
        Err(error) => panic!("unexpected consumer shutdown settlement: {error:?}"),
    }
    consumer_executor.release_owner_lease().await.unwrap();
    assert_eq!(infrastructure.state(), FiberState::Active);
    infrastructure.dispose().await.unwrap();
    assert_eq!(
        infrastructure_terminal.await.unwrap(),
        [V8ActorTerminal::Closed; 3]
    );
    assert_eq!(infrastructure.state(), FiberState::Disposed);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
}

async fn retained_outcome(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
    key: &'static str,
) -> cordis_loader::LoadOutcome {
    let mut builder = LoadPlanBuilder::new();
    let mut entry = PluginEntry::new(serde_json::Value::Null);
    entry.key = Some(key.into());
    builder.add_plugin(None, entry).unwrap();
    let executor = Arc::clone(executor);
    builder
        .finish()
        .unwrap()
        .load(root, &move |_request: PluginRequest<'_>| {
            Ok::<_, Infallible>(Some(prepared(
                key,
                &executor,
                V8GuestConfig::portable_capability_retained(domain.clone()),
            )))
        })
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_v8_domain_retires_only_after_every_outcome_and_direct_member_end() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("t131/shared-domain").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let first = retained_outcome(&root, &executor, domain.clone(), "t131/first").await;
    let second = retained_outcome(&root, &executor, domain.clone(), "t131/second").await;
    let direct = root
        .spawn(prepared(
            "t131/direct",
            &executor,
            V8GuestConfig::portable_capability_retained(domain),
        ))
        .await
        .unwrap();

    let first_receipt = first.shutdown().await;
    assert!(matches!(
        first_receipt.domains[0].outcome,
        cordis_loader::ShutdownDomainOutcome::Retained { members: 2 }
    ));
    assert_eq!(
        second.fiber_handles().next().unwrap().state(),
        FiberState::Active
    );
    assert_eq!(direct.state(), FiberState::Active);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Running);

    let second_receipt = second.shutdown().await;
    assert!(matches!(
        second_receipt.domains[0].outcome,
        cordis_loader::ShutdownDomainOutcome::Retained { members: 1 }
    ));
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Running);

    direct.dispose().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_spawn_does_not_orphan_the_parked_callback() {
    let mut cycle = ParkedCycle::start().await;
    let consumer = cycle.consumer.take().unwrap();
    consumer.abort();
    assert!(consumer.await.unwrap_err().is_cancelled());
    let disposing = tokio::spawn({
        let source = cycle.source.clone();
        async move { source.dispose().await }
    });
    cycle
        .source_executor
        .wait_parked_dispose_claimed_for_test()
        .await;
    assert!(!disposing.is_finished());
    assert!(matches!(
        cycle.source.state(),
        FiberState::Active | FiberState::Unloading
    ));
    cycle.barrier.release();
    disposing.await.unwrap().unwrap();
    assert_eq!(cycle.source.state(), FiberState::Disposed);
    cycle.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unrelated_read_waits_behind_parked_turn_without_cancelling_it() {
    let mut cycle = ParkedCycle::start().await;
    let read_queued = cycle.source_executor.acknowledge_next_read_queued();
    let reading = tokio::spawn({
        let executor = Arc::clone(&cycle.source_executor);
        async move { executor.resolved_event_failure_receipt(1).await }
    });
    read_queued.wait_entered().await;
    assert!(!reading.is_finished());
    assert!(!cycle.consumer.as_ref().unwrap().is_finished());
    assert_eq!(cycle.source.state(), FiberState::Active);
    cycle.barrier.release();
    assert_eq!(reading.await.unwrap().unwrap(), None);
    let consumer = cycle
        .join_consumer()
        .await
        .expect("outer invocation completes");
    assert_eq!(consumer.state(), FiberState::Active);
    consumer.dispose().await.unwrap();
    assert_eq!(cycle.source.state(), FiberState::Active);
    cycle.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unrelated_close_waits_behind_parked_turn_without_cancelling_it() {
    let mut cycle = ParkedCycle::start().await;
    let close_queued = cycle.source_executor.acknowledge_next_close_queued();
    let closing = tokio::spawn({
        let unrelated = cycle.unrelated.clone();
        async move { unrelated.dispose().await }
    });
    close_queued.wait_entered().await;
    assert!(!closing.is_finished());
    assert!(!cycle.consumer.as_ref().unwrap().is_finished());
    assert_eq!(cycle.source.state(), FiberState::Active);
    cycle.barrier.release();
    closing.await.unwrap().unwrap();
    assert_eq!(cycle.unrelated.state(), FiberState::Disposed);
    let consumer = cycle
        .join_consumer()
        .await
        .expect("outer invocation completes normally");
    assert_eq!(consumer.state(), FiberState::Active);
    consumer.dispose().await.unwrap();
    assert_eq!(cycle.source.state(), FiberState::Active);
    cycle.finish().await;
}
