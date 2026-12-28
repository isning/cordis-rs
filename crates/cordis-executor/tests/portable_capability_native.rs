//! Native generated proof for Core-owned portable capabilities.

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
                receipt: None, status: None,
            })
        } else {
            let calls = self.calls.clone();
            Ok(cordis_core::service::PortableCallReservation::new(
                move |call| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let (value, owned, borrowed) = call
                        .into_parts()
                        .ok()
                        .expect("test endpoint accepts only owner claims");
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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
    assert!(contexts[1].bind_portable_execution_domain(
        cordis_core::__internal::PortableExecutionDomain::reentrant()
    ));
    assert!(contexts[2].bind_portable_execution_domain(
        cordis_core::__internal::PortableExecutionDomain::reentrant()
    ));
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
    let (value, mut transfers, borrows) = recovery
        .into_parts()
        .ok()
        .expect("recovery has no stream halves");
    assert!(borrows.is_empty());
    assert_eq!(transfers.len(), 1);
    let (transfer_value, owned) = transfers.remove(0).rollback();
    assert_eq!(
        transfer_value,
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
async fn committed_owner_obligation_moves_between_generations_and_never_rebinds() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "first-owner", "second-owner"] {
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
    let (_, first) = match owner.stage_transfer(packet(30)).commit(&contexts[1]) {
        Ok(value) => value,
        Err(_) => panic!("first owner must accept the transfer"),
    };
    assert_eq!(
        first
            .borrow(&contexts[1])
            .unwrap()
            .invoke(31)
            .await
            .unwrap(),
        31
    );

    let (_, second) = match first.stage_transfer(packet(32)).commit(&contexts[2]) {
        Ok(value) => value,
        Err(_) => panic!("second owner must accept the transfer"),
    };
    fibers[1].restart().await.unwrap();
    assert_eq!(
        second
            .borrow(&contexts[2])
            .unwrap()
            .invoke(33)
            .await
            .unwrap(),
        33
    );

    fibers[2].restart().await.unwrap();
    assert!(matches!(
        second.borrow(&contexts[2]),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOwnerGeneration
        ))
    ));
    assert_eq!(
        contexts[0].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    for fiber in fibers {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn stale_provider_wins_over_same_domain_reentry_during_release() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["serialized-provider", "serialized-owner"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let domain = cordis_core::__internal::PortableExecutionDomain::serialized();
    assert!(contexts[0].bind_portable_execution_domain(domain.clone()));
    assert!(contexts[1].bind_portable_execution_domain(domain));
    let calls = Arc::new(AtomicUsize::new(0));
    let endpoint_calls = calls.clone();
    let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
        Arc::new(move |request| {
            let calls = endpoint_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request)
            }
        });
    let owner = contexts[0]
        .issue_portable_capability(Counter::contract(), endpoint)
        .unwrap();
    let transfer = owner.stage_transfer(packet(34));
    let (_, owner) =
        match contexts[1].accept_portable_capability_transfer(transfer, &Counter::contract()) {
            Ok(value) => value,
            Err(_) => panic!("destination must accept the exact transfer"),
        };

    fibers[0].restart().await.unwrap();

    assert!(matches!(
        owner.release().await,
        Err(cordis_core::__internal::PortableCapabilityError::StaleOccurrence)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    fibers[1].dispose().await.unwrap();
    fibers[0].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn generated_adapter_cleanup_uses_the_production_occurrence_seam() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let cleaned = Arc::new(AtomicUsize::new(0));
    let resource_cleaned = cleaned.clone();
    let owned = contexts[0]
        .issue_native_capability_with_cleanup::<Counter, _, _>(
            |value| async move { Ok(value) },
            NativePortableCapabilityCleanup::new(move || async move {
                resource_cleaned.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
        )
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let operation_cleaned = cleaned.clone();
    assert_eq!(
        borrowed
            .invoke_with_cleanup(
                7,
                NativePortableCapabilityCleanup::new(move || async move {
                    operation_cleaned.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }),
            )
            .await
            .unwrap(),
        7
    );
    let stream_cleaned = cleaned.clone();
    let (_sender, receiver) = borrowed
        .open_stream_with_cleanup(
            1,
            NativePortableCapabilityCleanup::new(move || async move {
                stream_cleaned.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }),
        )
        .unwrap();
    receiver.close().await.unwrap();
    owned.release().await.unwrap();
    assert_eq!(cleaned.load(Ordering::SeqCst), 3);
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
}

#[tokio::test]
async fn native_capability_move_future_stream_and_terminal_cleanup_are_core_owned() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let provider_ctx = contexts[0].clone();
    let consumer_ctx = contexts[1].clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();

    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(move |value| {
            callback_calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(value + 1) }
        })
        .unwrap();
    let occurrence = owned.occurrence();
    let envelope = owned.into_envelope(packet(7)).unwrap();
    let (payload, moved) = envelope.take_one().unwrap();
    assert_eq!(payload, packet(7));
    assert_eq!(moved.occurrence(), occurrence);
    let borrowed = moved.borrow(&consumer_ctx).unwrap();
    assert_eq!(borrowed.invoke(41).await.unwrap(), 42);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let (sender, mut receiver) = borrowed.open_stream(1).unwrap();
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        cordis_core::__internal::PortableCapabilitySnapshot {
            resources: 1,
            operations: 0,
            streams: 1,
            stream_items: 0,
            stream_credits: 1,
            waiting_senders: 0,
            waiting_receivers: 0,
        }
    );
    sender.send(1).await.unwrap();
    let after_first_send = consumer_ctx.portable_capability_snapshot().unwrap();
    assert_eq!(after_first_send.stream_items, 1);
    assert_eq!(after_first_send.stream_credits, 0);
    let mut blocked = std::pin::pin!(sender.send(2));
    let send_before_credit = poll_fn(|cx| Poll::Ready(blocked.as_mut().poll(cx))).await;
    assert!(
        send_before_credit.is_pending(),
        "second send must wait for explicit credit"
    );
    assert_eq!(receiver.recv().await.unwrap(), Some(1));
    receiver.grant(1).unwrap();
    assert_eq!(
        consumer_ctx
            .portable_capability_snapshot()
            .unwrap()
            .stream_credits,
        1
    );
    blocked.await.unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(2));
    let drained = consumer_ctx.portable_capability_snapshot().unwrap();
    assert_eq!(drained.stream_items, 0);
    assert_eq!(drained.stream_credits, 0);

    fibers[0].dispose().await.unwrap();
    assert!(matches!(
        borrowed.invoke(1).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        moved.borrow(&consumer_ctx),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOwnerGeneration
        ))
    ));
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn provider_teardown_cancels_and_joins_an_admitted_future() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let provider_ctx = contexts[0].clone();
    let consumer_ctx = contexts[1].clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&consumer_ctx).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(1).await });
    started.acquire().await.unwrap().forget();

    fibers[0].dispose().await.unwrap();
    assert!(matches!(
        invocation.await.unwrap(),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
}

#[tokio::test]
async fn caller_cancellation_retires_its_provider_journal_operation() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let provider_ctx = contexts[0].clone();
    let consumer_ctx = contexts[1].clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&consumer_ctx).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(1).await });
    started.acquire().await.unwrap().forget();
    invocation.abort();
    let _ = invocation.await;

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let snapshot = consumer_ctx.portable_capability_snapshot().unwrap();
        if snapshot.operations == 0 {
            assert_eq!(snapshot.resources, 1);
            break;
        }
        assert!(Instant::now() < deadline, "caller cancellation must drain");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        consumer_ctx
            .portable_capability_snapshot()
            .unwrap()
            .operations,
        0
    );
    fibers[0].dispose().await.unwrap();
    assert_eq!(
        consumer_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
}

#[tokio::test]
async fn caller_cancel_and_provider_teardown_have_one_terminal_winner() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let cleanup_entered = Arc::new(tokio::sync::Notify::new());
    let cleanup_release = Arc::new(tokio::sync::Notify::new());
    let cleanup = NativePortableCapabilityCleanup::new({
        let cleanup_entered = cleanup_entered.clone();
        let cleanup_release = cleanup_release.clone();
        move || async move {
            cleanup_entered.notify_one();
            cleanup_release.notified().await;
            Ok::<_, Infallible>(())
        }
    });
    let operation = borrowed.start_with_cleanup(1, cleanup).await.unwrap();
    let receipt = operation.completion_receipt();
    started.acquire().await.unwrap().forget();

    let provider = fibers.remove(0);
    let disposal = tokio::spawn(async move { provider.dispose().await });
    cleanup_entered.notified().await;
    let mut cancellation = std::pin::pin!(operation.cancel());
    let cancellation_before_cleanup =
        poll_fn(|cx| Poll::Ready(cancellation.as_mut().poll(cx))).await;
    let disposal_before_cleanup = disposal.is_finished();
    cleanup_release.notify_one();
    assert!(cancellation_before_cleanup.is_pending());
    assert!(!disposal_before_cleanup);
    assert!(cancellation.await.is_ok());
    let provider_disposal_joined = disposal.await.unwrap().is_ok();
    assert!(provider_disposal_joined);
    let outcome = receipt.wait_outcome().await.unwrap();
    assert_eq!(outcome.winner, PortableTerminalClaim::ProviderDisposal);
    assert_eq!(outcome.contenders, 2);
    let terminal = contexts[1].portable_capability_snapshot().unwrap();
    assert_eq!(terminal, Default::default());
    fibers.remove(0).dispose().await.unwrap();
    println!(
        "T099_LIFECYCLE={{\"case\":\"terminal-race\",\"winner\":\"provider-dispose\",\"winnerCount\":1,\"contenderCount\":{},\"loser\":\"caller-cancel\",\"loserOutcome\":\"joined-same-barrier\",\"providerDisposalJoined\":{},\"terminalZero\":{}}}",
        outcome.contenders,
        provider_disposal_joined,
        terminal == Default::default(),
    );
}

#[tokio::test]
async fn successful_provider_result_is_retained_as_completed_not_cancellation() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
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
        .issue_native_capability::<Counter, _, _>(|value| async move {
            Ok::<_, PortableServiceFailure>(value + 1)
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let operation = borrowed.start(41).await.unwrap();
    let receipt = operation.completion_receipt();
    let cloned = receipt.clone();
    assert_eq!(operation.await_result().await.unwrap(), 42);
    let first = receipt.wait_outcome().await.unwrap();
    let second = cloned.wait_outcome().await.unwrap();
    assert_eq!(first, second);
    assert_eq!(first.winner, PortableTerminalClaim::Completed);
    assert_eq!(first.contenders, 1);
    fibers.remove(0).dispose().await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
}

#[tokio::test]
async fn provider_restart_stales_the_old_occurrence_without_rebinding() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider_plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let consumer_plugin = ForeignPlugin::new("consumer", Arc::new(Executor(captures.clone())));
    let consumer_input = Plugin::prepare(&consumer_plugin, ()).unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(consumer_plugin, consumer_input))
        .await
        .unwrap();
    let contexts = captures.0.lock().clone();
    let old_provider = contexts[0].clone();
    let consumer_context = contexts[1].clone();
    let old = old_provider
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let old_occurrence = old.occurrence();
    let old_borrow = old.borrow(&consumer_context).unwrap();
    let (old_sender, mut old_receiver) = old_borrow.open_stream(1).unwrap();

    provider.restart().await.unwrap();
    let replacement_provider = captures.0.lock().last().unwrap().clone();
    let replacement = replacement_provider
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value + 1) })
        .unwrap();
    assert_ne!(replacement.occurrence(), old_occurrence);
    assert!(matches!(
        old_borrow.invoke(1).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_sender.send(1).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_receiver.grant(1),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_receiver.recv().await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(matches!(
        old_receiver.close().await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert_eq!(
        replacement
            .borrow(&consumer_context)
            .unwrap()
            .invoke(1)
            .await
            .unwrap(),
        2
    );

    provider.dispose().await.unwrap();
    assert_eq!(
        consumer_context.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    consumer.dispose().await.unwrap();
}

#[tokio::test]
async fn t111_consumer_retirement_refuses_every_retained_stream_operation() {
    for boundary in ["restart", "dispose"] {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let mut fibers = Vec::new();
        for name in ["provider", "consumer"] {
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
        let borrowed = owned.borrow(&contexts[1]).unwrap();
        let (sender, mut receiver) = borrowed.open_stream(1).unwrap();

        if boundary == "restart" {
            fibers[1].restart().await.unwrap();
        } else {
            fibers[1].dispose().await.unwrap();
        }
        let retired = contexts[0].portable_capability_snapshot().unwrap();
        assert_eq!(retired.streams, 0);
        assert_eq!(retired.stream_items, 0);
        assert_eq!(retired.stream_credits, 0);
        assert_eq!(retired.operations, 0);
        assert!(matches!(
            borrowed.invoke(1).await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            receiver.grant(1),
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            sender.send(1).await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            receiver.recv().await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));
        assert!(matches!(
            receiver.close().await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleGeneration
            ))
        ));

        assert_eq!(contexts[0].portable_capability_snapshot().unwrap(), retired);
        owned.release().await.unwrap();
        assert_eq!(
            contexts[0].portable_capability_snapshot().unwrap(),
            Default::default()
        );
        fibers[0].dispose().await.unwrap();
        if boundary == "restart" {
            fibers[1].dispose().await.unwrap();
        }
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        println!("T111 boundary={boundary} stream=stale-generation ledger=empty");
    }
}

#[tokio::test]
async fn explicit_release_retires_the_occurrence_while_provider_stays_active() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let provider_ctx = captures.0.lock()[0].clone();
    let owned = provider_ctx
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    assert_eq!(
        provider_ctx
            .portable_capability_snapshot()
            .unwrap()
            .resources,
        1
    );
    owned.release().await.unwrap();
    assert_eq!(
        provider_ctx.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert_eq!(provider.state(), cordis_core::FiberState::Active);
    provider.dispose().await.unwrap();
}

#[tokio::test]
async fn explicit_release_cancels_and_joins_pending_occurrence_work() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let entered = started.clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(move |_| {
            let entered = entered.clone();
            async move {
                entered.add_permits(1);
                std::future::pending::<Result<u64, PortableServiceFailure>>().await
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(1).await });
    started.acquire().await.unwrap().forget();

    owned.release().await.unwrap();
    assert!(matches!(
        invocation.await.unwrap(),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
}

#[tokio::test]
async fn explicit_stream_close_reclaims_items_and_credit_without_releasing_resource() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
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
    let borrowed = owned.borrow(&contexts[1]).unwrap();
    let (sender, receiver) = borrowed.open_stream(2).unwrap();
    sender.send(1).await.unwrap();
    receiver.close().await.unwrap();
    let snapshot = contexts[1].portable_capability_snapshot().unwrap();
    assert_eq!(snapshot.resources, 1);
    assert_eq!(snapshot.streams, 0);
    assert_eq!(snapshot.stream_items, 0);
    assert_eq!(snapshot.stream_credits, 0);
    assert!(matches!(
        sender.send(2).await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StreamClosed
        ))
    ));

    fibers[0].dispose().await.unwrap();
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[1].dispose().await.unwrap();
}

#[tokio::test]
async fn a_claim_cannot_be_borrowed_into_another_runtime() {
    let first = Context::new();
    let first_captures = Arc::new(Captures::default());
    let provider_plugin =
        ForeignPlugin::new("provider", Arc::new(Executor(first_captures.clone())));
    let provider_input = Plugin::prepare(&provider_plugin, ()).unwrap();
    let provider = first
        .spawn(PreparedPlugin::from_input(provider_plugin, provider_input))
        .await
        .unwrap();
    let owned = first_captures.0.lock()[0]
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();

    let second = Context::new();
    let second_captures = Arc::new(Captures::default());
    let consumer_plugin =
        ForeignPlugin::new("consumer", Arc::new(Executor(second_captures.clone())));
    let consumer_input = Plugin::prepare(&consumer_plugin, ()).unwrap();
    let consumer = second
        .spawn(PreparedPlugin::from_input(consumer_plugin, consumer_input))
        .await
        .unwrap();
    assert!(matches!(
        owned.borrow(&second_captures.0.lock()[0]),
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::ForeignRuntime
        ))
    ));

    provider.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
}

#[tokio::test]
async fn started_operation_await_cancel_drop_and_restart_share_core_terminal_truth() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let endpoint_entered = entered.clone();
    let owned = contexts[0]
        .issue_native_capability::<Counter, _, _>(move |value| {
            let entered = endpoint_entered.clone();
            async move {
                entered.fetch_add(1, Ordering::SeqCst);
                if value == 1 {
                    Ok(value + 1)
                } else {
                    std::future::pending::<Result<u64, PortableServiceFailure>>().await
                }
            }
        })
        .unwrap();
    let borrowed = owned.borrow(&contexts[1]).unwrap();

    assert_eq!(
        borrowed
            .start(1)
            .await
            .unwrap()
            .await_result()
            .await
            .unwrap(),
        2
    );
    let cancelled = borrowed.start(2).await.unwrap();
    while entered.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    cancelled.cancel().await.unwrap();
    let dropped = borrowed.start(3).await.unwrap();
    while entered.load(Ordering::SeqCst) < 3 {
        tokio::task::yield_now().await;
    }
    let dropped_receipt = dropped.completion_receipt();
    drop(dropped);
    dropped_receipt.wait().await.unwrap();
    assert_eq!(
        contexts[1]
            .portable_capability_snapshot()
            .unwrap()
            .operations,
        0
    );

    let interrupted = borrowed.start(4).await.unwrap();
    while entered.load(Ordering::SeqCst) < 4 {
        tokio::task::yield_now().await;
    }
    fibers[0].restart().await.unwrap();
    assert!(matches!(
        interrupted.await_result().await,
        Err(NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::StaleOccurrence
        ))
    ));
    assert!(entered.load(Ordering::SeqCst) >= 4);
    assert_eq!(
        contexts[1].portable_capability_snapshot().unwrap(),
        Default::default()
    );
    fibers[0].dispose().await.unwrap();
    fibers[1].dispose().await.unwrap();
}

#[tokio::test]
async fn generated_envelope_carries_multiple_move_only_claims_outside_the_value_graph() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let context = captures.0.lock()[0].clone();
    let first = context
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let second = context
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let first_id = first.occurrence();
    let second_id = second.occurrence();
    let envelope = first
        .into_envelope(packet(7))
        .unwrap()
        .attach(second)
        .unwrap();
    let (value, claims) = envelope.take_all(2).unwrap();
    assert_eq!(value, packet(7));
    assert_eq!(claims.len(), 2);
    assert_eq!(claims[0].occurrence(), first_id);
    assert_eq!(claims[1].occurrence(), second_id);
    for claim in claims {
        claim.release().await.unwrap();
    }
    assert_eq!(
        context.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    provider.dispose().await.unwrap();
}

#[tokio::test]
async fn generated_envelope_count_failure_returns_every_claim_for_exact_release() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let context = captures.0.lock()[0].clone();
    let first = context
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let second = context
        .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
        .unwrap();
    let ids = [first.occurrence(), second.occurrence()];
    let envelope = first
        .into_envelope(packet(8))
        .unwrap()
        .attach(second)
        .unwrap();
    let failure = match envelope.take_all(1) {
        Ok(_) => panic!("generated count mismatch must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        NativePortableCapabilityError::Core(
            cordis_core::__internal::PortableCapabilityError::MissingOwnedClaim
        )
    ));
    let (_, envelope) = failure.into_parts();
    let (value, claims) = envelope.take_all(2).unwrap();
    assert_eq!(value, packet(8));
    assert_eq!(
        claims
            .iter()
            .map(|claim| claim.occurrence())
            .collect::<Vec<_>>(),
        ids
    );
    for claim in claims {
        claim.release().await.unwrap();
    }
    assert_eq!(
        context.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    provider.dispose().await.unwrap();
}

#[tokio::test]
async fn t111_retained_host_issue_refuses_after_restart_and_disposal() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("t111-host", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let callbacks = Arc::new(AtomicUsize::new(0));
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let expected_manifest = std::fs::read(&manifest).unwrap();
    for dispose in [false, true] {
        let host = captures.0.lock().last().unwrap().clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let attempted = tokio::spawn({
            let callbacks = callbacks.clone();
            let manifest = manifest.clone();
            let expected_manifest = expected_manifest.clone();
            async move {
                ready_tx.send(()).unwrap();
                resume_rx.await.unwrap();
                assert!(matches!(
                    host.issue_native_capability::<Counter, _, _>(move |value| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(value) }
                    }),
                    Err(NativePortableCapabilityError::Core(
                        cordis_core::__internal::PortableCapabilityError::StaleGeneration
                    ))
                ));
                // Retirement affects Cordis-owned handles while ordinary OS reads still work.
                assert_eq!(std::fs::read(manifest).unwrap(), expected_manifest);
            }
        });
        ready_rx.await.unwrap();
        if dispose {
            provider.dispose().await.unwrap();
        } else {
            provider.restart().await.unwrap();
        }
        resume_tx.send(()).unwrap();
        attempted.await.unwrap();
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        let boundary = if dispose { "dispose" } else { "restart" };
        println!("T111 boundary={boundary} host-os=read-succeeded");
        if !dispose {
            let fresh = captures.0.lock().last().unwrap().clone();
            let owned = fresh
                .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value + 1) })
                .unwrap();
            assert_eq!(owned.borrow(&fresh).unwrap().invoke(41).await.unwrap(), 42);
            owned.release().await.unwrap();
            assert_eq!(
                fresh.portable_capability_snapshot().unwrap(),
                Default::default()
            );
        }
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn t111_retained_future_joins_exact_provider_terminal_barrier() {
    for boundary in ["restart", "dispose"] {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let mut fibers = Vec::new();
        for name in ["provider", "consumer"] {
            let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
            let input = Plugin::prepare(&plugin, ()).unwrap();
            fibers.push(
                root.spawn(PreparedPlugin::from_input(plugin, input))
                    .await
                    .unwrap(),
            );
        }
        let contexts = captures.0.lock().clone();
        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let owned = contexts[0]
            .issue_native_capability::<Counter, _, _>({
                let entered = entered.clone();
                let calls = calls.clone();
                move |_| {
                    let entered = entered.clone();
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        entered.add_permits(1);
                        std::future::pending::<Result<u64, PortableServiceFailure>>().await
                    }
                }
            })
            .unwrap();
        let operation = owned.borrow(&contexts[1]).unwrap().start(1).await.unwrap();
        let receipt = operation.completion_receipt();
        entered.acquire().await.unwrap().forget();
        assert_eq!(
            contexts[1]
                .portable_capability_snapshot()
                .unwrap()
                .operations,
            1
        );

        if boundary == "restart" {
            fibers[0].restart().await.unwrap();
        } else {
            fibers[0].dispose().await.unwrap();
        }
        let terminal = receipt.clone().wait_outcome().await.unwrap();
        assert_eq!(terminal.winner, PortableTerminalClaim::ProviderDisposal);
        assert_eq!(terminal.contenders, 1);
        assert!(matches!(
            operation.await_result().await,
            Err(NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::StaleOccurrence
            ))
        ));
        let joined = receipt.wait_outcome().await.unwrap();
        assert_eq!(joined.winner, terminal.winner);
        assert_eq!(joined.contenders, terminal.contenders);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            contexts[1].portable_capability_snapshot().unwrap(),
            Default::default()
        );
        if boundary == "restart" {
            fibers[0].dispose().await.unwrap();
        }
        fibers[1].dispose().await.unwrap();
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        println!(
            "T111 boundary={boundary} future=stale-occurrence winner=provider-disposal contenders=1 ledger=empty"
        );
    }
}
