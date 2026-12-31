//! Four-section allocation-typed lifecycle-recursion refusal contract suite.
//!
//! A doomed lifecycle wait is identified by the exact target `Fiber` allocation
//! pointer on the unified `SettleCtx` stack (`Settling` vs `DrainJoined`), never
//! by `FiberId`, `Plugin` type/group, `Scope`, or task identity alone.

use crate::common;
#[path = "../settle_guard_parts/mod.rs"]
mod settle_guard_parts;

use common::bounded;
use cordis_core::effect::EffectRegistration;
use cordis_core::lifecycle::{
    EraSwapError, LifecycleOperation, LifecycleRecursion, ReadyError, RestartError, UpdateError,
    WaitStateError,
};
use cordis_core::{
    Context, FiberHandle, FiberId, FiberState, Plugin, PreparedChange, PreparedPlugin,
};
use crate::harness::{self, cordis_test};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

// ============================================================================
// 1. Shared Rig & Observation Helpers
// ============================================================================

pub(crate) const OPERATIONS: [LifecycleOperation; 7] = [
    LifecycleOperation::Ready,
    LifecycleOperation::WaitState,
    LifecycleOperation::Restart,
    LifecycleOperation::Update,
    LifecycleOperation::EraSwap,
    LifecycleOperation::Dispose,
    LifecycleOperation::RemovePlugins,
];

pub(crate) const MUTATING_OPERATIONS: [LifecycleOperation; 5] = [
    LifecycleOperation::Restart,
    LifecycleOperation::Update,
    LifecycleOperation::EraSwap,
    LifecycleOperation::Dispose,
    LifecycleOperation::RemovePlugins,
];

#[derive(Debug)]
pub(crate) enum Observation {
    Recursion(LifecycleRecursion),
    Success,
    Other,
    TimedOut,
}

pub(crate) fn assert_recursion(
    observation: Observation,
    operation: LifecycleOperation,
    id: &FiberId,
) {
    let Observation::Recursion(recursion) = observation else {
        panic!("{operation:?} must report typed recursion, got {observation:?}");
    };
    assert_eq!(recursion.operation(), operation);
    assert_eq!(recursion.fiber_id(), id);
}

pub(crate) fn assert_success(observation: Observation, operation: LifecycleOperation) {
    assert!(
        matches!(observation, Observation::Success),
        "unrelated/idle {operation:?} must remain legal, got {observation:?}"
    );
}

pub(crate) async fn observe<P, F>(
    ctx: &Context,
    fiber_handle: &FiberHandle,
    operation: LifecycleOperation,
    prepared: F,
) -> Observation
where
    P: Plugin,
    F: Fn() -> P::Input,
{
    bounded(750, async {
        match operation {
            LifecycleOperation::Ready => match fiber_handle.ready().await {
                Ok(_) => Observation::Success,
                Err(ReadyError::Recursion(recursion)) => Observation::Recursion(recursion),
                Err(_other) => Observation::Other,
            },
            LifecycleOperation::WaitState => {
                match fiber_handle
                    .wait_state(FiberState::Active, Duration::from_secs(5))
                    .await
                {
                    Ok(()) => Observation::Success,
                    Err(WaitStateError::Recursion(recursion)) => Observation::Recursion(recursion),
                    Err(_other) => Observation::Other,
                }
            }
            LifecycleOperation::Restart => match fiber_handle.restart().await {
                Ok(()) => Observation::Success,
                Err(RestartError::Recursion(recursion)) => Observation::Recursion(recursion),
                Err(_other) => Observation::Other,
            },
            LifecycleOperation::Update => {
                match fiber_handle
                    .update(PreparedChange::from_input::<P>(prepared()))
                    .await
                {
                    Ok(_) => Observation::Success,
                    Err(UpdateError::Recursion(recursion)) => Observation::Recursion(recursion),
                    Err(_other) => Observation::Other,
                }
            }
            LifecycleOperation::EraSwap => {
                match fiber_handle
                    .era_swap(PreparedChange::from_input::<P>(prepared()))
                    .await
                {
                    Ok(_) => Observation::Success,
                    Err(EraSwapError::Recursion(recursion)) => Observation::Recursion(recursion),
                    Err(_other) => Observation::Other,
                }
            }
            LifecycleOperation::Dispose => match fiber_handle.dispose().await {
                Ok(()) => Observation::Success,
                Err(recursion) => Observation::Recursion(recursion),
            },
            LifecycleOperation::RemovePlugins => match ctx.remove_plugins::<P>().await {
                Ok(()) => Observation::Success,
                Err(recursion) => Observation::Recursion(recursion),
            },
            other => panic!("settle guard has no arm for {other:?}"),
        }
    })
    .await
    .unwrap_or(Observation::TimedOut)
}

// ============================================================================
// 2. Positive Non-Attributed External Manual Cleanup Probe
// ============================================================================

struct ExternalManualDisposeProbe {
    registration: Arc<Mutex<Option<EffectRegistration>>>,
    removed: Arc<AtomicBool>,
}

impl Plugin for ExternalManualDisposeProbe {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let cleanup_ctx = ctx.clone();
        let registration = self.registration.clone();
        let removed = self.removed.clone();
        async move {
            let effect = ctx
                .effect(move || async move {
                    cleanup_ctx
                        .remove_plugins::<ExternalManualDisposeProbe>()
                        .await
                        .expect("external manual cleanup has no settle recursion");
                    removed.store(true, Ordering::SeqCst);
                })
                .expect("apply generation is open to cleanup");
            *registration.lock() = Some(effect);
            Ok(())
        }
    }
}

// ============================================================================
// 3. Cross-Allocation Discrimination Rig
// ============================================================================

struct BlockingRestart {
    applies: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl Plugin for BlockingRestart {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _ctx: Context, _prepared: &()) -> Result<(), Infallible> {
        let round = self.applies.fetch_add(1, Ordering::SeqCst) + 1;
        if round == 2 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct CrossTarget {
    seen: Arc<Mutex<Vec<u8>>>,
}

impl Plugin for CrossTarget {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }

    async fn apply(&self, _ctx: Context, value: &u8) -> Result<(), Infallible> {
        self.seen.lock().push(*value);
        Ok(())
    }
}

struct CrossCaller {
    target: FiberHandle,
    successor: Arc<Mutex<Option<FiberHandle>>>,
    completed: Arc<AtomicBool>,
}

impl Plugin for CrossCaller {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _ctx: Context, _prepared: &()) -> Result<(), Infallible> {
        assert_eq!(self.target.ready().await.unwrap(), FiberState::Active);
        self.target
            .update(PreparedChange::from_input::<CrossTarget>(2))
            .await
            .expect("a different Fiber's apply may update the target");
        let successor = self
            .target
            .era_swap(PreparedChange::from_input::<CrossTarget>(3))
            .await
            .expect("a different Fiber's apply may era-swap the target");
        *self.successor.lock() = Some(successor);
        self.completed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

// ============================================================================
// 4. Concurrency & Abandoned Terminal Wait Joinability Across Schedulers
// ============================================================================

struct ParkedTarget {
    release: Arc<Notify>,
}

impl Plugin for ParkedTarget {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let release = self.release.clone();
        let _cleanup = ctx
            .effect(move || async move { release.notified().await })
            .unwrap();
        Ok(())
    }
}

type JoinOutcome = Arc<Mutex<Option<Option<Result<(), LifecycleRecursion>>>>>;

struct AbandonThenJoin {
    target: FiberHandle,
    release: Arc<Notify>,
    via_removal: bool,
    outcome: JoinOutcome,
}

impl Plugin for AbandonThenJoin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        use futures::FutureExt;
        if self.via_removal {
            assert!(
                ctx.remove_plugins::<ParkedTarget>()
                    .now_or_never()
                    .is_none(),
                "group removal must commit and park in the target's cleanup"
            );
        } else {
            assert!(
                self.target.dispose().now_or_never().is_none(),
                "dispose must commit and park in the target's cleanup"
            );
        }
        let join = self.target.dispose();
        tokio::pin!(join);
        if let std::task::Poll::Ready(refused) = futures::poll!(&mut join) {
            *self.outcome.lock() = Some(Some(refused));
            return Ok(());
        }
        self.release.notify_one();
        let joined = bounded(3_000, join).await;
        *self.outcome.lock() = Some(joined);
        Ok(())
    }
}

async fn abandoned_terminal_wait_can_be_joined_from_another_apply(via_removal: bool) {
    let ctx = Context::new();
    let release = Arc::new(Notify::new());
    let target = ctx
        .spawn(PreparedPlugin::from_input(
            ParkedTarget {
                release: release.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    let outcome: JoinOutcome = Arc::new(Mutex::new(None));
    let caller = ctx
        .spawn(PreparedPlugin::from_input(
            AbandonThenJoin {
                target: target.clone(),
                release,
                via_removal,
                outcome: outcome.clone(),
            },
            (),
        ))
        .await
        .unwrap();

    let outcome = outcome.lock().take();
    assert!(
        matches!(outcome, Some(Some(Ok(())))),
        "a second dispose() from an unrelated apply must join the abandoned          committed owner (via_removal={via_removal}), got {outcome:?}"
    );
    assert_eq!(target.state(), FiberState::Disposed);
    assert_eq!(caller.state(), FiberState::Active);
    caller.dispose().await.unwrap();
}

cordis_test! {
    async fn external_manual_dispose_does_not_invent_settle_attribution() {
        let ctx = Context::new();
        let registration = Arc::new(Mutex::new(None));
        let removed = Arc::new(AtomicBool::new(false));
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(
                ExternalManualDisposeProbe {
                    registration: registration.clone(),
                    removed: removed.clone(),
                },
                (),
            ))
            .await
            .unwrap();

        let effect = registration
            .lock()
            .take()
            .expect("apply published its manual cleanup control");
        let claimed = bounded(2_000, effect.dispose())
            .await
            .expect("external manual cleanup must not deadlock")
            .expect("external manual cleanup succeeds");
        assert!(claimed);
        assert!(removed.load(Ordering::SeqCst));
        assert_eq!(fiber_handle.state(), FiberState::Disposed);
    }

    async fn unrelated_task_restart_waits_out_an_inflight_pass_instead_of_over_refusing() {
        let ctx = Context::new();
        let applies = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(
                BlockingRestart {
                    applies: applies.clone(),
                    entered: entered.clone(),
                    release: release.clone(),
                },
                (),
            ))
            .await
            .unwrap();

        let first = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.restart().await }
        });
        entered.notified().await;
        let second = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.restart().await }
        });
        release.notify_one();

        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 3);
        assert_eq!(fiber_handle.ready().await.unwrap(), FiberState::Active);
        fiber_handle.dispose().await.unwrap();
    }

    async fn unrelated_fiber_apply_may_ready_update_and_era_swap_another_allocation() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let target = ctx
            .spawn(PreparedPlugin::from_input(
                CrossTarget { seen: seen.clone() },
                1,
            ))
            .await
            .unwrap();
        let target_id = target.id();
        let completed = Arc::new(AtomicBool::new(false));
        let successor = Arc::new(Mutex::new(None));
        let caller = ctx
            .spawn(PreparedPlugin::from_input(
                CrossCaller {
                    target: target.clone(),
                    successor: successor.clone(),
                    completed: completed.clone(),
                },
                (),
            ))
            .await
            .unwrap();

        assert!(completed.load(Ordering::SeqCst));
        assert_eq!(target.id(), target_id);
        assert_eq!(target.state(), FiberState::Disposed);
        let successor_handle = successor
            .lock()
            .take()
            .expect("era swap produced successor");
        assert_ne!(successor_handle.id(), target_id);
        assert_eq!(successor_handle.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![1, 2, 3]);
        assert_eq!(caller.state(), FiberState::Active);
        caller.dispose().await.unwrap();
        successor_handle.dispose().await.unwrap();
    }

    async fn abandoned_dispose_and_group_removal_are_joinable_across_single_and_multi_worker() {
        abandoned_terminal_wait_can_be_joined_from_another_apply(false).await;
        abandoned_terminal_wait_can_be_joined_from_another_apply(true).await;
    }
}
