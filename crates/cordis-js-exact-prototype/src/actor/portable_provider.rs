//! Guest provider callbacks and their parked, cancellable actor turns.

use super::*;

#[derive(Clone, Copy, Debug, thiserror::Error)]
enum ParkedProviderStop {
    #[error("parked portable provider execution interrupted")]
    Interrupt,
    #[error("portable provider stopped for actor shutdown")]
    Shutdown,
    #[error("portable provider stopped for instance close")]
    Close,
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keeps the callback request and each ordered authority projection explicit."
)]
fn prepare_portable_provider_callback(
    isolate: &mut JsRuntime,
    invocation: u64,
    instance: u64,
    provider: u32,
    request: ValuePacket,
    owners: Vec<crate::v8_host::PortableCapabilityOwnerProjection>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
) -> anyhow::Result<v8::Global<v8::Function>> {
    let request = crate::v8_host::PortablePacketProjection::try_from(request)?;
    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    let dispatcher = domain
        .portable_provider_dispatcher
        .clone()
        .ok_or_else(|| anyhow::anyhow!("portable provider dispatcher is absent"))?;
    if domain.portable_provider_invocation.is_some() {
        anyhow::bail!("portable provider invocation slot is occupied");
    }
    domain.portable_provider_invocation =
        Some(crate::v8_host::PortableProviderInvocationProjection {
            invocation: invocation.to_string(),
            instance: instance.to_string(),
            provider,
            request,
            owners,
            borrows,
            senders,
            receivers,
        });
    Ok(dispatcher)
}

fn finish_portable_provider_callback<E>(
    isolate: &mut JsRuntime,
    invocation: u64,
    dispatched: Result<v8::Global<v8::Value>, E>,
) -> anyhow::Result<Result<ValuePacket, PortableServiceFailure>>
where
    E: std::fmt::Display,
{
    isolate
        .op_state()
        .borrow_mut()
        .borrow_mut::<crate::v8_host::DomainState>()
        .portable_provider_invocation
        .take();
    let outcome = take_portable_provider_outcome(isolate, invocation);
    dispatched
        .map_err(|error| anyhow::anyhow!("evaluate portable provider invocation: {error}"))?;
    outcome.ok_or_else(|| anyhow::anyhow!("portable provider produced no outcome"))
}

type PortableProviderCall =
    std::pin::Pin<Box<dyn Future<Output = anyhow::Result<v8::Global<v8::Value>>>>>;

pub(super) struct ParkedPortableProvider {
    turn: u64,
    invocation: u64,
    instance: u64,
    provider: u32,
    cancelled: tokio::sync::watch::Receiver<bool>,
    call: Option<PortableProviderCall>,
}

fn cancelled_provider() -> PortableServiceFailure {
    PortableServiceFailure {
        code: "portable/js-provider-cancelled".into(),
        message: "V8 provider invocation was cancelled".into(),
        receipt: None,
        status: None,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "The actor loop lends its isolate, queue, and admission state separately."
)]
pub(super) fn drive_parkable_portable_provider_callback(
    runtime: &tokio::runtime::Runtime,
    isolate: &mut JsRuntime,
    receiver: &mut ActorCommandReceiver,
    pending_commands: &mut VecDeque<ActorCommand>,
    instances: &mut BTreeMap<u64, V8PreparedDefinition>,
    snapshot: &Mutex<SnapshotState>,
    owner_lease_live: bool,
    ancestors: &mut Vec<ParkedPortableProvider>,
    cancelled_instances: &mut BTreeSet<u64>,
    domain_control: &Mutex<DomainControlState>,
    portable_invocations: &PortableInvocationRegistry,
    _next_parked_callback_barrier: &Mutex<Option<V8ActorBarrier>>,
    turn: u64,
    invocation: u64,
    instance: u64,
    provider: u32,
    request: ValuePacket,
    owners: Vec<crate::v8_host::PortableCapabilityOwnerProjection>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
) -> anyhow::Result<Result<ValuePacket, PortableServiceFailure>> {
    let mut cancelled = portable_invocations.cancellation(invocation);
    let dispatcher = prepare_portable_provider_callback(
        isolate, invocation, instance, provider, request, owners, borrows, senders, receivers,
    )?;
    if *cancelled.borrow() {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::v8_host::DomainState>()
            .portable_provider_invocation
            .take();
        return Ok(Err(cancelled_provider()));
    }
    // call enters V8 synchronously. The watch read above is the admission point.
    #[cfg(feature = "test-support")]
    if !ancestors.is_empty()
        && let Some(checkpoint) = _next_parked_callback_barrier.lock().take()
    {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
        assert!(
            domain
                .portable_capability_callback_checkpoint
                .replace(checkpoint)
                .is_none(),
            "nested callback checkpoint already armed"
        );
    }
    let entered = isolate.call(&dispatcher);
    let mut call: PortableProviderCall = Box::pin(async { entered.await.map_err(Into::into) });
    let mut event_loop_complete = false;
    loop {
        #[allow(
            clippy::large_enum_variant,
            reason = "Moves a queued actor command directly through the polling loop without allocating."
        )]
        enum ParkedProgress {
            Cancelled,
            AncestorCancelled(usize),
            Settled(anyhow::Result<v8::Global<v8::Value>>),
            EventLoop(anyhow::Result<()>),
            Command(Option<ActorCommand>),
        }
        let progress = runtime.block_on(async {
            use futures::stream::{FuturesUnordered, StreamExt as _};
            let mut parked_cancellations = ancestors.iter_mut().enumerate().filter_map(|(index, frame)| {
                frame.call.as_ref()?;
                Some(async move {
                    let _ = frame.cancelled.wait_for(|cancelled| *cancelled).await;
                    index
                })
            }).collect::<FuturesUnordered<_>>();
            tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => ParkedProgress::Cancelled,
                Some(index) = parked_cancellations.next() => ParkedProgress::AncestorCancelled(index),
                settled = &mut call => ParkedProgress::Settled(settled),
                event = isolate.run_event_loop(Default::default()), if !event_loop_complete => {
                    ParkedProgress::EventLoop(event.map_err(Into::into))
                }
                command = receiver.recv() => ParkedProgress::Command(command),
            }
        });
        let command = match progress {
            ParkedProgress::Cancelled => {
                drop(call);
                isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::v8_host::DomainState>()
                    .portable_provider_invocation
                    .take();
                take_portable_provider_outcome(isolate, invocation);
                return Ok(Err(cancelled_provider()));
            }
            ParkedProgress::AncestorCancelled(index) => {
                let frame = &mut ancestors[index];
                drop(frame.call.take());
                cancelled_instances.insert(frame.instance);
                take_portable_provider_outcome(isolate, frame.invocation);
                let acknowledgement = {
                    let mut control = domain_control.lock();
                    let index = control
                        .parked
                        .iter()
                        .position(|turn| turn.turn == frame.turn)
                        .expect("parked provider owns its turn");
                    control.parked.remove(index).interrupt_ack
                };
                if let Some(acknowledgement) = acknowledgement {
                    let _ = acknowledgement.send(());
                }
                let mut failure = cancelled_provider();
                failure.receipt = Some(PortableFailureReceipt {
                    invocation: frame.invocation,
                    provider: Some(u64::from(frame.provider)),
                    reference: None,
                });
                portable_invocations.complete(frame.invocation, Err(failure));
                continue;
            }
            ParkedProgress::Settled(settled) => {
                return finish_portable_provider_callback(isolate, invocation, settled);
            }
            ParkedProgress::EventLoop(Err(error)) => {
                return finish_portable_provider_callback(isolate, invocation, Err(error));
            }
            ParkedProgress::EventLoop(Ok(())) => {
                event_loop_complete = true;
                continue;
            }
            ParkedProgress::Command(Some(command)) => command,
            ParkedProgress::Command(None) => {
                anyhow::bail!("V8 actor command queue closed while turn was parked")
            }
        };
        match command {
            ActorCommand::InvokePortable {
                invocation: nested_invocation,
                instance: nested_instance,
                provider: nested_provider,
                request: nested_request,
            } if instances.contains_key(&nested_instance) => {
                let nested_turn = {
                    let mut control = domain_control.lock();
                    if !control.park_turn(turn) {
                        anyhow::bail!("portable provider turn could not be parked exactly");
                    }
                    let nested = control.begin_turn(nested_instance);
                    if nested.is_none() {
                        assert!(
                            control.resume_turn(turn),
                            "refused nesting must restore the outer turn"
                        );
                    }
                    nested
                };
                let Some(nested_turn) = nested_turn else {
                    portable_invocations.complete(
                        nested_invocation,
                        Err(PortableServiceFailure {
                            code: "portable/js-domain-closing".into(),
                            message: "V8 compatibility domain refused the nested turn".into(),
                            receipt: None,
                            status: None,
                        }),
                    );
                    continue;
                };
                ancestors.push(ParkedPortableProvider {
                    turn,
                    invocation,
                    instance,
                    provider,
                    cancelled,
                    call: Some(call),
                });
                let nested = drive_parkable_portable_provider_callback(
                    runtime,
                    isolate,
                    receiver,
                    pending_commands,
                    instances,
                    snapshot,
                    owner_lease_live,
                    ancestors,
                    cancelled_instances,
                    domain_control,
                    portable_invocations,
                    _next_parked_callback_barrier,
                    nested_turn,
                    nested_invocation,
                    nested_instance,
                    nested_provider,
                    nested_request,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                );
                let stop = nested
                    .as_ref()
                    .err()
                    .and_then(|error| error.downcast_ref::<ParkedProviderStop>())
                    .copied();
                let mut nested = nested.unwrap_or_else(|error| {
                    Err(PortableServiceFailure {
                        code: "portable/js-provider".into(),
                        message: format!("{error:#}"),
                        receipt: None,
                        status: None,
                    })
                });
                if let Err(failure) = &mut nested {
                    failure.receipt = Some(PortableFailureReceipt {
                        invocation: nested_invocation,
                        provider: Some(u64::from(nested_provider)),
                        reference: None,
                    });
                }
                complete_actor_turn(domain_control, isolate, nested_turn);
                portable_invocations.complete(nested_invocation, nested);
                let frame = ancestors.pop().expect("one ancestor per nested call");
                let Some(resumed) = frame.call else {
                    return match stop {
                        Some(stop) => Err(stop.into()),
                        None => Ok(Err(cancelled_provider())),
                    };
                };
                cancelled = frame.cancelled;
                call = resumed;
                if !domain_control.lock().resume_turn(turn) {
                    anyhow::bail!("portable provider turn could not be resumed exactly");
                }
                if let Some(stop) = stop {
                    take_portable_provider_outcome(isolate, invocation);
                    return Err(stop.into());
                }
                event_loop_complete = false;
            }
            ActorCommand::InvokePortableCapabilities {
                invocation: nested_invocation,
                ..
            } => {
                portable_invocations.complete(
                    nested_invocation,
                    Err(PortableServiceFailure {
                        code: "portable/js-nested-capability-recursion".into(),
                        message: "nested claim-bearing V8 recursion is unsupported".into(),
                        receipt: None,
                        status: None,
                    }),
                );
            }
            ActorCommand::InterruptTurn => {
                return Err(ParkedProviderStop::Interrupt.into());
            }
            command @ ActorCommand::Shutdown { .. } => {
                pending_commands.push_front(command);
                return Err(ParkedProviderStop::Shutdown.into());
            }
            command @ ActorCommand::Close {
                instance: closing, ..
            } if closing == instance
                || ancestors
                    .iter()
                    .any(|frame| frame.instance == closing && frame.call.is_some()) =>
            {
                pending_commands.push_front(command);
                return Err(ParkedProviderStop::Close.into());
            }
            ActorCommand::Close {
                instance: closing,
                reply,
            } if cancelled_instances.remove(&closing) => {
                let guest_available = !domain_control.lock().interrupted();
                let result = close_actor_instance(
                    runtime,
                    isolate,
                    instances,
                    snapshot,
                    owner_lease_live,
                    closing,
                    guest_available,
                );
                let _ = reply.send(result);
                event_loop_complete = false;
            }
            command => pending_commands.push_back(command),
        }
    }
}
