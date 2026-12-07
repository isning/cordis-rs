//! Real native Rust adapter over Core-owned portable Service occurrences.

use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    NativePortableCallError, NativePortableCodecError, NativePortableContextExt,
    NativePortableService, NativePortableServiceRef,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, PartialEq, Eq)]
struct EchoRequest {
    text: String,
    suffix: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
struct EchoResponse {
    text: String,
    bytes: Vec<u8>,
}

struct Echo;

impl NativePortableService for Echo {
    type Request = EchoRequest;
    type Response = EchoResponse;

    fn service_name() -> ServiceName {
        ServiceName::new("cordis.test.generated.echo")
    }

    fn contract() -> PortableContract {
        PortableContract::new("cordis.test", "generated", "echo", "1.0.0", [42; 32]).unwrap()
    }

    fn encode_request(request: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![("text".into(), 1), ("suffix".into(), 2)]),
                PortableValueNode::Text(request.text),
                PortableValueNode::Bytes(request.suffix),
            ],
        })
    }

    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        match packet.nodes.as_slice() {
            [
                PortableValueNode::Fields(fields),
                PortableValueNode::Text(text),
                PortableValueNode::Bytes(suffix),
            ] if packet.root == 0 && fields == &vec![("text".into(), 1), ("suffix".into(), 2)] => {
                Ok(EchoRequest {
                    text: text.clone(),
                    suffix: suffix.clone(),
                })
            }
            _ => Err(codec_error("request-shape", "echo request shape mismatch")),
        }
    }

    fn encode_response(response: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![("text".into(), 1), ("bytes".into(), 2)]),
                PortableValueNode::Text(response.text),
                PortableValueNode::Bytes(response.bytes),
            ],
        })
    }

    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        match packet.nodes.as_slice() {
            [
                PortableValueNode::Fields(fields),
                PortableValueNode::Text(text),
                PortableValueNode::Bytes(bytes),
            ] if packet.root == 0 && fields == &vec![("text".into(), 1), ("bytes".into(), 2)] => {
                Ok(EchoResponse {
                    text: text.clone(),
                    bytes: bytes.clone(),
                })
            }
            _ => Err(codec_error(
                "response-shape",
                "echo response shape mismatch",
            )),
        }
    }
}

struct WrongContract;

impl NativePortableService for WrongContract {
    type Request = EchoRequest;
    type Response = EchoResponse;
    fn service_name() -> ServiceName {
        Echo::service_name()
    }
    fn contract() -> PortableContract {
        PortableContract::new("cordis.test", "generated", "echo", "1.0.0", [43; 32]).unwrap()
    }
    fn encode_request(request: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Echo::encode_request(request)
    }
    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        Echo::decode_request(packet)
    }
    fn encode_response(response: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Echo::encode_response(response)
    }
    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        Echo::decode_response(packet)
    }
}

struct MalformedRequest;

impl NativePortableService for MalformedRequest {
    type Request = ();
    type Response = EchoResponse;
    fn service_name() -> ServiceName {
        Echo::service_name()
    }
    fn contract() -> PortableContract {
        Echo::contract()
    }
    fn encode_request((): Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        })
    }
    fn decode_request(_: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        unreachable!("only the provider binding decodes requests")
    }
    fn encode_response(_: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        unreachable!("the malformed client never provides the Service")
    }
    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        Echo::decode_response(packet)
    }
}

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

struct NativeProvider {
    calls: Arc<AtomicUsize>,
}

impl Plugin for NativeProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let calls = self.calls.clone();
        let _publication = context.provide_native::<Echo, _, _>(move |request| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(EchoResponse {
                    text: format!("{}!", request.text),
                    bytes: request.suffix.into_iter().rev().collect(),
                })
            }
        })?;
        Ok(())
    }
}

struct NativeConsumer {
    client: Arc<Mutex<Option<NativePortableServiceRef<Echo>>>>,
}

impl Plugin for NativeConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        self.client.lock().replace(context.try_native::<Echo>()?);
        Ok(())
    }
}

#[tokio::test]
async fn native_plugins_use_the_exact_core_portable_occurrence() {
    let root = Context::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = NativeProvider {
        calls: calls.clone(),
    };
    Plugin::prepare(&provider, ()).unwrap();
    let provider_fiber = root
        .spawn(PreparedPlugin::from_input(provider, ()))
        .await
        .unwrap();

    let captured = Arc::new(Mutex::new(None));
    let consumer = NativeConsumer {
        client: captured.clone(),
    };
    Plugin::prepare(&consumer, ()).unwrap();
    let consumer_fiber = root
        .spawn(PreparedPlugin::from_input(consumer, ()))
        .await
        .unwrap();
    let client = captured.lock().take().unwrap();

    let response = client
        .invoke(EchoRequest {
            text: "native".into(),
            suffix: vec![1, 2, 3],
        })
        .await
        .unwrap();
    assert_eq!(
        response,
        EchoResponse {
            text: "native!".into(),
            bytes: vec![3, 2, 1]
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    assert!(matches!(
        root.try_native::<WrongContract>(),
        Err(PortableServiceError::ContractMismatch { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let malformed = root.try_native::<MalformedRequest>().unwrap();
    assert!(matches!(
        malformed.invoke(()).await,
        Err(NativePortableCallError::Core(PortableServiceError::Provider(
            PortableServiceFailure { ref code, .. }
        ))) if code == "request-shape"
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "generated decoding precedes native handler work"
    );

    provider_fiber.dispose().await.unwrap();
    assert!(matches!(
        client
            .invoke(EchoRequest {
                text: "stale".into(),
                suffix: Vec::new()
            })
            .await,
        Err(NativePortableCallError::Core(
            PortableServiceError::StaleOccurrence { .. }
        ))
    ));
    consumer_fiber.dispose().await.unwrap();
}
