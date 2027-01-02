use super::*;
use cordis_core::__internal::{
    PortableAdmittedCall, PortableCallEnvelope, PortableCallReservation,
};
use cordis_js_wire::PortableCapabilityOwnerProjection;
use cordis_plugin_abi::ffi_util::positive_ffi_u32;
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

#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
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
    pub(super) fn install(self, instance: u32, portable: &mut PortableConsumer) -> GuestClaims {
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
                portable.insert_capability_owner(handle, instance, owner);
                PortableCapabilityOwnerProjection { handle, descriptor }
            })
            .collect();
        for (&handle, reference) in handles.borrows.iter().zip(borrows) {
            portable.insert_capability_ref(handle, instance, Arc::new(reference));
        }
        for (&handle, sender) in handles.senders.iter().zip(senders) {
            portable.insert_stream_sender(
                handle,
                BunStreamHalf {
                    owner: instance,
                    pair: handle,
                    endpoint: Arc::new(sender),
                },
            );
        }
        for (&handle, receiver) in handles.receivers.iter().zip(receivers) {
            portable.insert_stream_receiver(
                handle,
                BunStreamHalf {
                    owner: instance,
                    pair: handle,
                    endpoint: Arc::new(BunStreamReceiver::new(receiver)),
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

fn exhausted_handles() -> PortableServiceFailure {
    PortableServiceFailure {
        code: "portable/representation-exhausted".into(),
        message: "Bun capability handle space exhausted".into(),
        receipt: None,
        status: None,
    }
}

fn allocate_claim_handles(
    next: &mut u32,
    transfers: usize,
    borrows: usize,
    senders: usize,
    receivers: usize,
) -> Result<SourceClaims, PortableServiceFailure> {
    let t = u32::try_from(transfers).map_err(|_| exhausted_handles())?;
    let b = u32::try_from(borrows).map_err(|_| exhausted_handles())?;
    let s = u32::try_from(senders).map_err(|_| exhausted_handles())?;
    let r = u32::try_from(receivers).map_err(|_| exhausted_handles())?;
    let total = t
        .checked_add(b)
        .and_then(|acc| acc.checked_add(s))
        .and_then(|acc| acc.checked_add(r))
        .ok_or_else(exhausted_handles)?;
    let base = *next;
    let end = base.checked_add(total).ok_or_else(exhausted_handles)?;
    *next = end;
    let mut cursor = base;
    let mut take_range = |count: u32| -> Vec<u32> {
        if count == 0 {
            return Vec::new();
        }
        let start = cursor + 1;
        cursor += count;
        (start..=cursor).collect()
    };
    Ok(SourceClaims {
        owners: take_range(t),
        borrows: take_range(b),
        senders: take_range(s),
        receivers: take_range(r),
    })
}

pub(super) fn reserve(
    endpoint: &BunPortableEndpoint,
    envelope: &PortableCallEnvelope,
) -> Result<PortableCallReservation, PortableServiceFailure> {
    let bridge = endpoint.bridge.upgrade().ok_or_else(unavailable_provider)?;
    let handles = {
        let mut portable = bridge.portable.lock();
        if portable.provider_wake.is_none() {
            return Err(unavailable_provider());
        }
        allocate_claim_handles(
            &mut portable.next,
            envelope.transfer_count(),
            envelope.borrow_count(),
            envelope.stream_sender_count(),
            envelope.stream_receiver_count(),
        )?
    };
    let endpoint = BunPortableEndpoint {
        bridge: Arc::downgrade(&bridge),
        instance: endpoint.instance,
        provider: endpoint.provider,
    };
    Ok(PortableCallReservation::new(
        move |call: PortableAdmittedCall| {
            let (packet, owners, borrows, senders, receivers) = call.into_parts();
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

fn has_invalid_or_duplicate_handles(handles: &SourceClaims) -> bool {
    let total = handles.owners.len()
        + handles.borrows.len()
        + handles.senders.len()
        + handles.receivers.len();
    if total == 0 {
        return false;
    }
    let mut iter = handles
        .owners
        .iter()
        .chain(handles.borrows.iter())
        .chain(handles.senders.iter())
        .chain(handles.receivers.iter())
        .copied();
    if total == 1 {
        return iter.next() == Some(0);
    }
    if total <= 8 {
        let mut buf = [0_u32; 8];
        for (len, handle) in iter.enumerate() {
            if handle == 0 || buf[..len].contains(&handle) {
                return true;
            }
            buf[len] = handle;
        }
        false
    } else {
        let mut seen = HashSet::with_capacity(total);
        for handle in iter {
            if handle == 0 || !seen.insert(handle) {
                return true;
            }
        }
        false
    }
}

struct InlineOccurrenceSet<T> {
    inline: [Option<T>; 8],
    inline_len: usize,
    spill: Option<HashSet<T>>,
}

impl<T: Eq + std::hash::Hash> InlineOccurrenceSet<T> {
    fn with_capacity(total: usize) -> Self {
        Self {
            inline: [None, None, None, None, None, None, None, None],
            inline_len: 0,
            spill: (total > 8).then(|| HashSet::with_capacity(total)),
        }
    }

    fn insert(&mut self, value: T) -> bool {
        if let Some(ref mut set) = self.spill {
            return set.insert(value);
        }
        for existing in self.inline[..self.inline_len].iter().flatten() {
            if *existing == value {
                return false;
            }
        }
        self.inline[self.inline_len] = Some(value);
        self.inline_len += 1;
        true
    }
}

struct StagedCall {
    instance: u32,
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
        if has_invalid_or_duplicate_handles(&handles) {
            return None;
        }
        let occ_total = handles.owners.len() + handles.borrows.len();
        let borrows = if occ_total == 0 {
            Vec::new()
        } else {
            let mut occurrences = InlineOccurrenceSet::with_capacity(occ_total);
            for handle in &handles.owners {
                let (owner, occurrence) = portable.capability_owners.get(handle)?;
                if *owner != instance || !occurrences.insert(occurrence.occurrence()) {
                    return None;
                }
            }
            handles
                .borrows
                .iter()
                .map(|handle| {
                    let (owner, occurrence) = portable.capability_refs.get(handle)?;
                    if *owner != instance || !occurrences.insert(occurrence.occurrence()) {
                        return None;
                    }
                    occurrence.stage_borrow().ok()
                })
                .collect::<Option<Vec<_>>>()?
        };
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

        let mut envelope = PortableCallEnvelope::new(packet);
        // Borrow staging is fallible. Complete it before withdrawing move-only representations.
        for borrow in borrows {
            envelope = envelope.attach_borrow(borrow).ok()?;
        }
        for handle in &handles.owners {
            let (_, owned) = portable
                .remove_capability_owner(*handle)
                .expect("owner checked under lock");
            envelope = match envelope.attach_transfer(owned.stage_call_transfer()) {
                Ok(envelope) => envelope,
                Err(_) => unreachable!("duplicate occurrences rejected before staging"),
            };
        }
        let mut sender_pairs = Vec::with_capacity(handles.senders.len());
        for handle in &handles.senders {
            let half = portable
                .remove_stream_sender(*handle)
                .expect("sender checked under lock");
            sender_pairs.push(half.pair);
            let sender = Arc::into_inner(half.endpoint).expect("sender uniquely owned under lock");
            envelope = envelope.attach_stream_sender(sender.stage_transfer());
        }
        let mut receiver_pairs = Vec::with_capacity(handles.receivers.len());
        for handle in &handles.receivers {
            let half = portable
                .remove_stream_receiver(*handle)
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

/// Entrypoint #39: invoke a resolved portable Service while transferring or
/// borrowing capability and stream representations.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn invoke_with_claims(
    request: i32,
    reference: u32,
    data: *const c_char,
) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        if reference == 0 {
            return 0;
        }
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((packet, handles)) = (unsafe {
            decode_ffi_json::<(BunPortablePacket, SourceClaims)>(data, MAX_SERVICE_JSON_BYTES)
        })
        .and_then(|(packet, handles)| Some((ValuePacket::try_from(packet).ok()?, handles))) else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let mut portable = bridge.portable.lock();
            let Some((instance, _)) = portable.references.get(&reference) else {
                return 0;
            };
            let instance_raw = *instance as i32;
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance_raw).ok())
            else {
                return 0;
            };
            let Some(staged) = StagedCall::prepare(&mut portable, reference, packet, handles)
            else {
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
                let result = {
                    let mut portable = bridge.portable.lock();
                    if portable.reply.is_none() {
                        return;
                    }
                    match output {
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
                                let (_, owners, _, senders, receivers) = recovery.into_parts();
                                for (handle, owner) in handles.owners.into_iter().zip(owners) {
                                    portable.insert_capability_owner(
                                        handle,
                                        instance,
                                        owner.rollback().1,
                                    );
                                }
                                for ((handle, pair), sender) in
                                    handles.senders.into_iter().zip(sender_pairs).zip(senders)
                                {
                                    portable.insert_stream_sender(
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
                                    portable.insert_stream_receiver(
                                        handle,
                                        BunStreamHalf {
                                            owner: instance,
                                            pair,
                                            endpoint: Arc::new(BunStreamReceiver::new(
                                                receiver.rollback(),
                                            )),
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
                    }
                };
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    Some(BunPortableReply::CapabilityCall(result)),
                );
            });
            1
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct ExpectedReservation {
        end_cursor: u32,
        owners: &'static [u32],
        borrows: &'static [u32],
        senders: &'static [u32],
        receivers: &'static [u32],
    }

    struct ClaimBatchReservationCase {
        name: &'static str,
        initial_next: u32,
        transfers: usize,
        borrows: usize,
        senders: usize,
        receivers: usize,
        expected: Option<ExpectedReservation>,
    }

    struct DuplicateHandlesCase {
        name: &'static str,
        owners: &'static [u32],
        borrows: &'static [u32],
        senders: &'static [u32],
        receivers: &'static [u32],
        expected_invalid: bool,
    }

    const BATCH_RESERVATION_CASES: &[ClaimBatchReservationCase] = &[
        ClaimBatchReservationCase {
            name: "empty_claims_at_zero_burn_nothing",
            initial_next: 0,
            transfers: 0,
            borrows: 0,
            senders: 0,
            receivers: 0,
            expected: Some(ExpectedReservation {
                end_cursor: 0,
                owners: &[],
                borrows: &[],
                senders: &[],
                receivers: &[],
            }),
        },
        ClaimBatchReservationCase {
            name: "empty_claims_at_u32_max_succeed_without_overflow",
            initial_next: u32::MAX,
            transfers: 0,
            borrows: 0,
            senders: 0,
            receivers: 0,
            expected: Some(ExpectedReservation {
                end_cursor: u32::MAX,
                owners: &[],
                borrows: &[],
                senders: &[],
                receivers: &[],
            }),
        },
        ClaimBatchReservationCase {
            name: "four_category_partition_assigns_contiguous_nonzero_ranges",
            initial_next: 10,
            transfers: 2,
            borrows: 1,
            senders: 2,
            receivers: 1,
            expected: Some(ExpectedReservation {
                end_cursor: 16,
                owners: &[11, 12],
                borrows: &[13],
                senders: &[14, 15],
                receivers: &[16],
            }),
        },
        ClaimBatchReservationCase {
            name: "exact_fit_reaching_u32_max_commits_atomically",
            initial_next: u32::MAX - 4,
            transfers: 1,
            borrows: 1,
            senders: 1,
            receivers: 1,
            expected: Some(ExpectedReservation {
                end_cursor: u32::MAX,
                owners: &[u32::MAX - 3],
                borrows: &[u32::MAX - 2],
                senders: &[u32::MAX - 1],
                receivers: &[u32::MAX],
            }),
        },
        ClaimBatchReservationCase {
            name: "mid_batch_overflow_across_categories_burns_zero_handles",
            initial_next: u32::MAX - 2,
            transfers: 2,
            borrows: 1,
            senders: 0,
            receivers: 0,
            expected: None,
        },
        ClaimBatchReservationCase {
            name: "receiver_tail_overflow_burns_zero_handles",
            initial_next: u32::MAX - 3,
            transfers: 1,
            borrows: 1,
            senders: 1,
            receivers: 1,
            expected: None,
        },
        ClaimBatchReservationCase {
            name: "total_count_u32_addition_overflow_burns_zero_handles",
            initial_next: 0,
            transfers: u32::MAX as usize,
            borrows: 1,
            senders: 0,
            receivers: 0,
            expected: None,
        },
        ClaimBatchReservationCase {
            name: "usize_to_u32_category_overflow_burns_zero_handles",
            initial_next: 5,
            transfers: usize::MAX,
            borrows: 0,
            senders: 0,
            receivers: 0,
            expected: None,
        },
    ];

    const DUPLICATE_HANDLES_CASES: &[DuplicateHandlesCase] = &[
        DuplicateHandlesCase {
            name: "zero_attachments_fast_path",
            owners: &[],
            borrows: &[],
            senders: &[],
            receivers: &[],
            expected_invalid: false,
        },
        DuplicateHandlesCase {
            name: "single_valid_owner",
            owners: &[7],
            borrows: &[],
            senders: &[],
            receivers: &[],
            expected_invalid: false,
        },
        DuplicateHandlesCase {
            name: "single_zero_handle_rejected",
            owners: &[0],
            borrows: &[],
            senders: &[],
            receivers: &[],
            expected_invalid: true,
        },
        DuplicateHandlesCase {
            name: "eight_distinct_inline_boundary_accepted",
            owners: &[1, 2],
            borrows: &[3, 4],
            senders: &[5, 6],
            receivers: &[7, 8],
            expected_invalid: false,
        },
        DuplicateHandlesCase {
            name: "eight_items_cross_category_duplicate_rejected",
            owners: &[1, 2],
            borrows: &[3, 4],
            senders: &[5, 6],
            receivers: &[7, 2],
            expected_invalid: true,
        },
        DuplicateHandlesCase {
            name: "eight_items_containing_zero_in_tail_rejected",
            owners: &[1, 2],
            borrows: &[3, 4],
            senders: &[5, 6],
            receivers: &[7, 0],
            expected_invalid: true,
        },
        DuplicateHandlesCase {
            name: "nine_distinct_heap_spill_boundary_accepted",
            owners: &[1, 2, 3],
            borrows: &[4, 5],
            senders: &[6, 7],
            receivers: &[8, 9],
            expected_invalid: false,
        },
        DuplicateHandlesCase {
            name: "nine_items_duplicate_in_heap_spill_rejected",
            owners: &[1, 2, 3],
            borrows: &[4, 5],
            senders: &[6, 7],
            receivers: &[8, 4],
            expected_invalid: true,
        },
        DuplicateHandlesCase {
            name: "sixteen_distinct_attachments_accepted",
            owners: &[1, 2, 3, 4],
            borrows: &[5, 6, 7, 8],
            senders: &[9, 10, 11, 12],
            receivers: &[13, 14, 15, 16],
            expected_invalid: false,
        },
        DuplicateHandlesCase {
            name: "sixteen_attachments_last_repeats_first_rejected",
            owners: &[1, 2, 3, 4],
            borrows: &[5, 6, 7, 8],
            senders: &[9, 10, 11, 12],
            receivers: &[13, 14, 15, 1],
            expected_invalid: true,
        },
        DuplicateHandlesCase {
            name: "sixteen_attachments_with_zero_in_heap_spill_rejected",
            owners: &[1, 2, 3, 4],
            borrows: &[5, 6, 7, 8],
            senders: &[9, 10, 0, 12],
            receivers: &[13, 14, 15, 16],
            expected_invalid: true,
        },
    ];

    #[test]
    fn batch_claim_reservation_commits_atomically_or_burns_zero_handles() {
        for case in BATCH_RESERVATION_CASES {
            let mut cursor = case.initial_next;
            let outcome = allocate_claim_handles(
                &mut cursor,
                case.transfers,
                case.borrows,
                case.senders,
                case.receivers,
            );
            match case.expected {
                Some(ExpectedReservation {
                    end_cursor,
                    owners,
                    borrows,
                    senders,
                    receivers,
                }) => {
                    let claims = outcome.unwrap_or_else(|err| {
                        panic!("case `{}` unexpectedly failed: {err}", case.name)
                    });
                    assert_eq!(cursor, end_cursor, "case `{}` cursor", case.name);
                    assert_eq!(claims.owners, owners, "case `{}` owners", case.name);
                    assert_eq!(claims.borrows, borrows, "case `{}` borrows", case.name);
                    assert_eq!(claims.senders, senders, "case `{}` senders", case.name);
                    assert_eq!(
                        claims.receivers, receivers,
                        "case `{}` receivers",
                        case.name
                    );
                }
                None => {
                    let err = outcome.expect_err(case.name);
                    assert_eq!(err.code, "portable/representation-exhausted");
                    assert_eq!(
                        cursor, case.initial_next,
                        "case `{}` burned handles on failed reservation",
                        case.name
                    );
                }
            }
        }
    }

    #[test]
    fn duplicate_and_zero_handle_validation_holds_from_0_to_16_attachments() {
        for case in DUPLICATE_HANDLES_CASES {
            let source = SourceClaims {
                owners: case.owners.to_vec(),
                borrows: case.borrows.to_vec(),
                senders: case.senders.to_vec(),
                receivers: case.receivers.to_vec(),
            };
            assert_eq!(
                has_invalid_or_duplicate_handles(&source),
                case.expected_invalid,
                "case `{}` mismatch",
                case.name
            );
        }

        for count in 0..=16_u32 {
            let mut occ = InlineOccurrenceSet::with_capacity(count as usize);
            for id in 1..=count {
                assert!(occ.insert(id), "distinct insert {id} at cap {count}");
            }
            for id in 1..=count {
                assert!(!occ.insert(id), "duplicate insert {id} at cap {count}");
            }
        }
    }
}
