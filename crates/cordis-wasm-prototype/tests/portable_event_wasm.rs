//! Real Wasm Component query through Core's authoritative portable EventStore.

mod support;

use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    ListenerRegistrationId, PortableEventContract, PortableEventFailure, QueryOutcome,
};
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, NativePortableCodecError,
    NativePortableContextExt, NativePortableEvent, NativePortableEventContextExt,
    NativePortableEventError, NativePortableNext, NativePortableService, PluginExecutor,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode as WasmValueNode, ValuePacket as WasmValuePacket,
    WasmExecutor, WasmGenerationControlPort, WasmOutputService, WasmPluginConfig,
    WasmResourceSnapshot,
};
use examples_common::Roster;
use parking_lot::Mutex;
use serde_json::json;
use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
fn start_v8(id: V8CompatibilityDomainId) -> Arc<V8ActorExecutor> {
    Arc::new(V8ActorExecutor::start_compatibility_domain(id, Default::default()).unwrap())
}

include!("../../cordis-executor/fixtures/portable/generated_lookup.rs");
include!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

const RUST: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

#[derive(Default)]
struct NativeResponder {
    calls: Option<Arc<AtomicUsize>>,
    identity: Option<Arc<Mutex<Option<ListenerRegistrationId>>>>,
}

impl Plugin for NativeResponder {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let calls = self.calls.clone();
        let listener = Lookup::on_query(&context, ListenerOptions::default(), move |value| {
            let calls = calls.clone();
            async move {
                if let Some(calls) = calls {
                    calls.fetch_add(1, Ordering::SeqCst);
                }
                if value == "domain-wasm" {
                    return Err(PortableEventFailure {
                        code: "lookup/native-refused".into(),
                        message: "native responder refused the lookup".into(),
                    });
                }
                Ok(Some(format!("{value}:native")))
            }
        })?;
        if let Some(identity) = &self.identity {
            *identity.lock() = Some(listener.correlation_id());
        }
        Ok(())
    }
}

struct CancellationProbe(Arc<AtomicBool>);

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

impl Drop for CancellationProbe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct PendingResponder {
    entered: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

impl Plugin for PendingResponder {
    type Config = ();
    type Input = (Arc<Notify>, Arc<AtomicBool>);
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<Self::Input, Self::PrepareError> {
        Ok((self.entered.clone(), self.cancelled.clone()))
    }

    async fn apply(&self, context: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let entered = input.0.clone();
        let cancelled = input.1.clone();
        let _listener = Lookup::on_query(&context, ListenerOptions::default(), move |_| {
            let entered = entered.clone();
            let guard = CancellationProbe(cancelled.clone());
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<Option<String>, PortableEventFailure>>().await
            }
        })?;
        Ok(())
    }
}

struct RawInvalidExecutor;
struct RawInvalidInstance;

impl PluginExecutor for RawInvalidExecutor {
    type Config = ();
    type Definition = ();
    type Instance = RawInvalidInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Self::Instance, Infallible>> {
        Box::pin(async { Ok(RawInvalidInstance) })
    }
}

impl ForeignInstance for RawInvalidInstance {
    type Error = Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        context
            .on_portable_query(
                lookup_contract(),
                Arc::new(|_| async {
                    Ok(Some(ValuePacket {
                        root: 0,
                        nodes: vec![PortableValueNode::Text("invalid-output".into())],
                    }))
                }),
                ListenerOptions::default(),
            )
            .expect("raw invalid-output responder registers through Core");
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

fn lookup_contract() -> PortableEventContract {
    PortableEventContract::new(
        Lookup::event_name(),
        Lookup::args_contract(),
        Lookup::output_contract(),
    )
    .unwrap()
}

fn invalid_output_responder() -> PreparedPlugin {
    let plugin = ForeignPlugin::new("raw-invalid-output-responder", Arc::new(RawInvalidExecutor));
    let input = plugin.prepare(()).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn consumer(executor: Arc<WasmExecutor>, command: &str) -> PreparedPlugin {
    consumer_with_control(executor, command, None)
}

fn consumer_with_control(
    executor: Arc<WasmExecutor>,
    command: &str,
    control: Option<WasmGenerationControlPort>,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("portable-event-wasm-consumer", executor);
    let input = plugin
        .prepare(WasmPluginConfig {
            bytes: Arc::from(RUST),
            plugin_id: "cordis.fixture.rust".into(),
            world: BASE_WORLD.into(),
            value_schema: VALUE_PACKET_SCHEMA.into(),
            operations: support::fixture_operations("cordis.fixture.rust"),
            initial_config: WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text(command.into())],
                resources: vec![],
            },
            control,
        })
        .unwrap();
    PreparedPlugin::from_input(plugin, input)
}

#[tokio::test]
async fn wasm_query_consumer_reaches_native_listener_through_core_event_store() {
    let root = Context::new();
    let responder = root
        .spawn(PreparedPlugin::from_input(NativeResponder::default(), ()))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query"))
        .await
        .unwrap();
    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.first(), Some(WasmValueNode::Text(text)) if text == "from-wasm-event:native")
    );

    consumer.dispose().await.unwrap();
    assert!(root.try_service::<WasmOutputService>().is_err());
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn wasm_waterfall_consumer_resumes_its_tail_with_the_around_transformed_packet() {
    let root = Context::new();
    let around = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-waterfall"))
        .await
        .unwrap();
    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(matches!(
        output.0.nodes.first(),
        Some(WasmValueNode::Text(text))
            if text == "wasm-tail:native-before:wasm:native-after"
    ));

    consumer.restart().await.unwrap();
    assert!(root.try_service::<WasmOutputService>().is_ok());
    assert!(observer.waterfall_failure().is_none());

    consumer.dispose().await.unwrap();
    around.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn generated_wasm_waterfall_consumer_hard_interrupt_reclaims_its_adapter_ledger() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let checkpoint = observer.arm_waterfall_checkpoint();
    let control = WasmGenerationControlPort::new();
    let guest_control = control.clone();
    let spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(consumer_with_control(
                executor,
                "portable-event-waterfall",
                Some(guest_control),
            ))
            .await
        }
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    interrupt_at_waterfall_checkpoint(&control, checkpoint).await;
    assert!(spawning.await.unwrap().is_err());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

async fn interrupt_at_waterfall_checkpoint(
    control: &WasmGenerationControlPort,
    checkpoint: cordis_wasm_prototype::WasmWaterfallCheckpoint,
) {
    let harness = cordis_wasm_prototype::test_support::lifecycle_harness(control).unwrap();
    let generation = control.current().unwrap();
    let interrupting = tokio::spawn(async move { generation.hard_interrupt().await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !harness.hard_interrupt_committed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("hard interrupt commits while the waterfall is suspended");
    checkpoint.release();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), interrupting)
            .await
            .expect("hard interrupt joins the suspended generation")
            .unwrap()
    );
}

fn active_wasm_waterfall_call(
    root: &Context,
) -> Arc<cordis_executor::NativePortableServiceRef<GeneratedEcho>> {
    Arc::new(root.try_native::<GeneratedEcho>().unwrap())
}

async fn wait_wasm_waterfall_zero(observer: &cordis_wasm_prototype::WasmObserver) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while observer.resources().waterfall_suspensions != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Wasm waterfall suspension drains without generation disposal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_wasm_waterfall_caller_cancellation_drains_its_suspension() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = root
        .spawn(consumer(executor, "retained-waterfall-provider"))
        .await
        .unwrap();
    let reference = active_wasm_waterfall_call(&root);
    let checkpoint = observer.arm_waterfall_checkpoint();
    let invocation_reference = reference.clone();
    let invoking = tokio::spawn(async move {
        invocation_reference
            .invoke(GeneratedEchoRequest {
                text: "cancel-active".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    invoking.abort();
    checkpoint.release();
    assert!(invoking.await.unwrap_err().is_cancelled());
    wait_wasm_waterfall_zero(&observer).await;
    assert_eq!(fiber.state(), cordis_core::FiberState::Active);
    assert_eq!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "after-cancel".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "after-cancel:wasm-active-tail"
    );
    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_wasm_waterfall_restart_joins_the_suspended_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = root
        .spawn(consumer(executor, "retained-waterfall-provider"))
        .await
        .unwrap();
    let reference = active_wasm_waterfall_call(&root);
    let checkpoint = observer.arm_waterfall_checkpoint();
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "restart-active".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    let restarting = tokio::spawn({
        let fiber = fiber.clone();
        async move { fiber.restart().await }
    });
    checkpoint.release();
    restarting.await.unwrap().unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(
        active_wasm_waterfall_call(&root)
            .invoke(GeneratedEchoRequest {
                text: "replacement".into(),
                suffix: vec![],
            })
            .await
            .unwrap()
            .text,
        "replacement:wasm-active-tail"
    );
    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_wasm_waterfall_dispose_joins_the_suspended_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = root
        .spawn(consumer(executor, "retained-waterfall-provider"))
        .await
        .unwrap();
    let reference = active_wasm_waterfall_call(&root);
    let checkpoint = observer.arm_waterfall_checkpoint();
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "dispose-active".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    let disposing = tokio::spawn(async move { fiber.dispose().await });
    checkpoint.release();
    disposing.await.unwrap().unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_wasm_waterfall_hard_interrupt_joins_the_suspended_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let fiber = root
        .spawn(consumer_with_control(
            executor,
            "retained-waterfall-provider",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let reference = active_wasm_waterfall_call(&root);
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let checkpoint = observer.arm_waterfall_checkpoint();
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "interrupt-active".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    interrupt_at_waterfall_checkpoint(&control, checkpoint).await;
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    assert_eq!(healthy_peer.state(), cordis_core::FiberState::Active);
    let healthy = Lookup::waterfall(&root, "healthy".into(), |value| async move {
        Ok::<_, PortableEventFailure>(value)
    })
    .await
    .unwrap();
    assert_eq!(healthy, "native-before:healthy:native-after");
    healthy_peer.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_wasm_waterfall_shutdown_joins_the_suspended_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut roster = Roster::new();
    let fiber = roster.push(
        root.spawn(consumer(executor, "retained-waterfall-provider"))
            .await
            .unwrap(),
    );
    let reference = active_wasm_waterfall_call(&root);
    let checkpoint = observer.arm_waterfall_checkpoint();
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "shutdown-active".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    let shutting_down = tokio::spawn(async move { roster.teardown().await });
    checkpoint.release();
    shutting_down.await.unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_generated_wasm_waterfall_second_resume_is_typed_already_used() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = root
        .spawn(consumer(executor, "retained-waterfall-double"))
        .await
        .unwrap();
    let healthy_peer = root
        .spawn(PreparedPlugin::from_input(TransformingNativeAround, ()))
        .await
        .unwrap();
    let reference = active_wasm_waterfall_call(&root);
    let checkpoint = observer.arm_waterfall_checkpoint();
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "twice".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(observer.resources().waterfall_suspensions, 1);
    checkpoint.release();
    let answer = invoking.await.unwrap().unwrap();
    assert_eq!(answer.text, "native-before:twice:native-after");
    fiber.dispose().await.unwrap();
    assert_eq!(healthy_peer.state(), cordis_core::FiberState::Active);
    healthy_peer.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_waterfall_tail_failure_resumes_and_releases_the_suspension() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let error = root
        .spawn(consumer(
            executor.clone(),
            "portable-event-waterfall-failure",
        ))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("generated Wasm tail refusal"));
    let failure = observer
        .waterfall_failure()
        .expect("consumer tail failure remains a typed Core invocation failure");
    assert_eq!(failure.kind, InvocationFailureKind::ReturnedError);
    assert_eq!(
        failure.registration_id, None,
        "the mandatory tail is not a listener occurrence"
    );
    assert_eq!(failure.code.as_deref(), Some("fixture/wasm-tail"));
    let healthy = root
        .spawn(consumer(executor, "portable-event-waterfall"))
        .await
        .unwrap();
    assert!(root.try_service::<WasmOutputService>().is_ok());
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn wasm_waterfall_tail_trap_settles_core_panic_and_releases_the_suspension() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let error = root
        .spawn(consumer(executor.clone(), "portable-event-waterfall-trap"))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("wasm trap") && diagnostic.contains("unreachable"),
        "{diagnostic}"
    );
    let failure = observer
        .waterfall_failure()
        .expect("consumer trap remains a typed Core invocation failure");
    assert_eq!(failure.kind, InvocationFailureKind::Panic);
    assert_eq!(
        failure.registration_id, None,
        "the mandatory tail is not a listener occurrence"
    );
    assert!(failure.code.is_none());
    let healthy = root
        .spawn(consumer(executor, "portable-event-waterfall"))
        .await
        .unwrap();
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn native_query_reaches_wasm_component_listener_through_core_event_store() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let answer = Lookup::query(&root, "from-native".into()).await.unwrap();
    assert_eq!(answer, QueryOutcome::Answer("from-native:wasm".into()));

    provider.dispose().await.unwrap();
    assert_eq!(
        Lookup::query(&root, "after-dispose".into()).await.unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn wasm_around_listener_uses_core_next_once_and_releases_its_continuation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around-retained"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);
    let baseline = observer.resources();

    let output = Lookup::waterfall(&root, "value".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "value:wasm-before:tail:wasm-after");
    assert_eq!(observer.resources(), baseline);

    let output = Lookup::waterfall(&root, "double-next".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "double-next:wasm-before:tail:second=AlreadyUsed");
    assert_eq!(observer.resources(), baseline);

    provider.restart().await.unwrap();
    let replacement = observer.event_registrations();
    assert_eq!(replacement.len(), 1);
    assert_ne!(original[0], replacement[0]);
    let replacement_baseline = observer.resources();
    let output = Lookup::waterfall(&root, "restart".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "restart:wasm-before:tail:wasm-after");
    assert_eq!(observer.resources(), replacement_baseline);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_listener_capability_removes_exact_occurrence_and_repeated_remove_is_typed() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around-controlled"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);

    let first = Lookup::waterfall(&root, "controlled".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(first, "controlled:wasm-before:tail:wasm-after");
    assert_eq!(provider.state(), cordis_core::FiberState::Active);
    assert!(observer.event_registrations().is_empty());

    let second = Lookup::waterfall(&root, "removed".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(second, "removed:tail");

    provider.restart().await.unwrap();
    let replacement = observer.event_registrations();
    assert_eq!(replacement.len(), 1);
    assert_ne!(replacement[0], original[0]);
    assert_eq!(provider.state(), cordis_core::FiberState::Active);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_retained_listener_is_stale_during_roster_shutdown_and_reaches_zero() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut roster = Roster::new();
    let fiber = roster.push(
        root.spawn(consumer(executor, "portable-event-around-retained"))
            .await
            .unwrap(),
    );

    assert_eq!(observer.event_registrations().len(), 1);
    roster.teardown().await;
    assert!(
        observer
            .trace()
            .iter()
            .any(|entry| entry == "guest-close:g1")
    );
    assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn stale_remove_withdraws_observation_before_the_store_drops() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around-retained"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);
    let checkpoint = observer.arm_stale_listener_removal_checkpoint();

    let disposing = tokio::spawn({
        let provider = provider.clone();
        async move { provider.dispose().await }
    });
    checkpoint.wait_entered().await;
    assert!(observer.event_registrations().is_empty());
    assert_eq!(observer.resources().stores, 1);
    checkpoint.release();

    disposing.await.unwrap().unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn store_local_listener_representation_cannot_remove_a_peer_store_registration() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let first = root
        .spawn(consumer(executor.clone(), "portable-event-around-retained"))
        .await
        .unwrap();
    let original = observer.event_registrations();
    assert_eq!(original.len(), 1);
    let second = root
        .spawn(consumer(executor, "portable-event-around-retained"))
        .await
        .unwrap();

    assert_eq!(observer.event_registration_representations(), vec![1, 1]);
    let registrations = observer.event_registrations();
    assert_eq!(registrations.len(), 2);
    let peer = registrations
        .into_iter()
        .find(|id| id != &original[0])
        .expect("second Store has its own registration");

    first.dispose().await.unwrap();
    assert_eq!(observer.event_registration_representations(), vec![1]);
    assert_eq!(observer.event_registrations(), vec![peer]);
    let output = Lookup::waterfall(&root, "peer".into(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "peer:wasm-before:tail:wasm-after");

    second.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_around_preserves_downstream_domain_panic_and_generated_codec_failures() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around"))
        .await
        .unwrap();
    let baseline = observer.resources();

    let domain = Lookup::waterfall(&root, "domain".into(), |_| async {
        Err(PortableEventFailure {
            code: "lookup/downstream-refused".into(),
            message: "downstream refused lookup".into(),
        })
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(domain)) = domain else {
        panic!("downstream domain failure must retain Core invocation identity")
    };
    assert_eq!(domain.kind(), InvocationFailureKind::ReturnedError);
    assert_eq!(
        domain.diagnostic(),
        "lookup/downstream-refused: downstream refused lookup"
    );
    assert_eq!(observer.resources(), baseline);

    let panic = Lookup::waterfall(&root, "panic".into(), |_| async {
        panic!("downstream tail panic")
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(panic)) = panic else {
        panic!("downstream panic must retain Core invocation identity")
    };
    assert_eq!(panic.kind(), InvocationFailureKind::Panic);
    assert!(panic.diagnostic().contains("downstream tail panic"));
    assert_eq!(observer.resources(), baseline);

    let codec = Lookup::waterfall(&root, "codec".into(), |_| async {
        Ok("invalid-output".into())
    })
    .await
    .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(codec)) = codec else {
        panic!("generated codec failure must be a Core invocation failure")
    };
    assert_eq!(
        codec.diagnostic(),
        "lookup/invalid-output: output violates the generated schema"
    );
    assert_eq!(observer.resources(), baseline);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_reclaims_an_in_flight_wasm_continuation_and_tail() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let provider = root
        .spawn(consumer_with_control(
            executor,
            "portable-event-around",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let dispatch_root = root.clone();
    let dispatch_entered = entered.clone();
    let dispatch_cancelled = cancelled.clone();
    let dispatch = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "interrupt".into(), move |_| {
            let entered = dispatch_entered.clone();
            let guard = CancellationProbe(dispatch_cancelled.clone());
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, PortableEventFailure>>().await
            }
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("guest continuation reaches the real Core tail");
    assert!(observer.resources().resources > 1);

    assert!(control.current().unwrap().hard_interrupt().await);
    let result = tokio::time::timeout(Duration::from_secs(2), dispatch)
        .await
        .expect("hard interrupt settles the continuation")
        .unwrap();
    assert!(result.is_err());
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(provider.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_cancellation_reclaims_the_wasm_continuation_without_disposing_its_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-around"))
        .await
        .unwrap();
    let baseline = observer.resources();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let dispatch_root = root.clone();
    let dispatch_entered = entered.clone();
    let dispatch_cancelled = cancelled.clone();
    let dispatch = tokio::spawn(async move {
        Lookup::waterfall(&dispatch_root, "cancel".into(), move |_| {
            let entered = dispatch_entered.clone();
            let guard = CancellationProbe(dispatch_cancelled.clone());
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, PortableEventFailure>>().await
            }
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("guest continuation reaches the cancellable Core tail");
    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cancelled.load(Ordering::SeqCst) || observer.resources() != baseline {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("caller cancellation retires continuation and downstream tail");
    assert_eq!(provider.state(), cordis_core::FiberState::Active);

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_registration_observation_tracks_only_the_live_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let first = observer.event_registrations();
    assert_eq!(first.len(), 1);
    let first = first[0].clone();
    let error = Lookup::query(&root, "domain-wasm-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("first generation failure identity")
    };
    assert_eq!(failure.registration_id(), Some(&first));

    provider.restart().await.unwrap();
    let second = observer.event_registrations();
    assert_eq!(second.len(), 1, "restart must retire the old registration");
    let second = second[0].clone();
    assert_ne!(first, second);
    let error = Lookup::query(&root, "domain-wasm-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("replacement generation failure identity")
    };
    assert_eq!(failure.registration_id(), Some(&second));

    provider.dispose().await.unwrap();
    assert!(observer.event_registrations().is_empty());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test]
async fn native_query_preserves_wasm_listener_domain_failure() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let error = Lookup::query(&root, "domain-wasm-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the original listener invocation failure");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.registration_id().is_some());
    let portable = failure
        .portable_failure()
        .expect("Wasm listener preserves its portable domain error");
    assert_eq!(portable.code, "lookup/wasm-refused");
    assert_eq!(portable.message, "Wasm responder refused the lookup");

    let codec_error = Lookup::query(&root, "invalid-output-from-wasm".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(codec_failure)) = codec_error
    else {
        panic!("expected the generated output codec failure");
    };
    assert_eq!(codec_failure.kind(), InvocationFailureKind::ReturnedError);
    assert_eq!(
        codec_failure.registration_id(),
        failure.registration_id(),
        "both failures correlate with the same Core listener occurrence"
    );
    let portable = codec_failure
        .portable_failure()
        .expect("generated Wasm codec identity crosses Core");
    assert_eq!(portable.code, "lookup/invalid-output");
    assert_eq!(portable.message, "output violates the generated schema");

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_listener_trap_retains_core_panic_classification() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(consumer(executor, "portable-event-provide"))
        .await
        .unwrap();

    let error = Lookup::query(&root, "trap-wasm-event-provider".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the contained Wasm callback trap");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.registration_id().is_some());
    assert!(failure.portable_failure().is_none());
    assert!(
        failure
            .diagnostic()
            .contains("wasm trap: wasm `unreachable` instruction executed")
    );

    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v8_query_reaches_wasm_component_listener_through_core_event_store() {
    let root = Context::new();
    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let observer = wasm.observer();
    let provider = root
        .spawn(consumer(wasm, "portable-event-provide"))
        .await
        .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/portable-event-v8-to-wasm").unwrap();
    let v8 = start_v8(domain.clone());
    let plugin = ForeignPlugin::new("fixture/portable-event-v8-to-wasm", v8.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_event_query_consumer(domain),
    )
    .unwrap();
    let caller = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();

    assert_eq!(
        v8.snapshot().last_trace(),
        Some(&json!({ "portableEvent": "v8:wasm" }))
    );

    caller.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    v8.release_owner_lease().await.unwrap();
    let terminal = v8.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_reclaims_an_in_flight_wasm_event_listener() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let provider = root
        .spawn(consumer_with_control(
            executor,
            "portable-event-provide",
            Some(control.clone()),
        ))
        .await
        .unwrap();

    let query_root = root.clone();
    let invocation =
        tokio::spawn(
            async move { Lookup::query(&query_root, "spin-wasm-event-provider".into()).await },
        );
    tokio::time::timeout(Duration::from_secs(2), async {
        while observer.resources().futures != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real Wasm Event callback becomes resident");

    assert!(control.current().unwrap().hard_interrupt().await);
    let result = tokio::time::timeout(Duration::from_secs(2), invocation)
        .await
        .expect("hard interrupt settles the Core-owned Event invocation")
        .unwrap();
    assert!(result.is_err());
    assert_eq!(provider.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(
        Lookup::query(&root, "after-interrupt".into())
            .await
            .unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn wasm_generated_contract_mismatch_preserves_core_refusal() {
    let root = Context::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let responder = root
        .spawn(PreparedPlugin::from_input(
            NativeResponder {
                calls: Some(calls.clone()),
                identity: None,
            },
            (),
        ))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query-mismatch"))
        .await
        .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.first(), Some(WasmValueNode::Text(text)) if text == "contract-mismatch:cordis.test.lookup")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    consumer.dispose().await.unwrap();
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn wasm_query_preserves_generated_listener_failure_identity() {
    let root = Context::new();
    let identity = Arc::new(Mutex::new(None));
    let responder = root
        .spawn(PreparedPlugin::from_input(
            NativeResponder {
                calls: None,
                identity: Some(identity.clone()),
            },
            (),
        ))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query-domain"))
        .await
        .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    let nodes = &output.0.nodes;
    let fields = match nodes.first() {
        Some(WasmValueNode::Fields(fields)) => fields,
        value => panic!("missing structured Wasm failure output: {value:?}"),
    };
    let field = |name: &str| {
        let (_, index) = fields
            .iter()
            .find(|(field, _)| field == name)
            .unwrap_or_else(|| panic!("missing Wasm failure field {name}"));
        nodes
            .get(*index as usize)
            .unwrap_or_else(|| panic!("invalid Wasm failure field {name}"))
    };
    assert!(matches!(field("kind"), WasmValueNode::Text(value) if value == "returned-error"));
    assert!(
        matches!(field("code"), WasmValueNode::Text(value) if value == "lookup/native-refused")
    );
    assert!(
        matches!(field("message"), WasmValueNode::Text(value) if value == "native responder refused the lookup")
    );
    assert!(
        matches!(field("diagnostic"), WasmValueNode::Text(value) if value == "lookup/native-refused: native responder refused the lookup")
    );
    let receipt = match field("receipt") {
        WasmValueNode::Unsigned(value) => u32::try_from(*value).unwrap(),
        value => panic!("bad Wasm failure receipt {value:?}"),
    };
    let expected = identity.lock().clone().expect("native listener identity");
    assert_eq!(observer.invocation_receipt(receipt), Some(expected.clone()));
    assert_eq!(observer.invocation_receipts(), vec![expected]);

    consumer.dispose().await.unwrap();
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test]
async fn wasm_generated_codec_rejects_forbidden_output_with_exact_identity() {
    let root = Context::new();
    let responder = root.spawn(invalid_output_responder()).await.unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root
        .spawn(consumer(executor, "portable-event-query-invalid-output"))
        .await
        .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.first(), Some(WasmValueNode::Text(text)) if text == "codec:lookup/invalid-output:output violates the generated schema")
    );

    consumer.dispose().await.unwrap();
    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_wasm_query_releases_event_work_and_store_generation() {
    let root = Context::new();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let plugin = PendingResponder {
        entered: entered.clone(),
        cancelled: cancelled.clone(),
    };
    let input = plugin.prepare(()).unwrap();
    let responder = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let prepared = consumer(executor, "portable-event-query");
    let mut task = tokio::spawn({
        let root = root.clone();
        async move { root.spawn(prepared).await }
    });

    tokio::select! {
        ready = tokio::time::timeout(Duration::from_secs(5), entered.notified()) => {
            ready.expect("Wasm query reaches the Core-owned responder");
        }
        finished = &mut task => {
            panic!("Wasm query activation finished before responder admission: {finished:?}");
        }
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cancelled.load(Ordering::SeqCst) || observer.live_stores() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("query cancellation drops listener work and the Wasm Store");

    responder.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    tokio::time::timeout(Duration::from_secs(2), async {
        while root.runtime_snapshot().fibers().len() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled consumer is removed from the Registry");
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}

#[tokio::test]
async fn generated_wasm_observer_and_mapper_follow_the_provider_generation() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    for (command, mapper) in [
        ("portable-event-observer", false),
        ("portable-event-mapper", true),
    ] {
        let provider = root
            .spawn(consumer(executor.clone(), command))
            .await
            .unwrap();
        let original = observer.event_registrations();
        assert_eq!(original.len(), 1);
        for restart in [false, true] {
            if restart {
                provider.restart().await.unwrap();
            }
            let registrations = observer.event_registrations();
            assert_eq!(registrations.len(), 1);
            if restart {
                assert_ne!(original, registrations);
            }
            if mapper {
                assert_eq!(
                    Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
                        .await
                        .unwrap(),
                    "value:wasm-mapped"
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
                    "lookup/wasm-observed"
                );
                assert_eq!(failure.registration_id(), Some(&registrations[0]));
            }
        }
        provider.dispose().await.unwrap();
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

        assert!(observer.event_registrations().is_empty());
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
