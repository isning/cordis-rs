//! Deterministic unit verification of [`super::AbandonSlotOnDrop`] across both
//! pre-claim (`owns_terminal_claim == false`) and post-claim (`owns_terminal_claim == true`)
//! `drop(retained_snapshot)` destructor panics inside [`FiberHandle::era_swap`].

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::lifecycle::{EraSwapError, LifecycleOperation};
use crate::test_harness as harness;
use crate::{Context, FiberState, InjectSpec, Plugin, PreparedChange, PreparedPlugin, Service};
use harness::cordis_test;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct UnwindProbeService;

impl Service for UnwindProbeService {
    const NAME: &'static str = "era-unwind/probe-service";
}

struct TrackedProvider {
    cleanup_ran: Arc<AtomicBool>,
}

impl Plugin for TrackedProvider {
    type Config = u64;
    type Input = u64;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, cfg: u64) -> Result<u64, Infallible> {
        Ok(cfg)
    }

    async fn apply(&self, ctx: Context, _: &u64) -> Result<(), Infallible> {
        let _ = ctx.provide(Arc::new(UnwindProbeService)).unwrap();
        let flag = Arc::clone(&self.cleanup_ran);
        ctx.effect_sync(move || {
            flag.store(true, Ordering::SeqCst);
        })
        .unwrap();
        Ok(())
    }
}

struct PassiveDependent;

impl Plugin for PassiveDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(UnwindProbeService::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        Ok(())
    }
}

struct ArmedDropBomb(Arc<AtomicBool>);

impl Drop for ArmedDropBomb {
    fn drop(&mut self) {
        if self.0.swap(false, Ordering::SeqCst) {
            panic!("retained_snapshot dropped final bystander Arc");
        }
    }
}

struct BystanderBombPlugin;

impl Plugin for BystanderBombPlugin {
    type Config = ();
    type Input = ArmedDropBomb;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<ArmedDropBomb, Infallible> {
        unreachable!("constructed via PreparedPlugin::from_input")
    }

    async fn apply(&self, _: Context, _: &ArmedDropBomb) -> Result<(), Infallible> {
        Ok(())
    }
}

struct SnapshotProbeReset;

impl Drop for SnapshotProbeReset {
    fn drop(&mut self) {
        *super::ERA_SNAPSHOT_DROP_PROBE.lock() = None;
    }
}

// ============================================================================
// 2. Positive & Perturbation Table (Normal Handoff Disarms Guard Cleanly)
// ============================================================================

struct EraGuardOutcomeCase {
    name: &'static str,
    simulate_dependent_recursion: bool,
    expect_source_disposed: bool,
}

const ERA_GUARD_OUTCOME_CASES: &[EraGuardOutcomeCase] = &[
    EraGuardOutcomeCase {
        name: "normal_era_swap_disarms_guard_and_disposes_old_source_once",
        simulate_dependent_recursion: false,
        expect_source_disposed: true,
    },
    EraGuardOutcomeCase {
        name: "dependent_recursion_without_panic_abandons_slot_keeping_source_active",
        simulate_dependent_recursion: true,
        expect_source_disposed: false,
    },
];

// ============================================================================
// 3. Boundary & Fail-Closed Unwind Probes (`owns_terminal_claim` False vs True)
// ============================================================================

cordis_test! {
    async fn era_guard_normal_and_recursion_table_keeps_slot_unwedged() {
        let mut failures = Vec::new();
        for case in ERA_GUARD_OUTCOME_CASES {
            let root = Context::new();
            let cleanup_ran = Arc::new(AtomicBool::new(false));
            let source = root
                .spawn(PreparedPlugin::from_input(
                    TrackedProvider {
                        cleanup_ran: Arc::clone(&cleanup_ran),
                    },
                    1,
                ))
                .await
                .unwrap();
            let dependent = root
                .spawn(PreparedPlugin::from_input(PassiveDependent, ()))
                .await
                .unwrap();

            let change = PreparedChange::from_input::<TrackedProvider>(2);
            let res = if case.simulate_dependent_recursion {
                crate::fiber::settle_ctx::bracket(
                    Arc::clone(&dependent.fiber),
                    source.era_swap(change),
                )
                .await
            } else {
                source.era_swap(change).await
            };

            if case.expect_source_disposed {
                match res {
                    Ok(successor) => {
                        if !cleanup_ran.load(Ordering::SeqCst) {
                            failures.push(format!("[{}] source cleanup did not run", case.name));
                        }
                        if source.state() != FiberState::Disposed {
                            failures.push(format!("[{}] source not Disposed", case.name));
                        }
                        if !source.fiber.slot.is_idle() {
                            failures.push(format!("[{}] source slot not IDLE", case.name));
                        }
                        successor.dispose().await.unwrap();
                    }
                    Err(e) => failures.push(format!("[{}] unexpected error: {e:?}", case.name)),
                }
            } else {
                match res {
                    Err(EraSwapError::Recursion(rec)) => {
                        if rec.operation() != LifecycleOperation::EraSwap {
                            failures.push(format!("[{}] wrong recursion op {:?}", case.name, rec.operation()));
                        }
                    }
                    other => failures.push(format!("[{}] expected Recursion, got {other:?}", case.name)),
                }
                if cleanup_ran.load(Ordering::SeqCst) {
                    failures.push(format!("[{}] refused swap ran cleanup prematurely", case.name));
                }
                if source.state() != FiberState::Active || !source.fiber.slot.is_idle() {
                    failures.push(format!("[{}] refused swap corrupted source state/slot", case.name));
                }
                source.dispose().await.unwrap();
            }
            dependent.dispose().await.unwrap();
        }
        assert!(
            failures.is_empty(),
            "EraGuardOutcomeCase failures ({}):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    async fn pre_claim_retained_snapshot_drop_panic_releases_inertia_slot() {
        let root = Context::new();
        // Force fallback Registry scan so `retained_snapshot` captures resident fibers.
        root.root.deps.disable_for_test();

        let cleanup_ran = Arc::new(AtomicBool::new(false));
        let source = root
            .spawn(PreparedPlugin::from_input(
                TrackedProvider {
                    cleanup_ran: Arc::clone(&cleanup_ran),
                },
                1,
            ))
            .await
            .unwrap();
        let dependent = root
            .spawn(PreparedPlugin::from_input(PassiveDependent, ()))
            .await
            .unwrap();
        let bomb_armed = Arc::new(AtomicBool::new(false));
        let bystander = root
            .spawn(PreparedPlugin::from_input(
                BystanderBombPlugin,
                ArmedDropBomb(Arc::clone(&bomb_armed)),
            ))
            .await
            .unwrap();

        let bystander_weak = Arc::downgrade(&bystander.fiber);
        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *super::ERA_SNAPSHOT_DROP_PROBE.lock() = Some(Arc::new(super::EraSnapshotDropProbe {
            target: source.id(),
            reached: Arc::clone(&reached),
            resume: Arc::clone(&resume),
        }));
        let _reset = SnapshotProbeReset;

        // Attribute `era_swap` to `dependent` so `recursion_err` is populated
        // (`owns_terminal_claim == false`) while `retained_snapshot` holds `bystander`.
        let swapping_source = source.clone();
        let dep_fiber = Arc::clone(&dependent.fiber);
        let swap_task = tokio::spawn(async move {
            crate::fiber::settle_ctx::bracket(
                dep_fiber,
                swapping_source.era_swap(PreparedChange::from_input::<TrackedProvider>(2)),
            )
            .await
        });

        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();

        bystander.dispose().await.unwrap();
        drop(bystander);
        while bystander_weak.strong_count() != 1 {
            tokio::task::yield_now().await;
        }
        bomb_armed.store(true, Ordering::SeqCst);

        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();

        let join_err = swap_task
            .await
            .expect_err("drop(retained_snapshot) panic must unwind era_swap");
        assert!(join_err.is_panic());

        // `AbandonSlotOnDrop` (`owns_terminal_claim == false`) released `source.slot`
        // without claiming terminal teardown on the live source!
        assert!(
            source.fiber.slot.is_idle(),
            "AbandonSlotOnDrop must restore INERTIA_IDLE on pre-claim unwind"
        );
        assert_eq!(source.ready().await.unwrap(), FiberState::Active);
        assert!(!cleanup_ran.load(Ordering::SeqCst));

        dependent.dispose().await.unwrap();
        source.dispose().await.unwrap();
        assert!(cleanup_ran.load(Ordering::SeqCst));
    }

    // ========================================================================
    // 4. Concurrency Post-Claim Unwind Probe (`owns_terminal_claim == true`)
    // ========================================================================

    async fn post_claim_retained_snapshot_drop_panic_completes_claimed_dispose() {
        let root = Context::new();
        root.root.deps.disable_for_test();

        let cleanup_ran = Arc::new(AtomicBool::new(false));
        let source = root
            .spawn(PreparedPlugin::from_input(
                TrackedProvider {
                    cleanup_ran: Arc::clone(&cleanup_ran),
                },
                1,
            ))
            .await
            .unwrap();
        let bomb_armed = Arc::new(AtomicBool::new(false));
        let bystander = root
            .spawn(PreparedPlugin::from_input(
                BystanderBombPlugin,
                ArmedDropBomb(Arc::clone(&bomb_armed)),
            ))
            .await
            .unwrap();

        let bystander_weak = Arc::downgrade(&bystander.fiber);
        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *super::ERA_SNAPSHOT_DROP_PROBE.lock() = Some(Arc::new(super::EraSnapshotDropProbe {
            target: source.id(),
            reached: Arc::clone(&reached),
            resume: Arc::clone(&resume),
        }));
        let _reset = SnapshotProbeReset;

        // No recursion: `claim_terminal_while_gated()` returns `false` and commits
        // `teardown_claimed = true` (`owns_terminal_claim = true`), then pauses
        // immediately before `drop(retained_snapshot)`.
        let swapping_source = source.clone();
        let swap_task = tokio::spawn(async move {
            swapping_source
                .era_swap(PreparedChange::from_input::<TrackedProvider>(2))
                .await
        });

        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();

        bystander.dispose().await.unwrap();
        drop(bystander);
        while bystander_weak.strong_count() != 1 {
            tokio::task::yield_now().await;
        }
        bomb_armed.store(true, Ordering::SeqCst);

        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();

        let join_err = swap_task
            .await
            .expect_err("drop(retained_snapshot) panic must unwind era_swap");
        assert!(join_err.is_panic());

        // Because `owns_terminal_claim` was `true`, `AbandonSlotOnDrop` handed off
        // `complete_claimed_dispose()` to `RuntimeBinding::spawn_completion`, so
        // `source.dispose().await` joins terminal completion instead of deadlocking!
        source
            .dispose()
            .await
            .expect("joining post-claim unwind disposal must terminate cleanly");
        assert!(cleanup_ran.load(Ordering::SeqCst));
        assert_eq!(source.state(), FiberState::Disposed);
        assert!(source.fiber.slot.is_idle());
        assert_eq!(
            root.runtime_snapshot().fibers().len(),
            1,
            "only Root remains resident after source and bystander unlink"
        );
    }
}
