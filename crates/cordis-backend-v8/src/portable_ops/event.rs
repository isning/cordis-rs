//! Portable Event admission and invocation receipts.

use super::super::*;

/// Dispatch one generated JavaScript query through Core's authoritative EventStore.
#[op2]
#[serde]
pub(crate) async fn op_context_portable_event_query(
    state: Rc<RefCell<OpState>>,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableEventQueryProjection, deno_error::JsErrorBox> {
    let context = {
        let state = state.borrow();
        crate::permissions::check_sandbox_scoped_permission(
            &state,
            "event:emit",
            &descriptor.event,
        )?;
        let domain = state.borrow::<DomainState>();
        let Some(context) = domain
            .foreign_contexts
            .get(&instance)
            .map(|record| record.context.clone())
        else {
            return Ok(PortableEventQueryProjection::Error {
                error: PortableEventErrorProjection::stale(),
            });
        };
        context
    };
    let contract = descriptor.into_core().map_err(crate::v8_host::wire_err)?;
    let packet = ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?;
    match context
        .query_portable(contract, Routing::Unscoped, packet)
        .await
    {
        Ok(QueryOutcome::Miss) => Ok(PortableEventQueryProjection::Miss),
        Ok(QueryOutcome::Answer(packet)) => Ok(PortableEventQueryProjection::Answer {
            packet: PortablePacketProjection::try_from(packet).map_err(crate::v8_host::wire_err)?,
        }),
        Err(error) => {
            let registration = match &error {
                PortableEventDispatchError::Dispatch(DispatchError::Invocation(failure)) => {
                    failure.registration_id().cloned()
                }
                _ => None,
            };
            let mut projection: PortableEventErrorProjection = error.into();
            if let Some(registration) = registration {
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                projection.receipt = retain_event_failure_receipt(domain, instance, registration)?;
            }
            Ok(PortableEventQueryProjection::Error { error: projection })
        }
    }
}

/// Suspend one generated JavaScript waterfall at its invocation-owned guest tail.
#[op2]
#[serde]
pub(crate) async fn op_context_portable_event_waterfall_start(
    state: Rc<RefCell<OpState>>,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableEventWaterfallProjection, deno_error::JsErrorBox> {
    let context = {
        let state = state.borrow();
        crate::permissions::check_sandbox_scoped_permission(
            &state,
            "event:emit",
            &descriptor.event,
        )?;
        let domain = state.borrow::<DomainState>();
        let Some(context) = domain
            .foreign_contexts
            .get(&instance)
            .map(|record| record.context.clone())
        else {
            return Ok(PortableEventWaterfallProjection::Error {
                error: PortableEventErrorProjection::stale(),
            });
        };
        context
    };
    let suspension = context
        .suspend_portable_waterfall(
            descriptor.into_core().map_err(crate::v8_host::wire_err)?,
            Routing::Unscoped,
            ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?,
        )
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    match suspension.drive().await {
        Ok(ForeignPortableWaterfallProgress::Tail(tail)) => {
            let packet = PortablePacketProjection::try_from(tail.args().clone())
                .map_err(crate::v8_host::wire_err)?;
            let maybe_suspension = {
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                if !domain.is_foreign_instance_live(instance) {
                    None
                } else {
                    let id = domain
                        .next_portable_event_waterfall
                        .checked_add(1)
                        .ok_or_else(|| {
                            deno_error::JsErrorBox::generic("portable waterfall identity overflow")
                        })?;
                    domain.next_portable_event_waterfall = id;
                    assert!(
                        domain
                            .insert_portable_event_waterfall(id, instance, tail)
                            .is_none()
                    );
                    Some(id)
                }
            };
            let Some(suspension) = maybe_suspension else {
                return Ok(PortableEventWaterfallProjection::Error {
                    error: PortableEventErrorProjection::stale(),
                });
            };
            Ok(PortableEventWaterfallProjection::Tail { suspension, packet })
        }
        Ok(ForeignPortableWaterfallProgress::Complete(packet)) => {
            Ok(PortableEventWaterfallProjection::Complete {
                packet: PortablePacketProjection::try_from(packet)
                    .map_err(crate::v8_host::wire_err)?,
            })
        }
        Err(error) => Ok(PortableEventWaterfallProjection::Error {
            error: error.into(),
        }),
    }
}

/// Resume one exact suspended JavaScript waterfall after its generated tail ran.
#[op2]
#[serde]
pub(crate) async fn op_context_portable_event_waterfall_resume(
    state: Rc<RefCell<OpState>>,
    suspension: u32,
    #[serde] outcome: PortableWaterfallTailOutcomeProjection,
) -> Result<PortableEventWaterfallProjection, deno_error::JsErrorBox> {
    enum ValidatedWaterfallOutcome {
        Result(Result<ValuePacket, PortableEventFailure>),
        Next(PortableAroundFailure),
        Panic(String),
    }

    let (tail, validated_outcome) = {
        let mut state = state.borrow_mut();
        crate::permissions::check_sandbox_any_domain_active(&state, &["event:emit"])?;
        let domain = state.borrow_mut::<DomainState>();
        if !domain.portable_event_waterfalls.contains_key(&suspension) {
            return Ok(PortableEventWaterfallProjection::Error {
                error: PortableEventErrorProjection {
                    kind: "adapter",
                    message: "portable waterfall suspension is stale or already resumed".into(),
                    code: Some("portable/already-used".into()),
                    diagnostic: "opaque waterfall suspension was already consumed".into(),
                    receipt: None,
                },
            });
        }
        let validated_outcome = match outcome {
            PortableWaterfallTailOutcomeProjection::Ok { packet } => {
                ValidatedWaterfallOutcome::Result(Ok(
                    ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?
                ))
            }
            PortableWaterfallTailOutcomeProjection::Error { code, message } => {
                ValidatedWaterfallOutcome::Result(Err(PortableEventFailure { code, message }))
            }
            PortableWaterfallTailOutcomeProjection::Next { receipt } => {
                let Some(&(owner_invocation, owner_instance, _)) =
                    domain.portable_event_next_failures.get(&receipt)
                else {
                    return Err(deno_error::JsErrorBox::type_error(
                        "stale portable Event Next failure receipt",
                    ));
                };
                if domain.portable_event_active_invocation != Some(owner_invocation)
                    || !domain.is_foreign_instance_live(owner_instance)
                {
                    return Err(deno_error::JsErrorBox::type_error(
                        "stale portable Event Next failure receipt",
                    ));
                }
                let (_, _, failure) = domain
                    .remove_portable_event_next_failure(receipt)
                    .expect("receipt verified above");
                ValidatedWaterfallOutcome::Next(failure)
            }
            PortableWaterfallTailOutcomeProjection::Panic { diagnostic } => {
                ValidatedWaterfallOutcome::Panic(diagnostic)
            }
        };
        let tail = domain
            .remove_portable_event_waterfall(suspension)
            .expect("suspension presence verified above");
        (tail, validated_outcome)
    };
    let outcome = match validated_outcome {
        ValidatedWaterfallOutcome::Result(outcome) => outcome,
        ValidatedWaterfallOutcome::Next(failure) => {
            return match failure {
                PortableAroundFailure::Invocation(failure) => {
                    match tail.1.resume_invocation(failure).await {
                        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                            packet: PortablePacketProjection::try_from(packet)
                                .map_err(crate::v8_host::wire_err)?,
                        }),
                        Err(error) => Ok(PortableEventWaterfallProjection::Error {
                            error: project_waterfall_error(&state, tail.0, error)?,
                        }),
                    }
                }
                PortableAroundFailure::Domain(domain) => match tail.1.resume(Err(domain)).await {
                    Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                        packet: PortablePacketProjection::try_from(packet)
                            .map_err(crate::v8_host::wire_err)?,
                    }),
                    Err(error) => Ok(PortableEventWaterfallProjection::Error {
                        error: project_waterfall_error(&state, tail.0, error)?,
                    }),
                },
                PortableAroundFailure::RuntimePanic(diagnostic)
                | PortableAroundFailure::ExecutorLifecycle(diagnostic) => {
                    match tail.1.resume_panic(diagnostic).await {
                        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                            packet: PortablePacketProjection::try_from(packet)
                                .map_err(crate::v8_host::wire_err)?,
                        }),
                        Err(error) => Ok(PortableEventWaterfallProjection::Error {
                            error: project_waterfall_error(&state, tail.0, error)?,
                        }),
                    }
                }
            };
        }
        ValidatedWaterfallOutcome::Panic(diagnostic) => {
            return match tail.1.resume_panic(diagnostic).await {
                Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
                    packet: PortablePacketProjection::try_from(packet)
                        .map_err(crate::v8_host::wire_err)?,
                }),
                Err(error) => Ok(PortableEventWaterfallProjection::Error {
                    error: project_waterfall_error(&state, tail.0, error)?,
                }),
            };
        }
    };
    match tail.1.resume(outcome).await {
        Ok(packet) => Ok(PortableEventWaterfallProjection::Complete {
            packet: PortablePacketProjection::try_from(packet).map_err(crate::v8_host::wire_err)?,
        }),
        Err(error) => Ok(PortableEventWaterfallProjection::Error {
            error: project_waterfall_error(&state, tail.0, error)?,
        }),
    }
}

#[op2(fast)]
pub(crate) fn op_context_portable_event_consume_failure_receipt(
    state: &mut OpState,
    #[bigint] instance: u64,
    receipt: u32,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let domain = state.borrow_mut::<DomainState>();
    let Some(&(owner, _)) = domain.event_failure_receipts.get(&receipt) else {
        return Ok(false);
    };
    if owner != instance {
        return Ok(false);
    }
    let (_, identity) = domain
        .remove_event_failure_receipt(receipt)
        .expect("verified receipt owner");
    domain.last_consumed_event_failure_receipt = Some((receipt, identity));
    Ok(true)
}

fn register_portable_event_callback(
    op_state: &mut OpState,
    instance: u64,
    descriptor: PortableEventContractProjection,
    callback: v8::Global<v8::Function>,
    kind: PortableEventCallbackKind,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(
        op_state,
        "event:subscribe",
        &descriptor.event,
    )?;
    let event_name = descriptor.event.clone();
    let state = op_state.borrow_mut::<DomainState>();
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
                "portable JavaScript Event listeners require the V8 actor",
            ));
        }
    };
    #[cfg(feature = "test-support")]
    let commands = if state
        .portable_event_unavailable_instances
        .contains(&instance)
    {
        let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
        drop(receiver);
        commands
    } else {
        commands
    };
    let contract = descriptor.into_core().map_err(crate::v8_host::wire_err)?;
    let actor_callback_active = state
        .portable_event_actor_callback_active
        .clone()
        .ok_or_else(|| deno_error::JsErrorBox::generic("V8 Event actor state is absent"))?;
    let registration_handle = state
        .next_portable_event_registration
        .checked_add(1)
        .ok_or_else(|| {
            deno_error::JsErrorBox::generic("portable Event registration handle overflow")
        })?;
    let callback_id = state
        .next_portable_event_callback
        .checked_add(1)
        .ok_or_else(|| {
            deno_error::JsErrorBox::generic("portable Event callback handle overflow")
        })?;
    let registration = match kind {
        PortableEventCallbackKind::Query => context.on_portable_query(
            contract,
            Arc::new(V8PortableEventQueryEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
        PortableEventCallbackKind::Observer => context.on_portable_observer(
            contract,
            Arc::new(V8PortableEventQueryEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
        PortableEventCallbackKind::Mapper => context.on_portable_mapper(
            contract,
            Arc::new(V8PortableEventQueryEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
        PortableEventCallbackKind::Around => context.on_portable_around(
            contract,
            Arc::new(V8PortableEventAroundEndpoint {
                instance,
                callback: callback_id,
                commands,
                actor_callback_active,
            }),
            ListenerOptions::default(),
        ),
    };
    match registration {
        Ok(registration) => {
            state.next_portable_event_registration = registration_handle;
            state.next_portable_event_callback = callback_id;
            let previous_cb = state.insert_portable_event_callback(
                callback_id,
                PortableEventCallbackRecord {
                    instance,
                    callback,
                    registration: Some(registration.correlation_id()),
                },
            );
            assert!(
                previous_cb.is_none(),
                "portable Event callback handle collision"
            );
            let previous_reg = state.insert_portable_event_registration(
                registration_handle,
                PortableEventRegistrationRecord {
                    instance,
                    callback: callback_id,
                    event: event_name,
                    registration: Some(registration),
                },
            );
            assert!(
                previous_reg.is_none(),
                "portable Event registration handle collision"
            );
            Ok(PortableEventRegistrationProjection::Ok {
                registration: registration_handle,
            })
        }
        Err(error) => {
            let projection = match error {
                ForeignEventRegistrationError::StaleGeneration
                | ForeignEventRegistrationError::Registration(
                    ListenerRegistrationError::InactiveContext,
                ) => PortableEventErrorProjection::stale(),
                ForeignEventRegistrationError::Registration(
                    ListenerRegistrationError::EventContractMismatch { event },
                ) => PortableEventErrorProjection {
                    kind: "contractMismatch",
                    message: format!(
                        "event `{event}` is already bound to an incompatible contract"
                    ),
                    code: None,
                    diagnostic: format!(
                        "event `{event}` is already bound to an incompatible contract"
                    ),
                    receipt: None,
                },
                other => PortableEventErrorProjection {
                    kind: "registration",
                    message: other.to_string(),
                    code: None,
                    diagnostic: other.to_string(),
                    receipt: None,
                },
            };
            Ok(PortableEventRegistrationProjection::Error { error: projection })
        }
    }
}

#[op2]
#[string]
pub(crate) fn op_context_portable_event_registration_remove(
    state: &mut OpState,
    #[bigint] instance: u64,
    registration: u32,
) -> Result<String, deno_error::JsErrorBox> {
    let maybe_event = state
        .borrow::<DomainState>()
        .portable_event_registrations
        .get(&registration)
        .map(|rec| rec.event.clone());
    match maybe_event {
        Some(ref event) => {
            crate::permissions::check_sandbox_scoped_permission(state, "event:subscribe", event)?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(state, &["event:subscribe"])?;
            return Ok("staleRegistration".into());
        }
    }
    let domain = state.borrow_mut::<DomainState>();
    let is_live = domain.foreign_contexts.contains_key(&instance);
    let Some(record) = domain.portable_event_registrations.get_mut(&registration) else {
        return Ok("staleRegistration".into());
    };
    if record.instance != instance || !is_live {
        return Ok("staleRegistration".into());
    }
    let callback = record.callback;
    let Some(control) = record.registration.take() else {
        return Ok("alreadyRemoved".into());
    };
    let removed = control.remove();
    domain.remove_portable_event_callback(callback);
    if removed {
        Ok("removed".into())
    } else {
        Ok("staleRegistration".into())
    }
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_event_on_query(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state,
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Query,
    )
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_event_on_observer(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state,
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Observer,
    )
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_event_on_mapper(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state,
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Mapper,
    )
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_event_on_around(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableEventContractProjection,
    #[scoped] callback: v8::Global<v8::Function>,
) -> Result<PortableEventRegistrationProjection, deno_error::JsErrorBox> {
    register_portable_event_callback(
        state,
        instance,
        descriptor,
        callback,
        PortableEventCallbackKind::Around,
    )
}

/// Publish one generated JavaScript callback through Core's authoritative
/// portable Service occurrence. The actor command is only the executor
/// adapter; Core remains the publication and callback-lifecycle authority.
#[op2]
pub(crate) fn op_context_portable_event_dispatcher_set(
    state: &mut OpState,
    #[scoped] dispatcher: v8::Global<v8::Function>,
) -> Result<(), deno_error::JsErrorBox> {
    let slot = &mut state.borrow_mut::<DomainState>().portable_event_dispatcher;
    if slot.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "portable Event dispatcher installed twice",
        ));
    }
    *slot = Some(dispatcher);
    Ok(())
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_event_take(
    state: &mut OpState,
) -> Result<PortableEventInvocationProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let domain = state.borrow_mut::<DomainState>();
    let invocation = domain
        .portable_event_invocation
        .take()
        .ok_or_else(|| deno_error::JsErrorBox::type_error("portable Event invocation is absent"))?;
    domain.portable_event_active_invocation = Some(invocation.invocation);
    Ok(invocation)
}

#[op2]
pub(crate) fn op_context_portable_event_callback(
    state: &mut OpState,
    callback: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let domain = state.borrow_mut::<DomainState>();
    domain.portable_event_active_callback = Some(callback);
    domain
        .portable_event_callbacks
        .get(&callback)
        .map(|callback| callback.callback.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale portable Event callback handle"))
}

#[op2(fast)]
pub(crate) fn op_context_portable_event_checkpoint(
    state: &mut OpState,
) -> Result<bool, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let domain = state.borrow::<DomainState>();
    let Some(callback) = domain.portable_event_active_callback else {
        return Ok(false);
    };
    let Some(instance) = domain
        .portable_event_callbacks
        .get(&callback)
        .map(|callback| callback.instance)
    else {
        return Ok(false);
    };
    let Some(checkpoint) = domain.portable_event_checkpoints.get(&instance) else {
        return Ok(false);
    };
    checkpoint.mark_entered();
    Ok(true)
}

#[op2(fast)]
#[cfg(feature = "test-support")]
pub(crate) fn op_context_portable_pending_provider_checkpoint(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> bool {
    let domain = state.borrow::<DomainState>();
    let Some(checkpoint) = domain.portable_event_checkpoints.get(&instance) else {
        return false;
    };
    checkpoint.mark_entered();
    true
}

#[op2(fast)]
#[cfg(feature = "test-support")]
pub(crate) fn op_context_portable_waterfall_checkpoint(
    state: &mut OpState,
    #[bigint] instance: u64,
) -> bool {
    let domain = state.borrow::<DomainState>();
    let Some(checkpoint) = domain.portable_event_checkpoints.get(&instance) else {
        return false;
    };
    if let Some(invocations) = &domain.portable_invocations {
        invocations.snapshot.lock().live_portable_event_waterfalls =
            domain.portable_event_waterfalls.len();
    }
    checkpoint.block_actor();
    true
}

#[op2(fast)]
#[cfg(feature = "test-support")]
pub(crate) fn op_t109_guest_checkpoint(state: &mut OpState) -> bool {
    let domain = state.borrow::<DomainState>();
    let Some(checkpoint) = &domain.t109_guest_checkpoint else {
        return false;
    };
    checkpoint.mark_entered();
    true
}

#[op2]
#[serde]
pub(crate) fn op_context_portable_event_finish(
    state: &mut OpState,
    invocation: u32,
    #[serde] outcome: PortableEventCallbackOutcomeProjection,
) -> Result<(), deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let domain = state.borrow_mut::<DomainState>();
    if domain.portable_event_active_invocation != Some(invocation) {
        return Ok(());
    }
    if let Some(callback) = domain.portable_event_active_callback
        && let Some(owner_instance) = domain
            .portable_event_callbacks
            .get(&callback)
            .map(|rec| rec.instance)
        && !domain.is_foreign_instance_live(owner_instance)
    {
        return Ok(());
    }
    if domain.portable_event_outcome.is_some() {
        return Err(deno_error::JsErrorBox::generic(
            "portable Event invocation completed twice",
        ));
    }
    let outcome = match outcome {
        PortableEventCallbackOutcomeProjection::Miss => PortableEventCallbackOutcome::Miss,
        PortableEventCallbackOutcomeProjection::Ok { packet } => PortableEventCallbackOutcome::Ok(
            ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?,
        ),
        PortableEventCallbackOutcomeProjection::Error { code, message } => {
            PortableEventCallbackOutcome::Domain(PortableEventFailure { code, message })
        }
        PortableEventCallbackOutcomeProjection::Panic { diagnostic } => {
            PortableEventCallbackOutcome::RuntimePanic(diagnostic)
        }
        PortableEventCallbackOutcomeProjection::Next { receipt } => {
            let Some(&(owner_invocation, owner_instance, _)) =
                domain.portable_event_next_failures.get(&receipt)
            else {
                return Err(deno_error::JsErrorBox::type_error(
                    "stale portable Event Next failure receipt",
                ));
            };
            if owner_invocation != invocation || !domain.is_foreign_instance_live(owner_instance) {
                return Err(deno_error::JsErrorBox::type_error(
                    "stale portable Event Next failure receipt",
                ));
            }
            let (_, _, failure) = domain
                .remove_portable_event_next_failure(receipt)
                .expect("receipt verified above");
            PortableEventCallbackOutcome::Next(failure)
        }
    };
    domain.portable_event_outcome = Some(outcome);
    Ok(())
}

#[op2]
#[serde]
pub(crate) async fn op_context_portable_event_next(
    state: Rc<RefCell<OpState>>,
    next: u32,
    #[serde] packet: PortablePacketProjection,
) -> Result<PortableEventNextProjection, deno_error::JsErrorBox> {
    let (owner_invocation, owner_instance, capability) = {
        let state = state.borrow();
        crate::permissions::check_sandbox_any_domain_active(
            &state,
            &["event:emit", "event:subscribe"],
        )?;
        let domain = state.borrow::<DomainState>();
        let &(owner_invocation, owner_instance, ref capability) =
            domain.portable_event_next.get(&next).ok_or_else(|| {
                deno_error::JsErrorBox::type_error("stale portable Event Next handle")
            })?;
        if domain.portable_event_active_invocation != Some(owner_invocation)
            || domain.portable_event_active_next != Some(next)
            || !domain.is_foreign_instance_live(owner_instance)
        {
            return Err(deno_error::JsErrorBox::type_error(
                "stale portable Event Next handle",
            ));
        }
        (owner_invocation, owner_instance, capability.clone())
    };
    let packet = ValuePacket::try_from(packet).map_err(crate::v8_host::wire_err)?;
    match capability.call(packet).await {
        Ok(packet) => Ok(PortableEventNextProjection::Ok {
            packet: PortablePacketProjection::try_from(packet).map_err(crate::v8_host::wire_err)?,
        }),
        Err(PortableNextError::AlreadyUsed) => Ok(PortableEventNextProjection::Error {
            error: PortableEventErrorProjection {
                kind: "nextAlreadyUsed",
                message: "portable Event continuation was already used".into(),
                code: None,
                diagnostic: "portable Event continuation was already used".into(),
                receipt: None,
            },
            receipt: None,
        }),
        Err(PortableNextError::InvalidPacket(error)) => Ok(PortableEventNextProjection::Error {
            error: PortableEventErrorProjection {
                kind: "invalidPacket",
                message: error.to_string(),
                code: None,
                diagnostic: error.to_string(),
                receipt: None,
            },
            receipt: None,
        }),
        Err(PortableNextError::Invocation(failure)) => {
            let projection = if let Some(domain) = failure.portable_failure() {
                PortableEventErrorProjection {
                    kind: "listenerDomain",
                    message: domain.message.clone(),
                    code: Some(domain.code.clone()),
                    diagnostic: failure.diagnostic().into(),
                    receipt: None,
                }
            } else {
                PortableEventErrorProjection {
                    kind: "downstreamInvocation",
                    message: failure.to_string(),
                    code: None,
                    diagnostic: failure.diagnostic().into(),
                    receipt: None,
                }
            };
            let receipt = {
                let mut state = state.borrow_mut();
                let domain = state.borrow_mut::<DomainState>();
                if domain.portable_event_active_invocation == Some(owner_invocation)
                    && domain.portable_event_active_next == Some(next)
                    && domain.is_foreign_instance_live(owner_instance)
                {
                    let receipt = domain
                        .next_portable_event_next_failure
                        .checked_add(1)
                        .ok_or_else(|| {
                            deno_error::JsErrorBox::generic("Next failure receipt overflow")
                        })?;
                    domain.next_portable_event_next_failure = receipt;
                    let previous = domain.insert_portable_event_next_failure(
                        receipt,
                        owner_invocation,
                        owner_instance,
                        PortableAroundFailure::Invocation(failure),
                    );
                    assert!(previous.is_none(), "Next failure receipt collision");
                    Some(receipt)
                } else {
                    None
                }
            };
            Ok(PortableEventNextProjection::Error {
                error: projection,
                receipt,
            })
        }
        Err(error) => Ok(PortableEventNextProjection::Error {
            error: PortableEventErrorProjection {
                kind: "next",
                message: error.to_string(),
                code: None,
                diagnostic: error.to_string(),
                receipt: None,
            },
            receipt: None,
        }),
    }
}
