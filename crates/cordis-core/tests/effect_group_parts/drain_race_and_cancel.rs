//! Concurrency, mid-drain caller cancellation, drain-joined attribution,
//! off-lock rejected closure drop, and post-root-drop survival tests for
//! `EffectGroup`.

use crate::harness::{self, RaceBarrier, SplitMix64, cordis_test};
use cordis_core::effect::EffectRegistrationError;
use cordis_core::effect_group::{EffectGroup, EffectGroupRegistrationError, EffectGroupStrategy};
use cordis_core::lifecycle::ReadyError;
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

// ============================================================================
// 1. Runner & Rig — Mid-Drain Caller-Cancel Outer-Disarm Perturbation Table
// ============================================================================

#[derive(Clone, Copy)]
enum CloseCompletionMode {
    AwaitCloseFully,
    CancelCallerMidDrainThenDisposeOwner,
}

struct OuterDisarmCase {
    name: &'static str,
    strategy: EffectGroupStrategy,
    mode: CloseCompletionMode,
}

struct GroupHostPlugin {
    published_group: Arc<Mutex<Option<EffectGroup>>>,
    strategy: EffectGroupStrategy,
}

impl Plugin for GroupHostPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let group = ctx
            .experimental_effect_group(self.strategy)
            .expect("applying generation admits effect group");
        *self.published_group.lock() = Some(group);
        Ok(())
    }
}

async fn run_outer_disarm_table(cases: &[OuterDisarmCase]) {
    let mut failures = Vec::new();

    for case in cases {
        let root = Context::new();
        let group_slot = Arc::new(Mutex::new(None));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                GroupHostPlugin {
                    published_group: Arc::clone(&group_slot),
                    strategy: case.strategy,
                },
                (),
            ))
            .await
            .unwrap();
        let group = group_slot.lock().clone().unwrap();

        let child_gate = RaceBarrier::new("drain-rendezvous");
        let child_finished = Arc::new(AtomicBool::new(false));
        let child_runs = Arc::new(AtomicUsize::new(0));

        group
            .effect({
                let gate = child_gate.clone();
                let finished = Arc::clone(&child_finished);
                let runs = Arc::clone(&child_runs);
                move || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    gate.arrive_and_wait().await;
                    finished.store(true, Ordering::SeqCst);
                    Ok::<(), io::Error>(())
                }
            })
            .unwrap();

        match case.mode {
            CloseCompletionMode::AwaitCloseFully => {
                let closer = tokio::spawn({
                    let group = group.clone();
                    async move { group.close().await }
                });
                child_gate.wait_arrived().await;
                child_gate.release();
                let report = closer.await.unwrap();
                if !report.failures().is_empty() {
                    failures.push(format!("[{}] expected empty failure report", case.name));
                }
                fiber.dispose().await.unwrap();
            }
            CloseCompletionMode::CancelCallerMidDrainThenDisposeOwner => {
                // Start `group.close()`, wait until child cleanup is parked at
                // `child_gate`, then drop the `close()` future! Because `close()`
                // disarms `outer` ONLY after `wait_report().await` completes,
                // `fiber.dispose()` MUST still block on `register_outer` until
                // the in-flight detached group drain finishes!
                {
                    let mut close_fut = pin!(group.close());
                    tokio::select! {
                        _ = &mut close_fut => unreachable!("child is parked at RaceBarrier"),
                        () = child_gate.wait_arrived() => {}
                    }
                }
                // `group.state.open` was synchronously closed in `ensure_drain_started`.
                if !matches!(
                    group.effect(|| async { Ok::<(), io::Error>(()) }),
                    Err(EffectGroupRegistrationError::Closed)
                ) {
                    failures.push(format!(
                        "[{}] cancelled close() must keep group closed",
                        case.name
                    ));
                }

                let dispose_task = tokio::spawn({
                    let fiber = fiber.clone();
                    async move { fiber.dispose().await }
                });
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                if dispose_task.is_finished() || child_finished.load(Ordering::SeqCst) {
                    failures.push(format!(
                        "[{}] owning generation dispose finished before detached group drain completed!",
                        case.name
                    ));
                }

                child_gate.release();
                dispose_task.await.unwrap().unwrap();
                if !child_finished.load(Ordering::SeqCst) {
                    failures.push(format!(
                        "[{}] child cleanup must be finished once owner dispose resolves",
                        case.name
                    ));
                }
            }
        }

        if child_runs.load(Ordering::SeqCst) != 1 {
            failures.push(format!(
                "[{}] expected child cleanup to run once, got {}",
                case.name,
                child_runs.load(Ordering::SeqCst)
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "OuterDisarmCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & Mid-Drain Cancellation Perturbation Table
// ============================================================================

const OUTER_DISARM_CASES: &[OuterDisarmCase] = &[
    OuterDisarmCase {
        name: "sequential_lifo_full_close_disarms_outer_cleanly",
        strategy: EffectGroupStrategy::SequentialLifo,
        mode: CloseCompletionMode::AwaitCloseFully,
    },
    OuterDisarmCase {
        name: "sequential_lifo_mid_drain_caller_cancel_retains_outer_barrier",
        strategy: EffectGroupStrategy::SequentialLifo,
        mode: CloseCompletionMode::CancelCallerMidDrainThenDisposeOwner,
    },
    OuterDisarmCase {
        name: "reverse_start_concurrent_join_full_close_disarms_outer_cleanly",
        strategy: EffectGroupStrategy::ReverseStartConcurrentJoin,
        mode: CloseCompletionMode::AwaitCloseFully,
    },
    OuterDisarmCase {
        name: "reverse_start_concurrent_join_mid_drain_caller_cancel_retains_outer_barrier",
        strategy: EffectGroupStrategy::ReverseStartConcurrentJoin,
        mode: CloseCompletionMode::CancelCallerMidDrainThenDisposeOwner,
    },
];

cordis_test! {
    async fn outer_registration_disarm_timing_perturbation_table() {
        run_outer_disarm_table(OUTER_DISARM_CASES).await;
    }
}

// ============================================================================
// 3. Boundary, DrainJoined Self-Wait Refusal & Off-Lock Rejected Closure Drop
// ============================================================================

struct DrainSelfWaitPlugin {
    group_slot: Arc<Mutex<Option<EffectGroup>>>,
}

impl Plugin for DrainSelfWaitPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let group = ctx
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .unwrap();
        *self.group_slot.lock() = Some(group);
        Ok(())
    }
}

cordis_test! {
    async fn drain_joined_attribution_on_completion_task_refuses_owner_self_waits() {
        let root = Context::new();
        let group_slot = Arc::new(Mutex::new(None));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                DrainSelfWaitPlugin {
                    group_slot: Arc::clone(&group_slot),
                },
                (),
            ))
            .await
            .unwrap();
        let group = group_slot.lock().clone().unwrap();

        let saw_dispose_recursion = Arc::new(AtomicBool::new(false));
        let saw_ready_recursion_during_drain = Arc::new(AtomicBool::new(false));

        // 1. Direct `group.close()` while owner is Active (not draining):
        //    `DrainJoined` refuses mutators (`dispose`) on `owner`, while
        //    allowing non-draining `ready()`!
        let f1 = fiber.clone();
        let rec_flag = Arc::clone(&saw_dispose_recursion);
        group
            .effect(move || async move {
                assert_eq!(f1.ready().await.unwrap(), FiberState::Active);
                if f1.dispose().await.is_err() {
                    rec_flag.store(true, Ordering::SeqCst);
                }
                Ok::<(), io::Error>(())
            })
            .unwrap();
        assert!(group.close().await.failures().is_empty());
        assert!(saw_dispose_recursion.load(Ordering::SeqCst));

        // 2. Generation-drain-driven `EffectGroup` while `DRAINING` is set on `owner`:
        //    `DrainJoined` refuses BOTH `ready()` and mutators!
        fiber.restart().await.unwrap();
        let group2 = group_slot.lock().clone().unwrap();
        let f2 = fiber.clone();
        let ready_rec_flag = Arc::clone(&saw_ready_recursion_during_drain);
        group2
            .effect(move || async move {
                if matches!(f2.ready().await, Err(ReadyError::Recursion(_))) {
                    ready_rec_flag.store(true, Ordering::SeqCst);
                }
                Ok::<(), io::Error>(())
            })
            .unwrap();
        fiber.dispose().await.unwrap();
        assert!(saw_ready_recursion_during_drain.load(Ordering::SeqCst));
    }

    async fn closed_group_drops_rejected_closures_outside_locks_and_inactive_ctx_refuses() {
        let root = Context::new();
        let group = root
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .unwrap();
        assert!(group.close().await.failures().is_empty());

        // Re-entering `group.effect(...)` inside the Drop of a rejected closure
        // proves neither `service_mutation_gate` nor `group.state` is held!
        struct ReenterOnDrop(EffectGroup, Arc<AtomicBool>);
        impl Drop for ReenterOnDrop {
            fn drop(&mut self) {
                let res = self.0.effect(|| async { Ok::<(), io::Error>(()) });
                assert!(matches!(res, Err(EffectGroupRegistrationError::Closed)));
                self.1.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let probe = ReenterOnDrop(group.clone(), Arc::clone(&dropped));
        let res = group.register_effect(move || async move {
            let _keep = probe;
            Ok::<(), io::Error>(())
        });
        assert!(matches!(res, Err(EffectGroupRegistrationError::Closed)));
        assert!(dropped.load(Ordering::SeqCst));

        // Disposed fiber context refuses new `experimental_effect_group`.
        let captured_ctx = Arc::new(Mutex::new(None));
        struct CaptureCtx(Arc<Mutex<Option<Context>>>);
        impl Plugin for CaptureCtx {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;
            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }
            async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
                *self.0.lock() = Some(ctx);
                Ok(())
            }
        }
        let h = root
            .spawn(PreparedPlugin::from_input(
                CaptureCtx(Arc::clone(&captured_ctx)),
                (),
            ))
            .await
            .unwrap();
        h.dispose().await.unwrap();
        let dead_ctx = captured_ctx.lock().take().unwrap();
        assert!(matches!(
            dead_ctx.experimental_effect_group(EffectGroupStrategy::SequentialLifo),
            Err(EffectRegistrationError::InactiveContext)
        ));
    }

    async fn effect_group_close_drains_when_owning_root_context_was_dropped_first() {
        let cleaned = Arc::new(AtomicUsize::new(0));
        let group = {
            let root = Context::new();
            let group = root
                .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
                .expect("create effect group");
            let cleaned_cb = Arc::clone(&cleaned);
            group
                .effect(move || {
                    let cleaned_cb = Arc::clone(&cleaned_cb);
                    async move {
                        cleaned_cb.fetch_add(1, Ordering::SeqCst);
                        Ok::<(), Infallible>(())
                    }
                })
                .expect("register cleanup in group");
            group
        };

        let report = tokio::time::timeout(Duration::from_secs(2), group.close())
            .await
            .expect("EffectGroup::close must not deadlock after root drop");
        assert!(
            report.failures().is_empty(),
            "expected clean drain report: {report:?}"
        );
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    }
}

// ============================================================================
// 4. Concurrency & SplitMix64 `close()` vs `register_effect` Exclusivity
// ============================================================================

cordis_test! {
    async fn race_barrier_close_versus_register_effect_never_strands_or_loses_cleanup() {
        let mut rng = SplitMix64::new(0xC02D_1502_0033_A1B2);
        for round in 0..32usize {
            let root = Context::new();
            let strategy = if rng.next_u64() & 1 == 0 {
                EffectGroupStrategy::SequentialLifo
            } else {
                EffectGroupStrategy::ReverseStartConcurrentJoin
            };
            let group = root.experimental_effect_group(strategy).unwrap();
            let start_gate = Arc::new(tokio::sync::Barrier::new(2));
            let admitted = Arc::new(AtomicUsize::new(0));
            let executed = Arc::new(AtomicUsize::new(0));
            let batch = 4 + (rng.next_u64() as usize % 5);

            let reg_task = tokio::spawn({
                let group = group.clone();
                let gate = start_gate.clone();
                let admitted = Arc::clone(&admitted);
                let executed = Arc::clone(&executed);
                async move {
                    gate.wait().await;
                    for _ in 0..batch {
                        let exec_cb = Arc::clone(&executed);
                        if group
                            .register_effect(move || async move {
                                exec_cb.fetch_add(1, Ordering::SeqCst);
                                Ok::<(), io::Error>(())
                            })
                            .is_ok()
                        {
                            admitted.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            });

            let close_task = tokio::spawn({
                let group = group.clone();
                let gate = start_gate.clone();
                async move {
                    gate.wait().await;
                    group.close().await
                }
            });


            reg_task.await.unwrap();
            let report = close_task.await.unwrap();
            assert!(report.failures().is_empty(), "round {round} failed");
            assert_eq!(
                executed.load(Ordering::SeqCst),
                admitted.load(Ordering::SeqCst),
                "round {round}: every admitted registration must execute before close() resolves"
            );
        }
    }
}
