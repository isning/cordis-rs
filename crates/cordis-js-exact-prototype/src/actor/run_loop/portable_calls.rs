//! Portable invocation dispatch and completion for the V8 actor.

use super::*;

pub(super) struct PortableCalls<'a> {
    pub(super) runtime: &'a tokio::runtime::Runtime,
    pub(super) isolate: &'a mut JsRuntime,
    pub(super) receiver: &'a mut ActorCommandReceiver,
    pub(super) pending_commands: &'a mut VecDeque<ActorCommand>,
    pub(super) instances: &'a mut BTreeMap<u64, V8PreparedDefinition>,
    pub(super) snapshot: &'a Mutex<SnapshotState>,
    pub(super) domain_control: &'a Mutex<DomainControlState>,
    pub(super) portable_invocations: &'a PortableInvocationRegistry,
    pub(super) next_parked_callback_barrier: &'a Mutex<Option<V8ActorBarrier>>,
    pub(super) portable_event_actor_callback_active: &'a AtomicBool,
    pub(super) owner_lease_live: bool,
}

impl PortableCalls<'_> {
    pub(super) fn dispatch(self, command: ActorCommand) {
        let Self {
            runtime,
            isolate,
            receiver,
            pending_commands,
            instances,
            snapshot,
            domain_control,
            portable_invocations,
            next_parked_callback_barrier,
            portable_event_actor_callback_active,
            owner_lease_live,
        } = self;
        match command {
            ActorCommand::InvokePortable {
                invocation,
                instance,
                provider,
                request,
            } => {
                if !instances.contains_key(&instance) {
                    portable_invocations.complete(
                        invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-provider-stale".into(),
                            message: "V8 provider instance is no longer active".into(),
                            receipt: None,
                            status: None,
                        }),
                    );
                    return;
                }
                let (checkpoint, guest_checkpoint) = instances
                    .get(&instance)
                    .and_then(|definition| match &definition.config.workload {
                        V8Workload::PortableServiceProvider { checkpoint, label } => {
                            Some((checkpoint.clone(), test_guest_provider_checkpoint(label)))
                        }
                        _ => None,
                    })
                    .unwrap_or((None, false));
                if !guest_checkpoint && let Some(checkpoint) = &checkpoint {
                    checkpoint.block_actor();
                }
                let turn = {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                };
                let Some(turn) = turn else {
                    portable_invocations.complete(
                        invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-domain-closing".into(),
                            message: "V8 compatibility domain is closing".into(),
                            receipt: None,
                            status: None,
                        }),
                    );
                    return;
                };
                let mut ancestors = Vec::new();
                let mut cancelled_instances = BTreeSet::new();
                let mut park_ctx = ParkableActorContext {
                    runtime,
                    isolate,
                    receiver,
                    pending_commands,
                    instances,
                    snapshot,
                    owner_lease_live,
                    ancestors: &mut ancestors,
                    cancelled_instances: &mut cancelled_instances,
                    domain_control,
                    portable_invocations,
                    next_parked_callback_barrier,
                };
                let result = drive_parkable_portable_provider_callback(
                    &mut park_ctx,
                    ProviderCallbackTurn {
                        turn,
                        invocation,
                        instance,
                        provider,
                        request,
                        owners: Vec::new(),
                        borrows: Vec::new(),
                        senders: Vec::new(),
                        receivers: Vec::new(),
                    },
                )
                .unwrap_or_else(|error| {
                    Err(PortableServiceFailure {
                        code: "portable/js-provider".into(),
                        message: format!("{error:#}"),
                        receipt: None,
                        status: None,
                    })
                });
                if let Some(trace) = take_recorded_trace(isolate) {
                    let mut snapshot = snapshot.lock();
                    snapshot.last_trace = Some(trace.clone());
                    snapshot.completed_traces.push(trace);
                }
                {
                    let mut snap = snapshot.lock();
                    refresh_actor_domain_snapshot(isolate, &mut snap);
                }
                complete_actor_turn(domain_control, isolate, turn);
                if !guest_checkpoint && let Some(checkpoint) = &checkpoint {
                    checkpoint.mark_cleaned();
                }
                portable_invocations.complete(invocation, result);
            }
            ActorCommand::InvokePortableCapabilities {
                invocation,
                instance,
                provider,
                call,
                owners,
                borrows,
                senders,
                receivers,
            } => {
                if !instances.contains_key(&instance) {
                    portable_invocations.complete(
                        invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-provider-stale".into(),
                            message: "V8 provider instance is no longer active".into(),
                            receipt: None,
                            status: None,
                        }),
                    );
                    return;
                }
                let turn = domain_control.lock().begin_turn(instance);
                let result = if let Some(turn) = turn {
                    match crate::v8_host::install_portable_capability_call(
                        isolate,
                        instance,
                        call,
                        owners,
                        borrows.clone(),
                        senders.clone(),
                        receivers.clone(),
                    ) {
                        Ok((request, owners)) => {
                            let mut ancestors = Vec::new();
                            let mut cancelled_instances = BTreeSet::new();
                            let result = {
                                let mut park_ctx = ParkableActorContext {
                                    runtime,
                                    isolate,
                                    receiver,
                                    pending_commands,
                                    instances,
                                    snapshot,
                                    owner_lease_live,
                                    ancestors: &mut ancestors,
                                    cancelled_instances: &mut cancelled_instances,
                                    domain_control,
                                    portable_invocations,
                                    next_parked_callback_barrier,
                                };
                                drive_parkable_portable_provider_callback(
                                    &mut park_ctx,
                                    ProviderCallbackTurn {
                                        turn,
                                        invocation,
                                        instance,
                                        provider,
                                        request,
                                        owners,
                                        borrows,
                                        senders,
                                        receivers,
                                    },
                                )
                            }
                            .unwrap_or_else(|error| {
                                Err(PortableServiceFailure {
                                    code: "portable/js-provider".into(),
                                    message: format!("{error:#}"),
                                    receipt: None,
                                    status: None,
                                })
                            });
                            {
                                let mut snap = snapshot.lock();
                                refresh_actor_domain_snapshot(isolate, &mut snap);
                            }
                            complete_actor_turn(domain_control, isolate, turn);
                            result
                        }
                        Err(error) => {
                            complete_actor_turn(domain_control, isolate, turn);
                            Err(PortableServiceFailure {
                                code: "portable/js-adapter".into(),
                                message: format!("{error:#}"),
                                receipt: None,
                                status: None,
                            })
                        }
                    }
                } else {
                    Err(PortableServiceFailure {
                        code: "portable/js-domain-closing".into(),
                        message: "V8 compatibility domain is closing".into(),
                        receipt: None,
                        status: None,
                    })
                };
                portable_invocations.complete(invocation, result);
            }
            ActorCommand::InvokePortableEventQuery {
                instance,
                callback,
                args,
                cancelled,
                reply,
            } => {
                #[cfg(feature = "test-support")]
                if instances.get(&instance).is_some_and(|definition| {
                    matches!(
                        &definition.config.workload,
                        V8Workload::PortableEventListener {
                            mode: V8PortableEventListenerMode::ClosedQuery,
                            ..
                        }
                    )
                }) {
                    drop(reply);
                    return;
                }
                let turn = if instances.contains_key(&instance) {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                } else {
                    None
                };
                let result = if let Some(turn) = turn {
                    let checkpoint = instances.get(&instance).and_then(|definition| {
                        match &definition.config.workload {
                            V8Workload::PortableEventListener { checkpoint, .. } => {
                                checkpoint.clone()
                            }
                            _ => None,
                        }
                    });
                    if let Some(checkpoint) = &checkpoint {
                        domain_control
                            .lock()
                            .attach_checkpoint(turn, checkpoint.clone());
                    }
                    portable_event_actor_callback_active.store(true, Ordering::Release);
                    let result = runtime
                        .block_on(evaluate_portable_event_callback(
                            isolate,
                            callback,
                            args,
                            None,
                            cancelled,
                            checkpoint.as_ref(),
                        ))
                        .map_err(|error| {
                            cordis_core::event::PortableQueryFailure::RuntimePanic(format!(
                                "{error:#}"
                            ))
                        })
                        .and_then(|outcome| match outcome {
                            None => {
                                Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                                    "V8 Event listener invocation was cancelled".into(),
                                ))
                            }
                            Some(outcome) => match outcome {
                                crate::v8_host::PortableEventCallbackOutcome::Miss => Ok(None),
                                crate::v8_host::PortableEventCallbackOutcome::Ok(packet) => {
                                    Ok(Some(packet))
                                }
                                crate::v8_host::PortableEventCallbackOutcome::Domain(error) => {
                                    Err(cordis_core::event::PortableQueryFailure::Domain(error))
                                }
                                crate::v8_host::PortableEventCallbackOutcome::RuntimePanic(
                                    diagnostic,
                                ) => Err(cordis_core::event::PortableQueryFailure::RuntimePanic(
                                    diagnostic,
                                )),
                                crate::v8_host::PortableEventCallbackOutcome::Next(_) => {
                                    Err(cordis_core::event::PortableQueryFailure::Domain(
                                        PortableEventFailure {
                                            code: "portable/js-event-protocol".into(),
                                            message: "query listener returned an Around failure"
                                                .into(),
                                        },
                                    ))
                                }
                            },
                        });
                    complete_actor_turn(domain_control, isolate, turn);
                    result
                } else {
                    Err(cordis_core::event::PortableQueryFailure::ExecutorLifecycle(
                        "V8 Event listener instance is no longer active".into(),
                    ))
                };
                portable_event_actor_callback_active.store(false, Ordering::Release);
                #[cfg(feature = "test-support")]
                if result.is_ok() {
                    let mut snap = snapshot.lock();
                    snap.successful_event_query_callbacks =
                        snap.successful_event_query_callbacks.saturating_add(1);
                }
                let _ = reply.send(result);
            }
            ActorCommand::InvokePortableEventAround {
                instance,
                callback,
                args,
                next,
                cancelled,
                reply,
            } => {
                #[cfg(feature = "test-support")]
                if instances.get(&instance).is_some_and(|definition| {
                    matches!(
                        &definition.config.workload,
                        V8Workload::PortableEventListener {
                            mode: V8PortableEventListenerMode::ClosedAround,
                            ..
                        }
                    )
                }) {
                    drop(reply);
                    return;
                }
                let turn = if instances.contains_key(&instance) {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                } else {
                    None
                };
                let result = if let Some(turn) = turn {
                    let checkpoint = instances.get(&instance).and_then(|definition| {
                        match &definition.config.workload {
                            V8Workload::PortableEventListener { checkpoint, .. } => {
                                checkpoint.clone()
                            }
                            _ => None,
                        }
                    });
                    if let Some(checkpoint) = &checkpoint {
                        domain_control
                            .lock()
                            .attach_checkpoint(turn, checkpoint.clone());
                    }
                    portable_event_actor_callback_active.store(true, Ordering::Release);
                    let result = runtime
                        .block_on(evaluate_portable_event_callback(
                            isolate,
                            callback,
                            args,
                            Some(next),
                            cancelled,
                            checkpoint.as_ref(),
                        ))
                        .map_err(|error| PortableAroundFailure::RuntimePanic(format!("{error:#}")));
                    complete_actor_turn(domain_control, isolate, turn);
                    result.and_then(|outcome| match outcome {
                        None => Err(PortableAroundFailure::ExecutorLifecycle(
                            "V8 Event listener invocation was cancelled".into(),
                        )),
                        Some(outcome) => match outcome {
                            crate::v8_host::PortableEventCallbackOutcome::Ok(packet) => Ok(packet),
                            crate::v8_host::PortableEventCallbackOutcome::Domain(error) => {
                                Err(PortableAroundFailure::Domain(error))
                            }
                            crate::v8_host::PortableEventCallbackOutcome::RuntimePanic(
                                diagnostic,
                            ) => Err(PortableAroundFailure::RuntimePanic(diagnostic)),
                            crate::v8_host::PortableEventCallbackOutcome::Next(error) => Err(error),
                            crate::v8_host::PortableEventCallbackOutcome::Miss => {
                                Err(PortableAroundFailure::Domain(PortableEventFailure {
                                    code: "portable/js-event-protocol".into(),
                                    message: "Around listener returned no packet".into(),
                                }))
                            }
                        },
                    })
                } else {
                    Err(PortableAroundFailure::ExecutorLifecycle(
                        "V8 Event listener instance is no longer active".into(),
                    ))
                };
                portable_event_actor_callback_active.store(false, Ordering::Release);
                let _ = reply.send(result);
            }
            _ => unreachable!("non-portable command reached portable dispatcher"),
        }
    }
}
