use super::*;

pub(super) fn portable_error(
    error: PortableServiceError,
) -> cordis::plugin::portable_service::Error {
    use cordis::plugin::portable_service::{Error, ProviderFailure};
    match error {
        PortableServiceError::ExecutionDomainUnbound => {
            Error::ExecutionDomainUnbound("portable execution domain is not bound".into())
        }
        PortableServiceError::Unavailable { service } => Error::Unavailable(service.to_string()),
        PortableServiceError::ContractMismatch { service } => {
            Error::ContractMismatch(service.to_string())
        }
        PortableServiceError::StaleGeneration => {
            Error::StaleGeneration("portable Service consumer generation is stale".into())
        }
        PortableServiceError::StaleOccurrence { service } => {
            Error::StaleOccurrence(service.to_string())
        }
        PortableServiceError::InvalidPacket(error) => Error::MalformedPacket(error.to_string()),
        PortableServiceError::Provider(error) => Error::ProviderFailure(ProviderFailure {
            code: error.code,
            message: error.message,
        }),
        PortableServiceError::ProviderPanicked { diagnostic } => {
            Error::ProviderPanicked(diagnostic)
        }
        PortableServiceError::DuplicatePublication { service } => {
            Error::DuplicatePublication(service.to_string())
        }
        PortableServiceError::ExecutionDomainReentryUnsupported { service } => {
            Error::ExecutionDomainReentryUnsupported(service.to_string())
        }
        error => Error::AdapterError(error.to_string()),
    }
}

struct WasmPortableEndpoint {
    actor: Weak<GuestActor>,
    callback: u32,
    next_capability_rep: Arc<AtomicU32>,
}

impl PortableServiceEndpoint for WasmPortableEndpoint {
    fn invoke(&self, request: CoreValuePacket) -> PortableServiceFuture {
        let actor = self.actor.clone();
        let callback = self.callback;
        Box::pin(async move {
            let actor = actor.upgrade().ok_or_else(|| PortableServiceFailure {
                code: "portable/wasm-generation-stale".into(),
                message: "Wasm provider generation is no longer active".into(),
                receipt: None,
                status: None,
            })?;
            let request = portable_response(request).map_err(|message| PortableServiceFailure {
                code: "portable/request-adapter".into(),
                message,
                receipt: None,
                status: None,
            })?;
            match actor.invoke_portable(callback, request).await {
                Ok(response) => Ok(response),
                Err(WasmPortableInvocationError::Provider(error)) => Err(error),
                Err(WasmPortableInvocationError::Runtime(error)) => {
                    panic!("Wasm portable provider failed: {error}")
                }
            }
        })
    }

    fn reserve_call(
        &self,
        envelope: &PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        let exhausted = || PortableServiceFailure {
            code: "portable/representation-exhausted".into(),
            message: "Wasm capability representation space exhausted".into(),
            receipt: None,
            status: None,
        };
        let n_owners = envelope.transfer_count();
        let n_borrows = envelope.borrow_count();
        let n_senders = envelope.stream_sender_count();
        let n_receivers = envelope.stream_receiver_count();
        let total = n_owners
            .checked_add(n_borrows)
            .and_then(|n| n.checked_add(n_senders))
            .and_then(|n| n.checked_add(n_receivers))
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(exhausted)?;
        let mut cursor = if total == 0 {
            0
        } else {
            let mut current = self.next_capability_rep.load(Ordering::Relaxed);
            loop {
                let end = current.checked_add(total).ok_or_else(exhausted)?;
                match self.next_capability_rep.compare_exchange_weak(
                    current,
                    end,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break current,
                    Err(actual) => current = actual,
                }
            }
        };
        let mut take_slice = |count: usize| -> Vec<u32> {
            (0..count)
                .map(|_| {
                    cursor += 1;
                    cursor
                })
                .collect()
        };
        let owner_reps = take_slice(n_owners);
        let borrow_reps = take_slice(n_borrows);
        let sender_reps = take_slice(n_senders);
        let receiver_reps = take_slice(n_receivers);
        let actor = self.actor.clone();
        let callback = self.callback;
        Ok(PortableCallReservation::new(move |call| {
            Box::pin(async move {
                let actor = actor.upgrade().ok_or_else(|| PortableServiceFailure {
                    code: "portable/wasm-generation-stale".into(),
                    message: "Wasm provider generation is no longer active".into(),
                    receipt: None,
                    status: None,
                })?;
                let invocation_id =
                    actor
                        .next_invocation()
                        .map_err(|error| PortableServiceFailure {
                            code: "portable/invocation-exhausted".into(),
                            message: error.to_string(),
                            receipt: None,
                            status: None,
                        })?;
                let sender = actor
                    .sender
                    .lock()
                    .clone()
                    .ok_or_else(|| PortableServiceFailure {
                        code: "portable/wasm-generation-stale".into(),
                        message: "Wasm provider generation is no longer callable".into(),
                        receipt: None,
                        status: None,
                    })?;
                let (reply, receive) = tokio::sync::oneshot::channel();
                let Some(lease) = actor.drain.begin() else {
                    return Err(PortableServiceFailure {
                        code: "portable/wasm-interrupted".into(),
                        message: hard_interrupt_error().to_string(),
                        receipt: None,
                        status: None,
                    });
                };
                actor.observe_invocation(invocation_id, WasmActorInvocationObservation::Sending);
                let command = ActorCommand::InvokePortableCapabilities {
                    lease,
                    invocation_id,
                    callback,
                    call,
                    owner_reps,
                    borrow_reps,
                    sender_reps,
                    receiver_reps,
                    reply,
                };
                tokio::select! {
                    biased;
                    _ = wait_for_interrupt(&actor.interrupted, &actor.interrupt_signal) => {
                        return Err(PortableServiceFailure {
                            code: "portable/wasm-interrupted".into(),
                            message: hard_interrupt_error().to_string(),
                            receipt: None,
                            status: None,
                        });
                    }
                    result = sender.send(command) => {
                        if result.is_err() {
                            return Err(PortableServiceFailure {
                                code: "portable/wasm-generation-stale".into(),
                                message: "Wasm provider actor closed before capability commit".into(),
                                receipt: None,
                                status: None,
                            });
                        }
                    }
                }
                actor.observe_invocation(invocation_id, WasmActorInvocationObservation::Queued);
                match receive.await.map_err(|_| PortableServiceFailure {
                    code: "portable/wasm-generation-stale".into(),
                    message: "Wasm provider actor dropped capability reply".into(),
                    receipt: None,
                    status: None,
                })? {
                    Ok(value) => Ok(value),
                    Err(WasmPortableInvocationError::Provider(error)) => Err(error),
                    Err(WasmPortableInvocationError::Runtime(error)) => {
                        panic!("Wasm portable provider failed: {error}")
                    }
                }
            })
        }))
    }
}

pub(super) fn portable_request(
    packet: ValuePacket,
) -> Result<CoreValuePacket, cordis::plugin::portable_service::Error> {
    portable_packet_request(packet)
        .map_err(cordis::plugin::portable_service::Error::MalformedPacket)
}

pub(super) fn portable_packet_request(packet: ValuePacket) -> Result<CoreValuePacket, String> {
    if !packet.resources.is_empty() {
        return Err("portable packets cannot carry executor-local attachments".into());
    }
    let nodes = packet
        .nodes
        .into_iter()
        .map(|node| -> Result<CorePortableValueNode, String> {
            match node {
                ValueNode::Unit => Ok(CorePortableValueNode::Unit),
                ValueNode::Boolean(value) => Ok(CorePortableValueNode::Boolean(value)),
                ValueNode::Signed(value) => Ok(CorePortableValueNode::Signed(value)),
                ValueNode::Unsigned(value) => Ok(CorePortableValueNode::Unsigned(value)),
                ValueNode::Float64(value) => Ok(CorePortableValueNode::Float64(value)),
                ValueNode::Text(value) => Ok(CorePortableValueNode::Text(value)),
                ValueNode::Bytes(value) => Ok(CorePortableValueNode::Bytes(value.into())),
                ValueNode::Sequence(value) => Ok(CorePortableValueNode::Sequence(value)),
                ValueNode::Fields(value) => Ok(CorePortableValueNode::Fields(value)),
                ValueNode::CaseValue((name, child)) => {
                    Ok(CorePortableValueNode::Variant(name, child))
                }
                ValueNode::Attachment(_) => Err(String::from(
                    "portable packets cannot reference executor-local attachments",
                )),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let packet = CoreValuePacket {
        root: packet.root,
        nodes,
    };
    packet.validate().map_err(|error| error.to_string())?;
    Ok(packet)
}

pub(super) fn portable_response(packet: CoreValuePacket) -> Result<ValuePacket, String> {
    let nodes = packet
        .nodes
        .into_iter()
        .map(|node| match node {
            CorePortableValueNode::Unit => Ok(ValueNode::Unit),
            CorePortableValueNode::Boolean(value) => Ok(ValueNode::Boolean(value)),
            CorePortableValueNode::Signed(value) => Ok(ValueNode::Signed(value)),
            CorePortableValueNode::Unsigned(value) => Ok(ValueNode::Unsigned(value)),
            CorePortableValueNode::Float64(value) => Ok(ValueNode::Float64(value)),
            CorePortableValueNode::Text(value) => Ok(ValueNode::Text(value)),
            CorePortableValueNode::Bytes(value) => Ok(ValueNode::Bytes(value.to_vec())),
            CorePortableValueNode::Sequence(value) => Ok(ValueNode::Sequence(value)),
            CorePortableValueNode::Fields(value) => Ok(ValueNode::Fields(value)),
            CorePortableValueNode::Variant(name, child) => Ok(ValueNode::CaseValue((name, child))),
            _ => Err(String::from(
                "portable Service response uses an unsupported value node",
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ValuePacket {
        root: packet.root,
        nodes,
        resources: Vec::new(),
    })
}

fn has_duplicate_bounded<I, T>(items: I, len: usize) -> bool
where
    I: IntoIterator<Item = T>,
    T: Eq + std::hash::Hash,
{
    if len <= 1 {
        return false;
    }
    if len <= 8 {
        let mut seen: [Option<T>; 8] = std::array::from_fn(|_| None);
        for (used, item) in items.into_iter().enumerate() {
            if seen[..used]
                .iter()
                .flatten()
                .any(|existing| existing == &item)
            {
                return true;
            }
            seen[used] = Some(item);
        }
        return false;
    }
    let mut seen = HashSet::with_capacity(len);
    for item in items {
        if !seen.insert(item) {
            return true;
        }
    }
    false
}

impl cordis::plugin::portable_service::HostServiceReference for HostState {
    async fn invoke(
        &mut self,
        reference: Resource<cordis::plugin::portable_service::ServiceReference>,
        request: ValuePacket,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_service::Error>> {
        let request = match portable_request(request) {
            Ok(request) => request,
            Err(error) => return Ok(Err(error)),
        };
        let reference = self
            .portable_references
            .get(&reference.rep())
            .cloned()
            .ok_or_else(|| host_error("stale portable Service reference"))?;
        let response = match reference.invoke(request).await {
            Ok(response) => response,
            Err(error) => return Ok(Err(portable_error(error))),
        };
        Ok(portable_response(response)
            .map_err(cordis::plugin::portable_service::Error::AdapterError))
    }

    async fn invoke_call(
        &mut self,
        reference: Resource<cordis::plugin::portable_service::ServiceReference>,
        request: ValuePacket,
        owners: Vec<Resource<cordis::plugin::portable_capability::CapabilityOwner>>,
        borrows: Vec<Resource<cordis::plugin::portable_capability::CapabilityReference>>,
        senders: Vec<Resource<cordis::plugin::portable_capability::CapabilityStreamSender>>,
        receivers: Vec<Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>>,
    ) -> wasmtime::Result<cordis::plugin::portable_service::CallResult> {
        use cordis::plugin::portable_service::CallResult;
        let request = match portable_request(request) {
            Ok(request) => request,
            Err(error) => return Ok(CallResult::Refused((error, owners, senders, receivers))),
        };
        let reference = self
            .portable_references
            .get(&reference.rep())
            .cloned()
            .ok_or_else(|| host_error("stale portable Service reference"))?;
        let owner_reps = owners.iter().map(Resource::rep).collect::<Vec<_>>();
        let borrow_reps = borrows.iter().map(Resource::rep).collect::<Vec<_>>();
        let sender_reps = senders.iter().map(Resource::rep).collect::<Vec<_>>();
        let receiver_reps = receivers.iter().map(Resource::rep).collect::<Vec<_>>();
        if owner_reps
            .iter()
            .any(|rep| !self.capability_owners.contains_key(rep))
            || borrow_reps
                .iter()
                .any(|rep| !self.capability_references.contains_key(rep))
            || sender_reps
                .iter()
                .any(|rep| !self.capability_senders.contains_key(rep))
            || receiver_reps
                .iter()
                .any(|rep| !self.capability_receivers.contains_key(rep))
        {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::StaleOccurrence(
                    "stale capability representation".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        let total_claims = owner_reps.len() + borrow_reps.len();
        let claim_occurrences = owner_reps
            .iter()
            .map(|rep| self.capability_owners.get(rep).unwrap().occurrence())
            .chain(
                borrow_reps
                    .iter()
                    .map(|rep| self.capability_references.get(rep).unwrap().occurrence()),
            );
        if has_duplicate_bounded(claim_occurrences, total_claims) {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::AdapterError(
                    "duplicate capability claim in portable call".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        if has_duplicate_bounded(sender_reps.iter().copied(), sender_reps.len())
            || has_duplicate_bounded(receiver_reps.iter().copied(), receiver_reps.len())
        {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::AdapterError(
                    "duplicate stream-half representation in portable call".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        let mut envelope = PortableCallEnvelope::new(request);
        // Borrows are fallible to stage, so validate and attach all of them
        // before consuming any owned Store representation.
        for rep in &borrow_reps {
            let borrow = match self.capability_references.get(rep).unwrap().stage_borrow() {
                Ok(borrow) => borrow,
                Err(error) => {
                    return Ok(CallResult::Refused((
                        portable_error(PortableServiceError::Provider(PortableServiceFailure {
                            code: "portable/capability-borrow".into(),
                            message: error.to_string(),
                            receipt: None,
                            status: None,
                        })),
                        owners,
                        senders,
                        receivers,
                    )));
                }
            };
            envelope = match envelope.attach_borrow(borrow) {
                Ok(envelope) => envelope,
                Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
            };
        }
        for rep in &owner_reps {
            let owner = self.capability_owners.remove(rep).unwrap();
            self.retire_capability_resource();
            let transfer = owner.stage_call_transfer();
            envelope = match envelope.attach_transfer(transfer) {
                Ok(envelope) => envelope,
                Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
            };
        }
        for rep in &sender_reps {
            let sender = self.capability_senders.remove(rep).unwrap();
            self.retire_capability_resource();
            envelope = envelope.attach_stream_sender(sender.stage_transfer());
        }
        for rep in &receiver_reps {
            let receiver = self.capability_receivers.remove(rep).unwrap();
            self.retire_capability_resource();
            envelope = envelope.attach_stream_receiver(receiver.stage_transfer());
        }
        match reference.invoke_call(envelope).await {
            Ok(response) => match portable_response(response) {
                Ok(packet) => Ok(CallResult::Success(packet)),
                Err(message) => Ok(CallResult::Refused((
                    cordis::plugin::portable_service::Error::AdapterError(message),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ))),
            },
            Err(failure) => {
                let (error, recovery) = failure.into_recovery();
                let mut recovered = Vec::new();
                let mut recovered_senders = Vec::new();
                let mut recovered_receivers = Vec::new();
                if let Some(recovery) = recovery {
                    let (_, transfers, _, sender_transfers, receiver_transfers) =
                        recovery.into_parts();
                    for (rep, transfer) in owner_reps.iter().copied().zip(transfers) {
                        let (_, owner) = transfer.rollback();
                        self.capability_owners.insert(rep, owner);
                        self.account_capability_resource();
                        recovered.push(Resource::new_own(rep));
                    }
                    for (rep, transfer) in sender_reps.iter().copied().zip(sender_transfers) {
                        self.capability_senders.insert(rep, transfer.rollback());
                        self.account_capability_resource();
                        recovered_senders.push(Resource::new_own(rep));
                    }
                    for (rep, transfer) in receiver_reps.iter().copied().zip(receiver_transfers) {
                        self.capability_receivers.insert(rep, transfer.rollback());
                        self.account_capability_resource();
                        recovered_receivers.push(Resource::new_own(rep));
                    }
                }
                Ok(CallResult::Refused((
                    portable_error(error),
                    recovered,
                    recovered_senders,
                    recovered_receivers,
                )))
            }
        }
    }

    async fn drop(
        &mut self,
        reference: Resource<cordis::plugin::portable_service::ServiceReference>,
    ) -> wasmtime::Result<()> {
        if self.portable_references.remove(&reference.rep()).is_some() {
            self.retire_resource();
        }
        Ok(())
    }
}

fn core_portable_identity(
    service: String,
    contract: cordis::plugin::portable_service::Contract,
) -> Result<(ServiceName, CorePortableContract), cordis::plugin::portable_service::Error> {
    let digest: [u8; 32] = contract
        .schema_sha256
        .try_into()
        .map_err(|_| cordis::plugin::portable_service::Error::ContractMismatch(service.clone()))?;
    let contract = CorePortableContract::new(
        contract.namespace,
        contract.package_name,
        contract.interface_name,
        contract.exact_version,
        digest,
    )
    .map_err(|_| cordis::plugin::portable_service::Error::ContractMismatch(service.clone()))?;
    Ok((ServiceName::new(service), contract))
}

impl cordis::plugin::portable_service::Host for HostState {
    async fn resolve(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        service: String,
        contract: cordis::plugin::portable_service::Contract,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_service::ServiceReference>,
            cordis::plugin::portable_service::Error,
        >,
    > {
        self.verify_context(&context)?;
        let (service, contract) = match core_portable_identity(service, contract) {
            Ok(identity) => identity,
            Err(error) => return Ok(Err(error)),
        };
        let reference = match self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?
            .try_portable(&service, &contract)
        {
            Ok(reference) => reference,
            Err(error) => return Ok(Err(portable_error(error))),
        };
        self.next_portable_reference = self
            .next_portable_reference
            .checked_add(1)
            .ok_or_else(|| host_error("portable Service reference identity overflow"))?;
        let representation = self.next_portable_reference;
        self.portable_references
            .insert(representation, Arc::new(reference));
        self.account_resource();
        Ok(Ok(Resource::new_own(representation)))
    }

    async fn provide(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        service: String,
        contract: cordis::plugin::portable_service::Contract,
        callback: u32,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_service::Error>> {
        self.verify_context(&context)?;
        let (service, contract) = match core_portable_identity(service, contract) {
            Ok(identity) => identity,
            Err(error) => return Ok(Err(error)),
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        self.ensure_registration_handle_capacity()?;
        let endpoint = Arc::new(WasmPortableEndpoint {
            actor: self.actor.clone(),
            callback,
            next_capability_rep: self.next_capability_rep.clone(),
        });
        match foreign.provide_portable(service, contract, endpoint) {
            Ok(_publication) => {
                self.alloc_registration_handle()?;
                Ok(Ok(()))
            }
            Err(error) => Ok(Err(portable_error(error))),
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::contract_registration_tests::{captured_context, test_host_state};
    use crate::test_harness::{self as harness, cordis_test};
    use cordis_core::Context;

    // 1. Case Schema & Runner
    struct MalformedPacketBoundaryCase {
        name: &'static str,
        packet: fn() -> ValuePacket,
        expect_ok: bool,
    }

    // 2. Functional & Adversarial Malformed Packet Table
    const MALFORMED_PACKET_CASES: &[MalformedPacketBoundaryCase] = &[
        MalformedPacketBoundaryCase {
            name: "valid_case_value_referencing_child_unit",
            packet: || ValuePacket {
                root: 0,
                nodes: vec![ValueNode::CaseValue(("ok".into(), Some(1))), ValueNode::Unit],
                resources: Vec::new(),
            },
            expect_ok: true,
        },
        MalformedPacketBoundaryCase {
            name: "case_value_out_of_bounds_target_rejected",
            packet: || ValuePacket {
                root: 0,
                nodes: vec![ValueNode::CaseValue(("dangling".into(), Some(7)))],
                resources: Vec::new(),
            },
            expect_ok: false,
        },
        MalformedPacketBoundaryCase {
            name: "case_value_self_cycle_rejected",
            packet: || ValuePacket {
                root: 0,
                nodes: vec![ValueNode::CaseValue(("loop".into(), Some(0)))],
                resources: Vec::new(),
            },
            expect_ok: false,
        },
        MalformedPacketBoundaryCase {
            name: "unreachable_case_value_two_node_cycle_rejected",
            packet: || ValuePacket {
                root: 0,
                nodes: vec![
                    ValueNode::Unit,
                    ValueNode::CaseValue(("a".into(), Some(2))),
                    ValueNode::CaseValue(("b".into(), Some(1))),
                ],
                resources: Vec::new(),
            },
            expect_ok: false,
        },
    ];

    #[test]
    fn malformed_packet_boundary_cases_and_bounded_duplicate_checks_hold() {
        for case in MALFORMED_PACKET_CASES {
            let packet = (case.packet)();
            assert_eq!(
                validate_packet(&packet).is_ok(),
                case.expect_ok,
                "validate_packet mismatch on `{}`",
                case.name
            );
            assert_eq!(
                portable_packet_request(packet).is_ok(),
                case.expect_ok,
                "portable_packet_request mismatch on `{}`",
                case.name
            );
        }

        // Stack-inline (<= 8) and heap (> 8) duplicate detection probe.
        assert!(!has_duplicate_bounded(Vec::<u32>::new(), 0));
        assert!(!has_duplicate_bounded([7_u32], 1));
        assert!(!has_duplicate_bounded(1_u32..=8, 8));
        assert!(has_duplicate_bounded([1_u32, 2, 3, 4, 5, 6, 7, 1], 8));
        assert!(!has_duplicate_bounded(1_u32..=12, 12));
        assert!(has_duplicate_bounded(
            (1_u32..=11).chain(std::iter::once(6)),
            12
        ));
    }

    // 3 & 4. Batch reserve_call Zero-Burn Overflow & invoke_call Non-Trapping Refused
    cordis_test! {
        async fn batch_reserve_call_zero_burn_and_invoke_call_duplicate_refusal_hold() {
            let root = Context::new();
            let (provider_fiber, provider) = captured_context(&root).await;
            let (consumer_fiber, consumer) = captured_context(&root).await;
            provider
                .bind_portable_execution_domain(PortableExecutionDomain::serialized())
                .unwrap();
            consumer
                .bind_portable_execution_domain(PortableExecutionDomain::serialized())
                .unwrap();

            let cap_contract = CorePortableContract::new(
                "cordis.test",
                "svc-batch",
                "cap",
                "1.0.0",
                [5; 32],
            )
            .unwrap();
            let cap_ep: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
                Arc::new(|packet| async move { Ok(packet) });
            let owner_a = provider
                .issue_portable_capability(cap_contract.clone(), cap_ep.clone())
                .unwrap();
            let owner_b = provider
                .issue_portable_capability(cap_contract.clone(), cap_ep)
                .unwrap();

            let rep_counter = Arc::new(AtomicU32::new(u32::MAX - 1));
            let endpoint = WasmPortableEndpoint {
                actor: Weak::new(),
                callback: 1,
                next_capability_rep: Arc::clone(&rep_counter),
            };
            let mut two_envelope = PortableCallEnvelope::new(CoreValuePacket {
                root: 0,
                nodes: vec![CorePortableValueNode::Unit],
            });
            let tx_a = owner_a.stage_call_transfer();
            let tx_b = owner_b.stage_call_transfer();
            two_envelope = two_envelope.attach_transfer(tx_a).ok().expect("attach tx_a");
            two_envelope = two_envelope.attach_transfer(tx_b).ok().expect("attach tx_b");

            // Needs 2 reps at u32::MAX - 1 -> overflows u32::MAX and MUST burn 0 reps!
            let err = match endpoint.reserve_call(&two_envelope) {
                Ok(_) => panic!("2-claim batch at u32::MAX - 1 must fail closed"),
                Err(err) => err,
            };
            assert_eq!(err.code, "portable/representation-exhausted");
            assert_eq!(
                rep_counter.load(Ordering::SeqCst),
                u32::MAX - 1,
                "failed batch reservation must not burn partial representation IDs"
            );

            // Duplicate stream-half rep in invoke_call returns structured CallResult::Refused (zero trap).
            let svc_contract = CorePortableContract::new(
                "cordis.test",
                "svc-batch",
                "echo",
                "1.0.0",
                [6; 32],
            )
            .unwrap();
            struct EchoEp;
            impl PortableServiceEndpoint for EchoEp {
                fn invoke(&self, req: CoreValuePacket) -> PortableServiceFuture {
                    Box::pin(async move { Ok(req) })
                }
            }
            let svc_name = ServiceName::new("cordis.test.svc_batch");
            let _pub = provider
                .provide_portable(svc_name.clone(), svc_contract.clone(), Arc::new(EchoEp))
                .unwrap();
            let svc_ref = consumer.try_portable(&svc_name, &svc_contract).unwrap();

            let observer = WasmObserver::default();
            let mut state = test_host_state(consumer.clone(), observer.clone());
            state.portable_references.insert(1, Arc::new(svc_ref));
            state.account_resource();

            let cap_ep2: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
                Arc::new(|packet| async move { Ok(packet) });
            let issued = provider
                .issue_portable_capability(cap_contract.clone(), cap_ep2)
                .unwrap();
            let (_, accepted) = consumer
                .accept_portable_capability_transfer(
                    issued.stage_transfer(CoreValuePacket {
                        root: 0,
                        nodes: vec![CorePortableValueNode::Unit],
                    }),
                    &cap_contract,
                )
                .unwrap_or_else(|f| panic!("{}", f.error()));
            let borrowed = consumer.borrow_portable_capability(&accepted).unwrap();
            let (tx, rx) = borrowed.open_stream(1).unwrap();
            state.capability_senders.insert(10, tx);
            state.capability_receivers.insert(11, rx);
            state.account_resources(2);

            let call_res = cordis::plugin::portable_service::HostServiceReference::invoke_call(
                &mut state,
                Resource::new_borrow(1),
                unit_packet(),
                Vec::new(),
                Vec::new(),
                vec![Resource::new_own(10), Resource::new_own(10)],
                Vec::new(),
            )
            .await
            .expect("duplicate stream-half must return structured Refused, not trap");
            assert!(matches!(
                call_res,
                cordis::plugin::portable_service::CallResult::Refused((
                    cordis::plugin::portable_service::Error::AdapterError(_),
                    _,
                    _,
                    _
                ))
            ));

            // Clean up state resources.
            state.capability_senders.clear();
            for (_, r) in std::mem::take(&mut state.capability_receivers) {
                r.close().await.unwrap();
            }
            state.portable_references.clear();
            state.retire_resources(3);
            accepted.release().await.unwrap();
            drop(two_envelope);
            drop(state);
            assert_eq!(observer.resources(), WasmResourceSnapshot::default());
            consumer_fiber.dispose().await.unwrap();
            provider_fiber.dispose().await.unwrap();
        }
    }
}
