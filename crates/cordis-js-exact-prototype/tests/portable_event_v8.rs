//! Generated V8 Event dispatcher over Core's authoritative EventStore.

#[path = "support/t109.rs"]
mod t109;

use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    PortableEventFailure, QueryOutcome,
};
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignPlugin, NativePortableCodecError, NativePortableContextExt,
    NativePortableEvent, NativePortableEventContextExt, NativePortableEventError,
    NativePortableNext, NativePortableService,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

include!("../../cordis-executor/fixtures/portable/generated_lookup.rs");
include!("../fixtures/portable/generated_echo.rs");

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

#[derive(Default)]
struct ListenerCalls {
    first: AtomicUsize,
    second: AtomicUsize,
    third: AtomicUsize,
}

struct NativeListeners(Arc<ListenerCalls>);

struct FailingNativeAround;

struct TransformingNativeAround;

impl Plugin for TransformingNativeAround {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let _registration = Lookup::on_around(
            &context,
            ListenerOptions::default(),
            |value, next| async move {
                let output = next.call(format!("native-before:{value}")).await?;
                Ok(format!("{output}:native-after"))
            },
        )?;
        Ok(())
    }
}

impl Plugin for FailingNativeAround {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let _registration =
            Lookup::on_around(&context, ListenerOptions::default(), |_, _| async move {
                panic!("native downstream invocation panic");
                #[allow(unreachable_code)]
                Ok::<String, NativePortableEventError>(String::new())
            })?;
        Ok(())
    }
}

impl Plugin for NativeListeners {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let first_calls = self.0.clone();
        let _first = Lookup::on_query(&context, ListenerOptions::default(), move |value| {
            first_calls.first.fetch_add(1, Ordering::SeqCst);
            async move {
                if value == "domain" {
                    return Err(PortableEventFailure {
                        code: "lookup/rejected".into(),
                        message: "native lookup rejected the request".into(),
                    });
                }
                if value == "panic" {
                    panic!("native lookup responder panicked");
                }
                Ok((value == "first").then(|| "first-answer".to_string()))
            }
        })?;
        let second_calls = self.0.clone();
        let _second = Lookup::on_query(&context, ListenerOptions::default(), move |value| {
            second_calls.second.fetch_add(1, Ordering::SeqCst);
            async move { Ok(Some(format!("native:{value}"))) }
        })?;
        let third_calls = self.0.clone();
        let _third = Lookup::on_query(&context, ListenerOptions::default(), move |_| {
            third_calls.third.fetch_add(1, Ordering::SeqCst);
            async move {
                Err(PortableEventFailure {
                    code: "fixture/unreachable-third".into(),
                    message: "query continued after its first answer".into(),
                })
            }
        })?;
        Ok(())
    }
}

async fn run_error_scenario(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    config: V8GuestConfig,
) -> serde_json::Value {
    let plugin = ForeignPlugin::new("fixture/portable-event-v8-error", executor.clone());
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let trace = executor.snapshot().last_trace().cloned().unwrap();
    fiber.dispose().await.unwrap();
    trace
}

async fn run_domain_failure_scenario(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
) -> (
    serde_json::Value,
    cordis_core::event::ListenerRegistrationId,
    u32,
) {
    let plugin = ForeignPlugin::new("fixture/portable-event-v8-domain-error", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_domain_failure(domain),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let trace = executor.snapshot().last_trace().cloned().unwrap();
    let receipt = trace["portableEventError"]["receipt"].as_u64().unwrap() as u32;
    let identity = executor
        .resolved_event_failure_receipt(receipt)
        .await
        .unwrap()
        .expect("guest consumed and released the instance-owned receipt");
    fiber.dispose().await.unwrap();
    (trace, identity, receipt)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_v8_dispatcher_reaches_native_listener_through_core_event_store() {
    let root = Context::new();
    let calls = Arc::new(ListenerCalls::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(
            NativeListeners(calls.clone()),
            (),
        ))
        .await
        .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let plugin = ForeignPlugin::new("fixture/portable-event-v8", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_query_consumer(domain),
    )
    .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&json!({ "portableEvent": "native:v8" }))
    );
    assert_eq!(calls.first.load(Ordering::SeqCst), 1);
    assert_eq!(calls.second.load(Ordering::SeqCst), 1);
    assert_eq!(calls.third.load(Ordering::SeqCst), 0);

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert!(root.runtime_snapshot().services().is_empty());
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_eq!(terminal.live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_v8_waterfall_resumes_its_tail_with_the_around_transformed_packet() {
    let root = Context::new();
    let around = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-waterfall").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let plugin = ForeignPlugin::new("fixture/portable-event-v8-waterfall", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_waterfall_consumer(domain),
    )
    .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&json!({
            "portableEventWaterfall": "v8-tail:native-before:v8:native-after"
        }))
    );
    consumer.restart().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);

    consumer.dispose().await.unwrap();
    around.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_v8_waterfall_consumer_hard_interrupt_reclaims_its_adapter_ledger() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-waterfall-interrupt").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-waterfall-interrupt", executor.clone());
    let (config, checkpoint) = V8GuestConfig::portable_event_waterfall_checkpoint(domain);
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
        }
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    assert!(executor.actor_turn_active_for_test());
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move { executor.interrupt().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            assert!(
                !interrupting.is_finished(),
                "interrupt refused the live turn"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("interrupt atomically claims the suspended generation turn");
    checkpoint.release();
    interrupting.await.unwrap().unwrap();
    assert!(spawning.await.unwrap().is_err());
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.live_portable_event_waterfalls(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

fn active_v8_waterfall_provider(
    executor: Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
) -> (PreparedPlugin, cordis_js_exact_prototype::V8ActorBarrier) {
    let plugin = ForeignPlugin::new("fixture/v8-active-waterfall", executor);
    let (config, checkpoint) =
        V8GuestConfig::portable_service_provider_checkpoint(domain, "active-waterfall");
    let definition = Plugin::prepare(&plugin, config).unwrap();
    (PreparedPlugin::from_input(plugin, definition), checkpoint)
}

async fn wait_v8_waterfall_zero(executor: &V8ActorExecutor) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while executor.snapshot().live_portable_event_waterfalls() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("V8 waterfall suspension drains without generation disposal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_v8_waterfall_caller_cancellation_drains_its_suspension() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-cancel").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let (provider, checkpoint) = active_v8_waterfall_provider(executor.clone(), domain);
    let fiber = root.spawn(provider).await.unwrap();
    let reference = Arc::new(root.try_native::<GeneratedEcho>().unwrap());
    let invocation_reference = reference.clone();
    let invoking = tokio::spawn(async move {
        invocation_reference
            .invoke(GeneratedEchoRequest {
                text: "cancel".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    invoking.abort();
    checkpoint.release();
    assert!(invoking.await.unwrap_err().is_cancelled());
    wait_v8_waterfall_zero(&executor).await;
    assert_eq!(fiber.state(), FiberState::Active);
    let answer = reference
        .invoke(GeneratedEchoRequest {
            text: "after-cancel".into(),
            suffix: vec![],
        })
        .await
        .unwrap();
    assert_eq!(answer.text, "after-cancel:v8-active-tail");
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_v8_waterfall_restart_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-restart").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let (provider, checkpoint) = active_v8_waterfall_provider(executor.clone(), domain);
    let fiber = root.spawn(provider).await.unwrap();
    let reference = Arc::new(root.try_native::<GeneratedEcho>().unwrap());
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "restart".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    let restarting = tokio::spawn({
        let fiber = fiber.clone();
        async move { fiber.restart().await }
    });
    fiber
        .wait_state(FiberState::Unloading, Duration::from_secs(2))
        .await
        .unwrap();
    checkpoint.release();
    restarting.await.unwrap().unwrap();
    assert!(invoking.await.unwrap().is_err());
    let replacement = root.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(
        replacement
            .invoke(GeneratedEchoRequest {
                text: "replacement".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "replacement:v8-active-tail"
    );
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_v8_waterfall_dispose_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-dispose").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let (provider, checkpoint) = active_v8_waterfall_provider(executor.clone(), domain);
    let fiber = root.spawn(provider).await.unwrap();
    let reference = Arc::new(root.try_native::<GeneratedEcho>().unwrap());
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "dispose".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    let disposing = tokio::spawn({
        let fiber = fiber.clone();
        async move { fiber.dispose().await }
    });
    fiber
        .wait_state(FiberState::Unloading, Duration::from_secs(2))
        .await
        .unwrap();
    checkpoint.release();
    disposing.await.unwrap().unwrap();
    assert!(invoking.await.unwrap().is_err());
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_v8_waterfall_shutdown_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-shutdown").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let (provider, checkpoint) = active_v8_waterfall_provider(executor.clone(), domain);
    let fiber = root.spawn(provider).await.unwrap();
    let reference = Arc::new(root.try_native::<GeneratedEcho>().unwrap());
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "shutdown".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    let mut shutting_down = std::pin::pin!(executor.shutdown());
    assert!(futures::poll!(&mut shutting_down).is_pending());
    checkpoint.release();
    shutting_down.await.unwrap();
    let _ = invoking.await.unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert!(root.try_native::<GeneratedEcho>().is_err());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_v8_waterfall_hard_interrupt_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-interrupt").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let target_plugin = ForeignPlugin::new("fixture/v8-interrupt-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    // Keep the target and peer Service occurrences in separate Runtimes so
    // both can publish the same contract without competing for one slot.
    let target_services = Context::new();
    let target_provider = ForeignPlugin::new("fixture/v8-interrupt-provider", executor.clone());
    let provider_definition = Plugin::prepare(
        &target_provider,
        V8GuestConfig::portable_service_provider(domain, "interrupted-provider"),
    )
    .unwrap();
    let target_provider = target_services
        .spawn(PreparedPlugin::from_input(
            target_provider,
            provider_definition,
        ))
        .await
        .unwrap();
    let retained = target_services.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(target_services.runtime_snapshot().services().len(), 1);
    assert_eq!(
        retained
            .invoke(GeneratedEchoRequest {
                text: "before".into(),
                suffix: vec![]
            })
            .await
            .unwrap()
            .text,
        "before:interrupted-provider"
    );
    let peer_domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-peer").unwrap();
    let peer_executor =
        Arc::new(V8ActorExecutor::start_compatibility_domain(peer_domain.clone()).unwrap());
    let peer_plugin = ForeignPlugin::new("fixture/v8-interrupt-peer", peer_executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(peer_domain, "healthy-peer"),
    )
    .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let before_interrupt = root.runtime_snapshot();
    let [peer_publication] = before_interrupt.services() else {
        panic!("expected one healthy peer Service publication");
    };
    assert!(peer_publication.visible());

    let target_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(target_registration.len(), 1);
    let finishing = executor.block_next_turn_completion();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "interrupt".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    assert!(executor.actor_turn_active_for_test());
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move { executor.interrupt().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            assert!(
                !interrupting.is_finished(),
                "interrupt refused the live turn"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("interrupt atomically claims the suspended generation turn");
    finishing.wait_entered().await;
    finishing.release();
    finishing.wait_cleaned().await;
    interrupting.await.unwrap().unwrap();
    let error = invoking.await.unwrap().unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("interrupted V8 Around callback lost its Core invocation failure")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(failure.registration_id(), Some(&target_registration[0]));
    // V8 termination and the released guest checkpoint can both wake the actor.
    assert!(
        matches!(
            failure.diagnostic(),
            "portable Event listener execution interrupted"
                | "evaluate portable Event listener invocation: Uncaught Error: execution terminated"
        ),
        "{failure:?}"
    );
    println!("T109 callback receipt: {failure:?}");
    let stale = ForeignPlugin::new("fixture/t109-callback-reuse", executor.clone());
    let definition = Plugin::prepare(&stale, V8GuestConfig::selected_fixture()).unwrap();
    let stale = root
        .spawn(PreparedPlugin::from_input(stale, definition))
        .await
        .unwrap_err();
    assert!(
        stale.to_string().contains(
            "foreign instance allocation failed: V8 Compatibility Domain owner lease is stale"
        ),
        "{stale}"
    );
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(target_provider.state(), FiberState::Disposed);
    assert!(target_services.runtime_snapshot().services().is_empty());
    let stale_call = retained
        .invoke(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .await;
    assert!(
        matches!(
            stale_call,
            Err(cordis_executor::NativePortableCallError::Core(
                cordis_core::service::PortableServiceError::StaleOccurrence { .. }
            ))
        ),
        "{stale_call:?}"
    );
    assert_eq!(healthy_peer.state(), FiberState::Active);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(
        peer_executor.snapshot().terminal(),
        V8ActorTerminal::Running
    );
    assert_eq!(peer_executor.snapshot().live_instances(), 1);
    let after_interrupt = root.runtime_snapshot();
    let [remaining_publication] = after_interrupt.services() else {
        panic!("expected only the healthy peer Service publication after retirement");
    };
    assert_eq!(remaining_publication.id(), peer_publication.id());
    assert_eq!(
        remaining_publication.provider(),
        peer_publication.provider()
    );
    assert!(remaining_publication.visible());

    let peer = root.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(
        peer.invoke(GeneratedEchoRequest {
            text: "healthy".into(),
            suffix: vec![1, 2, 3],
        })
        .await
        .unwrap(),
        GeneratedEchoResponse {
            text: "healthy:healthy-peer".into(),
            bytes: vec![3, 2, 1],
        }
    );
    assert_eq!(
        Lookup::waterfall(&root, "after".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "after:tail"
    );
    healthy_peer.dispose().await.unwrap();
    peer_executor.shutdown().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
    assert_eq!(executor.snapshot().live_event_registrations(), 0);
    assert_eq!(executor.snapshot().live_next_tokens(), 0);
    assert_eq!(executor.snapshot().live_isolate_handles(), 0);
    assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
    assert_eq!(executor.snapshot().live_generation_handles(), 0);
    assert_eq!(peer_executor.snapshot().live_isolate_handles(), 0);
    assert_eq!(peer_executor.snapshot().unjoined_actor_threads(), 0);
    t109::assert_exact_instances_retired(&executor.snapshot(), 2);
    assert!(root.runtime_snapshot().services().is_empty());
    println!(
        "T109 callback target=interrupted peer=healthy stale_admission=refused instance_closes=2 stale_publication=refused peer_publication=retained stale_callback=absent resources=0"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_v8_query_actor_termination_keeps_panic_receipt_and_healthy_peer() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-query-interrupt").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let target_plugin = ForeignPlugin::new("fixture/v8-query-interrupt-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_query_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    let peer_domain = V8CompatibilityDomainId::new("fixture/v8-query-interrupt-peer").unwrap();
    let peer_executor =
        Arc::new(V8ActorExecutor::start_compatibility_domain(peer_domain.clone()).unwrap());
    let peer_plugin = ForeignPlugin::new("fixture/v8-query-interrupt-peer", peer_executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(peer_domain, "query-healthy-peer"),
    )
    .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(registration.len(), 1);

    let dispatch_root = root.clone();
    let invoking =
        tokio::spawn(async move { Lookup::query(&dispatch_root, "pending".into()).await });
    checkpoint.wait_entered().await;
    executor.interrupt().await.unwrap();

    let error = invoking.await.unwrap().unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("terminated V8 Query callback lost its Core invocation failure")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(failure.registration_id(), Some(&registration[0]));
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(healthy_peer.state(), FiberState::Active);
    assert_eq!(
        root.try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "healthy".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "healthy:query-healthy-peer"
    );

    healthy_peer.dispose().await.unwrap();
    peer_executor.shutdown().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_and_closed_v8_query_around_ports_keep_lifecycle_diagnostics_and_receipts() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-event-unavailable").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let peer_plugin = ForeignPlugin::new("fixture/v8-unavailable-peer", executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(domain.clone(), "unavailable-healthy-peer"),
    )
    .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();

    let query_plugin = ForeignPlugin::new("fixture/v8-unavailable-query", executor.clone());
    let query_definition = Plugin::prepare(
        &query_plugin,
        V8GuestConfig::portable_event_unavailable_query_listener(domain.clone()),
    )
    .unwrap();
    let query = root
        .spawn(PreparedPlugin::from_input(query_plugin, query_definition))
        .await
        .unwrap();
    let query_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(query_registration.len(), 1);
    let query_error = Lookup::query(&root, "unavailable".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(query_failure)) = query_error
    else {
        panic!("unavailable V8 Query port lost its Core invocation failure")
    };
    assert_eq!(query_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(query_failure.diagnostic(), "V8 Event actor is unavailable");
    assert_eq!(
        query_failure.registration_id(),
        Some(&query_registration[0])
    );
    query.dispose().await.unwrap();

    let around_plugin = ForeignPlugin::new("fixture/v8-unavailable-around", executor.clone());
    let around_definition = Plugin::prepare(
        &around_plugin,
        V8GuestConfig::portable_event_unavailable_around_listener(domain.clone()),
    )
    .unwrap();
    let around = root
        .spawn(PreparedPlugin::from_input(around_plugin, around_definition))
        .await
        .unwrap();
    let around_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(around_registration.len(), 1);
    let around_error = Lookup::waterfall(&root, "unavailable".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(around_failure)) =
        around_error
    else {
        panic!("unavailable V8 Around port lost its Core invocation failure")
    };
    assert_eq!(around_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(around_failure.diagnostic(), "V8 Event actor is unavailable");
    assert_eq!(
        around_failure.registration_id(),
        Some(&around_registration[0])
    );
    around.dispose().await.unwrap();

    let closed_query_plugin = ForeignPlugin::new("fixture/v8-closed-query", executor.clone());
    let closed_query_definition = Plugin::prepare(
        &closed_query_plugin,
        V8GuestConfig::portable_event_closed_query_listener(domain.clone()),
    )
    .unwrap();
    let closed_query = root
        .spawn(PreparedPlugin::from_input(
            closed_query_plugin,
            closed_query_definition,
        ))
        .await
        .unwrap();
    let closed_query_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(closed_query_registration.len(), 1);
    let closed_query_error = Lookup::query(&root, "closed".into()).await.unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(closed_query_failure)) =
        closed_query_error
    else {
        panic!("closed V8 Query completion lost its Core invocation failure")
    };
    assert_eq!(closed_query_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(
        closed_query_failure.diagnostic(),
        "V8 Event actor closed before completing the listener"
    );
    assert_eq!(
        closed_query_failure.registration_id(),
        Some(&closed_query_registration[0])
    );
    closed_query.dispose().await.unwrap();

    let closed_around_plugin = ForeignPlugin::new("fixture/v8-closed-around", executor.clone());
    let closed_around_definition = Plugin::prepare(
        &closed_around_plugin,
        V8GuestConfig::portable_event_closed_around_listener(domain),
    )
    .unwrap();
    let closed_around = root
        .spawn(PreparedPlugin::from_input(
            closed_around_plugin,
            closed_around_definition,
        ))
        .await
        .unwrap();
    let closed_around_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(closed_around_registration.len(), 1);
    let closed_around_error = Lookup::waterfall(&root, "closed".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(closed_around_failure)) =
        closed_around_error
    else {
        panic!("closed V8 Around completion lost its Core invocation failure")
    };
    assert_eq!(closed_around_failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(
        closed_around_failure.diagnostic(),
        "V8 Event actor closed before completing the listener"
    );
    assert_eq!(
        closed_around_failure.registration_id(),
        Some(&closed_around_registration[0])
    );
    closed_around.dispose().await.unwrap();

    assert_eq!(healthy_peer.state(), FiberState::Active);
    assert_eq!(
        root.try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "healthy".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "healthy:unavailable-healthy-peer"
    );
    healthy_peer.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_interrupt_caller_does_not_cancel_the_claimed_generation_transaction() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-caller-cancel").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let target_plugin = ForeignPlugin::new("fixture/v8-cancel-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    let peer_domain = V8CompatibilityDomainId::new("fixture/v8-cancel-peer").unwrap();
    let peer_executor =
        Arc::new(V8ActorExecutor::start_compatibility_domain(peer_domain.clone()).unwrap());
    let peer_plugin = ForeignPlugin::new("fixture/v8-cancel-peer", peer_executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(peer_domain, "cancel-peer"),
    )
    .unwrap();
    let peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let finishing = executor.block_next_turn_completion();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "cancel".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move { executor.interrupt().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    finishing.wait_entered().await;
    interrupting.abort();
    assert!(interrupting.await.unwrap_err().is_cancelled());
    finishing.release();
    finishing.wait_cleaned().await;
    tokio::time::timeout(Duration::from_secs(2), executor.shutdown())
        .await
        .expect("framework supervisor completes the claimed interrupt transaction")
        .unwrap();
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(peer.state(), FiberState::Active);
    let reference = root.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "healthy".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "healthy:cancel-peer"
    );
    peer.dispose().await.unwrap();
    peer_executor.shutdown().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_panic_after_interrupt_claim_finishes_the_supervisor_without_reopening() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-actor-panic").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-interrupt-actor-panic", executor.clone());
    let (config, checkpoint) = V8GuestConfig::portable_event_pending_around_listener(domain);
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    executor.panic_next_turn_completion_for_test();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "panic".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    let interrupted = tokio::time::timeout(Duration::from_secs(2), executor.interrupt())
        .await
        .expect("actor panic closes the interrupt acknowledgement")
        .unwrap_err();
    assert_eq!(
        interrupted,
        cordis_js_exact_prototype::V8ActorError::Unavailable
    );
    // Do not wait for the failed invocation or poll terminal state first: the interrupt
    // receipt must be ordered after the actor publishes terminal truth, so shutdown joins
    // the dead actor instead of sending to its closed command channel.
    executor.shutdown().await.unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Crashed);
    assert!(executor.shutdown_claimed_for_test());

    let late_plugin = ForeignPlugin::new("fixture/v8-late-after-panic", executor.clone());
    let late_definition = Plugin::prepare(&late_plugin, V8GuestConfig::selected_fixture()).unwrap();
    assert!(
        root.spawn(PreparedPlugin::from_input(late_plugin, late_definition))
            .await
            .is_err()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_supersedes_a_committed_interrupt_without_reopening_admission() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-interrupt-shutdown").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let target_plugin = ForeignPlugin::new("fixture/v8-shutdown-target", executor.clone());
    let (target_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let target_definition = Plugin::prepare(&target_plugin, target_config).unwrap();
    let target = root
        .spawn(PreparedPlugin::from_input(target_plugin, target_definition))
        .await
        .unwrap();
    let peer_plugin = ForeignPlugin::new("fixture/v8-shutdown-peer", executor.clone());
    let peer_definition = Plugin::prepare(
        &peer_plugin,
        V8GuestConfig::portable_service_provider(domain, "shutdown-peer"),
    )
    .unwrap();
    let peer = root
        .spawn(PreparedPlugin::from_input(peer_plugin, peer_definition))
        .await
        .unwrap();
    let finishing = executor.block_next_turn_completion();
    let publication = executor.block_retirement_publication_for_test();
    let dispatch_root = root.clone();
    let invoking = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "shutdown".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    checkpoint.wait_entered().await;
    let interrupting = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor.interrupt().await.unwrap();
            assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
            assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.interrupt_claimed_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("interrupt commits before the paused actor retires");
    finishing.wait_entered().await;
    let mut duplicate = Box::pin(executor.interrupt());
    let duplicate_pending = futures::poll!(&mut duplicate).is_pending();
    let shutting_down = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor.shutdown().await.unwrap();
            assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
            assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Interrupted);
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !executor.shutdown_claimed_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown commits before the paused actor retires");
    let late_plugin = ForeignPlugin::new("fixture/v8-late-after-shutdown", executor.clone());
    let late_definition = Plugin::prepare(&late_plugin, V8GuestConfig::selected_fixture()).unwrap();
    assert!(
        root.spawn(PreparedPlugin::from_input(late_plugin, late_definition))
            .await
            .is_err()
    );
    finishing.release();
    finishing.wait_cleaned().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while peer.state() != FiberState::Disposed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown drains the peer while the interrupted turn is blocked");
    publication.wait_entered().await;
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(executor.snapshot().unjoined_actor_threads(), 0);
    let mut release = Box::pin(executor.release_owner_lease());
    let release_pending = futures::poll!(&mut release).is_pending();
    publication.release();
    assert!(duplicate_pending);
    assert!(release_pending);
    release.await.unwrap();
    duplicate.await.unwrap();
    executor.interrupt().await.unwrap();
    assert!(peer.restart().await.is_err());
    interrupting.await.unwrap();
    shutting_down.await.unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(peer.state(), FiberState::Disposed);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_v8_waterfall_second_resume_is_typed_already_used() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-double").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let plugin = ForeignPlugin::new("fixture/v8-active-double", executor.clone());
    let (config, checkpoint) =
        V8GuestConfig::portable_service_provider_checkpoint(domain, "active-waterfall-double");
    let definition = Plugin::prepare(&plugin, config).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let reference = Arc::new(root.try_native::<GeneratedEcho>().unwrap());
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "twice".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 1);
    checkpoint.release();
    let answer = invoking.await.unwrap().unwrap();
    assert_eq!(
        answer.text,
        "native-before:twice:v8-active-tail:native-after"
    );
    let snapshot = executor.snapshot();
    let second = &snapshot
        .completed_traces()
        .iter()
        .find(|trace| !trace["portableEventSecondResume"].is_null())
        .expect("second resume trace is retained")["portableEventSecondResume"];
    assert_eq!(second["status"], "error");
    assert_eq!(second["error"]["kind"], "adapter");
    assert_eq!(second["error"]["code"], "portable/already-used");
    fiber.dispose().await.unwrap();
    assert_eq!(healthy_peer.state(), FiberState::Active);
    healthy_peer.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_v8_waterfall_tail_failure_resumes_and_releases_the_suspension() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-tail-failure").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    for (name, config, diagnostic, kind, code) in [
        (
            "runtime",
            V8GuestConfig::portable_event_waterfall_failure(domain.clone()),
            "generated V8 tail runtime throw",
            "listenerPanic",
            None,
        ),
        (
            "domain",
            V8GuestConfig::portable_event_waterfall_domain_failure(domain.clone()),
            "generated V8 tail domain refusal",
            "listenerDomain",
            Some("fixture/v8-tail-domain"),
        ),
        (
            "codec",
            V8GuestConfig::portable_event_waterfall_codec_failure(domain.clone()),
            "output violates the generated schema",
            "listenerDomain",
            Some("lookup/invalid-output"),
        ),
    ] {
        let failing = ForeignPlugin::new(format!("fixture/v8-tail-{name}"), executor.clone());
        let definition = Plugin::prepare(&failing, config).unwrap();
        let error = root
            .spawn(PreparedPlugin::from_input(failing, definition))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
        let snapshot = executor.snapshot();
        assert_eq!(snapshot.live_instances(), 0);
        assert_eq!(snapshot.live_portable_event_waterfalls(), 0);
        let projected = &snapshot.last_trace().unwrap()["portableEventWaterfallError"];
        assert_eq!(projected["kind"], kind);
        assert_eq!(projected["code"].as_str(), code);
        assert!(
            projected["receipt"].is_null(),
            "the mandatory tail is not a listener occurrence"
        );
    }

    let healthy = ForeignPlugin::new("fixture/v8-after-tail-failure", executor.clone());
    let definition = Plugin::prepare(
        &healthy,
        V8GuestConfig::portable_event_waterfall_consumer(domain),
    )
    .unwrap();
    let healthy = root
        .spawn(PreparedPlugin::from_input(healthy, definition))
        .await
        .unwrap();
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_eq!(terminal.live_portable_event_waterfalls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v8_receives_structured_contract_domain_and_panic_failures() {
    let root = Context::new();
    let calls = Arc::new(ListenerCalls::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(NativeListeners(calls), ()))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-errors").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let mismatch = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_contract_mismatch(domain.clone()),
    )
    .await;
    assert_eq!(mismatch["portableEventError"]["kind"], "contractMismatch");
    assert_eq!(
        mismatch["portableEventError"]["message"],
        "event `cordis.test.lookup` is already bound to an incompatible contract"
    );
    assert_eq!(
        mismatch["portableEventError"]["diagnostic"],
        mismatch["portableEventError"]["message"]
    );

    let (domain_failure, first_failure_identity, first_receipt) =
        run_domain_failure_scenario(&root, &executor, domain.clone()).await;
    assert_eq!(
        domain_failure["portableEventError"]["kind"],
        "listenerDomain"
    );
    assert_eq!(
        domain_failure["portableEventError"]["code"],
        "lookup/rejected"
    );
    assert_eq!(
        domain_failure["portableEventError"]["message"],
        "native lookup rejected the request"
    );
    assert_eq!(
        domain_failure["portableEventError"]["diagnostic"],
        "lookup/rejected: native lookup rejected the request"
    );
    let (_, second_failure_identity, second_receipt) =
        run_domain_failure_scenario(&root, &executor, domain.clone()).await;
    assert_eq!(first_failure_identity, second_failure_identity);
    assert_ne!(first_receipt, second_receipt);
    assert!(
        executor
            .resolved_event_failure_receipt(first_receipt)
            .await
            .unwrap()
            .is_none(),
        "the actor retains only the latest consumed diagnostic receipt"
    );

    let panic = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_listener_panic(domain.clone()),
    )
    .await;
    assert_eq!(panic["portableEventError"]["kind"], "listenerPanic");
    assert_eq!(
        panic["portableEventError"]["diagnostic"],
        "native lookup responder panicked"
    );

    let codec = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_codec_failure(domain.clone()),
    )
    .await;
    assert_eq!(
        codec["portableEventError"]["name"],
        "PortableEventCodecError"
    );
    assert_eq!(codec["portableEventError"]["code"], "lookup/invalid-args");
    assert_eq!(
        codec["portableEventError"]["message"],
        "expected text Event arguments"
    );

    provider.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v8_projects_core_packet_and_missing_context_without_reclassification() {
    let root = Context::new();
    let calls = Arc::new(ListenerCalls::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(
            NativeListeners(calls.clone()),
            (),
        ))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-lifecycle").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let invalid = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_core_packet_failure(domain.clone()),
    )
    .await;
    assert_eq!(invalid["portableEventError"]["kind"], "invalidPacket");
    assert_eq!(
        invalid["portableEventError"]["message"],
        "invalid portable Event packet: portable value packet contains an invalid reference"
    );
    assert_eq!(
        invalid["portableEventError"]["diagnostic"],
        "portable value packet contains an invalid reference"
    );
    assert_eq!(calls.first.load(Ordering::SeqCst), 0);

    let missing = run_error_scenario(
        &root,
        &executor,
        V8GuestConfig::portable_event_missing_context(domain.clone()),
    )
    .await;
    let expected_stale = json!({
        "name": "PortableEventError",
        "kind": "staleGeneration",
        "message": "foreign handle generation is stale",
        "diagnostic": "the issuing plugin generation no longer admits Event operations"
    });
    assert_eq!(missing["portableEventError"], expected_stale);

    assert_eq!(calls.first.load(Ordering::SeqCst), 0);

    provider.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_v8_listeners_use_core_query_waterfall_and_single_use_next() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-listeners").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let query_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-query-listener", executor.clone());
    let query_definition = Plugin::prepare(
        &query_plugin,
        V8GuestConfig::portable_event_query_listener(domain.clone()),
    )
    .unwrap();
    let query = root
        .spawn(PreparedPlugin::from_input(query_plugin, query_definition))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 1);
    assert_eq!(
        Lookup::query(&root, "native".into()).await.unwrap(),
        QueryOutcome::Answer("v8:native".into())
    );
    query.dispose().await.unwrap();
    assert_eq!(
        Lookup::query(&root, "after-query-dispose".into())
            .await
            .unwrap(),
        QueryOutcome::Miss
    );

    let around_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-around-listener",
        executor.clone(),
    );
    let around_definition = Plugin::prepare(
        &around_plugin,
        V8GuestConfig::portable_event_around_listener(domain.clone(), false),
    )
    .unwrap();
    let around = root
        .spawn(PreparedPlugin::from_input(around_plugin, around_definition))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 1);
    let output = Lookup::waterfall(&root, "start".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "start:v8:tail:return");
    around.dispose().await.unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "after-around-dispose".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "after-around-dispose:tail"
    );

    let controlled_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-controlled-around",
        executor.clone(),
    );
    let controlled_definition = Plugin::prepare(
        &controlled_plugin,
        V8GuestConfig::portable_event_controlled_around_listener(domain.clone()),
    )
    .unwrap();
    let controlled = root
        .spawn(PreparedPlugin::from_input(
            controlled_plugin,
            controlled_definition,
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "controlled".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "controlled:v8:tail:removed:alreadyRemoved"
    );
    assert_eq!(
        Lookup::waterfall(&root, "removed".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "removed:tail"
    );
    controlled.dispose().await.unwrap();

    let double_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-double-next", executor.clone());
    let double_definition = Plugin::prepare(
        &double_plugin,
        V8GuestConfig::portable_event_around_listener(domain, true),
    )
    .unwrap();
    let double = root
        .spawn(PreparedPlugin::from_input(double_plugin, double_definition))
        .await
        .unwrap();
    let error = Lookup::waterfall(&root, "double".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(cordis_core::event::DispatchError::Invocation(failure)) =
        error
    else {
        panic!("expected one Core invocation failure")
    };
    assert!(failure.diagnostic().contains("portable/nextAlreadyUsed"));
    assert!(
        failure
            .diagnostic()
            .contains("continuation was already used")
    );
    double.dispose().await.unwrap();

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_next_tokens(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_v8_query_domain_and_plain_throw_keep_distinct_kinds_and_exact_receipts() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-query-panic").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let domain_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-query-domain", executor.clone());
    let domain_definition = Plugin::prepare(
        &domain_plugin,
        V8GuestConfig::portable_event_query_listener(domain.clone()),
    )
    .unwrap();
    let domain_fiber = root
        .spawn(PreparedPlugin::from_input(domain_plugin, domain_definition))
        .await
        .unwrap();
    let domain_registration = executor.portable_event_registrations().await.unwrap();
    assert_eq!(domain_registration.len(), 1);
    let domain_error = Lookup::query(&root, "domain-v8-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(domain_failure)) =
        domain_error
    else {
        panic!("V8 query domain error lost its Core invocation failure")
    };
    assert_eq!(domain_failure.kind(), InvocationFailureKind::ReturnedError);
    let portable = domain_failure
        .portable_failure()
        .expect("explicit V8 domain failure");
    assert_eq!(portable.code, "lookup/v8-refused");
    assert_eq!(portable.message, "V8 responder refused the lookup");
    assert_eq!(
        domain_failure.registration_id(),
        Some(&domain_registration[0])
    );
    domain_fiber.dispose().await.unwrap();

    let plugin = ForeignPlugin::new("fixture/portable-event-v8-query-panic", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_query_panic_listener(domain),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let registrations = executor.portable_event_registrations().await.unwrap();
    assert_eq!(registrations.len(), 1);

    let error = Lookup::query(&root, "panic".into()).await.unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("V8 query runtime throw lost its Core invocation failure")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.diagnostic().contains("V8 query provider panic"));
    assert_eq!(failure.registration_id(), Some(&registrations[0]));

    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-restart-control").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-restart-control",
        executor.clone(),
    );
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_restart_probe_listener(domain),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let first = executor.portable_event_registrations().await.unwrap();
    assert_eq!(first.len(), 1);

    fiber.restart().await.unwrap();
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&json!({
            "portableEventListener": "restart-probe",
            "previousRegistration": "staleRegistration",
        }))
    );
    let second = executor.portable_event_registrations().await.unwrap();
    assert_eq!(second.len(), 1);
    assert_ne!(first[0], second[0]);
    assert_eq!(
        Lookup::waterfall(&root, "restart".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "restart:v8:tail:return"
    );

    fiber.dispose().await.unwrap();
    assert!(
        executor
            .portable_event_registrations()
            .await
            .unwrap()
            .is_empty()
    );
    executor.release_owner_lease().await.unwrap();
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_an_in_flight_v8_listener_releases_the_actor_and_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-cancel").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let pending_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-pending-listener",
        executor.clone(),
    );
    let (pending_config, checkpoint) =
        V8GuestConfig::portable_event_pending_query_listener(domain.clone());
    let pending_definition = Plugin::prepare(&pending_plugin, pending_config).unwrap();
    let pending = root
        .spawn(PreparedPlugin::from_input(
            pending_plugin,
            pending_definition,
        ))
        .await
        .unwrap();

    let dispatch_root = root.clone();
    let dispatch =
        tokio::spawn(async move { Lookup::query(&dispatch_root, "pending".into()).await });
    tokio::time::timeout(Duration::from_secs(5), checkpoint.wait_entered())
        .await
        .expect("the V8 callback must enter before cancellation");

    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), pending.dispose())
        .await
        .expect("listener disposal must not wait on the cancelled Promise")
        .unwrap();

    let healthy_plugin =
        ForeignPlugin::new("fixture/portable-event-v8-after-cancel", executor.clone());
    let healthy_definition = Plugin::prepare(
        &healthy_plugin,
        V8GuestConfig::portable_event_query_listener(domain),
    )
    .unwrap();
    let healthy = root
        .spawn(PreparedPlugin::from_input(
            healthy_plugin,
            healthy_definition,
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::query(&root, "healthy".into()).await.unwrap(),
        QueryOutcome::Answer("v8:healthy".into())
    );
    healthy.dispose().await.unwrap();

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_next_tokens(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_an_in_flight_v8_around_listener_releases_its_continuation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-around-cancel").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let pending_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-pending-around-listener",
        executor.clone(),
    );
    let (pending_config, checkpoint) =
        V8GuestConfig::portable_event_pending_around_listener(domain.clone());
    let pending_definition = Plugin::prepare(&pending_plugin, pending_config).unwrap();
    let pending = root
        .spawn(PreparedPlugin::from_input(
            pending_plugin,
            pending_definition,
        ))
        .await
        .unwrap();

    let dispatch_root = root.clone();
    let dispatch = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "pending".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), checkpoint.wait_entered())
        .await
        .expect("the V8 Around callback must enter before caller cancellation");

    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), pending.dispose())
        .await
        .expect("Around listener disposal must join the cancelled continuation")
        .unwrap();

    let healthy_plugin = ForeignPlugin::new(
        "fixture/portable-event-v8-around-after-cancel",
        executor.clone(),
    );
    let healthy_definition = Plugin::prepare(
        &healthy_plugin,
        V8GuestConfig::portable_event_around_listener(domain, false),
    )
    .unwrap();
    let healthy = root
        .spawn(PreparedPlugin::from_input(
            healthy_plugin,
            healthy_definition,
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "healthy".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        })
        .await
        .unwrap(),
        "healthy:v8:tail:return"
    );
    healthy.dispose().await.unwrap();

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_next_tokens(), 0);
    assert_eq!(terminal.live_portable_event_waterfalls(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_domain_v8_around_reentry_is_refused_instead_of_deadlocking() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-reentry").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let mut fibers = Vec::new();
    for name in ["outer", "inner"] {
        let plugin = ForeignPlugin::new(format!("fixture/v8-{name}"), executor.clone());
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_event_around_listener(domain.clone(), false),
        )
        .unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, definition))
                .await
                .unwrap(),
        );
    }
    let registrations = executor.portable_event_registrations().await.unwrap();
    assert_eq!(registrations.len(), 2);

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        Lookup::waterfall(&root, "same-domain".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("{value}:tail"))
        }),
    )
    .await
    .expect("same-domain V8 reentry must resolve without actor deadlock")
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected a Core invocation failure for unsupported actor reentry")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert_eq!(
        failure.portable_failure().unwrap().code,
        "execution-domain-reentry-unsupported"
    );
    assert_eq!(failure.registration_id(), Some(&registrations[1]));

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().live_event_callbacks(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v8_around_preserves_the_original_downstream_invocation_failure() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-receipt").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());

    let downstream = root
        .spawn(PreparedPlugin::from_input(FailingNativeAround, ()))
        .await
        .unwrap();

    let direct = Lookup::waterfall(&root, "direct".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(direct_failure)) = direct
    else {
        panic!("expected the direct downstream InvocationFailure")
    };
    let direct_registration = direct_failure
        .registration_id()
        .expect("native listener failure has an exact occurrence")
        .clone();

    let outer_plugin = ForeignPlugin::new("fixture/v8-around-receipt", executor.clone());
    let outer_definition = Plugin::prepare(
        &outer_plugin,
        V8GuestConfig::portable_event_around_listener(domain, false),
    )
    .unwrap();
    let outer = root
        .spawn(PreparedPlugin::from_input(outer_plugin, outer_definition))
        .await
        .unwrap();

    let error = Lookup::waterfall(&root, "receipt".into(), |value| async move {
        Ok::<_, PortableEventFailure>(format!("{value}:tail"))
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the downstream InvocationFailure to cross V8 unchanged")
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert_eq!(
        failure.registration_id(),
        Some(&direct_registration),
        "the exact downstream listener occurrence identity must survive V8"
    );
    assert_eq!(failure.diagnostic(), "native downstream invocation panic");

    downstream.dispose().await.unwrap();
    outer.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test]
async fn generated_v8_observer_and_mapper_follow_the_provider_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-plain").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    for mapper in [false, true] {
        let plugin = ForeignPlugin::new("fixture/portable-event-plain", executor.clone());
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_event_plain_listener(domain.clone(), mapper),
        )
        .unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        let original = executor.portable_event_registrations().await.unwrap();
        assert_eq!(original.len(), 1);
        for restart in [false, true] {
            if restart {
                fiber.restart().await.unwrap();
            }
            let registrations = executor.portable_event_registrations().await.unwrap();
            assert_eq!(registrations.len(), 1);
            if restart {
                assert_ne!(original, registrations);
            }
            if mapper {
                assert_eq!(
                    Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
                        .await
                        .unwrap(),
                    "value:v8-mapped"
                );
            } else {
                assert_eq!(
                    Lookup::query(&root, "value".into()).await.unwrap(),
                    QueryOutcome::Miss
                );
                let Err(NativePortableEventError::Dispatch(DispatchError::Invocation(failure))) =
                    Lookup::query(&root, "observe-error".into()).await
                else {
                    panic!("guest Observer must run in query");
                };
                assert_eq!(
                    failure.portable_failure().unwrap().code,
                    "lookup/v8-observed"
                );
                assert_eq!(failure.registration_id(), Some(&registrations[0]));
            }
        }
        fiber.dispose().await.unwrap();
        assert_eq!(
            Lookup::query(&root, "observe-error".into()).await.unwrap(),
            QueryOutcome::Miss
        );
        if mapper {
            assert_eq!(
                Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
                    .await
                    .unwrap(),
                "value"
            );
        }

        assert!(
            executor
                .portable_event_registrations()
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    executor.release_owner_lease().await.unwrap();
    executor.shutdown().await.unwrap();
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn late_shutdown_joins_retirement_after_initiating_runtime_exits() {
    let domain = V8CompatibilityDomainId::new("fixture/retirement-runtime-exit").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let root = Context::new();
    let plugin = ForeignPlugin::new("fixture/retirement-runtime-exit", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_service_provider(domain, "retiring"),
    )
    .unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let publication = executor.block_retirement_publication_for_test();
    let initiating_executor = executor.clone();
    tokio::task::spawn_blocking(move || {
        let initiating_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        initiating_runtime.block_on(async {
            let mut shutdown = Box::pin(initiating_executor.shutdown());
            assert!(futures::poll!(&mut shutdown).is_pending());
        });
        drop(initiating_runtime);
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), publication.wait_entered())
        .await
        .expect("retirement survives initiating runtime exit");
    let mut late_shutdown = Box::pin(executor.shutdown());
    assert!(futures::poll!(&mut late_shutdown).is_pending());
    publication.release();
    tokio::time::timeout(Duration::from_secs(5), late_shutdown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
