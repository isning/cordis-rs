use super::*;

impl cordis::plugin::portable_capability::Host for HostState {
    async fn issue(
        &mut self,
        ctx: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_capability::Contract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_capability::CapabilityOwner>,
            cordis::plugin::portable_capability::Error,
        >,
    > {
        self.verify_context(&ctx)?;
        let contract = match capability_contract(contract) {
            Ok(value) => value,
            Err(error) => return Ok(Err(error)),
        };
        let Some(foreign) = self.foreign.as_ref() else {
            return Err(host_error("host context unavailable"));
        };
        let current_issuance = self
            .capability_issuances
            .get(&callback)
            .copied()
            .unwrap_or(0);
        let next_issuance = current_issuance
            .checked_add(1)
            .ok_or_else(|| host_error("capability issuance identity exhausted"))?;
        let rep = self.allocate_capability_rep()?;
        let endpoint_actor = self.actor.clone();
        let endpoint: Arc<dyn cordis_core::__internal::PortableCapabilityEndpoint> =
            Arc::new(move |request: CoreValuePacket| {
                let actor = endpoint_actor.clone();
                async move {
                    let actor = actor.upgrade().ok_or_else(|| PortableServiceFailure {
                        code: "portable/wasm-generation-stale".into(),
                        message: "Wasm provider generation is no longer active".into(),
                        receipt: None,
                        status: None,
                    })?;
                    let request =
                        portable_response(request).map_err(|message| PortableServiceFailure {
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
                }
            });
        let cleanup_actor = self.actor.clone();
        let cleanup_lifecycle = foreign.clone();
        let cleanup = PortableCapabilityCleanup::new(move || async move {
            let actor = cleanup_actor
                .upgrade()
                .ok_or_else(|| std::io::Error::other("Wasm capability cleanup actor is stale"))?;
            let outcome = actor
                .invoke_portable(
                    callback,
                    ValuePacket {
                        root: 0,
                        nodes: vec![ValueNode::Unit],
                        resources: vec![],
                    },
                )
                .await;
            match outcome {
                Ok(_) => {}
                Err(WasmPortableInvocationError::Provider(error)) => {
                    return Err(std::io::Error::other(format!(
                        "{}: {}",
                        error.code, error.message
                    )));
                }
                Err(WasmPortableInvocationError::Runtime(error)) => {
                    cleanup_lifecycle.request_dispose();
                    panic!("Wasm portable capability cleanup trapped: {error}");
                }
            }
            Ok::<(), std::io::Error>(())
        });
        let owner =
            match foreign.issue_portable_capability_with_cleanup(contract, endpoint, cleanup) {
                Ok(value) => value,
                Err(error) => return Ok(Err(capability_error(error))),
            };
        self.capability_issuances.insert(callback, next_issuance);
        if let Some(sender) = self.control.as_ref().and_then(|control| {
            control.take_capability_terminal_receipt(self.generation_id, callback, current_issuance)
        }) {
            let _ = sender.send(owner.completion_receipt());
        }
        self.capability_owners.insert(rep, owner);
        self.account_capability_resource();
        Ok(Ok(Resource::new_own(rep)))
    }
}
impl cordis::plugin::portable_capability::HostCapabilityOwner for HostState {
    async fn borrow_reference(
        &mut self,
        owner: Resource<cordis::plugin::portable_capability::CapabilityOwner>,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_capability::CapabilityReference>,
            cordis::plugin::portable_capability::Error,
        >,
    > {
        let Some(owner) = self.capability_owners.get(&owner.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale owner representation".into(),
                ),
            ));
        };
        let Some(foreign) = self.foreign.as_ref() else {
            return Err(host_error("host context unavailable"));
        };
        let reference = match foreign.borrow_portable_capability(owner) {
            Ok(value) => value,
            Err(error) => return Ok(Err(capability_error(error))),
        };
        let rep = self.allocate_capability_rep()?;
        self.capability_references.insert(rep, reference);
        self.account_capability_resource();
        Ok(Ok(Resource::new_own(rep)))
    }
    async fn release(
        &mut self,
        owner: Resource<cordis::plugin::portable_capability::CapabilityOwner>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        if !self.capability_owners.contains_key(&owner.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale owner representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let owner = self.capability_owners.remove(&owner.rep()).unwrap();
        let result = self.begin_capability_terminal(terminal, "owner", owner.release());
        let result = self
            .finish_capability_terminal(result)
            .await?
            .map_err(capability_error);
        Ok(result)
    }
    async fn drop(
        &mut self,
        owner: Resource<cordis::plugin::portable_capability::CapabilityOwner>,
    ) -> wasmtime::Result<()> {
        if self.capability_owners.contains_key(&owner.rep()) {
            let terminal = self.reserve_capability_terminal()?;
            let owner = self.capability_owners.remove(&owner.rep()).unwrap();
            let result = self.begin_capability_terminal(terminal, "owner", owner.release());
            let _ = self.finish_capability_terminal(result).await?;
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityReference for HostState {
    async fn start(
        &mut self,
        reference: Resource<cordis::plugin::portable_capability::CapabilityReference>,
        request: ValuePacket,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_capability::CapabilityOperation>,
            cordis::plugin::portable_capability::Error,
        >,
    > {
        let request = match portable_packet_request(request) {
            Ok(value) => value,
            Err(error) => {
                return Ok(Err(
                    cordis::plugin::portable_capability::Error::MalformedPacket(error),
                ));
            }
        };
        let Some(reference) = self.capability_references.get(&reference.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale reference representation".into(),
                ),
            ));
        };
        let rep = self.allocate_capability_rep()?;
        let operation = match reference.start(request).await {
            Ok(value) => value,
            Err(error) => return Ok(Err(capability_error(error))),
        };
        *self.observer.operation_terminal_receipt.lock() = Some(operation.completion_receipt());
        self.capability_operations.insert(rep, operation);
        self.account_capability_resource();
        Ok(Ok(Resource::new_own(rep)))
    }
    async fn open_stream(
        &mut self,
        reference: Resource<cordis::plugin::portable_capability::CapabilityReference>,
        initial_credit: u32,
    ) -> wasmtime::Result<
        Result<
            (
                Resource<cordis::plugin::portable_capability::CapabilityStreamSender>,
                Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
            ),
            cordis::plugin::portable_capability::Error,
        >,
    > {
        let Some(reference) = self.capability_references.get(&reference.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale reference representation".into(),
                ),
            ));
        };
        let sender_rep = self.allocate_capability_rep()?;
        let receiver_rep = self.allocate_capability_rep()?;
        let (sender, receiver) = match reference.open_stream(initial_credit as usize) {
            Ok(value) => value,
            Err(error) => return Ok(Err(capability_error(error))),
        };
        self.capability_senders.insert(sender_rep, sender);
        self.capability_receivers.insert(receiver_rep, receiver);
        self.account_capability_resource();
        self.account_capability_resource();
        Ok(Ok((
            Resource::new_own(sender_rep),
            Resource::new_own(receiver_rep),
        )))
    }
    async fn drop(
        &mut self,
        reference: Resource<cordis::plugin::portable_capability::CapabilityReference>,
    ) -> wasmtime::Result<()> {
        if self
            .capability_references
            .remove(&reference.rep())
            .is_some()
        {
            self.retire_capability_resource();
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityOperation for HostState {
    async fn await_result(
        &mut self,
        operation: Resource<cordis::plugin::portable_capability::CapabilityOperation>,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_capability::Error>> {
        if !self.capability_operations.contains_key(&operation.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale operation representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let operation = self.capability_operations.remove(&operation.rep()).unwrap();
        let result =
            self.begin_capability_terminal(terminal, "operation", operation.await_result());
        let result = match self.finish_capability_terminal(result).await? {
            Ok(value) => portable_response(value)
                .map_err(cordis::plugin::portable_capability::Error::AdapterError),
            Err(error) => Err(capability_error(error)),
        };
        Ok(result)
    }
    async fn cancel(
        &mut self,
        operation: Resource<cordis::plugin::portable_capability::CapabilityOperation>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        if !self.capability_operations.contains_key(&operation.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale operation representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let operation = self.capability_operations.remove(&operation.rep()).unwrap();
        let result = self.begin_capability_terminal(terminal, "operation", operation.cancel());
        let result = self
            .finish_capability_terminal(result)
            .await?
            .map_err(capability_error);
        Ok(result)
    }
    async fn drop(
        &mut self,
        operation: Resource<cordis::plugin::portable_capability::CapabilityOperation>,
    ) -> wasmtime::Result<()> {
        if self.capability_operations.contains_key(&operation.rep()) {
            let terminal = self.reserve_capability_terminal()?;
            let operation = self.capability_operations.remove(&operation.rep()).unwrap();
            let result = self.begin_capability_terminal(terminal, "operation", operation.cancel());
            let _ = self.finish_capability_terminal(result).await?;
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityStreamSender for HostState {
    async fn send(
        &mut self,
        sender: Resource<cordis::plugin::portable_capability::CapabilityStreamSender>,
        item: ValuePacket,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        let item = match portable_packet_request(item) {
            Ok(value) => value,
            Err(error) => {
                return Ok(Err(
                    cordis::plugin::portable_capability::Error::MalformedPacket(error),
                ));
            }
        };
        let Some(sender) = self.capability_senders.get(&sender.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale sender representation".into(),
                ),
            ));
        };
        #[cfg(feature = "test-support")]
        let stale_generation = {
            let stale_generation = Arc::new(AtomicBool::new(false));
            if let Some(core_generation) = self
                .foreign
                .as_ref()
                .and_then(|foreign| foreign.capability().harness_generation().ok())
            {
                self.observer
                    .stream_send_probe
                    .lock()
                    .replace(WasmStreamSendProbe {
                        generation: self.generation,
                        core_generation,
                        terminal: sender.completion_receipt(),
                        stale_generation: stale_generation.clone(),
                    });
            }
            stale_generation
        };
        let result = sender.send(item).await;
        #[cfg(feature = "test-support")]
        stale_generation.store(
            matches!(&result, Err(PortableCapabilityError::StaleGeneration)),
            Ordering::Release,
        );
        Ok(result.map_err(capability_error))
    }
    async fn drop(
        &mut self,
        sender: Resource<cordis::plugin::portable_capability::CapabilityStreamSender>,
    ) -> wasmtime::Result<()> {
        if self.capability_senders.remove(&sender.rep()).is_some() {
            self.retire_capability_resource();
        }
        Ok(())
    }
}
impl cordis::plugin::portable_capability::HostCapabilityStreamReceiver for HostState {
    async fn receive(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> wasmtime::Result<Result<Option<ValuePacket>, cordis::plugin::portable_capability::Error>>
    {
        let Some(receiver) = self.capability_receivers.get_mut(&receiver.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale receiver representation".into(),
                ),
            ));
        };
        Ok(match receiver.recv().await {
            Ok(value) => value
                .map(portable_response)
                .transpose()
                .map_err(cordis::plugin::portable_capability::Error::AdapterError),
            Err(error) => Err(capability_error(error)),
        })
    }
    async fn grant(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
        credit: u32,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        let Some(receiver) = self.capability_receivers.get(&receiver.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale receiver representation".into(),
                ),
            ));
        };
        Ok(receiver.grant(credit as usize).map_err(capability_error))
    }
    async fn close(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_capability::Error>> {
        if !self.capability_receivers.contains_key(&receiver.rep()) {
            return Ok(Err(
                cordis::plugin::portable_capability::Error::StaleOccurrence(
                    "stale receiver representation".into(),
                ),
            ));
        }
        let terminal = self.reserve_capability_terminal()?;
        let receiver = self.capability_receivers.remove(&receiver.rep()).unwrap();
        let result = self
            .begin_capability_terminal(terminal, "receiver", async move { receiver.close().await });
        let result = self
            .finish_capability_terminal(result)
            .await?
            .map_err(capability_error);
        Ok(result)
    }
    async fn drop(
        &mut self,
        receiver: Resource<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> wasmtime::Result<()> {
        if self.capability_receivers.contains_key(&receiver.rep()) {
            let terminal = self.reserve_capability_terminal()?;
            let receiver = self.capability_receivers.remove(&receiver.rep()).unwrap();
            let result = self.begin_capability_terminal(terminal, "receiver", async move {
                receiver.close().await
            });
            let _ = self.finish_capability_terminal(result).await?;
        }
        Ok(())
    }
}

pub(super) fn capability_error(
    error: PortableCapabilityError,
) -> cordis::plugin::portable_capability::Error {
    use cordis::plugin::portable_capability::Error;
    match error {
        PortableCapabilityError::ExecutionDomainUnbound => {
            Error::ExecutionDomainUnbound(error.to_string())
        }
        PortableCapabilityError::ExecutionDomainReentryUnsupported => {
            Error::ExecutionDomainReentryUnsupported(error.to_string())
        }
        PortableCapabilityError::StaleGeneration => Error::StaleGeneration(error.to_string()),
        PortableCapabilityError::StaleOwnerGeneration => {
            Error::StaleOwnerGeneration(error.to_string())
        }
        PortableCapabilityError::StaleDestinationGeneration => {
            Error::StaleDestinationGeneration(error.to_string())
        }
        PortableCapabilityError::StaleOccurrence => Error::StaleOccurrence(error.to_string()),
        PortableCapabilityError::ContractMismatch => Error::ContractMismatch(error.to_string()),
        PortableCapabilityError::DuplicateOwnedClaim => {
            Error::DuplicateOwnedClaim(error.to_string())
        }
        PortableCapabilityError::MissingOwnedClaim => Error::MissingOwnedClaim(error.to_string()),
        PortableCapabilityError::ForeignRuntime => Error::ForeignRuntime(error.to_string()),
        PortableCapabilityError::InvalidPacket(_) => Error::MalformedPacket(error.to_string()),
        PortableCapabilityError::Provider(failure) => {
            Error::ProviderFailure(cordis::plugin::portable_capability::ProviderFailure {
                code: failure.code,
                message: failure.message,
            })
        }
        PortableCapabilityError::ProviderPanicked { diagnostic } => {
            Error::ProviderPanicked(diagnostic)
        }
        PortableCapabilityError::StreamClosed => Error::StreamClosed(error.to_string()),
        PortableCapabilityError::CreditOverflow => Error::CreditOverflow(error.to_string()),
        PortableCapabilityError::IdentityExhausted => Error::IdentityExhausted(error.to_string()),
        PortableCapabilityError::TransferExhausted => Error::TransferExhausted(error.to_string()),
        PortableCapabilityError::Cleanup { .. } => Error::Cleanup(error.to_string()),
        _ => Error::AdapterError(error.to_string()),
    }
}

fn capability_contract(
    contract: cordis::plugin::portable_capability::Contract,
) -> Result<CorePortableContract, cordis::plugin::portable_capability::Error> {
    CorePortableContract::new(
        contract.namespace,
        contract.package_name,
        contract.interface_name,
        contract.exact_version,
        contract.schema_sha256.try_into().map_err(|_| {
            cordis::plugin::portable_capability::Error::ContractMismatch(
                "schema SHA-256 must contain exactly 32 bytes".into(),
            )
        })?,
    )
    .map_err(|error| {
        cordis::plugin::portable_capability::Error::ContractMismatch(error.to_string())
    })
}

impl HostState {
    pub(super) fn reserve_capability_terminal(&self) -> wasmtime::Result<u32> {
        let mut pending = self.pending_capability_terminals.lock();
        pending.retain(|_, task| !task.is_finished());
        #[cfg(test)]
        let limit = self.capability_terminal_identity_limit;
        #[cfg(not(test))]
        let limit = u32::MAX;
        (1..=limit)
            .find(|identity| !pending.contains_key(identity))
            .ok_or_else(|| host_error("Wasm capability terminal identity space exhausted"))
    }

    fn begin_capability_terminal<T, F>(
        &mut self,
        identity: u32,
        kind: &'static str,
        future: F,
    ) -> tokio::sync::oneshot::Receiver<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        self.resources -= 1;
        let lease = PendingCapabilityResource {
            resources: self.observer.resources.clone(),
        };
        let trace = self.observer.trace.clone();
        let generation = self.generation;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let (start, started) = tokio::sync::oneshot::channel();
        let pending = self.pending_capability_terminals.clone();
        let task = tokio::spawn(async move {
            let _ = started.await;
            let result = future.await;
            drop(lease);
            trace
                .lock()
                .push(format!("capability-{kind}-terminal-retire:g{generation}"));
            let _ = sender.send(result);
            pending.lock().remove(&identity);
        });
        self.pending_capability_terminals
            .lock()
            .insert(identity, task);
        let _ = start.send(());
        receiver
    }

    async fn finish_capability_terminal<T>(
        &mut self,
        receiver: tokio::sync::oneshot::Receiver<T>,
    ) -> wasmtime::Result<T> {
        receiver
            .await
            .map_err(|_| host_error("Wasm capability terminal task ended without a result"))
    }

    fn allocate_capability_rep(&self) -> wasmtime::Result<u32> {
        cordis_core::__internal::fetch_checked_add_one_u32(
            &self.next_capability_rep,
            Ordering::SeqCst,
        )
        .map(|previous| previous + 1)
        .ok_or_else(|| host_error("Wasm capability representation space exhausted"))
    }

    pub(super) fn account_capability_resource(&mut self) {
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
    }

    pub(super) fn retire_capability_resource(&mut self) {
        self.resources -= 1;
        self.observer.resources.lock().resources -= 1;
    }
}
