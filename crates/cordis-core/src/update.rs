//! Typed same-Fiber update control.
//!
//! `Context::on_update` registers generation-owned Mapper/Around policy
//! occurrences. The framework alone invokes the scoped precommit chain for a
//! `FiberHandle::update`: matching layers may transform, veto, or fail the
//! request-local `PreparedChange`, and the private tail only records provisional
//! acceptance. Lifecycle admission and commit happen afterward.
//!
//! Registration reuses Event listener adapters, options, occurrence identities,
//! and the gated publication seam, but update control is not Event dispatch. In
//! particular, update-policy registrations and invocations are not
//! `RuntimeObservation::ListenerRegistration` / `DispatchCompleted` records;
//! ADRs 0034 and 0035 keep precommit policy separate from postcommit Runtime
//! observation.
use crate::Plugin;
use crate::context::{Context, ContextAxes, Root, ScopeNode};
use crate::events::{
    AroundAdapter, InvocationFailure, ListenerOptions, ListenerRegistration,
    ListenerRegistrationError, ListenerRegistrationId, MapperAdapter,
    fresh_listener_registration_id, normalize_returned,
};
use crate::plugin::PreparedChange;
use futures::FutureExt;
use parking_lot::Mutex;
use std::{
    any::TypeId,
    collections::{BTreeMap, HashMap},
    error::Error,
    future::Future,
    marker::PhantomData,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::Arc,
    task::Poll,
};

type NextReply = Result<PreparedChange, InvocationFailure>;
type NextRequest = (PreparedChange, tokio::sync::oneshot::Sender<NextReply>);
type ControlFuture = Pin<Box<dyn Future<Output = NextReply> + Send>>;
type ControlNext = tokio::sync::oneshot::Sender<NextRequest>;
type MapperFn = Arc<dyn Fn(&Arc<Root>, PreparedChange) -> ControlFuture + Send + Sync>;
type AroundFn = Arc<dyn Fn(&Arc<Root>, PreparedChange, ControlNext) -> ControlFuture + Send + Sync>;

#[derive(Clone)]
pub enum UpdateKind {
    Mapper(MapperFn),
    Around(AroundFn),
}
struct UpdateHook {
    id: ListenerRegistrationId,
    prepend: bool,
    global: bool,
    scope: Option<Arc<ScopeNode>>,
    once: bool,
    once_disposable: Option<Arc<crate::effect::OnceDisposableSlot>>,
    kind: UpdateKind,
}
#[derive(Clone)]
struct UpdateSnap {
    id: ListenerRegistrationId,
    kind: UpdateKind,
}
#[derive(Default)]
struct UpdateHookTable {
    ordered: BTreeMap<i64, UpdateHook>,
    by_id: HashMap<ListenerRegistrationId, i64>,
    next_head: i64,
    next_tail: i64,
}
impl UpdateHookTable {
    fn insert(&mut self, hook: UpdateHook) {
        let seq = if hook.prepend {
            self.next_head = self
                .next_head
                .checked_sub(1)
                .expect("UpdateStore prepend sequence overflow");
            self.next_head
        } else {
            let seq = self.next_tail;
            self.next_tail = self
                .next_tail
                .checked_add(1)
                .expect("UpdateStore append sequence overflow");
            seq
        };
        let previous = self.by_id.insert(hook.id.clone(), seq);
        debug_assert!(
            previous.is_none(),
            "ListenerRegistrationId inserted twice into UpdateHookTable"
        );
        self.ordered.insert(seq, hook);
    }

    fn remove(&mut self, id: &ListenerRegistrationId) -> Option<UpdateHook> {
        let seq = self.by_id.remove(id)?;
        self.ordered.remove(&seq)
    }

    fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }
}
#[derive(Default)]
struct UpdateState {
    hooks: HashMap<TypeId, UpdateHookTable>,
}
#[derive(Default)]
pub(crate) struct UpdateStore {
    state: Mutex<UpdateState>,
}
impl UpdateStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn add(&self, contract: TypeId, hook: UpdateHook) {
        let mut state = self.state.lock();
        state.hooks.entry(contract).or_default().insert(hook);
    }

    fn remove(&self, contract: TypeId, id: &ListenerRegistrationId) -> bool {
        let removed = {
            let mut state = self.state.lock();
            let Some(table) = state.hooks.get_mut(&contract) else {
                return false;
            };
            let Some(removed) = table.remove(id) else {
                return false;
            };
            if table.is_empty() {
                state.hooks.remove(&contract);
            }
            removed
        };
        drop(removed);
        true
    }

    fn claim(&self, contract: TypeId, id: &ListenerRegistrationId) -> bool {
        let claimed = {
            let mut state = self.state.lock();
            let Some(table) = state.hooks.get_mut(&contract) else {
                return false;
            };
            let Some(&seq) = table.by_id.get(id) else {
                return false;
            };
            if !table.ordered[&seq].once {
                return true;
            }
            let claimed = table.remove(id).expect("indexed UpdateHook exists");
            if table.is_empty() {
                state.hooks.remove(&contract);
            }
            Some(claimed)
        };
        if let Some(hook) = &claimed
            && let Some(slot) = &hook.once_disposable
        {
            slot.reclaim();
        }
        drop(claimed);
        true
    }

    fn snapshot(&self, contract: TypeId, target: &Option<Arc<ScopeNode>>) -> Arc<[UpdateSnap]> {
        let state = self.state.lock();
        let Some(table) = state.hooks.get(&contract) else {
            return Arc::from([]);
        };
        table
            .ordered
            .values()
            .filter(|hook| {
                hook.global
                    || match (&hook.scope, target) {
                        (None, _) => true,
                        (Some(_), None) => false,
                        (Some(registration), Some(dispatch)) => dispatch.reaches(registration),
                    }
            })
            .map(|hook| UpdateSnap {
                id: hook.id.clone(),
                kind: hook.kind.clone(),
            })
            .collect::<Vec<_>>()
            .into()
    }

    pub(crate) async fn control(
        self: &Arc<Self>,
        root: &Arc<Root>,
        contract: TypeId,
        target: Option<Arc<ScopeNode>>,
        mut change: PreparedChange,
    ) -> Result<Option<PreparedChange>, InvocationFailure> {
        let hooks = self.snapshot(contract, &target);
        let mut index = 0usize;
        let mut reached = false;
        let mut suspended: Vec<SuspendedAround> = Vec::new();

        let mut outcome: NextReply = 'forward: {
            while index < hooks.len() {
                let id = hooks[index].id.clone();
                let kind = hooks[index].kind.clone();
                index += 1;
                if !self.claim(contract, &id) {
                    continue;
                }
                match kind {
                    UpdateKind::Mapper(callback) => {
                        match invoke_mapper(callback, root, change)
                            .await
                            .map_err(|failure| failure.correlate(id))
                        {
                            Ok(next_change) => change = next_change,
                            Err(failure) => break 'forward Err(failure),
                        }
                    }
                    UpdateKind::Around(callback) => {
                        let (next_tx, next_rx) = tokio::sync::oneshot::channel();
                        let around_future = spawn_around(callback, root.clone(), change, next_tx);
                        match drive_around_until_next(around_future, next_rx).await {
                            AroundPhase::Yielded {
                                future,
                                next_change,
                                reply_tx,
                            } => {
                                suspended.push(SuspendedAround {
                                    id,
                                    future,
                                    reply_tx,
                                });
                                change = next_change;
                            }
                            AroundPhase::Finished(result) => {
                                break 'forward result.map_err(|failure| failure.correlate(id));
                            }
                        }
                    }
                }
            }
            reached = true;
            Ok(change)
        };

        while let Some(frame) = suspended.pop() {
            let _ = frame.reply_tx.send(outcome);
            outcome = frame
                .future
                .await
                .map_err(|failure| failure.correlate(frame.id));
        }

        let output = outcome?;
        Ok(reached.then_some(output))
    }
}

struct SuspendedAround {
    id: ListenerRegistrationId,
    future: ControlFuture,
    reply_tx: tokio::sync::oneshot::Sender<NextReply>,
}

enum AroundPhase {
    Yielded {
        future: ControlFuture,
        next_change: PreparedChange,
        reply_tx: tokio::sync::oneshot::Sender<NextReply>,
    },
    Finished(NextReply),
}

async fn invoke_mapper(callback: MapperFn, root: &Arc<Root>, change: PreparedChange) -> NextReply {
    AssertUnwindSafe(async move { callback(root, change).await })
        .catch_unwind()
        .await
        .map_err(|panic| InvocationFailure::panic(crate::events::panic_message(panic)))?
}

fn spawn_around(
    callback: AroundFn,
    root: Arc<Root>,
    change: PreparedChange,
    next: ControlNext,
) -> ControlFuture {
    Box::pin(async move {
        AssertUnwindSafe(async move { callback(&root, change, next).await })
            .catch_unwind()
            .await
            .map_err(|panic| InvocationFailure::panic(crate::events::panic_message(panic)))?
    })
}

async fn drive_around_until_next(
    future: ControlFuture,
    next_rx: tokio::sync::oneshot::Receiver<NextRequest>,
) -> AroundPhase {
    let mut future = Some(future);
    let mut next_rx = Some(next_rx);
    std::future::poll_fn(move |cx| {
        let fut = future
            .as_mut()
            .expect("around future polled after completion");
        if let Poll::Ready(result) = fut.as_mut().poll(cx) {
            future.take();
            return Poll::Ready(AroundPhase::Finished(result));
        }
        if let Some(rx) = next_rx.as_mut()
            && let Poll::Ready(res) = Pin::new(rx).poll(cx)
        {
            next_rx = None;
            if let Ok((next_change, reply_tx)) = res {
                let fut = future
                    .take()
                    .expect("around future present until completion");
                return Poll::Ready(AroundPhase::Yielded {
                    future: fut,
                    next_change,
                    reply_tx,
                });
            }
        }
        Poll::Pending
    })
    .await
}

fn take_input<P: Plugin>(change: PreparedChange) -> P::Input {
    let (contract, input) = change.into_parts();
    debug_assert_eq!(contract, TypeId::of::<P>());
    *input
        .downcast::<P::Input>()
        .expect("PreparedChange seals one Plugin contract with its Input type")
}

fn reseal<P: Plugin>(input: P::Input) -> PreparedChange {
    PreparedChange::from_input::<P>(input)
}

/// Consuming continuation handed to typed update Around policy.
pub struct UpdateNext<P: Plugin> {
    inner: ControlNext,
    _plugin: PhantomData<fn(P) -> P>,
}

impl<P: Plugin> UpdateNext<P> {
    fn new(inner: ControlNext) -> Self {
        Self {
            inner,
            _plugin: PhantomData,
        }
    }

    /// Invoke the remaining precommit update-control chain exactly once.
    pub async fn call(self, input: P::Input) -> Result<P::Input, InvocationFailure> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if self.inner.send((reseal::<P>(input), reply_tx)).is_err() {
            return Err(InvocationFailure::panic(
                "UpdateNext::call invoked after update control finished".to_owned(),
            ));
        }
        let Ok(reply) = reply_rx.await else {
            return Err(InvocationFailure::panic(
                "UpdateNext::call cancelled before reply".to_owned(),
            ));
        };
        let change = reply?;
        Ok(take_input::<P>(change))
    }
}

mod sealed {
    use super::{ContextAxes, UpdateKind};
    use crate::Plugin;
    pub trait UpdateListenerImpl<P: Plugin>: Send + Sync + 'static {
        fn into_update_kind(self, registration: ContextAxes) -> UpdateKind;
    }
}

/// Sealed, methodless typed update-policy capability.
pub trait UpdateListener<P: Plugin>: sealed::UpdateListenerImpl<P> {}
impl<P: Plugin, T> UpdateListener<P> for T where T: sealed::UpdateListenerImpl<P> {}

impl<P, C, Fut, Err> sealed::UpdateListenerImpl<P> for MapperAdapter<C, true, P>
where
    P: Plugin,
    C: Fn(Context, P::Input) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<P::Input, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn into_update_kind(self, registration: ContextAxes) -> UpdateKind {
        let callback = self.0;
        UpdateKind::Mapper(Arc::new(move |root, change| {
            let future = callback(registration.bind(root), take_input::<P>(change));
            Box::pin(async move { future.await.map(reseal::<P>).map_err(normalize_returned) })
        }))
    }
}

impl<P, C, Err> sealed::UpdateListenerImpl<P> for MapperAdapter<C, false, P>
where
    P: Plugin,
    C: Fn(Context, P::Input) -> Result<P::Input, Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn into_update_kind(self, registration: ContextAxes) -> UpdateKind {
        let callback = self.0;
        UpdateKind::Mapper(Arc::new(move |root, change| {
            let result = callback(registration.bind(root), take_input::<P>(change))
                .map(reseal::<P>)
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        }))
    }
}

impl<P, C, Fut, Err> sealed::UpdateListenerImpl<P> for AroundAdapter<C, P>
where
    P: Plugin,
    C: Fn(Context, P::Input, UpdateNext<P>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<P::Input, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn into_update_kind(self, registration: ContextAxes) -> UpdateKind {
        let callback = self.0;
        UpdateKind::Around(Arc::new(move |root, change, next| {
            let future = callback(
                registration.bind(root),
                take_input::<P>(change),
                UpdateNext::new(next),
            );
            Box::pin(async move { future.await.map(reseal::<P>).map_err(normalize_returned) })
        }))
    }
}

struct UpdatePublish {
    store: Arc<UpdateStore>,
    contract: TypeId,
    hook: Option<UpdateHook>,
}

impl crate::gated::PublishStep for UpdatePublish {
    type Output = ();
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        self.store.add(
            self.contract,
            self.hook.take().expect("UpdatePublish runs once"),
        );
        Ok(())
    }
}

fn cleanup(
    store: Arc<UpdateStore>,
    contract: TypeId,
    id: ListenerRegistrationId,
) -> crate::effect::Cleanup {
    crate::effect::sync_cleanup(move || {
        store.remove(contract, &id);
    })
}

impl Context {
    /// Register typed precommit update policy. Update control has no public dispatch operation.
    pub fn on_update<P, L>(
        &self,
        listener: L,
        options: ListenerOptions,
    ) -> Result<ListenerRegistration, ListenerRegistrationError>
    where
        P: Plugin,
        L: UpdateListener<P>,
    {
        let store = self.root.updates.clone();
        let contract = TypeId::of::<P>();
        let id = fresh_listener_registration_id();
        let once_disposable = options
            .is_once()
            .then(|| Arc::new(crate::effect::OnceDisposableSlot::default()));
        let hook = UpdateHook {
            id: id.clone(),
            prepend: options.is_prepend(),
            global: options.is_global(),
            scope: self.scope.clone(),
            once: options.is_once(),
            once_disposable: once_disposable.clone(),
            kind: sealed::UpdateListenerImpl::into_update_kind(listener, self.axes()),
        };
        let fiber = self.fiber().clone();
        let mut publish = UpdatePublish {
            store: store.clone(),
            contract,
            hook: Some(hook),
        };
        let (token, ()) = crate::gated::push_gated(
            &fiber,
            cleanup(store.clone(), contract, id.clone()),
            &mut publish,
        )
        .map_err(|_| ListenerRegistrationError::InactiveContext)?;
        if let Some(slot) = once_disposable {
            slot.arm(&fiber, token);
        }
        let remove_store = store.clone();
        Ok(ListenerRegistration {
            remove: Arc::new(move |registration| remove_store.remove(contract, registration)),
            id,
            cleanup: token,
            owner: Arc::downgrade(&fiber),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{around, mapper_sync};
    use crate::test_harness::{self as harness, cordis_test};
    use crate::{Plugin, PreparedChange, PreparedPlugin};
    use parking_lot::Mutex;
    use std::convert::Infallible;

    struct CounterPlugin(Arc<Mutex<Vec<u64>>>);

    impl Plugin for CounterPlugin {
        type Config = u64;
        type Input = u64;
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, config: u64) -> Result<u64, Infallible> {
            Ok(config)
        }

        async fn apply(&self, _ctx: Context, input: &u64) -> Result<(), Infallible> {
            self.0.lock().push(*input);
            Ok(())
        }
    }

    struct UpdateOrderCase {
        name: &'static str,
        remove_middle: bool,
        expected_trace: &'static [&'static str],
        expected_applied: u64,
    }

    const UPDATE_ORDER_CASES: &[UpdateOrderCase] = &[
        UpdateOrderCase {
            name: "prepend_then_append_then_around_all_active",
            remove_middle: false,
            expected_trace: &["prepend", "middle-in", "tail", "middle-out"],
            expected_applied: 121,
        },
        UpdateOrderCase {
            name: "middle_unregistered_in_o_log_u_leaves_neighbors_ordered",
            remove_middle: true,
            expected_trace: &["prepend", "tail"],
            expected_applied: 21,
        },
    ];

    cordis_test! {
        async fn update_store_prepend_middle_remove_and_once_table_holds() {
            let mut failures = Vec::new();
            for case in UPDATE_ORDER_CASES {
                let root = Context::new();
                let applied = Arc::new(Mutex::new(Vec::new()));
                let trace = Arc::new(Mutex::new(Vec::<&'static str>::new()));
                let handle = root
                    .spawn(PreparedPlugin::from_input(CounterPlugin(applied.clone()), 0))
                    .await
                    .unwrap();

                let t_mid = trace.clone();
                let mid_reg = root
                    .on_update::<CounterPlugin, _>(
                        around(move |_ctx, val, next: UpdateNext<CounterPlugin>| {
                            let t_mid = t_mid.clone();
                            async move {
                                t_mid.lock().push("middle-in");
                                let inner = next.call(val + 100).await?;
                                t_mid.lock().push("middle-out");
                                Ok::<_, InvocationFailure>(inner)
                            }
                        }),
                        ListenerOptions::default(),
                    )
                    .unwrap();

                let t_tail = trace.clone();
                let _tail_reg = root
                    .on_update::<CounterPlugin, _>(
                        mapper_sync(move |_ctx, val| {
                            t_tail.lock().push("tail");
                            Ok::<_, Infallible>(val + 20)
                        }),
                        ListenerOptions::default().once(),
                    )
                    .unwrap();

                let t_pre = trace.clone();
                let _pre_reg = root
                    .on_update::<CounterPlugin, _>(
                        mapper_sync(move |_ctx, val| {
                            t_pre.lock().push("prepend");
                            Ok::<_, Infallible>(val + 1)
                        }),
                        ListenerOptions::default().prepend(),
                    )
                    .unwrap();

                if case.remove_middle {
                    assert!(mid_reg.remove());
                }

                handle
                    .update(PreparedChange::from_input::<CounterPlugin>(0))
                    .await
                    .unwrap();

                let got_trace = trace.lock().clone();
                let got_val = *applied.lock().last().unwrap();
                if got_trace != case.expected_trace || got_val != case.expected_applied {
                    failures.push(format!(
                        "case `{}`: trace={:?}, val={}",
                        case.name, got_trace, got_val
                    ));
                }
                handle.dispose().await.unwrap();
            }
            assert!(failures.is_empty(), "{}", failures.join("\n"));
        }

        async fn five_hundred_twelve_deep_around_chain_runs_iteratively_without_stack_overflow() {
            let rt_handle = tokio::runtime::Handle::current();
            // Run `handle.update(...)` polling directly on a tightly bounded 512 KiB OS
            // thread stack so recursive frame chaining would overflow while single-frame
            // iterative `while` succeeds.
            let join = std::thread::Builder::new()
                .name("update-512-stack-probe".into())
                .stack_size(512 * 1024)
                .spawn(move || {
                    rt_handle.block_on(async {
                        let root = Context::new();
                        let applied = Arc::new(Mutex::new(Vec::new()));
                        let handle = root
                            .spawn(PreparedPlugin::from_input(CounterPlugin(applied.clone()), 0))
                            .await
                            .unwrap();

                        let mut regs = Vec::with_capacity(512);
                        for _ in 0..512 {
                            regs.push(
                                root.on_update::<CounterPlugin, _>(
                                    around(|_ctx, val, next: UpdateNext<CounterPlugin>| async move {
                                        let out = next.call(val + 1).await?;
                                        Ok::<_, InvocationFailure>(out + 1000)
                                    }),
                                    ListenerOptions::default(),
                                )
                                .unwrap(),
                            );
                        }

                        handle
                            .update(PreparedChange::from_input::<CounterPlugin>(0))
                            .await
                            .unwrap();
                        assert_eq!(*applied.lock(), vec![0, 512 * 1001]);
                        for reg in regs {
                            assert!(reg.remove());
                        }
                        assert!(
                            root.root.updates.state.lock().hooks.is_empty(),
                            "removing final UpdateHook prunes TypeId table"
                        );
                        handle.dispose().await.unwrap();
                    });
                })
                .expect("spawn bounded-stack update probe");
            tokio::task::spawn_blocking(move || {
                join.join()
                    .expect("512-deep Around chain completed without stack overflow");
            })
            .await
            .unwrap();
        }

        async fn around_drop_next_mid_chain_removal_and_detached_cancel_fail_closed() {
            // 1. Dropping `UpdateNext` before awaiting still completes veto cleanly,
            //    and removing a snapshotted downstream hook before `next.call` skips it.
            let root = Context::new();
            let applied = Arc::new(Mutex::new(Vec::new()));
            let handle = root
                .spawn(PreparedPlugin::from_input(CounterPlugin(applied.clone()), 0))
                .await
                .unwrap();

            let dropped_next_reg = root
                .on_update::<CounterPlugin, _>(
                    around(|_ctx, val, next: UpdateNext<CounterPlugin>| async move {
                        drop(next);
                        tokio::task::yield_now().await;
                        Ok::<_, Infallible>(val)
                    }),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            assert_eq!(
                handle
                    .update(PreparedChange::from_input::<CounterPlugin>(7))
                    .await
                    .unwrap(),
                crate::lifecycle::UpdateOutcome::Vetoed
            );
            assert!(!dropped_next_reg.remove());

            // Downstream snapshotted hook removed mid-chain + detached `UpdateNext` invoked post-finish.
            let stashed_next: Arc<Mutex<Option<UpdateNext<CounterPlugin>>>> =
                Arc::new(Mutex::new(None));
            let downstream_slot: Arc<Mutex<Option<ListenerRegistration>>> =
                Arc::new(Mutex::new(None));
            let ds = downstream_slot.clone();
            let _remover = root
                .on_update::<CounterPlugin, _>(
                    around(move |_ctx, val, next: UpdateNext<CounterPlugin>| {
                        let ds = ds.clone();
                        async move {
                            if let Some(reg) = ds.lock().take() {
                                assert!(reg.remove());
                            }
                            next.call(val + 5).await
                        }
                    }),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            let skipped = root
                .on_update::<CounterPlugin, _>(
                    mapper_sync(|_ctx, val| Ok::<_, Infallible>(val + 900)),
                    ListenerOptions::default(),
                )
                .unwrap();
            *downstream_slot.lock() = Some(skipped);
            handle
                .update(PreparedChange::from_input::<CounterPlugin>(2))
                .await
                .unwrap();
            assert_eq!(*applied.lock(), vec![0, 7]);

            // 2. Stashing `UpdateNext` past veto fails closed on late `.call(...)`.
            let stash = stashed_next.clone();
            let _stashing_veto = root
                .on_update::<CounterPlugin, _>(
                    around(move |_ctx, val, next: UpdateNext<CounterPlugin>| {
                        let stash = stash.clone();
                        async move {
                            *stash.lock() = Some(next);
                            Ok::<_, Infallible>(val)
                        }
                    }),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            assert_eq!(
                handle
                    .update(PreparedChange::from_input::<CounterPlugin>(9))
                    .await
                    .unwrap(),
                crate::lifecycle::UpdateOutcome::Vetoed
            );
            let late_next = stashed_next.lock().take().expect("stashed next");
            assert!(late_next.call(9).await.is_err());

            // 3. Detached `UpdateNext::call` awaiting a slow downstream mapper fails closed if outer update cancels.
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let detached_err = Arc::new(tokio::sync::Notify::new());
            let de = detached_err.clone();
            let _spawning_around = root
                .on_update::<CounterPlugin, _>(
                    around(move |_ctx, val, next: UpdateNext<CounterPlugin>| {
                        let de = de.clone();
                        async move {
                            tokio::spawn(async move {
                                assert!(next.call(val).await.is_err());
                                de.notify_one();
                            });
                            std::future::pending::<Result<u64, Infallible>>().await
                        }
                    }),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            let e2 = entered.clone();
            let r2 = release.clone();
            let _slow_mapper = root
                .on_update::<CounterPlugin, _>(
                    crate::event::mapper(move |_ctx, val| {
                        let e2 = e2.clone();
                        let r2 = r2.clone();
                        async move {
                            e2.notify_one();
                            r2.notified().await;
                            Ok::<_, Infallible>(val)
                        }
                    }),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            let update_task = tokio::spawn({
                let handle = handle.clone();
                async move {
                    handle
                        .update(PreparedChange::from_input::<CounterPlugin>(3))
                        .await
                }
            });
            entered.notified().await;
            update_task.abort();
            detached_err.notified().await;
            release.notify_one();
            handle.dispose().await.unwrap();
        }
    }
}
