//! Generated Wasm consumer over one exact Core-owned portable occurrence.

#[path = "support/mod.rs"]
mod support;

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
    PreparedTargetSpec, Sha256Digest, TargetFailure, TargetPhase,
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
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context as TaskContext, Poll};

const RUST: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");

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
        *released.lock().unwrap_or_else(|error| error.into_inner()) = true;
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
        let mut released = released.lock().unwrap();
        while !*released {
            released = changed.wait(released).unwrap();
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
        *self.0.0.lock().unwrap() = Some(context);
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

fn t099_call_error(error: NativePortableCallError) -> (&'static str, String, String) {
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
    assert!(validate_single_matrix_callback_entry(&[expected.clone()], &expected).is_ok());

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

include!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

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
impl Plugin for NativeMatrixProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let retained = Arc::clone(&self.0);
        let _carrier = context.provide_native_call::<EchoCarrier, _, _>(
            move |call: NativePortableAdmittedCall<EchoCarrier>| {
                let retained = Arc::clone(&retained);
                async move {
                    let mut owned = call.owned.into_iter();
                    let mut borrowed = call.borrowed.into_iter();
                    let owner = owned.next().expect("generated owner");
                    let reference = borrowed.next().expect("generated borrow");
                    assert!(owned.next().is_none() && borrowed.next().is_none());
                    retained.claims.lock().unwrap().replace((owner, reference));
                    let request = GeneratedEcho::decode_request(call.request)
                        .expect("generated request decodes");
                    Ok(GeneratedEcho::encode_response(GeneratedEchoResponse {
                        text: format!("retained:{}", request.text),
                        bytes: request.suffix,
                    })
                    .expect("generated response encodes"))
                }
            },
        )?;
        let retained = Arc::clone(&self.0);
        let capability = capture_foreign_context(&context).unwrap();
        let _trigger = context.provide_native::<CapabilityTrigger, _, _>(move |request| {
            let retained = Arc::clone(&retained);
            let capability = capability.clone();
            async move {
                let (owner, reference) = retained
                    .claims
                    .lock()
                    .unwrap()
                    .take()
                    .expect("matrix provider retained claims");
                let response = reference
                    .invoke(matrix_callback_packet(&request.text))
                    .await
                    .map_err(|error| PortableServiceFailure {
                        code: "matrix/native-capability".into(),
                        message: format!("{error:?}"),
                        receipt: None,
                    })?;
                if request.text == "trigger-double" {
                    reference
                        .invoke(matrix_callback_packet("trigger-double-extra"))
                        .await
                        .map_err(|error| PortableServiceFailure {
                            code: "matrix/native-capability-extra".into(),
                            message: format!("{error:?}"),
                            receipt: None,
                        })?;
                }
                let expected = matrix_callback_packet(&request.text);
                assert_eq!(&response.nodes[..expected.nodes.len()], expected.nodes);
                let payload_validations = 1;
                let callback_entry_receipt = matrix_callback_receipt(&response);
                let futures_settled = 1;
                let PortableValueNode::Text(response) = &response.nodes[2] else {
                    panic!("matrix callback response retains its generated record text")
                };
                let (sender, mut receiver) =
                    reference
                        .open_stream(0)
                        .map_err(|error| PortableServiceFailure {
                            code: "matrix/native-stream".into(),
                            message: format!("{error:?}"),
                            receipt: None,
                        })?;
                let mut streamed = Vec::new();
                let mut zero_credit_checkpoints = 0;
                for item in ["stream:native-provider", "stream:native-provider:second"] {
                    let mut sending = Box::pin(sender.send(text_packet(item)));
                    tokio::select! {
                        checkpoint = capability.wait_for_portable_stream_waiters(1, 0) => {
                            checkpoint.map_err(|error| PortableServiceFailure {
                                code: "matrix/native-checkpoint".into(),
                                message: error.to_string(),
                                receipt: None,
                            })?;
                            zero_credit_checkpoints += 1;
                        }
                        result = &mut sending => {
                            panic!("native sender completed before the zero-credit checkpoint: {result:?}");
                        }
                    }
                    receiver.grant(1).map_err(|error| PortableServiceFailure {
                        code: "matrix/native-credit".into(),
                        message: format!("{error:?}"),
                        receipt: None,
                    })?;
                    sending.await.map_err(|error| PortableServiceFailure {
                        code: "matrix/native-send".into(),
                        message: format!("{error:?}"),
                        receipt: None,
                    })?;
                    let packet = receiver
                        .recv()
                        .await
                        .map_err(|error| PortableServiceFailure {
                            code: "matrix/native-recv".into(),
                            message: format!("{error:?}"),
                            receipt: None,
                        })?
                        .expect("ordered streamed item");
                    let Some(PortableValueNode::Text(item)) = packet.nodes.first() else {
                        panic!("matrix stream response is text")
                    };
                    streamed.push(item.clone());
                }
                assert_eq!(streamed, ["stream:native-provider", "stream:native-provider:second"]);
                receiver
                    .close()
                    .await
                    .map_err(|error| PortableServiceFailure {
                        code: "matrix/native-close".into(),
                        message: format!("{error:?}"),
                        receipt: None,
                    })?;
                owner
                    .release()
                    .await
                    .map_err(|error| PortableServiceFailure {
                        code: "matrix/native-release".into(),
                        message: format!("{error:?}"),
                        receipt: None,
                    })?;
                retained.observation.lock().unwrap().replace(MatrixProtocolObservation {
                    owner_transfers: 1,
                    borrowed_calls: 1,
                    payload_validations,
                    callback_entry_receipt,
                    futures_settled,
                    zero_credit_checkpoints,
                    ordered_items: streamed.len() as u8,
                });
                Ok(GeneratedEchoResponse {
                    text: format!("{response}:{}:true", streamed[0]),
                    bytes: request.suffix,
                })
            }
        })?;
        Ok(())
    }
}

fn native_matrix_provider(retained: Arc<NativeMatrixRetained>) -> PreparedPlugin {
    let plugin = NativeMatrixProvider(retained);
    PreparedPlugin::from_input(plugin, ())
}

async fn invoke_native_matrix_source(
    context: &ForeignContext,
    transfer_stream: bool,
    source_identity: &str,
    callback_ledger: Arc<Mutex<Vec<MatrixCallbackEntry>>>,
) {
    let issue = |role: &'static str| {
        let source_identity = source_identity.to_owned();
        let ledger = Arc::clone(&callback_ledger);
        move |mut packet: ValuePacket| {
            let source_identity = source_identity.clone();
            let ledger = Arc::clone(&ledger);
            async move {
                let invocation_identity = matrix_callback_invocation(&packet);
                let mut ledger = ledger.lock().unwrap();
                let entry = MatrixCallbackEntry {
                    source_identity,
                    endpoint_role: role.into(),
                    invocation_identity,
                    ordinal: ledger.len() as u64 + 1,
                };
                ledger.push(entry.clone());
                packet
                    .nodes
                    .push(PortableValueNode::Text(matrix_callback_entry_receipt(
                        &entry,
                    )));
                Ok(packet)
            }
        }
    };
    let owner = context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>(issue("owner"))
        .unwrap();
    let borrow_owner = context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(issue("borrow"))
        .unwrap();
    let mut envelope = PortableCallEnvelope::new(
        GeneratedEcho::encode_request(GeneratedEchoRequest {
            text: "rust-source".into(),
            suffix: vec![1, 2, 3],
        })
        .unwrap(),
    )
    .attach_transfer(owner.stage_call_transfer())
    .map_err(|_| ())
    .unwrap()
    .attach_borrow(borrow_owner.stage_call_borrow())
    .map_err(|_| ())
    .unwrap();
    let result = if transfer_stream {
        let reference = borrow_owner.borrow(context).unwrap();
        let (sender, receiver) = reference.open_stream(0).unwrap();
        let (receiver, sender) = generated_assign_stream_control_halves(sender, receiver);
        let retained: Arc<Mutex<Option<NativePortableStreamReceiver<GeneratedCapabilityBorrow>>>> =
            Arc::new(Mutex::new(Some(receiver)));
        let control = retained.clone();
        let _control = context
            .provide_native::<GeneratedStreamControl, _, _>(move |request| {
                let control = control.clone();
                async move {
                    let mut receiver = control.lock().unwrap().take().unwrap();
                    receiver.grant(1).unwrap();
                    let item = receiver.recv().await.unwrap().unwrap();
                    control.lock().unwrap().replace(receiver);
                    let PortableValueNode::Text(text) = item.nodes.first().unwrap() else {
                        panic!("generated stream-control receives text")
                    };
                    Ok(GeneratedEchoResponse {
                        text: text.clone(),
                        bytes: request.suffix,
                    })
                }
            })
            .unwrap();
        envelope = envelope.attach_stream_sender(sender.stage_call_transfer());
        context
            .try_native::<MatrixEchoCarrier>()
            .unwrap()
            .invoke_call(envelope)
            .await
    } else {
        context
            .try_native::<EchoCarrier>()
            .unwrap()
            .invoke_call(envelope)
            .await
    };
    result.map_err(|failure| failure.into_parts().0).unwrap();
}

fn matrix_v8(
    executor: &Arc<V8ActorExecutor>,
    id: &'static str,
    config: V8GuestConfig,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, Arc::clone(executor));
    let input = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

struct MatrixWasmStreamResult {
    items: Vec<String>,
    destination: MatrixProtocolObservation,
}

async fn exercise_generated_wasm_stream(
    source_context: &Context,
    marker: &str,
) -> MatrixWasmStreamResult {
    let snapshot = capture_foreign_context(source_context).unwrap();
    let mut observed = Vec::new();
    let mut destination_bytes = None;
    let mut zero_credit_checkpoints = 0;
    for index in 0..2 {
        let context = source_context.clone();
        let text = format!("{marker}:{index}");
        let mut sending = tokio::spawn(async move {
            context
                .try_native::<GeneratedEcho>()
                .unwrap()
                .invoke(GeneratedEchoRequest {
                    text,
                    suffix: vec![7, 8, 9],
                })
                .await
        });
        tokio::select! {
            checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
                checkpoint.unwrap();
                zero_credit_checkpoints += 1;
            }
            result = &mut sending => {
                panic!("sender completed before the zero-credit checkpoint: {result:?}");
            }
        }
        let expected = format!("{marker}:{index}");
        let response = source_context
            .try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "grant".into(),
                suffix: vec![3, 2, 1],
            })
            .await
            .unwrap();
        assert_eq!(response.text, expected);
        assert_eq!(response.bytes, vec![3, 2, 1]);
        let sent = sending.await.unwrap().unwrap();
        assert_eq!(sent.text, expected);
        observed.push(response.text);
        if let Some(previous) = &destination_bytes {
            assert_eq!(previous, &sent.bytes);
        } else {
            destination_bytes = Some(sent.bytes);
        }
    }
    MatrixWasmStreamResult {
        destination: MatrixProtocolObservation::decode_wasm_destination(
            &destination_bytes.unwrap(),
            zero_credit_checkpoints,
            observed.len(),
        ),
        items: observed,
    }
}

fn assert_matrix_v8_zero(executor: &V8ActorExecutor) -> bool {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert!(!snapshot.owner_lease_live());
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_foreign_contexts(), 0);
    assert_eq!(snapshot.live_portable_providers(), 0);
    assert_eq!(snapshot.live_portable_invocations(), 0);
    assert_eq!(snapshot.live_capability_owned(), 0);
    assert_eq!(snapshot.live_capability_refs(), 0);
    assert_eq!(snapshot.live_capability_senders(), 0);
    assert_eq!(snapshot.live_capability_receivers(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
    snapshot.live_domains() == 0
        && snapshot.live_instances() == 0
        && snapshot.live_portable_invocations() == 0
        && snapshot.live_capability_owned() == 0
        && snapshot.live_capability_refs() == 0
        && snapshot.live_capability_senders() == 0
        && snapshot.live_capability_receivers() == 0
}

fn matrix_v8_observation(executor: &V8ActorExecutor) -> MatrixProtocolObservation {
    let snapshot = executor.snapshot();
    let value = &snapshot.last_trace().unwrap()["portableCapabilityMatrixObservation"];
    let counter = |name: &str| {
        value[name]
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .unwrap_or_else(|| panic!("invalid V8 matrix counter {name}"))
    };
    assert_eq!(counter("futurePending"), 0);
    MatrixProtocolObservation {
        owner_transfers: counter("ownerTransfers"),
        borrowed_calls: counter("borrowedCalls"),
        payload_validations: counter("payloadValidations"),
        callback_entry_receipt: value["callbackReceipt"].as_str().unwrap().to_owned(),
        futures_settled: counter("futuresSettled"),
        zero_credit_checkpoints: counter("zeroCreditCheckpoints"),
        ordered_items: counter("orderedItems"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatrixLanguage {
    Rust,
    V8,
    Wasm,
}

impl MatrixLanguage {
    const ALL: [Self; 3] = [Self::Rust, Self::V8, Self::Wasm];

    fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::V8 => "v8",
            Self::Wasm => "wasm",
        }
    }
}

#[derive(Clone)]
struct MatrixLoadedTarget {
    context: Context,
}

struct MatrixCapturedNative<P: Plugin> {
    inner: P,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
}

impl<P: Plugin + Sync> Plugin for MatrixCapturedNative<P>
where
    P::Input: Sync,
{
    type Config = P::Config;
    type Input = P::Input;
    type PrepareError = P::PrepareError;
    type ApplyError = P::ApplyError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        self.inner.prepare(config)
    }

    async fn apply(&self, context: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        self.target.lock().unwrap().replace(MatrixLoadedTarget {
            context: context.clone(),
        });
        self.inner.apply(context, input).await
    }
}

struct MatrixCapturedForeign<E: PluginExecutor> {
    inner: ForeignPlugin<E>,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
}

impl<E: PluginExecutor> Plugin for MatrixCapturedForeign<E>
where
    E::Definition: Sync,
{
    type Config = E::Config;
    type Input = PreparedForeignDefinition<E::Definition>;
    type PrepareError = E::Error;
    type ApplyError = ForeignPluginError<E::Error>;

    fn runtime_domain_shutdown(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        self.inner.runtime_domain_shutdown()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        self.inner.prepare(config)
    }

    async fn apply(&self, context: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        self.target.lock().unwrap().replace(MatrixLoadedTarget {
            context: context.clone(),
        });
        self.inner.apply(context, input).await
    }
}

fn matrix_identity(key: &str, language: MatrixLanguage) -> PreparedTargetIdentity {
    let (package, artifact, entrypoint, graph, executor, abi) = match language {
        MatrixLanguage::Rust => (
            "cordis-capability-matrix-native",
            Sha256Digest::of(include_bytes!(
                "../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs"
            )),
            "generated_echo.rs",
            Sha256Digest::of(b"generated-native-capability"),
            "rust-native",
            "cordis-portable@1",
        ),
        MatrixLanguage::V8 => (
            "@cordis/exact-js-capability",
            Sha256Digest::of(include_bytes!(
                "../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs"
            )),
            "generated-echo.mjs",
            Sha256Digest::of(include_bytes!(
                "../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs"
            )),
            "v8-actor",
            "cordis-js-v8@1",
        ),
        MatrixLanguage::Wasm => (
            "@cordis/fixture-rust-component",
            Sha256Digest::of(RUST),
            "rust-guest.component.wasm",
            component_import_graph::digest(),
            "wasmtime-component",
            BASE_WORLD,
        ),
    };
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: package,
        package_version: Some("1.0.0"),
        artifact_sha256: artifact,
        entrypoint,
        module_graph_sha256: Some(graph),
        executor_id: executor,
        executor_abi: abi,
        semantic_profile: "generated-portable-capability",
        environment_profile: "trusted-host",
    }).unwrap()
}

fn matrix_config(cell: usize, role: &str, language: MatrixLanguage, key: &str) -> Value {
    json!({
        "schema": "cordis.portable.capability-matrix.v1",
        "cell": cell,
        "role": role,
        "language": language.label(),
        "key": key,
    })
}

fn validate_matrix_request(
    request: PluginRequest<'_>,
    expected: &Value,
) -> Result<(), TargetFailure> {
    if request.resolve_key() == expected["key"].as_str().unwrap() && request.config() == expected {
        Ok(())
    } else {
        Err(TargetFailure::new(
            TargetPhase::OccurrenceConfig,
            "capability matrix target requires its exact generated occurrence configuration",
        )
        .unwrap())
    }
}

fn matrix_entry(
    plan: &mut LoadPlanBuilder,
    parent: Option<EntryId>,
    key: &str,
    realm: &str,
    config: Value,
    required_service: Option<&str>,
) -> EntryId {
    let mut entry = PluginEntry::new(config);
    entry.key = Some(key.into());
    if let Some(service) = required_service {
        entry.inject.push(InjectEntry::Required(service.into()));
    }
    for service in [
        GeneratedEcho::service_name().as_str(),
        GeneratedStreamControl::service_name().as_str(),
        GeneratedCallbackLedger::service_name().as_str(),
        CapabilityTrigger::service_name().as_str(),
        WasmOutputService::NAME,
    ] {
        entry.isolate.push(IsolateEntry {
            service: service.into(),
            policy: RealmPolicy::Shared {
                label: realm.into(),
            },
        });
    }
    plan.add_plugin(parent.as_ref(), entry).unwrap()
}

fn matrix_spawned(outcome: &LoadOutcome, id: &EntryId) -> cordis_core::FiberHandle {
    match outcome.entry(id).unwrap() {
        EntryOutcome::Spawned { fiber_handle, .. } => fiber_handle.clone(),
        other => panic!("matrix target did not spawn: {other:?}"),
    }
}

pub(crate) struct MatrixCell {
    source: MatrixLanguage,
    destination: MatrixLanguage,
    source_id: EntryId,
    provider_id: EntryId,
    controller_id: Option<EntryId>,
    provider_target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
    source_target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
    source_capture: Arc<ForeignContextCapture>,
    source_identity: String,
    callback_ledger: Arc<Mutex<Vec<MatrixCallbackEntry>>>,
    retained: Arc<NativeMatrixRetained>,
    source_v8: Option<Arc<V8ActorExecutor>>,
    provider_v8: Option<Arc<V8ActorExecutor>>,
    controller_v8: Option<Arc<V8ActorExecutor>>,
    source_wasm: Option<Arc<WasmExecutor>>,
    provider_wasm: Option<Arc<WasmExecutor>>,
    controller_wasm: Option<Arc<WasmExecutor>>,
}

pub(crate) struct MatrixAssertionReceipt {
    source: &'static str,
    destination: &'static str,
    assertions: Vec<MatrixAssertionFact>,
}

struct MatrixAssertionFact {
    assertion: &'static str,
    fact: &'static str,
    source: &'static str,
}

impl MatrixAssertionReceipt {
    fn new(source: MatrixLanguage, destination: MatrixLanguage) -> Self {
        Self {
            source: source.label(),
            destination: destination.label(),
            assertions: Vec::new(),
        }
    }

    fn prove(
        &mut self,
        assertion: &'static str,
        fact: &'static str,
        source: &'static str,
        passed: bool,
    ) {
        assert!(
            passed,
            "{}->{} failed {assertion}",
            self.source, self.destination
        );
        assert!(
            !self
                .assertions
                .iter()
                .any(|item| item.assertion == assertion),
            "duplicate {assertion}"
        );
        assert!(
            !self.assertions.iter().any(|item| item.fact == fact),
            "aliased evidence fact {fact}"
        );
        self.assertions.push(MatrixAssertionFact {
            assertion,
            fact,
            source,
        });
    }
}

fn matrix_captured_v8(
    executor: Arc<V8ActorExecutor>,
    id: String,
    config: V8GuestConfig,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
) -> PreparedPlugin {
    let plugin = MatrixCapturedForeign {
        inner: ForeignPlugin::new(id, executor),
        target,
    };
    let input = plugin.prepare(config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn matrix_captured_wasm(
    executor: Arc<WasmExecutor>,
    id: String,
    command: &'static str,
    source_identity: Option<String>,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
) -> PreparedPlugin {
    let plugin = MatrixCapturedForeign {
        inner: ForeignPlugin::new(id, executor),
        target,
    };
    let input = plugin
        .prepare(WasmPluginConfig {
            bytes: Arc::from(RUST),
            plugin_id: "cordis.fixture.rust".into(),
            world: BASE_WORLD.into(),
            value_schema: VALUE_PACKET_SCHEMA.into(),
            operations: support::fixture_operations("cordis.fixture.rust"),
            initial_config: WasmValuePacket {
                root: 0,
                nodes: std::iter::once(WasmValueNode::Text(command.into()))
                    .chain(source_identity.into_iter().map(WasmValueNode::Text))
                    .collect(),
                resources: vec![],
            },
            control: None,
        })
        .unwrap();
    PreparedPlugin::from_input(plugin, input)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_capability_adapters_complete_all_nine_provider_consumer_cells() {
    let root = Context::new();
    let mut ordinal = 0;
    for source_language in MatrixLanguage::ALL {
        for destination_language in MatrixLanguage::ALL {
            ordinal += 1;
            let cell = root.with_child_scope();
            let retained = Arc::new(NativeMatrixRetained::default());
            let mut provider_v8 = None;
            let mut source_v8 = None;
            let mut stream_controller_v8 = None;
            let mut provider_wasm = None;
            let mut source_wasm = None;
            let mut stream_controller = None;
            let source_capture = Arc::new(ForeignContextCapture::default());

            let provider = match destination_language {
                MatrixLanguage::Rust => cell
                    .spawn(native_matrix_provider(Arc::clone(&retained)))
                    .await
                    .unwrap(),
                MatrixLanguage::V8 => {
                    let domain = V8CompatibilityDomainId::new(format!(
                        "capability-matrix/{ordinal}/provider"
                    ))
                    .unwrap();
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
                    let fiber = cell
                        .spawn(matrix_v8(
                            &executor,
                            "capability-matrix-v8-provider",
                            V8GuestConfig::portable_capability_matrix_provider(domain),
                        ))
                        .await
                        .unwrap();
                    provider_v8 = Some(executor);
                    fiber
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    let fiber = cell
                        .spawn(wasm_plugin(
                            Arc::clone(&executor),
                            "capability-matrix-wasm-provider",
                            "portable-capability-matrix-stream-destination",
                        ))
                        .await
                        .unwrap();
                    provider_wasm = Some(executor);
                    fiber
                }
            };

            let source = match source_language {
                MatrixLanguage::Rust => {
                    let plugin = ForeignPlugin::new(
                        "capability-matrix-native-source",
                        Arc::new(CaptureExecutor(Arc::clone(&source_capture))),
                    );
                    let input = Plugin::prepare(&plugin, ()).unwrap();
                    let fiber = cell
                        .spawn(PreparedPlugin::from_input(plugin, input))
                        .await
                        .unwrap();
                    let context = source_capture.0.lock().unwrap().clone().unwrap();
                    invoke_native_matrix_source(
                        &context,
                        destination_language == MatrixLanguage::Wasm,
                        "standalone-native-source",
                        Arc::new(Mutex::new(Vec::new())),
                    )
                    .await;
                    fiber
                }
                MatrixLanguage::V8 => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("capability-matrix/{ordinal}/source"))
                            .unwrap();
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
                    let fiber = if destination_language == MatrixLanguage::Wasm {
                        let controller_domain = V8CompatibilityDomainId::new(format!(
                            "capability-matrix/{ordinal}/stream-controller"
                        ))
                        .unwrap();
                        let controller_executor = Arc::new(
                            V8ActorExecutor::start_compatibility_domain(controller_domain.clone())
                                .unwrap(),
                        );
                        stream_controller = Some(
                            cell.spawn(matrix_v8(
                                &controller_executor,
                                "capability-matrix-v8-stream-controller",
                                V8GuestConfig::portable_capability_matrix_stream_controller(
                                    controller_domain,
                                ),
                            ))
                            .await
                            .unwrap(),
                        );
                        stream_controller_v8 = Some(controller_executor);
                        cell.spawn(matrix_v8(
                            &executor,
                            "capability-matrix-v8-stream-bootstrap",
                            V8GuestConfig::portable_capability_matrix_stream_bootstrap(
                                domain,
                                "standalone-v8-stream-source",
                            ),
                        ))
                        .await
                        .unwrap()
                    } else {
                        cell.spawn(matrix_v8(
                            &executor,
                            "capability-matrix-v8-source",
                            V8GuestConfig::portable_capability_matrix_source(
                                domain,
                                "standalone-v8-source",
                            ),
                        ))
                        .await
                        .unwrap()
                    };
                    source_v8 = Some(executor);
                    fiber
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    let fiber = if destination_language == MatrixLanguage::Wasm {
                        stream_controller = Some(
                            cell.spawn(wasm_plugin(
                                Arc::clone(&executor),
                                "capability-matrix-wasm-stream-controller",
                                "portable-capability-matrix-stream-controller",
                            ))
                            .await
                            .unwrap(),
                        );
                        cell.spawn(wasm_plugin(
                            Arc::clone(&executor),
                            "capability-matrix-wasm-stream-bootstrap",
                            "portable-capability-matrix-stream-bootstrap",
                        ))
                        .await
                        .unwrap()
                    } else {
                        let fiber = cell
                            .spawn(wasm_plugin(
                                Arc::clone(&executor),
                                "capability-matrix-wasm-source",
                                "portable-capability-consume",
                            ))
                            .await
                            .unwrap();
                        let outcome = cell
                            .query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
                            .await
                            .unwrap();
                        assert!(matches!(outcome, QueryOutcome::Answer(_)));
                        fiber
                    };
                    source_wasm = Some(executor);
                    fiber
                }
            };

            match destination_language {
                MatrixLanguage::Rust | MatrixLanguage::V8 => {
                    let request_text = if source_language == MatrixLanguage::Wasm
                        && destination_language == MatrixLanguage::Rust
                    {
                        "trigger-double"
                    } else {
                        "trigger"
                    };
                    let response = cell
                        .try_native::<CapabilityTrigger>()
                        .unwrap()
                        .invoke(GeneratedEchoRequest {
                            text: request_text.into(),
                            suffix: vec![3, 2, 1],
                        })
                        .await
                        .unwrap();
                    let marker = match destination_language {
                        MatrixLanguage::Rust => "stream:native-provider:true",
                        MatrixLanguage::V8 => "stream:v8-provider:true",
                        MatrixLanguage::Wasm => unreachable!(),
                    };
                    assert_eq!(response.text, format!("{request_text}:{marker}"));
                    assert_eq!(response.bytes, vec![3, 2, 1]);
                    if source_language == MatrixLanguage::Wasm
                        && destination_language == MatrixLanguage::Rust
                    {
                        let ledger = cell.try_native::<GeneratedCallbackLedger>().unwrap();
                        let complete = ledger
                            .invoke(GeneratedCallbackLedgerRequest {
                                source_identity: "portable-capability-consume".into(),
                            })
                            .await
                            .unwrap();
                        assert_eq!(complete.entries.len(), 2);
                        assert!(
                            validate_single_matrix_callback_entry(
                                &complete.entries,
                                &complete.entries[0],
                            )
                            .is_err()
                        );
                        assert!(
                            ledger
                                .invoke(GeneratedCallbackLedgerRequest {
                                    source_identity: "wrong-cell".into(),
                                })
                                .await
                                .is_err()
                        );
                    }
                }
                MatrixLanguage::Wasm => {
                    let marker = match source_language {
                        MatrixLanguage::Rust => "stream:rust-source",
                        MatrixLanguage::V8 => "stream:v8-source",
                        MatrixLanguage::Wasm => "stream:wasm-source",
                    };
                    exercise_generated_wasm_stream(&cell, marker).await;
                }
            }

            source.dispose().await.unwrap();
            if let Some(controller) = stream_controller {
                controller.dispose().await.unwrap();
            }
            provider.dispose().await.unwrap();
            if let Some(executor) = source_v8 {
                executor.release_owner_lease().await.unwrap();
                assert_matrix_v8_zero(&executor);
            }
            if let Some(executor) = stream_controller_v8 {
                executor.release_owner_lease().await.unwrap();
                assert_matrix_v8_zero(&executor);
            }
            if let Some(executor) = provider_v8 {
                executor.release_owner_lease().await.unwrap();
                assert_matrix_v8_zero(&executor);
            }
            for executor in source_wasm.iter().chain(provider_wasm.iter()) {
                assert_eq!(
                    executor.observer().resources(),
                    WasmResourceSnapshot::default()
                );
            }
            assert!(retained.claims.lock().unwrap().is_none());
            assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_wasm_stream_waiting_sender_joins_provider_disposal() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-cancel-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-cancel-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-cancel-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();

    let snapshot = capture_foreign_context(&cell).unwrap();
    let sending_context = cell.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:cancelled".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before the zero-credit checkpoint: {result:?}");
        }
    }
    provider.dispose().await.unwrap();
    let blocked_sender_error = sending.await.unwrap().unwrap_err();
    let (blocked_kind, blocked_code, blocked_message) = t099_call_error(blocked_sender_error);
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );

    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    for executor in [&bootstrap_executor, &controller_executor] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!(
        "T099_LIFECYCLE={}",
        serde_json::to_string(&json!({
            "case": "provider-disposal",
            "error": {"kind": blocked_kind, "code": blocked_code, "message": blocked_message},
            "stage": "postcommit-provider-disposal",
            "terminalOutcome": "provider-disposed-and-sender-joined",
            "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
            "rootOnly": root.runtime_snapshot().fibers().len() == 1,
        }))
        .unwrap()
    );
}

async fn run_harness_stream_shutdown(pending_receive: bool) {
    let root = Context::new();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());

    let mut builder = LoadPlanBuilder::new();
    let mut provider_entry = PluginEntry::new(Value::Null);
    provider_entry.key = Some("t131-provider".into());
    let provider_id = builder.add_plugin(None, provider_entry).unwrap();
    let mut controller_entry = PluginEntry::new(Value::Null);
    controller_entry.key = Some("t131-controller".into());
    controller_entry.inject.push(InjectEntry::Required(
        GeneratedEcho::service_name().as_str().into(),
    ));
    let controller_id = builder
        .add_plugin(Some(&provider_id), controller_entry)
        .unwrap();
    let mut bootstrap_entry = PluginEntry::new(Value::Null);
    bootstrap_entry.key = Some("t131-bootstrap".into());
    bootstrap_entry.inject.push(InjectEntry::Required(
        GeneratedStreamControl::service_name().as_str().into(),
    ));
    builder
        .add_plugin(Some(&controller_id), bootstrap_entry)
        .unwrap();

    let provider_for_resolver = Arc::clone(&provider_executor);
    let controller_for_resolver = Arc::clone(&controller_executor);
    let bootstrap_for_resolver = Arc::clone(&bootstrap_executor);
    let resolver = move |request: PluginRequest<'_>| {
        Ok::<_, Infallible>(Some(match request.resolve_key() {
            "t131-provider" => wasm_plugin(
                Arc::clone(&provider_for_resolver),
                "t131-provider",
                "portable-capability-matrix-stream-destination",
            ),
            "t131-controller" => wasm_plugin(
                Arc::clone(&controller_for_resolver),
                "t131-controller",
                "portable-capability-matrix-stream-controller",
            ),
            "t131-bootstrap" => wasm_plugin(
                Arc::clone(&bootstrap_for_resolver),
                "t131-bootstrap",
                "portable-capability-matrix-stream-bootstrap",
            ),
            _ => unreachable!(),
        }))
    };
    let outcome = builder.finish().unwrap().load(&root, &resolver).await;
    assert!(outcome.is_ok());

    let snapshot = capture_foreign_context(&root).unwrap();
    let sending_context = root.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:harness-shutdown".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before its zero-credit checkpoint: {result:?}");
        }
    }
    let controlling = if pending_receive {
        let control_context = root.clone();
        let mut controlling = tokio::spawn(async move {
            control_context
                .try_native::<GeneratedStreamControl>()
                .unwrap()
                .invoke(GeneratedEchoRequest {
                    text: "receive-without-grant".into(),
                    suffix: vec![3, 2, 1],
                })
                .await
        });
        tokio::select! {
            checkpoint = snapshot.wait_for_portable_stream_waiters(1, 1) => {
                checkpoint.unwrap();
            }
            result = &mut controlling => {
                panic!("source control completed before its receive checkpoint: {result:?}");
            }
        }
        Some(controlling)
    } else {
        None
    };

    let receipt = outcome.shutdown().await;
    assert_eq!(receipt.members.len(), 3);
    assert!(receipt.domains.is_empty());
    assert!(
        receipt.members.iter().all(|member| {
            member.final_state == FiberState::Disposed && member.cleanup.is_empty()
        })
    );
    assert!(sending.await.unwrap().is_err());
    let consumer_cancelled = if pending_receive {
        let error = controlling.unwrap().await.unwrap().unwrap_err();
        let cancelled = t099_call_error(error);
        assert_eq!(cancelled.0, "provider");
        assert_eq!(cancelled.1, "capability/matrix-stream-receive");
        assert_eq!(
            cancelled.2,
            r#"Error::StaleGeneration("the current Context generation is closed")"#
        );
        Some(cancelled)
    } else {
        None
    };
    for executor in [
        &provider_executor,
        &controller_executor,
        &bootstrap_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 2);
    let healthy_response = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("healthy"))
        .await
        .unwrap();
    assert_eq!(healthy_response, text_packet("healthy"));
    healthy.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    if pending_receive {
        println!(
            "T099_LIFECYCLE={}",
            serde_json::to_string(&json!({
                "case": "harness-consumer-cancel",
                "error": consumer_cancelled.as_ref().map(|(kind, code, message)| json!({"kind": kind, "code": code, "message": message})),
                "stage": "postcommit-harness-shutdown",
                "terminalOutcome": "consumer-receive-cancelled-and-members-joined",
                "memberCount": receipt.members.len(),
                "healthyPeer": healthy_response == text_packet("healthy"),
                "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
                "rootOnly": root.runtime_snapshot().fibers().len() == 1,
            }))
            .unwrap()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harness_shutdown_joins_zero_credit_sender() {
    run_harness_stream_shutdown(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint() {
    run_harness_stream_shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer() {
    let root = Context::new();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let control = WasmGenerationControlPort::new();
    let provider = cell
        .spawn(wasm_plugin_with_control(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-interrupt-provider",
            "portable-capability-matrix-stream-destination",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-interrupt-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-interrupt-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();
    let snapshot = capture_foreign_context(&cell).unwrap();
    let sending_context = cell.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:interrupted".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before the zero-credit checkpoint: {result:?}");
        }
    }
    assert!(control.current().unwrap().hard_interrupt().await);
    let blocked_sender_error = sending.await.unwrap().unwrap_err();
    let (blocked_kind, blocked_code, blocked_message) = t099_call_error(blocked_sender_error);
    assert_eq!(provider.state(), FiberState::Disposed);
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    healthy.dispose().await.unwrap();
    for executor in [&bootstrap_executor, &controller_executor] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!(
        "T099_LIFECYCLE={}",
        serde_json::to_string(&json!({
            "case": "hard-interrupt-peer",
            "error": {
                "kind": blocked_kind,
                "code": blocked_code,
                "message": blocked_message,
            },
            "stage": "postcommit-provider-hard-interrupt",
            "terminalOutcome": "provider-hard-interrupted-and-sender-joined",
            "healthyPeer": peer == text_packet("peer"),
            "providerState": format!("{:?}", provider.state()),
            "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
            "rootOnly": root.runtime_snapshot().fibers().len() == 1,
        }))
        .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_wasm_stream_restart_stales_old_sender_without_rebinding() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-restart-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-restart-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-restart-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();
    let snapshot = capture_foreign_context(&cell).unwrap();
    let sending_context = cell.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:restart".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before the zero-credit checkpoint: {result:?}");
        }
    }
    provider.restart().await.unwrap();
    assert!(sending.await.unwrap().is_err());
    assert_eq!(provider.state(), FiberState::Active);
    let replacement = cell
        .try_native::<GeneratedEcho>()
        .unwrap()
        .invoke(GeneratedEchoRequest {
            text: "replacement-must-not-inherit".into(),
            suffix: vec![1],
        })
        .await;
    assert!(replacement.is_err());

    provider.dispose().await.unwrap();
    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    for executor in [
        &provider_executor,
        &bootstrap_executor,
        &controller_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_wasm_stream_controller_restart_and_interrupt_require_fresh_bootstrap() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let control = WasmGenerationControlPort::new();
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-controller-lifecycle-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin_with_control(
            Arc::clone(&controller_executor),
            "generated-wasm-controller-lifecycle-controller",
            "portable-capability-matrix-stream-controller",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-controller-lifecycle-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();

    controller.restart().await.unwrap();
    assert!(
        cell.try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stale".into(),
                suffix: vec![]
            })
            .await
            .is_err()
    );
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:controller-restarted").await;

    assert!(control.current().unwrap().hard_interrupt().await);
    assert_eq!(controller.state(), FiberState::Disposed);
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let controller = cell
        .spawn(wasm_plugin_with_control(
            Arc::clone(&controller_executor),
            "generated-wasm-controller-lifecycle-controller-replacement",
            "portable-capability-matrix-stream-controller",
            Some(control),
        ))
        .await
        .unwrap();
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:controller-interrupted").await;

    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    for executor in [
        &bootstrap_executor,
        &controller_executor,
        &provider_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_rust_stream_controller_restart_and_interrupt_require_fresh_bootstrap() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-rust-controller-lifecycle-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let plugin = ForeignPlugin::new(
        "generated-rust-controller-lifecycle-source",
        Arc::new(CaptureExecutor(Arc::clone(&capture))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let source = cell
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let first = capture.0.lock().unwrap().clone().unwrap();
    invoke_native_matrix_source(
        &first,
        true,
        "lifecycle-native-source",
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    exercise_generated_wasm_stream(&cell, "stream:rust-controller-initial").await;

    source.restart().await.unwrap();
    assert!(first.portable_capability_snapshot().is_err());
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let restarted = capture.0.lock().unwrap().clone().unwrap();
    invoke_native_matrix_source(
        &restarted,
        true,
        "lifecycle-native-source-restarted",
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    exercise_generated_wasm_stream(&cell, "stream:rust-controller-restarted").await;

    assert!(restarted.dispose_generation().await);
    assert_eq!(source.state(), FiberState::Disposed);
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let plugin = ForeignPlugin::new(
        "generated-rust-controller-lifecycle-replacement",
        Arc::new(CaptureExecutor(Arc::clone(&capture))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let replacement = cell
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());
    let replacement_context = capture.0.lock().unwrap().clone().unwrap();
    invoke_native_matrix_source(
        &replacement_context,
        true,
        "lifecycle-native-source-replacement",
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    exercise_generated_wasm_stream(&cell, "stream:rust-controller-replacement").await;

    replacement.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_v8_stream_controller_restart_and_interrupt_require_fresh_bootstrap() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-v8-controller-lifecycle-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller_domain = V8CompatibilityDomainId::new("generated-v8-controller").unwrap();
    let controller_executor =
        Arc::new(V8ActorExecutor::start_compatibility_domain(controller_domain.clone()).unwrap());
    let bootstrap_domain = V8CompatibilityDomainId::new("generated-v8-bootstrap").unwrap();
    let bootstrap_executor =
        Arc::new(V8ActorExecutor::start_compatibility_domain(bootstrap_domain.clone()).unwrap());
    let controller = cell
        .spawn(matrix_v8(
            &controller_executor,
            "generated-v8-controller-lifecycle-controller",
            V8GuestConfig::portable_capability_matrix_stream_controller(controller_domain.clone()),
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(matrix_v8(
            &bootstrap_executor,
            "generated-v8-controller-lifecycle-bootstrap",
            V8GuestConfig::portable_capability_matrix_stream_bootstrap(
                bootstrap_domain.clone(),
                "lifecycle-v8-stream-source",
            ),
        ))
        .await
        .unwrap();

    controller.restart().await.unwrap();
    assert!(
        cell.try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stale".into(),
                suffix: vec![]
            })
            .await
            .is_err()
    );
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:v8-controller-restarted").await;

    let waiting_cell = cell.clone();
    let waiting = tokio::spawn(async move {
        waiting_cell
            .try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "wait".into(),
                suffix: vec![],
            })
            .await
    });
    capture_foreign_context(&cell)
        .unwrap()
        .wait_for_portable_stream_waiters(0, 1)
        .await
        .unwrap();
    let interrupting = tokio::spawn({
        let executor = Arc::clone(&controller_executor);
        async move { executor.interrupt().await }
    });
    controller_executor.wait_interrupt_claimed_for_test().await;
    assert!(!interrupting.is_finished());
    provider.restart().await.unwrap();
    interrupting.await.unwrap().unwrap();
    assert!(waiting.await.unwrap().is_err());
    assert_eq!(controller.state(), FiberState::Disposed);
    assert!(cell.try_native::<GeneratedStreamControl>().is_err());

    assert_eq!(
        controller_executor.snapshot().terminal(),
        V8ActorTerminal::Interrupted
    );
    assert_matrix_v8_zero(&controller_executor);
    let replacement_executor =
        Arc::new(V8ActorExecutor::start_compatibility_domain(controller_domain.clone()).unwrap());
    assert!(replacement_executor.snapshot().owner_lease_live());
    let controller = cell
        .spawn(matrix_v8(
            &replacement_executor,
            "generated-v8-controller-lifecycle-replacement",
            V8GuestConfig::portable_capability_matrix_stream_controller(controller_domain),
        ))
        .await
        .unwrap();
    assert!(
        cell.try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "pre-bootstrap".into(),
                suffix: vec![]
            })
            .await
            .is_err()
    );
    bootstrap.restart().await.unwrap();
    exercise_generated_wasm_stream(&cell, "stream:v8-controller-replacement").await;

    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    bootstrap_executor.release_owner_lease().await.unwrap();
    replacement_executor.release_owner_lease().await.unwrap();
    assert_matrix_v8_zero(&bootstrap_executor);
    assert_matrix_v8_zero(&replacement_executor);
    assert_eq!(
        provider_executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_wasm_stream_caller_cancel_releases_waiting_send() {
    let root = Context::new();
    let cell = root.with_child_scope();
    let provider_executor = Arc::new(WasmExecutor::new().unwrap());
    let controller_executor = Arc::new(WasmExecutor::new().unwrap());
    let bootstrap_executor = Arc::new(WasmExecutor::new().unwrap());
    let provider = cell
        .spawn(wasm_plugin(
            Arc::clone(&provider_executor),
            "generated-wasm-stream-cancel-caller-provider",
            "portable-capability-matrix-stream-destination",
        ))
        .await
        .unwrap();
    let controller = cell
        .spawn(wasm_plugin(
            Arc::clone(&controller_executor),
            "generated-wasm-stream-cancel-caller-controller",
            "portable-capability-matrix-stream-controller",
        ))
        .await
        .unwrap();
    let bootstrap = cell
        .spawn(wasm_plugin(
            Arc::clone(&bootstrap_executor),
            "generated-wasm-stream-cancel-caller-bootstrap",
            "portable-capability-matrix-stream-bootstrap",
        ))
        .await
        .unwrap();
    let snapshot = capture_foreign_context(&cell).unwrap();
    let sending_context = cell.clone();
    let mut sending = tokio::spawn(async move {
        sending_context
            .try_native::<GeneratedEcho>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "stream:caller-cancel".into(),
                suffix: vec![7, 8, 9],
            })
            .await
    });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            checkpoint.unwrap();
        }
        result = &mut sending => {
            panic!("sender completed before the zero-credit checkpoint: {result:?}");
        }
    }
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    let retained_after_cancel = snapshot
        .portable_capability_snapshot()
        .unwrap()
        .waiting_senders;
    assert_eq!(
        retained_after_cancel, 1,
        "framework ownership keeps the admitted callback live after caller cancellation"
    );
    let provider_state_before_dispose = provider.state();
    assert_eq!(provider_state_before_dispose, FiberState::Active);

    provider.dispose().await.unwrap();
    assert_eq!(
        snapshot
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders,
        0
    );
    bootstrap.dispose().await.unwrap();
    controller.dispose().await.unwrap();
    for executor in [
        &provider_executor,
        &bootstrap_executor,
        &controller_executor,
    ] {
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
    }
    assert_eq!(
        snapshot.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!(
        "T099_LIFECYCLE={}",
        serde_json::to_string(&json!({
            "case": "caller-cancel",
            "coreRetainedAfterCallerCancel": retained_after_cancel == 1,
            "providerStateBeforeDispose": format!("{provider_state_before_dispose:?}"),
            "terminalZero": snapshot.portable_capability_snapshot().unwrap() == Default::default(),
            "rootOnly": root.runtime_snapshot().fibers().len() == 1,
        }))
        .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_catalog_load_plan_owns_all_nine_generated_capability_cells() {
    let root = Context::new();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    let mut plan = LoadPlanBuilder::new();
    let cells = register_capability_matrix(&mut catalog, &mut plan);
    let catalog = catalog.finish();
    assert_eq!(catalog.bindings().len(), 20);
    let outcome = plan.finish().unwrap().load(&root, &catalog).await;
    assert_eq!(outcome.entries().len(), 20);
    let (receipts, rollback_owners) = verify_capability_matrix(&cells, &outcome, &root).await;
    let pending = arm_capability_shutdown(&cells, &catalog, &outcome).await;
    let shutdown = outcome.shutdown().await;
    pending.verify(&shutdown, &root).await;
    assert_eq!(shutdown.members.len(), 20);
    verify_capability_shutdown(cells, receipts, rollback_owners, &shutdown, &root).await;
}

pub(crate) fn register_capability_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> Vec<MatrixCell> {
    assert_eq!(
        GeneratedCapabilityStream::contract(),
        generated_capability_stream_contract()
    );
    assert_eq!(
        GeneratedStreamControl::service_name().as_str(),
        "cordis.test.generated.stream-control"
    );
    let mut cells = Vec::new();
    let mut ordinal = 0;

    for source in MatrixLanguage::ALL {
        for destination in MatrixLanguage::ALL {
            ordinal += 1;
            let realm = format!("capability-matrix-{ordinal}");
            let provider_key = format!("capability-matrix/{ordinal}/provider");
            let source_key = format!("capability-matrix/{ordinal}/source");
            let controller_key = format!("capability-matrix/{ordinal}/stream-controller");
            let provider_config = matrix_config(ordinal, "provider", destination, &provider_key);
            let source_config = matrix_config(ordinal, "source", source, &source_key);
            let controller_config =
                matrix_config(ordinal, "stream-controller", source, &controller_key);
            let provider_target = Arc::new(Mutex::new(None));
            let source_target = Arc::new(Mutex::new(None));
            let source_capture = Arc::new(ForeignContextCapture::default());
            let callback_ledger: Arc<Mutex<Vec<MatrixCallbackEntry>>> =
                Arc::new(Mutex::new(Vec::new()));
            let retained = Arc::new(NativeMatrixRetained::default());
            let mut provider_v8 = None;
            let mut source_v8 = None;
            let mut controller_v8 = None;
            let mut provider_wasm = None;
            let mut source_wasm = None;
            let mut controller_wasm = None;

            match destination {
                MatrixLanguage::Rust => {
                    let expected = provider_config.clone();
                    let target = Arc::clone(&provider_target);
                    let retained = Arc::clone(&retained);
                    catalog
                        .add_ready(
                            matrix_identity(&provider_key, destination),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                let plugin = MatrixCapturedNative {
                                    inner: NativeMatrixProvider(Arc::clone(&retained)),
                                    target: Arc::clone(&target),
                                };
                                Ok(PreparedPlugin::from_input(plugin, ()))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::V8 => {
                    let domain = V8CompatibilityDomainId::new(format!(
                        "capability-matrix/{ordinal}/provider"
                    ))
                    .unwrap();
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
                    provider_v8 = Some(Arc::clone(&executor));
                    let expected = provider_config.clone();
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    catalog
                        .add_ready(
                            matrix_identity(&provider_key, destination),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_v8(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    V8GuestConfig::portable_capability_matrix_provider(
                                        domain.clone(),
                                    ),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    provider_wasm = Some(Arc::clone(&executor));
                    let expected = provider_config.clone();
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    catalog
                        .add_ready(
                            matrix_identity(&provider_key, destination),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_wasm(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    "portable-capability-matrix-stream-destination",
                                    None,
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            match source {
                MatrixLanguage::Rust => {
                    let expected = source_config.clone();
                    let target = Arc::clone(&source_target);
                    let capture = Arc::clone(&source_capture);
                    let key = source_key.clone();
                    catalog
                        .add_ready(
                            matrix_identity(&source_key, source),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                let plugin = MatrixCapturedForeign {
                                    inner: ForeignPlugin::new(
                                        key.clone(),
                                        Arc::new(CaptureExecutor(Arc::clone(&capture))),
                                    ),
                                    target: Arc::clone(&target),
                                };
                                let input = plugin.prepare(()).unwrap();
                                Ok(PreparedPlugin::from_input(plugin, input))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::V8 => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("capability-matrix/{ordinal}/source"))
                            .unwrap();
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
                    source_v8 = Some(Arc::clone(&executor));
                    let expected = source_config.clone();
                    let target = Arc::clone(&source_target);
                    let key = source_key.clone();
                    let source_workload = if destination == MatrixLanguage::Wasm {
                        let controller_domain = V8CompatibilityDomainId::new(format!(
                            "capability-matrix/{ordinal}/stream-controller"
                        ))
                        .unwrap();
                        let controller_executor = Arc::new(
                            V8ActorExecutor::start_compatibility_domain(controller_domain.clone())
                                .unwrap(),
                        );
                        controller_v8 = Some(Arc::clone(&controller_executor));
                        let expected = controller_config.clone();
                        let target = Arc::new(Mutex::new(None));
                        let key = controller_key.clone();
                        catalog
                            .add_ready(
                                matrix_identity(&controller_key, source),
                                move |request: PluginRequest<'_>| {
                                    validate_matrix_request(request, &expected)?;
                                    Ok(matrix_captured_v8(
                                        Arc::clone(&controller_executor),
                                        key.clone(),
                                        V8GuestConfig::portable_capability_matrix_stream_controller(
                                            controller_domain.clone(),
                                        ),
                                        Arc::clone(&target),
                                    ))
                                },
                            )
                            .unwrap();
                        V8GuestConfig::portable_capability_matrix_stream_bootstrap(
                            domain.clone(),
                            source_key.clone(),
                        )
                    } else {
                        V8GuestConfig::portable_capability_matrix_source(
                            domain.clone(),
                            source_key.clone(),
                        )
                    };
                    catalog
                        .add_ready(
                            matrix_identity(&source_key, source),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_v8(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    source_workload.clone(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    source_wasm = Some(Arc::clone(&executor));
                    let expected = source_config.clone();
                    let target = Arc::clone(&source_target);
                    let key = source_key.clone();
                    let source_identity = source_key.clone();
                    let source_command = if destination == MatrixLanguage::Wasm {
                        let controller_executor = Arc::new(WasmExecutor::new().unwrap());
                        controller_wasm = Some(Arc::clone(&controller_executor));
                        let expected = controller_config.clone();
                        let target = Arc::new(Mutex::new(None));
                        let key = controller_key.clone();
                        catalog
                            .add_ready(
                                matrix_identity(&controller_key, source),
                                move |request: PluginRequest<'_>| {
                                    validate_matrix_request(request, &expected)?;
                                    Ok(matrix_captured_wasm(
                                        Arc::clone(&controller_executor),
                                        key.clone(),
                                        "portable-capability-matrix-stream-controller",
                                        None,
                                        Arc::clone(&target),
                                    ))
                                },
                            )
                            .unwrap();
                        "portable-capability-matrix-stream-bootstrap"
                    } else {
                        "portable-capability-consume"
                    };
                    catalog
                        .add_ready(
                            matrix_identity(&source_key, source),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_wasm(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    source_command,
                                    Some(source_identity.clone()),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            let provider_id =
                matrix_entry(plan, None, &provider_key, &realm, provider_config, None);
            let controller_id =
                if destination == MatrixLanguage::Wasm && source != MatrixLanguage::Rust {
                    Some(matrix_entry(
                        plan,
                        Some(provider_id.clone()),
                        &controller_key,
                        &realm,
                        controller_config,
                        Some(GeneratedEcho::service_name().as_str()),
                    ))
                } else {
                    None
                };
            let required_source_service =
                if destination == MatrixLanguage::Wasm && source != MatrixLanguage::Rust {
                    GeneratedStreamControl::service_name()
                } else {
                    GeneratedEcho::service_name()
                };
            let source_id = matrix_entry(
                plan,
                controller_id.clone().or_else(|| Some(provider_id.clone())),
                &source_key,
                &realm,
                source_config,
                Some(required_source_service.as_str()),
            );
            cells.push(MatrixCell {
                source,
                destination,
                source_id,
                provider_id,
                controller_id,
                provider_target,
                source_target,
                source_capture,
                source_identity: source_key,
                callback_ledger,
                retained,
                source_v8,
                provider_v8,
                controller_v8,
                source_wasm,
                provider_wasm,
                controller_wasm,
            });
        }
    }

    cells
}

pub(crate) async fn verify_capability_matrix(
    cells: &[MatrixCell],
    outcome: &LoadOutcome,
    root: &Context,
) -> (Vec<MatrixAssertionReceipt>, Vec<PortableCapabilityOwned>) {
    let mut receipts = cells
        .iter()
        .map(|cell| MatrixAssertionReceipt::new(cell.source, cell.destination))
        .collect::<Vec<_>>();
    let mut rollback_owners = Vec::with_capacity(cells.len());

    for (cell, receipt) in cells.iter().zip(receipts.iter_mut()) {
        let provider_active =
            matrix_spawned(outcome, &cell.provider_id).state() == FiberState::Active;
        let source_active = matrix_spawned(outcome, &cell.source_id).state() == FiberState::Active;
        let controller_active = cell.controller_id.as_ref().is_none_or(|controller_id| {
            matrix_spawned(outcome, controller_id).state() == FiberState::Active
        });
        receipt.prove(
            "happy",
            "all-load-plan-members-active",
            "load-plan-member-states",
            provider_active && source_active && controller_active,
        );
        match cell.source {
            MatrixLanguage::Rust => {
                let context = cell.source_capture.0.lock().unwrap().clone().unwrap();
                invoke_native_matrix_source(
                    &context,
                    cell.destination == MatrixLanguage::Wasm,
                    &cell.source_identity,
                    Arc::clone(&cell.callback_ledger),
                )
                .await;
            }
            MatrixLanguage::V8 => {}
            MatrixLanguage::Wasm => {
                if cell.destination != MatrixLanguage::Wasm {
                    let context = cell.source_target.lock().unwrap().clone().unwrap().context;
                    let routing = Routing::Scoped(context.scope());
                    assert!(matches!(
                        context
                            .query::<WasmQueryEvent>(routing, unit_packet())
                            .await
                            .unwrap(),
                        QueryOutcome::Answer(_)
                    ));
                }
            }
        }
        // The test driver runs on the host. Share the cell's Service realm
        // without borrowing the guest Fiber's execution domain.
        let provider_id = matrix_spawned(outcome, &cell.provider_id).id();
        let snapshot = root.runtime_snapshot();
        let realm = snapshot
            .services()
            .iter()
            .find(|service| {
                service.visible()
                    && service.provider() == &provider_id
                    && service.service() == GeneratedEcho::service_name().as_str()
            })
            .expect("matrix provider publishes GeneratedEcho")
            .realm();
        let trigger_context = root
            .with_service_realms([
                (GeneratedEcho::service_name().as_str(), realm.clone()),
                (
                    GeneratedStreamControl::service_name().as_str(),
                    realm.clone(),
                ),
                (CapabilityTrigger::service_name().as_str(), realm.clone()),
            ])
            .unwrap();
        let cell_invocation = format!("{}->{}", cell.source.label(), cell.destination.label());
        let observation = match cell.destination {
            MatrixLanguage::Rust => {
                let response = trigger_context
                    .try_native::<CapabilityTrigger>()
                    .unwrap()
                    .invoke(GeneratedEchoRequest {
                        text: cell_invocation.clone(),
                        suffix: vec![3, 2, 1],
                    })
                    .await
                    .unwrap();
                let marker = "stream:native-provider:true";
                assert_eq!(response.text, format!("{cell_invocation}:{marker}"));
                assert_eq!(response.bytes, [3, 2, 1]);
                cell.retained.observation.lock().unwrap().take().unwrap()
            }
            MatrixLanguage::V8 => {
                let response = trigger_context
                    .try_native::<CapabilityTrigger>()
                    .unwrap()
                    .invoke(GeneratedEchoRequest {
                        text: cell_invocation.clone(),
                        suffix: vec![3, 2, 1],
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    response.text,
                    format!("{cell_invocation}:stream:v8-provider:true")
                );
                assert_eq!(response.bytes, [3, 2, 1]);
                matrix_v8_observation(cell.provider_v8.as_ref().unwrap())
            }
            MatrixLanguage::Wasm => {
                let marker = match cell.source {
                    MatrixLanguage::Rust => "stream:rust-source",
                    MatrixLanguage::V8 => "stream:v8-source",
                    MatrixLanguage::Wasm => "stream:wasm-source",
                };
                let observed = exercise_generated_wasm_stream(
                    &trigger_context,
                    &format!("{marker}:{cell_invocation}"),
                )
                .await;
                let expected = vec![
                    format!("{marker}:{cell_invocation}:0"),
                    format!("{marker}:{cell_invocation}:1"),
                ];
                assert_eq!(observed.items, expected);
                observed.destination
            }
        };
        let invocation_identity = if cell.destination == MatrixLanguage::Wasm {
            format!("stream:{}-source:{cell_invocation}:0", cell.source.label())
        } else {
            cell_invocation.clone()
        };
        let expected_callback_entry = MatrixCallbackEntry {
            source_identity: cell.source_identity.clone(),
            endpoint_role: "borrow".into(),
            invocation_identity,
            ordinal: 1,
        };
        let callback_entries = match cell.source {
            MatrixLanguage::Rust => cell.callback_ledger.lock().unwrap().clone(),
            MatrixLanguage::V8 => cell
                .source_v8
                .as_ref()
                .unwrap()
                .snapshot()
                .completed_traces()
                .iter()
                .filter_map(|trace| trace.get("portableCapabilityMatrixCallbackEntry"))
                .map(|entry| MatrixCallbackEntry {
                    source_identity: entry["sourceIdentity"].as_str().unwrap().to_owned(),
                    endpoint_role: entry["role"].as_str().unwrap().to_owned(),
                    invocation_identity: entry["invocationIdentity"].as_str().unwrap().to_owned(),
                    ordinal: entry["ordinal"].as_u64().unwrap(),
                })
                .collect(),
            MatrixLanguage::Wasm => {
                let query_context = cell
                    .provider_target
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap()
                    .context;
                let queried = query_context
                    .try_native::<GeneratedCallbackLedger>()
                    .unwrap()
                    .invoke(GeneratedCallbackLedgerRequest {
                        source_identity: cell.source_identity.clone(),
                    })
                    .await
                    .unwrap();
                queried.entries
            }
        };
        validate_single_matrix_callback_entry(&callback_entries, &expected_callback_entry)
            .expect("source generation ledger contains one exact callback entry");
        assert_eq!(
            observation.callback_entry_receipt,
            matrix_callback_entry_receipt(&expected_callback_entry)
        );
        receipt.prove(
            "owner-transfer",
            "destination-trigger-retained-owner",
            "destination-owner-commit",
            observation.owner_transfers == 1,
        );
        receipt.prove(
            "borrow",
            "destination-invoked-retained-borrow",
            "destination-borrow-call",
            observation.borrowed_calls == 1,
        );
        receipt.prove(
            "record-variant-bytes",
            "callback-validated-record-variant-bytes",
            "destination-payload-validator",
            observation.payload_validations == 1,
        );
        receipt.prove(
            "callback",
            "source-generation-ledger-has-one-exact-borrow-entry",
            "source-generation-callback-ledger",
            callback_entries == [expected_callback_entry.clone()],
        );
        receipt.prove(
            "future-operation",
            "callback-operation-awaited",
            "capability-operation-settlement",
            observation.futures_settled == 1,
        );
        receipt.prove(
            "stream-backpressure",
            "sender-pending-at-zero-credit-checkpoint",
            "source-core-checkpoint",
            observation.zero_credit_checkpoints == 2,
        );
        receipt.prove(
            "two-item-ordering",
            "receiver-observed-two-items-in-order",
            "source-receiver-sequence",
            observation.ordered_items == 2,
        );

        // This rollback claim must become stale with the source Fiber.
        let source_context = cell.source_target.lock().unwrap().clone().unwrap().context;
        let foreign = capture_foreign_context(&source_context).unwrap();
        let refused_endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|packet| async move { Ok(packet) });
        let refused_owner = foreign
            .issue_portable_capability(GeneratedCapabilityOwner::contract(), refused_endpoint)
            .unwrap();
        let refused_occurrence = refused_owner.occurrence();
        let refused_packet = ValuePacket {
            root: 1,
            nodes: vec![PortableValueNode::Unit],
        };
        let refused_envelope = PortableCallEnvelope::new(refused_packet)
            .attach_transfer(refused_owner.stage_transfer(unit_core_packet()))
            .map_err(|_| ())
            .unwrap();
        let reference = foreign
            .try_portable(&EchoCarrier::service_name(), &EchoCarrier::contract())
            .unwrap();
        let failure = reference
            .invoke_call(refused_envelope)
            .await
            .expect_err("malformed generated call must be refused before callback work");
        let (error, recovery) = failure.into_recovery();
        assert!(matches!(
            error,
            PortableServiceError::InvalidPacket(
                cordis_core::service::ValuePacketError::InvalidReference
            )
        ));
        let (_, mut transfers, borrows, senders, receivers) = recovery
            .expect("pre-commit refusal returns every staged claim")
            .into_all_parts();
        receipt.prove(
            "typed-refusal",
            "malformed-call-returned-precommit-recovery",
            "core-precommit-refusal",
            transfers.len() == 1
                && borrows.is_empty()
                && senders.is_empty()
                && receivers.is_empty(),
        );
        let (_, restored_owner) = transfers.remove(0).rollback();
        receipt.prove(
            "rollback",
            "recovered-owner-kept-exact-occurrence",
            "source-owner-recovery",
            restored_owner.occurrence() == refused_occurrence,
        );
        rollback_owners.push(restored_owner);
    }

    (receipts, rollback_owners)
}

#[path = "support/component_import_graph.rs"]
mod component_import_graph;

/// Leave one generated Component send blocked so the single outcome must
/// cancel an admitted stream call while closing its exact provider generation.
pub(crate) struct PendingCapabilityShutdown {
    sending: tokio::task::JoinHandle<Result<(), PortableServiceError>>,
    publication: cordis_core::observation::ServicePublicationId,
    provider: EntryId,
    fiber: cordis_core::FiberId,
    generation: cordis_loader::ShutdownGeneration,
    observer: cordis_wasm_prototype::WasmObserver,
    stream: cordis_wasm_prototype::WasmStreamSendProbe,
}

impl PendingCapabilityShutdown {
    pub(crate) async fn verify(
        self,
        shutdown: &cordis_loader::outcome::ShutdownReceipt,
        root: &Context,
    ) {
        let error = self.sending.await.unwrap().unwrap_err();
        // The admitted send can observe generation closure before the
        // Service occurrence withdrawal wins caller settlement.
        let closed = match &error {
            PortableServiceError::StaleOccurrence { service } => {
                service == &GeneratedEcho::service_name()
            }
            PortableServiceError::Provider(failure) => {
                failure.code == "capability/matrix-stream-send"
                    && failure.message
                        == r#"Error::StaleGeneration("the current Context generation is closed")"#
            }
            _ => false,
        };
        assert!(
            closed,
            "expected generation retirement or occurrence withdrawal, got {error:?}"
        );
        let member = shutdown
            .members
            .iter()
            .find(|member| member.entry == self.provider)
            .unwrap();
        assert_eq!(member.fiber, self.fiber);
        assert_eq!(member.generation, self.generation);
        assert_eq!(member.claim, cordis_loader::ShutdownClaim::Won);
        assert!(
            !root
                .runtime_snapshot()
                .services()
                .iter()
                .any(|slot| slot.id() == &self.publication)
        );
        assert!(self.stream.was_cancelled_by_generation());
        let terminal = self.stream.terminal.wait_outcome().await.unwrap();
        assert_eq!(
            terminal.winner,
            cordis_core::__internal::PortableTerminalClaim::ProviderDisposal,
        );
        let trace = self.observer.trace();
        let close = format!("guest-close:g{}", self.stream.generation);
        let drop = format!("store-drop:g{}", self.stream.generation);
        let close_index = trace.iter().position(|entry| entry == &close).unwrap();
        let drop_index = trace.iter().position(|entry| entry == &drop).unwrap();
        assert!(close_index < drop_index);
        assert_eq!(self.observer.resources(), WasmResourceSnapshot::default());
    }
}

pub(crate) async fn arm_capability_shutdown(
    cells: &[MatrixCell],
    catalog: &PreparedTargetCatalog,
    outcome: &cordis_loader::outcome::LoadOutcome,
) -> PendingCapabilityShutdown {
    let cell = cells
        .iter()
        .find(|cell| {
            cell.source == MatrixLanguage::Rust && cell.destination == MatrixLanguage::Wasm
        })
        .unwrap();
    let context = cell
        .source_target
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .context
        .clone();
    let snapshot = capture_foreign_context(&context).unwrap();
    let name = GeneratedEcho::service_name();
    let contract = GeneratedEcho::contract();
    let reference = snapshot.try_portable(&name, &contract).unwrap();
    assert_eq!(reference.contract(), &contract);
    let publication = reference.publication_id();
    let cordis_loader::outcome::EntryOutcome::Spawned {
        fiber_handle,
        resolve_key,
        ..
    } = outcome.entry(&cell.provider_id).unwrap()
    else {
        panic!("missing D7 Wasm provider");
    };
    let binding = catalog.binding(resolve_key).unwrap();
    assert_eq!(
        binding.identity(),
        &matrix_identity(resolve_key, MatrixLanguage::Wasm)
    );
    let fiber = fiber_handle.id();
    let (generation, domain) = fiber_handle.harness_identity();
    assert!(
        domain.is_none(),
        "the Wasm provider owns a generation-local Store"
    );
    let runtime = context.runtime_snapshot();
    let slot = runtime
        .services()
        .iter()
        .find(|slot| slot.id() == &publication)
        .unwrap();
    assert!(slot.visible());
    assert_eq!(slot.provider(), &fiber);
    assert_eq!(slot.service(), name.as_str());
    let observer = cell.provider_wasm.as_ref().unwrap().observer();
    let _ = observer.take_stream_send_probe();
    let request = GeneratedEcho::encode_request(GeneratedEchoRequest {
        text: "stream:d7-shutdown".into(),
        suffix: vec![7, 8, 9],
    })
    .unwrap();
    let mut sending = tokio::spawn(async move { reference.invoke(request).await.map(drop) });
    tokio::select! {
        checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
            let checkpoint = checkpoint.unwrap();
            assert_eq!(checkpoint.waiting_senders, 1);
            assert_eq!(checkpoint.stream_credits, 0);
            assert_eq!(checkpoint.stream_items, 0);
        }
        result = &mut sending => {
            panic!("D7 sender completed before its shutdown checkpoint: {result:?}");
        }
    }
    assert_eq!(
        cell.provider_wasm
            .as_ref()
            .unwrap()
            .observer()
            .resources()
            .futures,
        1
    );
    let stream = observer.take_stream_send_probe().unwrap();
    assert_eq!(stream.core_generation, generation);
    assert!(!stream.terminal.is_complete());
    assert!(!stream.was_cancelled_by_generation());
    let trace = observer.trace();
    assert!(trace.contains(&format!("activate:g{}", stream.generation)));
    assert!(!trace.contains(&format!("store-drop:g{}", stream.generation)));
    PendingCapabilityShutdown {
        sending,
        publication,
        provider: cell.provider_id.clone(),
        fiber,
        generation: generation.into(),
        observer,
        stream,
    }
}

pub(crate) async fn verify_capability_shutdown(
    cells: Vec<MatrixCell>,
    mut receipts: Vec<MatrixAssertionReceipt>,
    rollback_owners: Vec<PortableCapabilityOwned>,
    shutdown: &cordis_loader::outcome::ShutdownReceipt,
    root: &Context,
) {
    assert!(
        shutdown
            .members
            .iter()
            .all(|member| member.cleanup.is_empty()),
        "{:#?}",
        shutdown.members
    );
    assert!(!shutdown.domains.is_empty());
    assert_eq!(cells.len(), receipts.len());
    assert_eq!(cells.len(), rollback_owners.len());

    for ((cell, receipt), stale_owner) in cells
        .iter()
        .zip(receipts.iter_mut())
        .zip(rollback_owners.into_iter())
        .rev()
    {
        let member_ids = std::iter::once(&cell.source_id)
            .chain(std::iter::once(&cell.provider_id))
            .chain(cell.controller_id.iter())
            .collect::<Vec<_>>();
        let members = member_ids
            .iter()
            .map(|id| {
                shutdown
                    .members
                    .iter()
                    .find(|member| &member.entry == *id)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        receipt.prove(
            "harness-shutdown",
            "harness-member-receipts-all-disposed",
            "harness-member-receipts",
            members
                .iter()
                .all(|member| member.final_state == FiberState::Disposed),
        );
        receipt.prove(
            "stale-authority",
            "old-owner-release-typed-refusal",
            "core-old-owner-control",
            matches!(
                stale_owner.release().await,
                Err(PortableCapabilityError::StaleOwnerGeneration)
            ),
        );
        let mut terminal_zero = true;
        for executor in [&cell.source_v8, &cell.controller_v8, &cell.provider_v8]
            .into_iter()
            .flatten()
        {
            terminal_zero &= assert_matrix_v8_zero(executor);
        }
        for executor in [
            &cell.source_wasm,
            &cell.controller_wasm,
            &cell.provider_wasm,
        ]
        .into_iter()
        .flatten()
        {
            let snapshot = executor.observer().resources();
            assert_eq!(snapshot, WasmResourceSnapshot::default());
            terminal_zero &= snapshot == WasmResourceSnapshot::default();
        }
        terminal_zero &= cell.retained.claims.lock().unwrap().is_none();
        receipt.prove(
            "terminal-zero",
            "cell-executor-and-retained-ledgers-zero",
            "cell-executor-ledgers",
            terminal_zero,
        );
    }
    let root_only = root.runtime_snapshot().fibers().len() == 1;
    assert!(root_only);
    let capability_zero = capture_foreign_context(root)
        .unwrap()
        .portable_capability_snapshot()
        .unwrap()
        == Default::default();
    assert!(capability_zero);
    println!(
        "T128_EVIDENCE_MANIFEST={}",
        serde_json::to_string(
            &json!({
                "cells": receipts.iter().map(|receipt| {
                        json!({
                            "source": receipt.source,
                            "destination": receipt.destination,
                            "assertions": receipt.assertions.iter().map(|item| json!({
                                "class": item.assertion,
                                "fact": item.fact,
                                "source": item.source,
                            })).collect::<Vec<_>>(),
                        })
                    }).collect::<Vec<_>>(),
                "matrix": [
                    {"class": "root-only", "fact": "runtime-snapshot-has-only-root", "passed": root_only},
                    {"class": "capability-zero", "fact": "core-capability-ledger-zero", "passed": capability_zero},
                ],
            })
        )
        .unwrap()
    );
}

#[tokio::test]
async fn wasm_consumer_retains_one_exact_native_occurrence() {
    let root = Context::new();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let first = root.spawn(provider(first_calls.clone())).await.unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let consumer = root.spawn(consumer(executor)).await.unwrap();

    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 3,
            resources: 2,
            waterfall_suspensions: 0,
        },
        "one guest resource and one retained portable reference must be live"
    );

    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.get(1), Some(WasmValueNode::Text(text)) if text == "from-wasm!")
    );
    assert!(
        matches!(output.0.nodes.get(2), Some(WasmValueNode::Bytes(bytes)) if bytes == &[3, 2, 1])
    );

    let domain_failure = root
        .query::<WasmQueryEvent>(
            Routing::Unscoped,
            WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text("domain-error".into())],
                resources: vec![],
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        domain_failure,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.first(), Some(WasmValueNode::Text(text)) if text == "provider:echo/refused:requested Wasm domain failure")
    ));
    assert_eq!(first_calls.load(Ordering::SeqCst), 2);

    first.dispose().await.unwrap();
    let replacement_calls = Arc::new(AtomicUsize::new(0));
    let replacement = root
        .spawn(provider(replacement_calls.clone()))
        .await
        .unwrap();
    let stale = root
        .query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .unwrap();
    assert!(matches!(
        stale,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.first(), Some(WasmValueNode::Text(text)) if text == "portable:stale-occurrence")
    ));
    let disposal = consumer.dispose().await;
    assert!(
        disposal.is_ok(),
        "Fiber cleanup must complete: {disposal:?}"
    );
    assert_eq!(replacement_calls.load(Ordering::SeqCst), 0);
    assert!(
        observer
            .trace()
            .iter()
            .any(|entry| entry == "guest-close:g1"),
        "trace={:?}",
        observer.trace()
    );
    assert!(root.try_service::<WasmOutputService>().is_err());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());

    replacement.dispose().await.unwrap();
}

#[test]
fn generated_wasm_binding_matches_the_canonical_contract_digest() {
    let contract = GeneratedEcho::contract();
    let digest = contract.schema_sha256();
    let generated = include_str!("../fixtures/rust-guest/src/generated_echo.rs");
    let encoded = digest
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    assert!(generated.contains(&format!("schema_sha256: vec![{encoded}]")));
}

#[tokio::test]
async fn two_stores_share_one_executor_without_blocking_each_other() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-wasm-provider-store",
            "portable-provide",
        ))
        .await
        .unwrap();
    let consumer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(wasm_plugin(
            executor,
            "portable-wasm-consumer-store",
            "portable-consume",
        )),
    )
    .await
    .expect("the provider Store must run while the consumer Store awaits it")
    .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(
        matches!(output.0.nodes.get(1), Some(WasmValueNode::Text(text)) if text == "from-wasm!")
    );
    assert!(
        matches!(output.0.nodes.get(2), Some(WasmValueNode::Bytes(bytes)) if bytes == &[3, 2, 1])
    );

    let query = || async {
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet()),
        )
        .await
        .expect("the retained-reference call must settle")
        .unwrap()
    };
    let active = query().await;
    assert!(matches!(
        active,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.as_slice(), [WasmValueNode::Unit])
    ));

    provider.restart().await.unwrap();
    let retired = query().await;
    assert!(matches!(
        retired,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.as_slice(), [WasmValueNode::Text(text)] if text == "portable:stale-occurrence")
    ));

    consumer.restart().await.unwrap();
    let replacement = query().await;
    assert!(matches!(
        replacement,
        QueryOutcome::Answer(WasmValuePacket { nodes, .. })
            if matches!(nodes.as_slice(), [WasmValueNode::Unit])
    ));

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    println!("active=success retired=stale-occurrence replacement=success stores=0");
}

#[tokio::test]
async fn two_real_components_transfer_one_capability_between_stores() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let provider = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-provider-store",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let consumer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(wasm_plugin(
            executor,
            "portable-capability-consumer-store",
            "portable-capability-consume",
        )),
    )
    .await
    .expect("cross-Store capability invocation must make progress")
    .expect("real Component capability invocation must activate");

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet()),
    )
    .await
    .expect("cross-Store capability callback must make progress")
    .unwrap();
    assert!(matches!(response, QueryOutcome::Answer(_)));

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            wasm_matrix_callback_packet("cross-store"),
            |packet| async move { Ok(packet) },
        ),
    )
    .await
    .expect("transferred capability use must make progress")
    .expect("destination must use the original provider occurrence");

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_components_isolate_two_cross_store_zero_credit_streams() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let flow_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-flow-destination-store",
            "portable-stream-destination-flow",
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-query-destination-store",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-source-store",
            "portable-stream-source",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-stream-origin-store",
            "portable-stream-origin",
        ))
        .await
        .unwrap();

    let control = root.try_native::<StreamControl>().unwrap();
    let first = wasm_text_packet("first");
    let second = wasm_text_packet("second");
    let flow_send = tokio::spawn({
        let root = root.clone();
        let first = first.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                first,
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    let query_send = tokio::spawn({
        let root = root.clone();
        let second = second.clone();
        async move {
            root.query::<WasmQueryEvent>(Routing::Unscoped, second)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observer.resources().futures == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("two destination Stores must block on distinct zero-credit Core sends");
    assert!(!flow_send.is_finished());
    assert!(!query_send.is_finished());

    let received_first = control
        .invoke(text_packet("grant-first"))
        .await
        .expect("first receiver grants one credit and receives one item");
    assert_eq!(received_first, text_packet("first"));
    flow_send
        .await
        .unwrap()
        .expect("first credit releases exactly the flow send");
    assert!(
        !query_send.is_finished(),
        "second send remains blocked at zero credit"
    );

    let received_second = control
        .invoke(text_packet("grant-second"))
        .await
        .expect("second receiver grants one credit and receives one item");
    assert_eq!(received_second, text_packet("second"));
    assert!(matches!(
        query_send.await.unwrap().unwrap(),
        QueryOutcome::Answer(packet)
            if matches!(packet.nodes.first(), Some(WasmValueNode::Text(value)) if value == "second")
    ));
    origin.dispose().await.unwrap();
    source.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    flow_destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_store_stream_consumer_and_provider_cancellation_have_one_terminal_winner() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-cancel-destination",
            "portable-stream-destination-flow",
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-cancel-query-destination",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-cancel-source",
            "portable-stream-source",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-stream-cancel-origin",
            "portable-stream-origin",
        ))
        .await
        .unwrap();
    let blocked = tokio::spawn({
        let root = root.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                unit_packet(),
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observer.resources().futures != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the destination send reaches the zero-credit wait");

    let source_dispose = tokio::spawn(async move { source.dispose().await });
    let origin_dispose = tokio::spawn(async move { origin.dispose().await });
    source_dispose.await.unwrap().unwrap();
    origin_dispose.await.unwrap().unwrap();
    let failure = blocked
        .await
        .unwrap()
        .expect_err("the terminal winner must wake the blocked sender");
    let diagnostic = format!("{failure:?}");
    assert!(
        diagnostic.contains("stream/send")
            && diagnostic.contains("Error::StaleOccurrence")
            && diagnostic.contains("portable capability occurrence is stale"),
        "the losing Component observes the stable Core stream terminal identity: {diagnostic}"
    );
    destination.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_wasm_operation_cancellation_and_provider_teardown_share_one_terminal_outcome() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-operation-race-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let provider_plugin = ForeignPlugin::new(
        "portable-operation-native-provider",
        Arc::new(CaptureExecutor(capture.clone())),
    );
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let provider_context = capture.0.lock().unwrap().clone().unwrap();
    let cleanup_reached = Arc::new(AtomicBool::new(false));
    let cleanup_release = Arc::new((Mutex::new(false), Condvar::new()));
    let cleanup_guard = CleanupReleaseGuard(cleanup_release.clone());
    let owner = provider_context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>({
            let cleanup_reached = cleanup_reached.clone();
            let cleanup_release = cleanup_release.clone();
            move |_request| BlockingEndpointFuture {
                reached: cleanup_reached.clone(),
                release: cleanup_release.clone(),
            }
        })
        .unwrap();
    let borrowed_owner = provider_context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(
            |request| async move { Ok(request) },
        )
        .unwrap();
    let service = provider_context.try_native::<EchoCarrier>().unwrap();
    let envelope = match PortableCallEnvelope::new(unit_core_packet())
        .attach_transfer(owner.stage_call_transfer())
    {
        Ok(value) => value,
        Err(_) => panic!("unique owner transfer must attach"),
    };
    let envelope = match envelope.attach_borrow(borrowed_owner.stage_call_borrow()) {
        Ok(value) => value,
        Err(_) => panic!("unique borrow must attach"),
    };
    assert!(service.invoke_call(envelope).await.is_ok());
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let blocked = tokio::spawn({
        let root = root.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                unit_packet(),
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observer.operation_terminal_receipt_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the native endpoint is retained as one real generated Wasm operation");
    let mut terminal_receipt = tokio::spawn({
        let observer = observer.clone();
        async move { observer.wait_operation_terminal_receipt(0).await }
    });
    let mut provider_dispose = tokio::spawn(async move { provider.dispose().await });
    let mut destination_dispose = tokio::spawn(async move { destination.dispose().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !cleanup_reached.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider cancellation reaches the exact operation future drop");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut terminal_receipt)
            .await
            .is_err(),
        "the receipt must remain pending while exact operation cleanup is blocked"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut provider_dispose)
            .await
            .is_err(),
        "provider disposal must remain behind the same cleanup barrier"
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            &mut destination_dispose
        )
        .await
        .is_err(),
        "consumer disposal must remain behind the same cleanup barrier"
    );
    drop(cleanup_guard);
    let (provider_result, destination_result, receipt, blocked_result) =
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(
                provider_dispose,
                destination_dispose,
                terminal_receipt,
                blocked
            )
        })
        .await
        .expect("all participants settle after exact operation cleanup is released");
    provider_result.unwrap().unwrap();
    destination_result.unwrap().unwrap();
    assert!(matches!(receipt.unwrap(), Some(Ok(()))));
    let failure = blocked_result
        .unwrap()
        .expect_err("terminal race cancels the operation");
    let diagnostic = format!("{failure:?}");
    assert!(
        diagnostic.contains("capability/await")
            && diagnostic.contains("Error::StaleOccurrence")
            && diagnostic.contains("the portable capability occurrence is stale"),
        "the losing generated operation keeps a structured Core terminal identity: {diagnostic}"
    );
    assert_eq!(
        observer
            .trace()
            .iter()
            .filter(|entry| entry.starts_with("capability-operation-terminal-retire:"))
            .count(),
        1,
        "one Store-owned terminal task retires the generated operation: {:?}",
        observer.trace()
    );
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_restart_stales_retained_wasm_capability_representations_without_rebinding() {
    retired_provider_stales_retained_wasm_capabilities(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_disposal_stales_retained_wasm_capability_representations() {
    retired_provider_stales_retained_wasm_capabilities(false).await;
}

async fn retired_provider_stales_retained_wasm_capabilities(restart: bool) {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-restart-destination",
            "portable-capability-provider-retain",
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let provider_plugin = ForeignPlugin::new(
        "portable-restart-native-provider",
        Arc::new(CaptureExecutor(capture.clone())),
    );
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let provider_context = capture.0.lock().unwrap().clone().unwrap();
    let pending = Arc::new(tokio::sync::Notify::new());
    let owner = provider_context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>({
            let pending = pending.clone();
            move |_request| {
                let pending = pending.clone();
                async move {
                    pending.notified().await;
                    Ok(unit_core_packet())
                }
            }
        })
        .unwrap();
    let borrowed_owner = provider_context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(
            |request| async move { Ok(request) },
        )
        .unwrap();
    let service = provider_context.try_native::<EchoCarrier>().unwrap();
    let envelope = match PortableCallEnvelope::new(unit_core_packet())
        .attach_transfer(owner.stage_call_transfer())
    {
        Ok(value) => value,
        Err(_) => panic!("unique owner transfer must attach"),
    };
    let envelope = match envelope.attach_borrow(borrowed_owner.stage_call_borrow()) {
        Ok(value) => value,
        Err(_) => panic!("unique borrow must attach"),
    };
    assert!(service.invoke_call(envelope).await.is_ok());
    root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
        Routing::Unscoped,
        unit_packet(),
        |packet| async move { Ok(packet) },
    )
    .await
    .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observer.operation_terminal_receipt_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("destination retains one pending operation from the native provider");
    if restart {
        provider.restart().await.unwrap();
    } else {
        provider.dispose().await.unwrap();
    }
    let operation_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("retained old-generation operation must be stale");
    let operation_diagnostic = format!("{operation_failure:?}");
    assert!(
        operation_diagnostic.contains("capability/retained-operation")
            && operation_diagnostic.contains("Error::StaleOccurrence")
            && operation_diagnostic.contains("the portable capability occurrence is stale"),
        "old operation retains the exact Core stale identity: {operation_diagnostic}"
    );
    let reference_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("retained old-generation reference must not rebind");
    let reference_diagnostic = format!("{reference_failure:?}");
    assert!(
        reference_diagnostic.contains("capability/retained-reference")
            && reference_diagnostic.contains("Error::StaleOccurrence")
            && reference_diagnostic.contains("the portable capability occurrence is stale"),
        "old reference retains the exact Core stale identity: {reference_diagnostic}"
    );
    let owner_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("retained old-generation owner/reference must not rebind");
    let owner_diagnostic = format!("{owner_failure:?}");
    assert!(
        owner_diagnostic.contains("capability/borrow")
            && owner_diagnostic.contains("StaleOccurrence"),
        "old owner remains tied to the original occurrence: {owner_diagnostic}"
    );

    if restart {
        let replacement_context = capture.0.lock().unwrap().clone().unwrap();
        let replacement_owner = replacement_context
            .issue_native_capability::<GeneratedCapabilityOwner, _, _>(|request| async move {
                Ok(request)
            })
            .unwrap();
        let replacement_borrow = replacement_context
            .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(|request| async move {
                Ok(request)
            })
            .unwrap();
        let replacement_service = replacement_context.try_native::<EchoCarrier>().unwrap();
        let replacement = match PortableCallEnvelope::new(unit_core_packet())
            .attach_transfer(replacement_owner.stage_call_transfer())
        {
            Ok(value) => value,
            Err(_) => panic!("replacement owner transfer must attach"),
        };
        let replacement = match replacement.attach_borrow(replacement_borrow.stage_call_borrow()) {
            Ok(value) => value,
            Err(_) => panic!("replacement borrow must attach"),
        };
        assert!(replacement_service.invoke_call(replacement).await.is_ok());
        root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect("replacement owner starts a new exact-generation operation");
        root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect("replacement operation completes through the new provider occurrence");
        provider.dispose().await.unwrap();
    }

    destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_restart_stales_retained_wasm_stream_halves_without_rebinding() {
    retired_provider_stales_retained_wasm_stream_halves(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_disposal_stales_retained_wasm_stream_halves() {
    retired_provider_stales_retained_wasm_stream_halves(false).await;
}

async fn retired_provider_stales_retained_wasm_stream_halves(restart: bool) {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let flow_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-restart-flow",
            "portable-stream-destination-flow-retain",
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-restart-query",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-stream-restart-source",
            "portable-stream-source-retain",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-stream-restart-origin",
            "portable-stream-origin",
        ))
        .await
        .unwrap();
    let control = root.try_native::<StreamControl>().unwrap();

    if restart {
        origin.restart().await.unwrap();
    } else {
        origin.dispose().await.unwrap();
    }
    let sender_failure = root
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            wasm_text_packet("old-sender"),
            |packet| async move { Ok(packet) },
        )
        .await
        .expect_err("old sender must remain tied to the original provider occurrence");
    let sender_diagnostic = format!("{sender_failure:?}");
    assert!(
        sender_diagnostic.contains("stream/send") && sender_diagnostic.contains("StaleOccurrence"),
        "old sender retains structured stale identity: {sender_diagnostic}"
    );
    let receiver_failure = control
        .invoke(text_packet("old-receiver"))
        .await
        .expect_err("old receiver must not bind to the replacement occurrence");
    assert!(matches!(
        receiver_failure,
        NativePortableCallError::Core(PortableServiceError::Provider(PortableServiceFailure { code, message, .. }))
            if code == "stream/grant" && message.contains("StaleOccurrence")
    ));

    if restart {
        origin.dispose().await.unwrap();
    }
    source.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    flow_destination.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_closes_generated_operation_state() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let operation_control = WasmGenerationControlPort::new();
    let operation_destination = root
        .spawn(wasm_plugin_with_control(
            executor.clone(),
            "portable-interrupt-operation-destination",
            "portable-capability-provider-retain",
            Some(operation_control.clone()),
        ))
        .await
        .unwrap();
    let capture = Arc::new(ForeignContextCapture::default());
    let provider_plugin = ForeignPlugin::new(
        "portable-interrupt-native-provider",
        Arc::new(CaptureExecutor(capture.clone())),
    );
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let provider_context = capture.0.lock().unwrap().clone().unwrap();
    let snapshot_capture = Arc::new(ForeignContextCapture::default());
    let snapshot_plugin = ForeignPlugin::new(
        "portable-interrupt-capability-observer",
        Arc::new(CaptureExecutor(snapshot_capture.clone())),
    );
    let snapshot_input = Plugin::prepare(&snapshot_plugin, ()).unwrap();
    let snapshot_owner = root
        .spawn(PreparedPlugin::from_input(snapshot_plugin, snapshot_input))
        .await
        .unwrap();
    let snapshot_context = snapshot_capture.0.lock().unwrap().clone().unwrap();
    let pending = Arc::new(tokio::sync::Notify::new());
    let owner = provider_context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>({
            let pending = pending.clone();
            move |_request| {
                let pending = pending.clone();
                async move {
                    pending.notified().await;
                    Ok(unit_core_packet())
                }
            }
        })
        .unwrap();
    let borrowed_owner = provider_context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(
            |request| async move { Ok(request) },
        )
        .unwrap();
    let service = provider_context.try_native::<EchoCarrier>().unwrap();
    let owner_transfer = owner.stage_call_transfer();
    let owner_receipt = owner_transfer.completion_receipt();
    let envelope =
        match PortableCallEnvelope::new(unit_core_packet()).attach_transfer(owner_transfer) {
            Ok(value) => value,
            Err(_) => panic!("unique owner transfer must attach"),
        };
    let envelope = match envelope.attach_borrow(borrowed_owner.stage_call_borrow()) {
        Ok(value) => value,
        Err(_) => panic!("unique borrow must attach"),
    };
    assert!(service.invoke_call(envelope).await.is_ok());
    root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
        Routing::Unscoped,
        unit_packet(),
        |packet| async move { Ok(packet) },
    )
    .await
    .expect("the generated destination retains the owner, borrow and operation");
    let operation_wait = tokio::spawn({
        let root = root.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                unit_packet(),
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while observer.resources().futures != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the generated operation await becomes pending");
    let active_operation = snapshot_context.portable_capability_snapshot().unwrap();
    assert_eq!(active_operation.operations, 1);
    assert_eq!(active_operation.resources, 2);
    let mut queued_probe = operation_control
        .arm_actor_invocation_probe()
        .expect("one exact-generation actor probe can be armed");
    let queued_service = snapshot_context.try_native::<EchoCarrier>().unwrap();
    let queued_wait = tokio::spawn({
        async move {
            queued_service
                .invoke_call(PortableCallEnvelope::new(unit_core_packet()))
                .await
        }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        queued_probe.wait_for(|state| *state == WasmActorInvocationObservation::Queued),
    )
    .await
    .expect("the second generated call enters the actor queue")
    .expect("the exact-generation actor probe remains live");
    assert!(!queued_wait.is_finished());
    let mut filled_calls = Vec::new();
    for _ in 0..31 {
        let mut probe = operation_control
            .arm_actor_invocation_probe()
            .expect("the bounded actor probe set admits one queue slot");
        let service = snapshot_context.try_native::<EchoCarrier>().unwrap();
        filled_calls.push(tokio::spawn(async move {
            service
                .invoke_call(PortableCallEnvelope::new(unit_core_packet()))
                .await
        }));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            probe.wait_for(|state| *state == WasmActorInvocationObservation::Queued),
        )
        .await
        .expect("each actor queue slot is filled deterministically")
        .expect("the generation-scoped queue probe remains live");
    }
    let mut blocked_probe = operation_control
        .arm_actor_invocation_probe()
        .expect("one final bounded probe observes the blocked sender");
    let blocked_service = snapshot_context.try_native::<EchoCarrier>().unwrap();
    let blocked_sender = tokio::spawn(async move {
        blocked_service
            .invoke_call(PortableCallEnvelope::new(unit_core_packet()))
            .await
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        blocked_probe.wait_for(|state| *state == WasmActorInvocationObservation::Sending),
    )
    .await
    .expect("the full actor queue leaves the final sender blocked")
    .expect("the blocked sender probe remains live");
    assert_eq!(
        *blocked_probe.borrow(),
        WasmActorInvocationObservation::Sending
    );
    assert!(!blocked_sender.is_finished());
    let lifecycle_harness =
        cordis_wasm_prototype::test_support::lifecycle_harness(&operation_control)
            .expect("the explicit test-support feature exposes one lifecycle harness");
    let drain_lease = lifecycle_harness
        .hold_actor_admission()
        .expect("the test harness holds one real actor admission");
    let interrupt_control = operation_control.current().unwrap();
    let interrupt_caller = tokio::spawn(async move { interrupt_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !lifecycle_harness.hard_interrupt_committed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("hard interrupt commits before caller cancellation");
    assert!(!interrupt_caller.is_finished());
    assert!(
        lifecycle_harness.pending_actor_calls() > 0,
        "caller cancellation happens while actor admission is still pending"
    );
    interrupt_caller.abort();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), interrupt_caller)
            .await
            .expect("cancelling the hard-interrupt waiter cannot hang"),
        Err(error) if error.is_cancelled()
    ));
    let terminal_waiter = operation_control.current().unwrap();
    drop(drain_lease);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            terminal_waiter.hard_interrupt(),
        )
        .await
        .expect("a second waiter observes the shared Core terminal outcome")
    );
    let operation_failure = tokio::time::timeout(std::time::Duration::from_secs(2), operation_wait)
        .await
        .expect("the interrupted operation caller is woken")
        .unwrap()
        .expect_err("hard interruption terminates the pending generated operation");
    let operation_diagnostic = format!("{operation_failure:?}");
    assert!(
        operation_diagnostic.contains("InvocationFailure")
            && operation_diagnostic.contains("wasm trap: interrupt"),
        "operation interruption keeps a structured terminal diagnostic: {operation_diagnostic}"
    );
    let queued_failure = tokio::time::timeout(std::time::Duration::from_secs(2), queued_wait)
        .await
        .expect("the interrupted queued caller is woken")
        .unwrap()
        .expect_err("hard interruption refuses the queued generated call");
    let (queued_error, queued_envelope) = queued_failure.into_parts();
    assert!(queued_envelope.is_none());
    let queued_diagnostic = format!("{queued_error:?}");
    assert!(
        queued_diagnostic.contains("ProviderPanicked")
            && queued_diagnostic.contains("Trap: wasm trap: interrupt"),
        "queued caller keeps the same Wasmtime interrupt: {queued_diagnostic}"
    );
    assert_eq!(
        *queued_probe.borrow(),
        WasmActorInvocationObservation::Queued
    );
    assert_eq!(
        *blocked_probe.borrow(),
        WasmActorInvocationObservation::Sending
    );
    let blocked_failure = tokio::time::timeout(std::time::Duration::from_secs(2), blocked_sender)
        .await
        .expect("hard interruption cancels the blocked actor send")
        .unwrap()
        .expect_err("the blocked sender retains the interrupt");
    let (blocked_error, blocked_envelope) = blocked_failure.into_parts();
    assert!(blocked_envelope.is_none());
    assert!(format!("{blocked_error:?}").contains("Trap: wasm trap: interrupt"));
    for filled in filled_calls {
        let failure = tokio::time::timeout(std::time::Duration::from_secs(2), filled)
            .await
            .expect("hard interruption drains every admitted actor call")
            .unwrap()
            .expect_err("queued generated calls retain the interrupt");
        let (error, envelope) = failure.into_parts();
        assert!(envelope.is_none());
        assert!(matches!(
            error,
            PortableServiceError::ProviderPanicked { .. }
                | PortableServiceError::StaleOccurrence { .. }
        ));
    }
    assert_eq!(
        operation_destination.state(),
        cordis_core::FiberState::Disposed
    );
    assert!(matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            observer.wait_operation_terminal_receipt(0),
        )
        .await
        .expect("hard interruption publishes the operation terminal barrier"),
        Some(Ok(()))
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), owner_receipt.wait())
        .await
        .expect("the transferred owner receipt cannot hang")
        .expect("the transferred owner retires at the same Core barrier");
    assert_eq!(
        snapshot_context.portable_capability_snapshot().unwrap(),
        cordis_core::__internal::PortableCapabilitySnapshot {
            resources: 1,
            ..Default::default()
        }
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), borrowed_owner.release())
        .await
        .expect("borrow-provider owner release cannot hang")
        .unwrap();
    assert_eq!(
        snapshot_context.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    provider.dispose().await.unwrap();
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    snapshot_owner.dispose().await.unwrap();
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_owner_panic_wakes_every_waiter() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let fiber = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-interrupt-owner-panic",
            "portable-capability-provider-retain",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let harness = cordis_wasm_prototype::test_support::lifecycle_harness(&control).unwrap();
    let drain_lease = harness.hold_actor_admission().unwrap();
    harness.arm_owner_panic();
    let first_control = control.current().unwrap();
    let second_control = first_control.clone();
    let first = tokio::spawn(async move { first_control.hard_interrupt().await });
    let second = tokio::spawn(async move { second_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !harness.hard_interrupt_committed() || harness.hard_interrupt_observers() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the Core owner commits and its coalesced waiter registers before drain");
    assert!(harness.pending_actor_calls() > 0);
    drop(drain_lease);

    let mut diagnostics = Vec::new();
    for waiter in [first, second] {
        let failure = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("owner panic wakes every hard-interrupt waiter")
            .expect_err("each waiter re-receives the owner panic");
        assert!(failure.is_panic());
        let payload = failure.into_panic();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&'static str>().copied())
            .unwrap_or("non-string panic")
            .to_owned();
        assert!(message.contains("injected hard-interrupt owner panic"));
        diagnostics.push(message);
    }
    assert!(
        diagnostics
            .iter()
            .any(|message| { message == "injected hard-interrupt owner panic" })
    );
    assert!(diagnostics.iter().any(|message| {
        message == "coalesced caller-driven owner failed: injected hard-interrupt owner panic"
    }));
    assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_owner_panic_reports_after_all_wasm_waiters_cancel() {
    let root = Context::new();
    let reports = Arc::new(BufferExporter::new(8, Level::Debug).unwrap());
    let _report_registration = root.add_exporter(reports.clone()).unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let control = WasmGenerationControlPort::new();
    let fiber = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-interrupt-orphan-panic",
            "portable-capability-provider-retain",
            Some(control.clone()),
        ))
        .await
        .unwrap();
    let harness = cordis_wasm_prototype::test_support::lifecycle_harness(&control).unwrap();
    let drain_lease = harness.hold_actor_admission().unwrap();
    harness.arm_owner_panic();
    let canonical_control = control.current().unwrap();
    let observer_control = canonical_control.clone();
    let canonical = tokio::spawn(async move { canonical_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !harness.hard_interrupt_committed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let coalesced = tokio::spawn(async move { observer_control.hard_interrupt().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while harness.hard_interrupt_observers() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the coalesced Wasm waiter registers before cancellation");
    canonical.abort();
    coalesced.abort();
    assert!(canonical.await.unwrap_err().is_cancelled());
    assert!(coalesced.await.unwrap_err().is_cancelled());
    drop(drain_lease);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !reports.snapshot().iter().any(|record| {
            record
                .text()
                .contains("injected hard-interrupt owner panic")
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Core reports the orphaned real-Wasm owner panic");
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_closes_generated_zero_credit_stream_state() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let healthy = root
        .spawn(PreparedPlugin::from_input(HealthProvider, ()))
        .await
        .unwrap();
    let snapshot_capture = Arc::new(ForeignContextCapture::default());
    let snapshot_plugin = ForeignPlugin::new(
        "portable-interrupt-stream-observer",
        Arc::new(CaptureExecutor(snapshot_capture.clone())),
    );
    let snapshot_input = Plugin::prepare(&snapshot_plugin, ()).unwrap();
    let snapshot_owner = root
        .spawn(PreparedPlugin::from_input(snapshot_plugin, snapshot_input))
        .await
        .unwrap();
    let snapshot_context = snapshot_capture.0.lock().unwrap().clone().unwrap();
    let stream_control = WasmGenerationControlPort::new();
    let flow_destination = root
        .spawn(wasm_plugin_with_control(
            executor.clone(),
            "portable-interrupt-stream-destination",
            "portable-stream-destination-flow",
            Some(stream_control.clone()),
        ))
        .await
        .unwrap();
    let query_destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-interrupt-stream-query",
            "portable-stream-destination-query",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-interrupt-stream-source",
            "portable-stream-source",
        ))
        .await
        .unwrap();
    let origin = root
        .spawn(wasm_plugin(
            executor,
            "portable-interrupt-stream-origin",
            "portable-stream-origin",
        ))
        .await
        .unwrap();
    let blocked_send = tokio::spawn({
        let root = root.clone();
        async move {
            root.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
                Routing::Unscoped,
                unit_packet(),
                |packet| async move { Ok(packet) },
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let snapshot = snapshot_context.portable_capability_snapshot().unwrap();
            if snapshot.waiting_senders == 1 && observer.resources().futures == 1 {
                assert_eq!(snapshot.resources, 1);
                assert_eq!(snapshot.streams, 2);
                assert_eq!(snapshot.stream_items, 0);
                assert_eq!(snapshot.stream_credits, 0);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the generated sender waits at zero credit");
    assert!(!blocked_send.is_finished());
    assert!(observer.resources().resources > 0);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stream_control.current().unwrap().hard_interrupt(),
        )
        .await
        .expect("stream hard interruption reaches the Core terminal barrier")
    );
    let stream_failure = tokio::time::timeout(std::time::Duration::from_secs(2), blocked_send)
        .await
        .expect("the interrupted zero-credit sender is woken")
        .unwrap()
        .expect_err("hard interruption wakes the zero-credit sender");
    let stream_diagnostic = format!("{stream_failure:?}");
    assert!(
        stream_diagnostic.contains("InvocationFailure")
            && stream_diagnostic.contains("wasm trap: interrupt"),
        "stream interruption keeps a structured terminal diagnostic: {stream_diagnostic}"
    );
    assert_eq!(flow_destination.state(), cordis_core::FiberState::Disposed);
    let interrupted_stream = snapshot_context.portable_capability_snapshot().unwrap();
    assert_eq!(interrupted_stream.resources, 1);
    // The interrupted Store owned the flow sender. Only the query Store's
    // stream may remain live after that exact generation retires.
    assert_eq!(interrupted_stream.streams, 1);
    assert_eq!(interrupted_stream.stream_items, 0);
    assert_eq!(interrupted_stream.stream_credits, 0);
    assert_eq!(interrupted_stream.waiting_senders, 0);
    let peer = root
        .try_native::<HealthService>()
        .unwrap()
        .invoke(text_packet("peer"))
        .await
        .unwrap();
    assert_eq!(peer, text_packet("peer"));
    origin.dispose().await.unwrap();
    source.dispose().await.unwrap();
    query_destination.dispose().await.unwrap();
    snapshot_owner.dispose().await.unwrap();
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_drain_keeps_the_owner_accounted_until_blocked_cleanup_finishes() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let source_control = WasmGenerationControlPort::new();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-drain-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let source = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-capability-drain-source",
            "portable-capability-cleanup-spin",
            Some(source_control.clone()),
        ))
        .await
        .unwrap();

    root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .expect("the owner moves into the destination Store");

    let dispose = tokio::spawn(async move { destination.dispose().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observer.resources().futures == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the production cleanup callback becomes blocked");
    assert!(
        observer.resources().resources > 0,
        "the Store resource ledger must remain nonzero while Core cleanup is blocked"
    );
    assert!(
        !observer
            .trace()
            .iter()
            .any(|entry| entry.starts_with("capability-owner-retire:")),
        "the generated owner ledger must remain live until cleanup completes"
    );

    assert!(source_control.current().unwrap().hard_interrupt().await);
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), dispose)
        .await
        .expect("interrupting the cleanup provider unblocks Store drain")
        .unwrap();
    result.expect("hard-interrupted provider teardown is an owned terminal outcome");
    assert!(
        observer
            .trace()
            .iter()
            .any(|entry| entry.starts_with("capability-owner-retire:")),
        "owner retirement must publish after cleanup completion"
    );
    assert_eq!(source.state(), cordis_core::FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_wasm_cleanup_error_reaches_the_core_terminal_receipt() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let source_control = WasmGenerationControlPort::new();
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-cleanup-error-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let terminal_receipt = source_control
        .arm_capability_terminal_receipt(9, 0)
        .expect("one exact generated owner receipt handoff is armed");
    let source = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-capability-cleanup-error-source",
            "portable-capability-cleanup-error",
            Some(source_control),
        ))
        .await
        .unwrap();

    root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .expect("the generated owner moves into the destination Store");

    destination.dispose().await.unwrap();
    let error = terminal_receipt
        .await
        .expect("the armed receipt is handed directly to the test")
        .wait()
        .await
        .expect_err("the generated cleanup returns its domain failure");
    let PortableCapabilityError::Cleanup { failure } = error else {
        panic!("expected the Core cleanup classification, got {error:?}");
    };
    assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
    assert_eq!(
        failure.diagnostic(),
        "capability/cleanup-refused: requested generated cleanup failure"
    );
    assert_eq!(destination.state(), FiberState::Disposed);
    assert_eq!(source.state(), FiberState::Active);

    source.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_wasm_cleanup_trap_reaches_the_core_terminal_receipt() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let source_control = WasmGenerationControlPort::new();
    let stale_generation_receipt = source_control
        .arm_capability_terminal_receipt(9, 0)
        .expect("the old generation exact issuance hook is armed");
    let stale_generation = root
        .spawn(wasm_plugin_with_control(
            executor.clone(),
            "portable-capability-cleanup-trap-stale-hook",
            "noop",
            Some(source_control.clone()),
        ))
        .await
        .unwrap();
    stale_generation.dispose().await.unwrap();
    assert!(
        stale_generation_receipt.await.is_err(),
        "generation teardown closes an unconsumed exact issuance hook"
    );
    let destination = root
        .spawn(wasm_plugin(
            executor.clone(),
            "portable-capability-cleanup-trap-destination",
            "portable-capability-provider",
        ))
        .await
        .unwrap();
    let remaining_cleanup_receipt = source_control
        .arm_capability_terminal_receipt(9, 1)
        .expect("the second exact generated owner receipt handoff is armed");
    let terminal_receipt = source_control
        .arm_capability_terminal_receipt(9, 0)
        .expect("one exact generated owner receipt handoff is armed");
    let source = root
        .spawn(wasm_plugin_with_control(
            executor,
            "portable-capability-cleanup-trap-source",
            "portable-capability-cleanup-trap",
            Some(source_control),
        ))
        .await
        .unwrap();

    root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .expect("the generated owner moves into the destination Store");
    destination.dispose().await.unwrap();

    let error = terminal_receipt
        .await
        .expect("the armed receipt is handed directly to the test")
        .wait()
        .await
        .expect_err("the generated cleanup trap is contained by Core");
    let PortableCapabilityError::Cleanup { failure } = error else {
        panic!("expected the Core cleanup classification, got {error:?}");
    };
    assert_eq!(failure.kind(), EffectFailureKind::Panic);
    assert!(
        failure
            .diagnostic()
            .contains("Wasm portable capability cleanup trapped:")
            && failure
                .diagnostic()
                .contains("wasm `unreachable` instruction executed"),
        "the normalized cleanup panic preserves the Wasmtime trap: {failure}"
    );
    assert_eq!(destination.state(), FiberState::Disposed);

    source
        .wait_state(FiberState::Disposed, std::time::Duration::from_secs(2))
        .await
        .expect("the cleanup trap claims and completes the provider Fiber barrier");
    let remaining_cleanup = remaining_cleanup_receipt
        .await
        .expect("the second exact owner receipt is handed directly to the test")
        .wait()
        .await
        .expect_err("attempt-all reaches the remaining cleanup after the trap");
    let PortableCapabilityError::Cleanup { failure } = remaining_cleanup else {
        panic!("expected the remaining Core cleanup classification, got {remaining_cleanup:?}");
    };
    assert_eq!(failure.kind(), EffectFailureKind::Panic);
    assert!(
        failure
            .diagnostic()
            .contains("cannot enter component instance"),
        "the remaining cleanup preserves its exact poisoned-actor diagnostic: {failure}"
    );
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn refused_same_store_call_restores_the_component_owner() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = root
        .spawn(wasm_plugin(
            executor,
            "portable-capability-self-store",
            "portable-capability-self",
        ))
        .await
        .unwrap();

    for _ in 0..2 {
        let refusal = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            root.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet()),
        )
        .await
        .expect("same-Store refusal must not deadlock");
        let failure = match refusal {
            Err(cordis_core::event::DispatchError::Invocation(failure)) => failure,
            other => panic!("expected exact invocation refusal, got {other:?}"),
        };
        assert!(
            failure
                .diagnostic()
                .contains("ExecutionDomainReentryUnsupported"),
            "the exact Core reentry identity must survive WIT: {failure}"
        );
    }

    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test]
async fn one_store_refuses_self_reentry_instead_of_deadlocking() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(wasm_plugin(
            executor,
            "portable-wasm-self-store",
            "portable-self-invoke",
        )),
    )
    .await
    .expect("same-Store reentry must be refused, not parked forever")
    .unwrap();

    let output = root.try_service::<WasmOutputService>().unwrap();
    assert!(matches!(
        output.0.nodes.first(),
        Some(WasmValueNode::Text(text))
            if text == "execution-domain-reentry-unsupported:cordis.test.generated.echo"
    ));

    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
