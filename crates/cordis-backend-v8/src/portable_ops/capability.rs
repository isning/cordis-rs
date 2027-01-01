//! Generation-scoped capability operations and stream admission.

use std::num::NonZeroU32;

use super::super::*;

fn peek_capability_capacity(state: &DomainState, count: u32) -> Result<(), deno_error::JsErrorBox> {
    state
        .next_portable_capability
        .load(Ordering::Relaxed)
        .checked_add(count)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable capability handle overflow"))?;
    Ok(())
}

fn next_capability_handle(state: &DomainState) -> Result<NonZeroU32, deno_error::JsErrorBox> {
    cordis_core::__internal::fetch_checked_add_one_u32(
        &state.next_portable_capability,
        Ordering::SeqCst,
    )
    .and_then(|previous| NonZeroU32::new(previous.wrapping_add(1)))
    .ok_or_else(|| deno_error::JsErrorBox::generic("portable capability handle overflow"))
}

struct DrainRetiredProvidersOnDrop(Rc<RefCell<OpState>>);

impl Drop for DrainRetiredProvidersOnDrop {
    fn drop(&mut self) {
        if let Ok(mut op_state) = self.0.try_borrow_mut() {
            op_state
                .borrow_mut::<DomainState>()
                .drain_retired_capability_providers();
        }
    }
}

/// Issue one Core-owned move-only capability from an exact V8 generation.
#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_issue(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    crate::permissions::check_capability_service_permission(
        state,
        "service:provide",
        &descriptor.service,
    )?;
    let state = state.borrow_mut::<DomainState>();
    state.drain_retired_capability_providers();
    let stored_descriptor = descriptor.clone();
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
                "portable JavaScript capabilities require the V8 actor",
            ));
        }
    };
    let (_, contract) = descriptor.into_core().map_err(crate::v8_host::wire_err)?;
    let provider = state
        .next_portable_provider
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable provider handle overflow"))?;
    peek_capability_capacity(state, 1)?;
    let endpoint = Arc::new(V8PortableEndpoint {
        instance,
        provider,
        commands: commands.clone(),
        invocations: Arc::clone(
            state
                .portable_invocations
                .as_ref()
                .expect("portable invocation registry is absent"),
        ),
        capability_handles: Arc::clone(&state.next_portable_capability),
    });
    let retired_providers = Arc::clone(&state.retired_capability_providers);
    let cleanup_commands = commands;
    let owned = match context.issue_portable_capability_with_cleanup(
        contract,
        endpoint,
        cordis_core::__internal::PortableCapabilityCleanup::new(move || async move {
            retired_providers.lock().push(provider);
            let _ = cleanup_commands.send(actor::ActorCommand::RetireCapabilityProvider);
            Ok::<(), std::convert::Infallible>(())
        }),
    ) {
        Ok(owned) => owned,
        Err(error) => {
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    let handle = next_capability_handle(state)?;
    state.next_portable_provider = provider;
    state.insert_portable_provider(provider, PortableProviderRecord { instance, callback });
    state.insert_portable_capability_owned(
        handle.get(),
        PortableCapabilityOwnedRecord {
            instance,
            descriptor: stored_descriptor,
            owned,
        },
    );
    Ok(PortableCapabilityHandleProjection::Ok { handle })
}

/// Move one guest-owned representation through Core's non-cloneable envelope.
#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_move(
    state: &mut OpState,
    #[bigint] instance: u64,
    handle: u32,
    #[serde] descriptor: PortableContractProjection,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    crate::permissions::check_capability_service_permission(
        state,
        "service:call",
        &descriptor.service,
    )?;
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .portable_capability_owned
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability owner handle"))?;
    if record.instance != instance {
        return Err(deno_error::JsErrorBox::type_error(
            "capability owner belongs to another V8 instance",
        ));
    }
    let (_, contract) = descriptor.into_core().map_err(crate::v8_host::wire_err)?;
    if record.owned.contract() != &contract {
        return Ok(PortableCapabilityHandleProjection::Error {
            error: PortableCapabilityError::ContractMismatch.into(),
        });
    }
    let packet = ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?;
    if let Err(error) = packet.validate() {
        return Ok(PortableCapabilityHandleProjection::Error {
            error: PortableCapabilityError::InvalidPacket(error).into(),
        });
    }
    peek_capability_capacity(state, 1)?;
    let record = state
        .remove_portable_capability_owned(handle)
        .expect("owner was validated while holding actor state");
    let envelope: PortableCapabilityEnvelope = match record.owned.into_envelope(packet) {
        Ok(envelope) => envelope,
        Err(failure) => {
            let (error, owned) = failure.into_parts();
            state.insert_portable_capability_owned(
                handle,
                PortableCapabilityOwnedRecord {
                    instance,
                    descriptor: record.descriptor,
                    owned,
                },
            );
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    let (_, owned) = match envelope.take_one(&contract) {
        Ok(result) => result,
        Err(failure) => {
            let (error, envelope) = failure.into_parts();
            let (_, mut claims) = envelope.recover();
            let owned = claims
                .pop()
                .expect("V8 capability conversion starts with one owner claim");
            debug_assert!(claims.is_empty());
            state.insert_portable_capability_owned(
                handle,
                PortableCapabilityOwnedRecord {
                    instance,
                    descriptor: record.descriptor,
                    owned,
                },
            );
            return Ok(PortableCapabilityHandleProjection::Error {
                error: error.into(),
            });
        }
    };
    let replacement = next_capability_handle(state)?;
    state.insert_portable_capability_owned(
        replacement.get(),
        PortableCapabilityOwnedRecord {
            instance,
            descriptor: record.descriptor,
            owned,
        },
    );
    Ok(PortableCapabilityHandleProjection::Ok {
        handle: replacement,
    })
}

/// Borrow one exact occurrence for the calling V8 generation.
#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_borrow(
    state: &mut OpState,
    #[bigint] instance: u64,
    handle: u32,
) -> Result<PortableCapabilityHandleProjection, deno_error::JsErrorBox> {
    let service_scope = state
        .borrow::<DomainState>()
        .portable_capability_owned
        .get(&handle)
        .map(|rec| rec.descriptor.service.clone());
    match service_scope {
        Some(ref svc) => {
            crate::permissions::check_capability_service_permission(state, "service:call", svc)?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(state, &["service:call"])?;
            return Err(deno_error::JsErrorBox::type_error(
                "stale capability owner handle",
            ));
        }
    }
    let state = state.borrow_mut::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    peek_capability_capacity(state, 1)?;
    let (owned_service, reference) = {
        let owned = state
            .portable_capability_owned
            .get(&handle)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability owner handle"))?;
        if owned.instance != instance {
            return Err(deno_error::JsErrorBox::type_error(
                "capability owner belongs to another V8 instance",
            ));
        }
        match context.borrow_portable_capability(&owned.owned) {
            Ok(reference) => (owned.descriptor.service.clone(), reference),
            Err(error) => {
                return Ok(PortableCapabilityHandleProjection::Error {
                    error: error.into(),
                });
            }
        }
    };
    let result = next_capability_handle(state)?;
    state.insert_portable_capability_ref(
        result.get(),
        PortableCapabilityRefRecord {
            instance,
            service: owned_service,
            reference: Arc::new(reference),
        },
    );
    Ok(PortableCapabilityHandleProjection::Ok { handle: result })
}

#[op2]
#[serde]
pub(crate) async fn op_context_portable_capability_invoke(
    state: Rc<RefCell<OpState>>,
    reference: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableCapabilityInvokeProjection, deno_error::JsErrorBox> {
    let reference_handle = reference;
    let (reference, packet, invocation) = {
        let mut op_state = state.borrow_mut();
        let maybe_service = op_state
            .borrow::<DomainState>()
            .portable_capability_refs
            .get(&reference)
            .map(|record| record.service.clone());
        match maybe_service {
            Some(ref svc) => {
                crate::permissions::check_capability_service_permission(
                    &op_state,
                    "service:call",
                    svc,
                )?;
            }
            None => {
                crate::permissions::check_sandbox_any_domain_active(&op_state, &["service:call"])?;
                return Err(deno_error::JsErrorBox::type_error(
                    "stale capability reference",
                ));
            }
        }
        let packet = ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?;
        let domain = op_state.borrow_mut::<DomainState>();
        let reference = domain
            .portable_capability_refs
            .get(&reference)
            .map(|record| Arc::clone(&record.reference))
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
        let invocation = domain
            .next_portable_capability_invocation
            .checked_add(1)
            .ok_or_else(|| deno_error::JsErrorBox::generic("capability invocation overflow"))?;
        domain.next_portable_capability_invocation = invocation;
        (reference, packet, invocation)
    };
    match reference.invoke(packet).await {
        Ok(packet) => Ok(PortableCapabilityInvokeProjection::Ok {
            packet: PortablePacketProjection::try_from(packet).map_err(crate::v8_host::wire_err)?,
        }),
        Err(error) => {
            let receipt = match &error {
                PortableCapabilityError::Provider(failure) => failure.receipt.clone(),
                _ => None,
            };
            Ok(PortableCapabilityInvokeProjection::Error {
                error: error.into(),
                receipt: Some(
                    receipt
                        .unwrap_or(PortableFailureReceipt {
                            invocation,
                            provider: None,
                            reference: Some(u64::from(reference_handle)),
                        })
                        .into(),
                ),
            })
        }
    }
}

#[op2]
pub(crate) async fn op_context_portable_capability_callback_checkpoint(
    state: Rc<RefCell<OpState>>,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(
        &state.borrow(),
        &["service:call", "service:provide"],
    )?;
    #[cfg(not(feature = "test-support"))]
    {
        Ok(false)
    }
    #[cfg(feature = "test-support")]
    {
        let checkpoint = state
            .borrow_mut()
            .borrow_mut::<DomainState>()
            .portable_capability_callback_checkpoint
            .take();
        let Some(checkpoint) = checkpoint else {
            return Ok(false);
        };
        checkpoint.mark_entered();
        checkpoint.wait_released().await;
        Ok(true)
    }
}

#[op2]
#[serde]
pub(crate) async fn op_context_portable_capability_release(
    state: Rc<RefCell<OpState>>,
    handle: u32,
) -> Result<PortableCapabilityUnitProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(
        &state.borrow(),
        &["service:call", "service:provide"],
    )?;
    let record = state
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .remove_portable_capability_owned(handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability owner handle"))?;
    let _drain_guard = DrainRetiredProvidersOnDrop(Rc::clone(&state));
    match record.owned.release().await {
        Ok(()) => Ok(PortableCapabilityUnitProjection::Ok),
        Err(error) => Ok(PortableCapabilityUnitProjection::Error {
            error: error.into(),
        }),
    }
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_open_stream(
    state: &mut OpState,
    reference: u32,
    initial_credit: u32,
) -> Result<PortableCapabilityStreamProjection, deno_error::JsErrorBox> {
    let maybe_service = state
        .borrow::<DomainState>()
        .portable_capability_refs
        .get(&reference)
        .map(|record| record.service.clone());
    match maybe_service {
        Some(ref svc) => {
            crate::permissions::check_capability_service_permission(state, "service:call", svc)?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(state, &["service:call"])?;
            return Err(deno_error::JsErrorBox::type_error(
                "stale capability reference",
            ));
        }
    }
    let state = state.borrow_mut::<DomainState>();
    let (instance, service, reference) = state
        .portable_capability_refs
        .get(&reference)
        .map(|record| {
            (
                record.instance,
                record.service.clone(),
                Arc::clone(&record.reference),
            )
        })
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
    peek_capability_capacity(state, 2)?;
    let next_pair = state
        .next_portable_stream_pair
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable stream pair overflow"))?;
    let (sender, receiver) = match reference.open_stream(initial_credit as usize) {
        Ok(stream) => stream,
        Err(error) => {
            return Ok(PortableCapabilityStreamProjection::Error {
                error: error.into(),
            });
        }
    };
    let sender_handle = next_capability_handle(state)?.get();
    let receiver_handle = next_capability_handle(state)?.get();
    state.next_portable_stream_pair = next_pair;
    state.insert_portable_capability_sender(
        sender_handle,
        PortableCapabilitySenderRecord {
            instance,
            pair: next_pair,
            service: service.clone(),
            sender: Arc::new(sender),
        },
    );
    state.insert_portable_capability_receiver(
        receiver_handle,
        PortableCapabilityReceiverRecord {
            instance,
            pair: next_pair,
            service,
            receiver: Arc::new(V8StreamReceiver::new(receiver)),
        },
    );
    Ok(PortableCapabilityStreamProjection::Ok {
        sender: sender_handle,
        receiver: receiver_handle,
    })
}

/// Explicitly retire one actor-local borrow representation. Core occurrence
/// authority is unchanged; dropping the representation cannot release its
/// provider-owned occurrence.
#[op2(fast)]
pub(crate) fn op_context_portable_capability_drop_ref(
    state: &mut OpState,
    reference: u32,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(
        state,
        &["service:call", "service:provide"],
    )?;
    state
        .borrow_mut::<DomainState>()
        .remove_portable_capability_ref(reference)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability reference"))?;
    Ok(())
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_snapshot(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> Result<PortableCapabilitySnapshotProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(
        state,
        &["service:call", "service:provide"],
    )?;
    let state = state.borrow_mut::<DomainState>();
    state.drain_retired_capability_providers();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let adapter_providers = state
        .instance_portable_handles
        .get(&instance)
        .map_or(0, |handles| handles.providers.len());
    context
        .portable_capability_snapshot()
        .map(|snapshot| PortableCapabilitySnapshotProjection::new(snapshot, adapter_providers))
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
pub(crate) async fn op_context_portable_capability_wait_checkpoint(
    state: Rc<RefCell<OpState>>,
    #[bigint] instance: u64,
    waiting_senders: u32,
    waiting_receivers: u32,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(
        &state.borrow(),
        &["service:call", "service:provide"],
    )?;
    let context = state
        .borrow()
        .borrow::<DomainState>()
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    context
        .wait_portable_capability_checkpoint(waiting_senders as usize, waiting_receivers as usize)
        .await
        .map(|_| ())
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
#[serde]
pub(crate) async fn op_context_portable_capability_send(
    state: Rc<RefCell<OpState>>,
    sender: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableCapabilityUnitProjection, deno_error::JsErrorBox> {
    let sender = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        let Some(record) = domain.portable_capability_senders.get(&sender) else {
            crate::permissions::check_sandbox_any_domain_active(&state, &["service:call"])?;
            return Err(deno_error::JsErrorBox::type_error(
                "stale capability sender",
            ));
        };
        crate::permissions::check_capability_service_permission(
            &state,
            "service:call",
            &record.service,
        )?;
        Arc::clone(&record.sender)
    };
    match sender
        .send(ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?)
        .await
    {
        Ok(()) => Ok(PortableCapabilityUnitProjection::Ok),
        Err(error) => Ok(PortableCapabilityUnitProjection::Error {
            error: error.into(),
        }),
    }
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_grant(
    state: &mut OpState,
    receiver: u32,
    amount: u32,
) -> Result<PortableCapabilityUnitProjection, deno_error::JsErrorBox> {
    let maybe_service = state
        .borrow::<DomainState>()
        .portable_capability_receivers
        .get(&receiver)
        .map(|record| record.service.clone());
    match maybe_service {
        Some(ref svc) => {
            crate::permissions::check_capability_service_permission(state, "service:call", svc)?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(state, &["service:call"])?;
            return Err(deno_error::JsErrorBox::type_error(
                "stale capability receiver",
            ));
        }
    }
    let state = state.borrow::<DomainState>();
    let receiver = state
        .portable_capability_receivers
        .get(&receiver)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?;
    match receiver.receiver.inner.grant(amount as usize) {
        Ok(()) => Ok(PortableCapabilityUnitProjection::Ok),
        Err(error) => Ok(PortableCapabilityUnitProjection::Error {
            error: error.into(),
        }),
    }
}

#[op2]
#[serde]
pub(crate) async fn op_context_portable_capability_recv(
    state: Rc<RefCell<OpState>>,
    receiver: u32,
) -> Result<PortableCapabilityReceiveProjection, deno_error::JsErrorBox> {
    let receiver = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        let Some(record) = domain.portable_capability_receivers.get(&receiver) else {
            crate::permissions::check_sandbox_any_domain_active(&state, &["service:call"])?;
            return Err(deno_error::JsErrorBox::type_error(
                "stale capability receiver",
            ));
        };
        crate::permissions::check_capability_service_permission(
            &state,
            "service:call",
            &record.service,
        )?;
        Arc::clone(&record.receiver)
    };
    let _gate = receiver
        .receive_gate
        .acquire()
        .await
        .expect("stream receive gate is never closed");
    match receiver.inner.recv_shared().await {
        Ok(Some(packet)) => Ok(PortableCapabilityReceiveProjection::Item {
            packet: PortablePacketProjection::try_from(packet).map_err(crate::v8_host::wire_err)?,
        }),
        Ok(None) => Ok(PortableCapabilityReceiveProjection::Closed),
        Err(error) => Ok(PortableCapabilityReceiveProjection::Error {
            error: error.into(),
        }),
    }
}

fn validate_portable_stream_pair(
    state: &DomainState,
    sender: u32,
    receiver: u32,
) -> Result<(), deno_error::JsErrorBox> {
    let sender_record = state
        .portable_capability_senders
        .get(&sender)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability sender"))?;
    let receiver_record = state
        .portable_capability_receivers
        .get(&receiver)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?;
    if sender_record.instance != receiver_record.instance
        || sender_record.pair != receiver_record.pair
    {
        return Err(deno_error::JsErrorBox::type_error(
            "portable capability stream handles belong to different stream pairs",
        ));
    }
    Ok(())
}

#[cfg(feature = "test-support")]
#[op2]
#[serde]
pub(crate) fn op_context_portable_capability_pair_refusals(
    state: &mut OpState,
) -> Result<PortableStreamPairRefusalProjection, deno_error::JsErrorBox> {
    crate::permissions::deny_in_sandbox(state, "op_context_portable_capability_pair_refusals")?;
    let state = state.borrow::<DomainState>();
    let mut pairs =
        state
            .portable_capability_senders
            .iter()
            .filter_map(|(sender, sender_record)| {
                state
                    .portable_capability_receivers
                    .iter()
                    .find(|(_, receiver)| {
                        receiver.instance == sender_record.instance
                            && receiver.pair == sender_record.pair
                    })
                    .map(|(receiver, _)| (*sender, *receiver))
            });
    let (first_sender, _) = pairs
        .next()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("first live stream pair is absent"))?;
    let (_, second_receiver) = pairs
        .next()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("second live stream pair is absent"))?;
    let cross_pair_rejected = validate_portable_stream_pair(state, first_sender, second_receiver)
        .is_err_and(|error| error.to_string().contains("different stream pairs"));
    let missing_pair_rejected = validate_portable_stream_pair(state, u32::MAX, second_receiver)
        .is_err_and(|error| error.to_string().contains("stale capability sender"));
    Ok(PortableStreamPairRefusalProjection {
        cross_pair_rejected,
        missing_pair_rejected,
    })
}

#[op2]
#[serde]
pub(crate) async fn op_context_portable_capability_close_stream(
    state: Rc<RefCell<OpState>>,
    sender: u32,
    receiver: u32,
) -> Result<PortableCapabilityUnitProjection, deno_error::JsErrorBox> {
    let receiver = {
        let mut state = state.borrow_mut();
        crate::permissions::check_sandbox_any_domain_active(
            &state,
            &["service:call", "service:provide"],
        )?;
        let state = state.borrow_mut::<DomainState>();
        validate_portable_stream_pair(state, sender, receiver)?;
        state.remove_portable_capability_sender(sender);
        state
            .remove_portable_capability_receiver(receiver)
            .expect("stream pair was validated while holding actor state")
            .receiver
    };
    match receiver.inner.close().await {
        Ok(()) => Ok(PortableCapabilityUnitProjection::Ok),
        Err(error) => Ok(PortableCapabilityUnitProjection::Error {
            error: error.into(),
        }),
    }
}

/// Close one transferred receiver half. A transferred sender is an
/// independent move-only claim, so no actor-local pair lookup is involved.
#[op2]
#[serde]
pub(crate) async fn op_context_portable_capability_close_receiver(
    state: Rc<RefCell<OpState>>,
    receiver: u32,
) -> Result<PortableCapabilityUnitProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(
        &state.borrow(),
        &["service:call", "service:provide"],
    )?;
    let receiver = state
        .borrow_mut()
        .borrow_mut::<DomainState>()
        .remove_portable_capability_receiver(receiver)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale capability receiver"))?
        .receiver;
    match receiver.inner.close().await {
        Ok(()) => Ok(PortableCapabilityUnitProjection::Ok),
        Err(error) => Ok(PortableCapabilityUnitProjection::Error {
            error: error.into(),
        }),
    }
}
