//! Loader-owned, transactionally replaceable Plugin occurrences.
//!
//! This module is the lifecycle half of Loader.  A [`ManagedLoad`] retains the
//! exact [`FiberHandle`](cordis_core::FiberHandle) returned by Core for every
//! successful row. Mutations use Core's existing generation transaction;
//! Loader advances its revision only after settlement and restores the previous
//! prepared config through the same transaction when activation fails.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use parking_lot::Mutex;

use cordis_core::logger::Logger;
use cordis_core::{Context, FiberHandle, FiberId, FiberState, PreparedPlugin, UpdateOutcome};
use futures::FutureExt;

use crate::handoff::{FiberRollbackGuard, OrderedRuntimeDomains};
use crate::plan::{EntryId, PluginEntry};
use crate::resolver::{PluginResolver, resolve_entry};

#[derive(Clone)]
struct Occurrence {
    revision: u64,
    entry: PluginEntry,
    context: Context,
    fiber: FiberHandle,
}

struct State {
    disposed: bool,
    closing: bool,
    terminal_started: bool,
    terminal_result: Option<Result<(), String>>,
    pending_mutations: usize,
    in_flight: HashSet<EntryId>,
    occurrences: HashMap<EntryId, Occurrence>,
    domains: OrderedRuntimeDomains,
}

enum TerminalMember {
    Fiber(FiberHandle),
    Domain(cordis_core::RuntimeDomainShutdown),
}

const INLINE_MUTATION_CAP: usize = 4;

#[derive(Clone, Default)]
enum InlineMutationStack {
    #[default]
    Empty,
    Inline {
        len: usize,
        entries: [Option<(usize, Option<EntryId>)>; INLINE_MUTATION_CAP],
    },
    Spilled(Vec<(usize, Option<EntryId>)>),
}

impl InlineMutationStack {
    fn push(&mut self, entry: (usize, Option<EntryId>)) {
        match self {
            Self::Empty => {
                *self = Self::Inline {
                    len: 1,
                    entries: [Some(entry), None, None, None],
                };
            }
            Self::Inline { len, entries } => {
                if *len < INLINE_MUTATION_CAP {
                    entries[*len] = Some(entry);
                    *len += 1;
                } else {
                    let mut spilled = Vec::with_capacity(INLINE_MUTATION_CAP + 1);
                    for slot in entries.iter_mut() {
                        if let Some(item) = slot.take() {
                            spilled.push(item);
                        }
                    }
                    spilled.push(entry);
                    *self = Self::Spilled(spilled);
                }
            }
            Self::Spilled(vec) => vec.push(entry),
        }
    }

    fn iter(&self) -> impl Iterator<Item = &(usize, Option<EntryId>)> {
        let (inline_slice, spilled_slice) = match self {
            Self::Empty => (&[][..], &[][..]),
            Self::Inline { len, entries } => (&entries[..*len], &[][..]),
            Self::Spilled(vec) => (&[][..], vec.as_slice()),
        };
        inline_slice
            .iter()
            .filter_map(Option::as_ref)
            .chain(spilled_slice.iter())
    }
}

tokio::task_local! {
    static ACTIVE_MUTATIONS: InlineMutationStack;
}

fn push_active_mutation(owner_ptr: usize, id: Option<EntryId>) -> InlineMutationStack {
    let mut stack = ACTIVE_MUTATIONS.try_with(Clone::clone).unwrap_or_default();
    stack.push((owner_ptr, id));
    stack
}

struct MutationReservation {
    owner: ManagedLoad,
    id: EntryId,
}

impl Drop for MutationReservation {
    fn drop(&mut self) {
        self.owner.release_mutation(&self.id);
    }
}

struct TerminalAttempt {
    owner: ManagedLoad,
    published: bool,
}

impl Drop for TerminalAttempt {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let mut state = self.owner.state.lock();
        if state.disposed {
            state.terminal_result = Some(Err(
                "managed terminal cleanup panicked after claiming members".into(),
            ));
        } else {
            state.terminal_started = false;
        }
        drop(state);
        self.owner.terminal_completed.notify_waiters();
    }
}

/// Immutable startup evidence for one managed plan row, without lifecycle control.
pub struct ManagedStartupEntry {
    pub(crate) id: EntryId,
    pub(crate) state: ManagedStartupState,
}

impl ManagedStartupEntry {
    /// Exact declarative row identity.
    pub fn id(&self) -> &EntryId {
        &self.id
    }
    /// Startup classification for this row.
    pub fn state(&self) -> &ManagedStartupState {
        &self.state
    }
}

/// Startup classification retained by [`ManagedLoad`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ManagedStartupState {
    /// Structural plan group.
    Group,
    /// Explicitly disabled Plugin row.
    Disabled,
    /// Row pruned by disabled ancestry.
    Pruned,
    /// Core settled this admitted Fiber with live effects.
    Active,
    /// Core retained the admitted Fiber while its dependencies are missing.
    Pending,
    /// Resolution or Core admission failed.
    Failed {
        /// Resolver or Core admission diagnostic retained at the Loader boundary.
        diagnostic: String,
    },
}

/// Exact optimistic mutation capability for one Loader occurrence.
#[derive(Clone)]
pub struct ManagedEntry {
    owner: ManagedLoad,
    id: EntryId,
    revision: u64,
}

/// Reserved declaration commit for an executor-owned in-generation update.
///
/// Dropping this capability before [`ManagedLiveUpdate::commit`] releases the
/// mutation reservation without changing Loader truth.
pub struct ManagedLiveUpdate {
    owner: ManagedLoad,
    id: EntryId,
    revision: u64,
    fiber_id: FiberId,
    entry: PluginEntry,
    _reservation: MutationReservation,
}

impl ManagedEntry {
    /// Declarative row correlation identity.
    pub fn id(&self) -> &EntryId {
        &self.id
    }

    /// Current Core Fiber identity, without exposing lifecycle control.
    pub fn fiber_id(&self) -> Option<FiberId> {
        self.owner
            .current(&self.id, self.revision)
            .map(|row| row.fiber.id())
    }

    /// Current Core Fiber state, without exposing lifecycle control.
    pub fn state(&self) -> Option<FiberState> {
        self.owner
            .current(&self.id, self.revision)
            .map(|row| row.fiber.state())
    }

    /// Passively observe a state on this exact occurrence's Core Fiber.
    pub async fn wait_state(
        &self,
        state: FiberState,
        timeout: std::time::Duration,
    ) -> Option<Result<(), cordis_core::lifecycle::WaitStateError>> {
        let row = self.owner.current(&self.id, self.revision)?;
        Some(row.fiber.wait_state(state, timeout).await)
    }

    /// Current declarative configuration for this exact Loader occurrence.
    pub fn configuration(&self) -> Option<serde_json::Value> {
        self.owner
            .current(&self.id, self.revision)
            .map(|row| row.entry.config)
    }

    /// Atomically replace this occurrence through Core's generation transaction.
    pub async fn update<R>(
        &self,
        entry: PluginEntry,
        resolver: &R,
    ) -> Result<Self, ManagedMutationError>
    where
        R: PluginResolver + ?Sized,
    {
        self.owner.replace(self, entry, resolver).await
    }

    /// Atomically replace this occurrence after asynchronously resolving `entry`
    /// via [`crate::routing::UnifiedArtifactResolver::resolve_with_backends`].
    #[cfg(feature = "polyglot-routing")]
    pub async fn update_with_backends(
        &self,
        entry: PluginEntry,
        resolver: &crate::routing::UnifiedArtifactResolver,
    ) -> Result<Self, ManagedMutationError> {
        let old_entry = {
            let state = self.owner.state.lock();
            if state.disposed {
                return Err(ManagedMutationError::Disposed);
            }
            state
                .occurrences
                .get(&self.id)
                .filter(|row| row.revision == self.revision)
                .map(|row| row.entry.clone())
                .ok_or(ManagedMutationError::Conflict)?
        };
        let old_req = crate::resolver::PluginRequest::from_entry(&old_entry);
        let old_prepared = resolver
            .resolve_with_backends(old_req)
            .await
            .map_err(|err| err.to_string());
        let new_req = crate::resolver::PluginRequest::from_entry(&entry);
        let new_prepared = resolver
            .resolve_with_backends(new_req)
            .await
            .map_err(|err| err.to_string());
        let single = SinglePreResolved::pair(old_prepared, new_prepared);
        self.owner.replace(self, entry, &single).await
    }

    /// Record a configuration change already committed by this occurrence's
    /// executor-owned live-update transaction.
    ///
    /// This is the managed Loader half of runtimes whose native plugin
    /// protocol performs its own in-generation update before returning.  It
    /// preserves the exact Fiber occurrence and only advances Loader's
    /// declaration after the executor has reported success.
    pub async fn commit_live_update(
        &self,
        entry: PluginEntry,
    ) -> Result<Self, ManagedMutationError> {
        self.begin_live_update(entry).await?.commit()
    }

    /// Reserve this exact occurrence before an executor-owned live update.
    pub async fn begin_live_update(
        &self,
        entry: PluginEntry,
    ) -> Result<ManagedLiveUpdate, ManagedMutationError> {
        self.owner.begin_live_update(self, entry).await
    }

    /// Recreate the current declaration through the same transactional replacement.
    pub async fn restart<R>(&self, resolver: &R) -> Result<Self, ManagedMutationError>
    where
        R: PluginResolver + ?Sized,
    {
        self.owner.replace_inner(self, None, resolver).await
    }

    /// Recreate the current declaration after asynchronously resolving it via
    /// [`crate::routing::UnifiedArtifactResolver::resolve_with_backends`].
    #[cfg(feature = "polyglot-routing")]
    pub async fn restart_with_backends(
        &self,
        resolver: &crate::routing::UnifiedArtifactResolver,
    ) -> Result<Self, ManagedMutationError> {
        let entry = {
            let state = self.owner.state.lock();
            if state.disposed {
                return Err(ManagedMutationError::Disposed);
            }
            state
                .occurrences
                .get(&self.id)
                .filter(|row| row.revision == self.revision)
                .map(|row| row.entry.clone())
                .ok_or(ManagedMutationError::Conflict)?
        };
        let req_a = crate::resolver::PluginRequest::from_entry(&entry);
        let prep_a = resolver
            .resolve_with_backends(req_a)
            .await
            .map_err(|err| err.to_string());
        let req_b = crate::resolver::PluginRequest::from_entry(&entry);
        let prep_b = resolver
            .resolve_with_backends(req_b)
            .await
            .map_err(|err| err.to_string());
        let single = SinglePreResolved::pair(prep_a, prep_b);
        self.owner.replace_inner(self, None, &single).await
    }

    /// Remove this exact occurrence and wait for Core's terminal barrier.
    pub async fn remove(&self) -> Result<RemovedEntry, ManagedMutationError> {
        self.owner.remove(self).await
    }
}

impl ManagedLiveUpdate {
    /// Publish the declaration after the executor reports a successful update.
    pub fn commit(self) -> Result<ManagedEntry, ManagedMutationError> {
        let mut state = self.owner.state.lock();
        if state.disposed {
            return Err(ManagedMutationError::Disposed);
        }
        let row = state
            .occurrences
            .get_mut(&self.id)
            .filter(|row| row.revision == self.revision && row.fiber.id() == self.fiber_id)
            .ok_or(ManagedMutationError::Conflict)?;
        row.revision = row
            .revision
            .checked_add(1)
            .expect("managed occurrence revision exhausted");
        row.entry = self.entry;
        Ok(ManagedEntry {
            owner: self.owner.clone(),
            id: self.id.clone(),
            revision: row.revision,
        })
    }
}

/// Removed declaration that can be re-admitted with the same Loader row identity.
pub struct RemovedEntry {
    owner: ManagedLoad,
    id: EntryId,
    revision: u64,
    entry: PluginEntry,
    context: Context,
    terminal_cleanup_failures: Vec<cordis_core::__internal::TerminalCleanupFailure>,
}

impl RemovedEntry {
    /// Core terminal cleanup failures for the removed occurrence.
    pub fn terminal_cleanup_failures(&self) -> &[cordis_core::__internal::TerminalCleanupFailure] {
        &self.terminal_cleanup_failures
    }

    /// Re-admit the removed row after successful resolution and activation.
    pub async fn readd<R>(self, resolver: &R) -> Result<ManagedEntry, ManagedMutationError>
    where
        R: PluginResolver + ?Sized,
    {
        self.owner.clone().readd(self, resolver).await
    }

    /// Re-admit the removed row after asynchronously resolving it via
    /// [`crate::routing::UnifiedArtifactResolver::resolve_with_backends`].
    #[cfg(feature = "polyglot-routing")]
    pub async fn readd_with_backends(
        self,
        resolver: &crate::routing::UnifiedArtifactResolver,
    ) -> Result<ManagedEntry, ManagedMutationError> {
        let req = crate::resolver::PluginRequest::from_entry(&self.entry);
        let prepared = resolver
            .resolve_with_backends(req)
            .await
            .map_err(|err| err.to_string());
        let single = SinglePreResolved::single(prepared);
        self.owner.clone().readd(self, &single).await
    }
}

/// Loader-owned occurrence set for one immutable plan execution.
#[derive(Clone)]
pub struct ManagedLoad {
    state: Arc<Mutex<State>>,
    startup: Arc<[ManagedStartupEntry]>,
    mutation_completed: Arc<tokio::sync::Notify>,
    terminal_completed: Arc<tokio::sync::Notify>,
}

pub(crate) struct ManagedHandoff {
    rows: Option<Vec<(EntryId, PluginEntry, Context, FiberHandle)>>,
    startup: Option<Vec<ManagedStartupEntry>>,
    logger: Logger,
}

pub(crate) struct ManagedAdmissionBatch {
    rows: VecDeque<ManagedAdmissionOutcome>,
    logger: Logger,
}

pub(crate) struct ManagedAdmissionCandidate {
    pub(crate) id: EntryId,
    pub(crate) entry: PluginEntry,
    pub(crate) context: Context,
    pub(crate) prepared: PreparedPlugin,
}

pub(crate) enum ManagedAdmissionOutcome {
    Ready {
        id: EntryId,
        entry: PluginEntry,
        context: Context,
        fiber: FiberHandle,
    },
    Failed {
        id: EntryId,
        diagnostic: String,
    },
}

struct ManagedAdmissionResult {
    index: usize,
    outcome: Option<ManagedAdmissionOutcome>,
    logger: Logger,
}

impl Drop for ManagedAdmissionResult {
    fn drop(&mut self) {
        let Some(ManagedAdmissionOutcome::Ready { fiber, .. }) = self.outcome.take() else {
            return;
        };
        let mut guard = FiberRollbackGuard::new(self.logger.clone());
        guard.push_fiber(fiber);
    }
}

impl ManagedAdmissionBatch {
    pub(crate) fn new(logger: Logger) -> Self {
        Self {
            rows: VecDeque::new(),
            logger,
        }
    }

    pub(crate) fn pop_front(&mut self) -> Option<ManagedAdmissionOutcome> {
        self.rows.pop_front()
    }

    pub(crate) fn front(&self) -> Option<&ManagedAdmissionOutcome> {
        self.rows.front()
    }

    pub(crate) async fn admit_all(
        groups: Vec<Vec<ManagedAdmissionCandidate>>,
        logger: Logger,
    ) -> Self {
        let mut batch = Self::new(logger.clone());
        for candidates in groups {
            let mut admitted = Self::admit_group(candidates, logger.clone()).await;
            batch.rows.append(&mut admitted.rows);
        }
        batch
    }

    async fn admit_group(candidates: Vec<ManagedAdmissionCandidate>, logger: Logger) -> Self {
        let mut tasks = tokio::task::JoinSet::new();
        for (index, candidate) in candidates.into_iter().enumerate() {
            let task_logger = logger.clone();
            tasks.spawn(async move {
                let ManagedAdmissionCandidate {
                    id,
                    entry,
                    context,
                    prepared,
                } = candidate;
                let outcome = match AssertUnwindSafe(context.spawn(prepared))
                    .catch_unwind()
                    .await
                {
                    Ok(Ok(fiber)) => ManagedAdmissionOutcome::Ready {
                        id,
                        entry,
                        context,
                        fiber,
                    },
                    Ok(Err(error)) => ManagedAdmissionOutcome::Failed {
                        id,
                        diagnostic: error.to_string(),
                    },
                    Err(payload) => ManagedAdmissionOutcome::Failed {
                        id,
                        diagnostic: format!(
                            "managed admission panicked: {}",
                            cordis_core::__internal::consume_panic_payload(payload)
                        ),
                    },
                };
                ManagedAdmissionResult {
                    index,
                    outcome: Some(outcome),
                    logger: task_logger,
                }
            });
        }
        let mut outcomes = Vec::new();
        while let Some(join_result) = tasks.join_next().await {
            if let Ok(result) = join_result {
                outcomes.push(result);
            }
        }
        outcomes.sort_by_key(|outcome| outcome.index);
        let mut batch = Self::new(logger);
        for mut outcome in outcomes {
            batch.rows.push_back(
                outcome
                    .outcome
                    .take()
                    .expect("managed admission outcome transfers once"),
            );
        }
        batch
    }
}

impl Drop for ManagedAdmissionBatch {
    fn drop(&mut self) {
        let rows = std::mem::take(&mut self.rows);
        if rows.is_empty() {
            return;
        }
        let mut guard = FiberRollbackGuard::new(self.logger.clone());
        for row in rows {
            if let ManagedAdmissionOutcome::Ready { fiber, .. } = row {
                guard.push_fiber(fiber);
            }
        }
    }
}

impl ManagedHandoff {
    pub(crate) fn with_capacity(capacity: usize, logger: Logger) -> Self {
        Self {
            rows: Some(Vec::with_capacity(capacity)),
            startup: Some(Vec::with_capacity(capacity)),
            logger,
        }
    }

    pub(crate) fn push_owned(
        &mut self,
        id: EntryId,
        entry: PluginEntry,
        context: Context,
        fiber: FiberHandle,
    ) {
        self.rows
            .as_mut()
            .expect("unfinished managed handoff")
            .push((id, entry, context, fiber));
    }

    pub(crate) fn push_startup(&mut self, entry: ManagedStartupEntry) {
        self.startup
            .as_mut()
            .expect("unfinished managed handoff")
            .push(entry);
    }

    pub(crate) fn finish(mut self) -> ManagedLoad {
        ManagedLoad::new(
            self.rows.take().expect("managed handoff finishes once"),
            self.startup.take().expect("managed handoff finishes once"),
        )
    }
}

impl Drop for ManagedHandoff {
    fn drop(&mut self) {
        let Some(rows) = self.rows.take() else {
            return;
        };
        let mut guard = FiberRollbackGuard::new(self.logger.clone());
        for (_, _, _, fiber) in rows {
            guard.push_fiber(fiber);
        }
    }
}

impl ManagedLoad {
    async fn reserve_existing(
        &self,
        id: &EntryId,
        revision: u64,
        wait_if_busy: bool,
    ) -> Result<(Occurrence, MutationReservation), ManagedMutationError> {
        loop {
            let notified = self.mutation_completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock();
                if state.disposed || state.closing {
                    return Err(ManagedMutationError::Disposed);
                }
                let row = state
                    .occurrences
                    .get(id)
                    .filter(|row| row.revision == revision)
                    .cloned()
                    .ok_or(ManagedMutationError::Conflict)?;
                if !state.in_flight.contains(id) {
                    state.in_flight.insert(id.clone());
                    state.pending_mutations = state
                        .pending_mutations
                        .checked_add(1)
                        .expect("pending mutation counter exhausted");
                    return Ok((
                        row,
                        MutationReservation {
                            owner: self.clone(),
                            id: id.clone(),
                        },
                    ));
                }
                if !wait_if_busy {
                    return Err(ManagedMutationError::Conflict);
                }
                if ACTIVE_MUTATIONS
                    .try_with(|stack| {
                        let self_ptr = Arc::as_ptr(&self.state) as usize;
                        stack.iter().any(|(owner_ptr, active)| {
                            *owner_ptr == self_ptr && active.as_ref() == Some(id)
                        })
                    })
                    .unwrap_or(false)
                {
                    return Err(ManagedMutationError::Conflict);
                }
            }
            notified.await;
        }
    }

    async fn reserve_absent(
        &self,
        id: &EntryId,
    ) -> Result<MutationReservation, ManagedMutationError> {
        loop {
            let notified = self.mutation_completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock();
                if state.disposed || state.closing {
                    return Err(ManagedMutationError::Disposed);
                }
                if state.occurrences.contains_key(id) {
                    return Err(ManagedMutationError::Conflict);
                }
                if !state.in_flight.contains(id) {
                    state.in_flight.insert(id.clone());
                    state.pending_mutations = state
                        .pending_mutations
                        .checked_add(1)
                        .expect("pending mutation counter exhausted");
                    return Ok(MutationReservation {
                        owner: self.clone(),
                        id: id.clone(),
                    });
                }
                if ACTIVE_MUTATIONS
                    .try_with(|stack| {
                        let self_ptr = Arc::as_ptr(&self.state) as usize;
                        stack.iter().any(|(owner_ptr, active)| {
                            *owner_ptr == self_ptr && active.as_ref() == Some(id)
                        })
                    })
                    .unwrap_or(false)
                {
                    return Err(ManagedMutationError::Conflict);
                }
            }
            notified.await;
        }
    }

    fn release_mutation(&self, id: &EntryId) {
        let mut state = self.state.lock();
        assert!(state.in_flight.remove(id), "reserved Loader mutation");
        state.pending_mutations = state.pending_mutations.saturating_sub(1);
        drop(state);
        self.mutation_completed.notify_waiters();
    }

    async fn begin_live_update(
        &self,
        token: &ManagedEntry,
        entry: PluginEntry,
    ) -> Result<ManagedLiveUpdate, ManagedMutationError> {
        let (current, reservation) = self
            .reserve_existing(&token.id, token.revision, false)
            .await?;
        if !same_occurrence_shape(&entry, &current.entry) {
            return Err(ManagedMutationError::StructuralChange);
        }
        Ok(ManagedLiveUpdate {
            owner: self.clone(),
            id: token.id.clone(),
            revision: token.revision,
            fiber_id: current.fiber.id(),
            entry,
            _reservation: reservation,
        })
    }

    pub(crate) fn new(
        rows: Vec<(EntryId, PluginEntry, Context, FiberHandle)>,
        startup: Vec<ManagedStartupEntry>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new({
                let mut occurrences = HashMap::with_capacity(rows.len());
                let mut domains = OrderedRuntimeDomains::new();
                for (id, entry, context, fiber) in rows {
                    domains.extend(fiber.executor_domain());
                    occurrences.insert(
                        id,
                        Occurrence {
                            revision: 0,
                            entry,
                            context,
                            fiber,
                        },
                    );
                }
                State {
                    disposed: false,
                    closing: false,
                    terminal_started: false,
                    terminal_result: None,
                    pending_mutations: 0,
                    in_flight: HashSet::new(),
                    occurrences,
                    domains,
                }
            })),
            startup: startup.into(),
            mutation_completed: Arc::new(tokio::sync::Notify::new()),
            terminal_completed: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Complete immutable startup evidence in plan execution order.
    pub fn startup(&self) -> &[ManagedStartupEntry] {
        &self.startup
    }

    /// Obtain the current optimistic capability for one successful row.
    pub fn entry(&self, id: &EntryId) -> Option<ManagedEntry> {
        let state = self.state.lock();
        let row = state.occurrences.get(id)?;
        Some(ManagedEntry {
            owner: self.clone(),
            id: id.clone(),
            revision: row.revision,
        })
    }

    /// Snapshot the current Core occurrence without acquiring a mutation revision.
    pub fn occurrence_state(&self, id: &EntryId) -> Option<(FiberId, FiberState)> {
        let state = self.state.lock();
        let fiber = &state.occurrences.get(id)?.fiber;
        Some((fiber.id(), fiber.state()))
    }

    /// Wait on an exact Fiber occurrence across declaration-only updates.
    pub async fn wait_occurrence_state(
        &self,
        id: &EntryId,
        fiber_id: &FiberId,
        state: FiberState,
    ) -> Option<Result<(), cordis_core::lifecycle::WaitStateError>> {
        let fiber = self.state.lock().occurrences.get(id)?.fiber.clone();
        if &fiber.id() != fiber_id {
            return None;
        }
        Some(fiber.wait_state(state, std::time::Duration::MAX).await)
    }

    /// Dispose every Loader-owned occurrence and join every Core terminal barrier.
    pub async fn dispose(&self) -> Result<(), ManagedMutationError> {
        let self_ptr = Arc::as_ptr(&self.state) as usize;
        if ACTIVE_MUTATIONS
            .try_with(|stack| stack.iter().any(|(owner_ptr, _)| *owner_ptr == self_ptr))
            .unwrap_or(false)
        {
            return Err(ManagedMutationError::Conflict);
        }
        loop {
            let notified = self.terminal_completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (result, start) = {
                let mut state = self.state.lock();
                state.closing = true;
                let result = state.terminal_result.clone();
                let start = result.is_none() && !state.terminal_started;
                if start {
                    state.terminal_started = true;
                }
                (result, start)
            };
            if let Some(result) = result {
                return result.map_err(ManagedMutationError::TerminalCleanup);
            }
            if start {
                let owner = self.clone();
                let active_stack = push_active_mutation(self_ptr, None);
                cordis_core::__internal::caller_driven_completion(async move {
                    ACTIVE_MUTATIONS
                        .scope(active_stack, async {
                            let mut attempt = TerminalAttempt {
                                owner: owner.clone(),
                                published: false,
                            };
                            let result = owner
                                .dispose_owned()
                                .await
                                .map_err(|error| error.to_string());
                            owner.state.lock().terminal_result = Some(result);
                            attempt.published = true;
                            owner.terminal_completed.notify_waiters();
                        })
                        .await;
                })
                .await;
                continue;
            }
            notified.await;
        }
    }

    async fn dispose_owned(&self) -> Result<(), ManagedMutationError> {
        loop {
            let notified = self.mutation_completed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().pending_mutations == 0 {
                break;
            }
            notified.await;
        }
        let members = {
            let mut state = self.state.lock();
            if state.disposed {
                return Ok(());
            }
            state.disposed = true;
            let domains = std::mem::take(&mut state.domains).into_vec();
            // The terminal driver reverses this roster. Domains follow all
            // Fiber barriers, even if one member reports a cleanup failure.
            let mut members = domains
                .into_iter()
                .map(TerminalMember::Domain)
                .collect::<Vec<_>>();
            members.extend(
                self.startup
                    .iter()
                    .filter_map(|startup| state.occurrences.remove(&startup.id))
                    .map(|row| TerminalMember::Fiber(row.fiber)),
            );
            members
        };
        drain_terminal_members(members, |member| async move {
            match member {
                TerminalMember::Fiber(fiber) => {
                    fiber
                        .dispose()
                        .await
                        .map_err(ManagedMutationError::Dispose)?;
                    if let Some(error) = collect_fiber_cleanup_error(&fiber) {
                        return Err(error);
                    }
                    Ok(())
                }
                TerminalMember::Domain(domain) => match domain.shutdown().await {
                    cordis_core::RuntimeDomainRetirement::Shutdown
                    | cordis_core::RuntimeDomainRetirement::Retained { .. } => Ok(()),
                    cordis_core::RuntimeDomainRetirement::Failed { diagnostic }
                    | cordis_core::RuntimeDomainRetirement::Panicked { diagnostic } => {
                        Err(ManagedMutationError::TerminalCleanup(diagnostic))
                    }
                },
            }
        })
        .await
    }

    fn current(&self, id: &EntryId, revision: u64) -> Option<Occurrence> {
        let state = self.state.lock();
        (!state.disposed)
            .then(|| state.occurrences.get(id))
            .flatten()
            .filter(|row| row.revision == revision)
            .cloned()
    }

    async fn replace<R>(
        &self,
        token: &ManagedEntry,
        entry: PluginEntry,
        resolver: &R,
    ) -> Result<ManagedEntry, ManagedMutationError>
    where
        R: PluginResolver + ?Sized,
    {
        self.replace_inner(token, Some(entry), resolver).await
    }

    async fn replace_inner<R>(
        &self,
        token: &ManagedEntry,
        entry: Option<PluginEntry>,
        resolver: &R,
    ) -> Result<ManagedEntry, ManagedMutationError>
    where
        R: PluginResolver + ?Sized,
    {
        let (current, reservation) = self
            .reserve_existing(&token.id, token.revision, true)
            .await?;
        let entry = match entry {
            Some(entry) => {
                if !same_occurrence_shape(&entry, &current.entry) {
                    return Err(ManagedMutationError::StructuralChange);
                }
                entry
            }
            None => current.entry.clone(),
        };
        let prepared = match resolve_entry(&entry, resolver) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Err(ManagedMutationError::Unresolved),
            Err(error) => return Err(ManagedMutationError::Resolve(error)),
        };
        let rollback = match resolve_entry(&current.entry, resolver) {
            Ok(Some(prepared)) => prepared.into_change(),
            Ok(None) => return Err(ManagedMutationError::RollbackUnavailable(None)),
            Err(error) => return Err(ManagedMutationError::RollbackUnavailable(Some(error))),
        };
        let change = prepared.into_change();
        let owner = self.clone();
        let id = token.id.clone();
        let revision = token.revision;
        let active_stack =
            push_active_mutation(Arc::as_ptr(&self.state) as usize, Some(id.clone()));
        cordis_core::__internal::caller_driven_completion(async move {
            let _reservation = reservation;
            ACTIVE_MUTATIONS
                .scope(active_stack, async {
                    match current.fiber.update(change).await {
                        Ok(UpdateOutcome::Committed(_)) => {}
                        Ok(UpdateOutcome::Vetoed) => return Err(ManagedMutationError::Vetoed),
                        Err(error @ cordis_core::lifecycle::UpdateError::Apply(_)) => {
                            match current.fiber.update(rollback).await {
                                Ok(UpdateOutcome::Committed(_)) => {
                                    return Err(ManagedMutationError::Update(error));
                                }
                                Ok(UpdateOutcome::Vetoed) => {
                                    return Err(ManagedMutationError::RollbackVetoed);
                                }
                                Err(rollback) => {
                                    return Err(ManagedMutationError::RollbackFailed(rollback));
                                }
                            }
                        }
                        Err(error) => return Err(ManagedMutationError::Update(error)),
                    }
                    let mut state = owner.state.lock();
                    let row = state
                        .occurrences
                        .get_mut(&id)
                        .filter(|row| row.revision == revision)
                        .ok_or(ManagedMutationError::Conflict)?;
                    row.revision = row
                        .revision
                        .checked_add(1)
                        .expect("managed occurrence revision exhausted");
                    row.entry = entry;
                    Ok(ManagedEntry {
                        owner: owner.clone(),
                        id: id.clone(),
                        revision: row.revision,
                    })
                })
                .await
        })
        .await
    }

    async fn remove(&self, token: &ManagedEntry) -> Result<RemovedEntry, ManagedMutationError> {
        let (current, reservation) = self
            .reserve_existing(&token.id, token.revision, true)
            .await?;
        let owner = self.clone();
        let id = token.id.clone();
        let revision = token.revision;
        let active_stack =
            push_active_mutation(Arc::as_ptr(&self.state) as usize, Some(id.clone()));
        cordis_core::__internal::caller_driven_completion(async move {
            let _reservation = reservation;
            ACTIVE_MUTATIONS
                .scope(active_stack, async {
                    current
                        .fiber
                        .dispose()
                        .await
                        .map_err(ManagedMutationError::Dispose)?;
                    let row = {
                        let mut state = owner.state.lock();
                        let Some(row) = state.occurrences.get(&id) else {
                            return Err(ManagedMutationError::Conflict);
                        };
                        if row.revision != revision {
                            return Err(ManagedMutationError::Conflict);
                        }
                        state.occurrences.remove(&id).expect("checked row")
                    };
                    Ok(RemovedEntry {
                        owner: owner.clone(),
                        id: id.clone(),
                        revision: row.revision + 1,
                        entry: row.entry,
                        context: row.context,
                        terminal_cleanup_failures:
                            cordis_core::__internal::terminal_cleanup_failures(&row.fiber),
                    })
                })
                .await
        })
        .await
    }

    async fn readd<R>(
        &self,
        removed: RemovedEntry,
        resolver: &R,
    ) -> Result<ManagedEntry, ManagedMutationError>
    where
        R: PluginResolver + ?Sized,
    {
        if !Arc::ptr_eq(&self.state, &removed.owner.state) {
            return Err(ManagedMutationError::Conflict);
        }
        let reservation = self.reserve_absent(&removed.id).await?;
        let prepared = match resolve_entry(&removed.entry, resolver) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Err(ManagedMutationError::Unresolved),
            Err(error) => return Err(ManagedMutationError::Resolve(error)),
        };
        let owner = self.clone();
        let reserved_id = removed.id.clone();
        let active_stack =
            push_active_mutation(Arc::as_ptr(&self.state) as usize, Some(reserved_id.clone()));
        cordis_core::__internal::caller_driven_completion(async move {
            let _reservation = reservation;
            ACTIVE_MUTATIONS
                .scope(active_stack, async {
                    let candidate = removed
                        .context
                        .spawn(prepared)
                        .await
                        .map_err(ManagedMutationError::Spawn)?;
                    let id = removed.id;
                    let revision = removed.revision;
                    let mut candidate = Some(candidate);
                    let reject_err = {
                        let mut state = owner.state.lock();
                        if state.disposed {
                            Some(ManagedMutationError::Disposed)
                        } else if state.occurrences.contains_key(&id) {
                            Some(ManagedMutationError::Conflict)
                        } else {
                            state
                                .domains
                                .extend(candidate.as_ref().and_then(FiberHandle::executor_domain));
                            state.occurrences.insert(
                                id.clone(),
                                Occurrence {
                                    revision,
                                    entry: removed.entry,
                                    context: removed.context,
                                    fiber: candidate.take().expect("candidate inserted once"),
                                },
                            );
                            None
                        }
                    };
                    if let Some(err) = reject_err {
                        let _ = candidate
                            .expect("rejected candidate remains owned")
                            .dispose()
                            .await;
                        return Err(err);
                    }
                    Ok(ManagedEntry {
                        owner: owner.clone(),
                        id,
                        revision,
                    })
                })
                .await
        })
        .await
    }
}

fn same_occurrence_shape(left: &PluginEntry, right: &PluginEntry) -> bool {
    left.key == right.key
        && left.name == right.name
        && left.disabled == right.disabled
        && left.inject == right.inject
        && left.isolate == right.isolate
}

async fn drain_terminal_members<T, F, Fut>(
    members: Vec<T>,
    mut dispose: F,
) -> Result<(), ManagedMutationError>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<(), ManagedMutationError>>,
{
    let mut first_error = None;
    let mut first_panic = None;
    for member in members.into_iter().rev() {
        match AssertUnwindSafe(dispose(member)).catch_unwind().await {
            Ok(Ok(())) => {}
            Ok(Err(error)) if first_error.is_none() => first_error = Some(error),
            Ok(Err(_)) => {}
            Err(panic) if first_panic.is_none() => first_panic = Some(panic),
            Err(_) => {}
        }
    }
    if let Some(panic) = first_panic {
        std::panic::resume_unwind(panic);
    }
    first_error.map_or(Ok(()), Err)
}

fn collect_fiber_cleanup_error(fiber: &FiberHandle) -> Option<ManagedMutationError> {
    let failures = cordis_core::__internal::terminal_cleanup_failures(fiber);
    if failures.is_empty() {
        return None;
    }
    let combined = failures
        .iter()
        .map(|f| f.diagnostic.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    Some(ManagedMutationError::TerminalCleanup(combined))
}

/// One transactional Loader mutation failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ManagedMutationError {
    /// The optimistic capability no longer names the current occurrence.
    #[error("the Loader occurrence changed before this mutation committed")]
    Conflict,
    /// The owning Loader generation is terminal.
    #[error("the Loader generation was disposed")]
    Disposed,
    /// The resolver does not recognize the declaration.
    #[error("the Loader resolver did not recognize this occurrence")]
    Unresolved,
    /// Target resolution or preparation failed.
    #[error("{0}")]
    Resolve(crate::resolver::ResolverFailure),
    /// Core refused or rolled back candidate activation.
    #[error("{0}")]
    Spawn(cordis_core::lifecycle::SpawnError),
    /// Core refused recursive terminal disposal.
    #[error("{0}")]
    Dispose(cordis_core::lifecycle::LifecycleRecursion),
    /// Core rejected or failed the committed replacement generation.
    #[error("{0}")]
    Update(cordis_core::lifecycle::UpdateError),
    /// Precommit update control vetoed the candidate without changing Core or Loader truth.
    #[error("Core update control vetoed the Loader occurrence replacement")]
    Vetoed,
    /// The previous declaration could not be reconstructed for rollback.
    #[error("the previous Loader occurrence could not be prepared for rollback")]
    RollbackUnavailable(Option<crate::resolver::ResolverFailure>),
    /// A failed replacement could not restore the previous declaration.
    #[error("Core update control vetoed restoration of the previous Loader occurrence")]
    RollbackVetoed,
    /// Restoring the previous declaration failed after candidate activation failed.
    #[error("the previous Loader occurrence failed to reactivate during rollback: {0}")]
    RollbackFailed(cordis_core::lifecycle::UpdateError),
    /// Loader-owned terminal cleanup completed with this shared diagnostic.
    #[error("{0}")]
    TerminalCleanup(String),
    /// Mutation attempted to change row identity, placement, dependencies, or enablement.
    #[error("managed update may change only the occurrence configuration")]
    StructuralChange,
}

#[cfg(test)]
mod panic_completion_tests {
    use std::panic::AssertUnwindSafe;

    use futures::FutureExt;

    use super::{ManagedLoad, TerminalAttempt, drain_terminal_members};
    use crate::{LoadPlanBuilder, PluginEntry};

    fn entry() -> PluginEntry {
        serde_json::from_value(serde_json::json!({
            "name": "panic-probe",
            "config": {},
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn mutation_panic_releases_its_loader_reservation() {
        let mut builder = LoadPlanBuilder::new();
        let id = builder.add_plugin(None, entry()).unwrap();
        let managed = ManagedLoad::new(Vec::new(), Vec::new());
        let reservation = managed.reserve_absent(&id).await.unwrap();

        let panic = AssertUnwindSafe(cordis_core::__internal::caller_driven_completion(
            async move {
                let _reservation = reservation;
                tokio::task::yield_now().await;
                panic!("managed mutation work panicked");
            },
        ))
        .catch_unwind()
        .await;
        assert!(
            panic.is_err(),
            "the original owner panic reaches its waiter"
        );
        assert_eq!(managed.state.lock().pending_mutations, 0);
        managed.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn terminal_owner_panic_reopens_the_shared_dispose_barrier() {
        let managed = ManagedLoad::new(Vec::new(), Vec::new());
        managed.state.lock().terminal_started = true;
        let owner = managed.clone();
        let panic = AssertUnwindSafe(cordis_core::__internal::caller_driven_completion(
            async move {
                let _attempt = TerminalAttempt {
                    owner,
                    published: false,
                };
                tokio::task::yield_now().await;
                panic!("managed terminal owner panicked");
            },
        ))
        .catch_unwind()
        .await;
        assert!(
            panic.is_err(),
            "the original owner panic reaches its waiter"
        );
        assert!(!managed.state.lock().terminal_started);
        managed.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn committed_terminal_panic_is_retained_for_a_second_caller() {
        let managed = ManagedLoad::new(Vec::new(), Vec::new());
        let owner = managed.clone();
        let panic = AssertUnwindSafe(async move {
            let _attempt = TerminalAttempt {
                owner: owner.clone(),
                published: false,
            };
            owner.state.lock().terminal_started = true;
            owner.dispose_owned().await.unwrap();
            panic!("terminal member panic");
        })
        .catch_unwind()
        .await;
        assert!(panic.is_err());
        for _ in 0..2 {
            assert!(matches!(
                managed.dispose().await,
                Err(super::ManagedMutationError::TerminalCleanup(_))
            ));
        }
    }

    #[tokio::test]
    async fn terminal_member_panic_waits_for_every_remaining_member() {
        let completed = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let observed = completed.clone();
        let panic = AssertUnwindSafe(drain_terminal_members(vec![2_u8, 1_u8], move |member| {
            let completed = completed.clone();
            async move {
                tokio::task::yield_now().await;
                completed.lock().push(member);
                if member == 1 {
                    panic!("first terminal member panicked");
                }
                Ok(())
            }
        }))
        .catch_unwind()
        .await;
        assert!(
            panic.is_err(),
            "the first terminal panic reaches its waiter"
        );
        assert_eq!(
            *observed.lock(),
            vec![1, 2],
            "remaining terminal members drain before the panic resumes"
        );
    }

    #[tokio::test]
    async fn reentrant_dispose_and_nested_mutations_return_conflict_without_deadlock() {
        let managed_a = ManagedLoad::new(Vec::new(), Vec::new());
        let managed_b = ManagedLoad::new(Vec::new(), Vec::new());
        let ptr_a = std::sync::Arc::as_ptr(&managed_a.state) as usize;
        let ptr_b = std::sync::Arc::as_ptr(&managed_b.state) as usize;

        let mut builder = crate::LoadPlanBuilder::new();
        let mut entry1 = crate::PluginEntry::new(serde_json::json!({}));
        entry1.key = Some("reentrant.a".to_owned());
        let id_a = builder.add_plugin(None, entry1).unwrap();
        let mut entry2 = crate::PluginEntry::new(serde_json::json!({}));
        entry2.key = Some("reentrant.b".to_owned());
        let id_b = builder.add_plugin(None, entry2).unwrap();

        // 1. Nested cross-ManagedLoad mutation (load_a -> load_b -> load_a.dispose()) must not shadow load_a.
        let stack_a = super::push_active_mutation(ptr_a, Some(id_a));
        let nested_res = super::ACTIVE_MUTATIONS
            .scope(stack_a, async {
                let stack_ab = super::push_active_mutation(ptr_b, Some(id_b));
                super::ACTIVE_MUTATIONS
                    .scope(stack_ab, async { managed_a.dispose().await })
                    .await
            })
            .await;
        assert!(
            matches!(nested_res, Err(super::ManagedMutationError::Conflict)),
            "nested load_a -> load_b -> load_a.dispose() must fail fast with Conflict, got: {nested_res:?}"
        );

        // 2. Re-entrant dispose inside an active dispose frame (None entry) must fail fast with Conflict.
        let dispose_stack = super::push_active_mutation(ptr_a, None);
        let reentrant_dispose = super::ACTIVE_MUTATIONS
            .scope(dispose_stack, async { managed_a.dispose().await })
            .await;
        assert!(
            matches!(
                reentrant_dispose,
                Err(super::ManagedMutationError::Conflict)
            ),
            "re-entrant dispose inside dispose_owned must fail fast with Conflict, got: {reentrant_dispose:?}"
        );

        // Outside active frames, dispose succeeds cleanly.
        managed_a.dispose().await.unwrap();
        managed_b.dispose().await.unwrap();
    }
}

#[cfg(feature = "polyglot-routing")]
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
struct SinglePreResolvedError(String);

#[cfg(feature = "polyglot-routing")]
struct SinglePreResolved {
    queue: parking_lot::Mutex<
        std::collections::VecDeque<Result<Option<cordis_core::PreparedPlugin>, String>>,
    >,
}

#[cfg(feature = "polyglot-routing")]
impl SinglePreResolved {
    fn single(item: Result<Option<cordis_core::PreparedPlugin>, String>) -> Self {
        let mut queue = std::collections::VecDeque::with_capacity(1);
        queue.push_back(item);
        Self {
            queue: parking_lot::Mutex::new(queue),
        }
    }

    fn pair(
        first: Result<Option<cordis_core::PreparedPlugin>, String>,
        second: Result<Option<cordis_core::PreparedPlugin>, String>,
    ) -> Self {
        let mut queue = std::collections::VecDeque::with_capacity(2);
        queue.push_back(first);
        queue.push_back(second);
        Self {
            queue: parking_lot::Mutex::new(queue),
        }
    }
}

#[cfg(feature = "polyglot-routing")]
impl PluginResolver for SinglePreResolved {
    type Error = SinglePreResolvedError;

    fn resolve(
        &self,
        _request: crate::resolver::PluginRequest<'_>,
    ) -> Result<Option<cordis_core::PreparedPlugin>, Self::Error> {
        match self.queue.lock().pop_front() {
            Some(val) => val.map_err(SinglePreResolvedError),
            None => Ok(None),
        }
    }
}
