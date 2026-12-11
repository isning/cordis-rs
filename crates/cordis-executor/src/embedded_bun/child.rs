use super::projections::WorkerProjections;
use super::{Projection, service_contract};
use crate::{ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor};
use cordis_core::effect_group::EffectGroupStrategy;
use cordis_core::service::ServiceName;
use cordis_core::{FiberHandle, InjectSpec, Plugin, PreparedPlugin};
use parking_lot::Mutex;
use std::io;
use std::sync::{Arc, Weak};
use tokio::sync::{Notify, oneshot};

pub(super) struct BunChild {
    pub(super) name: String,
    pub(super) root: u32,
    pub(super) handle: Mutex<Option<FiberHandle>>,
    state: Mutex<Activation>,
    pub(super) handle_changed: Notify,
}

struct Activation {
    detached: bool,
    projected: bool,
    restarting: bool,
    status: i32,
    waiter: Option<extern "C" fn(i32, i32)>,
    apply: Option<oneshot::Sender<bool>>,
    ready_waiter: Option<extern "C" fn(i32, i32)>,
    dispose_waiter: Option<extern "C" fn(i32, i32)>,
}

impl Activation {
    fn can_replace(&self) -> bool {
        !self.detached && !self.restarting && self.dispose_waiter.is_none() && self.apply.is_none()
    }

    fn begin_transition(&mut self) {
        self.restarting = true;
        self.status = 0;
    }
}

impl BunChild {
    pub(super) fn new(name: String, root: u32) -> Self {
        Self {
            name,
            root,
            handle: Mutex::new(None),
            state: Mutex::new(Activation {
                detached: false,
                projected: false,
                restarting: false,
                status: 0,
                waiter: None,
                apply: None,
                ready_waiter: None,
                dispose_waiter: None,
            }),
            handle_changed: Notify::new(),
        }
    }

    fn claim_projection(&self) -> io::Result<(bool, bool)> {
        let mut state = self.state.lock();
        if state.detached || state.dispose_waiter.is_some() {
            return Err(io::Error::other("Bun child activation cancelled"));
        }
        if state.apply.is_some() {
            return Err(io::Error::other("Bun child already has an unsettled apply"));
        }
        let first = !state.projected;
        let automatic = if first {
            state.status == 4
        } else {
            !state.restarting || state.status != 0
        };
        state.projected = true;
        Ok((first, automatic))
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

    pub(super) fn reserve_replacements(children: &[Arc<Self>]) -> Option<Vec<FiberHandle>> {
        let handles: Vec<_> = children
            .iter()
            .map(|child| child.handle.lock().clone())
            .collect::<Option<_>>()?;
        let mut states: Vec<_> = children.iter().map(|child| child.state.lock()).collect();
        if states.iter().zip(&handles).any(|(state, handle)| {
            !state.can_replace()
                || !matches!(
                    handle.state(),
                    cordis_core::FiberState::Active | cordis_core::FiberState::Pending
                )
        }) {
            return None;
        }
        for state in &mut states {
            state.begin_transition();
        }
        Some(handles)
    }

    pub(super) fn publish_handle(&self, id: i32, handle: FiberHandle) {
        let mut stored = self.handle.lock();
        let mut state = self.state.lock();
        if !state.projected && handle.state() == cordis_core::FiberState::Pending {
            state.status = 4;
            if let Some(waiter) = state.waiter.take() {
                waiter(id, state.status);
            }
        }
        *stored = Some(handle);
    }

    pub(super) fn settle_restart(&self, id: i32, pending: bool) {
        let mut state = self.state.lock();
        state.restarting = false;
        if state.status == 0 {
            state.status = if pending { 4 } else { 2 };
            if let Some(waiter) = state.waiter.take() {
                waiter(id, state.status);
            }
        }
        drop(state);
        self.handle_changed.notify_waiters();
    }

    pub(super) fn settle_admission(
        &self,
        id: i32,
        status: i32,
        apply: Option<oneshot::Sender<bool>>,
    ) {
        let mut state = self.state.lock();
        let cancelled = state.detached || state.dispose_waiter.is_some();
        let status = if cancelled && (status == 1 || status < 0) {
            3
        } else {
            status
        };
        state.status = status;
        state.apply = if cancelled { None } else { apply };
        if let Some(waiter) = state.waiter.take() {
            waiter(id, status);
        }
    }

    pub(super) fn wait(&self, waiter: extern "C" fn(i32, i32)) -> i32 {
        let mut state = self.state.lock();
        if state.status == 0 {
            state.waiter = Some(waiter);
        }
        state.status
    }

    pub(super) fn finish(&self, succeeded: bool) -> bool {
        self.state
            .lock()
            .apply
            .take()
            .is_some_and(|reply| reply.send(succeeded).is_ok())
    }

    pub(super) async fn ready(&self) -> i32 {
        loop {
            let changed = self.handle_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.state.lock().restarting {
                changed.await;
                continue;
            }
            let handle = self.handle.lock().clone();
            if let Some(handle) = handle {
                return match handle.ready().await {
                    Ok(cordis_core::FiberState::Pending) => 0,
                    Ok(cordis_core::FiberState::Active) => 2,
                    Ok(cordis_core::FiberState::Disposed) => 4,
                    _ => 3,
                };
            }
            if matches!(self.state.lock().status, 2 | 3) {
                return 3;
            }
            changed.await;
        }
    }

    pub(super) fn set_ready_waiter(&self, waiter: extern "C" fn(i32, i32)) {
        self.state.lock().ready_waiter = Some(waiter);
    }

    pub(super) fn settle_ready(&self, id: i32, status: i32) {
        if let Some(waiter) = self.state.lock().ready_waiter.take() {
            waiter(id, status);
        }
    }

    pub(super) fn claim_dispose(&self, waiter: extern "C" fn(i32, i32)) -> bool {
        let mut state = self.state.lock();
        if state.dispose_waiter.is_some() {
            return false;
        }
        state.dispose_waiter = Some(waiter);
        if let Some(apply) = state.apply.take() {
            let _ = apply.send(false);
        }
        true
    }

    pub(super) async fn dispose(&self) -> bool {
        loop {
            let changed = self.handle_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let handle = self.handle.lock().clone();
            if let Some(handle) = handle {
                return handle.dispose().await.is_ok();
            }
            if self.state.lock().status == 2 {
                return true;
            }
            changed.await;
        }
    }

    pub(super) fn settle_disposal(&self, id: i32, status: bool) {
        if let Some(waiter) = self.state.lock().dispose_waiter.take() {
            waiter(id, i32::from(status));
        }
    }

    pub(super) fn detach_waiter(&self) {
        let mut state = self.state.lock();
        state.detached = true;
        state.waiter = None;
        state.apply = None;
        state.ready_waiter = None;
        state.dispose_waiter = None;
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
            let (first, automatic) = executor.child.claim_projection()?;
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
            let status = if first { 1 } else { -projection.id() };
            self.projection = Some(projection);
            let (finish, result) = oneshot::channel();
            executor
                .child
                .settle_admission(executor.id, status, Some(finish));
            if automatic && !table.notify_child_reactivation(executor.id) {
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
                if let Some(table) = self.executor.table.upgrade() {
                    table.notify_child_retirement(id);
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
