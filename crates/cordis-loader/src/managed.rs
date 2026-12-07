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
    domains: Vec<cordis_core::RuntimeDomainShutdown>,
}

enum TerminalMember {
    Fiber(FiberHandle),
    Domain(cordis_core::RuntimeDomainShutdown),
}

tokio::task_local! {
    static ACTIVE_MUTATION: EntryId;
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
        let entry = self
            .owner
            .current(&self.id, self.revision)
            .ok_or(ManagedMutationError::Conflict)?
            .entry;
        self.owner.replace(self, entry, resolver).await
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
        row.revision += 1;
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
        let logger = self.logger.clone();
        cordis_core::__internal::detach_completion(async move {
            cordis_core::__internal::rollback_fiber(fiber, &logger).await;
        });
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
                let result = context.spawn(prepared).await;
                ManagedAdmissionResult {
                    index,
                    outcome: Some(match result {
                        Ok(fiber) => ManagedAdmissionOutcome::Ready {
                            id,
                            entry,
                            context,
                            fiber,
                        },
                        Err(error) => ManagedAdmissionOutcome::Failed {
                            id,
                            diagnostic: error.to_string(),
                        },
                    }),
                    logger: task_logger,
                }
            });
        }
        let mut outcomes = Vec::new();
        while let Some(outcome) = tasks.join_next().await {
            outcomes.push(outcome.expect("managed admission task panicked"));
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
        let logger = self.logger.clone();
        cordis_core::__internal::detach_completion(async move {
            for row in rows.into_iter().rev() {
                if let ManagedAdmissionOutcome::Ready { fiber, .. } = row {
                    cordis_core::__internal::rollback_fiber(fiber, &logger).await;
                }
            }
        });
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
        let logger = self.logger.clone();
        cordis_core::__internal::detach_completion(async move {
            for (_, _, _, fiber) in rows.into_iter().rev() {
                cordis_core::__internal::rollback_fiber(fiber, &logger).await;
            }
        });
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
                    state.pending_mutations += 1;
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
                if ACTIVE_MUTATION
                    .try_with(|active| active == id)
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
                    state.pending_mutations += 1;
                    return Ok(MutationReservation {
                        owner: self.clone(),
                        id: id.clone(),
                    });
                }
                if ACTIVE_MUTATION
                    .try_with(|active| active == id)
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
        state.pending_mutations -= 1;
        drop(state);
        self.mutation_completed.notify_waiters();
    }

    async fn begin_live_update(
        &self,
        token: &ManagedEntry,
        entry: PluginEntry,
    ) -> Result<ManagedLiveUpdate, ManagedMutationError> {
        let current = self
            .current(&token.id, token.revision)
            .ok_or(ManagedMutationError::Conflict)?;
        if !same_occurrence_shape(&entry, &current.entry) {
            return Err(ManagedMutationError::StructuralChange);
        }
        let (current, reservation) = self
            .reserve_existing(&token.id, token.revision, false)
            .await?;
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
                let mut domains = Vec::new();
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
        loop {
            let notified = self.terminal_completed.notified();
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
                cordis_core::__internal::caller_driven_completion(async move {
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
                continue;
            }
            notified.await;
        }
    }

    async fn dispose_owned(&self) -> Result<(), ManagedMutationError> {
        loop {
            let notified = self.mutation_completed.notified();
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
            let mut seen = HashSet::new();
            let domains = std::mem::take(&mut state.domains)
                .into_iter()
                .rev()
                .filter(|domain| seen.insert(domain.identity()))
                .collect::<Vec<_>>();
            // The terminal driver reverses this roster. Domains follow all
            // Fiber barriers, even if one member reports a cleanup failure.
            let mut members = domains
                .into_iter()
                .rev()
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
                    if let Some(failure) =
                        cordis_core::__internal::terminal_cleanup_failures(&fiber).first()
                    {
                        return Err(ManagedMutationError::TerminalCleanup(
                            failure.diagnostic.clone(),
                        ));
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
        if !same_occurrence_shape(
            &entry,
            &self
                .current(&token.id, token.revision)
                .ok_or(ManagedMutationError::Conflict)?
                .entry,
        ) {
            return Err(ManagedMutationError::StructuralChange);
        }
        let (current, reservation) = self
            .reserve_existing(&token.id, token.revision, true)
            .await?;
        let prepared = match resolve_entry(&entry, resolver) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Err(ManagedMutationError::Unresolved),
            Err(error) => return Err(ManagedMutationError::Resolve(error)),
        };
        let rollback = match resolve_entry(&current.entry, resolver) {
            Ok(Some(prepared)) => prepared.into_change(),
            _ => return Err(ManagedMutationError::RollbackUnavailable),
        };
        let change = prepared.into_change();
        let owner = self.clone();
        let id = token.id.clone();
        let revision = token.revision;
        framework_completion(async move {
            let _reservation = reservation;
            ACTIVE_MUTATION
                .scope(id.clone(), async {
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
                    let disposed = {
                        let mut state = owner.state.lock();
                        let disposed = state.disposed;
                        let row = state
                            .occurrences
                            .get_mut(&id)
                            .ok_or(ManagedMutationError::Conflict)?;
                        if row.revision != revision {
                            return Err(ManagedMutationError::Conflict);
                        }
                        row.revision += 1;
                        row.entry = entry;
                        disposed
                    };
                    if disposed {
                        return Err(ManagedMutationError::Disposed);
                    }
                    Ok(owner.entry(&id).expect("replacement remains Loader-owned"))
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
        framework_completion(async move {
            let _reservation = reservation;
            ACTIVE_MUTATION
                .scope(id.clone(), async {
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
        framework_completion(async move {
            let _reservation = reservation;
            ACTIVE_MUTATION
                .scope(reserved_id.clone(), async {
                    let candidate = removed
                        .context
                        .spawn(prepared)
                        .await
                        .map_err(ManagedMutationError::Spawn)?;
                    let id = removed.id;
                    let revision = removed.revision;
                    let mut candidate = Some(candidate);
                    let rejected = {
                        let mut state = owner.state.lock();
                        if state.disposed || state.occurrences.contains_key(&id) {
                            true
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
                            false
                        }
                    };
                    if rejected {
                        let _ = candidate
                            .expect("rejected candidate remains owned")
                            .dispose()
                            .await;
                        return Err(ManagedMutationError::Conflict);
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
    let mut left = serde_json::to_value(left).expect("PluginEntry always serializes");
    let mut right = serde_json::to_value(right).expect("PluginEntry always serializes");
    left.as_object_mut()
        .expect("PluginEntry serializes as object")
        .remove("config");
    right
        .as_object_mut()
        .expect("PluginEntry serializes as object")
        .remove("config");
    left == right
}

async fn framework_completion<T>(work: impl Future<Output = T> + Send + 'static) -> T
where
    T: Send + 'static,
{
    cordis_core::__internal::caller_driven_completion(work).await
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
    RollbackUnavailable,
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

    use super::{ManagedLoad, TerminalAttempt, drain_terminal_members, framework_completion};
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

        let panic = AssertUnwindSafe(framework_completion(async move {
            let _reservation = reservation;
            tokio::task::yield_now().await;
            panic!("managed mutation work panicked");
        }))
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
}
