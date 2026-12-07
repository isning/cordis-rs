use super::*;

impl HostState {
    pub(super) async fn register_portable_plain(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
        register: impl FnOnce(
            cordis_executor::ForeignPortableEventRegistrationAttempt,
            cordis_core::event::PortableEventContract,
            Arc<dyn cordis_core::event::PortableQueryEndpoint>,
            ListenerOptions,
        ) -> Result<
            cordis_core::event::ListenerRegistration,
            cordis_executor::ForeignEventRegistrationError,
        > + Send,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let attempt = match foreign.portable_event_registration_attempt() {
            Ok(attempt) => attempt,
            Err(error) => return Ok(Err(portable_event_registration_error(error))),
        };
        #[cfg(test)]
        if let Some(hook) = &self.portable_event_registration_hook {
            hook.snapshot_captured.wait().await;
            hook.resume_commit.wait().await;
        }
        let actor = self.actor.clone();
        #[cfg(feature = "test-support")]
        let callbacks = self.observer.successful_plain_event_callbacks.clone();
        let endpoint = Arc::new(move |args: CoreValuePacket| {
            let actor = actor.clone();
            #[cfg(feature = "test-support")]
            let callbacks = callbacks.clone();
            async move {
                let packet = portable_response(args).map_err(|message| PortableEventFailure {
                    code: "portable/wasm-event-arguments".into(),
                    message,
                })?;
                let actor = actor.upgrade().unwrap_or_else(|| {
                    panic!("Wasm Event listener generation is no longer callable")
                });
                match actor.invoke_portable(callback, packet).await {
                    Ok(output) => {
                        #[cfg(feature = "test-support")]
                        callbacks.fetch_add(1, Ordering::Relaxed);
                        Ok(Some(output))
                    }
                    Err(WasmPortableInvocationError::Provider(error)) => {
                        Err(PortableEventFailure {
                            code: error.code,
                            message: error.message,
                        })
                    }
                    Err(WasmPortableInvocationError::Runtime(error)) => {
                        panic!("Wasm Event callback failed: {error}")
                    }
                }
            }
        });
        match register(attempt, contract, endpoint, ListenerOptions::default()) {
            Ok(registration) => Ok(Ok(self.install_listener_registration(registration)?)),
            Err(error) => Ok(Err(portable_event_registration_error(error))),
        }
    }

    fn install_listener_registration(
        &mut self,
        registration: ListenerRegistration,
    ) -> wasmtime::Result<Resource<cordis::plugin::portable_event::ListenerRegistration>> {
        let Some(representation) = self.next_listener_registration_rep.checked_add(1) else {
            registration.remove();
            return Err(host_error(
                "portable listener registration identity overflow",
            ));
        };
        self.next_listener_registration_rep = representation;
        let registration_id = registration.correlation_id();
        self.observer
            .event_registrations
            .lock()
            .entry(self.generation_id)
            .or_default()
            .push(registration_id.clone());
        let accounting_id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
        self.handles.push(accounting_id);
        self.observer.resources.lock().handles += 1;
        #[cfg(feature = "test-support")]
        self.observer
            .event_registration_representations
            .lock()
            .entry(self.generation_id)
            .or_default()
            .push(representation);
        assert!(
            self.listener_registrations
                .insert(
                    representation,
                    WasmListenerRegistrationRecord {
                        control: Some(registration),
                        registration_id,
                        accounting_id,
                    },
                )
                .is_none()
        );
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
        Ok(Resource::new_own(representation))
    }
}

fn core_portable_event_contract(
    contract: cordis::plugin::portable_event::EventContract,
) -> Result<CorePortableEventContract, cordis::plugin::portable_event::Error> {
    let side = |label: &str,
                contract: cordis::plugin::portable_service::Contract|
     -> Result<CorePortableContract, cordis::plugin::portable_event::Error> {
        let digest: [u8; 32] = contract
            .schema_sha256
            .try_into()
            .map_err(|_| cordis::plugin::portable_event::Error::ContractMismatch(label.into()))?;
        CorePortableContract::new(
            contract.namespace,
            contract.package_name,
            contract.interface_name,
            contract.exact_version,
            digest,
        )
        .map_err(|_| cordis::plugin::portable_event::Error::ContractMismatch(label.into()))
    };
    let args = side(&format!("{} arguments", contract.name), contract.args)?;
    let output = side(&format!("{} output", contract.name), contract.output)?;
    CorePortableEventContract::new(contract.name, args, output)
        .map_err(|error| cordis::plugin::portable_event::Error::ContractMismatch(error.to_string()))
}

pub(super) fn portable_event_registration_error(
    error: cordis_executor::ForeignEventRegistrationError,
) -> cordis::plugin::portable_event::Error {
    match error {
        cordis_executor::ForeignEventRegistrationError::StaleGeneration
        | cordis_executor::ForeignEventRegistrationError::Registration(
            cordis_core::event::ListenerRegistrationError::InactiveContext,
        ) => cordis::plugin::portable_event::Error::StaleGeneration(
            "portable Event provider generation is stale".into(),
        ),
        cordis_executor::ForeignEventRegistrationError::Registration(
            cordis_core::event::ListenerRegistrationError::EventContractMismatch { event },
        ) => cordis::plugin::portable_event::Error::ContractMismatch(event.into()),
        cordis_executor::ForeignEventRegistrationError::Registration(
            cordis_core::event::ListenerRegistrationError::RuntimeEventContractMismatch { event },
        ) => cordis::plugin::portable_event::Error::ContractMismatch(event),
        other => cordis::plugin::portable_event::Error::AdapterError(other.to_string()),
    }
}

impl HostState {
    pub(super) fn admit_continuation(
        &mut self,
        next: PortableNext,
    ) -> Result<u32, WasmAroundInvocationError> {
        self.next_continuation_rep =
            self.next_continuation_rep.checked_add(1).ok_or_else(|| {
                WasmAroundInvocationError::Runtime(WasmError::new(
                    FailureKind::Host,
                    "portable Event continuation identity overflow",
                ))
            })?;
        let representation = self.next_continuation_rep;
        self.continuations.insert(representation, next);
        self.resources += 1;
        self.observer.resources.lock().resources += 1;
        Ok(representation)
    }

    pub(super) fn retire_continuation(&mut self, representation: u32) {
        self.continuation_failures.remove(&representation);
        if self.continuations.remove(&representation).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
    }

    fn portable_invocation_failure(
        &mut self,
        failure: &CoreInvocationFailure,
    ) -> wasmtime::Result<cordis::plugin::portable_event::InvocationFailure> {
        use cordis::plugin::portable_event::{InvocationFailure, InvocationKind};
        let portable = failure.portable_failure();
        let occurrence = failure
            .registration_id()
            .cloned()
            .map(|identity| {
                self.next_invocation_receipt =
                    self.next_invocation_receipt.checked_add(1).ok_or_else(|| {
                        host_error("portable Event invocation receipt identity overflow")
                    })?;
                let representation = self.next_invocation_receipt;
                self.invocation_receipts
                    .insert(representation, identity.clone());
                self.resources += 1;
                self.observer.resources.lock().resources += 1;
                Ok::<_, wasmtime::Error>(Resource::new_own(representation))
            })
            .transpose()?;
        Ok(InvocationFailure {
            kind: match failure.kind() {
                InvocationFailureKind::ReturnedError => InvocationKind::ReturnedError,
                InvocationFailureKind::Panic => InvocationKind::Panic,
                _ => InvocationKind::Panic,
            },
            diagnostic: failure.diagnostic().into(),
            code: portable.map(|failure| failure.code.clone()),
            message: portable.map(|failure| failure.message.clone()),
            occurrence,
        })
    }

    fn portable_event_error(
        &mut self,
        error: PortableEventDispatchError,
    ) -> wasmtime::Result<cordis::plugin::portable_event::Error> {
        use cordis::plugin::portable_event::Error;
        Ok(match error {
            PortableEventDispatchError::StaleGeneration => {
                Error::StaleGeneration("portable Event consumer generation is stale".into())
            }
            PortableEventDispatchError::Dispatch(DispatchError::RuntimeEventContractMismatch {
                event,
            }) => Error::ContractMismatch(event),
            PortableEventDispatchError::Dispatch(DispatchError::InvalidPortablePacket {
                diagnostic,
            }) => Error::InvalidPacket(diagnostic),
            PortableEventDispatchError::Dispatch(DispatchError::Invocation(failure)) => {
                Error::InvocationFailure(self.portable_invocation_failure(&failure)?)
            }
            error => Error::AdapterError(error.to_string()),
        })
    }

    fn portable_waterfall_error(
        &mut self,
        error: PortableWaterfallSuspensionError,
    ) -> wasmtime::Result<cordis::plugin::portable_event::Error> {
        match error {
            PortableWaterfallSuspensionError::StaleGeneration => {
                Ok(cordis::plugin::portable_event::Error::StaleGeneration(
                    "portable Event consumer generation is stale".into(),
                ))
            }
            PortableWaterfallSuspensionError::Dispatch(error) => {
                if let DispatchError::Invocation(failure) = &error {
                    let portable = failure.portable_failure();
                    *self.observer.waterfall_failure.lock() =
                        Some(WasmWaterfallFailureObservation {
                            kind: failure.kind(),
                            diagnostic: failure.diagnostic().into(),
                            registration_id: failure.registration_id().cloned(),
                            code: portable.map(|failure| failure.code.clone()),
                            message: portable.map(|failure| failure.message.clone()),
                        });
                }
                self.portable_event_error(PortableEventDispatchError::Dispatch(error))
            }
            other => Ok(cordis::plugin::portable_event::Error::AdapterError(
                other.to_string(),
            )),
        }
    }
}

impl cordis::plugin::portable_event::HostInvocationReceipt for HostState {
    async fn drop(
        &mut self,
        receipt: Resource<cordis::plugin::portable_event::InvocationReceipt>,
    ) -> wasmtime::Result<()> {
        if self.invocation_receipts.remove(&receipt.rep()).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

impl cordis::plugin::portable_event::HostContinuation for HostState {
    async fn call(
        &mut self,
        continuation: Resource<cordis::plugin::portable_event::Continuation>,
        args: ValuePacket,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_event::ContinuationError>>
    {
        let args = match portable_packet_request(args) {
            Ok(args) => args,
            Err(error) => {
                return Ok(Err(
                    cordis::plugin::portable_event::ContinuationError::InvalidPacket(error),
                ));
            }
        };
        let Some(next) = self.continuations.get(&continuation.rep()).cloned() else {
            return Ok(Err(
                cordis::plugin::portable_event::ContinuationError::AdapterError(
                    "portable Event continuation is stale".into(),
                ),
            ));
        };
        Ok(match next.call(args).await {
            Ok(output) => portable_response(output)
                .map_err(cordis::plugin::portable_event::ContinuationError::AdapterError),
            Err(PortableNextError::AlreadyUsed) => {
                Err(cordis::plugin::portable_event::ContinuationError::AlreadyUsed)
            }
            Err(PortableNextError::InvalidPacket(error)) => Err(
                cordis::plugin::portable_event::ContinuationError::InvalidPacket(error.to_string()),
            ),
            Err(PortableNextError::Invocation(error)) => {
                let failure = self.portable_invocation_failure(&error)?;
                self.continuation_failures.insert(continuation.rep(), error);
                Err(cordis::plugin::portable_event::ContinuationError::InvocationFailure(failure))
            }
            Err(error) => Err(
                cordis::plugin::portable_event::ContinuationError::AdapterError(error.to_string()),
            ),
        })
    }

    async fn drop(
        &mut self,
        continuation: Resource<cordis::plugin::portable_event::Continuation>,
    ) -> wasmtime::Result<()> {
        if self.continuations.remove(&continuation.rep()).is_some() {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

impl cordis::plugin::portable_event::HostWaterfallSuspension for HostState {
    async fn resume(
        &mut self,
        suspension: Resource<cordis::plugin::portable_event::WaterfallSuspension>,
        outcome: cordis::plugin::portable_event::WaterfallOutcome,
    ) -> wasmtime::Result<Result<ValuePacket, cordis::plugin::portable_event::Error>> {
        let Some(tail) = self.waterfall_suspensions.remove(&suspension.rep()) else {
            return Ok(Err(cordis::plugin::portable_event::Error::AlreadyUsed));
        };
        self.resources -= 1;
        {
            let mut resources = self.observer.resources.lock();
            resources.resources -= 1;
            resources.waterfall_suspensions -= 1;
        }
        let outcome = match outcome {
            cordis::plugin::portable_event::WaterfallOutcome::Success(output) => {
                match portable_packet_request(output) {
                    Ok(output) => Ok(output),
                    Err(error) => {
                        return Ok(Err(cordis::plugin::portable_event::Error::InvalidPacket(
                            error,
                        )));
                    }
                }
            }
            cordis::plugin::portable_event::WaterfallOutcome::Failure(error) => {
                Err(PortableEventFailure {
                    code: error.code,
                    message: error.message,
                })
            }
            cordis::plugin::portable_event::WaterfallOutcome::Panic(diagnostic) => {
                return Ok(match tail.resume_panic(diagnostic).await {
                    Ok(output) => portable_response(output)
                        .map_err(cordis::plugin::portable_event::Error::AdapterError),
                    Err(error) => Err(self.portable_waterfall_error(error)?),
                });
            }
        };
        Ok(match tail.resume(outcome).await {
            Ok(output) => portable_response(output)
                .map_err(cordis::plugin::portable_event::Error::AdapterError),
            Err(error) => Err(self.portable_waterfall_error(error)?),
        })
    }

    async fn drop(
        &mut self,
        suspension: Resource<cordis::plugin::portable_event::WaterfallSuspension>,
    ) -> wasmtime::Result<()> {
        if self
            .waterfall_suspensions
            .remove(&suspension.rep())
            .is_some()
        {
            self.resources -= 1;
            let mut resources = self.observer.resources.lock();
            resources.resources -= 1;
            resources.waterfall_suspensions -= 1;
        }
        Ok(())
    }
}

impl HostState {
    pub(super) fn take_invocation_receipt(
        &mut self,
        receipt: Resource<cordis::plugin::portable_event::InvocationReceipt>,
    ) -> u32 {
        let representation = receipt.rep();
        if let Some(identity) = self.invocation_receipts.remove(&representation) {
            *self.observer.invocation_receipt.lock() = Some((representation, identity));
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        representation
    }
}

impl cordis::plugin::portable_event::HostListenerRegistration for HostState {
    async fn remove(
        &mut self,
        registration: Resource<cordis::plugin::portable_event::ListenerRegistration>,
    ) -> wasmtime::Result<Result<(), cordis::plugin::portable_event::ListenerRegistrationError>>
    {
        let Some(record) = self.listener_registrations.get_mut(&registration.rep()) else {
            return Ok(Err(
                cordis::plugin::portable_event::ListenerRegistrationError::StaleGeneration,
            ));
        };
        let Some(control) = record.control.take() else {
            return Ok(Err(
                cordis::plugin::portable_event::ListenerRegistrationError::AlreadyRemoved,
            ));
        };
        let registration_id = record.registration_id.clone();
        let accounting_id = record.accounting_id;
        let removed = control.remove();
        self.handles.retain(|id| *id != accounting_id);
        self.observer.resources.lock().handles -= 1;
        {
            let mut registrations = self.observer.event_registrations.lock();
            if let Some(generation) = registrations.get_mut(&self.generation_id) {
                generation.retain(|id| id != &registration_id);
                if generation.is_empty() {
                    registrations.remove(&self.generation_id);
                }
            }
        }
        #[cfg(feature = "test-support")]
        if !removed {
            let checkpoint = self
                .observer
                .stale_listener_removal_checkpoint
                .lock()
                .clone();
            if let Some(checkpoint) = checkpoint {
                checkpoint.enter().await;
            }
        }
        if removed {
            Ok(Ok(()))
        } else {
            Ok(Err(
                cordis::plugin::portable_event::ListenerRegistrationError::StaleGeneration,
            ))
        }
    }

    async fn drop(
        &mut self,
        registration: Resource<cordis::plugin::portable_event::ListenerRegistration>,
    ) -> wasmtime::Result<()> {
        if self
            .listener_registrations
            .remove(&registration.rep())
            .is_some()
        {
            self.resources -= 1;
            self.observer.resources.lock().resources -= 1;
        }
        Ok(())
    }
}

impl cordis::plugin::portable_event_registration::Host for HostState {
    async fn register_observer(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.register_portable_plain(
            context,
            contract,
            callback,
            cordis_executor::ForeignPortableEventRegistrationAttempt::on_observer,
        )
        .await
    }

    async fn register_mapper(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.register_portable_plain(
            context,
            contract,
            callback,
            cordis_executor::ForeignPortableEventRegistrationAttempt::on_mapper,
        )
        .await
    }
}

impl cordis::plugin::portable_event::Host for HostState {
    async fn consume_invocation_receipt(
        &mut self,
        receipt: Resource<cordis::plugin::portable_event::InvocationReceipt>,
    ) -> wasmtime::Result<u32> {
        Ok(self.take_invocation_receipt(receipt))
    }

    async fn query(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        args: ValuePacket,
    ) -> wasmtime::Result<
        Result<cordis::plugin::portable_event::QueryOutcome, cordis::plugin::portable_event::Error>,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let args = match portable_packet_request(args) {
            Ok(args) => args,
            Err(error) => {
                return Ok(Err(cordis::plugin::portable_event::Error::InvalidPacket(
                    error,
                )));
            }
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let outcome = match foreign
            .query_portable(contract, Routing::Unscoped, args)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => return Ok(Err(self.portable_event_error(error)?)),
        };
        Ok(match outcome {
            CoreQueryOutcome::Miss => Ok(cordis::plugin::portable_event::QueryOutcome::Unanswered),
            CoreQueryOutcome::Answer(packet) => portable_response(packet)
                .map(cordis::plugin::portable_event::QueryOutcome::Answer)
                .map_err(cordis::plugin::portable_event::Error::AdapterError),
        })
    }

    async fn start_waterfall(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        args: ValuePacket,
    ) -> wasmtime::Result<
        Result<
            cordis::plugin::portable_event::WaterfallTail,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let args = match portable_packet_request(args) {
            Ok(args) => args,
            Err(error) => {
                return Ok(Err(cordis::plugin::portable_event::Error::InvalidPacket(
                    error,
                )));
            }
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let suspension = match foreign.suspend_portable_waterfall(contract, Routing::Unscoped, args)
        {
            Ok(suspension) => suspension,
            Err(error) => return Ok(Err(self.portable_waterfall_error(error)?)),
        };
        let tail = match suspension.suspend().await {
            Ok(tail) => tail,
            Err(error) => return Ok(Err(self.portable_waterfall_error(error)?)),
        };
        let args = portable_response(tail.args().clone())
            .map_err(cordis::plugin::portable_event::Error::AdapterError)?;
        self.next_waterfall_suspension_rep = self
            .next_waterfall_suspension_rep
            .checked_add(1)
            .ok_or_else(|| host_error("portable waterfall suspension identity overflow"))?;
        let representation = self.next_waterfall_suspension_rep;
        assert!(
            self.waterfall_suspensions
                .insert(representation, tail)
                .is_none()
        );
        self.resources += 1;
        {
            let mut resources = self.observer.resources.lock();
            resources.resources += 1;
            resources.waterfall_suspensions += 1;
        }
        #[cfg(feature = "test-support")]
        let checkpoint = self.observer.waterfall_checkpoint.lock().clone();
        #[cfg(feature = "test-support")]
        if let Some(checkpoint) = checkpoint {
            checkpoint.enter().await;
        }
        Ok(Ok(cordis::plugin::portable_event::WaterfallTail {
            suspension: Resource::new_own(representation),
            args,
        }))
    }

    async fn register_query(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.register_portable_plain(
            context,
            contract,
            callback,
            cordis_executor::ForeignPortableEventRegistrationAttempt::on_query,
        )
        .await
    }

    async fn register_around(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: cordis::plugin::portable_event::EventContract,
        callback: u32,
    ) -> wasmtime::Result<
        Result<
            Resource<cordis::plugin::portable_event::ListenerRegistration>,
            cordis::plugin::portable_event::Error,
        >,
    > {
        self.verify_context(&context)?;
        let contract = match core_portable_event_contract(contract) {
            Ok(contract) => contract,
            Err(error) => return Ok(Err(error)),
        };
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let attempt = match foreign.portable_event_registration_attempt() {
            Ok(attempt) => attempt,
            Err(error) => return Ok(Err(portable_event_registration_error(error))),
        };
        let actor = self.actor.clone();
        let endpoint = Arc::new(move |args: CoreValuePacket, next: PortableNext| {
            let actor = actor.clone();
            async move {
                let packet = portable_response(args).map_err(|message| {
                    PortableAroundFailure::Domain(PortableEventFailure {
                        code: "portable/wasm-event-arguments".into(),
                        message,
                    })
                })?;
                let actor = actor.upgrade().unwrap_or_else(|| {
                    panic!("Wasm Event Around generation is no longer callable")
                });
                match actor.invoke_portable_around(callback, packet, next).await {
                    Ok(output) => Ok(output),
                    Err(WasmAroundInvocationError::Around(error)) => Err(error),
                    Err(WasmAroundInvocationError::Runtime(error)) => {
                        panic!("Wasm Event Around callback failed: {error}")
                    }
                }
            }
        });
        match attempt.on_around(contract, endpoint, ListenerOptions::default()) {
            Ok(registration) => Ok(Ok(self.install_listener_registration(registration)?)),
            Err(error) => Ok(Err(portable_event_registration_error(error))),
        }
    }
}

impl cordis::plugin::event::Host for HostState {
    async fn register(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        kind: cordis::plugin::types::EventListenerKind,
        contract: u32,
        callback: u32,
    ) -> wasmtime::Result<Result<u32, String>> {
        self.verify_context(&context)?;
        if let Err(error) = validate_event_registration(&self.event_contracts, contract, &kind) {
            return Ok(Err(error));
        }
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable before activation"))?;
        let actor = self.actor.clone();
        match kind {
            cordis::plugin::types::EventListenerKind::Responder => foreign
                .on::<WasmQueryEvent, _>(responder(move |_, packet| {
                    let actor = actor.clone();
                    async move {
                        let actor = actor
                            .upgrade()
                            .ok_or_else(|| std::io::Error::other("guest generation revoked"))?;
                        actor
                            .invoke(callback, packet)
                            .await
                            .map(Some)
                            .map_err(|error| std::io::Error::other(error.to_string()))
                    }
                }))
                .map_err(|error| host_error(error.to_string()))?,
            cordis::plugin::types::EventListenerKind::Mapper => foreign
                .on::<WasmFlowEvent, _>(mapper(move |_, packet| {
                    let actor = actor.clone();
                    async move {
                        let actor = actor
                            .upgrade()
                            .ok_or_else(|| std::io::Error::other("guest generation revoked"))?;
                        actor
                            .invoke(callback, packet)
                            .await
                            .map_err(|error| std::io::Error::other(error.to_string()))
                    }
                }))
                .map_err(|error| host_error(error.to_string()))?,
        };
        let id = self.next_registration.fetch_add(1, Ordering::SeqCst) + 1;
        self.handles.push(id);
        self.observer.resources.lock().handles += 1;
        Ok(Ok(id))
    }

    async fn dispatch(
        &mut self,
        context: Resource<cordis::plugin::context::Context>,
        contract: u32,
        packet: ValuePacket,
    ) -> wasmtime::Result<Result<ValuePacket, String>> {
        self.verify_context(&context)?;
        let operation = match validate_event_dispatch(&self.event_contracts, contract) {
            Ok(operation) => operation,
            Err(error) => return Ok(Err(error)),
        };
        if let Err(error) = validate_packet(&packet) {
            return Ok(Err(error.to_string()));
        }
        let foreign = self
            .foreign
            .as_ref()
            .ok_or_else(|| host_error("host context unavailable"))?;
        let result = match operation {
            EventDispatchContract::Query => match foreign.query::<WasmQueryEvent>(packet).await {
                Ok(cordis_core::event::QueryOutcome::Answer(packet)) => Ok(packet),
                Ok(cordis_core::event::QueryOutcome::Miss) => {
                    Err("event query had no answer".to_owned())
                }
                Err(error) => Err(error.to_string()),
            },
            EventDispatchContract::Flow => foreign
                .waterfall_identity::<WasmFlowEvent>(packet)
                .await
                .map_err(|error| error.to_string()),
        };
        if let Ok(packet) = &result {
            validate_packet(packet).map_err(|error| host_error(error.to_string()))?;
        }
        Ok(result)
    }
}
