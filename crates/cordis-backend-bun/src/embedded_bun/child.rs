use super::projections::WorkerProjections;
use super::{Projection, service_contract};
use cordis_core::effect_group::EffectGroupStrategy;
use cordis_core::service::ServiceName;
use cordis_core::{FiberHandle, InjectSpec, Plugin, PreparedPlugin};
use cordis_foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use parking_lot::Mutex;
use std::io;
use std::num::NonZeroU32;
use std::sync::{Arc, Weak};
use tokio::sync::{Notify, oneshot};

/// Unsigned wire-tagged child activation status (`0..=5`) eliminating signed
/// `-projection_id` sentinel multiplexing across FFI (`ADR-0041`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivationStatus {
    PendingAdmission,
    InitialAdmitted,
    Failed,
    Cancelled,
    WaitingDependencies,
    Reactivated(NonZeroU32),
}

impl ActivationStatus {
    #[inline]
    pub(super) const fn to_wire_parts(self) -> (u8, u32) {
        match self {
            Self::PendingAdmission => (0, 0),
            Self::InitialAdmitted => (1, 0),
            Self::Failed => (2, 0),
            Self::Cancelled => (3, 0),
            Self::WaitingDependencies => (4, 0),
            Self::Reactivated(projection_id) => (5, projection_id.get()),
        }
    }

    #[inline]
    pub(super) const fn pack_wire(self) -> u64 {
        let (tag, projection_id) = self.to_wire_parts();
        ((tag as u64) << 32) | (projection_id as u64)
    }
}

pub(super) type ChildAdmissionWaiter = extern "C" fn(i32, u8, u32);

pub(super) struct BunChild {
    pub(super) id: i32,
    pub(super) name: String,
    pub(super) root: u32,
    pub(super) handle: Mutex<Option<FiberHandle>>,
    state: Mutex<Activation>,
    pub(super) handle_changed: Notify,
}

struct Activation {
    detached: bool,
    projected: bool,
    projecting: bool,
    restarting: bool,
    status: ActivationStatus,
    waiter: Option<ChildAdmissionWaiter>,
    apply: Option<oneshot::Sender<bool>>,
    ready_waiters: Vec<extern "C" fn(i32, i32)>,
    dispose_waiter: Option<extern "C" fn(i32, i32)>,
}

impl Activation {
    fn can_replace(&self) -> bool {
        !self.detached
            && !self.restarting
            && !self.projecting
            && self.dispose_waiter.is_none()
            && self.apply.is_none()
    }

    fn begin_transition(&mut self) {
        self.restarting = true;
        self.status = ActivationStatus::PendingAdmission;
    }
}

/// Transactional RAII guard holding an in-flight `projecting` claim until
/// [`Self::commit`] atomically flips `state.projected = true` inside
/// `settle_activation`. Dropping before `commit` rolls `projecting` back
/// without prematurely flipping `projected`.
pub(super) struct ProjectionClaimGuard<'a> {
    child: &'a BunChild,
    first: bool,
    committed: bool,
}

impl<'a> ProjectionClaimGuard<'a> {
    #[inline]
    pub(super) const fn is_first(&self) -> bool {
        self.first
    }

    pub(super) fn commit(
        mut self,
        id: i32,
        status: ActivationStatus,
        apply: oneshot::Sender<bool>,
    ) -> bool {
        self.committed = true;
        self.child.settle_activation(id, self.first, status, apply)
    }
}

impl Drop for ProjectionClaimGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.child.state.lock().projecting = false;
        }
    }
}

impl BunChild {
    pub(super) fn new(id: i32, name: String, root: u32) -> Self {
        Self {
            id,
            name,
            root,
            handle: Mutex::new(None),
            state: Mutex::new(Activation {
                detached: false,
                projected: false,
                projecting: false,
                restarting: false,
                status: ActivationStatus::PendingAdmission,
                waiter: None,
                apply: None,
                ready_waiters: Vec::new(),
                dispose_waiter: None,
            }),
            handle_changed: Notify::new(),
        }
    }

    pub(super) fn claim_projection(&self) -> io::Result<ProjectionClaimGuard<'_>> {
        let mut state = self.state.lock();
        if state.detached || state.dispose_waiter.is_some() {
            return Err(io::Error::other("Bun child activation cancelled"));
        }
        if state.projecting || state.apply.is_some() {
            return Err(io::Error::other("Bun child already has an unsettled apply"));
        }
        let first = !state.projected;
        state.projecting = true;
        Ok(ProjectionClaimGuard {
            child: self,
            first,
            committed: false,
        })
    }

    #[cfg(test)]
    pub(super) fn is_projected(&self) -> bool {
        self.state.lock().projected
    }

    pub(super) fn begin_restart(&self) -> Option<FiberHandle> {
        let handle = self.handle.lock().clone()?;
        let mut state = self.state.lock();
        if !state.can_replace() || handle.state() != cordis_core::FiberState::Active {
            return None;
        }
        state.begin_transition();
        Some(handle)
    }

    /// Reserves replacements across multiple children, acquiring all locks in
    /// strictly ascending `BunChild::id` order to eliminate AB-BA deadlocks.
    /// Returns the reserved handles paired with each child's pre-reservation
    /// `ActivationStatus` so a refused commit can roll back cleanly without
    /// transitioning live children to `Failed` or firing waiters.
    pub(super) fn reserve_replacements(
        children: &[Arc<Self>],
    ) -> Option<(Vec<FiberHandle>, Vec<ActivationStatus>)> {
        let mut order: Vec<usize> = (0..children.len()).collect();
        order.sort_by_key(|&idx| children[idx].id);

        let mut handles_by_orig: Vec<Option<FiberHandle>> = vec![None; children.len()];
        for &idx in &order {
            let handle = children[idx].handle.lock().clone()?;
            handles_by_orig[idx] = Some(handle);
        }

        let mut states: Vec<_> = order
            .iter()
            .map(|&idx| (idx, children[idx].state.lock()))
            .collect();

        if states.iter().any(|(idx, state)| {
            let handle = handles_by_orig[*idx].as_ref().expect("populated above");
            !state.can_replace()
                || !matches!(
                    handle.state(),
                    cordis_core::FiberState::Active | cordis_core::FiberState::Pending
                )
        }) {
            return None;
        }
        let mut prev_statuses = vec![ActivationStatus::PendingAdmission; children.len()];
        for (idx, state) in &mut states {
            prev_statuses[*idx] = state.status;
            state.begin_transition();
        }
        drop(states);
        let handles = handles_by_orig.into_iter().collect::<Option<Vec<_>>>()?;
        Some((handles, prev_statuses))
    }

    /// Rolls back a `reserve_replacements` batch before any replacement task is
    /// dispatched, restoring `restarting = false` and prior `ActivationStatus`
    /// only when the child did not concurrently advance past `PendingAdmission`.
    pub(super) fn cancel_replacements(
        children: &[Arc<Self>],
        prev_statuses: &[ActivationStatus],
    ) -> Vec<(i32, Arc<Self>)> {
        let mut order: Vec<usize> = (0..children.len()).collect();
        order.sort_by_key(|&idx| children[idx].id);
        let mut missed_reactivations = Vec::new();
        for idx in order {
            {
                let mut state = children[idx].state.lock();
                if !state.detached {
                    state.restarting = false;
                    if state.status == ActivationStatus::PendingAdmission {
                        state.status = prev_statuses[idx];
                    } else if state.apply.is_some()
                        && matches!(
                            state.status,
                            ActivationStatus::InitialAdmitted | ActivationStatus::Reactivated(_)
                        )
                    {
                        missed_reactivations.push((children[idx].id, Arc::clone(&children[idx])));
                    }
                }
            }
            children[idx].handle_changed.notify_waiters();
        }
        missed_reactivations
    }

    pub(super) fn publish_handle(
        &self,
        id: i32,
        handle: FiberHandle,
    ) -> Option<cordis_core::FiberId> {
        let (notify, dropped_handle, fiber_id) = {
            let mut stored = self.handle.lock();
            let mut state = self.state.lock();
            if state.detached {
                (None, Some(handle), None)
            } else {
                let fid = handle.id();
                let mut to_notify = None;
                if !state.projected
                    && !state.projecting
                    && handle.state() == cordis_core::FiberState::Pending
                {
                    state.status = ActivationStatus::WaitingDependencies;
                    if let Some(waiter) = state.waiter.take() {
                        to_notify = Some((waiter, state.status.to_wire_parts()));
                    }
                }
                let prev = stored.replace(handle);
                (to_notify, prev, Some(fid))
            }
        };
        drop(dropped_handle);
        if let Some((waiter, (tag, proj_id))) = notify {
            waiter(id, tag, proj_id);
        }
        fiber_id
    }

    pub(super) fn settle_restart(&self, id: i32, pending: bool) {
        let notify = {
            let mut state = self.state.lock();
            state.restarting = false;
            if state.status == ActivationStatus::PendingAdmission {
                state.status = if pending {
                    ActivationStatus::WaitingDependencies
                } else {
                    ActivationStatus::Failed
                };
                state
                    .waiter
                    .take()
                    .map(|waiter| (waiter, state.status.to_wire_parts()))
            } else {
                None
            }
        };
        if let Some((waiter, (tag, proj_id))) = notify {
            waiter(id, tag, proj_id);
        }
        self.handle_changed.notify_waiters();
    }

    pub(super) fn settle_admission(
        &self,
        id: i32,
        status: ActivationStatus,
        apply: Option<oneshot::Sender<bool>>,
    ) {
        let _ = self.settle_admission_inner(id, status, apply, None);
    }

    fn settle_activation(
        &self,
        id: i32,
        first: bool,
        status: ActivationStatus,
        apply: oneshot::Sender<bool>,
    ) -> bool {
        self.settle_admission_inner(id, status, Some(apply), Some(first))
    }

    fn settle_admission_inner(
        &self,
        id: i32,
        status: ActivationStatus,
        apply: Option<oneshot::Sender<bool>>,
        activation_first: Option<bool>,
    ) -> bool {
        let (notify, should_notify_reactivation) = {
            let mut state = self.state.lock();
            if activation_first.is_some() {
                state.projecting = false;
                state.projected = true;
            }
            let cancelled = state.detached || state.dispose_waiter.is_some();
            let effective = if cancelled
                && matches!(
                    status,
                    ActivationStatus::InitialAdmitted | ActivationStatus::Reactivated(_)
                ) {
                ActivationStatus::Cancelled
            } else {
                status
            };
            let should_notify = match activation_first {
                Some(first) if !cancelled && state.waiter.is_none() => {
                    if first {
                        state.status == ActivationStatus::WaitingDependencies
                    } else {
                        !state.restarting || state.status != ActivationStatus::PendingAdmission
                    }
                }
                _ => false,
            };
            state.status = effective;
            state.apply = if cancelled { None } else { apply };
            let notify = state
                .waiter
                .take()
                .map(|waiter| (waiter, effective.to_wire_parts()));
            (notify, should_notify)
        };
        if let Some((waiter, (tag, proj_id))) = notify {
            waiter(id, tag, proj_id);
        }
        self.handle_changed.notify_waiters();
        should_notify_reactivation
    }

    pub(super) fn wait(&self, waiter: ChildAdmissionWaiter) -> u64 {
        let mut state = self.state.lock();
        if state.status == ActivationStatus::PendingAdmission {
            state.waiter = Some(waiter);
        }
        state.status.pack_wire()
    }

    pub(super) fn finish(&self, succeeded: bool) -> bool {
        let reply = self.state.lock().apply.take();
        reply.is_some_and(|reply| reply.send(succeeded).is_ok())
    }

    pub(super) async fn ready(&self) -> i32 {
        loop {
            let changed = self.handle_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let handle = {
                let stored = self.handle.lock();
                let state = self.state.lock();
                if state.detached
                    || matches!(
                        state.status,
                        ActivationStatus::Failed | ActivationStatus::Cancelled
                    )
                {
                    return WorkerProjections::encode_fiber_state(cordis_core::FiberState::Failed);
                }
                if state.restarting {
                    None
                } else {
                    stored.clone()
                }
            };
            if let Some(handle) = handle {
                tokio::select! {
                    biased;
                    _ = &mut changed => continue,
                    res = handle.ready() => {
                        return match res {
                            Ok(
                                state @ (cordis_core::FiberState::Pending
                                | cordis_core::FiberState::Active
                                | cordis_core::FiberState::Disposed),
                            ) => WorkerProjections::encode_fiber_state(state),
                            _ => WorkerProjections::encode_fiber_state(
                                cordis_core::FiberState::Failed,
                            ),
                        };
                    }
                }
            }
            changed.await;
        }
    }

    pub(super) fn set_ready_waiter(&self, waiter: extern "C" fn(i32, i32)) {
        self.state.lock().ready_waiters.push(waiter);
    }

    pub(super) fn settle_ready(&self, id: i32, status: i32) {
        let waiters = std::mem::take(&mut self.state.lock().ready_waiters);
        for waiter in waiters {
            waiter(id, status);
        }
    }

    pub(super) fn claim_dispose(&self, waiter: extern "C" fn(i32, i32)) -> bool {
        let reply = {
            let mut state = self.state.lock();
            if state.dispose_waiter.is_some() {
                return false;
            }
            state.dispose_waiter = Some(waiter);
            state.apply.take()
        };
        if let Some(apply) = reply {
            let _ = apply.send(false);
        }
        true
    }

    pub(super) async fn dispose(&self) -> bool {
        loop {
            let changed = self.handle_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let handle = {
                let stored = self.handle.lock();
                let state = self.state.lock();
                if state.detached {
                    return false;
                }
                if matches!(
                    state.status,
                    ActivationStatus::Failed | ActivationStatus::Cancelled
                ) {
                    return true;
                }
                stored.clone()
            };
            if let Some(handle) = handle {
                return handle.dispose().await.is_ok();
            }
            changed.await;
        }
    }

    pub(super) fn settle_disposal(&self, id: i32, status: bool) {
        let waiter = self.state.lock().dispose_waiter.take();
        if let Some(waiter) = waiter {
            waiter(id, i32::from(status));
        }
    }

    pub(super) fn detach_waiter(&self) -> Option<cordis_core::FiberId> {
        let (apply, handle) = {
            let mut stored = self.handle.lock();
            let mut state = self.state.lock();
            state.detached = true;
            state.restarting = false;
            state.projecting = false;
            state.waiter = None;
            state.ready_waiters.clear();
            state.dispose_waiter = None;
            (state.apply.take(), stored.take())
        };
        let fiber_id = handle.as_ref().map(FiberHandle::id);
        drop((apply, handle));
        self.handle_changed.notify_waiters();
        fiber_id
    }
}

#[derive(Clone)]
pub(super) struct ChildExecutor {
    pub(super) table: Weak<WorkerProjections>,
    pub(super) child: Arc<BunChild>,
    pub(super) id: i32,
}

pub(super) struct ChildInstance {
    executor: ChildExecutor,
    projection: Option<Projection>,
}

impl PluginExecutor for ChildExecutor {
    type Config = ();
    type Definition = ();
    type Instance = ChildInstance;
    type Error = io::Error;

    fn prepare(&self, (): ()) -> io::Result<()> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, io::Result<ChildInstance>> {
        Box::pin(async {
            Ok(ChildInstance {
                executor: self.clone(),
                projection: None,
            })
        })
    }
}

impl ForeignInstance for ChildInstance {
    type Error = io::Error;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let executor = &self.executor;
            let claim = executor.child.claim_projection()?;
            let first = claim.is_first();
            let table = executor
                .table
                .upgrade()
                .ok_or_else(|| io::Error::other("Bun child table unavailable"))?;
            let projection = if first {
                table.project_at(executor.id, context)
            } else {
                table.project(context)
            }
            .map_err(io::Error::other)?;
            let status = if first {
                ActivationStatus::InitialAdmitted
            } else {
                let proj_id = NonZeroU32::new(
                    u32::try_from(projection.id())
                        .map_err(|_| io::Error::other("invalid Bun child projection ID"))?,
                )
                .ok_or_else(|| io::Error::other("zero Bun child projection ID"))?;
                ActivationStatus::Reactivated(proj_id)
            };
            self.projection = Some(projection);
            let (finish, result) = oneshot::channel();
            let automatic = claim.commit(executor.id, status, finish);
            let child_uid = u32::try_from(executor.id).ok().and_then(NonZeroU32::new);
            if automatic && !child_uid.is_some_and(|uid| table.notify_child_reactivation(uid)) {
                executor.child.finish(false);
                return Err(io::Error::other("Bun child activation dispatcher stopped"));
            }
            if result.await == Ok(true) {
                Ok(())
            } else {
                Err(io::Error::other("Bun child apply did not complete"))
            }
        })
    }

    fn close(self) -> ExecutorFuture<'static, io::Result<()>> {
        Box::pin(async move {
            if let Some(projection) = self.projection {
                let id = projection.id();
                drop(projection);
                if let Some(table) = self.executor.table.upgrade()
                    && let Ok(raw) = u32::try_from(id)
                    && let Some(uid) = NonZeroU32::new(raw)
                {
                    table.notify_child_retirement(uid);
                }
            }
            Ok(())
        })
    }
}

pub(super) async fn admit(
    parent: ForeignContext,
    executor: Arc<ChildExecutor>,
    identity: cordis_core::__internal::ForeignRegistryIdentity,
    names: Vec<String>,
    realms: Vec<(String, cordis_core::ServiceRealm)>,
) -> io::Result<FiberHandle> {
    let group = parent
        .effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
        .map_err(io::Error::other)?;
    let inject = names.into_iter().fold(InjectSpec::none(), |spec, name| {
        cordis_core::__internal::require_executor_local(
            spec,
            ServiceName::new(name),
            service_contract(),
        )
    });
    let plugin = ForeignPlugin::new(executor.child.name.clone(), executor).with_inject(inject);
    let definition = Plugin::prepare(&plugin, ())?;
    let prepared =
        PreparedPlugin::from_input(plugin, definition).with_foreign_registry_identity(identity);
    parent
        .admit_child(prepared, group, realms)
        .await
        .map_err(io::Error::other)
}
