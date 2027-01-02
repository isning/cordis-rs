use crate::harness::{self, cordis_test};
#[path = "../../support/retirement_assertions.rs"]
mod retirement_assertions;

use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    PortableEventFailure, QueryOutcome,
};
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::{
    ExecutorFuture, ForeignPlugin, NativePortableCodecError, NativePortableContextExt,
    NativePortableEvent, NativePortableEventContextExt, NativePortableEventError,
    NativePortableNext, NativePortableService,
};
use cordis_backend_v8::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
fn start_v8(id: V8CompatibilityDomainId) -> Arc<V8ActorExecutor> {
    Arc::new(V8ActorExecutor::start_compatibility_domain(id, Default::default()).unwrap())
}

include!("../../../../cordis-foreign/fixtures/portable/generated_lookup.rs");
include!("../../../fixtures/portable/generated_echo.rs");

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
                if std::hint::black_box(true) { panic!("native downstream invocation panic"); }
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

cordis_test! {
    timeout_ms = 60_000,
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
    let executor = start_v8(domain.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_waterfall_resumes_its_tail_with_the_around_transformed_packet() {
    let root = Context::new();
    let around = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-waterfall").unwrap();
    let executor = start_v8(domain.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_waterfall_consumer_hard_interrupt_reclaims_its_adapter_ledger() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-waterfall-interrupt").unwrap();
    let executor = start_v8(domain.clone());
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
}

fn active_v8_waterfall_provider(
    executor: Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
) -> (PreparedPlugin, cordis_backend_v8::V8ActorBarrier) {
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

cordis_test! {
    timeout_ms = 60_000,
    async fn active_generated_v8_waterfall_caller_cancellation_drains_its_suspension() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-cancel").unwrap();
    let executor = start_v8(domain.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
    async fn active_generated_v8_waterfall_restart_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-restart").unwrap();
    let executor = start_v8(domain.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
    async fn active_generated_v8_waterfall_dispose_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-dispose").unwrap();
    let executor = start_v8(domain.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
    async fn active_generated_v8_waterfall_shutdown_joins_the_suspended_generation() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/v8-active-shutdown").unwrap();
    let executor = start_v8(domain.clone());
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
}
