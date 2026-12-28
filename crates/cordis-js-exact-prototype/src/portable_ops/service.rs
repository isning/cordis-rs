//! Portable Service calls and provider dispatch.

use super::super::*;

#[op2]
#[serde]
pub(crate) async fn op_context_portable_invoke(
    state: Rc<RefCell<OpState>>,
    reference: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableInvokeProjection, deno_error::JsErrorBox> {
    let (reference, cancelled) = {
        let state = state.borrow();
        if let Some(sandbox) = state.try_borrow::<crate::permissions::JsSandboxState>() {
            sandbox
                .checker
                .check_permission("service:call")
                .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
        }
        let domain = state.borrow::<DomainState>();
        let record = domain
            .portable_references
            .get(&reference)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable reference handle"))?;
        let cancelled = domain
            .portable_activation_cancellation
            .as_ref()
            .filter(|(instance, _)| *instance == record.instance)
            .map(|(_, cancelled)| cancelled.clone());
        (Arc::clone(&record.reference), cancelled)
    };
    let packet = ValuePacket::try_from(packet)?;
    let invocation = reference.invoke(packet);
    let result = if let Some(mut cancelled) = cancelled {
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|cancelled| *cancelled) => {
                return Ok(PortableInvokeProjection::Cancelled);
            }
            result = invocation => result,
        }
    } else {
        invocation.await
    };
    match result {
        Ok(response) => Ok(PortableInvokeProjection::Ok {
            packet: PortablePacketProjection::try_from(response)?,
        }),
        Err(error) => {
            let receipt = match &error {
                PortableServiceError::Provider(failure) => failure.receipt.clone(),
                _ => None,
            };
            Ok(PortableInvokeProjection::Error {
                error: error.into(),
                receipt: receipt.map(Into::into),
            })
        }
    }
}

/// Invoke one exact portable Service occurrence with move-only capability
/// claims. Actor-local integers identify representations only; Core performs
/// the atomic generation/occurrence admission and returns intact pre-commit
/// claims on refusal.
#[op2]
#[serde]
pub(crate) async fn op_context_portable_invoke_call(
    state: Rc<RefCell<OpState>>,
    reference: u32,
    #[serde] packet: PortablePacketProjection,
    #[serde] owners: Vec<u32>,
    #[serde] borrows: Vec<u32>,
    #[serde] senders: Vec<u32>,
    #[serde] receivers: Vec<u32>,
) -> Result<PortableCallProjection, deno_error::JsErrorBox> {
    let packet = ValuePacket::try_from(packet)?;
    let (reference, instance, owner_records, borrow_records, sender_records, receiver_records) = {
        let mut state = state.borrow_mut();
        if let Some(sandbox) = state.try_borrow::<crate::permissions::JsSandboxState>() {
            sandbox
                .checker
                .check_permission("service:call")
                .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
        }
        let domain = state.borrow_mut::<DomainState>();
        let reference_record = domain
            .portable_references
            .get(&reference)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable reference handle"))?;
        let instance = reference_record.instance;
        let reference = Arc::clone(&reference_record.reference);
        let mut all_handles = BTreeSet::new();
        if owners
            .iter()
            .chain(borrows.iter())
            .chain(senders.iter())
            .chain(receivers.iter())
            .any(|handle| !all_handles.insert(*handle))
        {
            return Err(deno_error::JsErrorBox::type_error(
                "portable call repeats an actor-local representation",
            ));
        }
        let mut occurrences = HashSet::new();
        for handle in &owners {
            let record = domain
                .portable_capability_owned
                .get(handle)
                .ok_or_else(|| {
                    deno_error::JsErrorBox::type_error("stale capability owner handle")
                })?;
            if record.instance != instance || !occurrences.insert(record.owned.occurrence()) {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call owner is foreign or repeats an occurrence",
                ));
            }
        }
        for handle in &borrows {
            let record = domain
                .portable_capability_refs
                .get(handle)
                .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
            if record.instance != instance || !occurrences.insert(record.reference.occurrence()) {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call borrow is foreign or repeats an occurrence",
                ));
            }
        }
        for handle in &senders {
            let Some(record) = domain.portable_capability_senders.get(handle) else {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call sender is stale or foreign",
                ));
            };
            if record.instance != instance || Arc::strong_count(&record.sender) != 1 {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call sender is foreign or already active",
                ));
            }
        }
        for handle in &receivers {
            let Some(record) = domain.portable_capability_receivers.get(handle) else {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call receiver is stale or foreign",
                ));
            };
            if record.instance != instance || Arc::strong_count(&record.receiver) != 1 {
                return Err(deno_error::JsErrorBox::type_error(
                    "portable call receiver is foreign or already active",
                ));
            }
        }
        let borrow_records = borrows
            .iter()
            .map(|handle| {
                let reference = &domain
                    .portable_capability_refs
                    .get(handle)
                    .unwrap()
                    .reference;
                reference
                    .stage_borrow()
                    .map(|claim| (*handle, claim))
                    .map_err(|error| {
                        deno_error::JsErrorBox::generic(format!(
                            "portable borrow staging failed: {error}"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let owner_records = owners
            .iter()
            .map(|handle| {
                (
                    *handle,
                    domain.portable_capability_owned.remove(handle).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let sender_records = senders
            .iter()
            .map(|handle| {
                (
                    *handle,
                    domain.portable_capability_senders.remove(handle).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let receiver_records = receivers
            .iter()
            .map(|handle| {
                (
                    *handle,
                    domain.portable_capability_receivers.remove(handle).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        (
            reference,
            instance,
            owner_records,
            borrow_records,
            sender_records,
            receiver_records,
        )
    };

    let mut envelope = PortableCallEnvelope::new(packet.clone());
    let mut owner_metadata = Vec::with_capacity(owner_records.len());
    for (handle, record) in owner_records {
        owner_metadata.push((handle, record.provider, record.descriptor));
        envelope = match envelope.attach_transfer(record.owned.stage_transfer(packet.clone())) {
            Ok(envelope) => envelope,
            Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
        };
    }
    for (_, claim) in borrow_records {
        envelope = match envelope.attach_borrow(claim) {
            Ok(envelope) => envelope,
            Err(_) => unreachable!("duplicate occurrences were rejected before staging"),
        };
    }
    let mut sender_metadata = Vec::with_capacity(sender_records.len());
    for (handle, record) in sender_records {
        let sender = match Arc::try_unwrap(record.sender) {
            Ok(sender) => sender,
            Err(_) => unreachable!("sender uniqueness was checked before removal"),
        };
        sender_metadata.push((handle, record.pair));
        envelope = envelope.attach_stream_sender(sender.stage_transfer());
    }
    let mut receiver_metadata = Vec::with_capacity(receiver_records.len());
    for (handle, record) in receiver_records {
        let receiver = match Arc::try_unwrap(record.receiver) {
            Ok(receiver) => receiver.inner,
            Err(_) => unreachable!("receiver uniqueness was checked before removal"),
        };
        receiver_metadata.push((handle, record.pair));
        envelope = envelope.attach_stream_receiver(receiver.stage_transfer());
    }

    match reference.invoke_call(envelope).await {
        Ok(response) => Ok(PortableCallProjection::Ok {
            packet: PortablePacketProjection::try_from(response)?,
        }),
        Err(failure) => {
            let (error, recovery) = failure.into_recovery();
            let receipt = match &error {
                PortableServiceError::Provider(failure) => failure.receipt.clone(),
                _ => None,
            };
            let committed = recovery.is_none();
            if let Some(recovery) = recovery {
                let (_, owners, _, senders, receivers) = recovery.into_all_parts();
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                for ((handle, provider, descriptor), transfer) in
                    owner_metadata.into_iter().zip(owners)
                {
                    let (_, owned) = transfer.rollback();
                    domain.portable_capability_owned.insert(
                        handle,
                        PortableCapabilityOwnedRecord {
                            instance,
                            provider,
                            descriptor,
                            owned,
                        },
                    );
                }
                for ((handle, pair), sender) in sender_metadata.into_iter().zip(senders) {
                    domain.portable_capability_senders.insert(
                        handle,
                        PortableCapabilitySenderRecord {
                            instance,
                            pair,
                            sender: Arc::new(sender.rollback()),
                        },
                    );
                }
                for ((handle, pair), receiver) in receiver_metadata.into_iter().zip(receivers) {
                    domain.portable_capability_receivers.insert(
                        handle,
                        PortableCapabilityReceiverRecord {
                            instance,
                            pair,
                            receiver: Arc::new(V8StreamReceiver::new(receiver.rollback())),
                        },
                    );
                }
            }
            Ok(PortableCallProjection::Error {
                error: error.into(),
                committed,
                receipt: receipt.map(Into::into),
            })
        }
    }
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_provide(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableProvideProjection, deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<crate::permissions::JsSandboxState>() {
        sandbox
            .checker
            .check_permission("service:provide")
            .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    }
    let state = state.borrow_mut::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let commands = match state
        .effect_generations
        .get(&instance)
        .map(|generation| &generation.target)
    {
        Some(EffectDispatchTarget::Actor { commands, .. }) => commands.clone(),
        _ => {
            return Err(deno_error::JsErrorBox::type_error(
                "portable JavaScript providers require the V8 actor",
            ));
        }
    };
    let (service, contract) = descriptor.into_core()?;
    state.next_portable_provider = state
        .next_portable_provider
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable provider handle overflow"))?;
    let provider = state.next_portable_provider;
    let previous = state
        .portable_providers
        .insert(provider, PortableProviderRecord { instance, callback });
    assert!(previous.is_none(), "portable provider handle collision");
    let endpoint = Arc::new(V8PortableEndpoint {
        instance,
        provider,
        commands,
        invocations: Arc::clone(
            state
                .portable_invocations
                .as_ref()
                .expect("portable invocation registry is absent"),
        ),
        capability_handles: Arc::clone(&state.next_portable_capability),
    });
    match context.provide_portable(service, contract, endpoint) {
        Ok(_publication) => Ok(PortableProvideProjection::Ok),
        Err(error) => {
            state.portable_providers.remove(&provider);
            Ok(PortableProvideProjection::Error {
                error: error.into(),
            })
        }
    }
}

#[op2]
pub(crate) fn op_context_portable_provider_dispatcher_set(
    state: &mut OpState,
    #[scoped] dispatcher: v8::Global<v8::Function>,
) -> Result<(), deno_error::JsErrorBox> {
    let slot = &mut state.borrow_mut::<DomainState>().portable_provider_dispatcher;
    if slot.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "portable provider dispatcher installed twice",
        ));
    }
    *slot = Some(dispatcher);
    Ok(())
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_provider_take(
    state: &mut OpState,
) -> Result<PortableProviderInvocationProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_permission(state, &["service:provide", "service:call"])?;
    state
        .borrow_mut::<DomainState>()
        .portable_provider_invocation
        .take()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("portable provider invocation is absent"))
}

#[op2]
pub(crate) fn op_context_portable_provider_callback(
    state: &mut OpState,
    provider: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_permission(state, &["service:provide", "service:call"])?;
    state
        .borrow::<DomainState>()
        .portable_providers
        .get(&provider)
        .map(|provider| provider.callback.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable provider handle"))
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_provider_finish(
    state: &mut OpState,
    #[bigint] invocation: u64,
    #[serde] outcome: PortableProviderOutcomeProjection,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_permission(state, &["service:provide", "service:call"])?;
    let domain = state.borrow_mut::<DomainState>();
    // A guest Promise can resolve after the actor has joined its cancelled call.
    if !domain
        .portable_invocations
        .as_ref()
        .is_some_and(|registry| registry.accepts_outcome(invocation))
    {
        return Ok(());
    }
    let outcome = match outcome {
        PortableProviderOutcomeProjection::Ok { packet } => Ok(ValuePacket::try_from(packet)?),
        PortableProviderOutcomeProjection::Error {
            code,
            message,
            receipt,
        } => Err(PortableServiceFailure {
            code,
            message,
            receipt: receipt.map(TryInto::try_into).transpose()?,
            status: None,
        }),
    };
    let std::collections::btree_map::Entry::Vacant(entry) =
        domain.portable_provider_outcomes.entry(invocation)
    else {
        return Err(deno_error::JsErrorBox::generic(
            "portable provider invocation completed twice",
        ));
    };
    entry.insert(outcome);
    Ok(())
}
