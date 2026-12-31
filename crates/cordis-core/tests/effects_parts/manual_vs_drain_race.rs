//! Four-section arbitration suite for manual `EffectRegistration::{dispose, disarm}`
//! racing in-flight generation drains, caller cancellation, and off-lock
//! user closure / result-conversion destruction.

use crate::common::{self, bounded, ordinary_fiber_count};
use crate::harness::{self, RaceBarrier, cordis_test};
use crate::effects::{BarrierSlot, Effectful, RegistrationSlot, poll_once, spawn_settled};
use cordis_core::effect::{EffectFailureKind, EffectRegistrationError};
use cordis_core::lifecycle::SpawnError;
use cordis_core::logger::BufferExporter;
use cordis_core::{Context, FiberState, Level, PreparedPlugin};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

// ============================================================================
// ============================================================================

#[derive(Clone, Copy)]
enum ManualAction {
    DisposeEarly,
    DisarmEarly,
    DisposeWhileInFlight,
    DisarmWhileInFlight,
    StaleDisposeAfterCompletion,
    StaleDisarmAfterCompletion,
}

struct ManualVsDrainCase {
    name: &'static str,
    action: ManualAction,
    expect_manual_won: bool,
    expected_total_runs: u32,
}

async fn run_manual_vs_drain_table(cases: &[ManualVsDrainCase]) {
    let mut failures = Vec::new();

    for case in cases {
        let ran = Arc::new(AtomicU32::new(0));
        let slot: RegistrationSlot = Arc::new(Mutex::new(None));
        let blocker = RaceBarrier::new("drain-rendezvous");

        let (s, r, gate) = (slot.clone(), ran.clone(), blocker.clone());
        let fiber = spawn_settled(
            &Context::new(),
            Effectful(move |ctx: Context| {
                *s.lock() = Some(
                    ctx.effect_sync({
                        let r = r.clone();
                        move || {
                            r.fetch_add(1, Ordering::SeqCst);
                        }
                    })
                    .unwrap(),
                );
                let gate = gate.clone();
                ctx.effect(move || async move {
                    gate.arrive_and_wait().await;
                })?;
                Ok(())
            }),
        )
        .await;

        let reg = slot.lock().take().unwrap();
        let manual_won = match case.action {
            ManualAction::DisposeEarly => {
                let won = reg.dispose().await.unwrap();
                blocker.release();
                fiber.dispose().await.unwrap();
                won
            }
            ManualAction::DisarmEarly => {
                let won = reg.disarm();
                blocker.release();
                fiber.dispose().await.unwrap();
                won
            }
            ManualAction::DisposeWhileInFlight => {
                let drainer = tokio::spawn({
                    let fiber = fiber.clone();
                    async move { fiber.dispose().await }
                });
                blocker.wait_arrived().await;
                let won = reg.dispose().await.unwrap();
                blocker.release();
                drainer.await.unwrap().unwrap();
                won
            }
            ManualAction::DisarmWhileInFlight => {
                let drainer = tokio::spawn({
                    let fiber = fiber.clone();
                    async move { fiber.dispose().await }
                });
                blocker.wait_arrived().await;
                let won = reg.disarm();
                blocker.release();
                drainer.await.unwrap().unwrap();
                won
            }
            ManualAction::StaleDisposeAfterCompletion => {
                blocker.release();
                fiber.dispose().await.unwrap();
                reg.dispose().await.unwrap()
            }
            ManualAction::StaleDisarmAfterCompletion => {
                blocker.release();
                fiber.dispose().await.unwrap();
                reg.disarm()
            }
        };

        if manual_won != case.expect_manual_won {
            failures.push(format!(
                "[{}] expected manual_won={}, got {}",
                case.name, case.expect_manual_won, manual_won
            ));
        }
        let actual_runs = ran.load(Ordering::SeqCst);
        if actual_runs != case.expected_total_runs {
            failures.push(format!(
                "[{}] expected total runs {}, got {}",
                case.name, case.expected_total_runs, actual_runs
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "ManualVsDrainCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// ============================================================================

const MANUAL_VS_DRAIN_CASES: &[ManualVsDrainCase] = &[
    ManualVsDrainCase {
        name: "manual_dispose_before_drain_runs_once",
        action: ManualAction::DisposeEarly,
        expect_manual_won: true,
        expected_total_runs: 1,
    },
    ManualVsDrainCase {
        name: "manual_disarm_before_drain_runs_zero",
        action: ManualAction::DisarmEarly,
        expect_manual_won: true,
        expected_total_runs: 0,
    },
    ManualVsDrainCase {
        name: "manual_dispose_during_inflight_drain_preempts_drain",
        action: ManualAction::DisposeWhileInFlight,
        expect_manual_won: true,
        expected_total_runs: 1,
    },
    ManualVsDrainCase {
        name: "manual_disarm_during_inflight_drain_preempts_drain",
        action: ManualAction::DisarmWhileInFlight,
        expect_manual_won: true,
        expected_total_runs: 0,
    },
    ManualVsDrainCase {
        name: "stale_dispose_after_drain_returns_false_without_rerun",
        action: ManualAction::StaleDisposeAfterCompletion,
        expect_manual_won: false,
        expected_total_runs: 1,
    },
    ManualVsDrainCase {
        name: "stale_disarm_after_drain_returns_false_without_rerun",
        action: ManualAction::StaleDisarmAfterCompletion,
        expect_manual_won: false,
        expected_total_runs: 1,
    },
];

cordis_test! {
    async fn manual_claim_versus_drain_arbitration_table() {
        run_manual_vs_drain_table(MANUAL_VS_DRAIN_CASES).await;
    }
}

pub(crate) async fn verify_disarm_releases_without_running() {
    run_manual_vs_drain_table(&MANUAL_VS_DRAIN_CASES[1..2]).await;
}

pub(crate) async fn verify_stale_control_reports_false_after_the_drain_won() {
    let ran = Arc::new(AtomicU32::new(0));
    let disarm_slot: RegistrationSlot = Arc::new(Mutex::new(None));
    let dispose_slot: RegistrationSlot = Arc::new(Mutex::new(None));
    let (ds, ps, r) = (disarm_slot.clone(), dispose_slot.clone(), ran.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *ds.lock() = Some(
                ctx.effect_sync({
                    let r = r.clone();
                    move || {
                        r.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .unwrap(),
            );
            *ps.lock() = Some(
                ctx.effect_sync({
                    let r = r.clone();
                    move || {
                        r.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .unwrap(),
            );
            Ok(())
        }),
    )
    .await;

    fiber_handle.dispose().await.unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 2, "the drain claimed both");
    assert!(
        !disarm_slot.lock().take().unwrap().disarm(),
        "a drained occurrence disarms false"
    );
    let registration = dispose_slot.lock().take().unwrap();
    assert!(
        !registration
            .dispose()
            .await
            .expect("losing the claim is not a cleanup failure"),
        "a drained occurrence disposes Ok(false)"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 2, "nothing ran twice");
}

pub(crate) async fn verify_winning_dispose_beats_an_in_flight_drain() {
    run_manual_vs_drain_table(&MANUAL_VS_DRAIN_CASES[2..3]).await;
}

pub(crate) async fn verify_winning_disarm_beats_an_in_flight_drain() {
    run_manual_vs_drain_table(&MANUAL_VS_DRAIN_CASES[3..4]).await;
}

// ============================================================================
// ============================================================================

pub(crate) async fn verify_winning_dispose_completes_after_caller_cancellation() {
    let ctx = Context::new();
    let started = Arc::new(AtomicBool::new(false));
    let completed = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

    let (s, c) = (started.clone(), completed.clone());
    let registration = ctx
        .effect(move || {
            let (s, c) = (s.clone(), c.clone());
            async move {
                s.store(true, Ordering::SeqCst);
                let _ = release_rx.await;
                c.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();

    let mut fut = Box::pin(registration.dispose());
    assert!(
        poll_once(fut.as_mut()).is_pending(),
        "the cleanup is blocked, so the wait is pending"
    );
    drop(fut);

    bounded(5000, async {
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the framework-owned cleanup started");
    release_tx.send(()).unwrap();
    bounded(5000, async {
        while !completed.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the cleanup completed with nobody polling the dispose");
}

pub(crate) async fn verify_dispose_cancelled_before_the_claim_changes_nothing() {
    let ran = Arc::new(AtomicU32::new(0));
    let slot: RegistrationSlot = Arc::new(Mutex::new(None));
    let (s, r) = (slot.clone(), ran.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *s.lock() = Some(
                ctx.effect_sync({
                    let r = r.clone();
                    move || {
                        r.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .unwrap(),
            );
            Ok(())
        }),
    )
    .await;

    drop(slot.lock().take().unwrap().dispose());

    fiber_handle.dispose().await.unwrap();
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the generation drain still owns and runs the occurrence"
    );
}

pub(crate) async fn verify_abandoned_dispose_failure_is_reported() {
    #[derive(Debug, thiserror::Error)]
    #[error("abandoned boom")]
    struct Abandoned;

    let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
    let slot: RegistrationSlot = Arc::new(Mutex::new(None));
    let started: BarrierSlot<tokio::sync::oneshot::Sender<()>> = Arc::new(Mutex::new(None));
    let release: BarrierSlot<tokio::sync::oneshot::Receiver<()>> = Arc::new(Mutex::new(None));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *started.lock() = Some(started_tx);
    *release.lock() = Some(release_rx);

    let (s, b) = (slot.clone(), buffer.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            ctx.add_exporter(b.clone())?;
            *s.lock() = Some(
                ctx.effect({
                    let started = started.lock().take().expect("applied once");
                    let release = release.lock().take().expect("applied once");
                    move || async move {
                        let _ = started.send(());
                        let _ = release.await;
                        Err(Abandoned)
                    }
                })
                .unwrap(),
            );
            Ok(())
        }),
    )
    .await;

    let registration = slot.lock().take().unwrap();
    let mut fut = Box::pin(registration.dispose());
    assert!(poll_once(fut.as_mut()).is_pending());
    drop(fut);

    bounded(5000, started_rx)
        .await
        .expect("the framework-owned cleanup started")
        .unwrap();
    release_tx.send(()).unwrap();

    bounded(5000, async {
        loop {
            let texts: Vec<String> = buffer
                .snapshot()
                .into_iter()
                .map(|record| record.text().to_owned())
                .collect();
            if texts
                .iter()
                .any(|t| t == "cordis: effect cleanup returned an error: abandoned boom")
            {
                return texts;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the abandoned failure was reported");

    fiber_handle.dispose().await.unwrap();
    let reports: Vec<String> = buffer
        .snapshot()
        .into_iter()
        .map(|record| record.text().to_owned())
        .filter(|t| t.contains("abandoned boom"))
        .collect();
    assert_eq!(reports.len(), 1, "reported exactly once: {reports:?}");
}

pub(crate) async fn verify_registration_during_failed_rollback_is_refused() {
    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
    let started: BarrierSlot<tokio::sync::oneshot::Sender<()>> = Arc::new(Mutex::new(None));
    let release: BarrierSlot<tokio::sync::oneshot::Receiver<()>> = Arc::new(Mutex::new(None));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *started.lock() = Some(started_tx);
    *release.lock() = Some(release_rx);
    let rolled_back = Arc::new(AtomicU32::new(0));

    let (s, rb) = (slot.clone(), rolled_back.clone());
    let ctx = Context::new();
    let spawn = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            ctx.spawn(PreparedPlugin::from_input(
                Effectful(move |ctx: Context| {
                    ctx.effect_sync({
                        let rb = rb.clone();
                        move || {
                            rb.fetch_add(1, Ordering::SeqCst);
                        }
                    })?;
                    ctx.effect({
                        let started = started.lock().take().expect("applied once");
                        let release = release.lock().take().expect("applied once");
                        move || async move {
                            let _ = started.send(());
                            let _ = release.await;
                        }
                    })?;
                    *s.lock() = Some(ctx);
                    Err("apply boom".into())
                }),
                (),
            ))
            .await
        }
    });

    bounded(5000, started_rx)
        .await
        .expect("the rollback drain is blocked mid-cleanup")
        .unwrap();

    let failed_ctx = slot.lock().clone().unwrap();
    assert!(
        matches!(
            failed_ctx.effect_sync(|| {}),
            Err(EffectRegistrationError::InactiveContext)
        ),
        "the Failed gate refuses mid-rollback — no leak into the next generation"
    );

    release_tx.send(()).unwrap();
    let err = bounded(5000, spawn)
        .await
        .expect("spawn completes after rollback")
        .unwrap()
        .expect_err("the failed initial apply refuses the FiberHandle");
    assert!(
        matches!(err, SpawnError::InitialApply(_)),
        "the apply failure is the creation's answer: {err:?}"
    );
    assert_eq!(
        rolled_back.load(Ordering::SeqCst),
        1,
        "the rollback drain finished attempt-all"
    );
    assert_eq!(
        ordinary_fiber_count(&ctx),
        0,
        "no resident attempted Fiber survives the failed creation"
    );
    *slot.lock() = None;
}

struct ReentrantOnDrop {
    ctx: Context,
}

impl Drop for ReentrantOnDrop {
    fn drop(&mut self) {
        let _ = self.ctx.effect_sync(|| {});
    }
}

pub(crate) async fn verify_refused_cleanup_drops_outside_synchronization() {
    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
    let s = slot.clone();
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *s.lock() = Some(ctx);
            Ok(())
        }),
    )
    .await;
    fiber_handle.dispose().await.unwrap();
    let dead_ctx = slot.lock().take().unwrap();

    common::deadlock_watchdog(
        "a refused cleanup must drop without tripping synchronization",
        move || {
            let refused = {
                let probe = ReentrantOnDrop {
                    ctx: dead_ctx.clone(),
                };
                dead_ctx.effect_sync(move || drop(probe))
            };
            assert!(refused.is_err(), "the closed generation refuses");
        },
    );
}

pub(crate) async fn verify_disarmed_cleanup_drops_outside_synchronization() {
    let ctx = Context::new();
    let probe = ReentrantOnDrop { ctx: ctx.clone() };
    let registration = ctx.effect_sync(move || drop(probe)).unwrap();
    common::deadlock_watchdog(
        "a disarmed cleanup must drop outside the journal lock",
        move || {
            assert!(registration.disarm(), "the claim won");
        },
    );
}

pub(crate) async fn verify_drained_cleanup_drops_outside_synchronization() {
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            let probe = ReentrantOnDrop { ctx: ctx.clone() };
            ctx.effect_sync(move || drop(probe))?;
            Ok(())
        }),
    )
    .await;
    bounded(5000, fiber_handle.dispose())
        .await
        .expect("the drain was not blocked by a cleanup Drop")
        .unwrap();
}

pub(crate) async fn verify_result_conversion_runs_outside_synchronization() {
    struct ReentrantError(Context);

    impl std::fmt::Display for ReentrantError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let _ = self.0.effect_sync(|| {});
            f.write_str("reentrant diagnostic")
        }
    }

    impl std::fmt::Debug for ReentrantError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ReentrantError")
        }
    }

    impl std::error::Error for ReentrantError {}

    let ctx = Context::new();
    let probe = ctx.clone();
    let registration = ctx
        .effect_sync(move || -> Result<(), ReentrantError> { Err(ReentrantError(probe)) })
        .unwrap();

    let failure = bounded(5000, registration.dispose())
        .await
        .expect("conversion deadlocked under synchronization")
        .expect_err("the cleanup returned an error");
    assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
    assert_eq!(failure.diagnostic(), "reentrant diagnostic");
}

// ============================================================================
// ============================================================================

pub(crate) async fn verify_registration_racing_dispose_never_strands_a_cleanup() {
    for round in 0..64 {
        let root = Context::new();
        let ctx_slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
        let accepted = Arc::new(AtomicU32::new(0));
        let ran = Arc::new(AtomicU32::new(0));
        let fiber_handle = spawn_settled(&root, {
            let ctx_slot = ctx_slot.clone();
            Effectful(move |ctx: Context| {
                *ctx_slot.lock() = Some(ctx);
                Ok(())
            })
        })
        .await;
        let scoped = ctx_slot.lock().take().expect("the apply ran");

        let push_ctx = scoped.clone();
        let (push_accepted, push_ran) = (accepted.clone(), ran.clone());
        let registrations = tokio::spawn(async move {
            for i in 0..32 {
                if (i + round) % 3 == 0 {
                    tokio::task::yield_now().await;
                }
                if push_ctx
                    .effect_sync({
                        let ran = push_ran.clone();
                        move || {
                            ran.fetch_add(1, Ordering::SeqCst);
                        }
                    })
                    .is_ok()
                {
                    push_accepted.fetch_add(1, Ordering::SeqCst);
                }
            }
        });

        tokio::task::yield_now().await;
        fiber_handle.dispose().await.unwrap();
        registrations.await.unwrap();

        assert_eq!(
            accepted.load(Ordering::SeqCst),
            ran.load(Ordering::SeqCst),
            "round {round}: an accepted registration was never drained"
        );
    }
}

pub(crate) async fn verify_failing_and_panicking_cleanups_do_not_block_the_drain() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());

    #[derive(Debug, thiserror::Error)]
    #[error("rollback boom")]
    struct Rollback;

    let o = order.clone();
    let ctx = Context::new();
    ctx.add_exporter(buffer.clone()).unwrap();
    let fiber_handle = spawn_settled(
        &ctx,
        Effectful(move |ctx: Context| {
            ctx.effect_sync({
                let o = o.clone();
                move || o.lock().push("good-1")
            })?;
            ctx.effect_sync(|| -> Result<(), Rollback> { Err(Rollback) })?;
            ctx.effect_sync(|| -> () { panic!("cleanup exploded") })?;
            ctx.effect_sync({
                let o = o.clone();
                move || o.lock().push("good-2")
            })?;
            Ok(())
        }),
    )
    .await;

    fiber_handle
        .dispose()
        .await
        .expect("cleanup failures never fail the disposal itself");
    assert_eq!(
        *order.lock(),
        vec!["good-2", "good-1"],
        "attempt-all: every remaining cleanup ran despite two failures"
    );
    assert_eq!(fiber_handle.state(), FiberState::Disposed);

    let texts: Vec<String> = buffer
        .snapshot()
        .into_iter()
        .map(|record| record.text().to_owned())
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t == "cordis: effect cleanup returned an error: rollback boom"),
        "the returned error was normalized and reported, got {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t == "cordis: effect cleanup panicked: cleanup exploded"),
        "the panic was normalized and reported, got {texts:?}"
    );
}
