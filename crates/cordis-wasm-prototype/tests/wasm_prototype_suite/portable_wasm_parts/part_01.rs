use crate::harness::{self, cordis_test};
use crate::support;

use cordis_core::__internal::{
    PortableCallEnvelope, PortableCapabilityEndpoint, PortableCapabilityError,
    PortableCapabilityOwned, PortableCapabilityRef, capture_foreign_context,
};
use cordis_core::effect::EffectFailureKind;
use cordis_core::event::{QueryOutcome, Routing};
use cordis_core::logger::BufferExporter;
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, FiberState, Level, Plugin, PreparedPlugin, Service};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, ForeignPluginError,
    NativePortableAdmittedCall, NativePortableCallError, NativePortableCallService,
    NativePortableCapability, NativePortableCapabilityContextExt, NativePortableCapabilityError,
    NativePortableCodecError, NativePortableContextExt, NativePortableService,
    NativePortableStreamReceiver, PluginExecutor, PreparedForeignDefinition,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::outcome::{EntryOutcome, LoadOutcome};
use cordis_loader::package_catalog::{
    PreparedTargetCatalog, PreparedTargetCatalogBuilder, PreparedTargetIdentity,
    Sha256Digest, TargetFailure, TargetPhase,
};
use cordis_loader::plan::{InjectEntry, IsolateEntry, RealmPolicy};
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{EntryId, LoadPlanBuilder, PluginEntry};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode as WasmValueNode, ValuePacket as WasmValuePacket,
    WasmActorInvocationObservation, WasmExecutor, WasmFlowEvent, WasmGenerationControlPort,
    WasmOutputService, WasmPluginConfig, WasmQueryEvent, WasmResourceSnapshot, unit_packet,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
fn start_v8(id: V8CompatibilityDomainId) -> Arc<V8ActorExecutor> {
    Arc::new(V8ActorExecutor::start_compatibility_domain(id, Default::default()).unwrap())
}

const RUST: &[u8] = include_bytes!("../../fixtures/rust-guest.component.wasm");

struct StreamControl;
struct HealthService;
struct EchoCarrier;
struct MatrixEchoCarrier;
struct GeneratedCapabilityOwner;
struct GeneratedCapabilityBorrow;
struct GeneratedCapabilityStream;

struct BlockingEndpointFuture {
    reached: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

struct CleanupReleaseGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for CleanupReleaseGuard {
    fn drop(&mut self) {
        let (released, changed) = &*self.0;
        *released.lock() = true;
        changed.notify_all();
    }
}

impl Future for BlockingEndpointFuture {
    type Output = Result<ValuePacket, PortableServiceFailure>;
    fn poll(self: Pin<&mut Self>, _context: &mut TaskContext<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}

impl Drop for BlockingEndpointFuture {
    fn drop(&mut self) {
        self.reached.store(true, Ordering::Release);
        let (released, changed) = &*self.release;
        let mut released = released.lock();
        while !*released {
            changed.wait(&mut released);
        }
    }
}

#[derive(Default)]
struct ForeignContextCapture(Mutex<Option<ForeignContext>>);

struct CaptureExecutor(Arc<ForeignContextCapture>);
struct CaptureInstance(Arc<ForeignContextCapture>);

impl PluginExecutor for CaptureExecutor {
    type Config = ();
    type Definition = ();
    type Instance = CaptureInstance;
    type Error = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Self::Instance, Infallible>> {
        Box::pin(std::future::ready(Ok(CaptureInstance(self.0.clone()))))
    }
}

impl ForeignInstance for CaptureInstance {
    type Error = Infallible;
    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        *self.0.0.lock() = Some(context);
        Box::pin(std::future::ready(Ok(())))
    }
    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

macro_rules! identity_capability {
    ($name:ty, $contract:ident) => {
        impl NativePortableCapability for $name {
            type Request = ValuePacket;
            type Response = ValuePacket;
            type StreamItem = ValuePacket;
            fn contract() -> PortableContract {
                $contract()
            }
            fn encode_request(value: Self::Request) -> ValuePacket {
                value
            }
            fn decode_request(
                value: ValuePacket,
            ) -> Result<Self::Request, NativePortableCapabilityError> {
                Ok(value)
            }
            fn encode_response(value: Self::Response) -> ValuePacket {
                value
            }
            fn decode_response(
                value: ValuePacket,
            ) -> Result<Self::Response, NativePortableCapabilityError> {
                Ok(value)
            }
            fn encode_stream_item(value: Self::StreamItem) -> ValuePacket {
                value
            }
            fn decode_stream_item(
                value: ValuePacket,
            ) -> Result<Self::StreamItem, NativePortableCapabilityError> {
                Ok(value)
            }
        }
    };
}

identity_capability!(
    GeneratedCapabilityOwner,
    generated_capability_owner_contract
);
identity_capability!(
    GeneratedCapabilityBorrow,
    generated_capability_borrow_contract
);
identity_capability!(
    GeneratedCapabilityStream,
    generated_capability_stream_contract
);

impl NativePortableService for EchoCarrier {
    type Request = ValuePacket;
    type Response = ValuePacket;
    fn service_name() -> ServiceName {
        ServiceName::new("cordis.test.generated.echo")
    }
    fn contract() -> PortableContract {
        GeneratedEcho::contract()
    }
    fn encode_request(value: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_request(value: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        Ok(value)
    }
    fn encode_response(value: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_response(value: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        Ok(value)
    }
}

impl NativePortableCallService for EchoCarrier {
    fn transfer_contracts() -> Vec<PortableContract> {
        vec![GeneratedCapabilityOwner::contract()]
    }
    fn borrow_contracts() -> Vec<PortableContract> {
        vec![GeneratedCapabilityBorrow::contract()]
    }
}

impl NativePortableService for MatrixEchoCarrier {
    type Request = ValuePacket;
    type Response = ValuePacket;
    fn service_name() -> ServiceName {
        EchoCarrier::service_name()
    }
    fn contract() -> PortableContract {
        EchoCarrier::contract()
    }
    fn encode_request(value: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_request(value: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        Ok(value)
    }
    fn encode_response(value: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_response(value: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        Ok(value)
    }
}

impl NativePortableCallService for MatrixEchoCarrier {
    fn transfer_contracts() -> Vec<PortableContract> {
        let contracts = EchoCarrier::transfer_contracts();
        assert_eq!(contracts.len(), GENERATED_STREAM_DESTINATION_OWNERS);
        contracts
    }
    fn borrow_contracts() -> Vec<PortableContract> {
        let contracts = EchoCarrier::borrow_contracts();
        assert_eq!(contracts.len(), GENERATED_STREAM_DESTINATION_BORROWS);
        contracts
    }
    fn stream_sender_count() -> usize {
        GENERATED_STREAM_DESTINATION_SENDERS
    }
    fn stream_receiver_count() -> usize {
        GENERATED_STREAM_DESTINATION_RECEIVERS
    }
}

impl NativePortableService for HealthService {
    type Request = ValuePacket;
    type Response = ValuePacket;
    fn service_name() -> ServiceName {
        ServiceName::new("cordis.fixture.health")
    }
    fn contract() -> PortableContract {
        PortableContract::new("cordis.fixture", "health", "echo", "1.0.0", [73; 32]).unwrap()
    }
    fn encode_request(value: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_request(value: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        Ok(value)
    }
    fn encode_response(value: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_response(value: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        Ok(value)
    }
}

struct HealthProvider;

impl Plugin for HealthProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let _publication =
            context.provide_native::<HealthService, _, _>(|request| async move { Ok(request) })?;
        Ok(())
    }
}

impl NativePortableService for StreamControl {
    type Request = ValuePacket;
    type Response = ValuePacket;

    fn service_name() -> ServiceName {
        ServiceName::new("cordis.fixture.stream-source")
    }
    fn contract() -> PortableContract {
        PortableContract::new(
            "cordis.fixture",
            "stream-carrier",
            "call",
            "1.0.0",
            [71; 32],
        )
        .unwrap()
    }
    fn encode_request(value: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_request(value: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        Ok(value)
    }
    fn encode_response(value: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(value)
    }
    fn decode_response(value: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        Ok(value)
    }
}

fn text_packet(value: &str) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Text(value.into())],
    }
}

fn call_error(error: NativePortableCallError) -> (&'static str, String, String) {
    match error {
        NativePortableCallError::Core(PortableServiceError::Provider(failure)) => {
            ("provider", failure.code, failure.message)
        }
        NativePortableCallError::Core(PortableServiceError::StaleOccurrence { service }) => (
            "stale-occurrence",
            service.as_str().into(),
            "exact occurrence is stale".into(),
        ),
        NativePortableCallError::Core(PortableServiceError::StaleGeneration) => (
            "stale-generation",
            "cordis/core/stale-generation".into(),
            "generation is closed".into(),
        ),
        NativePortableCallError::Core(PortableServiceError::ProviderPanicked { diagnostic }) => (
            "provider-panicked",
            "cordis/core/provider-panicked".into(),
            diagnostic,
        ),
        NativePortableCallError::Core(error) => (
            "core",
            "cordis/core/portable-service".into(),
            error.to_string(),
        ),
        NativePortableCallError::Codec(error) => ("codec", error.code, error.message),
        error => (
            "unknown",
            "cordis/core/unknown-portable-service-error".into(),
            error.to_string(),
        ),
    }
}

fn matrix_callback_packet(value: &str) -> ValuePacket {
    generated_matrix_payload(value)
}

fn matrix_callback_invocation(packet: &ValuePacket) -> String {
    let text_index = match &packet.nodes[packet.root as usize] {
        PortableValueNode::Fields(fields) => fields
            .iter()
            .find_map(|(name, index)| (name == "text").then_some(*index))
            .expect("generated callback has text field"),
        PortableValueNode::Variant(_, _) => 2,
        _ => panic!("matrix callback request has generated root"),
    };
    match &packet.nodes[text_index as usize] {
        PortableValueNode::Text(value) => value.clone(),
        _ => panic!("matrix callback has invocation identity"),
    }
}

fn matrix_callback_receipt(packet: &ValuePacket) -> String {
    let Some(PortableValueNode::Text(receipt)) = packet.nodes.last() else {
        panic!("matrix callback response has source entry receipt")
    };
    receipt.clone()
}

type MatrixCallbackEntry = GeneratedCallbackLedgerEntry;

fn matrix_callback_entry_receipt(entry: &MatrixCallbackEntry) -> String {
    format!(
        "callback-entry|{}|{}|{}|{}",
        entry.source_identity, entry.endpoint_role, entry.invocation_identity, entry.ordinal
    )
}

fn validate_single_matrix_callback_entry(
    entries: &[MatrixCallbackEntry],
    expected: &MatrixCallbackEntry,
) -> Result<(), String> {
    if entries.len() != 1 {
        return Err(format!(
            "expected one source callback entry, observed {}",
            entries.len()
        ));
    }
    if &entries[0] != expected {
        return Err(format!(
            "source callback entry mismatch: expected {expected:?}, observed {:?}",
            entries[0]
        ));
    }
    Ok(())
}

#[test]
fn wasm_source_callback_ledger_rejects_extra_or_wrong_entry() {
    let expected = MatrixCallbackEntry {
        source_identity: "source:wasm:rust".into(),
        endpoint_role: "borrow".into(),
        invocation_identity: "invocation:wasm:rust".into(),
        ordinal: 1,
    };
    assert!(validate_single_matrix_callback_entry(std::slice::from_ref(&expected), &expected).is_ok());

    let mut extra = expected.clone();
    extra.ordinal = 2;
    assert!(validate_single_matrix_callback_entry(&[expected.clone(), extra], &expected).is_err());

    let mut wrong = expected.clone();
    wrong.source_identity = "source:wasm:v8".into();
    assert!(validate_single_matrix_callback_entry(&[wrong], &expected).is_err());
}

fn unit_core_packet() -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unit],
    }
}

#[derive(Debug, PartialEq, Eq)]
struct MatrixProtocolObservation {
    owner_transfers: u8,
    borrowed_calls: u8,
    payload_validations: u8,
    callback_entry_receipt: String,
    futures_settled: u8,
    zero_credit_checkpoints: u8,
    ordered_items: u8,
}

impl MatrixProtocolObservation {
    fn decode_wasm_destination(
        bytes: &[u8],
        zero_credit_checkpoints: usize,
        ordered_items: usize,
    ) -> Self {
        assert!(
            bytes.len() > 4,
            "Wasm reports destination facts and a source receipt"
        );
        Self {
            owner_transfers: bytes[0],
            borrowed_calls: bytes[1],
            payload_validations: bytes[2],
            callback_entry_receipt: String::from_utf8(bytes[4..].to_vec()).unwrap(),
            futures_settled: bytes[3],
            zero_credit_checkpoints: zero_credit_checkpoints as u8,
            ordered_items: ordered_items as u8,
        }
    }
}

fn wasm_text_packet(value: &str) -> WasmValuePacket {
    WasmValuePacket {
        root: 0,
        nodes: vec![WasmValueNode::Text(value.into())],
        resources: vec![],
    }
}

fn wasm_matrix_callback_packet(value: &str) -> WasmValuePacket {
    WasmValuePacket {
        root: 0,
        nodes: vec![
            WasmValueNode::CaseValue(("matrix".into(), Some(1))),
            WasmValueNode::Fields(vec![("text".into(), 2), ("bytes".into(), 3)]),
            WasmValueNode::Text(value.into()),
            WasmValueNode::Bytes(vec![9, 8, 7]),
        ],
        resources: vec![],
    }
}

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

struct Provider {
    calls: Arc<AtomicUsize>,
}

impl Plugin for Provider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let calls = self.calls.clone();
        let _publication = context.provide_native::<GeneratedEcho, _, _>(move |request| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if request.text == "fail-wasm" {
                    return Err(PortableServiceFailure {
                        code: "echo/refused".into(),
                        message: "requested Wasm domain failure".into(),
                        receipt: None,
                        status: None,
                    });
                }
                Ok(GeneratedEchoResponse {
                    text: format!("{}!", request.text),
                    bytes: request.suffix.into_iter().rev().collect(),
                })
            }
        })?;
        Ok(())
    }
}

fn provider(calls: Arc<AtomicUsize>) -> PreparedPlugin {
    let plugin = Provider { calls };
    Plugin::prepare(&plugin, ()).unwrap();
    PreparedPlugin::from_input(plugin, ())
}

fn wasm_plugin(executor: Arc<WasmExecutor>, id: &'static str, command: &str) -> PreparedPlugin {
    wasm_plugin_with_control(executor, id, command, None)
}

fn wasm_plugin_with_control(
    executor: Arc<WasmExecutor>,
    id: &'static str,
    command: &str,
    control: Option<WasmGenerationControlPort>,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, executor);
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

fn consumer(executor: Arc<WasmExecutor>) -> PreparedPlugin {
    wasm_plugin(executor, "portable-wasm-consumer", "portable-consume")
}

struct CapabilityTrigger;
impl NativePortableService for CapabilityTrigger {
    type Request = GeneratedEchoRequest;
    type Response = GeneratedEchoResponse;
    fn service_name() -> ServiceName {
        ServiceName::new("cordis.test.generated.capability-trigger")
    }
    fn contract() -> PortableContract {
        GeneratedEcho::contract()
    }
    fn encode_request(value: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        GeneratedEcho::encode_request(value)
    }
    fn decode_request(value: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        GeneratedEcho::decode_request(value)
    }
    fn encode_response(value: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        GeneratedEcho::encode_response(value)
    }
    fn decode_response(value: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        GeneratedEcho::decode_response(value)
    }
}

#[derive(Default)]
struct NativeMatrixRetained {
    claims: Mutex<Option<(PortableCapabilityOwned, PortableCapabilityRef)>>,
    observation: Mutex<Option<MatrixProtocolObservation>>,
}

struct NativeMatrixProvider(Arc<NativeMatrixRetained>);
