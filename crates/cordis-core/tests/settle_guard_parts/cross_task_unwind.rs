//! Four-section cross-task attribution transfer (`Context::spawn_attributed`,
//! manual `EffectRegistration::dispose` from `apply`), normal & panicking
//! scope-exit liveness deactivation table, and nested child unwind pop symmetry.

use crate::common::bounded;
use crate::harness::{self, RaceBarrier, cordis_test};
use crate::settle_guard::{OPERATIONS, Observation, assert_recursion, observe};
use cordis_core::lifecycle::{LifecycleOperation, LifecycleRecursion, ReadyError};
use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use tokio::task::JoinHandle;

// ============================================================================
// 1. Runner & Rig — Cross-Task Transfer & Scope-Exit Deactivation Table
// ============================================================================

#[derive(Clone, Copy)]
enum ScopeExitKind {
    NormalReturn,
    PanicUnwind,
}

struct CrossTaskExpiryCase {
    name: &'static str,
    exit_kind: ScopeExitKind,
    expected_post_exit_state: FiberState,
}

struct SpawnedApplyProbe {
    fiber_handle: Arc<Mutex<Option<FiberHandle>>>,
    seen: Arc<Mutex<Vec<(LifecycleOperation, Observation)>>>,
}

impl Plugin for SpawnedApplyProbe {
    type Config = LifecycleOperation;
    type Input = LifecycleOperation;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, operation: LifecycleOperation) -> Result<LifecycleOperation, Infallible> {
        Ok(operation)
    }

    fn apply(
        &self,
        ctx: Context,
        operation: &LifecycleOperation,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let fiber_handle = self.fiber_handle.lock().clone();
        let seen = self.seen.clone();
        let operation = *operation;
        async move {
            if let Some(fiber_handle) = fiber_handle {
                let task_ctx = ctx.clone();
                let observation = ctx
                    .spawn_attributed(async move {
                        observe::<SpawnedApplyProbe, _>(&task_ctx, &fiber_handle, operation, || {
                            operation
                        })
                        .await
                    })
                    .await
                    .expect("spawned self-wait task stays alive");
                seen.lock().push((operation, observation));
            }
            Ok(())
        }
    }
}

struct EarlyDisposeProbe {
    seen: Arc<Mutex<Option<LifecycleRecursion>>>,
}

impl Plugin for EarlyDisposeProbe {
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
        let seen = self.seen.clone();
        async move {
            let registration = ctx
                .effect(move || async move {
                    let recursion = cleanup_ctx
                        .remove_plugins::<EarlyDisposeProbe>()
                        .await
                        .expect_err("manual-dispose cleanup must retain apply attribution");
                    *seen.lock() = Some(recursion);
                })
                .expect("apply generation is open to cleanup");

            assert!(
                registration
                    .dispose()
                    .await
                    .expect("manual cleanup itself succeeds"),
                "apply still owns the exact cleanup occurrence"
            );
            Ok(())
        }
    }
}

struct ExpiryProbePlugin {
    handle_slot: Arc<Mutex<Option<FiberHandle>>>,
    exit_kind: ScopeExitKind,
    while_live_obs: Arc<Mutex<Option<Observation>>>,
    after_exit_obs: Arc<Mutex<Option<Result<FiberState, ReadyError>>>>,
    release_post_exit: RaceBarrier,
    child_join: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl Plugin for ExpiryProbePlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let Some(handle) = self.handle_slot.lock().clone() else {
            return Ok(());
        };
        let live_checked = RaceBarrier::new("drain-rendezvous");
        let live_checked_child = live_checked.clone();
        let post_exit_gate = self.release_post_exit.clone();
        let while_live = Arc::clone(&self.while_live_obs);
        let after_exit = Arc::clone(&self.after_exit_obs);
        let task_ctx = ctx.clone();

        let join = ctx.spawn_attributed(async move {
            let obs = observe::<ExpiryProbePlugin, _>(
                &task_ctx,
                &handle,
                LifecycleOperation::Ready,
                || (),
            )
            .await;
            *while_live.lock() = Some(obs);
            live_checked_child.arrive_and_wait().await;
            post_exit_gate.arrive_and_wait().await;
            *after_exit.lock() = Some(handle.ready().await);
        });
        *self.child_join.lock() = Some(join);

        live_checked.wait_arrived().await;
        live_checked.release();

        match self.exit_kind {
            ScopeExitKind::NormalReturn => Ok(()),
            ScopeExitKind::PanicUnwind => panic!("deliberate apply unwind"),
        }
    }
}

async fn run_cross_task_expiry_table(cases: &[CrossTaskExpiryCase]) {
    let mut failures = Vec::new();

    for case in cases {
        let root = Context::new();
        let handle_slot = Arc::new(Mutex::new(None));
        let while_live_obs = Arc::new(Mutex::new(None));
        let after_exit_obs = Arc::new(Mutex::new(None));
        let release_post_exit = RaceBarrier::new("drain-rendezvous");
        let child_join = Arc::new(Mutex::new(None));

        let handle = root
            .spawn(PreparedPlugin::from_input(
                ExpiryProbePlugin {
                    handle_slot: Arc::clone(&handle_slot),
                    exit_kind: case.exit_kind,
                    while_live_obs: Arc::clone(&while_live_obs),
                    after_exit_obs: Arc::clone(&after_exit_obs),
                    release_post_exit: release_post_exit.clone(),
                    child_join: Arc::clone(&child_join),
                },
                (),
            ))
            .await
            .unwrap();
        *handle_slot.lock() = Some(handle.clone());
        let id = handle.id();

        let _ = handle.restart().await;

        if handle.state() != case.expected_post_exit_state {
            failures.push(format!(
                "[{}] expected post-exit state {:?}, got {:?}",
                case.name,
                case.expected_post_exit_state,
                handle.state()
            ));
        }

        release_post_exit.wait_arrived().await;
        release_post_exit.release();
        let pending_join = child_join.lock().take();
        if let Some(join) = pending_join {
            join.await.unwrap();
        }

        match while_live_obs.lock().take() {
            Some(Observation::Recursion(rec))
                if rec.operation() == LifecycleOperation::Ready && rec.fiber_id() == &id => {}
            other => failures.push(format!(
                "[{}] expected Ready recursion while source scope was live, got {other:?}",
                case.name
            )),
        }

        // After source scope exited (normal OR panic unwind), the transferred
        // snapshot MUST NOT report `ReadyError::Recursion`!
        match after_exit_obs.lock().take() {
            Some(Err(ReadyError::Recursion(rec))) => {
                failures.push(format!(
                    "[{}] stale transferred frame leaked ReadyError::Recursion({rec:?}) after scope exit!",
                    case.name
                ));
            }
            Some(_) => {}
            None => failures.push(format!("[{}] missing post-exit observation", case.name)),
        }

        handle.dispose().await.unwrap();
        *handle_slot.lock() = None;
    }

    assert!(
        failures.is_empty(),
        "CrossTaskExpiryCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive Cross-Task Attribution Transfer (`spawn_attributed` & manual `dispose`)
// ============================================================================

cordis_test! {
    async fn attributed_spawn_and_manual_dispose_from_apply_preserve_exact_allocation_refusal() {
        for operation in OPERATIONS {
            let ctx = Context::new();
            let fiber_handle_cell = Arc::new(Mutex::new(None));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let fiber_handle = ctx
                .spawn(PreparedPlugin::from_input(
                    SpawnedApplyProbe {
                        fiber_handle: fiber_handle_cell.clone(),
                        seen: seen.clone(),
                    },
                    operation,
                ))
                .await
                .unwrap();
            *fiber_handle_cell.lock() = Some(fiber_handle.clone());
            let id = fiber_handle.id();

            bounded(2_000, fiber_handle.restart())
                .await
                .expect("attributed spawned self-wait must refuse instead of deadlocking")
                .unwrap();

            let (reported_op, observation) = seen.lock().pop().unwrap();
            assert_eq!(reported_op, operation);
            assert_recursion(observation, operation, &id);
            fiber_handle.dispose().await.unwrap();
            *fiber_handle_cell.lock() = None;
        }

        let ctx2 = Context::new();
        let seen2 = Arc::new(Mutex::new(None));
        let fh2 = bounded(
            1_000,
            ctx2.spawn(PreparedPlugin::from_input(
                EarlyDisposeProbe {
                    seen: seen2.clone(),
                },
                (),
            )),
        )
        .await
        .unwrap()
        .unwrap();
        let recursion = seen2.lock().take().unwrap();
        assert_eq!(recursion.operation(), LifecycleOperation::RemovePlugins);
        assert_eq!(recursion.fiber_id(), &fh2.id());
        fh2.dispose().await.unwrap();
    }
}

// ============================================================================
// 3. Boundary & Scope-Exit Liveness Deactivation Perturbation Table
// ============================================================================

const CROSS_TASK_EXPIRY_CASES: &[CrossTaskExpiryCase] = &[
    CrossTaskExpiryCase {
        name: "normal_apply_return_deactivates_transferred_attribution_immediately",
        exit_kind: ScopeExitKind::NormalReturn,
        expected_post_exit_state: FiberState::Active,
    },
    CrossTaskExpiryCase {
        name: "panicking_apply_unwind_deactivates_transferred_attribution_immediately",
        exit_kind: ScopeExitKind::PanicUnwind,
        expected_post_exit_state: FiberState::Failed,
    },
];

cordis_test! {
    async fn transferred_attribution_deactivates_on_normal_and_panicking_scope_exit_table() {
        run_cross_task_expiry_table(CROSS_TASK_EXPIRY_CASES).await;
    }
}

// ============================================================================
// 4. Nested Panicking Child Settle Unwind Preserves Outer Frame Probe
// ============================================================================

struct PanickingChild;

impl Plugin for PanickingChild {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _ctx: Context, _: &()) -> Result<(), Infallible> {
        panic!("child apply boom");
    }
}

struct OuterSurvivesChildUnwind {
    outer_handle: Arc<Mutex<Option<FiberHandle>>>,
    post_child_unwind_obs: Arc<Mutex<Option<Observation>>>,
}

impl Plugin for OuterSurvivesChildUnwind {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let Some(outer_handle) = self.outer_handle.lock().clone() else {
            return Ok(());
        };
        let child_res = ctx
            .spawn(PreparedPlugin::from_input(PanickingChild, ()))
            .await;
        assert!(child_res.is_err(), "panicking child spawn must fail closed");

        let obs = observe::<OuterSurvivesChildUnwind, _>(
            &ctx,
            &outer_handle,
            LifecycleOperation::Ready,
            || (),
        )
        .await;
        *self.post_child_unwind_obs.lock() = Some(obs);
        Ok(())
    }
}

cordis_test! {
    async fn nested_child_apply_unwind_pops_only_inner_frame_and_outer_cleans_up_to_zero() {
        let root = Context::new();
        let outer_handle_cell = Arc::new(Mutex::new(None));
        let post_unwind_obs = Arc::new(Mutex::new(None));
        let outer = root
            .spawn(PreparedPlugin::from_input(
                OuterSurvivesChildUnwind {
                    outer_handle: Arc::clone(&outer_handle_cell),
                    post_child_unwind_obs: Arc::clone(&post_unwind_obs),
                },
                (),
            ))
            .await
            .unwrap();
        *outer_handle_cell.lock() = Some(outer.clone());
        let outer_id = outer.id();

        outer.restart().await.unwrap();

        assert_recursion(
            post_unwind_obs.lock().take().unwrap(),
            LifecycleOperation::Ready,
            &outer_id,
        );
        assert_eq!(outer.ready().await.unwrap(), FiberState::Active);
        outer.dispose().await.unwrap();
        *outer_handle_cell.lock() = None;
    }
}
