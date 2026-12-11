//! Runtime-local Event contract and listener storage.

use super::listener::{ErasedAroundListener, ErasedListener, ListenerOptions};
use super::types::{
    DispatchError, Event, EventName, EventOperation, ListenerRegistrationId, ListenerRole, Routing,
};
use crate::context::{Context, ScopeNode};
use crate::gated::PublishStep;
use parking_lot::Mutex;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum T106ProbePoint {
    BeforeRegistration,
    AfterRegistration,
    AfterRemoval,
    #[cfg(feature = "experimental-foreign")]
    BeforeFilteredEmit,
}

#[cfg(test)]
struct T106Probe {
    point: T106ProbePoint,
    event: &'static str,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
pub(super) struct T106ProbeControl {
    entered: tokio::sync::oneshot::Receiver<()>,
    release: Option<std::sync::mpsc::SyncSender<()>>,
    store: Arc<EventStore>,
}

#[cfg(test)]
impl T106ProbeControl {
    pub(super) async fn entered(&mut self) {
        (&mut self.entered)
            .await
            .expect("T106 probe operation ended before reaching its boundary");
    }

    pub(super) fn release(&mut self) {
        self.release
            .take()
            .expect("T106 probe releases once")
            .send(())
            .expect("T106 probe operation ended before release");
    }
}

#[cfg(test)]
impl Drop for T106ProbeControl {
    fn drop(&mut self) {
        *self.store.t106_probe.lock() = None;
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[cfg(test)]
pub(super) fn install_t106_probe(
    store: &Arc<EventStore>,
    point: T106ProbePoint,
    event: &'static str,
) -> T106ProbeControl {
    let (entered, entered_rx) = tokio::sync::oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::sync_channel(0);
    let mut slot = store.t106_probe.lock();
    assert!(slot.is_none(), "T106 probe already installed");
    *slot = Some(Arc::new(T106Probe {
        point,
        event,
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(release_rx),
    }));
    T106ProbeControl {
        entered: entered_rx,
        release: Some(release),
        store: store.clone(),
    }
}

#[cfg(test)]
pub(super) fn reach_t106_probe(store: &EventStore, point: T106ProbePoint, event: &EventName) {
    let probe = {
        let mut installed = store.t106_probe.lock();
        installed
            .as_ref()
            .filter(|probe| probe.point == point && probe.event == event.to_string())
            .cloned()
            .inspect(|_| {
                installed.take();
            })
    };
    let Some(probe) = probe else {
        return;
    };
    if let Some(entered) = probe.entered.lock().take() {
        let _ = entered.send(());
    }
    probe
        .release
        .lock()
        .recv()
        .expect("T106 probe controller dropped before release");
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum EventContract {
    Native {
        args: TypeId,
        output: TypeId,
    },
    #[cfg(feature = "experimental-foreign")]
    Portable {
        args: crate::service::PortableContract,
        output: crate::service::PortableContract,
    },
}

impl EventContract {
    pub(crate) fn of<E: Event>() -> Self {
        Self::Native {
            args: TypeId::of::<E::Args>(),
            output: TypeId::of::<E::Output>(),
        }
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn portable(
        args: crate::service::PortableContract,
        output: crate::service::PortableContract,
    ) -> Self {
        Self::Portable { args, output }
    }
}

#[derive(Clone)]
#[doc(hidden)]
pub enum HookKind {
    Plain {
        role: ListenerRole,
        callback: ErasedListener,
    },
    Around(ErasedAroundListener),
    #[cfg(feature = "experimental-foreign")]
    Dynamic {
        plain: ErasedListener,
        around: ErasedAroundListener,
    },
}

impl HookKind {
    pub(crate) fn role(&self) -> ListenerRole {
        match self {
            Self::Plain { role, .. } => *role,
            Self::Around(_) => ListenerRole::Around,
            #[cfg(feature = "experimental-foreign")]
            Self::Dynamic { .. } => ListenerRole::Dynamic,
        }
    }

    fn supports(&self, operation: EventOperation) -> bool {
        match self {
            Self::Plain { role, .. } => match operation {
                EventOperation::Emit | EventOperation::EmitParallel | EventOperation::Query => {
                    matches!(role, ListenerRole::Observer | ListenerRole::Responder)
                }
                EventOperation::Waterfall => matches!(role, ListenerRole::Mapper),
            },
            Self::Around(_) => matches!(operation, EventOperation::Waterfall),
            #[cfg(feature = "experimental-foreign")]
            Self::Dynamic { .. } => true,
        }
    }
}

pub(crate) struct Hook {
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable_generation: Option<crate::fiber::GenerationId>,
    pub(crate) id: ListenerRegistrationId,
    prepend: bool,
    global: bool,
    pub(crate) scope: Option<Arc<ScopeNode>>,
    once: bool,
    options: ListenerOptions,
    pub(crate) kind: HookKind,
}

impl Hook {
    pub(crate) fn new(
        ctx: &Context,
        kind: HookKind,
        options: ListenerOptions,
        id: ListenerRegistrationId,
    ) -> Self {
        Self {
            #[cfg(feature = "experimental-foreign")]
            portable_generation: None,
            id,
            prepend: options.is_prepend(),
            global: options.is_global(),
            scope: ctx.scope.clone(),
            once: options.is_once(),
            options,
            kind,
        }
    }

    fn snap(&self) -> HookSnap {
        HookSnap {
            #[cfg(feature = "experimental-foreign")]
            portable_generation: self.portable_generation.clone(),
            id: self.id.clone(),
            scope: self.scope.clone(),
            options: self.options,
            kind: self.kind.clone(),
        }
    }
}

pub(crate) struct HookSnap {
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable_generation: Option<crate::fiber::GenerationId>,
    pub(crate) id: ListenerRegistrationId,
    pub(crate) scope: Option<Arc<ScopeNode>>,
    pub(crate) options: ListenerOptions,
    pub(crate) kind: HookKind,
}

#[derive(Default)]
struct EventHooks {
    #[cfg(feature = "experimental-foreign")]
    epoch: u32,
    order: Vec<ListenerRegistrationId>,
    entries: HashMap<ListenerRegistrationId, Hook>,
}

impl EventHooks {
    fn add(&mut self, hook: Hook) {
        self.compact_if_sparse();
        let id = hook.id.clone();
        let prepend = hook.prepend;
        let replaced = self.entries.insert(id.clone(), hook);
        debug_assert!(replaced.is_none(), "listener identities are fresh");
        if prepend {
            self.order.insert(0, id);
        } else {
            self.order.push(id);
        }
    }

    fn remove(&mut self, id: &ListenerRegistrationId) -> Option<Hook> {
        self.entries.remove(id)
    }

    fn get(&self, id: &ListenerRegistrationId) -> Option<&Hook> {
        self.entries.get(id)
    }

    fn iter(&self) -> impl Iterator<Item = &Hook> {
        self.order.iter().filter_map(|id| self.entries.get(id))
    }

    fn compact_if_sparse(&mut self) {
        debug_assert!(self.order.len() >= self.entries.len());
        let stale = self.order.len() - self.entries.len();
        if stale < 32 || stale < self.entries.len() {
            return;
        }
        let entries = &self.entries;
        self.order.retain(|id| entries.contains_key(id));
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Default)]
struct EventState {
    #[cfg(feature = "experimental-foreign")]
    next_epoch: u32,
    contracts: HashMap<EventName, EventContract>,
    hooks: HashMap<EventName, EventHooks>,
}

#[derive(Default)]
pub(crate) struct EventStore {
    state: Mutex<EventState>,
    #[cfg(test)]
    t106_probe: Mutex<Option<Arc<T106Probe>>>,
}

impl EventStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn bind_locked(
        state: &mut EventState,
        name: &EventName,
        contract: &EventContract,
    ) -> Result<(), ()> {
        match state.contracts.get(name) {
            Some(bound) if bound != contract => Err(()),
            Some(_) => Ok(()),
            None => {
                state.contracts.insert(name.clone(), contract.clone());
                Ok(())
            }
        }
    }

    fn add_reserved(
        &self,
        name: &EventName,
        contract: &EventContract,
        hook: &mut Option<Hook>,
    ) -> Result<(), crate::gated::PublishRefused> {
        let mut state = self.state.lock();
        Self::bind_locked(&mut state, name, contract).map_err(|()| crate::gated::PublishRefused)?;
        let hook = hook.take().expect("HookPublish runs at most once");
        #[cfg(feature = "experimental-foreign")]
        if !state.hooks.contains_key(name) {
            state.next_epoch = state
                .next_epoch
                .checked_add(1)
                .expect("event list epochs exhausted");
            let epoch = state.next_epoch;
            state.hooks.insert(
                name.clone(),
                EventHooks {
                    epoch,
                    ..EventHooks::default()
                },
            );
        }
        state.hooks.entry(name.clone()).or_default().add(hook);
        Ok(())
    }

    pub(crate) fn remove(&self, name: &EventName, id: &ListenerRegistrationId) -> bool {
        let removed = {
            let mut state = self.state.lock();
            let Some(list) = state.hooks.get_mut(name) else {
                return false;
            };
            let Some(removed) = list.remove(id) else {
                return false;
            };
            if list.is_empty() {
                state.hooks.remove(name);
                if name.is_transient() {
                    state.contracts.remove(name);
                }
            }
            removed
        };
        // The test probe runs only after the store lock is released. It can
        // therefore overlap lifecycle cleanup without introducing a lock edge.
        #[cfg(test)]
        reach_t106_probe(self, T106ProbePoint::AfterRemoval, name);
        drop(removed);
        true
    }

    pub(crate) fn claim(&self, name: &EventName, id: &ListenerRegistrationId) -> (bool, bool) {
        let claimed = {
            let mut state = self.state.lock();
            let Some(list) = state.hooks.get_mut(name) else {
                return (false, false);
            };
            let Some(hook) = list.get(id) else {
                return (false, false);
            };
            if !hook.once {
                return (true, false);
            }
            let claimed = list
                .remove(id)
                .expect("the claimed listener remains indexed under the store lock");
            if list.is_empty() {
                state.hooks.remove(name);
                if name.is_transient() {
                    state.contracts.remove(name);
                }
            }
            Some(claimed)
        };
        drop(claimed);
        (true, true)
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn emit_candidate(
        &self,
        name: &EventName,
        contract: &EventContract,
        epoch: Option<u32>,
        index: usize,
    ) -> Option<(u32, usize, ListenerRegistrationId)> {
        let state = self.state.lock();
        let list = state.hooks.get(name)?;
        if epoch.is_some_and(|epoch| epoch != list.epoch)
            || state.contracts.get(name) != Some(contract)
        {
            return None;
        }
        let hook = list.iter().nth(index)?;
        Some((list.epoch, list.entries.len(), hook.id.clone()))
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn contains_listener(
        &self,
        name: &EventName,
        contract: &EventContract,
        id: &ListenerRegistrationId,
    ) -> bool {
        let state = self.state.lock();
        state.contracts.get(name) == Some(contract)
            && state
                .hooks
                .get(name)
                .is_some_and(|list| list.get(id).is_some())
    }

    pub(crate) fn preflight(
        &self,
        name: &EventName,
        contract: &EventContract,
        routing: &Routing,
        operation: EventOperation,
        selection: Option<&[ListenerRegistrationId]>,
    ) -> Result<Vec<HookSnap>, DispatchError> {
        let mut state = self.state.lock();
        if !name.is_transient() || state.hooks.contains_key(name) {
            Self::bind_locked(&mut state, name, contract).map_err(|()| name.dispatch_mismatch())?;
        }
        let Some(list) = state.hooks.get_mut(name) else {
            return Ok(Vec::new());
        };
        list.compact_if_sparse();

        let eligible = |hook: &Hook| match routing {
            Routing::Unscoped => true,
            Routing::Scoped(scope) => {
                hook.global
                    || match (&hook.scope, &scope.layer) {
                        (None, _) => true,
                        (Some(_), None) => false,
                        (Some(registration), Some(dispatch)) => dispatch.reaches(registration),
                    }
            }
        };
        let eligible_hooks = || {
            selection
                .into_iter()
                .flatten()
                .filter_map(|id| list.get(id))
                .chain(
                    selection
                        .is_none()
                        .then(|| list.iter())
                        .into_iter()
                        .flatten(),
                )
                .filter(|hook| eligible(hook))
        };
        if let Some(role) = eligible_hooks()
            .find(|hook| !hook.kind.supports(operation))
            .map(|hook| hook.kind.role())
        {
            return Err(DispatchError::IncompatibleRole { operation, role });
        }
        Ok(eligible_hooks().map(Hook::snap).collect())
    }
}

pub(crate) struct HookPublish {
    pub(crate) store: Arc<EventStore>,
    pub(crate) event: EventName,
    pub(crate) contract: EventContract,
    pub(crate) hook: Option<Hook>,
}

impl PublishStep for HookPublish {
    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        // Leave a refused callback with the caller, which drops it after
        // releasing the generation gate and cleanup journal.
        self.store
            .add_reserved(&self.event, &self.contract, &mut self.hook)
    }
}

#[cfg(all(test, feature = "experimental-foreign"))]
mod transient_contract_tests {
    use super::*;
    use std::convert::Infallible;

    struct TransientEvent;

    impl Event for TransientEvent {
        const NAME: &'static str = "transient-test";
        const TRANSIENT_NAMED_CONTRACT: bool = true;
        type Args = ();
        type Output = ();
    }

    #[tokio::test]
    async fn transient_contracts_follow_live_listener_lists() {
        let root = Context::new();
        let generation = root.fiber().capture_generation().unwrap();
        let event = "transient-test/unique";
        let emit =
            || root.emit_named_in_generation::<TransientEvent>(event.into(), (), None, &generation);
        let register = |options| {
            root.on_dynamic_named_in_generation::<TransientEvent, _, _, _, _, _, _>(
                event.into(),
                |_, ()| async { Ok::<_, Infallible>(None) },
                |_, (), _| async { Ok::<_, Infallible>(()) },
                options,
                &generation,
            )
            .unwrap()
        };
        let name = EventName::foreign::<TransientEvent>(event.into());
        let is_bound = || root.root.events.state.lock().contracts.contains_key(&name);

        emit().await.unwrap().unwrap();
        assert!(!is_bound());
        let first = register(ListenerOptions::default());
        let last = register(ListenerOptions::default().once());
        assert!(is_bound());
        assert!(first.remove());
        assert!(is_bound());
        emit().await.unwrap().unwrap();
        assert!(!last.remove());
        assert!(!is_bound());
        assert!(register(ListenerOptions::default()).remove());
        assert!(!is_bound());
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Bound;
    struct Conflict;

    impl Event for Bound {
        const NAME: &'static str = "event-refused-callback-drop";
        type Args = ();
        type Output = ();
    }

    impl Event for Conflict {
        const NAME: &'static str = Bound::NAME;
        type Args = u32;
        type Output = ();
    }

    struct DropProbe(Arc<crate::fiber::Fiber>, Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.1.store(
                self.0.service_mutation_gate.try_lock().is_some()
                    && self.0.disposables.try_lock().is_some(),
                Ordering::Relaxed,
            );
        }
    }

    #[test]
    fn contract_refusal_drops_callback_outside_lifecycle_locks() {
        let root = Context::new();
        let _listener = root
            .on::<Bound, _>(crate::event::observer_sync(|_, ()| {
                Ok::<_, std::convert::Infallible>(())
            }))
            .unwrap();
        let dropped_unlocked = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(root.fiber().clone(), dropped_unlocked.clone());
        let result = root.on::<Conflict, _>(crate::event::observer_sync(move |_, _: u32| {
            let _ = &probe;
            Ok::<_, std::convert::Infallible>(())
        }));
        assert!(matches!(
            result,
            Err(super::super::types::ListenerRegistrationError::EventContractMismatch { .. })
        ));
        assert!(dropped_unlocked.load(Ordering::Relaxed));
    }
}
