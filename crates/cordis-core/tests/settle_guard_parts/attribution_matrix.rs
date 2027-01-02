//! Four-section `SettleAttributionCase` truth tables for `Settling` (`apply`,
//! reload disposer, terminal disposer) and `DrainJoined` (`Context::run` idle vs
//! draining, plus nested same-allocation `Settling` + `DrainJoined` push/pop).

use crate::common::bounded;
use crate::harness::{self, cordis_test};
use crate::settle_guard::{
    MUTATING_OPERATIONS, OPERATIONS, Observation, assert_recursion, assert_success, observe,
};
use cordis_core::lifecycle::LifecycleOperation;
use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::Notify;

// ============================================================================
// 1. Runner & Rig — `SettlingAttributionCase` (`apply` / reload / terminal)
// ============================================================================

#[derive(Clone, Copy)]
enum SettlingTrigger {
    ApplyOnRestart,
    ReloadDisposer,
    TerminalDisposer,
}

struct SettlingAttributionCase {
    name: &'static str,
    trigger: SettlingTrigger,
    expected_final_state: FiberState,
}

struct ApplyProbe {
    fiber_handle: Arc<Mutex<Option<FiberHandle>>>,
    seen: Arc<Mutex<Vec<(LifecycleOperation, Observation)>>>,
}

impl Plugin for ApplyProbe {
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
                let observation =
                    observe::<ApplyProbe, _>(&ctx, &fiber_handle, operation, || operation).await;
                seen.lock().push((operation, observation));
            }
            Ok(())
        }
    }
}

struct CleanupProbe {
    fiber_handle: Arc<Mutex<Option<FiberHandle>>>,
    seen: Arc<Mutex<Vec<(LifecycleOperation, Observation)>>>,
}

impl Plugin for CleanupProbe {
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
        let fiber_handle = self.fiber_handle.clone();
        let seen = self.seen.clone();
        let cleanup_ctx = ctx.clone();
        async move {
            ctx.effect(move || async move {
                let fiber_handle = fiber_handle
                    .lock()
                    .clone()
                    .expect("FiberHandle is installed before cleanup");
                for operation in OPERATIONS {
                    let observation =
                        observe::<CleanupProbe, _>(&cleanup_ctx, &fiber_handle, operation, || ())
                            .await;
                    seen.lock().push((operation, observation));
                }
            })
            .unwrap();
            Ok(())
        }
    }
}

async fn run_settling_attribution_table(cases: &[SettlingAttributionCase]) {
    let mut failures = Vec::new();

    for case in cases {
        match case.trigger {
            SettlingTrigger::ApplyOnRestart => {
                for operation in OPERATIONS {
                    let ctx = Context::new();
                    let fiber_handle_cell = Arc::new(Mutex::new(None));
                    let seen = Arc::new(Mutex::new(Vec::new()));
                    let fiber_handle = ctx
                        .spawn(PreparedPlugin::from_input(
                            ApplyProbe {
                                fiber_handle: fiber_handle_cell.clone(),
                                seen: seen.clone(),
                            },
                            operation,
                        ))
                        .await
                        .unwrap();
                    *fiber_handle_cell.lock() = Some(fiber_handle.clone());
                    let id = fiber_handle.id();

                    if let Err(err) = fiber_handle.restart().await {
                        failures.push(format!(
                            "[{} / {operation:?}] restart failed: {err:?}",
                            case.name
                        ));
                        continue;
                    }
                    let outcome = seen.lock().pop();
                    match outcome {
                        Some((op, Observation::Recursion(rec)))
                            if op == operation
                                && rec.operation() == operation
                                && rec.fiber_id() == &id => {}
                        other => failures.push(format!(
                            "[{} / {operation:?}] expected exact recursion, got {other:?}",
                            case.name
                        )),
                    }
                    if fiber_handle.state() != case.expected_final_state {
                        failures.push(format!("[{} / {operation:?}] state mismatch", case.name));
                    }
                    fiber_handle.dispose().await.unwrap();
                    *fiber_handle_cell.lock() = None;
                }
            }
            SettlingTrigger::ReloadDisposer | SettlingTrigger::TerminalDisposer => {
                let ctx = Context::new();
                let fiber_handle_cell = Arc::new(Mutex::new(None));
                let seen = Arc::new(Mutex::new(Vec::new()));
                let fiber_handle = ctx
                    .spawn(PreparedPlugin::from_input(
                        CleanupProbe {
                            fiber_handle: fiber_handle_cell.clone(),
                            seen: seen.clone(),
                        },
                        (),
                    ))
                    .await
                    .unwrap();
                *fiber_handle_cell.lock() = Some(fiber_handle.clone());
                let id = fiber_handle.id();

                if matches!(case.trigger, SettlingTrigger::ReloadDisposer) {
                    bounded(7_000, fiber_handle.restart())
                        .await
                        .unwrap()
                        .unwrap();
                } else {
                    bounded(7_000, fiber_handle.dispose())
                        .await
                        .unwrap()
                        .unwrap();
                }
                if fiber_handle.state() != case.expected_final_state {
                    failures.push(format!(
                        "[{}] expected state {:?}, got {:?}",
                        case.name,
                        case.expected_final_state,
                        fiber_handle.state()
                    ));
                }
                let outcomes = std::mem::take(&mut *seen.lock());
                if outcomes.len() != OPERATIONS.len() {
                    failures.push(format!(
                        "[{}] expected {} observations, got {}",
                        case.name,
                        OPERATIONS.len(),
                        outcomes.len()
                    ));
                }
                for (operation, observation) in outcomes {
                    match observation {
                        Observation::Recursion(rec)
                            if rec.operation() == operation && rec.fiber_id() == &id => {}
                        other => failures.push(format!(
                            "[{} / {operation:?}] expected recursion, got {other:?}",
                            case.name
                        )),
                    }
                }
                if matches!(case.trigger, SettlingTrigger::ReloadDisposer) {
                    fiber_handle.dispose().await.unwrap();
                }
                *fiber_handle_cell.lock() = None;
            }
        }
    }

    assert!(
        failures.is_empty(),
        "SettlingAttributionCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & `Settling` Perturbation Table
// ============================================================================

const SETTLING_CASES: &[SettlingAttributionCase] = &[
    SettlingAttributionCase {
        name: "own_apply_refuses_all_seven_self_waits_by_exact_allocation",
        trigger: SettlingTrigger::ApplyOnRestart,
        expected_final_state: FiberState::Active,
    },
    SettlingAttributionCase {
        name: "reload_disposer_refuses_all_seven_self_waits_by_exact_allocation",
        trigger: SettlingTrigger::ReloadDisposer,
        expected_final_state: FiberState::Active,
    },
    SettlingAttributionCase {
        name: "terminal_disposer_retains_exact_allocation_refusal_after_death",
        trigger: SettlingTrigger::TerminalDisposer,
        expected_final_state: FiberState::Disposed,
    },
];

cordis_test! {
    async fn settling_attribution_truth_table() {
        run_settling_attribution_table(SETTLING_CASES).await;
    }
}

// ============================================================================
// 3. `DrainJoined` & Nested Same-Allocation (`DrainJoined` + `Settling`) Table
// ============================================================================

struct RunProbe {
    fiber_handle: Arc<Mutex<Option<FiberHandle>>>,
    start: Arc<Notify>,
    seen: Arc<Mutex<Vec<(LifecycleOperation, Observation)>>>,
    done: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

impl Plugin for RunProbe {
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
        let fiber_handle = self.fiber_handle.clone();
        let start = self.start.clone();
        let seen = self.seen.clone();
        let done = self.done.lock().take();
        async move {
            if let Some(done) = done {
                let task_ctx = ctx.clone();
                ctx.run(async move {
                    start.notified().await;
                    let fh = fiber_handle.lock().clone().unwrap();
                    // Also trigger a manual cleanup registered on the SAME allocation
                    // from INSIDE `ctx.run` (nested `DrainJoined` + `Context::effect`
                    // manual `dispose()`): while `ctx.run` is non-draining, `Ready`
                    // is allowed!
                    for operation in [LifecycleOperation::Ready, LifecycleOperation::WaitState] {
                        let observation =
                            observe::<RunProbe, _>(&task_ctx, &fh, operation, || ()).await;
                        seen.lock().push((operation, observation));
                    }
                    for operation in MUTATING_OPERATIONS {
                        let observation =
                            observe::<RunProbe, _>(&task_ctx, &fh, operation, || ()).await;
                        seen.lock().push((operation, observation));
                    }
                    let _ = done.send(());
                })
                .unwrap();
            }
            Ok(())
        }
    }
}

struct DrainObserverProbe {
    fiber_handle: Arc<Mutex<Option<FiberHandle>>>,
    seen: Arc<Mutex<Vec<(LifecycleOperation, Observation)>>>,
}

impl Plugin for DrainObserverProbe {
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
        let fiber_handle = self.fiber_handle.clone();
        let seen = self.seen.clone();
        async move {
            let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
            let task_ctx = ctx.clone();
            ctx.run(async move {
                signal_rx.await.expect("cleanup signals the run task once");
                let fh = fiber_handle.lock().clone().unwrap();
                for operation in [LifecycleOperation::Ready, LifecycleOperation::WaitState] {
                    let observation =
                        observe::<DrainObserverProbe, _>(&task_ctx, &fh, operation, || ()).await;
                    seen.lock().push((operation, observation));
                }
            })
            .unwrap();

            let signal = Arc::new(Mutex::new(Some(signal_tx)));
            ctx.effect(move || async move {
                if let Some(signal) = signal.lock().take() {
                    let _ = signal.send(());
                }
            })
            .unwrap();
            Ok(())
        }
    }
}

// ============================================================================
// 4. `cordis_test!` Execution of `DrainJoined` Idle vs Draining Matrix
// ============================================================================

cordis_test! {
    async fn drain_joined_and_nested_same_allocation_truth_table() {
        // Phase A: Active (non-draining) `Context::run` allows observers, refuses mutators.
        let ctx = Context::new();
        let fiber_handle_cell = Arc::new(Mutex::new(None));
        let start = Arc::new(Notify::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let fiber_handle = ctx
            .spawn(PreparedPlugin::from_input(
                RunProbe {
                    fiber_handle: fiber_handle_cell.clone(),
                    start: start.clone(),
                    seen: seen.clone(),
                    done: Arc::new(Mutex::new(Some(done_tx))),
                },
                (),
            ))
            .await
            .unwrap();
        *fiber_handle_cell.lock() = Some(fiber_handle.clone());
        let id = fiber_handle.id();
        start.notify_one();
        bounded(4_000, done_rx).await.unwrap().unwrap();

        let outcomes = std::mem::take(&mut *seen.lock());
        assert_eq!(outcomes.len(), OPERATIONS.len());
        for (operation, observation) in outcomes {
            if matches!(
                operation,
                LifecycleOperation::Ready | LifecycleOperation::WaitState
            ) {
                assert_success(observation, operation);
            } else {
                assert_recursion(observation, operation, &id);
            }
        }
        fiber_handle.dispose().await.unwrap();
        *fiber_handle_cell.lock() = None;

        // Phase B: Draining `Context::run` refuses observers too (`DRAINING` flag set).
        let ctx2 = Context::new();
        let fh_cell2 = Arc::new(Mutex::new(None));
        let seen2 = Arc::new(Mutex::new(Vec::new()));
        let fh2 = ctx2
            .spawn(PreparedPlugin::from_input(
                DrainObserverProbe {
                    fiber_handle: fh_cell2.clone(),
                    seen: seen2.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        *fh_cell2.lock() = Some(fh2.clone());
        let id2 = fh2.id();

        bounded(4_000, fh2.dispose()).await.unwrap().unwrap();
        *fh_cell2.lock() = None;
        let outcomes2 = std::mem::take(&mut *seen2.lock());
        assert_eq!(outcomes2.len(), 2);
        for (operation, observation) in outcomes2 {
            assert_recursion(observation, operation, &id2);
        }
    }
}
