//! Real Wasm Component provider through one Core-owned portable occurrence.

use crate::harness::{self, cordis_test};
use crate::support;

use cordis_core::service::{
    PortableContract, PortableServiceError, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ForeignPlugin, NativePortableCallError, NativePortableCodecError, NativePortableContextExt,
    NativePortableService, NativePortableServiceRef,
};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode as WasmValueNode, ValuePacket as WasmValuePacket,
    WasmExecutor, WasmGenerationControlPort, WasmPluginConfig, WasmResourceSnapshot,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;

const RUST: &[u8] = include_bytes!("../fixtures/rust-guest.component.wasm");

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

fn provider_with_control(
    executor: Arc<WasmExecutor>,
    control: Option<WasmGenerationControlPort>,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("portable-wasm-provider", executor);
    let input = plugin
        .prepare(WasmPluginConfig {
            bytes: Arc::from(RUST),
            plugin_id: "cordis.fixture.rust".into(),
            world: BASE_WORLD.into(),
            value_schema: VALUE_PACKET_SCHEMA.into(),
            operations: support::fixture_operations("cordis.fixture.rust"),
            initial_config: WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text("portable-provide".into())],
                resources: vec![],
            },
            control,
        })
        .unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn provider(executor: Arc<WasmExecutor>) -> PreparedPlugin {
    provider_with_control(executor, None)
}

struct Consumer {
    reference: Arc<Mutex<Option<Arc<NativePortableServiceRef<GeneratedEcho>>>>>,
    response: Arc<Mutex<Option<GeneratedEchoResponse>>>,
}

impl Plugin for Consumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableCallError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let reference = Arc::new(context.try_native::<GeneratedEcho>()?);
        let response = reference
            .invoke(GeneratedEchoRequest {
                text: "from-native".into(),
                suffix: vec![1, 2, 3],
            })
            .await?;
        *self.response.lock() = Some(response);
        *self.reference.lock() = Some(reference);
        Ok(())
    }
}

fn consumer(
    reference: Arc<Mutex<Option<Arc<NativePortableServiceRef<GeneratedEcho>>>>>,
    response: Arc<Mutex<Option<GeneratedEchoResponse>>>,
) -> PreparedPlugin {
    let plugin = Consumer {
        reference,
        response,
    };
    Plugin::prepare(&plugin, ()).unwrap();
    PreparedPlugin::from_input(plugin, ())
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_provider_publishes_one_exact_occurrence_for_native_consumers() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider_fiber = root.spawn(provider(executor.clone())).await.unwrap();

    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 3,
            resources: 1,
            waterfall_suspensions: 0,
        }
    );

    let reference = Arc::new(Mutex::new(None));
    let response = Arc::new(Mutex::new(None));
    let consumer_fiber = root
        .spawn(consumer(reference.clone(), response.clone()))
        .await
        .unwrap();
    assert_eq!(
        response.lock().as_ref(),
        Some(&GeneratedEchoResponse {
            text: "from-native!".into(),
            bytes: vec![3, 2, 1],
        })
    );

    let retained = reference.lock().clone().unwrap();
    let domain = retained
        .invoke(GeneratedEchoRequest {
            text: "fail-wasm-provider".into(),
            suffix: vec![],
        })
        .await
        .unwrap_err();
    assert!(matches!(
        domain,
        NativePortableCallError::Core(PortableServiceError::Provider(error))
            if error.code == "echo/wasm-refused"
                && error.message == "requested Wasm provider failure"
    ));
    let trap = retained
        .invoke(GeneratedEchoRequest {
            text: "trap-wasm-provider".into(),
            suffix: vec![],
        })
        .await
        .unwrap_err();
    assert!(matches!(
        trap,
        NativePortableCallError::Core(PortableServiceError::ProviderPanicked { diagnostic })
            if diagnostic.contains("Wasm portable provider failed")
                && diagnostic.contains("Trap")
    ));

    provider_fiber.restart().await.unwrap();
    let stale = retained
        .invoke(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .await
        .unwrap_err();
    assert!(matches!(
        stale,
        NativePortableCallError::Core(PortableServiceError::StaleOccurrence { .. })
    ));

    let replacement_reference = Arc::new(Mutex::new(None));
    let replacement_response = Arc::new(Mutex::new(None));
    let replacement_consumer = root
        .spawn(consumer(
            replacement_reference,
            replacement_response.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(
        replacement_response.lock().as_ref(),
        Some(&GeneratedEchoResponse {
            text: "from-native!".into(),
            bytes: vec![3, 2, 1],
        })
    );

    consumer_fiber.dispose().await.unwrap();
    replacement_consumer.dispose().await.unwrap();
    provider_fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_reclaims_an_in_flight_wasm_provider_callback() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let provider = root
        .spawn(provider_with_control(executor, Some(control.clone())))
        .await
        .unwrap();
    let reference = Arc::new(Mutex::new(None));
    let response = Arc::new(Mutex::new(None));
    let consumer_fiber = root
        .spawn(consumer(reference.clone(), response))
        .await
        .unwrap();
    let reference = reference.lock().clone().unwrap();
    let invocation = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "spin-wasm-provider".into(),
                suffix: vec![],
            })
            .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observer.resources().futures == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real Wasm provider callback becomes resident");
    let generation = control.current().unwrap();
    assert!(generation.hard_interrupt().await);
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
        .await
        .expect("hard interrupt settles the portable invocation")
        .unwrap();
    assert!(result.is_err());
    assert_eq!(provider.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    consumer_fiber.dispose().await.unwrap();
}
}

#[test]
fn generated_native_codec_rejects_a_malformed_wasm_provider_response() {
    let error = GeneratedEcho::decode_response(ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unit],
    })
    .unwrap_err();
    assert_eq!(error.code, "response-shape");
}
