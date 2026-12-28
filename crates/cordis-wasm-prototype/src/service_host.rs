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
        let allocate = |count: usize| -> Result<Vec<u32>, PortableServiceFailure> {
            (0..count)
                .map(|_| {
                    cordis_core::__internal::fetch_checked_add_one_u32(
                        &self.next_capability_rep,
                        Ordering::SeqCst,
                    )
                    .map(|previous| previous + 1)
                    .ok_or_else(|| PortableServiceFailure {
                        code: "portable/representation-exhausted".into(),
                        message: "Wasm capability representation space exhausted".into(),
                        receipt: None,
                        status: None,
                    })
                })
                .collect()
        };
        let owner_reps = allocate(envelope.transfer_count())?;
        let borrow_reps = allocate(envelope.borrow_count())?;
        let sender_reps = allocate(envelope.stream_sender_count())?;
        let receiver_reps = allocate(envelope.stream_receiver_count())?;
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
                ValueNode::Bytes(value) => Ok(CorePortableValueNode::Bytes(value)),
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
            CorePortableValueNode::Bytes(value) => Ok(ValueNode::Bytes(value)),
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
        let mut occurrences = HashSet::with_capacity(owner_reps.len() + borrow_reps.len());
        if owner_reps
            .iter()
            .any(|rep| !occurrences.insert(self.capability_owners.get(rep).unwrap().occurrence()))
            || borrow_reps.iter().any(|rep| {
                !occurrences.insert(self.capability_references.get(rep).unwrap().occurrence())
            })
        {
            return Ok(CallResult::Refused((
                cordis::plugin::portable_service::Error::AdapterError(
                    "duplicate capability claim in portable call".into(),
                ),
                owners,
                senders,
                receivers,
            )));
        }
        if sender_reps.iter().copied().collect::<HashSet<_>>().len() != sender_reps.len()
            || receiver_reps.iter().copied().collect::<HashSet<_>>().len() != receiver_reps.len()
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
            let transfer = owner.stage_transfer(CoreValuePacket {
                root: 0,
                nodes: vec![CorePortableValueNode::Unit],
            });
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
            Ok(response) => Ok(CallResult::Success(
                portable_response(response)
                    .map_err(cordis::plugin::portable_service::Error::AdapterError)?,
            )),
            Err(failure) => {
                let (error, recovery) = failure.into_recovery();
                let mut recovered = Vec::new();
                let mut recovered_senders = Vec::new();
                let mut recovered_receivers = Vec::new();
                if let Some(recovery) = recovery {
                    let (_, transfers, _, sender_transfers, receiver_transfers) =
                        recovery.into_all_parts();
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
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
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
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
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
        let endpoint = Arc::new(WasmPortableEndpoint {
            actor: self.actor.clone(),
            callback,
            next_capability_rep: self.next_capability_rep.clone(),
        });
        match foreign.provide_portable(service, contract, endpoint) {
            Ok(_publication) => {
                let id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
                self.handles.push(id);
                self.observer.resources.lock().handles += 1;
                Ok(Ok(()))
            }
            Err(error) => Ok(Err(portable_error(error))),
        }
    }
}
