//! Table-driven spawn outcome parity suite comparing ordinary `Context::spawn`
//! against `__internal::spawn_prepared_retaining_initial_failure`.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use cordis_core::__internal::{RetainedSpawnOutcome, spawn_prepared_retaining_initial_failure};
use cordis_core::lifecycle::{PluginFailureKind, SpawnError};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use harness::cordis_test;
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// ============================================================================
// 1. Runner & Rig
// ============================================================================

#[derive(Clone, Copy)]
enum ApplyBehavior {
    Succeed,
    ReturnError(&'static str),
    Panic(&'static str),
    BlockUntilCancelled,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct SyntheticApplyError(&'static str);

struct OutcomeProbePlugin {
    behavior: ApplyBehavior,
    cleanups_ran: Arc<AtomicUsize>,
    cleanup_done: Option<Arc<tokio::sync::Notify>>,
    entered: Option<Arc<tokio::sync::Notify>>,
}

impl Plugin for OutcomeProbePlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = SyntheticApplyError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), SyntheticApplyError> {
        let cleanups_ran = self.cleanups_ran.clone();
        let cleanup_done = self.cleanup_done.clone();
        ctx.effect_sync(move || -> Result<(), Infallible> {
            cleanups_ran.fetch_add(1, Ordering::SeqCst);
            if let Some(done) = &cleanup_done {
                done.notify_one();
            }
            Ok(())
        })
        .expect("register generation cleanup before failure or completion");

        match self.behavior {
            ApplyBehavior::Succeed => Ok(()),
            ApplyBehavior::ReturnError(msg) => Err(SyntheticApplyError(msg)),
            ApplyBehavior::Panic(msg) => panic!("{msg}"),
            ApplyBehavior::BlockUntilCancelled => {
                if let Some(entered) = &self.entered {
                    entered.notify_one();
                }
                std::future::pending::<()>().await;
                Ok(())
            }
        }
    }
}

cordis_test! {
    async fn spawn_outcome_parity_table_holds() {
        run_spawn_outcome_parity_table().await;
    }

    async fn inactive_context_and_caller_cancelled_spawn_parity_hold() {
        run_inactive_and_cancelled_parity().await;
    }
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

struct SpawnOutcomeCase {
    name: &'static str,
    behavior: ApplyBehavior,
    expected_failure: Option<(PluginFailureKind, &'static str)>,
    expect_cleanup_during_spawn: usize,
    expect_resident_on_retained: bool,
}

const SPAWN_OUTCOME_CASES: &[SpawnOutcomeCase] = &[
    SpawnOutcomeCase {
        name: "initial_apply_succeeds_to_active_quiescence",
        behavior: ApplyBehavior::Succeed,
        expected_failure: None,
        expect_cleanup_during_spawn: 0,
        expect_resident_on_retained: true,
    },
    SpawnOutcomeCase {
        name: "initial_apply_returned_error_rolls_back_effects_and_differs_only_in_residency",
        behavior: ApplyBehavior::ReturnError("apply-boom"),
        expected_failure: Some((PluginFailureKind::ReturnedError, "apply-boom")),
        expect_cleanup_during_spawn: 1,
        expect_resident_on_retained: true,
    },
    SpawnOutcomeCase {
        name: "initial_apply_panic_contains_unwind_and_differs_only_in_residency",
        behavior: ApplyBehavior::Panic("apply-panic-payload"),
        expected_failure: Some((PluginFailureKind::Panic, "apply-panic-payload")),
        expect_cleanup_during_spawn: 1,
        expect_resident_on_retained: true,
    },
];

async fn run_spawn_outcome_parity_table() {
    let mut failures = Vec::new();

    for case in SPAWN_OUTCOME_CASES {
        // Path A: Public `Context::spawn` unlinks failed initial apply immediately.
        let std_root = Context::new();
        let std_cleanups = Arc::new(AtomicUsize::new(0));
        let std_res = std_root
            .spawn(PreparedPlugin::from_input(
                OutcomeProbePlugin {
                    behavior: case.behavior,
                    cleanups_ran: std_cleanups.clone(),
                    cleanup_done: None,
                    entered: None,
                },
                (),
            ))
            .await;

        if std_cleanups.load(Ordering::SeqCst) != case.expect_cleanup_during_spawn {
            failures.push(format!(
                "{} [public]: expected cleanup_count={}, got {}",
                case.name,
                case.expect_cleanup_during_spawn,
                std_cleanups.load(Ordering::SeqCst)
            ));
        }

        // Path B: `__internal::spawn_prepared_retaining_initial_failure` retains Failed Fiber.
        let ret_root = Context::new();
        let ret_cleanups = Arc::new(AtomicUsize::new(0));
        let ret_res = spawn_prepared_retaining_initial_failure(
            &ret_root,
            PreparedPlugin::from_input(
                OutcomeProbePlugin {
                    behavior: case.behavior,
                    cleanups_ran: ret_cleanups.clone(),
                    cleanup_done: None,
                    entered: None,
                },
                (),
            ),
        )
        .await;

        if ret_cleanups.load(Ordering::SeqCst) != case.expect_cleanup_during_spawn {
            failures.push(format!(
                "{} [retained]: expected cleanup_count={}, got {}",
                case.name,
                case.expect_cleanup_during_spawn,
                ret_cleanups.load(Ordering::SeqCst)
            ));
        }

        match (case.expected_failure, std_res, ret_res) {
            (None, Ok(std_h), Ok(RetainedSpawnOutcome::Ready(ret_h))) => {
                if std_h.state() != FiberState::Active || ret_h.state() != FiberState::Active {
                    failures.push(format!(
                        "{}: expected Active state on both paths",
                        case.name
                    ));
                }
                std_h.dispose().await.unwrap();
                ret_h.dispose().await.unwrap();
                if std_cleanups.load(Ordering::SeqCst) != 1
                    || ret_cleanups.load(Ordering::SeqCst) != 1
                {
                    failures.push(format!("{}: dispose did not run cleanup once", case.name));
                }
            }
            (
                Some((exp_kind, exp_msg)),
                Err(SpawnError::InitialApply(std_fail)),
                Ok(RetainedSpawnOutcome::Failed {
                    handle: ret_h,
                    failure: ret_fail,
                }),
            ) => {
                if std_fail.kind() != exp_kind
                    || ret_fail.kind() != exp_kind
                    || !std_fail.diagnostic().contains(exp_msg)
                    || std_fail.diagnostic() != ret_fail.diagnostic()
                {
                    failures.push(format!(
                        "{}: failure diagnostic mismatch ({:?} vs {:?})",
                        case.name, std_fail, ret_fail
                    ));
                }
                // Public path unlinked the failed child (only root remains);
                // retained path keeps the Failed Fiber resident until explicit dispose().
                if std_root.runtime_snapshot().fibers().len() != 1 {
                    failures.push(format!(
                        "{}: public spawn left failed fiber resident",
                        case.name
                    ));
                }
                let ret_resident = ret_root.runtime_snapshot().fibers().len() == 2;
                if ret_resident != case.expect_resident_on_retained
                    || ret_h.state() != FiberState::Failed
                {
                    failures.push(format!(
                        "{}: retained failed fiber residency/state mismatch",
                        case.name
                    ));
                }
                ret_h.dispose().await.unwrap();
                if ret_root.runtime_snapshot().fibers().len() != 1
                    || ret_cleanups.load(Ordering::SeqCst) != 1
                {
                    failures.push(format!(
                        "{}: disposing retained failed fiber re-ran cleanup or leaked residency",
                        case.name
                    ));
                }
            }
            (_, s_other, r_other) => {
                failures.push(format!(
                    "{}: unexpected outcome pair (public={:?}, retained={:?})",
                    case.name,
                    s_other.err(),
                    r_other.err()
                ));
            }
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ============================================================================
// 3. Boundary & Fail-Closed Table + 4. Caller Cancellation Teardown Probe
// ============================================================================

struct CaptureChildContext(Arc<Mutex<Option<Context>>>);

impl Plugin for CaptureChildContext {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        *self.0.lock() = Some(ctx);
        Ok(())
    }
}

async fn run_inactive_and_cancelled_parity() {
    // 1. Pre-commit InactiveContext parity on a disposed spawning context.
    let root = Context::new();
    let captured = Arc::new(Mutex::new(None));
    let parent = root
        .spawn(PreparedPlugin::from_input(
            CaptureChildContext(captured.clone()),
            (),
        ))
        .await
        .unwrap();
    let dead_ctx = captured.lock().take().unwrap();
    parent.dispose().await.unwrap();

    let cleanups = Arc::new(AtomicUsize::new(0));
    let std_err = dead_ctx
        .spawn(PreparedPlugin::from_input(
            OutcomeProbePlugin {
                behavior: ApplyBehavior::Succeed,
                cleanups_ran: cleanups.clone(),
                cleanup_done: None,
                entered: None,
            },
            (),
        ))
        .await
        .expect_err("disposed context rejects public spawn");
    let ret_err = match spawn_prepared_retaining_initial_failure(
        &dead_ctx,
        PreparedPlugin::from_input(
            OutcomeProbePlugin {
                behavior: ApplyBehavior::Succeed,
                cleanups_ran: cleanups.clone(),
                cleanup_done: None,
                entered: None,
            },
            (),
        ),
    )
    .await
    {
        Ok(_) => panic!("disposed context must reject retained spawn"),
        Err(err) => err,
    };
    assert!(matches!(std_err, SpawnError::InactiveContext));
    assert!(matches!(ret_err, SpawnError::InactiveContext));
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);

    // 2. Caller-cancelled in-flight spawn detaches CreationGuard teardown on both paths.
    for retain_mode in [false, true] {
        let cancel_root = Context::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let cleanup_done = Arc::new(tokio::sync::Notify::new());
        let cancel_cleanups = Arc::new(AtomicUsize::new(0));
        let plugin = PreparedPlugin::from_input(
            OutcomeProbePlugin {
                behavior: ApplyBehavior::BlockUntilCancelled,
                cleanups_ran: cancel_cleanups.clone(),
                cleanup_done: Some(cleanup_done.clone()),
                entered: Some(entered.clone()),
            },
            (),
        );
        let completed_cleanup = cleanup_done.notified();
        tokio::pin!(completed_cleanup);
        completed_cleanup.as_mut().enable();
        let jh = if retain_mode {
            let r = cancel_root.clone();
            tokio::spawn(async move {
                let _ = spawn_prepared_retaining_initial_failure(&r, plugin).await;
            })
        } else {
            let r = cancel_root.clone();
            tokio::spawn(async move {
                let _ = r.spawn(plugin).await;
            })
        };
        entered.notified().await;
        jh.abort();
        let _ = jh.await;

        // Deterministically await detached CreationGuard effect cleanup & residency unlink.
        completed_cleanup.await;
        while cancel_root.runtime_snapshot().fibers().len() != 1 {
            tokio::task::yield_now().await;
        }
        assert_eq!(cancel_cleanups.load(Ordering::SeqCst), 1);
        assert_eq!(cancel_root.runtime_snapshot().fibers().len(), 1);
    }
}

struct SnapshotService;

impl cordis_core::Service for SnapshotService {
    const NAME: &'static str = "cordis.test.snapshot.service";
}

struct SnapshotProbePlugin(Arc<AtomicUsize>);

impl Plugin for SnapshotProbePlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let counter = self.0.clone();
        let _ = ctx.provide::<SnapshotService>(Arc::new(SnapshotService));
        let _ = ctx.effect_sync(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        });
        Ok(())
    }
}

cordis_test! {
    async fn internal_dispose_fiber_graph_drains_live_fibers_and_formats_snapshots() {
        let root = Context::new();
        let cleanups = Arc::new(AtomicUsize::new(0));
        let _fiber = root
            .spawn(PreparedPlugin::from_input(
                SnapshotProbePlugin(cleanups.clone()),
                (),
            ))
            .await
            .expect("probe plugin spawns");

        let snapshot = root.runtime_snapshot();
        assert_eq!(snapshot.services().len(), 1);
        let svc_dbg = format!("{:?}", snapshot.services()[0]);
        assert!(
            svc_dbg.contains("ServiceSnapshot") && svc_dbg.contains("cordis.test.snapshot.service"),
            "unexpected ServiceSnapshot Debug output: {svc_dbg}"
        );

        let domain_shutdown =
            cordis_core::RuntimeDomainShutdown::new(|| Box::pin(async { Ok(()) }));
        let id_dbg = format!("{:?}", domain_shutdown.identity());
        let sd_dbg = format!("{domain_shutdown:?}");
        assert!(
            id_dbg.contains("RuntimeDomainIdentity"),
            "unexpected RuntimeDomainIdentity Debug output: {id_dbg}"
        );
        assert!(
            sd_dbg.contains("RuntimeDomainShutdown") && sd_dbg.contains("RuntimeDomainIdentity"),
            "unexpected RuntimeDomainShutdown Debug output: {sd_dbg}"
        );

        cordis_core::__internal::dispose_fiber_graph(&root)
            .await
            .expect("dispose_fiber_graph succeeds outside effect callbacks");
        assert_eq!(cleanups.load(Ordering::SeqCst), 1);
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        assert!(root.runtime_snapshot().services().is_empty());
    }
}
