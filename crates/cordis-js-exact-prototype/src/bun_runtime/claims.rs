use super::*;
use crate::PortableCapabilityOwnerProjection;
use cordis_core::__internal::{
    PortableAdmittedCall, PortableCallEnvelope, PortableCallReservation,
};
use std::collections::HashSet;

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum BunCapabilityCall {
    Ok {
        packet: BunPortablePacket,
    },
    Error {
        error: PortableErrorProjection,
        committed: bool,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(serde::Deserialize)]
struct SourceClaims {
    owners: Vec<u32>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
}

#[derive(serde::Serialize)]
pub(super) struct GuestClaims {
    owners: Vec<PortableCapabilityOwnerProjection>,
    borrows: Vec<u32>,
    senders: Vec<u32>,
    receivers: Vec<u32>,
}

pub(super) struct AdmittedClaims {
    handles: SourceClaims,
    owners: Vec<PortableCapabilityOwned>,
    borrows: Vec<PortableCapabilityRef>,
    senders: Vec<PortableStreamSender>,
    receivers: Vec<PortableStreamReceiver>,
}

impl AdmittedClaims {
    pub(super) fn install(self, instance: i32, portable: &mut PortableConsumer) -> GuestClaims {
        let Self {
            handles,
            owners,
            borrows,
            senders,
            receivers,
        } = self;
        let owner_handles = handles
            .owners
            .into_iter()
            .zip(owners)
            .map(|(handle, owner)| {
                let descriptor = PortableContractProjection::from_capability(owner.contract());
                portable.capability_owners.insert(handle, (instance, owner));
                PortableCapabilityOwnerProjection { handle, descriptor }
            })
            .collect();
        for (&handle, reference) in handles.borrows.iter().zip(borrows) {
            portable
                .capability_refs
                .insert(handle, (instance, Arc::new(reference)));
        }
        for (&handle, sender) in handles.senders.iter().zip(senders) {
            portable.stream_senders.insert(
                handle,
                BunStreamHalf {
                    owner: instance,
                    pair: handle,
                    endpoint: Arc::new(sender),
                },
            );
        }
        for (&handle, receiver) in handles.receivers.iter().zip(receivers) {
            portable.stream_receivers.insert(
                handle,
                BunStreamHalf {
                    owner: instance,
                    pair: handle,
                    endpoint: Arc::new(BunStreamReceiver {
                        inner: receiver,
                        receive_gate: Default::default(),
                    }),
                },
            );
        }
        GuestClaims {
            owners: owner_handles,
            borrows: handles.borrows,
            senders: handles.senders,
            receivers: handles.receivers,
        }
    }
}

pub(super) fn reserve(
    endpoint: &BunPortableEndpoint,
    envelope: &PortableCallEnvelope,
) -> Result<PortableCallReservation, PortableServiceFailure> {
    let bridge = endpoint.bridge.upgrade().ok_or_else(unavailable_provider)?;
    let handles = {
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        if portable.provider_wake.is_none() {
            return Err(unavailable_provider());
        }
        let mut allocate = |count| {
            (0..count)
                .map(|_| {
                    portable
                        .next_handle()
                        .ok_or_else(|| PortableServiceFailure {
                            code: "portable/representation-exhausted".into(),
                            message: "Bun capability handle space exhausted".into(),
                            receipt: None,
                            status: None,
                        })
                })
                .collect::<Result<Vec<_>, _>>()
        };
        SourceClaims {
            owners: allocate(envelope.transfer_count())?,
            borrows: allocate(envelope.borrow_count())?,
            senders: allocate(envelope.stream_sender_count())?,
            receivers: allocate(envelope.stream_receiver_count())?,
        }
    };
    let endpoint = BunPortableEndpoint {
        bridge: Arc::downgrade(&bridge),
        instance: endpoint.instance,
        provider: endpoint.provider,
    };
    Ok(PortableCallReservation::new(
        move |call: PortableAdmittedCall| {
            let (packet, owners, borrows, senders, receivers) = call.into_all_parts();
            service_outcome(endpoint.dispatch(
                packet,
                None,
                Some(AdmittedClaims {
                    handles,
                    owners,
                    borrows,
                    senders,
                    receivers,
                }),
            ))
        },
    ))
}

struct StagedCall {
    instance: i32,
    reference: Arc<PortableServiceRef>,
    envelope: PortableCallEnvelope,
    handles: SourceClaims,
    sender_pairs: Vec<u32>,
    receiver_pairs: Vec<u32>,
}

impl StagedCall {
    fn prepare(
        portable: &mut PortableConsumer,
        reference: u32,
        packet: ValuePacket,
        handles: SourceClaims,
    ) -> Option<Self> {
        let (instance, reference) = portable.references.get(&reference)?;
        let (instance, reference) = (*instance, Arc::clone(reference));
        let mut all = HashSet::new();
        if handles
            .owners
            .iter()
            .chain(&handles.borrows)
            .chain(&handles.senders)
            .chain(&handles.receivers)
            .any(|handle| !all.insert(*handle))
        {
            return None;
        }
        let mut occurrences = HashSet::new();
        for handle in &handles.owners {
            let (owner, occurrence) = portable.capability_owners.get(handle)?;
            if *owner != instance || !occurrences.insert(occurrence.occurrence()) {
                return None;
            }
        }
        let borrows = handles
            .borrows
            .iter()
            .map(|handle| {
                let (owner, occurrence) = portable.capability_refs.get(handle)?;
                if *owner != instance || !occurrences.insert(occurrence.occurrence()) {
                    return None;
                }
                occurrence.stage_borrow().ok()
            })
            .collect::<Option<Vec<_>>>()?;
        for handle in &handles.senders {
            let half = portable.stream_senders.get(handle)?;
            if half.owner != instance || Arc::strong_count(&half.endpoint) != 1 {
                return None;
            }
        }
        for handle in &handles.receivers {
            let half = portable.stream_receivers.get(handle)?;
            if half.owner != instance || Arc::strong_count(&half.endpoint) != 1 {
                return None;
            }
        }

        let mut envelope = PortableCallEnvelope::new(packet.clone());
        // Borrow staging is fallible. Complete it before withdrawing move-only representations.
        for borrow in borrows {
            envelope = envelope.attach_borrow(borrow).ok()?;
        }
        for handle in &handles.owners {
            let (_, owned) = portable
                .capability_owners
                .remove(handle)
                .expect("owner checked under lock");
            envelope = match envelope.attach_transfer(owned.stage_transfer(packet.clone())) {
                Ok(envelope) => envelope,
                Err(_) => unreachable!("duplicate occurrences rejected before staging"),
            };
        }
        let mut sender_pairs = Vec::with_capacity(handles.senders.len());
        for handle in &handles.senders {
            let half = portable
                .stream_senders
                .remove(handle)
                .expect("sender checked under lock");
            sender_pairs.push(half.pair);
            let sender = Arc::into_inner(half.endpoint).expect("sender uniquely owned under lock");
            envelope = envelope.attach_stream_sender(sender.stage_transfer());
        }
        let mut receiver_pairs = Vec::with_capacity(handles.receivers.len());
        for handle in &handles.receivers {
            let half = portable
                .stream_receivers
                .remove(handle)
                .expect("receiver checked under lock");
            receiver_pairs.push(half.pair);
            let receiver =
                Arc::into_inner(half.endpoint).expect("receiver uniquely owned under lock");
            envelope = envelope.attach_stream_receiver(receiver.inner.stage_transfer());
        }
        Some(Self {
            instance,
            reference,
            envelope,
            handles,
            sender_pairs,
            receiver_pairs,
        })
    }
}

pub(super) unsafe extern "C" fn invoke_with_claims(
    request: i32,
    reference: u32,
    data: *const c_char,
) -> i32 {
    let decoded = serde_json::from_slice::<(BunPortablePacket, SourceClaims)>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((packet, handles)) = decoded
        .ok()
        .and_then(|(packet, handles)| Some((ValuePacket::try_from(packet).ok()?, handles)))
    else {
        return 0;
    };
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some((instance, _)) = portable.references.get(&reference) else {
            return 0;
        };
        let Some(context) = bridge
            .projections
            .upgrade()
            .and_then(|table| table.context(*instance).ok())
        else {
            return 0;
        };
        let Some(staged) = StagedCall::prepare(&mut portable, reference, packet, handles) else {
            return 0;
        };
        drop(portable);
        cordis_core::__internal::detach_completion(async move {
            let StagedCall {
                instance,
                reference,
                envelope,
                handles,
                sender_pairs,
                receiver_pairs,
            } = staged;
            let output = reference.invoke_call(envelope).await;
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            if portable.reply.is_none() {
                return;
            }
            let result = match output {
                Ok(packet) => match BunPortablePacket::try_from(packet) {
                    Ok(packet) => BunCapabilityCall::Ok { packet },
                    Err(error) => {
                        let message = error.to_string();
                        BunCapabilityCall::Error {
                            committed: true,
                            receipt: None,
                            error: PortableErrorProjection {
                                kind: "invalidPacket",
                                message,
                                service: None,
                                code: None,
                                diagnostic: None,
                            },
                        }
                    }
                },
                Err(failure) => {
                    let (error, recovery) = failure.into_recovery();
                    let committed = recovery.is_none();
                    if let Some(recovery) = recovery
                        && context.validate().is_ok()
                    {
                        let (_, owners, _, senders, receivers) = recovery.into_all_parts();
                        for (handle, owner) in handles.owners.into_iter().zip(owners) {
                            portable
                                .capability_owners
                                .insert(handle, (instance, owner.rollback().1));
                        }
                        for ((handle, pair), sender) in
                            handles.senders.into_iter().zip(sender_pairs).zip(senders)
                        {
                            portable.stream_senders.insert(
                                handle,
                                BunStreamHalf {
                                    owner: instance,
                                    pair,
                                    endpoint: Arc::new(sender.rollback()),
                                },
                            );
                        }
                        for ((handle, pair), receiver) in handles
                            .receivers
                            .into_iter()
                            .zip(receiver_pairs)
                            .zip(receivers)
                        {
                            portable.stream_receivers.insert(
                                handle,
                                BunStreamHalf {
                                    owner: instance,
                                    pair,
                                    endpoint: Arc::new(BunStreamReceiver {
                                        inner: receiver.rollback(),
                                        receive_gate: Default::default(),
                                    }),
                                },
                            );
                        }
                    }
                    let receipt = match &error {
                        PortableServiceError::Provider(failure) => failure.receipt.clone(),
                        _ => None,
                    };
                    BunCapabilityCall::Error {
                        error: error.into(),
                        committed,
                        receipt: receipt.map(Into::into),
                    }
                }
            };
            portable.publish_reply(request, Some(BunPortableReply::CapabilityCall(result)));
        });
        1
    })
}
