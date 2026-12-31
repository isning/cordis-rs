use crate::harness::{self, cordis_test};
use crate::support;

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

include!("../../../../cordis-executor/fixtures/portable/generated_lookup.rs");
include!("../../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

const RUST: &[u8] = include_bytes!("../../fixtures/rust-guest.component.wasm");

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

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}

cordis_test! {
    timeout_ms = 60_000,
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
}
