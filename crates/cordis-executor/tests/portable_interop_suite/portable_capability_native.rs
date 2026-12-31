//! Native generated proof for Core-owned portable capabilities.

use crate::harness;
use cordis_core::__internal::PortableTerminalClaim;
use cordis_core::service::{
    PortableContract, PortableServiceFailure, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, NativePortableAdmittedCall,
    NativePortableCallService, NativePortableCapability, NativePortableCapabilityCleanup,
    NativePortableCapabilityContextExt, NativePortableCapabilityError, NativePortableContextExt,
    NativePortableService, PluginExecutor,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

struct RejectOnceEndpoint {
    admissions: AtomicUsize,
    calls: Arc<AtomicUsize>,
}

impl cordis_core::service::PortableServiceEndpoint for RejectOnceEndpoint {
    fn invoke(&self, request: ValuePacket) -> cordis_core::service::PortableServiceFuture {
        Box::pin(async move { Ok(request) })
    }

    fn reserve_call(
        &self,
        envelope: &cordis_core::__internal::PortableCallEnvelope,
    ) -> Result<cordis_core::service::PortableCallReservation, PortableServiceFailure> {
        assert_eq!(envelope.transfer_count(), 1);
        if self.admissions.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(PortableServiceFailure {
                code: "destination-refused".into(),
                message: "retry".into(),
                receipt: None,
                status: None,
            })
        } else {
            let calls = self.calls.clone();
            Ok(cordis_core::service::PortableCallReservation::new(
                move |call| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let (value, owned, borrowed, senders, receivers) = call.into_parts();
                    assert!(senders.is_empty() && receivers.is_empty());
                    assert_eq!(owned.len(), 1);
                    assert!(borrowed.is_empty());
                    Box::pin(async move { Ok(value) })
                },
            ))
        }
    }
}

struct Counter;

struct CapabilityCarrier;
struct GeneratedStreamCarrier;

impl NativePortableService for CapabilityCarrier {
    type Request = u64;
    type Response = u64;

    fn service_name() -> ServiceName {
        ServiceName::new("cordis.test.capability-carrier")
    }
    fn contract() -> PortableContract {
        PortableContract::new(
            "cordis.test",
            "service",
            "capability-carrier",
            "1.0.0",
            [91; 32],
        )
        .unwrap()
    }
    fn encode_request(
        value: u64,
    ) -> Result<ValuePacket, cordis_executor::NativePortableCodecError> {
        Ok(packet(value))
    }
    fn decode_request(
        packet: ValuePacket,
    ) -> Result<u64, cordis_executor::NativePortableCodecError> {
        match packet.nodes.as_slice() {
            [PortableValueNode::Unsigned(value)] if packet.root == 0 => Ok(*value),
            _ => Err(cordis_executor::NativePortableCodecError {
                code: "request".into(),
                message: "shape".into(),
            }),
        }
    }
    fn encode_response(
        value: u64,
    ) -> Result<ValuePacket, cordis_executor::NativePortableCodecError> {
        Ok(packet(value))
    }
    fn decode_response(
        packet: ValuePacket,
    ) -> Result<u64, cordis_executor::NativePortableCodecError> {
        Self::decode_request(packet)
    }
}

impl NativePortableCallService for CapabilityCarrier {
    fn transfer_contracts() -> Vec<PortableContract> {
        vec![Counter::contract()]
    }
    fn borrow_contracts() -> Vec<PortableContract> {
        vec![Counter::contract()]
    }
}

impl NativePortableService for GeneratedStreamCarrier {
    type Request = u64;
    type Response = u64;

    fn service_name() -> ServiceName {
        ServiceName::new("cordis.test.generated-stream-carrier")
    }
    fn contract() -> PortableContract {
        PortableContract::new(
            "cordis.test",
            "service",
            "generated-stream-carrier",
            "1.0.0",
            [92; 32],
        )
        .unwrap()
    }
    fn encode_request(
        value: u64,
    ) -> Result<ValuePacket, cordis_executor::NativePortableCodecError> {
        CapabilityCarrier::encode_request(value)
    }
    fn decode_request(
        packet: ValuePacket,
    ) -> Result<u64, cordis_executor::NativePortableCodecError> {
        CapabilityCarrier::decode_request(packet)
    }
    fn encode_response(
        value: u64,
    ) -> Result<ValuePacket, cordis_executor::NativePortableCodecError> {
        CapabilityCarrier::encode_response(value)
    }
    fn decode_response(
        packet: ValuePacket,
    ) -> Result<u64, cordis_executor::NativePortableCodecError> {
        CapabilityCarrier::decode_response(packet)
    }
}

impl NativePortableCallService for GeneratedStreamCarrier {
    fn transfer_contracts() -> Vec<PortableContract> {
        vec![]
    }
    fn borrow_contracts() -> Vec<PortableContract> {
        vec![]
    }
    fn stream_sender_count() -> usize {
        1
    }
}

impl NativePortableCapability for Counter {
    type Request = u64;
    type Response = u64;
    type StreamItem = u64;

    fn contract() -> PortableContract {
        PortableContract::new("cordis.test", "capability", "counter", "1.0.0", [81; 32]).unwrap()
    }

    fn encode_request(value: u64) -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unsigned(value)],
        }
    }

    fn decode_request(packet: ValuePacket) -> Result<u64, NativePortableCapabilityError> {
        match packet.nodes.as_slice() {
            [PortableValueNode::Unsigned(value)] if packet.root == 0 => Ok(*value),
            _ => Err(NativePortableCapabilityError::Codec("request".into())),
        }
    }

    fn encode_response(value: u64) -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unsigned(value)],
        }
    }

    fn decode_response(packet: ValuePacket) -> Result<u64, NativePortableCapabilityError> {
        Self::decode_request(packet)
    }

    fn encode_stream_item(value: u64) -> ValuePacket {
        Self::encode_request(value)
    }

    fn decode_stream_item(packet: ValuePacket) -> Result<u64, NativePortableCapabilityError> {
        Self::decode_request(packet)
    }
}

#[derive(Default)]
struct Captures(Mutex<Vec<ForeignContext>>);
struct Executor(Arc<Captures>);
struct Instance(Arc<Captures>);

impl PluginExecutor for Executor {
    type Config = ();
    type Definition = ();
    type Instance = Instance;
    type Error = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Instance, Infallible>> {
        let captures = self.0.clone();
        Box::pin(async move { Ok(Instance(captures)) })
    }
}

impl ForeignInstance for Instance {
    type Error = Infallible;
    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        self.0.0.lock().push(context);
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

fn packet(value: u64) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unsigned(value)],
    }
}

harness::cordis_test! {
async fn generated_native_call_admits_one_declared_stream_sender_half() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["stream-owner", "stream-destination", "stream-source"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let owner = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let reference = owner.borrow(&contexts[2]).unwrap();
    let (sender, mut receiver) = reference.open_stream(0).unwrap();
    let admitted = Arc::new(Mutex::new(None));
    let capture = admitted.clone();
    let _publication = contexts[1]
        .provide_native_call::<GeneratedStreamCarrier, _, _>(move |mut call| {
            let capture = capture.clone();
            async move {
                assert!(call.owned.is_empty() && call.borrowed.is_empty());
                assert!(call.receivers.is_empty());
                *capture.lock() = call.senders.pop();
                Ok(call.request)
            }
        })
        .unwrap();
    let service = contexts[2].try_native::<GeneratedStreamCarrier>().unwrap();
    let envelope = cordis_core::__internal::PortableCallEnvelope::new(packet(7))
        .attach_stream_sender(sender.stage_call_transfer());
    let response = match service.invoke_call(envelope).await {
        Ok(response) => response,
        Err(_) => panic!("declared stream sender must be admitted"),
    };
    assert_eq!(response, 7);
    let sender = admitted.lock().take().unwrap();
    let sending = tokio::spawn(async move { sender.send(packet(9)).await });
    while contexts[2]
        .portable_capability_snapshot()
        .unwrap()
        .waiting_senders
        != 1
    {
        tokio::task::yield_now().await;
    }
    receiver.grant(1).unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(9));
    sending.await.unwrap().unwrap();
    receiver.close().await.unwrap();
    owner.release().await.unwrap();
    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn generated_native_service_atomically_admits_transfer_and_borrow_claims() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["capability-provider", "service-provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let transferred = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let borrowed = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let transferred_id = transferred.occurrence();
    let borrowed_id = borrowed.occurrence();
    let observed = Arc::new(Mutex::new(None));
    let capture = observed.clone();
    let _publication = contexts[1]
        .provide_native_call::<CapabilityCarrier, _, _>(
            move |call: NativePortableAdmittedCall<CapabilityCarrier>| {
                let capture = capture.clone();
                async move {
                    assert_eq!(call.owned.len(), 1);
                    assert_eq!(call.borrowed.len(), 1);
                    *capture.lock() =
                        Some((call.owned[0].occurrence(), call.borrowed[0].occurrence()));
                    Ok(call.request)
                }
            },
        )
        .unwrap();
    let service = contexts[2].try_native::<CapabilityCarrier>().unwrap();
    let envelope = match cordis_core::__internal::PortableCallEnvelope::new(packet(41))
        .attach_transfer(transferred.stage_call_transfer())
    {
        Ok(envelope) => envelope,
        Err(_) => panic!("unique transfer must attach"),
    };
    let envelope = match envelope.attach_borrow(borrowed.stage_call_borrow()) {
        Ok(envelope) => envelope,
        Err(_) => panic!("unique borrow must attach"),
    };
    assert_eq!(
        match service.invoke_call(envelope).await {
            Ok(value) => value,
            Err(_) => panic!("valid generated call must succeed"),
        },
        41
    );
    assert_eq!(*observed.lock(), Some((transferred_id, borrowed_id)));

    borrowed.release().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn destination_refusal_returns_intact_envelope_for_retry() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["capability-provider", "service-provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let occurrence = owned.occurrence();
    let name = ServiceName::new("cordis.test.reject-once");
    let contract =
        PortableContract::new("cordis.test", "service", "reject-once", "1.0.0", [92; 32]).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    assert!(
        contexts[1]
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant()
            )
            .is_ok()
    );
    assert!(
        contexts[2]
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant()
            )
            .is_ok()
    );
    let _publication = contexts[1]
        .provide_portable(
            name.clone(),
            contract.clone(),
            Arc::new(RejectOnceEndpoint {
                admissions: AtomicUsize::new(0),
                calls: calls.clone(),
            }),
        )
        .unwrap();
    let service = contexts[2].try_portable(&name, &contract).unwrap();
    let envelope = match cordis_core::__internal::PortableCallEnvelope::new(packet(7))
        .attach_transfer(owned.stage_call_transfer())
    {
        Ok(envelope) => envelope,
        Err(_) => panic!("unique transfer must attach"),
    };
    let failure = match service.invoke_call(envelope).await {
        Ok(_) => panic!("first destination reservation must refuse"),
        Err(failure) => failure,
    };
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let (error, recovery) = failure.into_recovery();
    assert!(matches!(
        error,
        cordis_core::service::PortableServiceError::Provider(PortableServiceFailure { code, .. })
            if code == "destination-refused"
    ));
    let recovery = recovery.expect("pre-commit refusal returns typed recovery authority");
    let (value, mut transfers, borrows, senders, receivers) = recovery.into_parts();
    assert!(senders.is_empty() && receivers.is_empty());
    assert!(borrows.is_empty());
    assert_eq!(transfers.len(), 1);
    let (transfer_value, owned) = transfers.remove(0).rollback();
    assert_eq!(
        transfer_value,
        ValuePacket {
            root: 0,
            nodes: Vec::new(),
        }
    );
    assert_eq!(owned.occurrence(), occurrence);
    assert_eq!(
        contexts[2]
            .borrow_portable_capability(&owned)
            .unwrap()
            .invoke(packet(8))
            .await
            .unwrap(),
        packet(8)
    );
    let recovered = match cordis_core::__internal::PortableCallEnvelope::new(value)
        .attach_transfer(owned.stage_transfer(transfer_value))
    {
        Ok(envelope) => envelope,
        Err(_) => panic!("rolled-back owner must attach for retry"),
    };
    let response = match service.invoke_call(recovered).await {
        Ok(response) => response,
        Err(_) => panic!("the intact recovered envelope must retry"),
    };
    assert_eq!(response, packet(7));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    fibers.remove(0).dispose().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn staged_transfer_rolls_back_a_refused_destination_without_cloning_authority() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "refused-destination", "accepted-destination"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let occurrence = owned.occurrence();

    fibers[1].restart().await.unwrap();
    let failure = match owned.stage_transfer(packet(9)).commit(&contexts[1]) {
        Ok(_) => panic!("a closed destination generation must refuse transfer"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleDestinationGeneration
        )
    ));
    let (value, recovered) = failure.into_parts().1.rollback();
    assert_eq!(value, packet(9));
    assert_eq!(recovered.occurrence(), occurrence);

    let (value, accepted) = match recovered.stage_transfer(packet(10)).commit(&contexts[2]) {
        Ok(accepted) => accepted,
        Err(_) => panic!("a live destination generation must accept transfer"),
    };
    assert_eq!(value, packet(10));
    assert_eq!(accepted.occurrence(), occurrence);
    assert_eq!(
        accepted
            .borrow(&contexts[2])
            .unwrap()
            .invoke(12)
            .await
            .unwrap(),
        12
    );

    accepted.release().await.unwrap();
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
    fibers[2].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn staged_transfer_refuses_a_foreign_runtime_and_restores_the_source_owner() {
    let source_root = Context::new();
    let source_captures = Arc::new(Captures::default());
    let source_plugin = ForeignPlugin::new("provider", Arc::new(Executor(source_captures.clone())));
    let source_input = Plugin::prepare(&source_plugin, ()).unwrap();
    let source_fiber = source_root
        .spawn(PreparedPlugin::from_input(source_plugin, source_input))
        .await
        .unwrap();

    let destination_root = Context::new();
    let destination_captures = Arc::new(Captures::default());
    let destination_plugin = ForeignPlugin::new(
        "foreign-destination",
        Arc::new(Executor(destination_captures.clone())),
    );
    let destination_input = Plugin::prepare(&destination_plugin, ()).unwrap();
    let destination_fiber = destination_root
        .spawn(PreparedPlugin::from_input(
            destination_plugin,
            destination_input,
        ))
        .await
        .unwrap();

    let source = source_captures.0.lock()[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let occurrence = source.occurrence();
    let destination = destination_captures.0.lock()[0].clone();
    let failure = match source.stage_transfer(packet(17)).commit(&destination) {
        Ok(_) => panic!("a destination in another Runtime must refuse transfer"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::ForeignRuntime
        )
    ));
    let (value, source) = failure.into_parts().1.rollback();
    assert_eq!(value, packet(17));
    assert_eq!(source.occurrence(), occurrence);

    source.release().await.unwrap();
    source_fiber.dispose().await.unwrap();
    destination_fiber.dispose().await.unwrap();
    assert_eq!(source_root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(destination_root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn abandoned_stage_and_source_restart_retire_the_exact_occurrence() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("source", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let source = captures.0.lock()[0].clone();

    let abandoned = source
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap()
        .stage_transfer(packet(21));
    let abandoned_receipt = abandoned.completion_receipt();
    drop(abandoned);
    abandoned_receipt.wait().await.unwrap();
    assert_eq!(
        source.portable_capability_snapshot().unwrap(),
        Default::default()
    );

    let staged = source
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap()
        .stage_transfer(packet(22));
    fiber.restart().await.unwrap();
    let replacement = captures.0.lock()[1].clone();
    let failure = match staged.commit(&replacement) {
        Ok(_) => panic!("a transfer cannot outlive its source owner generation"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOwnerGeneration
        )
    ));
    drop(failure);
    assert_eq!(
        replacement.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fiber.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}


#[path = "portable_capability_native_parts/generated_envelope_claims.rs"]
mod generated_envelope_claims;
#[path = "portable_capability_native_parts/part_02.rs"]
mod part_02;
#[path = "portable_capability_native_parts/part_03.rs"]
mod part_03;
