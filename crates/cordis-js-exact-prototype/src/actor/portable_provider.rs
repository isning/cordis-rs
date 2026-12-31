//! Guest provider callbacks and their parked, cancellable actor turns.

use super::*;
use futures::stream::{FuturesUnordered, StreamExt as _};
use tokio::runtime as tokio_rt;

#[derive(Clone, Copy, Debug, thiserror::Error)]
enum ParkedProviderStop {
    #[error("parked portable provider execution interrupted")]
    Interrupt,
    #[error("portable provider stopped for actor shutdown")]
    Shutdown,
    #[error("portable provider stopped for instance close")]
    Close,
}

pub(super) struct ProviderCallbackTurn {
    pub(super) turn: u64,
    pub(super) invocation: u64,
    pub(super) instance: u64,
    pub(super) provider: u32,
    pub(super) request: ValuePacket,
    pub(super) owners: Vec<crate::v8_host::PortableCapabilityOwnerProjection>,
    pub(super) borrows: Vec<u32>,
    pub(super) senders: Vec<u32>,
    pub(super) receivers: Vec<u32>,
}

pub(super) struct ParkableActorContext<'a> {
    pub(super) runtime: &'a tokio_rt::Runtime,
    pub(super) isolate: &'a mut JsRuntime,
    pub(super) receiver: &'a mut ActorCommandReceiver,
    pub(super) pending_commands: &'a mut VecDeque<ActorCommand>,
    pub(super) instances: &'a mut BTreeMap<u64, V8PreparedDefinition>,
    pub(super) snapshot: &'a Mutex<SnapshotState>,
    pub(super) owner_lease_live: bool,
    pub(super) ancestors: &'a mut Vec<ParkedPortableProvider>,
    pub(super) cancelled_instances: &'a mut BTreeSet<u64>,
    pub(super) domain_control: &'a Mutex<DomainControlState>,
    pub(super) portable_invocations: &'a PortableInvocationRegistry,
    pub(super) next_parked_callback_barrier: &'a Mutex<Option<V8ActorBarrier>>,
}

fn prepare_portable_provider_callback(
    isolate: &mut JsRuntime,
    turn: ProviderCallbackTurn,
) -> anyhow::Result<v8::Global<v8::Function>> {
    let request = crate::v8_host::PortablePacketProjection::try_from(turn.request)?;
    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    domain.drain_retired_capability_providers();
    let dispatcher = domain
        .portable_provider_dispatcher
        .clone()
        .ok_or_else(|| anyhow::anyhow!("portable provider dispatcher is absent"))?;
    if domain.portable_provider_invocation.is_some() {
        anyhow::bail!("portable provider invocation slot is occupied");
    }
    domain.portable_provider_invocation =
        Some(crate::v8_host::PortableProviderInvocationProjection {
            invocation: turn.invocation.to_string(),
            instance: turn.instance.to_string(),
            provider: turn.provider,
            request,
            owners: turn.owners,
            borrows: turn.borrows,
            senders: turn.senders,
            receivers: turn.receivers,
        });
    Ok(dispatcher)
}

fn retire_portable_provider_invocation(isolate: &mut JsRuntime, invocation: u64) {
    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    let invocation_str = invocation.to_string();
    if domain
        .portable_provider_invocation
        .as_ref()
        .is_some_and(|active| active.invocation == invocation_str)
    {
        domain.portable_provider_invocation = None;
    }
    domain.portable_provider_outcomes.remove(&invocation);
    domain.drain_retired_capability_providers();
}

fn finish_portable_provider_callback<E>(
    isolate: &mut JsRuntime,
    invocation: u64,
    dispatched: Result<v8::Global<v8::Value>, E>,
) -> anyhow::Result<Result<ValuePacket, PortableServiceFailure>>
where
    E: std::fmt::Display,
{
    let outcome = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
        domain.portable_provider_invocation = None;
        let out = domain.portable_provider_outcomes.remove(&invocation);
        domain.drain_retired_capability_providers();
        out
    };
    dispatched
        .map_err(|error| anyhow::anyhow!("evaluate portable provider invocation: {error}"))?;
    outcome.ok_or_else(|| anyhow::anyhow!("portable provider produced no outcome"))
}

type PortableProviderCall =
    std::pin::Pin<Box<dyn Future<Output = anyhow::Result<v8::Global<v8::Value>>>>>;

type AncestorCancelFuture = std::pin::Pin<Box<dyn Future<Output = usize>>>;

pub(super) struct ParkedPortableProvider {
    turn: u64,
    invocation: u64,
    instance: u64,
    provider: u32,
    cancelled: tokio::sync::watch::Receiver<bool>,
    call: Option<PortableProviderCall>,
}

fn build_ancestor_cancellation_watchers(
    ancestors: &[ParkedPortableProvider],
) -> FuturesUnordered<AncestorCancelFuture> {
    let watchers = FuturesUnordered::new();
    for (index, frame) in ancestors.iter().enumerate() {
        if frame.call.is_some() {
            let mut rx = frame.cancelled.clone();
            watchers.push(Box::pin(async move {
                let _ = rx.wait_for(|cancelled| *cancelled).await;
                index
            }) as AncestorCancelFuture);
        }
    }
    watchers
}

fn cancelled_provider() -> PortableServiceFailure {
    PortableServiceFailure {
        code: "portable/js-provider-cancelled".into(),
        message: "V8 provider invocation was cancelled".into(),
        receipt: None,
        status: None,
    }
}

pub(super) fn drive_parkable_portable_provider_callback(
    ctx: &mut ParkableActorContext<'_>,
    call_turn: ProviderCallbackTurn,
) -> anyhow::Result<Result<ValuePacket, PortableServiceFailure>> {
    let turn = call_turn.turn;
    let invocation = call_turn.invocation;
    let instance = call_turn.instance;
    let provider = call_turn.provider;
    let mut cancelled = ctx.portable_invocations.cancellation(invocation);
    let dispatcher = prepare_portable_provider_callback(ctx.isolate, call_turn)?;
    if *cancelled.borrow() {
        retire_portable_provider_invocation(ctx.isolate, invocation);
        return Ok(Err(cancelled_provider()));
    }
    #[cfg(not(feature = "test-support"))]
    let _ = ctx.next_parked_callback_barrier;
    #[cfg(feature = "test-support")]
    if !ctx.ancestors.is_empty()
        && let Some(checkpoint) = ctx.next_parked_callback_barrier.lock().take()
    {
        let state = ctx.isolate.op_state();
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
    let entered = ctx.isolate.call(&dispatcher);
    let mut call: PortableProviderCall = Box::pin(async { entered.await.map_err(Into::into) });
    let mut event_loop_complete = false;
    let mut parked_cancellations = build_ancestor_cancellation_watchers(ctx.ancestors);
    loop {
        enum ParkedProgress {
            Cancelled,
            AncestorCancelled(usize),
            Settled(anyhow::Result<v8::Global<v8::Value>>),
            EventLoop(anyhow::Result<()>),
            Command(Option<Box<ActorCommand>>),
        }
        let has_ancestor_watchers = !parked_cancellations.is_empty();
        let progress = ctx.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => ParkedProgress::Cancelled,
                Some(index) = parked_cancellations.next(), if has_ancestor_watchers => {
                    ParkedProgress::AncestorCancelled(index)
                }
                settled = &mut call => ParkedProgress::Settled(settled),
                event = ctx.isolate.run_event_loop(Default::default()), if !event_loop_complete => {
                    ParkedProgress::EventLoop(event.map_err(Into::into))
                }
                command = ctx.receiver.recv() => ParkedProgress::Command(command.map(Box::new)),
            }
        });
        let command = match progress {
            ParkedProgress::Cancelled => {
                drop(call);
                retire_portable_provider_invocation(ctx.isolate, invocation);
                return Ok(Err(cancelled_provider()));
            }
            ParkedProgress::AncestorCancelled(index) => {
                let frame = &mut ctx.ancestors[index];
                drop(frame.call.take());
                ctx.cancelled_instances.insert(frame.instance);
                retire_portable_provider_invocation(ctx.isolate, frame.invocation);
                let acknowledgement = {
                    let mut control = ctx.domain_control.lock();
                    let pos = control
                        .parked
                        .iter()
                        .position(|parked| parked.turn == frame.turn)
                        .expect("parked provider owns its turn");
                    control.parked.remove(pos).interrupt_ack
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
                ctx.portable_invocations
                    .complete(frame.invocation, Err(failure));
                parked_cancellations = build_ancestor_cancellation_watchers(ctx.ancestors);
                continue;
            }
            ParkedProgress::Settled(settled) => {
                return finish_portable_provider_callback(ctx.isolate, invocation, settled);
            }
            ParkedProgress::EventLoop(Err(error)) => {
                return finish_portable_provider_callback(ctx.isolate, invocation, Err(error));
            }
            ParkedProgress::EventLoop(Ok(())) => {
                event_loop_complete = true;
                continue;
            }
            ParkedProgress::Command(Some(command)) => *command,
            ParkedProgress::Command(None) => {
                retire_portable_provider_invocation(ctx.isolate, invocation);
                anyhow::bail!("V8 actor command queue closed while turn was parked")
            }
        };
        match command {
            ActorCommand::RetireCapabilityProvider => {
                ctx.isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::v8_host::DomainState>()
                    .drain_retired_capability_providers();
            }
            ActorCommand::InvokePortable {
                invocation: nested_invocation,
                instance: nested_instance,
                provider: nested_provider,
                request: nested_request,
            } if ctx.instances.contains_key(&nested_instance) => {
                let nested_turn = {
                    let mut control = ctx.domain_control.lock();
                    if !control.park_turn(turn) {
                        retire_portable_provider_invocation(ctx.isolate, invocation);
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
                    ctx.portable_invocations.complete(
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
                // Save outer invocation projection if still pending so nested prepare doesn't collide
                let saved_outer_projection = ctx
                    .isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::v8_host::DomainState>()
                    .portable_provider_invocation
                    .take();
                ctx.ancestors.push(ParkedPortableProvider {
                    turn,
                    invocation,
                    instance,
                    provider,
                    cancelled,
                    call: Some(call),
                });
                let nested = drive_parkable_portable_provider_callback(
                    ctx,
                    ProviderCallbackTurn {
                        turn: nested_turn,
                        invocation: nested_invocation,
                        instance: nested_instance,
                        provider: nested_provider,
                        request: nested_request,
                        owners: Vec::new(),
                        borrows: Vec::new(),
                        senders: Vec::new(),
                        receivers: Vec::new(),
                    },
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
                complete_actor_turn(ctx.domain_control, ctx.isolate, nested_turn);
                ctx.portable_invocations.complete(nested_invocation, nested);
                let frame = ctx.ancestors.pop().expect("one ancestor per nested call");
                parked_cancellations = build_ancestor_cancellation_watchers(ctx.ancestors);
                let Some(resumed) = frame.call else {
                    retire_portable_provider_invocation(ctx.isolate, invocation);
                    return match stop {
                        Some(stop) => Err(stop.into()),
                        None => Ok(Err(cancelled_provider())),
                    };
                };
                if let Some(outer_proj) = saved_outer_projection {
                    let state = ctx.isolate.op_state();
                    let mut state = state.borrow_mut();
                    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
                    if domain.portable_provider_invocation.is_none() {
                        domain.portable_provider_invocation = Some(outer_proj);
                    }
                }
                cancelled = frame.cancelled;
                call = resumed;
                if !ctx.domain_control.lock().resume_turn(turn) {
                    retire_portable_provider_invocation(ctx.isolate, invocation);
                    anyhow::bail!("portable provider turn could not be resumed exactly");
                }
                if let Some(stop) = stop {
                    retire_portable_provider_invocation(ctx.isolate, invocation);
                    return Err(stop.into());
                }
                event_loop_complete = false;
            }
            ActorCommand::InvokePortableCapabilities {
                invocation: nested_invocation,
                ..
            } => {
                ctx.portable_invocations.complete(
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
                retire_portable_provider_invocation(ctx.isolate, invocation);
                return Err(ParkedProviderStop::Interrupt.into());
            }
            command @ ActorCommand::Shutdown { .. } => {
                retire_portable_provider_invocation(ctx.isolate, invocation);
                ctx.pending_commands.push_front(command);
                return Err(ParkedProviderStop::Shutdown.into());
            }
            command @ ActorCommand::Close {
                instance: closing, ..
            } if closing == instance
                || ctx
                    .ancestors
                    .iter()
                    .any(|frame| frame.instance == closing && frame.call.is_some()) =>
            {
                retire_portable_provider_invocation(ctx.isolate, invocation);
                ctx.pending_commands.push_front(command);
                return Err(ParkedProviderStop::Close.into());
            }
            ActorCommand::Close {
                instance: closing,
                reply,
            } if ctx.cancelled_instances.remove(&closing) => {
                let guest_available = !ctx.domain_control.lock().interrupted();
                let result = close_actor_instance(
                    ctx.runtime,
                    ctx.isolate,
                    ctx.instances,
                    ctx.snapshot,
                    ctx.owner_lease_live,
                    closing,
                    guest_available,
                );
                let _ = reply.send(result);
                event_loop_complete = false;
            }
            command => ctx.pending_commands.push_back(command),
        }
    }
}
