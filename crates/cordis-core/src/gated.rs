//! The gated-publish seam: the single home of the registration protocol
//! every fiber-lifecycle-bound resource crosses (ADR 0015).
//!
//! The protocol, fixed: gate (lock-free liveness assert) → journal
//! lock → under-lock recheck → [`PublishStep::publish`] (fallible — a
//! refusal means *nothing happened*: nothing published, no cleanup
//! obligation committed) → cleanup-obligation push. The variable part —
//! what to publish — crosses the section as a [`PublishStep`], a
//! crate-only trait: no user-implementable bound, no closure, no `dyn`
//! dispatch inside the section (ADR 0010 decision 1's law, in the trait
//! spelling of the entry-enum it ratified).
//!
//! # Nesting posture (the crate's lock-order audit at landing, ADR 0015)
//!
//! The canonical nesting is **disposables outside, store inside**:
//! every resource-publishing step with a semantic-owner store takes that
//! store's bookkeeping lock beneath the disposables guard this module holds.
//! Unifying on that direction reversed
//! exactly one pre-existing edge — `provide`'s slots ∋ disposables —
//! and the audit of the crate's full nesting map (eight nesting sites
//! across six distinct lock pairs at landing time) found the reversal
//! cycle-free. The exact publisher set has evolved since that landing
//! audit; the retained v3 invariant is the direction, not a store inventory:
//! no semantic-owner store path takes its bookkeeping lock and then the
//! cleanup journal lock. Drains run cleanups with no guard held, so a
//! withdrawal firing during drain never re-enters this order.

use crate::effect::Cleanup;
use crate::fiber::Fiber;
#[cfg(feature = "internal-api")]
use crate::fiber::GenerationId;
#[cfg(feature = "internal-api")]
use std::sync::Arc;

#[derive(Clone)]
pub(crate) enum RegistrationGeneration {
    Current,
    #[cfg(feature = "internal-api")]
    Exact(GenerationId),
}

impl RegistrationGeneration {
    pub(crate) fn admits_while_gated(&self, fiber: &Fiber) -> bool {
        match self {
            Self::Current => fiber.assert_can_register().is_ok(),
            #[cfg(feature = "internal-api")]
            Self::Exact(generation) => fiber.admits_generation_while_gated(generation),
        }
    }
}

/// What a gated push publishes inside its critical section. Crate-only
/// by visibility — the section stays free of user-implementable code
/// (ADR 0010 decision 1). The enum → trait move is ADR 0015's: one enum
/// cannot carry every publisher's payload shape without infecting every
/// caller's signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PublishRefused;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatedPublishError<E = PublishRefused> {
    InactiveContext,
    PublishRefused(E),
}

#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BilateralGatedError<E = PublishRefused> {
    ConsumerInactive,
    ProviderInactive,
    #[cfg(feature = "experimental-foreign")]
    OwnerObligationLost,
    PublishRefused(E),
}

#[cfg(feature = "experimental-foreign")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferGatedError<E = PublishRefused> {
    CallerInactive,
    SourceInactive,
    DestinationInactive,
    ProviderInactive,
    SourceObligationLost,
    PublishRefused(E),
}

#[cfg(feature = "experimental-foreign")]
pub(crate) struct ExactGeneration<'a> {
    pub(crate) fiber: &'a Arc<Fiber>,
    pub(crate) generation: &'a GenerationId,
}

#[cfg(feature = "experimental-foreign")]
pub(crate) struct TransferSource<'a> {
    pub(crate) owner: ExactGeneration<'a>,
    pub(crate) token: crate::effect::DisposableToken,
    pub(crate) provider: ExactGeneration<'a>,
}

pub(crate) trait PublishStep {
    /// Value produced by a successful publication inside the critical section.
    type Output;
    /// Structured reason why publication was refused inside the critical section.
    type Error;

    /// Make the resource visible. Runs between the under-lock liveness
    /// recheck and the cleanup push; `Err` aborts the whole
    /// registration with nothing published and nothing to roll back.
    /// By-value payloads move out of `self` — on refusal the step (and
    /// its payload) drops at the call site, outside every lock: the
    /// two-phase drop discipline by construction (ADR 0010).
    fn publish(&mut self) -> std::result::Result<Self::Output, Self::Error>;

    /// Record newly assigned owner tokens before releasing generation gates.
    #[cfg(feature = "internal-api")]
    fn commit_owner_tokens(&mut self, _tokens: &[crate::effect::DisposableToken]) {}
}

/// Publish nothing — the plain effect-push step.
pub(crate) struct NoPublish;

impl PublishStep for NoPublish {
    type Output = ();
    type Error = PublishRefused;

    fn publish(&mut self) -> std::result::Result<(), PublishRefused> {
        Ok(())
    }
}

/// The gated, atomic core every registration path crosses: gate →
/// lock → recheck → publish → push, all fixed code (ADR 0010's
/// `push_gated` shape, promoted from a `Fiber` method to the seam).
///
/// The cleanup obligation arrives already wrapped in the journal's
/// normalized [`Cleanup`] shape: construction and any result conversion
/// are caller-side, so nothing user-owned executes inside the section.
pub(crate) fn push_gated<S: PublishStep>(
    fiber: &Fiber,
    cleanup: Cleanup,
    step: &mut S,
) -> std::result::Result<(crate::effect::DisposableToken, S::Output), GatedPublishError<S::Error>> {
    push_gated_for(fiber, RegistrationGeneration::Current, cleanup, step)
}

pub(crate) fn push_gated_for<S: PublishStep>(
    fiber: &Fiber,
    generation: RegistrationGeneration,
    cleanup: Cleanup,
    step: &mut S,
) -> std::result::Result<(crate::effect::DisposableToken, S::Output), GatedPublishError<S::Error>> {
    let _gate = fiber.service_mutation_gate.lock();
    let mut list = fiber.disposables.lock();
    if !generation.admits_while_gated(fiber) {
        return Err(GatedPublishError::InactiveContext);
    }
    // Publish before the cleanup push: a refused step (a live
    // duplicate, …) leaves no obligation behind — refusal means nothing
    // happened, and no call site has a rollback to forget. The refused
    // cleanup itself drops after this guard releases (parameters drop
    // after locals), never inside the critical section.
    let output = step.publish().map_err(GatedPublishError::PublishRefused)?;
    let token = list.push(cleanup);
    Ok((token, output))
}

/// The same atomic publication section, pinned to one previously captured
/// generation instead of whichever generation is current when the call wins
/// the journal lock. Foreign executor capabilities use this form so a stale
/// guest can never publish into a replacement apply generation.
#[cfg(feature = "internal-api")]
pub(crate) fn push_gated_generation<S: PublishStep>(
    fiber: &Fiber,
    generation: &GenerationId,
    cleanup: Cleanup,
    step: &mut S,
) -> std::result::Result<(crate::effect::DisposableToken, S::Output), GatedPublishError<S::Error>> {
    push_gated_for(
        fiber,
        RegistrationGeneration::Exact(generation.clone()),
        cleanup,
        step,
    )
}

/// Atomically publish one resource together with its initial owner-generation
/// obligation. The owner cleanup is pushed first so the resource cleanup runs
/// first during the journal's LIFO drain.
#[cfg(feature = "experimental-foreign")]
pub(crate) fn push_gated_generation_pair<S: PublishStep>(
    fiber: &Fiber,
    generation: &GenerationId,
    owner_cleanup: Cleanup,
    resource_cleanup: Cleanup,
    step: &mut S,
) -> std::result::Result<
    (
        crate::effect::DisposableToken,
        crate::effect::DisposableToken,
        S::Output,
    ),
    GatedPublishError<S::Error>,
> {
    #[cfg(test)]
    let mutate_admission = fiber
        .t111_mutate_admit_stale_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(test))]
    let mutate_admission = false;
    let _gate = fiber.service_mutation_gate.lock();
    let mut list = fiber.disposables.lock();
    if !mutate_admission && !fiber.admits_generation_while_gated(generation) {
        return Err(GatedPublishError::InactiveContext);
    }
    let output = step.publish().map_err(GatedPublishError::PublishRefused)?;
    let owner = list.push(owner_cleanup);
    let resource = list.push(resource_cleanup);
    Ok((owner, resource, output))
}

#[cfg(feature = "internal-api")]
pub(crate) fn push_gated_bilateral_generation_classified<S: PublishStep>(
    consumer: &Arc<Fiber>,
    consumer_generation: &GenerationId,
    provider: &Arc<Fiber>,
    provider_generation: &GenerationId,
    cleanup: Cleanup,
    step: &mut S,
) -> std::result::Result<(crate::effect::DisposableToken, S::Output), BilateralGatedError<S::Error>>
{
    let mut owned = [];
    publish_bilateral_cleanup(
        consumer,
        consumer_generation,
        provider,
        provider_generation,
        cleanup,
        &mut owned,
        step,
    )
    .map(|(provider, [], output)| (provider, output))
}

#[cfg(feature = "internal-api")]
pub(crate) type BilateralPublishResult<const N: usize, S> = Result<
    (
        crate::effect::DisposableToken,
        [crate::effect::DisposableToken; N],
        <S as PublishStep>::Output,
    ),
    BilateralGatedError<<S as PublishStep>::Error>,
>;

#[cfg(feature = "internal-api")]
pub(crate) fn publish_bilateral_cleanup<const N: usize, S: PublishStep>(
    consumer: &Arc<Fiber>,
    consumer_generation: &GenerationId,
    provider: &Arc<Fiber>,
    provider_generation: &GenerationId,
    cleanup: Cleanup,
    owned: &mut [Option<Cleanup>; N],
    step: &mut S,
) -> BilateralPublishResult<N, S> {
    let same_fiber = Arc::ptr_eq(consumer, provider);
    let consumer_first = Arc::as_ptr(consumer) < Arc::as_ptr(provider);
    let first = if consumer_first { consumer } else { provider };
    let second = if consumer_first { provider } else { consumer };
    let _first_gate = first.service_mutation_gate.lock();
    let _second_gate = (!same_fiber).then(|| second.service_mutation_gate.lock());

    if !consumer.admits_generation_while_gated(consumer_generation) {
        return Err(BilateralGatedError::ConsumerInactive);
    }
    if !provider.admits_generation_while_gated(provider_generation) {
        return Err(BilateralGatedError::ProviderInactive);
    }

    if N == 0 {
        let mut list = provider.disposables.lock();
        let output = step
            .publish()
            .map_err(BilateralGatedError::PublishRefused)?;
        return Ok((
            list.push(cleanup),
            std::array::from_fn(|_| unreachable!()),
            output,
        ));
    }
    let mut first_list = first.disposables.lock();
    let mut second_list = (!same_fiber).then(|| second.disposables.lock());
    let output = step
        .publish()
        .map_err(BilateralGatedError::PublishRefused)?;
    let (provider_token, owner_tokens) = if let Some(second_list) = second_list.as_mut() {
        let (owner, provider) = if consumer_first {
            (&mut first_list, second_list)
        } else {
            (second_list, &mut first_list)
        };
        let provider_token = provider.push(cleanup);
        let owner_tokens =
            std::array::from_fn(|i| owner.push(owned[i].take().expect("owner cleanup")));
        (provider_token, owner_tokens)
    } else {
        let provider_token = first_list.push(cleanup);
        let owner_tokens =
            std::array::from_fn(|i| first_list.push(owned[i].take().expect("owner cleanup")));
        (provider_token, owner_tokens)
    };
    step.commit_owner_tokens(&owner_tokens);
    Ok((provider_token, owner_tokens, output))
}

/// Commit one non-registering operation only while both exact generations are
/// open. This shares the deterministic bilateral gate order but deliberately
/// creates no cleanup occurrence; callers use it for one atomic operation on
/// an already provider-owned occurrence.
#[cfg(feature = "experimental-foreign")]
pub(crate) fn publish_gated_bilateral_generation<S: PublishStep>(
    consumer: &Arc<Fiber>,
    consumer_generation: &GenerationId,
    provider: &Arc<Fiber>,
    provider_generation: &GenerationId,
    step: &mut S,
) -> std::result::Result<S::Output, BilateralGatedError<S::Error>> {
    let same_fiber = Arc::ptr_eq(consumer, provider);
    let consumer_first = Arc::as_ptr(consumer) < Arc::as_ptr(provider);
    let first = if consumer_first { consumer } else { provider };
    let second = if consumer_first { provider } else { consumer };
    let _first_gate = first.service_mutation_gate.lock();
    let _second_gate = (!same_fiber).then(|| second.service_mutation_gate.lock());

    if !consumer.admits_generation_while_gated(consumer_generation) {
        return Err(BilateralGatedError::ConsumerInactive);
    }
    if !provider.admits_generation_while_gated(provider_generation) {
        return Err(BilateralGatedError::ProviderInactive);
    }
    step.publish().map_err(BilateralGatedError::PublishRefused)
}

/// Claim one existing owner-journal obligation only after both exact
/// generations and the semantic occurrence commit point agree. The returned
/// cleanup is deliberately owned by the caller so its drop/execution happens
/// after every gate, journal, and semantic-state guard has been released.
#[cfg(feature = "experimental-foreign")]
pub(crate) fn claim_gated_bilateral_generation<S: PublishStep>(
    owner: &Arc<Fiber>,
    owner_generation: &GenerationId,
    provider: &Arc<Fiber>,
    provider_generation: &GenerationId,
    token: crate::effect::DisposableToken,
    step: &mut S,
) -> std::result::Result<(Cleanup, S::Output), BilateralGatedError<S::Error>> {
    let same_fiber = Arc::ptr_eq(owner, provider);
    let owner_first = Arc::as_ptr(owner) < Arc::as_ptr(provider);
    let first = if owner_first { owner } else { provider };
    let second = if owner_first { provider } else { owner };
    let _first_gate = first.service_mutation_gate.lock();
    let _second_gate = (!same_fiber).then(|| second.service_mutation_gate.lock());

    if !owner.admits_generation_while_gated(owner_generation) {
        return Err(BilateralGatedError::ConsumerInactive);
    }
    if !provider.admits_generation_while_gated(provider_generation) {
        return Err(BilateralGatedError::ProviderInactive);
    }

    let mut owner_journal = owner.disposables.lock();
    if !owner_journal.contains(token) {
        return Err(BilateralGatedError::OwnerObligationLost);
    }
    let output = step
        .publish()
        .map_err(BilateralGatedError::PublishRefused)?;
    let cleanup = owner_journal
        .remove(token)
        .ok_or(BilateralGatedError::OwnerObligationLost)?;
    Ok((cleanup, output))
}

/// Move one exact cleanup obligation between owner generations while source,
/// destination and provider generations are all admitted. The global order is
/// generation gates by Fiber address, owner journals by Fiber address, then
/// semantic occurrence state through `step`.
#[cfg(feature = "experimental-foreign")]
pub(crate) fn transfer_gated_trilateral_generation<S: PublishStep>(
    source: ExactGeneration<'_>,
    source_token: crate::effect::DisposableToken,
    destination: ExactGeneration<'_>,
    provider: ExactGeneration<'_>,
    step: &mut S,
) -> std::result::Result<(crate::effect::DisposableToken, S::Output), TransferGatedError<S::Error>>
{
    let source_fiber = source.fiber;
    let destination_fiber = destination.fiber;
    let provider_fiber = provider.fiber;
    let mut fibers = [source_fiber, destination_fiber, provider_fiber];
    fibers.sort_unstable_by_key(|fiber| Arc::as_ptr(fiber));
    let mut _gates: [Option<parking_lot::MutexGuard<'_, ()>>; 3] = [None, None, None];
    let mut prev_ptr: Option<*const Fiber> = None;
    for (slot, fiber) in _gates.iter_mut().zip(fibers.iter()) {
        let ptr = Arc::as_ptr(fiber);
        if prev_ptr != Some(ptr) {
            *slot = Some(fiber.service_mutation_gate.lock());
            prev_ptr = Some(ptr);
        }
    }

    if !source_fiber.admits_generation_while_gated(source.generation) {
        return Err(TransferGatedError::SourceInactive);
    }
    if !destination_fiber.admits_generation_while_gated(destination.generation) {
        return Err(TransferGatedError::DestinationInactive);
    }
    if !provider_fiber.admits_generation_while_gated(provider.generation) {
        return Err(TransferGatedError::ProviderInactive);
    }

    if Arc::ptr_eq(source_fiber, destination_fiber) {
        let list = source_fiber.disposables.lock();
        if !list.contains(source_token) {
            return Err(TransferGatedError::SourceObligationLost);
        }
        let output = step.publish().map_err(TransferGatedError::PublishRefused)?;
        return Ok((source_token, output));
    }

    let source_first = Arc::as_ptr(source_fiber) < Arc::as_ptr(destination_fiber);
    let first = if source_first {
        source_fiber
    } else {
        destination_fiber
    };
    let second = if source_first {
        destination_fiber
    } else {
        source_fiber
    };
    let mut first_list = first.disposables.lock();
    let mut second_list = second.disposables.lock();
    let (source_list, destination_list) = if source_first {
        (&mut first_list, &mut second_list)
    } else {
        (&mut second_list, &mut first_list)
    };
    if !source_list.contains(source_token) {
        return Err(TransferGatedError::SourceObligationLost);
    }
    let output = step.publish().map_err(TransferGatedError::PublishRefused)?;
    let cleanup = source_list
        .remove(source_token)
        .expect("source obligation was checked under the same journal lock");
    Ok((destination_list.push(cleanup), output))
}

/// Atomically admit one provider callback, move staged owned-transfer cleanup
/// into the destination generation, retain borrowed ownership in its source
/// journal, and publish callback cleanup into the provider generation. All
/// exact generations, owner journals and the semantic publish step share one
/// commit boundary; refusal changes none of them.
#[cfg(feature = "experimental-foreign")]
pub(crate) type TransferPublishResult<S> = Result<
    (
        crate::effect::DisposableToken,
        Vec<crate::effect::DisposableToken>,
        <S as PublishStep>::Output,
    ),
    TransferGatedError<<S as PublishStep>::Error>,
>;

#[cfg(feature = "experimental-foreign")]
pub(crate) struct BorrowObserver<'a> {
    pub(crate) owner: ExactGeneration<'a>,
    pub(crate) provider: ExactGeneration<'a>,
}

#[cfg(feature = "experimental-foreign")]
pub(crate) fn push_gated_portable_call<S: PublishStep>(
    consumer: ExactGeneration<'_>,
    destination: ExactGeneration<'_>,
    sources: &[TransferSource<'_>],
    observers: &[BorrowObserver<'_>],
    cleanup: Cleanup,
    step: &mut S,
) -> TransferPublishResult<S> {
    let mut fibers = vec![consumer.fiber, destination.fiber];
    for source in sources {
        fibers.push(source.owner.fiber);
        fibers.push(source.provider.fiber);
    }
    for observer in observers {
        fibers.push(observer.owner.fiber);
        fibers.push(observer.provider.fiber);
    }
    fibers.sort_by_key(|fiber| Arc::as_ptr(fiber));
    fibers.dedup_by(|left, right| Arc::ptr_eq(left, right));
    let _gates: Vec<_> = fibers
        .iter()
        .map(|fiber| fiber.service_mutation_gate.lock())
        .collect();

    if !consumer
        .fiber
        .admits_generation_while_gated(consumer.generation)
    {
        return Err(TransferGatedError::CallerInactive);
    }
    if !destination
        .fiber
        .admits_generation_while_gated(destination.generation)
    {
        return Err(TransferGatedError::DestinationInactive);
    }
    for source in sources {
        if !source
            .owner
            .fiber
            .admits_generation_while_gated(source.owner.generation)
        {
            return Err(TransferGatedError::SourceInactive);
        }
        if !source
            .provider
            .fiber
            .admits_generation_while_gated(source.provider.generation)
        {
            return Err(TransferGatedError::ProviderInactive);
        }
    }
    for observer in observers {
        if !observer
            .owner
            .fiber
            .admits_generation_while_gated(observer.owner.generation)
        {
            return Err(TransferGatedError::SourceInactive);
        }
        if !observer
            .provider
            .fiber
            .admits_generation_while_gated(observer.provider.generation)
        {
            return Err(TransferGatedError::ProviderInactive);
        }
    }

    let mut journal_fibers = vec![destination.fiber];
    journal_fibers.extend(sources.iter().map(|source| source.owner.fiber));
    journal_fibers.sort_by_key(|fiber| Arc::as_ptr(fiber));
    journal_fibers.dedup_by(|left, right| Arc::ptr_eq(left, right));
    let mut journals: Vec<_> = journal_fibers
        .iter()
        .map(|fiber| fiber.disposables.lock())
        .collect();
    let mut source_indices = Vec::with_capacity(sources.len());
    for (idx, source) in sources.iter().enumerate() {
        let source_index = journal_fibers
            .binary_search_by_key(&Arc::as_ptr(source.owner.fiber), |fiber| Arc::as_ptr(fiber))
            .expect("source journal was included");
        if source_indices
            .iter()
            .zip(&sources[..idx])
            .any(|(&prev_idx, prev_source)| {
                prev_idx == source_index && prev_source.token == source.token
            })
        {
            return Err(TransferGatedError::SourceObligationLost);
        }
        if !journals[source_index].contains(source.token) {
            return Err(TransferGatedError::SourceObligationLost);
        }
        source_indices.push(source_index);
    }
    let output = step.publish().map_err(TransferGatedError::PublishRefused)?;

    let destination_index = journal_fibers
        .binary_search_by_key(&Arc::as_ptr(destination.fiber), |fiber| Arc::as_ptr(fiber))
        .expect("destination journal was included");
    let mut moved_tokens = Vec::with_capacity(sources.len());
    for (&source_index, source) in source_indices.iter().zip(sources) {
        if source_index == destination_index {
            moved_tokens.push(source.token);
        } else {
            let obligation = journals[source_index]
                .remove(source.token)
                .expect("source obligation was checked unique under the same journal lock");
            moved_tokens.push(journals[destination_index].push(obligation));
        }
    }
    let callback = journals[destination_index].push(cleanup);
    step.commit_owner_tokens(&moved_tokens);
    Ok((callback, moved_tokens, output))
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
mod tests {
    use super::{
        ExactGeneration, NoPublish, PublishRefused, PublishStep, push_gated_generation,
        transfer_gated_trilateral_generation,
    };

    struct AssertAllThreeGatesLocked<'a> {
        source: &'a crate::fiber::Fiber,
        destination: &'a crate::fiber::Fiber,
        provider: &'a crate::fiber::Fiber,
    }

    impl PublishStep for AssertAllThreeGatesLocked<'_> {
        type Output = ();
        type Error = PublishRefused;

        fn publish(&mut self) -> Result<(), PublishRefused> {
            assert!(
                self.source.service_mutation_gate.is_locked()
                    && self.destination.service_mutation_gate.is_locked()
                    && self.provider.service_mutation_gate.is_locked(),
                "trilateral transfer must hold service_mutation_gate on all three participants"
            );
            Ok(())
        }
    }
    use crate::Context;
    use crate::effect::sync_cleanup;
    use std::sync::{Arc, Barrier};

    struct TrilateralAliasCase {
        name: &'static str,
        src_idx: usize,
        dst_idx: usize,
        prv_idx: usize,
        expect_same_token: bool,
    }

    #[test]
    fn trilateral_transfer_stack_gate_dedup_and_zero_alloc_table() {
        const CASES: &[TrilateralAliasCase] = &[
            TrilateralAliasCase {
                name: "three_distinct_ascending_ptrs",
                src_idx: 0,
                dst_idx: 1,
                prv_idx: 2,
                expect_same_token: false,
            },
            TrilateralAliasCase {
                name: "three_distinct_descending_ptrs",
                src_idx: 2,
                dst_idx: 1,
                prv_idx: 0,
                expect_same_token: false,
            },
            TrilateralAliasCase {
                name: "source_aliases_destination_distinct_provider",
                src_idx: 0,
                dst_idx: 0,
                prv_idx: 2,
                expect_same_token: true,
            },
            TrilateralAliasCase {
                name: "source_aliases_provider_distinct_destination",
                src_idx: 0,
                dst_idx: 2,
                prv_idx: 0,
                expect_same_token: false,
            },
            TrilateralAliasCase {
                name: "destination_aliases_provider_distinct_source",
                src_idx: 2,
                dst_idx: 0,
                prv_idx: 0,
                expect_same_token: false,
            },
            TrilateralAliasCase {
                name: "all_three_roles_alias_single_fiber",
                src_idx: 1,
                dst_idx: 1,
                prv_idx: 1,
                expect_same_token: true,
            },
        ];

        let mut failures = Vec::new();
        for case in CASES {
            let mut roots = [Context::new(), Context::new(), Context::new()];
            roots.sort_by_key(|ctx| Arc::as_ptr(ctx.fiber()));
            let fibers = [
                Arc::clone(roots[0].fiber()),
                Arc::clone(roots[1].fiber()),
                Arc::clone(roots[2].fiber()),
            ];
            let gens = [
                fibers[0].capture_generation().unwrap(),
                fibers[1].capture_generation().unwrap(),
                fibers[2].capture_generation().unwrap(),
            ];

            if !case.expect_same_token {
                let (bump, ()) = push_gated_generation(
                    &fibers[case.dst_idx],
                    &gens[case.dst_idx],
                    sync_cleanup(|| {}),
                    &mut NoPublish,
                )
                .unwrap();
                assert!(fibers[case.dst_idx].remove_disposable(bump).is_some());
            }
            let (initial_token, ()) = push_gated_generation(
                &fibers[case.src_idx],
                &gens[case.src_idx],
                sync_cleanup(|| {}),
                &mut NoPublish,
            )
            .unwrap();

            let run_transfer = || {
                transfer_gated_trilateral_generation(
                    ExactGeneration {
                        fiber: &fibers[case.src_idx],
                        generation: &gens[case.src_idx],
                    },
                    initial_token,
                    ExactGeneration {
                        fiber: &fibers[case.dst_idx],
                        generation: &gens[case.dst_idx],
                    },
                    ExactGeneration {
                        fiber: &fibers[case.prv_idx],
                        generation: &gens[case.prv_idx],
                    },
                    &mut AssertAllThreeGatesLocked {
                        source: &fibers[case.src_idx],
                        destination: &fibers[case.dst_idx],
                        provider: &fibers[case.prv_idx],
                    },
                )
            };

            let result = if case.expect_same_token {
                #[cfg(not(target_family = "wasm"))]
                {
                    crate::test_harness::CountingAlloc::assert_zero_allocs(case.name, run_transfer)
                }
                #[cfg(target_family = "wasm")]
                {
                    run_transfer()
                }
            } else {
                run_transfer()
            };

            match result {
                Ok((new_token, ())) => {
                    if (new_token == initial_token) != case.expect_same_token {
                        failures.push(format!(
                            "[{}] token identity mismatch (same={}, expected={})",
                            case.name,
                            new_token == initial_token,
                            case.expect_same_token
                        ));
                    }
                    if !fibers[case.dst_idx].disposables.lock().contains(new_token) {
                        failures.push(format!(
                            "[{}] destination journal missing transferred obligation",
                            case.name
                        ));
                    }
                    if !case.expect_same_token
                        && fibers[case.src_idx]
                            .disposables
                            .lock()
                            .contains(initial_token)
                    {
                        failures.push(format!(
                            "[{}] source journal retained moved obligation",
                            case.name
                        ));
                    }
                }
                Err(err) => {
                    failures.push(format!("[{}] unexpected error: {err:?}", case.name));
                }
            }
        }

        assert!(
            failures.is_empty(),
            "TrilateralAliasCase failures ({}):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn opposing_concurrent_trilateral_transfers_acquire_sorted_gates_without_deadlock() {
        let roots = [Context::new(), Context::new(), Context::new()];
        let f0 = Arc::clone(roots[0].fiber());
        let f1 = Arc::clone(roots[1].fiber());
        let f2 = Arc::clone(roots[2].fiber());
        let g0 = f0.capture_generation().unwrap();
        let g1 = f1.capture_generation().unwrap();
        let g2 = f2.capture_generation().unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let t_a = {
            let (f0, f1, f2) = (Arc::clone(&f0), Arc::clone(&f1), Arc::clone(&f2));
            let (g0, g1, g2) = (g0.clone(), g1.clone(), g2.clone());
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..64 {
                    let (tok, ()) =
                        push_gated_generation(&f0, &g0, sync_cleanup(|| {}), &mut NoPublish)
                            .unwrap();
                    let (moved, ()) = transfer_gated_trilateral_generation(
                        ExactGeneration {
                            fiber: &f0,
                            generation: &g0,
                        },
                        tok,
                        ExactGeneration {
                            fiber: &f1,
                            generation: &g1,
                        },
                        ExactGeneration {
                            fiber: &f2,
                            generation: &g2,
                        },
                        &mut NoPublish,
                    )
                    .unwrap();
                    assert!(f1.remove_disposable(moved).is_some());
                }
            })
        };
        let t_b = {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..64 {
                    let (tok, ()) =
                        push_gated_generation(&f2, &g2, sync_cleanup(|| {}), &mut NoPublish)
                            .unwrap();
                    let (moved, ()) = transfer_gated_trilateral_generation(
                        ExactGeneration {
                            fiber: &f2,
                            generation: &g2,
                        },
                        tok,
                        ExactGeneration {
                            fiber: &f0,
                            generation: &g0,
                        },
                        ExactGeneration {
                            fiber: &f1,
                            generation: &g1,
                        },
                        &mut NoPublish,
                    )
                    .unwrap();
                    assert!(f0.remove_disposable(moved).is_some());
                }
            })
        };
        t_a.join().unwrap();
        t_b.join().unwrap();
    }

    #[test]
    fn push_gated_portable_call_rejects_duplicate_source_tokens_before_publish() {
        use super::{TransferGatedError, TransferSource, push_gated_portable_call};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountedPublish<'a>(&'a AtomicUsize, Vec<crate::effect::DisposableToken>);
        impl PublishStep for CountedPublish<'_> {
            type Output = &'static str;
            type Error = PublishRefused;
            fn publish(&mut self) -> Result<Self::Output, Self::Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok("committed")
            }
            fn commit_owner_tokens(&mut self, tokens: &[crate::effect::DisposableToken]) {
                self.1.extend_from_slice(tokens);
            }
        }

        let roots = [Context::new(), Context::new(), Context::new()];
        let src_a = Arc::clone(roots[0].fiber());
        let src_b = Arc::clone(roots[1].fiber());
        let dst = Arc::clone(roots[2].fiber());
        let gen_a = src_a.capture_generation().unwrap();
        let gen_b = src_b.capture_generation().unwrap();
        let gen_dst = dst.capture_generation().unwrap();

        let (tok_a, ()) =
            push_gated_generation(&src_a, &gen_a, sync_cleanup(|| {}), &mut NoPublish).unwrap();
        let (tok_b, ()) =
            push_gated_generation(&src_b, &gen_b, sync_cleanup(|| {}), &mut NoPublish).unwrap();

        // 1. Duplicate (source_index, token) must fail closed with publish_invocations == 0.
        let publish_invocations = AtomicUsize::new(0);
        let dup_sources = [
            TransferSource {
                owner: ExactGeneration {
                    fiber: &src_a,
                    generation: &gen_a,
                },
                provider: ExactGeneration {
                    fiber: &dst,
                    generation: &gen_dst,
                },
                token: tok_a,
            },
            TransferSource {
                owner: ExactGeneration {
                    fiber: &src_a,
                    generation: &gen_a,
                },
                provider: ExactGeneration {
                    fiber: &dst,
                    generation: &gen_dst,
                },
                token: tok_a,
            },
        ];
        let mut step = CountedPublish(&publish_invocations, Vec::new());
        let dup_res = push_gated_portable_call(
            ExactGeneration {
                fiber: &src_a,
                generation: &gen_a,
            },
            ExactGeneration {
                fiber: &dst,
                generation: &gen_dst,
            },
            &dup_sources,
            &[],
            sync_cleanup(|| {}),
            &mut step,
        );
        assert!(matches!(
            dup_res,
            Err(TransferGatedError::SourceObligationLost)
        ));
        assert_eq!(publish_invocations.load(Ordering::SeqCst), 0);
        assert!(
            src_a.disposables.lock().contains(tok_a),
            "source token stays intact on refusal"
        );

        // 2. Distinct multi-source transfer moves both tokens into destination atomically.
        let ok_sources = [
            TransferSource {
                owner: ExactGeneration {
                    fiber: &src_a,
                    generation: &gen_a,
                },
                provider: ExactGeneration {
                    fiber: &dst,
                    generation: &gen_dst,
                },
                token: tok_a,
            },
            TransferSource {
                owner: ExactGeneration {
                    fiber: &src_b,
                    generation: &gen_b,
                },
                provider: ExactGeneration {
                    fiber: &dst,
                    generation: &gen_dst,
                },
                token: tok_b,
            },
        ];
        let mut ok_step = CountedPublish(&publish_invocations, Vec::new());
        let (cb_tok, moved, out) = push_gated_portable_call(
            ExactGeneration {
                fiber: &src_a,
                generation: &gen_a,
            },
            ExactGeneration {
                fiber: &dst,
                generation: &gen_dst,
            },
            &ok_sources,
            &[],
            sync_cleanup(|| {}),
            &mut ok_step,
        )
        .expect("distinct sources transfer cleanly");
        assert_eq!(out, "committed");
        assert_eq!(publish_invocations.load(Ordering::SeqCst), 1);
        assert_eq!(moved.len(), 2);
        assert_eq!(ok_step.1, moved);
        assert!(!src_a.disposables.lock().contains(tok_a));
        assert!(!src_b.disposables.lock().contains(tok_b));
        assert!(dst.disposables.lock().contains(cb_tok));
    }
}
