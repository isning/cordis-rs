//! Fiber — the era-local lifecycle carrier of one execution allocation (mirrors
//! `fiber.ts`).
//!
//! - A fiber owns a set of disposables (effects) registered by its plugin.
//! - The **SemanticTarget** combines committed apply input with the exact
//!   publication assignment of every fixed dependency slot. Target drift
//!   drives `unload → reload`; the protocol lives in the private `InertiaSlot`.
//! - [`FiberHandle`] is the public handle returned by
//!   [`Context::spawn`](crate::Context::spawn); the `Fiber` body is
//!   `pub(crate)` so the public-handle/private-Fiber split is enforced by
//!   visibility, not convention (ADR 0004).
//!
//! ## File map
//!
//! | file | contents |
//! |---|---|
//! | `mod` | `Fiber` (private), [`FiberState`], [`FiberHandle`], [`Context::spawn_attributed`], [`Context::run`] |
//! | `spawn` | the spawn transaction — [`Context::spawn`], [`SpawnError`], [`PluginFailure`], and the creation-cancellation guard |
//! | `spawn_state` | `SpawnState` — the installed spawn record, lock discipline, and purpose-specific snapshots |
//! | `inertia` | `InertiaSlot` — the settle protocol's single home: the ops, the `SemanticTarget` cell, and the three lifecycle passes (initial spawn, convergence, restart) |
//! | `settle_ctx` | the settle context — attribution and the lifecycle-entry refusal (ADR 0019) |
//! | `era` | [`FiberHandle::era_swap`] — one live-source claim, full old terminal barrier, fresh sibling-era successor, and final convergence (ADR 0030) |

mod era;
mod inertia;
mod settle_ctx;
#[cfg(feature = "experimental-foreign")]
pub(crate) use settle_ctx::drain_joined as with_drain_joined_attribution;
pub(crate) use settle_ctx::{
    capture_attribution as capture_settle_attribution, with_attribution as with_settle_attribution,
};
mod spawn;
mod spawn_state;
#[cfg(test)]
pub(crate) use spawn_state::InstalledSpawn;

use crate::context::{Context, Root};
use crate::effect::{Cleanup, DisposableList, TaskRegistrationError};
use crate::registry::ResidencyClaim;
use parking_lot::Mutex;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

#[cfg(test)]
pub(crate) struct EraJournalProbe {
    pub(crate) target: FiberId,
    pub(crate) reached: Arc<std::sync::Barrier>,
    pub(crate) resume: Arc<std::sync::Barrier>,
}

#[cfg(test)]
pub(crate) static ERA_JOURNAL_PROBE: parking_lot::Mutex<Option<Arc<EraJournalProbe>>> =
    parking_lot::Mutex::new(None);

static NEXT_FIBER_CREATION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Opaque, Runtime-local correlation identity for one Fiber.
///
/// An ID carries no lookup or lifecycle authority. Its representation is
/// deliberately private; only equality, hashing, cloning, and debugging are
/// semantic operations.
#[derive(Clone)]
pub struct FiberId(Arc<u64>);

impl PartialEq for FiberId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for FiberId {}
impl std::hash::Hash for FiberId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

impl fmt::Debug for FiberId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FiberId(..)")
    }
}

impl FiberId {
    fn fresh() -> Self {
        Self(Arc::new(
            NEXT_FIBER_CREATION_SEQ.fetch_add(1, Ordering::Relaxed),
        ))
    }

    pub(crate) fn sort_key(&self) -> (u64, usize) {
        (*self.0, Arc::as_ptr(&self.0) as usize)
    }
}
use std::time::Duration;

pub(crate) use inertia::InertiaSlot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GenerationClosed;

/// Exact identity of one open apply generation on a Fiber.
///
/// This is deliberately pointer identity rather than a public counter. A
/// retained foreign capability can compare only against the Fiber that issued
/// it and cannot manufacture or advance generation identity.
#[derive(Clone)]
#[cfg(feature = "internal-api")]
pub(crate) struct GenerationId(Arc<GenerationState>);

#[cfg(feature = "internal-api")]
struct GenerationState {
    #[cfg(feature = "experimental-foreign")]
    portable_execution_domain: std::sync::OnceLock<crate::service::PortableExecutionDomain>,
}

#[cfg(feature = "internal-api")]
impl GenerationId {
    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn portable_domain(&self) -> Option<&crate::service::PortableExecutionDomain> {
        self.0.portable_execution_domain.get()
    }

    #[inline]
    pub(crate) fn as_token(&self) -> u64 {
        Arc::as_ptr(&self.0) as usize as u64
    }

    fn fresh() -> Self {
        Self(Arc::new(GenerationState {
            #[cfg(feature = "experimental-foreign")]
            portable_execution_domain: std::sync::OnceLock::new(),
        }))
    }
}

#[cfg(feature = "internal-api")]
impl PartialEq for GenerationId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(feature = "internal-api")]
impl Eq for GenerationId {}
use inertia::SemanticTarget;
pub use spawn::{PluginFailure, PluginFailureKind, SpawnError};
#[cfg(feature = "internal-api")]
#[doc(hidden)]
pub use spawn::{
    RetainedSpawnOutcome, admit_prepared_retaining_initial_failure,
    spawn_prepared_retaining_initial_failure,
};
use spawn_state::SpawnState;

/// Semantic role of a Fiber in a Runtime snapshot.
///
/// This classification exposes no Registry grouping or lifecycle authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiberRole {
    /// The Runtime's one permanent root Fiber.
    Root,
    /// An ordinary Registry-resident Fiber.
    Ordinary,
}

/// Published lifecycle state of a Fiber.
///
/// The state is semantic rather than representational: it has no default,
/// numeric representation, ordering, or serialization contract. A transition
/// becomes observable only at the lifecycle barrier documented by the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiberState {
    /// The current generation is open and its Plugin apply may register effects.
    Loading,
    /// The current generation applied successfully and its effects are live.
    Active,
    /// The current SemanticTarget has a Missing assignment; no apply is live.
    Pending,
    /// The generation gate is closed and owned cleanup is in progress.
    Unloading,
    /// Apply failed and the failed generation's rollback has completed.
    Failed,
    /// Terminal generation cleanup has completed; the Fiber cannot activate again.
    Disposed,
}

impl FiberState {
    /// Private index used only by the reliable-publication bookkeeping. This is
    /// deliberately a match, not a public discriminant or representation.
    fn publication_index(self) -> usize {
        match self {
            Self::Loading => 0,
            Self::Active => 1,
            Self::Pending => 2,
            Self::Unloading => 3,
            Self::Failed => 4,
            Self::Disposed => 5,
        }
    }
}

struct StatePublicationInner {
    current: FiberState,
    revisions: [u64; 6],
    /// Total number of committed publications. Unlike a per-state revision,
    /// any transition advances it, so a reader can prove that no publication
    /// landed between two points in time.
    sequence: u64,
}

/// Reliable state-publication cell. `Notify` is only a wake hint; per-state
/// revisions are the durable observation truth, so a waiter cannot miss a
/// requested transient publication even when another state is published before
/// it is polled again.
struct StatePublication {
    inner: Mutex<StatePublicationInner>,
    changed: tokio::sync::Notify,
}

impl StatePublication {
    fn new(initial: FiberState) -> Self {
        let mut revisions = [0; 6];
        revisions[initial.publication_index()] = 1;
        Self {
            inner: Mutex::new(StatePublicationInner {
                current: initial,
                revisions,
                sequence: 0,
            }),
            changed: tokio::sync::Notify::new(),
        }
    }

    fn current(&self) -> FiberState {
        self.inner.lock().current
    }

    fn publish(&self, next: FiberState) -> Option<FiberState> {
        let old = {
            let mut inner = self.inner.lock();
            let old = inner.current;
            if old == next {
                return None;
            }
            inner.current = next;
            let revision = &mut inner.revisions[next.publication_index()];
            *revision = revision
                .checked_add(1)
                .expect("state publication revision overflow");
            inner.sequence = inner
                .sequence
                .checked_add(1)
                .expect("state publication sequence overflow");
            old
        };
        Some(old)
    }

    fn notify(&self) {
        self.changed.notify_waiters();
    }

    /// Current state together with the total publication sequence.
    fn observe(&self) -> (FiberState, u64) {
        let inner = self.inner.lock();
        (inner.current, inner.sequence)
    }

    fn sequence(&self) -> u64 {
        self.inner.lock().sequence
    }

    fn snapshot(&self, target: FiberState) -> (FiberState, u64) {
        let inner = self.inner.lock();
        (inner.current, inner.revisions[target.publication_index()])
    }

    async fn wait_for(
        &self,
        target: FiberState,
        timeout: Duration,
    ) -> std::result::Result<(), WaitStateError> {
        let (_, baseline_revision) = self.snapshot(target);
        self.wait_for_after(target, baseline_revision, timeout)
            .await
    }

    async fn wait_for_after(
        &self,
        target: FiberState,
        baseline_revision: u64,
        timeout: Duration,
    ) -> std::result::Result<(), WaitStateError> {
        let (current, revision) = self.snapshot(target);
        if current == target || revision != baseline_revision {
            return Ok(());
        }

        // Armed only once the wait must actually park: satisfied waits and
        // unrepresentable deadlines never need the scheduler thread.
        let deadline = crate::deadline::watchdog(timeout)
            .map_err(|crate::deadline::DeadlineUnavailable| WaitStateError::DeadlineUnavailable)?;
        tokio::pin!(deadline);
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (current, revision) = self.snapshot(target);
            if current == target || revision != baseline_revision {
                return Ok(());
            }

            tokio::select! {
                _ = &mut deadline => {
                    // Publication wins the tie: a task resumed late can find
                    // the deadline and the publication wake ready together,
                    // and `select!` picks between them at random. Only a
                    // final snapshot that still misses the requested
                    // publication reports `Elapsed`.
                    let (current, revision) = self.snapshot(target);
                    return if current == target || revision != baseline_revision {
                        Ok(())
                    } else {
                        Err(WaitStateError::Elapsed)
                    };
                }
                _ = &mut notified => {}
            }
        }
    }
}

#[cfg(test)]
mod state_publication_tests {
    use super::{FiberState, StatePublication};
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::sync::Arc;
    use std::time::Duration;

    crate::test_harness::cordis_test! {
    async fn requested_publication_survives_state_notification_race() {
        let state = StatePublication::new(FiberState::Pending);
        let (_, before_loading) = state.snapshot(FiberState::Loading);

        state.publish(FiberState::Loading);
        state.notify();
        state.publish(FiberState::Active);
        state.notify();

        state
            .wait_for_after(
                FiberState::Loading,
                before_loading,
                Duration::from_millis(20),
            )
            .await
            .expect("the durable Loading revision survives a superseding Active publication");
        assert_eq!(state.current(), FiberState::Active);
    }
    }

    crate::test_harness::cordis_test! {
    async fn unbounded_waits_resolve_on_publication_without_a_deadline() {
        // An unrepresentable deadline never elapses and arms no scheduler
        // entry; satisfied and pending waits must both still resolve.
        let timeout = Duration::MAX;
        let immediate = StatePublication::new(FiberState::Active);
        for _ in 0..20 {
            immediate
                .wait_for(FiberState::Active, timeout)
                .await
                .expect("the already-published target resolves immediately");
        }

        let state = Arc::new(StatePublication::new(FiberState::Pending));
        let waiter = {
            let state = state.clone();
            tokio::spawn(async move { state.wait_for(FiberState::Active, timeout).await })
        };
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!waiter.is_finished(), "an unbounded wait stays pending");

        state.publish(FiberState::Active);
        state.notify();
        waiter
            .await
            .expect("waiter task stays alive")
            .expect("the publication satisfies an unbounded wait");
    }
    }

    crate::test_harness::cordis_test! {
    async fn early_publication_resolves_an_armed_wait() {
        let state = Arc::new(StatePublication::new(FiberState::Pending));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let waiter = {
            let state = state.clone();
            tokio::spawn(async move {
                let wait = state.wait_for(FiberState::Active, Duration::from_secs(600));
                tokio::pin!(wait);
                assert!(futures::poll!(&mut wait).is_pending());
                entered_tx.send(()).unwrap();
                wait.await
            })
        };
        entered_rx.await.unwrap();
        state.publish(FiberState::Active);
        state.notify();
        waiter
            .await
            .expect("waiter task stays alive")
            .expect("the publication satisfies the wait");
        // Dropping the resolved wait's arm removes its scheduler entry
        // exactly; `deadline::tests` proves that on an isolated scheduler.
    }
    }
}

/// Successor-specific cause of a committed era replacement that could not hand off a fresh Fiber.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EraSwapFailure {
    /// The fresh successor's initial apply failed after allocation.
    #[error("successor apply failed: {0}")]
    SuccessorApply(PluginFailure),
    /// Framework invalidation prevented delivery of the fresh successor.
    #[error("the fresh successor was lost before handoff")]
    SuccessorLost,
}

/// Failure of one identity-breaking fresh-era replacement attempt.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EraSwapError {
    /// Candidate belongs to another Plugin contract.
    #[error("prepared change targets a different plugin contract")]
    PluginContractMismatch,
    /// The source Fiber was already closing or terminal before the source claim.
    #[error("fiber is closed")]
    Closed,
    /// Lifecycle recursion was refused before the source claim.
    #[error("{0}")]
    Recursion(LifecycleRecursion),
    /// The source claim committed, but no successor can be handed off.
    #[error("era replacement incomplete: {0}")]
    Incomplete(EraSwapFailure),
}

/// Successful outcome of one typed same-Fiber update attempt.
///
/// Precommit control may veto without reaching lifecycle commit. Once commit is
/// admitted, the final transformed candidate is authoritative and completion
/// reports the resulting quiescent Active or stable Pending state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The final accepted candidate committed on this same Fiber.
    Committed(FiberState),
    /// Precommit control returned successfully without reaching its private tail;
    /// the old authoritative generation remains unchanged.
    Vetoed,
}

/// Failure of one typed same-Fiber update attempt.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UpdateError {
    /// Candidate belongs to another Plugin contract.
    #[error("prepared change targets a different plugin contract")]
    PluginContractMismatch,
    /// The target was already terminal at update entry.
    #[error("fiber is closed")]
    Closed,
    /// Same-Fiber lifecycle recursion was refused.
    #[error("{0}")]
    Recursion(LifecycleRecursion),
    /// A precommit Mapper/Around callback failed.
    #[error("update control failed: {0}")]
    Control(crate::events::InvocationFailure),
    /// Awaited control completed after lifecycle admission became terminal.
    #[error("fiber lost update admission before commit")]
    AdmissionLost,
    /// The candidate committed, but applying its generation failed.
    #[error("plugin apply failed: {0}")]
    Apply(PluginFailure),
}

/// Current diagnosis for one declared dependency that prevents activation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg(feature = "internal-api")]
pub enum DependencyDiagnosis {
    /// The selected exact realm has no active occurrence.
    Missing {
        /// Required semantic Service name.
        service: crate::service::ServiceName,
    },
    /// The Runtime has permanently bound the name to another exact contract.
    ContractMismatch {
        /// Required semantic Service name.
        service: crate::service::ServiceName,
        /// Exact executor-local contract declared by the consumer.
        expected: crate::service::ExecutorLocalContract,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DependencyEdge {
    pub(crate) service: String,
    pub(crate) realm: crate::context::RealmKey,
    #[cfg(feature = "internal-api")]
    pub(crate) executor_local_contract: Option<crate::service::ExecutorLocalContract>,
}

impl DependencyEdge {
    pub(crate) fn new(service: String, realm: crate::context::RealmKey) -> Self {
        Self {
            service,
            realm,
            #[cfg(feature = "internal-api")]
            executor_local_contract: None,
        }
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn executor_local(
        service: String,
        realm: crate::context::RealmKey,
        contract: crate::service::ExecutorLocalContract,
    ) -> Self {
        Self {
            service,
            realm,
            executor_local_contract: Some(contract),
        }
    }
}

/// Tracks only a cleanup claimed by a generation drain. Manual claims are
/// independent obligations and are deliberately outside the drain barrier.
struct DrainCleanup {
    completed: AtomicBool,
    done: tokio::sync::Notify,
}

impl DrainCleanup {
    fn new() -> Self {
        Self {
            completed: AtomicBool::new(false),
            done: tokio::sync::Notify::new(),
        }
    }

    async fn wait(&self) {
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.completed.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

struct DrainCleanupOwner(Arc<DrainCleanup>);

impl Drop for DrainCleanupOwner {
    fn drop(&mut self) {
        self.0.completed.store(true, Ordering::SeqCst);
        self.0.done.notify_waiters();
    }
}

#[cfg(any(test, feature = "internal-api"))]
#[derive(Clone, Debug, PartialEq, Eq)]
/// A failure contained while draining a terminal Fiber.
pub struct TerminalCleanupFailure {
    /// How the cleanup failed.
    pub kind: crate::effect::EffectFailureKind,
    /// Diagnostic reported by the cleanup.
    pub diagnostic: String,
}

/// Internal lifecycle state shared by the FiberHandle clones for one Fiber.
///
/// `pub(crate)` on purpose (ADR 0004): callers receive the opaque [`FiberHandle`]
/// control handle and [`FiberId`] correlation value, never the Fiber body.
/// Strictly monotonic terminal lifecycle bits for a [`Fiber`].
///
/// Bits can only transition `0 -> 1` via `fetch_or`; once set they never clear.
/// `GRAPH_TERMINAL` and `TEARDOWN_CLAIMED` are orthogonal: a group disposal
/// marking `GRAPH_TERMINAL` never strips `TEARDOWN_CLAIMED` from the single
/// teardown owner that must drive `teardown_body()` through `DISPOSED`.
pub(crate) struct TerminalPhase(AtomicU8);

impl TerminalPhase {
    const GRAPH_TERMINAL: u8 = 1 << 0;
    const TEARDOWN_CLAIMED: u8 = 1 << 1;
    const DISPOSED: u8 = 1 << 2;

    const fn new() -> Self {
        Self(AtomicU8::new(0))
    }

    pub(crate) fn mark_graph_terminal(&self) {
        self.0.fetch_or(Self::GRAPH_TERMINAL, Ordering::SeqCst);
    }

    pub(crate) fn is_graph_terminal(&self) -> bool {
        (self.0.load(Ordering::SeqCst) & Self::GRAPH_TERMINAL) != 0
    }

    /// Monotonically claim terminal teardown ownership. Returns `true` if
    /// another owner already claimed it.
    pub(crate) fn claim_teardown(&self) -> bool {
        (self.0.fetch_or(Self::TEARDOWN_CLAIMED, Ordering::SeqCst) & Self::TEARDOWN_CLAIMED) != 0
    }

    pub(crate) fn is_teardown_claimed(&self) -> bool {
        (self.0.load(Ordering::SeqCst) & Self::TEARDOWN_CLAIMED) != 0
    }

    pub(crate) fn mark_disposed(&self) {
        self.0.fetch_or(Self::DISPOSED, Ordering::SeqCst);
    }

    pub(crate) fn is_disposed(&self) -> bool {
        (self.0.load(Ordering::SeqCst) & Self::DISPOSED) != 0
    }
}

/// Reversible, active-phase orthogonal runtime flags for a [`Fiber`].
pub(crate) struct FiberRuntimeFlags(AtomicU8);

impl FiberRuntimeFlags {
    pub(crate) const GENERATION_REPLACING: u8 = 1 << 0;
    pub(crate) const DRAINING: u8 = 1 << 1;
    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) const CAPTURING_CLEANUP: u8 = 1 << 2;
    pub(crate) const CREATION_PENDING: u8 = 1 << 3;
    pub(crate) const APPLIED: u8 = 1 << 4;

    const fn new() -> Self {
        Self(AtomicU8::new(0))
    }

    pub(crate) fn set(&self, flag: u8) {
        self.0.fetch_or(flag, Ordering::SeqCst);
    }

    pub(crate) fn clear(&self, flag: u8) {
        self.0.fetch_and(!flag, Ordering::SeqCst);
    }

    pub(crate) fn contains(&self, flag: u8) -> bool {
        (self.0.load(Ordering::SeqCst) & flag) != 0
    }
}

struct RuntimeFlagGuard<'a> {
    flags: &'a FiberRuntimeFlags,
    bit: u8,
}

impl<'a> RuntimeFlagGuard<'a> {
    fn acquire(flags: &'a FiberRuntimeFlags, bit: u8) -> Self {
        flags.set(bit);
        Self { flags, bit }
    }
}

impl Drop for RuntimeFlagGuard<'_> {
    fn drop(&mut self) {
        self.flags.clear(self.bit);
    }
}

pub(crate) struct Fiber {
    id: FiberId,
    /// Per-Runtime completion and observation executor binding.
    runtime: Arc<crate::runtime::RuntimeBinding>,
    /// Strictly monotonic terminal lifecycle bits (`GRAPH_TERMINAL | TEARDOWN_CLAIMED | DISPOSED`).
    pub(crate) terminal: TerminalPhase,
    /// Reversible active-phase runtime flags (`GENERATION_REPLACING`, `DRAINING`,
    /// `CAPTURING_CLEANUP`, `CREATION_PENDING`, `APPLIED`).
    pub(crate) runtime_flags: FiberRuntimeFlags,
    #[cfg(feature = "internal-api")]
    generation_closing: tokio::sync::watch::Sender<u64>,
    /// Exact identity of the generation whose gate can currently open. A
    /// fresh identity is installed before every apply; old capabilities never
    /// compare equal after a replacement.
    #[cfg(feature = "internal-api")]
    generation: Mutex<GenerationId>,
    /// Serializes exact Service mutation with the synchronous generation-close claim.
    pub(crate) service_mutation_gate: Mutex<()>,
    dispose_done: tokio::sync::Notify,
    /// Display name resolved from the plugin name.
    pub(crate) name: String,
    /// Exact dependency slots. Foreign replacement can install a new set.
    dependency_edges: Mutex<Arc<[DependencyEdge]>>,
    /// Current lifecycle state plus reliable publication history.
    state: StatePublication,
    /// Effects registered during `apply`; drained on every unload.
    pub(crate) disposables: Mutex<DisposableList>,
    /// A drain whose caller was cancelled may leave its already-claimed cleanup
    /// running on the completion runtime. A successor drain joins that exact
    /// cleanup before claiming older entries or publishing a terminal barrier.
    drain_cleanup: Mutex<Option<Arc<DrainCleanup>>>,
    #[cfg(any(test, feature = "internal-api"))]
    terminal_cleanup_failures: Mutex<Vec<TerminalCleanupFailure>>,
    #[cfg(any(test, feature = "internal-api"))]
    runtime_domain_member: Mutex<Option<crate::plugin::RuntimeDomainMemberLease>>,
    #[cfg(any(test, feature = "internal-api"))]
    runtime_domain_shutdown: Mutex<Option<crate::plugin::RuntimeDomainShutdown>>,
    /// The settle protocol slot. Everything about when this fiber may
    /// settle, what target it settles toward, and who owes a wakeup lives
    /// in [`InertiaSlot`] — never touch its fields outside that impl.
    pub(crate) slot: InertiaSlot,
    /// The normalized failure of the last failed apply, if any (set iff
    /// the last settle ended Failed). Normalization happens once, at the
    /// boundary that still knew the error's type (see `spawn`).
    pub(crate) error: Mutex<Option<Arc<PluginFailure>>>,
    /// Deep module owning the optional spawn-time record, its lock, and all
    /// purpose-specific snapshots (ADR 0023).
    pub(crate) spawn_state: SpawnState,
    /// The exact private Registry residency capability for this Fiber.
    pub(crate) residency: Mutex<Option<ResidencyClaim>>,
    /// Parent fiber cleanup token for ungrouped `SpawnOrigin::Foreign` children (`AP-68`).
    #[cfg(feature = "experimental-foreign")]
    pub(crate) parent_disposable:
        Mutex<Option<(std::sync::Weak<Fiber>, crate::effect::DisposableToken)>>,
    /// Test-only source mutant: stop a drain after its first claimed cleanup.
    #[cfg(test)]
    t112_mutate_stop_after_first_cleanup: AtomicBool,
    /// Test-only source mutant: let a stale capability issue into a replacement journal.
    #[cfg(all(test, feature = "experimental-foreign"))]
    pub(crate) t111_mutate_admit_stale_generation: AtomicBool,
    pub(crate) explicit_restart_count: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for Fiber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fiber")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("state", &self.state())
            .finish()
    }
}

impl Fiber {
    fn broadcast_generation_closing(&self) {
        #[cfg(feature = "internal-api")]
        self.generation_closing.send_modify(|revision| {
            *revision = revision
                .checked_add(1)
                .expect("generation closing revision exhausted")
        });
    }

    /// Central notification hook whenever a generation closes or transitions out
    /// of an open admission state.
    pub(crate) fn transition_generation_closed(&self) {
        self.broadcast_generation_closing();
    }

    /// Allocate one fresh Fiber with an unforgeable correlation identity.
    #[cfg(test)]
    pub(crate) fn new(name: impl Into<String>) -> Arc<Self> {
        Self::new_with_edges(name, Vec::new())
    }

    #[cfg(test)]
    pub(crate) fn new_with_edges(
        name: impl Into<String>,
        dependency_edges: Vec<DependencyEdge>,
    ) -> Arc<Self> {
        Self::new_with_runtime(
            name,
            dependency_edges,
            crate::runtime::RuntimeBinding::shared_unattached(),
        )
    }

    pub(crate) fn new_with_runtime(
        name: impl Into<String>,
        dependency_edges: Vec<DependencyEdge>,
        runtime: Arc<crate::runtime::RuntimeBinding>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: FiberId::fresh(),
            runtime,
            terminal: TerminalPhase::new(),
            runtime_flags: FiberRuntimeFlags::new(),
            #[cfg(feature = "internal-api")]
            generation_closing: tokio::sync::watch::channel(0).0,
            #[cfg(feature = "internal-api")]
            generation: Mutex::new(GenerationId::fresh()),
            service_mutation_gate: Mutex::new(()),
            dispose_done: tokio::sync::Notify::new(),
            name: name.into(),
            dependency_edges: Mutex::new(dependency_edges.into()),
            state: StatePublication::new(FiberState::Pending),
            disposables: Mutex::new(DisposableList::new()),
            drain_cleanup: Mutex::new(None),
            #[cfg(any(test, feature = "internal-api"))]
            terminal_cleanup_failures: Mutex::new(Vec::new()),
            #[cfg(any(test, feature = "internal-api"))]
            runtime_domain_member: Mutex::new(None),
            #[cfg(any(test, feature = "internal-api"))]
            runtime_domain_shutdown: Mutex::new(None),
            slot: InertiaSlot::new(),
            error: Mutex::new(None),
            spawn_state: SpawnState::new(),
            residency: Mutex::new(None),
            #[cfg(feature = "experimental-foreign")]
            parent_disposable: Mutex::new(None),
            #[cfg(test)]
            t112_mutate_stop_after_first_cleanup: AtomicBool::new(false),
            #[cfg(all(test, feature = "experimental-foreign"))]
            t111_mutate_admit_stale_generation: AtomicBool::new(false),
            explicit_restart_count: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The root fiber: permanently ACTIVE, no spawn state, and no dependency edges.
    pub(crate) fn root(runtime: Arc<crate::runtime::RuntimeBinding>) -> Arc<Self> {
        let fiber = Self::new_with_runtime("root", Vec::new(), runtime);
        fiber.set_state(FiberState::Active);
        fiber
    }

    pub(crate) fn id(&self) -> &FiberId {
        &self.id
    }

    pub(crate) fn dependency_edges(&self) -> Arc<[DependencyEdge]> {
        self.dependency_edges.lock().clone()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn swap_dependency_edges(
        &self,
        next: Arc<[DependencyEdge]>,
    ) -> Arc<[DependencyEdge]> {
        std::mem::replace(&mut *self.dependency_edges.lock(), next)
    }

    /// Current published lifecycle state.
    pub(crate) fn state(&self) -> FiberState {
        self.state.current()
    }

    /// Construction-only state publication. Runtime transitions go through
    /// [`Self::transition`] so visibility drift and postcommit observation keep
    /// their ordering.
    pub(crate) fn set_state(&self, state: FiberState) {
        self.state.publish(state);
    }

    /// Publish one lifecycle transition, commit any Service-visibility drift,
    /// wake reliable state waiters, then publish immutable Runtime observation
    /// records for the committed transition. No-op transitions emit nothing.
    /// Construction-time transitions (`Fiber::new`/`Fiber::root`) keep
    /// using `set_state` directly — no listener can exist that early.
    pub(crate) async fn transition(self: &Arc<Self>, next: FiberState) {
        let old = self.state();
        if old == next {
            return;
        }
        // Service visibility is a lifecycle fact, not declared Plugin metadata.
        // Active-boundary transitions publish the provider state and the complete
        // dependent recheck obligation in one ServiceStore semantic commit
        // (ADR 0031). Non-visibility transitions keep the direct state write.
        let root = self.spawn_state.root();
        let (visibility, drift) = if (old == FiberState::Active) != (next == FiberState::Active) {
            match root.as_ref() {
                Some(root) => root.services.commit_fiber_transition(root, self, old, next),
                None => {
                    self.set_state(next);
                    (Vec::new(), None)
                }
            }
        } else {
            self.set_state(next);
            (Vec::new(), None)
        };
        if let (Some(root), Some(drift)) = (root.as_ref(), drift) {
            // Kicks are acceleration only and deliberately run after releasing
            // ServiceStore synchronization.
            drift.kick(root);
        }

        // Reliable state wakeups are protocol signals, separate from optional
        // Runtime observation. Revisions were committed with the state write;
        // the wake comes only after the state transition's durable follow-up.
        if matches!(old, FiberState::Loading | FiberState::Active)
            || matches!(
                next,
                FiberState::Unloading | FiberState::Failed | FiberState::Disposed
            )
        {
            self.transition_generation_closed();
        }
        self.state.notify();

        if let Some(root) = root {
            for slot in visibility {
                let id = crate::observation::ServicePublicationId(slot.occurrence);
                let next_active = next == FiberState::Active;
                root.observations.publish(
                    crate::observation::RuntimeObservation::ServiceVisibility {
                        service: slot.service,
                        realm: crate::ServiceRealm::new(root.realm_membership.clone(), slot.realm),
                        previous: (old == FiberState::Active).then(|| id.clone()),
                        current: next_active.then_some(id),
                        #[cfg(feature = "experimental-foreign")]
                        portable: next_active.then_some(slot.portable).flatten(),
                    },
                );
            }
            root.observations
                .publish(crate::observation::RuntimeObservation::FiberState {
                    fiber: self.id().clone(),
                    previous: old,
                    current: next,
                });
        }
    }

    /// This fiber's own context (spawn scope + fiber handle), while the
    /// spawn state is known. The root fiber has none.
    pub(crate) fn fiber_ctx(self: &Arc<Self>) -> Option<Context> {
        self.spawn_state.context_for(self)
    }

    /// Close mutation admission under the same gate held by exact Service control.
    pub(crate) fn claim_terminal(&self) -> bool {
        let root = self.spawn_state.root();
        let _roster = root.as_ref().map(|root| root.harness_terminal_gate.lock());
        let _gate = self.service_mutation_gate.lock();
        self.claim_terminal_while_gated()
    }

    pub(crate) fn claim_terminal_while_gated(&self) -> bool {
        let already_claimed = self.terminal.claim_teardown();
        if !already_claimed {
            self.transition_generation_closed();
        }
        already_claimed
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn generation_while_gated(&self) -> GenerationId {
        self.generation.lock().clone()
    }

    pub(crate) fn mark_terminal(&self) {
        let root = self.spawn_state.root();
        let _roster = root.as_ref().map(|root| root.harness_terminal_gate.lock());
        let _gate = self.service_mutation_gate.lock();
        self.claim_terminal_while_gated();
    }

    pub(crate) fn try_mark_replacing(&self) -> bool {
        let root = self.spawn_state.root();
        let _roster = root.as_ref().map(|root| root.harness_terminal_gate.lock());
        let _gate = self.service_mutation_gate.lock();
        if self.terminal.is_teardown_claimed() {
            return false;
        }
        self.runtime_flags
            .set(FiberRuntimeFlags::GENERATION_REPLACING);
        self.transition_generation_closed();
        true
    }

    /// Capture the exact currently admitted generation.
    #[cfg(feature = "internal-api")]
    pub(crate) fn capture_generation(&self) -> std::result::Result<GenerationId, GenerationClosed> {
        let _gate = self.service_mutation_gate.lock();
        self.assert_can_register()?;
        Ok(self.generation.lock().clone())
    }

    /// Validate one previously issued generation identity at a single gate
    /// linearization point.
    #[cfg(feature = "internal-api")]
    pub(crate) fn admits_generation(&self, generation: &GenerationId) -> bool {
        let _gate = self.service_mutation_gate.lock();
        self.admits_generation_while_gated(generation)
    }

    /// Validate an exact generation while the caller holds this Fiber's
    /// `service_mutation_gate`.
    #[cfg(feature = "internal-api")]
    pub(crate) fn admits_generation_while_gated(&self, generation: &GenerationId) -> bool {
        self.assert_can_register().is_ok() && *self.generation.lock() == *generation
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn bind_portable_execution_domain(
        &self,
        generation: &GenerationId,
        domain: crate::service::PortableExecutionDomain,
    ) -> Result<(), crate::capability::PortableCapabilityError> {
        let _gate = self.service_mutation_gate.lock();
        if !self.admits_generation_while_gated(generation) {
            return Err(crate::capability::PortableCapabilityError::StaleGeneration);
        }
        match generation.0.portable_execution_domain.get() {
            Some(bound) if bound.same_identity(&domain) => Ok(()),
            Some(_) => {
                Err(crate::capability::PortableCapabilityError::ExecutionDomainBindingConflict)
            }
            None => {
                let _ = generation.0.portable_execution_domain.set(domain);
                Ok(())
            }
        }
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn ensure_portable_execution_domain(
        &self,
        generation: &GenerationId,
    ) -> Result<crate::service::PortableExecutionDomain, GenerationClosed> {
        self.commit_generation_operation(generation, || {
            generation
                .0
                .portable_execution_domain
                .get_or_init(crate::service::PortableExecutionDomain::reentrant)
                .clone()
        })
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn portable_execution_domain(
        &self,
        generation: &GenerationId,
    ) -> Result<Option<crate::service::PortableExecutionDomain>, GenerationClosed> {
        let _gate = self.service_mutation_gate.lock();
        if !self.admits_generation_while_gated(generation) {
            return Err(GenerationClosed);
        }
        Ok(generation.portable_domain().cloned())
    }

    /// Commit one bookkeeping-only semantic operation against an exact generation.
    ///
    /// The closure runs while generation replacement and terminal close are
    /// excluded by the same gate that owns those lifecycle claims. It must not
    /// invoke user code, poll a future, await, notify, or destroy user values.
    #[cfg(feature = "internal-api")]
    pub(crate) fn commit_generation_operation<T>(
        &self,
        generation: &GenerationId,
        commit: impl FnOnce() -> T,
    ) -> std::result::Result<T, GenerationClosed> {
        let _gate = self.service_mutation_gate.lock();
        if !self.admits_generation_while_gated(generation) {
            return Err(GenerationClosed);
        }
        Ok(commit())
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn dispose_foreign_generation(
        self: &Arc<Self>,
        generation: &GenerationId,
    ) -> Result<(), ()> {
        self.dispose_transaction(|fiber| *fiber.generation.lock() == *generation, false)
            .await
    }

    /// Install the unforgeable identity for the apply that is about to open.
    #[cfg(feature = "internal-api")]
    fn open_generation(&self) {
        let _gate = self.service_mutation_gate.lock();
        *self.generation.lock() = GenerationId::fresh();
        self.broadcast_generation_closing();
    }

    /// Whether this fiber can still create effects, i.e. it has not been
    /// disposed. Deliberately *not* named `is_active`: that name collides
    /// with [`FiberState::Active`], while this predicate is true for
    /// Pending/Loading/Failed fibers too.
    pub(crate) fn is_alive(&self) -> bool {
        !self.terminal.is_graph_terminal()
    }

    /// Error out when creating effects on a disposed fiber (mirrors TS
    /// `assertActive`, fiber.ts:224-227).
    pub(crate) fn assert_alive(&self) -> std::result::Result<(), GenerationClosed> {
        if self.is_alive() {
            Ok(())
        } else {
            Err(GenerationClosed)
        }
    }

    /// Fail fast on *new registrations* against a fiber whose generation
    /// is closed: stable Pending (never applied or converged inactive),
    /// stable Failed (parked after rollback), Unloading (mid-reload or
    /// mid-dispose), or already gone. Only Loading and Active admit —
    /// registration anywhere else would either strand its cleanup behind
    /// an already-taken drain snapshot or leak the obligation into the
    /// next generation's journal. Lifecycle ops (`FiberHandle::restart`) keep
    /// plain `assert_alive`: they serialize through the inertia slot
    /// instead of refusing. The root fiber's generation stays open for
    /// the runtime's duration (it is permanently Active).
    pub(crate) fn assert_can_register(&self) -> std::result::Result<(), GenerationClosed> {
        self.assert_alive()?;
        if self.terminal.is_teardown_claimed()
            || self
                .runtime_flags
                .contains(FiberRuntimeFlags::GENERATION_REPLACING)
        {
            return Err(GenerationClosed);
        }
        match self.state() {
            FiberState::Loading | FiberState::Active => Ok(()),
            FiberState::Pending
            | FiberState::Unloading
            | FiberState::Failed
            | FiberState::Disposed => Err(GenerationClosed),
        }
    }

    /// Store (or clear) the parked-failure cell. The cell holds only
    /// normalized framework-owned data (kind plus owned diagnostic), so
    /// no user destruction can run under its lock.
    fn store_error(&self, next: Option<Arc<PluginFailure>>) {
        *self.error.lock() = next;
    }

    /// Take the parked failure out of the cell — the spawn path's move
    /// of the initial apply's failure into [`SpawnError::InitialApply`].
    pub(crate) fn take_error(&self) -> Option<Arc<PluginFailure>> {
        self.error.lock().take()
    }

    /// Names of declared dependencies currently missing from the service
    /// store. Startup diagnostics report these for PENDING fibers (feeds
    /// `pending_missing`). The authoritative exact edges are owned by this Fiber.
    pub(crate) fn missing_from(&self, root: &Root) -> Vec<String> {
        self.dependency_edges()
            .iter()
            .filter(|edge| {
                matches!(
                    root.services.dependency_resolution(
                        &edge.realm,
                        &edge.service,
                        #[cfg(feature = "internal-api")]
                        edge.executor_local_contract.as_ref(),
                    ),
                    crate::service::ServiceDependencyResolution::Missing
                )
            })
            .map(|edge| edge.service.clone())
            .collect()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn dependency_diagnostics_from(&self, root: &Root) -> Vec<DependencyDiagnosis> {
        self.dependency_edges()
            .iter()
            .filter_map(|edge| {
                match root.services.dependency_resolution(
                    &edge.realm,
                    &edge.service,
                    edge.executor_local_contract.as_ref(),
                ) {
                    crate::service::ServiceDependencyResolution::Assigned(_) => None,
                    crate::service::ServiceDependencyResolution::Missing => {
                        Some(DependencyDiagnosis::Missing {
                            service: crate::service::ServiceName::new(edge.service.clone()),
                        })
                    }
                    crate::service::ServiceDependencyResolution::ContractMismatch => {
                        Some(DependencyDiagnosis::ContractMismatch {
                            service: crate::service::ServiceName::new(edge.service.clone()),
                            expected: edge.executor_local_contract.clone().expect(
                                "name-only native dependencies have no contract mismatch state",
                            ),
                        })
                    }
                }
            })
            .collect()
    }

    async fn wait_claimed_drain_cleanup(&self) {
        let pending = self.drain_cleanup.lock().clone();
        if let Some(pending) = pending {
            pending.wait().await;
        }
    }

    /// Run one claimed cleanup and report its failure, if any. The
    /// execution itself ([`crate::effect::execute_cleanup`]) contains
    /// panics and normalizes returned errors into one
    /// [`EffectFailure`](crate::effect::EffectFailure); here the failure
    /// becomes a diagnostic on the fiber's logger (stderr fallback) and
    /// the drain moves on — a cleanup failure is always per-item and
    /// secondary: it never replaces the lifecycle operation's own error
    /// and never strands the remaining cleanups (service withdrawals,
    /// listener removals, timer cancellation).
    ///
    /// The reporting channel is resolved before the user code runs:
    /// spawn_state is stable across the drain, so this is observably the
    /// same logger an execution-time lookup would find — the root fiber
    /// has no spawn state and keeps the stderr fallback.
    pub(crate) async fn run_cleanup_contained(self: &Arc<Self>, cleanup: Cleanup) {
        let async_cleanup = cleanup.async_cleanup();
        let logger = self.fiber_ctx().map(|ctx| ctx.logger());
        // Once claimed, execution is framework-owned. Async cleanup starts on
        // Cordis's completion runtime; sync cleanup keeps lifecycle-executor
        // ordering. Only the outcome channel is awaited. A cancelled drain
        // abandons the wait, never the half-run cleanup (LF-07). The detached
        // execution reinstalls the settle bracket, so lifecycle entries from
        // inside the cleanup refuse exactly as inline execution did (ADR 0019).
        let (tx, rx) = tokio::sync::oneshot::channel();
        let fiber = self.clone();
        let report_logger = logger.clone();
        let completion = Arc::new(DrainCleanup::new());
        *self.drain_cleanup.lock() = Some(completion.clone());
        let work = async move {
            // The final owner is the detached task, including when its
            // outcome receiver is dropped by a cancelled creation pass.
            let _completion = DrainCleanupOwner(completion);

            let outcome = settle_ctx::bracket(fiber, async move {
                crate::effect::execute_cleanup(cleanup).await.finish().await
            })
            .await;
            if let Err(outcome) = tx.send(outcome)
                && let Some(failure) = outcome
            {
                // nobody is left to receive it — the exactly-one
                // diagnostic report still lands
                crate::effect::report_cleanup_failure(report_logger.as_ref(), &failure);
            }
        };
        let binding = self.runtime_binding();
        if async_cleanup {
            binding.detach_cleanup(work);
        } else {
            // A synchronous cleanup finishes in its first poll, so this owner
            // never reaches the hand-off; it runs wherever its drain runs.
            crate::effect::CallerDriven::new(binding, None, work).await;
        }
        // `Err` means the framework task ended before publishing an outcome;
        // the exact cleanup claim remains consumed either way.
        if let Ok(Some(failure)) = rx.await {
            #[cfg(any(test, feature = "internal-api"))]
            if self
                .runtime_flags
                .contains(FiberRuntimeFlags::CAPTURING_CLEANUP)
            {
                self.terminal_cleanup_failures
                    .lock()
                    .push(TerminalCleanupFailure {
                        kind: failure.kind(),
                        diagnostic: failure.diagnostic().to_owned(),
                    });
            }
            crate::effect::report_cleanup_failure(logger.as_ref(), &failure);
        }
    }

    /// Run the cleanups the given tokens resolve to, **LIFO**, each
    /// exactly once (claimed before it runs) and contained: a failing or
    /// panicking cleanup is normalized, reported, and the sequence
    /// continues, so one broken cleanup never strands the rest. Tokens
    /// that no longer resolve (early manual claims) are skipped.
    pub(crate) async fn run_tokens_contained(
        self: &Arc<Self>,
        tokens: Vec<crate::effect::DisposableToken>,
    ) {
        for token in tokens.into_iter().rev() {
            if let Some(cleanup) = self.remove_disposable(token) {
                self.run_cleanup_contained(cleanup).await;
                #[cfg(test)]
                if self
                    .t112_mutate_stop_after_first_cleanup
                    .load(Ordering::SeqCst)
                {
                    break;
                }
            }
        }
    }

    /// Remove every obligation (LIFO) and run each exactly once, each
    /// contained. Tokens are claimed *before* their cleanup runs, so an
    /// effect cannot execute twice.
    ///
    /// The drain mark is live across the whole run: `Context::run` tasks
    /// are being joined in here, so their observer entries on this fiber
    /// must refuse instead of waiting out a drain that awaits them
    /// (ADR 0019).
    pub(crate) async fn drain_disposables(self: &Arc<Self>) {
        self.wait_claimed_drain_cleanup().await;
        let tokens: Vec<_> = self.disposables.lock().tokens();
        let _draining = RuntimeFlagGuard::acquire(&self.runtime_flags, FiberRuntimeFlags::DRAINING);
        self.run_tokens_contained(tokens).await;
    }

    /// Reconstruct the exact semantic settle target from Fiber-owned edges,
    /// committed effective input, and current visible publication assignments.
    fn compute_target(&self, root: &Root) -> SemanticTarget {
        let input = self
            .spawn_state
            .effective_input()
            .expect("settled plugin fibers have committed effective input");
        let assignments = self
            .dependency_edges()
            .iter()
            .map(|edge| {
                let publication = root
                    .services
                    .dependency_resolution(
                        &edge.realm,
                        &edge.service,
                        #[cfg(feature = "internal-api")]
                        edge.executor_local_contract.as_ref(),
                    )
                    .occurrence();
                (edge.clone(), publication)
            })
            .collect();
        SemanticTarget::new(input, assignments)
    }

    /// Best-effort driver for an already committed Service target recheck.
    /// Durable truth was recorded before this entry; executor availability
    /// and single-driver ownership live in [`InertiaSlot::kick`](inertia::InertiaSlot::kick).
    pub(crate) fn kick_committed_recheck(self: &Arc<Self>, root: &Arc<Root>) {
        self.slot.kick(self, root);
    }

    /// One settle pass: tear down whatever is live, then (re-)apply
    /// toward `target`. Shared by initial spawn, restart, and the
    /// convergence loop.
    ///
    /// `owns_first_apply` is `true` only for the creation's initial pass:
    /// while the spawn transaction is pending, a convergence pass that
    /// won the slot in the spawn window must leave the first apply to
    /// that pass — re-running it would double-apply, and a won-back
    /// success would swallow a first-apply failure that is the creation's
    /// `InitialApply` ending (LF-01/LF-07).
    ///
    /// Refuses to run on a disposed fiber (a dispose must be final even if
    /// a racing notification re-computes a all-present SemanticTarget),
    /// converts an `apply` panic into the Failed state instead of letting
    /// it escape — otherwise the fiber would stay LOADING forever and
    /// [`FiberHandle::ready`](FiberHandle::ready) would hang — and tears down whatever a
    /// failed apply registered before settling on Failed. Upstream's
    /// `_reload` catch reaches the same teardown through its inactive state;
    /// this port drains directly but deliberately keeps the exact failed
    /// SemanticTarget parked (ADR 0031). Same-target notifications are absorbed;
    /// a changed effective input or publication assignment can settle again, and
    /// explicit restart retains its same-target bypass.
    async fn settle_once(self: &Arc<Self>, target: &SemanticTarget, owns_first_apply: bool) {
        // the settle bracket: every user-code phase below (apply bodies and
        // cleanups) runs while this
        // fiber's slot is held, so lifecycle entries on this fiber
        // refuse from inside it instead of waiting on the pass that must
        // first return (ADR 0019)
        settle_ctx::bracket(
            self.clone(),
            self.settle_once_inner(target, owns_first_apply),
        )
        .await
    }

    async fn settle_once_inner(self: &Arc<Self>, target: &SemanticTarget, owns_first_apply: bool) {
        if !self.is_alive() {
            return; // disposed: never re-apply
        }
        match self.state() {
            FiberState::Active | FiberState::Failed | FiberState::Loading => {
                self.transition(FiberState::Unloading).await;
                self.drain_disposables().await;
            }
            // Recover any remaining un-popped disposables if a prior inline
            // settle pass was cancelled mid-Unloading. Because every caller of
            // `settle_once_inner` holds the exclusive `InertiaSlot` and
            // `drain_disposables` pops each token before running it, re-entry
            // is idempotent and cannot double-dispose already-drained tokens.
            FiberState::Unloading => {
                self.drain_disposables().await;
            }
            // Pending: never applied, no effects to drain.
            // Disposed: unreachable through the liveness guard above, kept
            // explicit so the match stays exhaustive. Every arm is spelled
            // out so a future FiberState variant breaks this match at
            // compile time instead of silently landing in a no-op
            // (fail-fast, STATE_TABLE posture).
            FiberState::Pending | FiberState::Disposed => {}
        }
        if target.has_missing() {
            // Pending attests no apply outcome. Clear any stale parked failure
            // before publishing the state so state/error meaning is already
            // coherent when observers see Pending.
            self.store_error(None);
            self.transition(FiberState::Pending).await;
            return;
        }
        // First-apply ownership (LF-01): while the spawn transaction is
        // pending, only its initial pass may run the first apply. A
        // convergence pass that won the slot in that window leaves the
        // fiber Pending — the durable committed recheck keeps drift visible,
        // and the waiting initial pass settles toward the live target.
        if !owns_first_apply
            && self
                .runtime_flags
                .contains(FiberRuntimeFlags::CREATION_PENDING)
            && !self.runtime_flags.contains(FiberRuntimeFlags::APPLIED)
        {
            return;
        }
        match self.spawn_state.apply_snapshot() {
            Ok(state) => {
                // A committed restart/update closes old-generation admission
                // synchronously before its detached owner starts. Re-open only
                // at the new generation's Loading boundary, before user apply
                // may register anything into its fresh journal.
                #[cfg(feature = "internal-api")]
                self.open_generation();
                self.runtime_flags
                    .clear(FiberRuntimeFlags::GENERATION_REPLACING);
                self.transition(FiberState::Loading).await;
                let ctx = state.scope.with_fiber(self.clone());
                // Containment is the boundary's catch-and-convert policy: a
                // panicking apply becomes the Failed state below instead of
                // unwinding through the settle loop (which would leave the
                // fiber LOADING forever and hang `FiberHandle::ready`).
                // AssertUnwindSafe posture: plugin state may be inconsistent
                // after the panic, which is exactly why the fiber goes to
                // FAILED and its error is recorded rather than retried
                // blindly.
                let outcome = crate::contained::catch_contained(
                    state.plugin.clone().apply_boxed(ctx.clone()),
                )
                .await;
                self.runtime_flags.set(FiberRuntimeFlags::APPLIED);
                match outcome {
                    Ok(Ok(())) => {
                        self.store_error(None);
                        self.transition(FiberState::Active).await;
                    }
                    Ok(Err(failure)) => {
                        // Close the generation gate before rollback begins.
                        // Failed is a post-rollback publication, never the
                        // rollback-in-progress marker.
                        self.transition(FiberState::Unloading).await;
                        self.drain_disposables().await;
                        self.store_error(Some(Arc::new(failure)));
                        self.transition(FiberState::Failed).await;
                    }
                    Err(panic) => {
                        self.transition(FiberState::Unloading).await;
                        self.drain_disposables().await;
                        self.store_error(Some(Arc::new(PluginFailure::panicked(panic))));
                        self.transition(FiberState::Failed).await;
                    }
                }
            }
            Err(_) => {
                unreachable!("settling a plugin Fiber requires installed spawn state")
            }
        }
    }

    /// Drive the initial settle pass of a freshly spawned fiber — the
    /// claim choreography and its justifications live in
    /// [`InertiaSlot::initial_spawn_pass`](inertia::InertiaSlot::initial_spawn_pass);
    /// this method keeps the spawn path's entry point on `Fiber`, where
    /// the spawn transaction calls it. The outcome tells the transaction
    /// which ending the creation reached.
    pub(crate) async fn initial_settle(
        self: &Arc<Self>,
        root: &Arc<Root>,
        retain_failure: bool,
    ) -> inertia::InitialOutcome {
        self.slot
            .initial_spawn_pass(self, root, retain_failure)
            .await
    }

    /// Complete the terminal disposal transaction. The first caller commits
    /// Open-to-Closing while holding the lifecycle slot, then drives the
    /// owner's synchronous prefix inline; at the owner's first `Pending` it is
    /// handed to framework completion and the caller only awaits its outcome.
    /// Every racing/later caller waits for the same full cleanup + Disposed +
    /// exact-unlink barrier.
    pub(crate) async fn dispose(self: &Arc<Self>) {
        let _ = self.dispose_transaction(|_| true, true).await;
    }

    async fn dispose_transaction<F>(
        self: &Arc<Self>,
        matches_generation: F,
        completed_is_success: bool,
    ) -> Result<(), ()>
    where
        F: FnOnce(&Self) -> bool + Send,
    {
        if self.terminal.is_disposed() {
            return completed_is_success.then_some(()).ok_or(());
        }
        // Cancellation while waiting here is precommit and therefore inert.
        self.slot.claim().await;
        if self.terminal.is_disposed() {
            self.slot.abandon();
            return completed_is_success.then_some(()).ok_or(());
        }

        enum TerminalClaim {
            Stale,
            Joined,
            Owner,
        }
        let claim = {
            let root = self.spawn_state.root();
            let _roster = root.as_ref().map(|root| root.harness_terminal_gate.lock());
            let _gate = self.service_mutation_gate.lock();
            if !matches_generation(self) {
                TerminalClaim::Stale
            } else if self.claim_terminal_while_gated() {
                TerminalClaim::Joined
            } else {
                TerminalClaim::Owner
            }
        };
        match claim {
            TerminalClaim::Stale => {
                self.slot.abandon();
                return Err(());
            }
            TerminalClaim::Joined => {
                // The committed owner may have released the settle slot before its
                // exact Registry unlink completed. Give the slot back, then join
                // the owner's stronger terminal barrier rather than returning early.
                self.slot.abandon();
                self.wait_dispose_complete().await;
                return Ok(());
            }
            TerminalClaim::Owner => {}
        }

        // Open-to-Closing is committed. No await occurs between the claim and
        // the caller-driven owner, and the owner leaves the caller at its first
        // `Pending`, so neither caller cancellation nor a caller that stops
        // polling can stop it.
        let report = self
            .spawn_state
            .root()
            .map(|root| crate::framework_task::PanicReport {
                logger: root.logger.logger_for_fiber(&self.name),
                operation: "fiber dispose",
                context: format!("fiber={:?}", self.name),
            });
        let binding = self.runtime_binding();
        let fiber = self.clone();
        crate::effect::CallerDriven::new(binding, report, async move {
            fiber.complete_claimed_dispose().await;
        })
        .await;
        Ok(())
    }

    /// Finish a terminal disposal after the caller has won `disposing` and
    /// owns the lifecycle slot. This is the single implementation of the full
    /// terminal barrier shared by ordinary disposal and era replacement.
    pub(crate) async fn complete_claimed_dispose(self: &Arc<Self>) {
        settle_ctx::bracket(self.clone(), async {
            self.teardown_body().await;
            self.slot.abandon();
        })
        .await;
        // Completion includes exact residency release/prune; publish only after
        // the Registry barrier is complete.
        self.release_residency();
        self.publish_dispose_complete();
    }

    async fn wait_dispose_complete(&self) {
        loop {
            let notified = self.dispose_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.terminal.is_disposed() {
                return;
            }
            notified.await;
        }
    }

    fn publish_dispose_complete(&self) {
        self.terminal.mark_disposed();
        self.dispose_done.notify_waiters();
    }

    fn declare_graph_terminal(self: &Arc<Self>) {
        self.runtime_flags
            .clear(FiberRuntimeFlags::CREATION_PENDING);
        self.terminal.mark_graph_terminal();
        self.slot.settle_rechecks_terminal();
        // mark dead BEFORE draining: every registration path (provide,
        // listeners, effects, spawn) gates on is_alive(), so this closes
        // the dispose-window TOCTOU — work pushed while cleanups run
        // fails fast with InactiveEffect instead of stranding slots and
        // hooks after the drain has already passed.
        //
        // The fiber's declared edges leave the index with its death mark
        // (ADR 0016): a
        // provide landing later in the drain window finds no entry, one
        // wasted kick fewer than the scan this replaced, which found the
        // fiber and let kick's alive gate absorb it. The root handle is
        // copied out under the spawn-state lock and the unregister runs
        // after its release — no nested acquisition (ADR 0010 decision 4).
        let root = self.spawn_state.root();
        if let Some(root) = root {
            root.deps.unregister(self);
        }
    }

    /// The shared teardown body: drain every committed cleanup LIFO,
    /// withdraw the publications, mark the fiber dead, and unregister
    /// its dependency edges. Runs inside the settle bracket with the
    /// inertia slot owned by the caller — `dispose` claimed it, the
    /// initial pass holds it throughout, and the creation-cancellation
    /// guard inherits or claims it; the caller releases the slot
    /// afterwards.
    ///
    /// Idempotent against partial progress: an interrupted teardown
    /// (caller cancellation landing mid-drain) is completed by the
    /// creation guard's re-run — the journal claims each occurrence
    /// before running it, the death mark and edge unregister are
    /// one-synchronous-step, and a completed teardown (Disposed) is
    /// detected at the top so no transition regresses. The resumed drain
    /// joins a previously claimed cleanup before running remaining entries
    /// or publishing Disposed.
    async fn teardown_body(self: &Arc<Self>) {
        // the creation window closes with the teardown, whatever ended it
        self.runtime_flags
            .clear(FiberRuntimeFlags::CREATION_PENDING);
        if self.state() == FiberState::Disposed {
            return; // a prior teardown ran to completion
        }
        self.transition(FiberState::Unloading).await;
        self.declare_graph_terminal();
        self.slot.pin_inactive();
        #[cfg(any(test, feature = "internal-api"))]
        self.terminal_cleanup_failures.lock().clear();
        {
            #[cfg(any(test, feature = "internal-api"))]
            let _capturing = RuntimeFlagGuard::acquire(
                &self.runtime_flags,
                FiberRuntimeFlags::CAPTURING_CLEANUP,
            );
            self.drain_disposables().await;
        }
        #[cfg(any(test, feature = "internal-api"))]
        {
            let runtime_domain_member = self.runtime_domain_member.lock().take();
            if let Some(runtime_domain_member) = runtime_domain_member {
                runtime_domain_member.release().await;
            }
        }
        self.transition(FiberState::Disposed).await;
        self.store_error(None);
    }

    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) fn terminal_cleanup_failures(&self) -> Vec<TerminalCleanupFailure> {
        self.terminal_cleanup_failures.lock().clone()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn runtime_root(&self) -> Option<Arc<Root>> {
        self.spawn_state.root()
    }

    pub(crate) fn runtime_binding(&self) -> Arc<crate::runtime::RuntimeBinding> {
        self.runtime.clone()
    }

    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) fn install_runtime_domain_member(
        &self,
        domain: crate::plugin::RuntimeDomainShutdown,
        member: crate::plugin::RuntimeDomainMemberLease,
        runtime: Arc<crate::runtime::RuntimeBinding>,
    ) {
        domain.bind_runtime(runtime);
        let replaced_domain = self.runtime_domain_shutdown.lock().replace(domain);
        let replaced = self.runtime_domain_member.lock().replace(member);
        debug_assert!(replaced_domain.is_none());
        debug_assert!(replaced.is_none());
    }

    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) fn runtime_domain_shutdown(&self) -> Option<crate::plugin::RuntimeDomainShutdown> {
        self.runtime_domain_shutdown.lock().clone()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn complete_harness_terminal(self: &Arc<Self>, owner: bool) {
        if !owner {
            self.wait_dispose_complete().await;
            return;
        }
        self.slot.claim().await;
        if self.terminal.is_disposed() {
            self.slot.abandon();
            return;
        }
        self.complete_claimed_dispose().await;
    }

    /// The creation-failure teardown: the caller owns the inertia slot
    /// (the initial pass holds it), the fiber's generation already ran
    /// its rollback inside the failed settle, and this completes the
    /// death mark, edge unregister, and exact residency release — the
    /// "no resident attempted Fiber" half of the failed-creation contract.
    /// The caller releases the slot afterwards.
    pub(crate) async fn creation_teardown(self: &Arc<Self>) {
        self.mark_terminal();
        settle_ctx::bracket(self.clone(), self.teardown_body()).await;
        self.force_unlink();
        self.publish_dispose_complete();
    }

    /// Completion of a caller-cancelled creation, driven by the spawn
    /// transaction's creation guard. The cancelled pass may have died
    /// holding the inertia slot — nobody else will release it — so slot
    /// ownership is *inherited* when the pass's ownership mark says so,
    /// and claimed normally otherwise (a kicked convergence can only be
    /// holding it transiently).
    pub(crate) async fn creation_interrupted_teardown(self: &Arc<Self>) {
        if self.slot.take_creation_ownership() {
            // the cancelled pass died holding the slot: inherit its
            // ownership and complete the teardown
            self.mark_terminal();
        } else {
            // the pass never owned the slot or released it before dying:
            // arbitrate against a concurrent dispose, then claim
            if self.claim_terminal() {
                // A terminal disposer already committed. Creation cleanup must
                // coalesce onto that same full barrier rather than report its
                // attempted Fiber gone before exact unlink/prune completes.
                self.wait_dispose_complete().await;
                return;
            }
            self.slot.claim().await;
            if self.terminal.is_disposed() {
                self.slot.abandon();
                return;
            }
        }
        settle_ctx::bracket(self.clone(), self.teardown_body()).await;
        self.slot.abandon();
        self.force_unlink();
        self.publish_dispose_complete();
    }

    /// Release this Fiber's exact Registry residency claim, idempotently.
    /// A disposal racing creation may have completed the Fiber teardown but
    /// not yet released residency when the creation path reports, so creation
    /// endings force the exact unlink themselves. The claim prunes only its
    /// still-current empty allocation.
    pub(crate) fn force_unlink(self: &Arc<Self>) {
        self.release_residency();
    }

    pub(crate) fn release_residency(&self) {
        #[cfg(feature = "experimental-foreign")]
        {
            let parent_entry = self.parent_disposable.lock().take();
            if let Some((parent, token)) = parent_entry
                && let Some(parent) = parent.upgrade()
            {
                drop(parent.remove_disposable(token));
            }
        }
        let claim = self.residency.lock().take();
        if let Some(claim) = claim {
            let root = self.spawn_state.root();
            let snapshot = root
                .as_ref()
                .map(|root| crate::observation::fiber_snapshot(root, self));
            claim.release();
            if let (Some(root), Some(fiber)) = (root, snapshot) {
                root.observations
                    .publish(crate::observation::RuntimeObservation::FiberResidency {
                        change: crate::observation::ResidencyChange::Removed,
                        fiber,
                    });
            }
        }
    }

    /// Claim a previously registered cleanup obligation without running
    /// it; returns the cleanup, if the occurrence was still
    /// generation-owned. The caller drops or runs it *after* any lock it
    /// holds has released (ADR 0010 two-phase).
    pub(crate) fn remove_disposable(
        &self,
        token: crate::effect::DisposableToken,
    ) -> Option<Cleanup> {
        self.disposables.lock().remove(token)
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn replace_disposable(
        &self,
        token: crate::effect::DisposableToken,
        replacement: Cleanup,
    ) -> Result<Cleanup, Cleanup> {
        self.disposables.lock().replace(token, replacement)
    }
}

pub(crate) fn refuse_group_removal_recursion<'a>(
    fibers: impl IntoIterator<Item = &'a Arc<Fiber>>,
) -> std::result::Result<(), LifecycleRecursion> {
    for fiber in fibers {
        settle_ctx::refuse_recursion(fiber, LifecycleOperation::RemovePlugins)?;
    }
    Ok(())
}

impl Context {
    /// Spawn a user-owned task carrying the caller's current settle-context
    /// attribution across the Tokio task boundary.
    ///
    /// Raw [`tokio::spawn`] starts with a fresh Tokio task-local scope, so code
    /// spawned from a Plugin apply/cleanup body would otherwise lose the
    /// allocation facts used to refuse a lifecycle self-wait. Use this when a
    /// spawned task remains part of the current settle dependency graph, such
    /// as fan-out work that the apply/cleanup body awaits before returning.
    ///
    /// Transferred attribution follows the source scope's lifetime: if the
    /// spawned task outlives that scope, the expired frames stop refusing
    /// lifecycle calls. The spawned task itself is user-owned; unlike
    /// [`Context::run`], it is not registered for generation drain/join.
    ///
    /// # Panics
    ///
    /// Panics when called without a current Tokio runtime, matching
    /// [`tokio::spawn`].
    pub fn spawn_attributed<F>(&self, task: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let attribution = settle_ctx::capture_attribution();
        tokio::spawn(settle_ctx::with_attribution(attribution, task))
    }

    /// Run a task bound to this context's fiber generation — the
    /// task-specific cleanup composition (ADR 0009 decision 5's W6
    /// home): a cooperative task the generation owns, drains, and
    /// joins.
    ///
    /// Registration commits into the generation **before** the task
    /// starts. Once committed, the task stays generation-owned
    /// regardless of what the caller does next — `run` is synchronous,
    /// so caller cancellation can only ever arrive after the commit it
    /// can no longer undo. When the generation closes (unload,
    /// restart/update replacement, failed-apply rollback, disposal),
    /// the drain runs every cleanup the task itself registered **first**
    /// (they were all pushed after the join-effect, so LIFO serves them
    /// first), and only then joins the task: the task observes its own
    /// resources tearing down and returns, and the join observes
    /// completion. A task's failure or panic is contained at that join
    /// and reported through the fiber's logger, never propagated into
    /// the drain.
    ///
    /// The task's output is consumed, never retained: the framework
    /// drops it inside the task as soon as the future resolves, so the
    /// output carries no `Send` bound (only the task future itself
    /// crosses to the executor). Neither the task's polling nor the
    /// output's destruction happens under a framework lock.
    ///
    /// # The ordering trick
    ///
    /// The join-effect is pushed **before** the task's own effects can be
    /// registered, so in a LIFO drain it runs *after* them: the
    /// task's stream-teardown effects run first, the task observes its
    /// inputs ending and returns, and only then does the drain join it.
    /// Pushing the join-effect after spawning instead races the task's
    /// own registrations — the task could land later effects that then
    /// run *after* the join, deadlocking the drain against a task
    /// whose inputs never closed. The [`JoinHandle`] parks in a cell
    /// because it does not exist at push time; the cleanup waits out
    /// that window, and the join itself runs inside the panic-containment
    /// boundary (ADR 0004) — a panicking task at drain is contained and
    /// reported, never propagated.
    ///
    /// # Errors
    ///
    /// [`TaskRegistrationError::InactiveContext`] when the fiber's
    /// generation is closed (stably Pending or Failed, draining, or
    /// disposed); [`TaskRegistrationError::ExecutorUnavailable`] when no
    /// async runtime is current to drive the task. Either refusal is
    /// pre-commit: nothing is registered and no task is started.
    ///
    /// [`JoinHandle`]: tokio::task::JoinHandle
    pub fn run<F>(&self, task: F) -> std::result::Result<(), TaskRegistrationError>
    where
        F: Future + Send + 'static,
    {
        let fiber = self.fiber().clone();
        fiber
            .assert_can_register()
            .map_err(|_| TaskRegistrationError::InactiveContext)?;
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| TaskRegistrationError::ExecutorUnavailable)?;
        // the parking cell: Pending until the spawn lands the handle,
        // Running while the task lives, Done once joined
        let cell: Arc<Mutex<RunSlot>> = Arc::new(Mutex::new(RunSlot::Pending));
        let parked = Arc::new(tokio::sync::Notify::new());
        let (join_cell, join_parked) = (cell.clone(), parked.clone());
        // the reporting channel for a panicking task at drain:
        // resolved at registration — the same fiber drains, so the name
        // is the one the task ran under
        let report_logger = self.logger();
        // The cleanup is a one-shot `FnOnce`: captures move straight into
        // the join loop, no re-clone per invocation.
        let task_logger = report_logger.clone();
        let cleanup: Cleanup = crate::effect::fut_cleanup(move || {
            Box::pin(async move {
                loop {
                    // enable-before-check: the spawn's park+notify can
                    // never be missed by a cleanup already waiting
                    let notified = join_parked.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let joined = {
                        let mut slot = join_cell.lock();
                        match std::mem::replace(&mut *slot, RunSlot::Done) {
                            RunSlot::Running(join) => Some(join),
                            RunSlot::Pending => {
                                // not spawned yet: restore and wait for
                                // the park (run() reaches it without any
                                // await in between)
                                *slot = RunSlot::Pending;
                                None
                            }
                            RunSlot::Done => return,
                        }
                    };
                    if let Some(join) = joined {
                        crate::contained::contain_join("ctx.run task", Some(&report_logger), join)
                            .await;
                        return;
                    }
                    notified.await;
                }
            }) as crate::effect::BoxFuture<()>
        });
        // join-effect first (see the ordering trick above); the gated
        // seam's only refusal here is admission, so map it onto the
        // operation's variant
        let (token, ()) = crate::gated::push_gated(&fiber, cleanup, &mut crate::gated::NoPublish)
            .map_err(|_| TaskRegistrationError::InactiveContext)?;

        // Spawn and park (`AP-57` / `DR2-B2`):
        // 1. Wrapper runs `catch_contained(run_task(scoped, task))`, drops `task`,
        //    reports any panic via `task_logger`, then calls `remove_disposable(token)`.
        // 2. Only when `removed.is_some()` (drain has not claimed the cleanup yet)
        //    does it transition `cell` to `Done` and notify waiters; otherwise the
        //    drain holds `Running(join)` and joins until task exit (ADR 0019).
        // 3. `Context::run` stores `Running(join)` only if `cell` is still `Pending`,
        //    dropping `join` outside the lock if already `Done`.
        let scoped = fiber.clone();
        let task_cell = cell.clone();
        let task_parked = parked.clone();
        let join: tokio::task::JoinHandle<()> = handle.spawn(async move {
            let outcome =
                crate::contained::catch_contained(settle_ctx::run_task(scoped.clone(), task)).await;
            if let Err(payload) = outcome {
                crate::contained::report_text(
                    Some(&task_logger),
                    format!("cordis: ctx.run task panicked: {payload}"),
                );
            }
            let removed = scoped.remove_disposable(token);
            let was_removed = removed.is_some();
            drop(removed);
            if was_removed {
                let stale = {
                    let mut slot = task_cell.lock();
                    std::mem::replace(&mut *slot, RunSlot::Done)
                };
                drop(stale);
                task_parked.notify_waiters();
            }
        });
        let stale_join = {
            let mut slot = cell.lock();
            if matches!(*slot, RunSlot::Pending) {
                *slot = RunSlot::Running(join);
                None
            } else {
                Some(join)
            }
        };
        drop(stale_join);
        parked.notify_waiters();
        Ok(())
    }
}

/// Where a [`Context::run`] task's [`JoinHandle`](tokio::task::JoinHandle)
/// parks between spawn and drain-join.
enum RunSlot {
    /// Effect pushed, task not yet spawned.
    Pending,
    /// Task spawned; the cleanup joins this handle.
    Running(tokio::task::JoinHandle<()>),
    /// Joined (or never spawned) — nothing left to wait for.
    Done,
}

/// A consumer's control handle for one delivered Fiber (mirrors `Fiber &
/// PromiseLike<Fiber>`; the promise mixin is JS-only — the port's
/// public-handle/private-Fiber split).
///
/// Cheap to clone; lifecycle operations go through the shared private Fiber
/// body. Correlation identity is exposed separately as an opaque [`FiberId`].
/// Lifecycle-recursion attribution is task-local by default; apply/cleanup code
/// that spawns and awaits user work should use [`Context::spawn_attributed`]
/// when that work may re-enter lifecycle operations on an attributed Fiber.
#[derive(Clone)]
pub struct FiberHandle {
    pub(crate) fiber: Arc<Fiber>,
}

impl fmt::Debug for FiberHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FiberHandle")
            .field("id", self.fiber.id())
            .field("name", &self.fiber.name)
            .finish()
    }
}

/// Lifecycle operation named by a typed recursion refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LifecycleOperation {
    /// Drive or await current-target convergence.
    Ready,
    /// Passively await one lifecycle-state publication.
    WaitState,
    /// Re-run the current Fiber generation.
    Restart,
    /// Commit one same-Fiber prepared change.
    Update,
    /// Replace one Fiber era with a fresh era.
    EraSwap,
    /// End one Fiber terminally.
    Dispose,
    /// Remove one typed PluginGroup allocation.
    RemovePlugins,
}

/// A lifecycle self-wait that would deadlock on one concrete Fiber allocation.
///
/// The value exposes semantic operation plus opaque correlation identity only;
/// allocation-address attribution remains private to the runtime. Tokio task
/// locals do not propagate through raw [`tokio::spawn`]; Plugin code that
/// spawns and awaits subtask work which may enter lifecycle operations should use
/// [`Context::spawn_attributed`] so the typed refusal crosses that task boundary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{operation:?} cannot wait on {fiber_id:?} from that Fiber's settle context")]
pub struct LifecycleRecursion {
    operation: LifecycleOperation,
    fiber_id: FiberId,
}

impl LifecycleRecursion {
    pub(crate) fn new(operation: LifecycleOperation, fiber_id: FiberId) -> Self {
        Self {
            operation,
            fiber_id,
        }
    }

    /// The lifecycle operation that was refused.
    pub fn operation(&self) -> LifecycleOperation {
        self.operation
    }

    /// Correlation-only identity of the Fiber whose lifecycle wait was refused.
    pub fn fiber_id(&self) -> &FiberId {
        &self.fiber_id
    }
}

/// Why [`FiberHandle::ready`] could not report live quiescence.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReadyError {
    /// The call would synchronously wait on its own settle context.
    #[error("{0}")]
    Recursion(LifecycleRecursion),
    /// The current SemanticTarget is parked on a completed Plugin apply failure.
    #[error("plugin apply failed: {0}")]
    Apply(PluginFailure),
}

/// Why an explicit same-Fiber restart could not reach quiescence.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RestartError {
    /// The Fiber was already terminally closing/closed before this restart committed.
    #[error("fiber is closed")]
    Closed,
    /// The call would synchronously wait on its own settle context.
    #[error("{0}")]
    Recursion(LifecycleRecursion),
    /// The committed restart re-apply parked a normalized Plugin failure.
    #[error("plugin apply failed: {0}")]
    Apply(PluginFailure),
}

/// Why a [`FiberHandle::wait_state`](FiberHandle::wait_state) call ended early: the
/// deadline passed first, or the call was refused outright.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WaitStateError {
    /// The deadline passed before the Fiber published the requested state.
    #[error("wait_state timed out before the fiber published the target state")]
    Elapsed,
    /// The call would synchronously wait on its own settle context.
    #[error("{0}")]
    Recursion(LifecycleRecursion),
    /// The wait needed a deadline, but the process refused to start Cordis's
    /// single shared deadline thread. The target state was not observed;
    /// a later call retries starting that thread.
    #[error("wait_state could not arm its deadline: the deadline thread could not be started")]
    DeadlineUnavailable,
}

#[cfg(test)]
struct ReadyFailureProbe {
    fiber: FiberId,
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(test)]
static READY_FAILURE_PROBE: Mutex<Option<Arc<ReadyFailureProbe>>> = Mutex::new(None);

#[cfg(test)]
fn probe_ready_failure(fiber: &FiberId) {
    let probe = READY_FAILURE_PROBE.lock().clone();
    if let Some(probe) = probe.filter(|probe| &probe.fiber == fiber) {
        crate::test_barrier_wait(&probe.reached);
        crate::test_barrier_wait(&probe.resume);
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadyTransientPhase {
    AfterIdle,
    AfterObserve,
}

/// Review probe: pause one `ready()` at the two points where OS preemption can
/// interleave a complete racing lifecycle pass between its idle wait, its state
/// read, and its idle recheck. Each phase fires once.
#[cfg(test)]
struct ReadyTransientProbe {
    fiber: FiberId,
    idle_armed: AtomicBool,
    observe_armed: AtomicBool,
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(test)]
static READY_TRANSIENT_PROBE: Mutex<Option<Arc<ReadyTransientProbe>>> = Mutex::new(None);

#[cfg(test)]
fn probe_ready_transient(fiber: &FiberId, phase: ReadyTransientPhase) {
    let probe = READY_TRANSIENT_PROBE.lock().clone();
    if let Some(probe) = probe.filter(|probe| &probe.fiber == fiber) {
        let armed = match phase {
            ReadyTransientPhase::AfterIdle => &probe.idle_armed,
            ReadyTransientPhase::AfterObserve => &probe.observe_armed,
        };
        if armed.swap(false, Ordering::SeqCst) {
            crate::test_barrier_wait(&probe.reached);
            crate::test_barrier_wait(&probe.resume);
        }
    }
}

impl FiberHandle {
    pub(crate) fn new(fiber: Arc<Fiber>) -> Self {
        Self { fiber }
    }

    /// Current lifecycle state of the underlying fiber.
    pub fn state(&self) -> FiberState {
        self.fiber.state()
    }

    /// Opaque Runtime-local identity shared by all clones of this FiberHandle.
    pub fn id(&self) -> FiberId {
        self.fiber.id().clone()
    }

    /// Display name resolved from the plugin name.
    pub fn name(&self) -> &str {
        &self.fiber.name
    }

    /// Names of this Fiber's declared dependencies that are currently Missing.
    ///
    /// This is a per-FiberHandle diagnostic projection only; it exposes neither
    /// Registry topology nor lifecycle authority and is not target identity.
    ///
    /// Empty once the fiber is disposed (liveness early-exit; `spawn_state`
    /// itself is kept because dispose-time pruning still reads it).
    pub fn pending_missing(&self) -> Vec<String> {
        if !self.fiber.is_alive() || self.fiber.state() != FiberState::Pending {
            return Vec::new();
        }
        // Root is copied out under the spawn-state lock; authoritative
        // dependency edges live on the Fiber and Service reads happen after
        // that guard is released.
        match self.fiber.spawn_state.root() {
            Some(root) => self.fiber.missing_from(&root),
            None => Vec::new(),
        }
    }

    /// Exact diagnoses for declared dependencies currently preventing this
    /// Fiber from activating.
    ///
    /// Unlike [`Self::pending_missing`], this projection distinguishes an
    /// absent occurrence from a Runtime-lifetime Service contract mismatch.
    /// Native name-only declarations retain their existing Missing/assigned
    /// behavior and never produce `ContractMismatch`.
    #[cfg(feature = "internal-api")]
    pub(crate) fn pending_dependency_diagnostics(&self) -> Vec<DependencyDiagnosis> {
        if !self.fiber.is_alive() || self.fiber.state() != FiberState::Pending {
            return Vec::new();
        }
        match self.fiber.spawn_state.root() {
            Some(root) => self.fiber.dependency_diagnostics_from(&root),
            None => Vec::new(),
        }
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn state_publication_sequence(&self) -> u64 {
        self.fiber.state.sequence()
    }

    /// Drive or await convergence to the current live `SemanticTarget`.
    ///
    /// The returned state is always quiescent `Active`, stable `Pending`, or
    /// terminal `Disposed`. A current parked Plugin failure is returned as
    /// [`ReadyError::Apply`]. Transient lifecycle states are never returned.
    /// Durable off-runtime Service drift is actively driven here before the
    /// quiescence check, so a failure parked on an older target cannot leak as
    /// the answer for a newer committed target.
    pub async fn ready(&self) -> std::result::Result<FiberState, ReadyError> {
        settle_ctx::refuse_recursion(&self.fiber, LifecycleOperation::Ready)
            .map_err(ReadyError::Recursion)?;
        let fiber = &self.fiber;
        loop {
            if fiber.is_alive()
                && fiber.slot.has_committed_recheck()
                && let Some(root) = fiber.spawn_state.root()
            {
                #[cfg(not(target_family = "wasm"))]
                fiber.slot.drive_committed_recheck(fiber, &root);
                #[cfg(target_family = "wasm")]
                if root.runtime.has_live_driver() {
                    fiber.slot.drive_committed_recheck(fiber, &root);
                } else {
                    fiber
                        .slot
                        .drive_committed_recheck_wasm_unattached(fiber, &root)
                        .await;
                }
            }
            fiber.slot.wait_idle().await;
            #[cfg(test)]
            probe_ready_transient(fiber.id(), ReadyTransientPhase::AfterIdle);
            let (observed, sequence) = fiber.state.observe();
            #[cfg(test)]
            probe_ready_transient(fiber.id(), ReadyTransientPhase::AfterObserve);
            if !fiber.slot.is_idle() || (fiber.is_alive() && fiber.slot.has_committed_recheck()) {
                continue;
            }
            // A complete racing lifecycle pass can claim the slot, publish, and
            // release it again between the state read and the idle recheck. Only
            // an observation that stayed current across the idle recheck may
            // answer; otherwise it describes an older transaction.
            if fiber.state.sequence() != sequence {
                continue;
            }
            match observed {
                FiberState::Failed => {
                    #[cfg(test)]
                    probe_ready_failure(fiber.id());
                    // A new settle may clear the old failure after the idle/state
                    // probe. Retry that newer transaction instead of panicking.
                    if let Some(failure) = fiber.error.lock().clone() {
                        return Err(ReadyError::Apply(spawn::clone_owned(&failure)));
                    }
                }
                FiberState::Active | FiberState::Pending | FiberState::Disposed => {
                    return Ok(observed);
                }
                FiberState::Loading | FiberState::Unloading => {
                    unreachable!("an idle Fiber cannot publish a transient lifecycle state")
                }
            }
        }
    }

    /// Passively observe publication of `state`, or report
    /// [`WaitStateError::Elapsed`] when `timeout` wins.
    ///
    /// This operation never claims or kicks the settle slot. Its reliable
    /// signal is the Fiber's dedicated state-publication revision: the notify
    /// is only a wake hint, so a requested state published and superseded
    /// before this task is polled again is still observed.
    ///
    /// Publication wins the tie with the deadline: a requested state published
    /// before the deadline is always observed, even if the deadline has also
    /// passed when this task resumes. A requested state published after the
    /// deadline but before this task resumes may be reported either way; that
    /// outcome is unspecified. This is the opposite of the Timer `Timeout`
    /// rule, where at an uncommitted boundary `Elapsed` wins: a state
    /// publication that precedes the deadline is already committed when this
    /// wait examines it.
    pub async fn wait_state(
        &self,
        state: FiberState,
        timeout: Duration,
    ) -> std::result::Result<(), WaitStateError> {
        settle_ctx::refuse_recursion(&self.fiber, LifecycleOperation::WaitState)
            .map_err(WaitStateError::Recursion)?;

        self.fiber.state.wait_for(state, timeout).await
    }

    /// Terminally dispose this Fiber and await its complete barrier.
    ///
    /// The first Open-to-Closing claim owns cleanup, `Disposed` publication,
    /// exact Registry unlink, and conditional prune under framework ownership.
    /// Concurrent/later calls coalesce onto that same completion; completed
    /// repeats succeed without replaying cleanup or lifecycle observation.
    /// Caller cancellation after the terminal claim abandons only that caller's
    /// wait and cannot stop the owner transaction. The owner also progresses
    /// independently of caller polling: a claiming future that is kept but no
    /// longer polled delays neither the owner nor the calls coalescing onto it.
    ///
    /// Await this future; do not block a Tokio worker thread on it, for
    /// example with `futures::executor::block_on` inside a task. The owner may
    /// continue as a task queued on that same worker, which then never runs.
    /// From synchronous code, use `tokio::task::block_in_place` or
    /// `tokio::task::spawn_blocking`.
    ///
    /// A self-wait from this Fiber's settle context is refused before the
    /// terminal claim with [`LifecycleRecursion`] naming
    /// [`LifecycleOperation::Dispose`].
    pub async fn dispose(&self) -> std::result::Result<(), LifecycleRecursion> {
        settle_ctx::refuse_recursion(&self.fiber, LifecycleOperation::Dispose)?;
        self.fiber.dispose().await;
        Ok(())
    }

    /// Return failures recorded by the completed terminal barrier.
    ///
    /// Call after awaiting disposal to read the complete journal.
    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) fn terminal_cleanup_failures(&self) -> Vec<TerminalCleanupFailure> {
        self.fiber.terminal_cleanup_failures()
    }

    /// Terminally dispose one closed set of Fibers as a single lifecycle
    /// transaction.
    ///
    /// Admission is two-phase: recursion is refused for every member before
    /// mutation, then the graph transaction claims and declares every exact
    /// generation terminal before it waits for any lifecycle slot. This
    /// prevents a provider already draining under ordinary single-Fiber
    /// disposal from waiting forever on an in-graph dependent whose slot the
    /// graph has not closed yet. Each member still uses the ordinary Fiber
    /// terminal owner, cleanup journal, exact Registry unlink, and completion
    /// barrier. Duplicate handles are harmless and a member already being
    /// disposed is joined through its existing barrier.
    #[cfg(any(test, feature = "internal-api"))]
    async fn dispose_group(handles: &[FiberHandle]) -> std::result::Result<(), LifecycleRecursion> {
        let mut fibers = handles
            .iter()
            .map(|handle| Arc::clone(&handle.fiber))
            .collect::<Vec<_>>();
        fibers.sort_by_key(|fiber| Arc::as_ptr(fiber) as usize);
        fibers.dedup_by(|left, right| Arc::ptr_eq(left, right));

        for fiber in &fibers {
            settle_ctx::refuse_recursion(fiber, LifecycleOperation::Dispose)?;
        }

        let candidates = fibers
            .iter()
            .filter(|fiber| !fiber.terminal.is_disposed())
            .cloned()
            .collect::<Vec<_>>();

        if !candidates.is_empty() {
            let report = candidates
                .first()
                .and_then(|fiber| fiber.spawn_state.root())
                .map(|root| crate::framework_task::PanicReport {
                    logger: root.logger.logger_for_fiber(&candidates[0].name),
                    operation: "fiber group dispose",
                    context: format!("members={}", fibers.len()),
                });
            let binding = candidates[0].runtime_binding();
            crate::effect::CallerDriven::new(binding, report, async move {
                let mut owners = Vec::with_capacity(candidates.len());
                for fiber in &candidates {
                    if !fiber.terminal.is_disposed() && !fiber.claim_terminal() {
                        owners.push(Arc::clone(fiber));
                    }
                }
                // This is the graph transaction's irreversible commit. It is
                // deliberately independent of per-Fiber lifecycle slots: an
                // ordinary disposer may already hold one while its Service
                // cleanup waits for another member of this same graph. The
                // exact generation claims above close mutation admission; the
                // declarations below remove every dependency edge before any
                // graph-owned cleanup waits for a slot.
                for fiber in &candidates {
                    fiber.declare_graph_terminal();
                }
                futures::future::join_all(owners.into_iter().map(|fiber| async move {
                    fiber.slot.claim().await;
                    fiber.complete_claimed_dispose().await;
                }))
                .await;
            })
            .await;
        }

        futures::future::join_all(
            fibers
                .into_iter()
                .map(|fiber| async move { fiber.wait_dispose_complete().await }),
        )
        .await;
        Ok(())
    }

    /// Restart this same Fiber/FiberId against its current committed input
    /// and immutable dependency edges.
    ///
    /// Admission serializes behind in-flight lifecycle work. Once generation
    /// replacement commits, the old generation is closed and drained and the
    /// restart completes under framework ownership despite caller cancellation.
    /// The operation retains lifecycle ownership through release-time target
    /// drift and returns only after the latest target is quiescent `Active` or
    /// stable `Pending`, or after parking [`RestartError::Apply`]. Explicit
    /// restart retries even a failure parked on the same target.
    ///
    /// A doomed self-wait is refused as [`RestartError::Recursion`] before
    /// terminal admission or any lifecycle effect. Otherwise a Fiber that is
    /// already terminal returns [`RestartError::Closed`] without change.
    pub async fn restart(&self) -> std::result::Result<(), RestartError> {
        settle_ctx::refuse_recursion(&self.fiber, LifecycleOperation::Restart)
            .map_err(RestartError::Recursion)?;
        if !self.fiber.is_alive() {
            return Err(RestartError::Closed);
        }
        self.fiber.slot.restart_pass(&self.fiber).await
    }

    /// Consume one typed prepared input replacement through precommit control and, if
    /// accepted, replace this Fiber's generation without changing its identity.
    ///
    /// A doomed self-wait is refused as [`UpdateError::Recursion`] before liveness,
    /// contract checks, update control, or any lifecycle effect. Contract mismatch,
    /// veto, control failure, or lost admission commit nothing. Once lifecycle commit
    /// occurs, the final transformed candidate is authoritative;
    /// postcommit apply failure is reported through [`UpdateError::Apply`] and cannot
    /// be recovered by update policy. Use [`Self::era_swap`] when replacement must
    /// intentionally break Fiber identity.
    pub async fn update(
        &self,
        change: crate::PreparedChange,
    ) -> std::result::Result<UpdateOutcome, UpdateError> {
        settle_ctx::refuse_recursion(&self.fiber, LifecycleOperation::Update)
            .map_err(UpdateError::Recursion)?;
        if !self.fiber.is_alive() {
            return Err(UpdateError::Closed);
        }
        if self.fiber.spawn_state.contract() != Some(change.contract()) {
            return Err(UpdateError::PluginContractMismatch);
        }
        let ctx = self
            .fiber
            .spawn_state
            .required_context_for(&self.fiber)
            .map_err(|_| UpdateError::Closed)?;
        let accepted = ctx
            .root
            .updates
            .control(&ctx.root, change.contract(), ctx.scope.clone(), change)
            .await
            .map_err(UpdateError::Control)?;
        let Some(change) = accepted else {
            return Ok(UpdateOutcome::Vetoed);
        };
        let state = self.fiber.slot.update_pass(&self.fiber, change).await?;
        debug_assert!(matches!(state, FiberState::Active | FiberState::Pending));
        Ok(UpdateOutcome::Committed(state))
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn replace_foreign_registry_identity(
        &self,
        change: crate::PreparedChange,
        identity: crate::plugin::ForeignRegistryIdentity,
        inject: Option<crate::InjectSpec>,
    ) -> std::result::Result<FiberState, UpdateError> {
        settle_ctx::refuse_recursion(&self.fiber, LifecycleOperation::Update)
            .map_err(UpdateError::Recursion)?;
        if !self.fiber.is_alive() {
            return Err(UpdateError::Closed);
        }
        if self.fiber.spawn_state.contract() != Some(change.contract()) {
            return Err(UpdateError::PluginContractMismatch);
        }
        self.fiber
            .slot
            .replace_foreign_pass(&self.fiber, change, identity, inject)
            .await
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn request_foreign_dispose(&self) -> bool {
        if self.fiber.terminal.is_disposed() || self.fiber.claim_terminal() {
            return false;
        }
        let report = self
            .fiber
            .spawn_state
            .root()
            .map(|root| crate::framework_task::PanicReport {
                logger: root.logger.logger_for_fiber(&self.fiber.name),
                operation: "foreign fiber dispose",
                context: format!("fiber={:?}", self.fiber.name),
            });
        let binding = self.fiber.runtime_binding();
        let fiber = self.fiber.clone();
        binding.detach(crate::effect::CallerDriven::new(
            binding.clone(),
            report,
            async move {
                fiber.slot.claim().await;
                fiber.complete_claimed_dispose().await;
            },
        ));
        true
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn foreign_dispose_claimed(&self) -> bool {
        self.fiber.terminal.is_teardown_claimed()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn foreign_dispose_complete(&self) -> bool {
        self.fiber.terminal.is_disposed()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn wait_foreign_dispose_claimed(&self) {
        let mut closing = self.fiber.generation_closing.subscribe();
        loop {
            closing.borrow_and_update();
            if self.fiber.terminal.is_teardown_claimed() {
                return;
            }
            closing
                .changed()
                .await
                .expect("Fiber retains the generation-closing sender");
        }
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn wait_foreign_generation_closing(&self, generation: &GenerationId) {
        let mut closing = self.fiber.generation_closing.subscribe();
        loop {
            {
                let _gate = self.fiber.service_mutation_gate.lock();
                closing.borrow_and_update();
                if !self.fiber.admits_generation_while_gated(generation) {
                    return;
                }
            }
            closing
                .changed()
                .await
                .expect("Fiber retains the generation-closing sender");
        }
    }

    #[cfg(feature = "internal-api")]
    pub(crate) async fn wait_foreign_dispose(&self) {
        self.fiber.wait_dispose_complete().await;
    }
}

impl Context {
    /// Dispose the current graph and return each failing Fiber's terminal cleanup journal.
    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) async fn dispose_fiber_graph_with_outcomes(
        &self,
    ) -> Result<Vec<(FiberId, Vec<TerminalCleanupFailure>)>, LifecycleRecursion> {
        Self::dispose_graph_snapshot(self.root.registry.snapshot_fibers()).await
    }

    /// Retain cleanup journals for Fibers removed during a preparatory
    /// shutdown drain, then dispose the remaining graph.
    #[doc(hidden)]
    #[cfg(any(test, feature = "internal-api"))]
    pub(crate) async fn dispose_fiber_graph_with_outcomes_after(
        &self,
        prepare: impl std::future::Future<Output = ()>,
    ) -> Result<Vec<(FiberId, Vec<TerminalCleanupFailure>)>, LifecycleRecursion> {
        let mut fibers = self.root.registry.snapshot_fibers();
        prepare.await;
        fibers.extend(self.root.registry.snapshot_fibers());
        fibers.sort_by_key(|fiber| Arc::as_ptr(fiber) as usize);
        fibers.dedup_by(|left, right| Arc::ptr_eq(left, right));
        Self::dispose_graph_snapshot(fibers).await
    }

    #[cfg(any(test, feature = "internal-api"))]
    async fn dispose_graph_snapshot(
        fibers: Vec<Arc<Fiber>>,
    ) -> Result<Vec<(FiberId, Vec<TerminalCleanupFailure>)>, LifecycleRecursion> {
        let handles = fibers.into_iter().map(FiberHandle::new).collect::<Vec<_>>();
        FiberHandle::dispose_group(&handles).await?;
        Ok(handles
            .into_iter()
            .filter_map(|handle| {
                let failures = handle.terminal_cleanup_failures();
                (!failures.is_empty()).then(|| (handle.id(), failures))
            })
            .collect())
    }
}

#[cfg(test)]
mod ready_failure_race_tests {
    use super::*;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    struct RetryFailure(Arc<AtomicUsize>);
    impl crate::Plugin for RetryFailure {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = std::io::Error;
        fn prepare(&self, _: ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, _: Context, _: &()) -> Result<(), std::io::Error> {
            if self.0.fetch_add(1, AtomicOrdering::SeqCst) == 1 {
                Err(std::io::Error::other("retry fails"))
            } else {
                Ok(())
            }
        }
    }

    crate::test_harness::cordis_test! {
    async fn ready_failed_state_racing_successful_restart_never_panics() {
        let ctx = Context::new();
        let handle = ctx
            .spawn(crate::PreparedPlugin::from_input(
                RetryFailure(Arc::new(AtomicUsize::new(0))),
                (),
            ))
            .await
            .unwrap();
        assert!(matches!(
            handle.restart().await,
            Err(RestartError::Apply(_))
        ));
        assert_eq!(handle.state(), FiberState::Failed);

        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *READY_FAILURE_PROBE.lock() = Some(Arc::new(ReadyFailureProbe {
            fiber: handle.id(),
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        let waiter = tokio::spawn({
            let handle = handle.clone();
            async move { handle.ready().await }
        });
        crate::test_barrier_wait(&reached);
        handle.restart().await.unwrap();
        crate::test_barrier_wait(&resume);
        *READY_FAILURE_PROBE.lock() = None;
        assert!(waiter.await.expect("ready must not panic").is_ok());
        handle.dispose().await.unwrap();
    }
    }
}

#[cfg(test)]
mod ready_transient_race_tests {
    use super::*;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// First apply completes; the restart's apply parks until released so the
    /// Fiber publishes the transient `Loading` state while the slot is held.
    struct ParkSecondApply {
        applies: Arc<AtomicUsize>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl crate::Plugin for ParkSecondApply {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, _: ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
            if self.applies.fetch_add(1, AtomicOrdering::SeqCst) == 1 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    async fn ready_transient_state_racing_complete_restart_never_panics() {
        let ctx = Context::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handle = ctx
            .spawn(crate::PreparedPlugin::from_input(
                ParkSecondApply {
                    applies: Arc::new(AtomicUsize::new(0)),
                    entered: entered.clone(),
                    release: release.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        assert_eq!(handle.state(), FiberState::Active);

        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *READY_TRANSIENT_PROBE.lock() = Some(Arc::new(ReadyTransientProbe {
            fiber: handle.id(),
            idle_armed: AtomicBool::new(true),
            observe_armed: AtomicBool::new(true),
            reached: reached.clone(),
            resume: resume.clone(),
        }));

        // 1. ready() has observed an idle slot and is about to read the state.
        let waiter = tokio::spawn({
            let handle = handle.clone();
            async move { handle.ready().await }
        });
        crate::test_barrier_wait(&reached);

        // 2. A restart claims the slot and publishes transient Loading.
        let restart = tokio::spawn({
            let handle = handle.clone();
            async move { handle.restart().await }
        });
        entered.notified().await;
        assert_eq!(handle.state(), FiberState::Loading);

        // 3. ready() reads Loading, then pauses before its idle recheck.
        crate::test_barrier_wait(&resume);
        crate::test_barrier_wait(&reached);

        // 4. The restart completes: Active, slot idle, no outstanding recheck.
        release.notify_one();
        restart.await.unwrap().unwrap();
        assert_eq!(handle.state(), FiberState::Active);

        // 5. ready() resumes with a stale transient observation.
        crate::test_barrier_wait(&resume);
        *READY_TRANSIENT_PROBE.lock() = None;
        let outcome = waiter.await;
        assert!(
            outcome
                .as_ref()
                .is_ok_and(|ready| matches!(ready, Ok(FiberState::Active))),
            "ready must retry a stale transient observation, got {:?}",
            outcome.map_err(|error| error.is_panic())
        );
        handle.dispose().await.unwrap();
    }
    }
}

#[cfg(test)]
mod terminal_claim_tests {
    use super::*;
    use crate::service::{Service, ServiceControlError, ServicePublication};
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::convert::Infallible;

    #[derive(Debug)]
    struct Counter;
    impl Service for Counter {
        const NAME: &'static str = "terminal-claim-counter";
    }

    struct CapturingProvider(Arc<Mutex<Option<ServicePublication<Counter>>>>);

    impl crate::Plugin for CapturingProvider {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, _: ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
            *self.0.lock() = Some(ctx.provide(Arc::new(Counter)).unwrap());
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    /// The committed dispose owner runs inline with no suspension point between
    /// the terminal claim and `Unloading`, so the claim-to-Unloading window is
    /// not publicly observable. Split the owner at that boundary exactly as
    /// `Fiber::dispose` does and prove the claim alone closes exact mutation
    /// while the Fiber is still Active.
    async fn terminal_claim_closes_exact_service_mutation_before_unloading() {
        let ctx = Context::new();
        let publication = Arc::new(Mutex::new(None));
        let handle = ctx
            .spawn(crate::PreparedPlugin::from_input(
                CapturingProvider(publication.clone()),
                (),
            ))
            .await
            .unwrap();
        let occurrence = publication.lock().take().unwrap();
        let fiber = handle.fiber.clone();

        fiber.slot.claim().await;
        assert!(!fiber.claim_terminal(), "first terminal claim");
        assert_eq!(fiber.state(), FiberState::Active);
        assert_eq!(
            occurrence.set(Arc::new(Counter)),
            Err(ServiceControlError::MutationClosed {
                service: Counter::NAME,
            })
        );
        assert_eq!(
            occurrence.remove(),
            Err(ServiceControlError::MutationClosed {
                service: Counter::NAME,
            })
        );

        fiber.complete_claimed_dispose().await;
        assert_eq!(handle.state(), FiberState::Disposed);
        handle.dispose().await.unwrap();
    }
    }
}

#[cfg(test)]
mod caller_driven_owner_tests {
    use super::*;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use futures::FutureExt;
    use std::convert::Infallible;
    use std::panic::AssertUnwindSafe;

    /// One async cleanup gated by the test, so the committed owner reaches its
    /// first `Pending` inside the terminal drain.
    struct GatedCleanup(Arc<tokio::sync::Notify>);

    impl crate::Plugin for GatedCleanup {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
            let gate = self.0.clone();
            ctx.effect(move || async move { gate.notified().await })
                .unwrap();
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    /// A framework-invariant panic in the dispose owner after its hand-off at
    /// the first `Pending` still resumes in the committing caller. The owner is
    /// split at the terminal claim exactly as `Fiber::dispose` builds it, with
    /// a probe panic appended after the barrier.
    async fn dispose_owner_panic_after_first_pending_reaches_the_caller() {
        let ctx = Context::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        let handle = ctx
            .spawn(crate::PreparedPlugin::from_input(
                GatedCleanup(gate.clone()),
                (),
            ))
            .await
            .unwrap();
        let fiber = handle.fiber.clone();

        fiber.slot.claim().await;
        assert!(!fiber.claim_terminal(), "first terminal claim");
        let owner_fiber = fiber.clone();
        let mut owner = Box::pin(crate::effect::CallerDriven::new(
            crate::runtime::RuntimeBinding::new(None),
            None,
            async move {
                owner_fiber.complete_claimed_dispose().await;
                std::panic::panic_any("dispose owner probe");
            },
        ));
        assert!(futures::poll!(owner.as_mut()).is_pending());
        gate.notify_one();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            AssertUnwindSafe(owner).catch_unwind(),
        )
        .await
        .expect("the owner reaches its probe");
        let payload = outcome.expect_err("the owner panic reaches the caller");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"dispose owner probe"));
        assert_eq!(handle.state(), FiberState::Disposed);
        handle.dispose().await.unwrap();
    }
    }
}

#[cfg(test)]
mod t112_mutation_tests {
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use crate::{Context, Plugin, PreparedPlugin};
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ThreeFailingCleanups(Arc<AtomicUsize>);

    impl Plugin for ThreeFailingCleanups {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
            for _ in 0..3 {
                let attempts = self.0.clone();
                ctx.effect_sync(move || -> Result<(), std::io::Error> {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err(std::io::Error::other("T112 cleanup failure"))
                })
                .expect("active test Fiber accepts cleanup");
            }
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    async fn t118_terminal_cleanup_failures_survive_exact_disposal_and_graph_unlink() {
        let ctx = Context::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let plugin = || PreparedPlugin::from_input(ThreeFailingCleanups(attempts.clone()), ());
        let ingress = ctx.spawn(plugin()).await.unwrap();
        let member = ctx.spawn(plugin()).await.unwrap();

        ingress.dispose().await.unwrap();
        assert_eq!(ingress.terminal_cleanup_failures().len(), 3);

        let outcomes = ctx.dispose_fiber_graph_with_outcomes().await.unwrap();
        assert_eq!(
            outcomes,
            vec![(member.id(), member.terminal_cleanup_failures())]
        );
        assert_eq!(outcomes[0].1.len(), 3);
        assert_eq!(attempts.load(Ordering::SeqCst), 6);
        assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
    }
    }

    crate::test_harness::cordis_test! {
    async fn graph_reports_failures_from_fibers_unlinked_during_preparation() {
        let ctx = Context::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let member = ctx
            .spawn(PreparedPlugin::from_input(
                ThreeFailingCleanups(attempts.clone()),
                (),
            ))
            .await
            .unwrap();

        let outcomes = ctx
            .dispose_fiber_graph_with_outcomes_after(async {
                member.dispose().await.unwrap();
                assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
            })
            .await
            .unwrap();

        assert_eq!(
            outcomes,
            vec![(member.id(), member.terminal_cleanup_failures())]
        );
        assert_eq!(outcomes[0].1.len(), 3);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }
    }

    crate::test_harness::cordis_test! {
    #[should_panic(expected = "T112 attempt-all mutant survived")]
    async fn t112_mutation_stopping_after_first_cleanup_is_killed() {
        let ctx = Context::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let handle = ctx
            .spawn(PreparedPlugin::from_input(
                ThreeFailingCleanups(attempts.clone()),
                (),
            ))
            .await
            .unwrap();
        handle
            .fiber
            .t112_mutate_stop_after_first_cleanup
            .store(true, Ordering::SeqCst);
        handle.dispose().await.unwrap();
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "T112 attempt-all mutant survived"
        );
    }
    }

    #[cfg(feature = "internal-api")]
    crate::test_harness::cordis_test! {
    async fn request_foreign_dispose_claims_terminal_once_and_completes_disposal() {
        struct IdleMember;
        impl Plugin for IdleMember {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, _ctx: Context, (): &()) -> Result<(), Infallible> {
                Ok(())
            }
        }

        let ctx = Context::new();
        let handle = ctx
            .spawn(PreparedPlugin::from_input(IdleMember, ()))
            .await
            .unwrap();
        assert!(!handle.foreign_dispose_claimed());
        assert!(!handle.foreign_dispose_complete());
        assert!(handle.request_foreign_dispose());
        assert!(handle.foreign_dispose_claimed());
        assert!(!handle.request_foreign_dispose());
        handle.fiber.wait_dispose_complete().await;
        assert!(handle.foreign_dispose_complete());
        assert!(!handle.request_foreign_dispose());
    }
    }
}
