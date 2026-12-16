//! Prepare and commit move-only claims as part of a portable Service call.

use super::*;

/// One move-only staged borrow for a portable call.
pub struct PortableCapabilityBorrowClaim {
    pub(super) occurrence: Arc<PortableCapabilityOccurrence>,
    pub(super) claim: u64,
    pub(super) owner: Weak<Fiber>,
    pub(super) owner_generation: GenerationId,
}

/// A non-cloneable call value plus explicit authority claims. Authority is
/// never encoded in the packet graph or an adapter-local integer.
pub struct PortableCallEnvelope {
    value: ValuePacket,
    transfers: Vec<PortableCapabilityTransfer>,
    borrows: Vec<PortableCapabilityBorrowClaim>,
    stream_senders: Vec<PortableStreamSenderTransfer>,
    stream_receivers: Vec<PortableStreamReceiverTransfer>,
}

/// Move-only pre-commit recovery returned by a refused portable call.
///
/// Consuming this value exposes the original packet and ordered claims so a
/// generated adapter can roll staged transfers back into the exact source
/// representations. Dropping it instead preserves the envelope's ordinary
/// drop-means-release behavior.
pub struct PortableCallRecovery {
    envelope: PortableCallEnvelope,
}

impl PortableCallRecovery {
    pub(crate) fn new(envelope: PortableCallEnvelope) -> Self {
        Self { envelope }
    }

    /// Original packet carried by the refused call.
    pub fn value(&self) -> &ValuePacket {
        self.envelope.value()
    }

    /// Consume the recovery into the packet and claims in attachment order.
    #[allow(
        clippy::result_large_err,
        reason = "The recovery retains its stream claims when this projection refuses it."
    )]
    pub fn into_parts(
        self,
    ) -> Result<
        (
            ValuePacket,
            Vec<PortableCapabilityTransfer>,
            Vec<PortableCapabilityBorrowClaim>,
        ),
        Self,
    > {
        if !self.envelope.stream_senders.is_empty() || !self.envelope.stream_receivers.is_empty() {
            return Err(self);
        }
        let PortableCallEnvelope {
            value,
            transfers,
            borrows,
            stream_senders: _,
            stream_receivers: _,
        } = self.envelope;
        Ok((value, transfers, borrows))
    }

    /// Consume recovery including stream-half claims in attachment order.
    pub fn into_all_parts(
        self,
    ) -> (
        ValuePacket,
        Vec<PortableCapabilityTransfer>,
        Vec<PortableCapabilityBorrowClaim>,
        Vec<PortableStreamSenderTransfer>,
        Vec<PortableStreamReceiverTransfer>,
    ) {
        let PortableCallEnvelope {
            value,
            transfers,
            borrows,
            stream_senders,
            stream_receivers,
        } = self.envelope;
        (value, transfers, borrows, stream_senders, stream_receivers)
    }
}

impl PortableCallEnvelope {
    /// Create a value-only call envelope.
    pub fn new(value: ValuePacket) -> Self {
        Self {
            value,
            transfers: Vec::new(),
            borrows: Vec::new(),
            stream_senders: Vec::new(),
            stream_receivers: Vec::new(),
        }
    }

    /// Attach one unique owned-transfer claim, returning both values on refusal.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns both move-only inputs inline."
    )]
    pub fn attach_transfer(
        mut self,
        transfer: PortableCapabilityTransfer,
    ) -> Result<Self, (Self, PortableCapabilityTransfer)> {
        let occurrence = transfer
            .owner
            .as_ref()
            .expect("staged transfer retains owner")
            .occurrence
            .id;
        if self.contains(occurrence) {
            return Err((self, transfer));
        }
        self.transfers.push(transfer);
        Ok(self)
    }

    /// Attach one unique borrow claim, returning both values on refusal.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns both move-only inputs inline."
    )]
    pub fn attach_borrow(
        mut self,
        borrow: PortableCapabilityBorrowClaim,
    ) -> Result<Self, (Self, PortableCapabilityBorrowClaim)> {
        if self.contains(borrow.occurrence.id) {
            return Err((self, borrow));
        }
        self.borrows.push(borrow);
        Ok(self)
    }

    /// Attach one move-only stream sender half.
    pub fn attach_stream_sender(mut self, sender: PortableStreamSenderTransfer) -> Self {
        self.stream_senders.push(sender);
        self
    }

    /// Attach one move-only stream receiver half.
    pub fn attach_stream_receiver(mut self, receiver: PortableStreamReceiverTransfer) -> Self {
        self.stream_receivers.push(receiver);
        self
    }

    /// Portable value graph to validate before admitting this call.
    pub fn value(&self) -> &ValuePacket {
        &self.value
    }
    /// Number of staged owned transfers.
    pub fn transfer_count(&self) -> usize {
        self.transfers.len()
    }
    /// Number of staged borrows.
    pub fn borrow_count(&self) -> usize {
        self.borrows.len()
    }
    /// Number of staged stream sender halves.
    pub fn stream_sender_count(&self) -> usize {
        self.stream_senders.len()
    }
    /// Number of staged stream receiver halves.
    pub fn stream_receiver_count(&self) -> usize {
        self.stream_receivers.len()
    }

    /// Exact generated contracts for owned transfers, in call order.
    pub fn transfer_contracts(&self) -> Vec<&PortableContract> {
        self.transfers
            .iter()
            .map(|transfer| transfer.owner.as_ref().unwrap().contract())
            .collect()
    }

    /// Correlation-only identities for staged transfers, in call order.
    pub fn transfer_occurrences(&self) -> Vec<PortableCapabilityOccurrenceId> {
        self.transfers
            .iter()
            .map(|transfer| transfer.owner.as_ref().unwrap().occurrence.id)
            .collect()
    }

    /// Exact generated contracts for borrows, in call order.
    pub fn borrow_contracts(&self) -> Vec<&PortableContract> {
        self.borrows
            .iter()
            .map(|borrow| &borrow.occurrence.contract)
            .collect()
    }

    fn contains(&self, occurrence: PortableCapabilityOccurrenceId) -> bool {
        self.transfers.iter().any(|transfer| {
            transfer
                .owner
                .as_ref()
                .is_some_and(|owner| owner.occurrence.id == occurrence)
        }) || self
            .borrows
            .iter()
            .any(|borrow| borrow.occurrence.id == occurrence)
    }
}

/// Destination-admitted call. Generated adapters consume the owned and
/// borrowed claims directly; no clone or numeric authority exists.
pub struct PortableAdmittedCall {
    value: ValuePacket,
    owned: Vec<PortableCapabilityOwned>,
    borrowed: Vec<PortableCapabilityRef>,
    stream_senders: Vec<PortableStreamSender>,
    stream_receivers: Vec<PortableStreamReceiver>,
}

impl PortableAdmittedCall {
    /// Validated request packet.
    pub fn value(&self) -> &ValuePacket {
        &self.value
    }
    /// Consume the call into its packet and destination-owned claims.
    #[allow(
        clippy::result_large_err,
        reason = "The admitted call retains its stream halves when this projection refuses it."
    )]
    pub fn into_parts(
        self,
    ) -> Result<
        (
            ValuePacket,
            Vec<PortableCapabilityOwned>,
            Vec<PortableCapabilityRef>,
        ),
        Self,
    > {
        if !self.stream_senders.is_empty() || !self.stream_receivers.is_empty() {
            return Err(self);
        }
        Ok((self.value, self.owned, self.borrowed))
    }

    /// Consume a call including admitted stream halves.
    pub fn into_all_parts(
        self,
    ) -> (
        ValuePacket,
        Vec<PortableCapabilityOwned>,
        Vec<PortableCapabilityRef>,
        Vec<PortableStreamSender>,
        Vec<PortableStreamReceiver>,
    ) {
        (
            self.value,
            self.owned,
            self.borrowed,
            self.stream_senders,
            self.stream_receivers,
        )
    }
}

struct ClaimParties {
    owner: Arc<Fiber>,
    provider: Arc<Fiber>,
}

pub(crate) struct PreparedPortableCall {
    envelope: PortableCallEnvelope,
    destination: Arc<Fiber>,
    destination_generation: GenerationId,
    destination_domain: crate::service::PortableExecutionDomain,
    transfers: Vec<ClaimParties>,
    borrows: Vec<ClaimParties>,
    rotated: Mutex<Vec<u64>>,
    stream_senders: Vec<ClaimParties>,
    stream_receivers: Vec<ClaimParties>,
    rotated_stream_senders: Mutex<Vec<u64>>,
    rotated_stream_receivers: Mutex<Vec<u64>>,
}

impl PreparedPortableCall {
    /// Prepare claims for an envelope whose packet has already been validated.
    #[allow(
        clippy::result_large_err,
        reason = "Admission preparation returns the intact envelope for rollback."
    )]
    pub(crate) fn prepare(
        envelope: PortableCallEnvelope,
        destination: Arc<Fiber>,
        destination_generation: GenerationId,
        destination_ledger: &Arc<PortableCapabilityLedger>,
    ) -> Result<Self, (PortableCapabilityError, PortableCallEnvelope)> {
        let destination_domain = match destination
            .portable_execution_domain(&destination_generation)
        {
            Ok(Some(domain)) => domain,
            Ok(None) => return Err((PortableCapabilityError::ExecutionDomainUnbound, envelope)),
            Err(_) => {
                return Err((
                    PortableCapabilityError::StaleDestinationGeneration,
                    envelope,
                ));
            }
        };
        let mut transfers = Vec::with_capacity(envelope.transfers.len());
        for transfer in &envelope.transfers {
            let owner = transfer
                .owner
                .as_ref()
                .expect("staged transfer retains owner");
            let Some(source) = owner.owner.upgrade() else {
                return Err((PortableCapabilityError::StaleOwnerGeneration, envelope));
            };
            let Some(provider) = owner.occurrence.provider.upgrade() else {
                return Err((PortableCapabilityError::StaleOccurrence, envelope));
            };
            if !owner
                .occurrence
                .ledger
                .upgrade()
                .is_some_and(|ledger| Arc::ptr_eq(&ledger, destination_ledger))
            {
                return Err((PortableCapabilityError::ForeignRuntime, envelope));
            }
            transfers.push(ClaimParties {
                owner: source,
                provider,
            });
        }
        let mut borrows = Vec::with_capacity(envelope.borrows.len());
        for borrow in &envelope.borrows {
            let Some(owner) = borrow.owner.upgrade() else {
                return Err((PortableCapabilityError::StaleOwnerGeneration, envelope));
            };
            let Some(provider) = borrow.occurrence.provider.upgrade() else {
                return Err((PortableCapabilityError::StaleOccurrence, envelope));
            };
            if !owner.admits_generation(&borrow.owner_generation) {
                return Err((PortableCapabilityError::StaleOwnerGeneration, envelope));
            }
            if !borrow
                .occurrence
                .ledger
                .upgrade()
                .is_some_and(|ledger| Arc::ptr_eq(&ledger, destination_ledger))
            {
                return Err((PortableCapabilityError::ForeignRuntime, envelope));
            }
            borrows.push(ClaimParties { owner, provider });
        }
        let mut stream_senders = Vec::with_capacity(envelope.stream_senders.len());
        for transfer in &envelope.stream_senders {
            let (source, provider) = match transfer
                .sender
                .as_ref()
                .unwrap()
                .transfer()
                .parties(destination_ledger)
            {
                Ok(parties) => parties,
                Err(error) => return Err((error, envelope)),
            };
            stream_senders.push(ClaimParties {
                owner: source,
                provider,
            });
        }
        let mut stream_receivers = Vec::with_capacity(envelope.stream_receivers.len());
        for transfer in &envelope.stream_receivers {
            let (source, provider) = match transfer
                .receiver
                .as_ref()
                .unwrap()
                .transfer()
                .parties(destination_ledger)
            {
                Ok(parties) => parties,
                Err(error) => return Err((error, envelope)),
            };
            stream_receivers.push(ClaimParties {
                owner: source,
                provider,
            });
        }
        Ok(Self {
            envelope,
            destination,
            destination_generation,
            destination_domain,
            transfers,
            borrows,
            rotated: Mutex::new(Vec::new()),
            stream_senders,
            stream_receivers,
            rotated_stream_senders: Mutex::new(Vec::new()),
            rotated_stream_receivers: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn observers(&self) -> Vec<crate::gated::BorrowObserver<'_>> {
        let mut observers = Vec::with_capacity(self.envelope.borrows.len());
        for (index, borrow) in self.envelope.borrows.iter().enumerate() {
            observers.push(crate::gated::BorrowObserver {
                owner: crate::gated::ExactGeneration {
                    fiber: &self.borrows[index].owner,
                    generation: &borrow.owner_generation,
                },
                provider: crate::gated::ExactGeneration {
                    fiber: &self.borrows[index].provider,
                    generation: &borrow.occurrence.provider_generation,
                },
            });
        }
        observers
    }

    pub(crate) fn transfer_sources(&self) -> Vec<crate::gated::TransferSource<'_>> {
        let mut sources: Vec<_> = self
            .envelope
            .transfers
            .iter()
            .enumerate()
            .map(|(index, transfer)| {
                let owner = transfer
                    .owner
                    .as_ref()
                    .expect("staged transfer retains owner");
                crate::gated::TransferSource {
                    owner: crate::gated::ExactGeneration {
                        fiber: &self.transfers[index].owner,
                        generation: &owner.owner_generation,
                    },
                    token: owner.owner_token,
                    provider: crate::gated::ExactGeneration {
                        fiber: &self.transfers[index].provider,
                        generation: &owner.occurrence.provider_generation,
                    },
                }
            })
            .collect();
        let senders = self
            .envelope
            .stream_senders
            .iter()
            .zip(&self.stream_senders)
            .map(|(transfer, party)| (transfer.sender.as_ref().unwrap().transfer(), party));
        let receivers = self
            .envelope
            .stream_receivers
            .iter()
            .zip(&self.stream_receivers)
            .map(|(transfer, party)| (transfer.receiver.as_ref().unwrap().transfer(), party));
        sources.extend(senders.chain(receivers).map(|(half, party)| {
            crate::gated::TransferSource {
                owner: crate::gated::ExactGeneration {
                    fiber: &party.owner,
                    generation: half.owner_generation(),
                },
                token: half.token,
                provider: crate::gated::ExactGeneration {
                    fiber: &party.provider,
                    generation: half.provider_generation(),
                },
            }
        }));
        sources
    }

    pub(crate) fn publish_claims(&self) -> Result<(), crate::gated::PublishRefused> {
        let mut occurrences: Vec<_> = self
            .envelope
            .transfers
            .iter()
            .map(|transfer| transfer.owner.as_ref().unwrap().occurrence.clone())
            .collect();
        occurrences.extend(
            self.envelope
                .borrows
                .iter()
                .map(|borrow| borrow.occurrence.clone()),
        );
        occurrences.extend(self.envelope.stream_senders.iter().filter_map(|transfer| {
            transfer
                .sender
                .as_ref()
                .and_then(|sender| sender.transfer().occurrence())
        }));
        occurrences.extend(
            self.envelope
                .stream_receivers
                .iter()
                .filter_map(|transfer| {
                    transfer
                        .receiver
                        .as_ref()
                        .and_then(|receiver| receiver.transfer().occurrence())
                }),
        );
        occurrences.sort_by_key(Arc::as_ptr);
        occurrences.dedup_by(|left, right| Arc::ptr_eq(left, right));
        let mut states: Vec<_> = occurrences
            .iter()
            .map(|occurrence| occurrence.state.lock())
            .collect();
        let mut rotated = self.rotated.lock();
        rotated.clear();
        for transfer in &self.envelope.transfers {
            let owner = transfer.owner.as_ref().unwrap();
            let index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &owner.occurrence))
                .unwrap();
            let state = &states[index];
            if !state.open || state.owner_claim != owner.claim {
                return Err(crate::gated::PublishRefused);
            }
            rotated.push(
                state
                    .owner_claim
                    .checked_add(1)
                    .ok_or(crate::gated::PublishRefused)?,
            );
        }
        for borrow in &self.envelope.borrows {
            let index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &borrow.occurrence))
                .unwrap();
            let state = &states[index];
            // The gated commit already holds and checks both generations
            // returned by observers(). Validate only the occurrence here.
            if !state.open || state.owner_claim != borrow.claim {
                return Err(crate::gated::PublishRefused);
            }
        }
        let mut sender_rotated = self.rotated_stream_senders.lock();
        sender_rotated.clear();
        for transfer in &self.envelope.stream_senders {
            let sender = transfer.sender.as_ref().unwrap();
            let Some(occurrence) = sender.transfer().occurrence() else {
                return Err(crate::gated::PublishRefused);
            };
            let occurrence_index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &occurrence))
                .unwrap();
            if !states[occurrence_index].open {
                return Err(crate::gated::PublishRefused);
            }
            let next = sender.transfer().next_claim()?;
            sender_rotated.push(next);
        }
        let mut receiver_rotated = self.rotated_stream_receivers.lock();
        receiver_rotated.clear();
        for transfer in &self.envelope.stream_receivers {
            let receiver = transfer.receiver.as_ref().unwrap();
            let Some(occurrence) = receiver.transfer().occurrence() else {
                return Err(crate::gated::PublishRefused);
            };
            let occurrence_index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &occurrence))
                .unwrap();
            if !states[occurrence_index].open {
                return Err(crate::gated::PublishRefused);
            }
            let next = receiver.transfer().next_claim()?;
            receiver_rotated.push(next);
        }
        for (index, transfer) in self.envelope.transfers.iter().enumerate() {
            let owner = transfer.owner.as_ref().unwrap();
            let occurrence_index = occurrences
                .iter()
                .position(|item| Arc::ptr_eq(item, &owner.occurrence))
                .unwrap();
            states[occurrence_index].owner_claim = rotated[index];
        }
        for (index, transfer) in self.envelope.stream_senders.iter().enumerate() {
            let sender = transfer.sender.as_ref().unwrap();
            sender.transfer().publish(
                sender_rotated[index],
                &self.destination,
                &self.destination_generation,
            );
        }
        for (index, transfer) in self.envelope.stream_receivers.iter().enumerate() {
            let receiver = transfer.receiver.as_ref().unwrap();
            receiver.transfer().publish(
                receiver_rotated[index],
                &self.destination,
                &self.destination_generation,
            );
        }
        Ok(())
    }

    pub(crate) fn commit_stream_owner_tokens(&self, tokens: &[crate::effect::DisposableToken]) {
        let mut tokens = tokens[self.envelope.transfers.len()..].iter().copied();
        for (transfer, token) in self.envelope.stream_senders.iter().zip(&mut tokens) {
            transfer
                .sender
                .as_ref()
                .unwrap()
                .transfer()
                .commit_token(token);
        }
        for (transfer, token) in self.envelope.stream_receivers.iter().zip(&mut tokens) {
            transfer
                .receiver
                .as_ref()
                .unwrap()
                .transfer()
                .commit_token(token);
        }
    }

    pub(crate) fn finish(
        mut self,
        tokens: Vec<crate::effect::DisposableToken>,
    ) -> PortableAdmittedCall {
        let rotated = std::mem::take(self.rotated.get_mut());
        let mut owned = Vec::with_capacity(self.envelope.transfers.len());
        for (index, mut transfer) in self.envelope.transfers.drain(..).enumerate() {
            let mut owner = transfer.owner.take().unwrap();
            owner.claim = rotated[index];
            owner.owner = Arc::downgrade(&self.destination);
            owner.owner_generation = self.destination_generation.clone();
            owner.owner_token = tokens[index];
            owned.push(owner);
        }
        let borrowed = self
            .envelope
            .borrows
            .drain(..)
            .map(|borrow| PortableCapabilityRef {
                occurrence: borrow.occurrence,
                consumer: Arc::downgrade(&self.destination),
                consumer_generation: self.destination_generation.clone(),
                consumer_domain: self.destination_domain.clone(),
                #[cfg(test)]
                before_admission: None,
                #[cfg(test)]
                before_stream_admission: None,
            })
            .collect();
        let sender_start = owned.len();
        let receiver_start = sender_start + self.envelope.stream_senders.len();
        let sender_claims = std::mem::take(self.rotated_stream_senders.get_mut());
        let stream_senders = self
            .envelope
            .stream_senders
            .drain(..)
            .enumerate()
            .map(|(index, mut transfer)| {
                transfer.sender.take().unwrap().finish_transfer(
                    sender_claims[index],
                    tokens[sender_start + index],
                    &self.destination,
                    &self.destination_generation,
                )
            })
            .collect();
        let receiver_claims = std::mem::take(self.rotated_stream_receivers.get_mut());
        let stream_receivers = self
            .envelope
            .stream_receivers
            .drain(..)
            .enumerate()
            .map(|(index, mut transfer)| {
                transfer.receiver.take().unwrap().finish_transfer(
                    receiver_claims[index],
                    tokens[receiver_start + index],
                    &self.destination,
                    &self.destination_generation,
                )
            })
            .collect();
        PortableAdmittedCall {
            value: self.envelope.value,
            owned,
            borrowed,
            stream_senders,
            stream_receivers,
        }
    }

    pub(crate) fn recover(self) -> PortableCallEnvelope {
        self.envelope
    }
}
