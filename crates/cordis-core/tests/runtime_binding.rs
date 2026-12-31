//! Integration contract suite for dual-handle `RuntimeBinding`, fallback completion
//! lifetime survival after `Root` drop, poll-unwind non-transfer, and checked-CAS
//! primitives exported across the sibling seam.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::convert::Infallible;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Once};
use std::task::{Context as TaskContext, Poll};

use cordis_core::__internal::{
    caller_driven_completion, detach_completion, execution_handle, fetch_checked_add_one_i32,
    fetch_checked_add_one_u32, fetch_checked_add_one_u64, fetch_checked_add_one_usize,
    fetch_increment_below_usize, fetch_saturating_add_u64, shared_execution_handle,
};
use cordis_core::{Context, Plugin, PreparedPlugin, RootConfig};
use harness::{SplitMix64, boundary, cordis_test};
use tokio::runtime as tokio_rt;
use tokio_rt::{Builder as TokioBuilder, Runtime as TokioRuntime, RuntimeFlavor};

// ============================================================================
// 1. Runner & Rig
// ============================================================================

fn ensure_shared_unattached_warmed() {
    static WARM: Once = Once::new();
    if WARM.is_completed() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _serial_only = harness::FdLeakGuard::capture("shared_unattached_warmup");
        WARM.call_once(|| {
            let flavor = std::thread::spawn(|| shared_execution_handle().runtime_flavor())
                .join()
                .expect("off-runtime shared_execution_handle warmup");
            assert_eq!(flavor, RuntimeFlavor::MultiThread);
        });
        std::panic::resume_unwind(Box::new(()));
    }));
}

fn run_serialized_runtime_test(name: &'static str, body: impl FnOnce()) {
    ensure_shared_unattached_warmed();
    let fd_guard = harness::FdLeakGuard::capture(name);
    body();
    fd_guard.verify_zero_delta();
}

fn make_mt_runtime(thread_name: &'static str) -> TokioRuntime {
    TokioBuilder::new_multi_thread()
        .worker_threads(1)
        .thread_name(thread_name)
        .enable_all()
        .build()
        .expect("build multi-thread test runtime")
}

fn make_ct_runtime() -> TokioRuntime {
    TokioBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread test runtime")
}

fn thread_name_on(handle: &tokio::runtime::Handle) -> String {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        let name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_owned();
        let _ = tx.send(name);
    });
    rx.recv_timeout(std::time::Duration::from_secs(3))
        .expect("spawned probe task must report worker thread name")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingOrigin {
    ExplicitMultiThread,
    AmbientMultiThread,
    EphemeralCurrentThread,
    OffRuntime,
    SharedUnattached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryScope {
    OffRuntime,
    EphemeralCurrentThread,
    SeparateCallerMultiThread,
}

struct RuntimeHandleMatrixCase {
    name: &'static str,
    origin: BindingOrigin,
    query: QueryScope,
    expected_worker_prefix: &'static str,
}

fn run_handle_matrix(cases: &[RuntimeHandleMatrixCase]) {
    ensure_shared_unattached_warmed();
    let mut failures = Vec::new();

    for case in cases {
        let explicit_rt = make_mt_runtime("explicit-rt-worker");
        let ambient_rt = make_mt_runtime("ambient-rt-worker");
        let caller_mt_rt = make_mt_runtime("caller-mt-worker");

        let maybe_ctx = match case.origin {
            BindingOrigin::ExplicitMultiThread => Some(Context::with_config(
                RootConfig::new().with_runtime(explicit_rt.handle().clone()),
            )),
            BindingOrigin::AmbientMultiThread => {
                let _enter = ambient_rt.enter();
                Some(Context::new())
            }
            BindingOrigin::EphemeralCurrentThread => {
                let ephemeral = make_ct_runtime();
                let ctx = {
                    let _enter = ephemeral.enter();
                    Context::new()
                };
                // Drop the ephemeral CurrentThread runtime before querying to prove
                // Context never captured a dangling single-thread handle.
                drop(ephemeral);
                Some(ctx)
            }
            BindingOrigin::OffRuntime => Some(Context::new()),
            BindingOrigin::SharedUnattached => None,
        };

        let handle = match case.query {
            QueryScope::OffRuntime => match &maybe_ctx {
                Some(ctx) => execution_handle(ctx),
                None => shared_execution_handle(),
            },
            QueryScope::EphemeralCurrentThread => {
                let caller_ct = make_ct_runtime();
                let resolved = {
                    let _enter = caller_ct.enter();
                    match &maybe_ctx {
                        Some(ctx) => execution_handle(ctx),
                        None => shared_execution_handle(),
                    }
                };
                drop(caller_ct);
                resolved
            }
            QueryScope::SeparateCallerMultiThread => {
                let _enter = caller_mt_rt.enter();
                match &maybe_ctx {
                    Some(ctx) => execution_handle(ctx),
                    None => shared_execution_handle(),
                }
            }
        };

        if handle.runtime_flavor() != RuntimeFlavor::MultiThread {
            failures.push(format!(
                "[{}] expected MultiThread flavor, got {:?}",
                case.name,
                handle.runtime_flavor()
            ));
            continue;
        }

        let worker = thread_name_on(&handle);
        if !worker.starts_with(case.expected_worker_prefix) {
            failures.push(format!(
                "[{}] expected worker thread prefix {:?}, got {:?}",
                case.name, case.expected_worker_prefix, worker
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "RuntimeHandleMatrixCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

const HANDLE_MATRIX_CASES: &[RuntimeHandleMatrixCase] = &[
    RuntimeHandleMatrixCase {
        name: "explicit_mt_queried_off_runtime_uses_explicit",
        origin: BindingOrigin::ExplicitMultiThread,
        query: QueryScope::OffRuntime,
        expected_worker_prefix: "explicit-rt-worker",
    },
    RuntimeHandleMatrixCase {
        name: "explicit_mt_queried_inside_caller_mt_still_uses_explicit",
        origin: BindingOrigin::ExplicitMultiThread,
        query: QueryScope::SeparateCallerMultiThread,
        expected_worker_prefix: "explicit-rt-worker",
    },
    RuntimeHandleMatrixCase {
        name: "explicit_mt_queried_inside_ephemeral_ct_uses_explicit",
        origin: BindingOrigin::ExplicitMultiThread,
        query: QueryScope::EphemeralCurrentThread,
        expected_worker_prefix: "explicit-rt-worker",
    },
    RuntimeHandleMatrixCase {
        name: "ambient_mt_queried_off_runtime_uses_captured_ambient",
        origin: BindingOrigin::AmbientMultiThread,
        query: QueryScope::OffRuntime,
        expected_worker_prefix: "ambient-rt-worker",
    },
    RuntimeHandleMatrixCase {
        name: "ambient_mt_queried_inside_ephemeral_ct_filters_ct_and_uses_captured_ambient",
        origin: BindingOrigin::AmbientMultiThread,
        query: QueryScope::EphemeralCurrentThread,
        expected_worker_prefix: "ambient-rt-worker",
    },
    RuntimeHandleMatrixCase {
        name: "ambient_mt_queried_inside_live_caller_mt_prefers_caller_mt",
        origin: BindingOrigin::AmbientMultiThread,
        query: QueryScope::SeparateCallerMultiThread,
        expected_worker_prefix: "caller-mt-worker",
    },
    RuntimeHandleMatrixCase {
        name: "ephemeral_ct_origin_ignores_ct_and_falls_back_to_completion_off_runtime",
        origin: BindingOrigin::EphemeralCurrentThread,
        query: QueryScope::OffRuntime,
        expected_worker_prefix: "cordis-completion",
    },
    RuntimeHandleMatrixCase {
        name: "ephemeral_ct_origin_queried_in_another_ephemeral_ct_uses_completion",
        origin: BindingOrigin::EphemeralCurrentThread,
        query: QueryScope::EphemeralCurrentThread,
        expected_worker_prefix: "cordis-completion",
    },
    RuntimeHandleMatrixCase {
        name: "off_runtime_origin_queried_off_runtime_uses_completion",
        origin: BindingOrigin::OffRuntime,
        query: QueryScope::OffRuntime,
        expected_worker_prefix: "cordis-completion",
    },
    RuntimeHandleMatrixCase {
        name: "shared_unattached_queried_inside_ephemeral_ct_uses_completion",
        origin: BindingOrigin::SharedUnattached,
        query: QueryScope::EphemeralCurrentThread,
        expected_worker_prefix: "cordis-completion",
    },
    RuntimeHandleMatrixCase {
        name: "shared_unattached_queried_inside_caller_mt_uses_caller_mt",
        origin: BindingOrigin::SharedUnattached,
        query: QueryScope::SeparateCallerMultiThread,
        expected_worker_prefix: "caller-mt-worker",
    },
];

#[test]
fn runtime_execution_handle_matrix_filters_current_thread_and_honors_precedence() {
    run_serialized_runtime_test(
        "runtime_execution_handle_matrix_filters_current_thread_and_honors_precedence",
        || run_handle_matrix(HANDLE_MATRIX_CASES),
    );
}

// ============================================================================
// 3. Boundary & Fail-Closed Table
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum CasProbeKind {
    CheckedU64 {
        start: u64,
        expected: Option<u64>,
        after: u64,
    },
    CheckedUsize {
        start: usize,
        expected: Option<usize>,
        after: usize,
    },
    CheckedU32 {
        start: u32,
        expected: Option<u32>,
        after: u32,
    },
    CheckedI32 {
        start: i32,
        expected: Option<i32>,
        after: i32,
    },
    BelowLimitUsize {
        start: usize,
        limit: usize,
        expected: Option<usize>,
        after: usize,
    },
    SaturatingU64 {
        start: u64,
        delta: u64,
        expected_prev: u64,
        after: u64,
    },
}

struct CheckedCasBoundaryCase {
    name: &'static str,
    probe: CasProbeKind,
}

const CAS_BOUNDARY_CASES: &[CheckedCasBoundaryCase] = &[
    CheckedCasBoundaryCase {
        name: "u64_zero_increments_to_one",
        probe: CasProbeKind::CheckedU64 {
            start: 0,
            expected: Some(0),
            after: 1,
        },
    },
    CheckedCasBoundaryCase {
        name: "u64_max_minus_one_reaches_max",
        probe: CasProbeKind::CheckedU64 {
            start: u64::MAX - 1,
            expected: Some(u64::MAX - 1),
            after: u64::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "u64_max_fails_closed_without_wrap",
        probe: CasProbeKind::CheckedU64 {
            start: u64::MAX,
            expected: None,
            after: u64::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "usize_max_minus_one_reaches_max",
        probe: CasProbeKind::CheckedUsize {
            start: usize::MAX - 1,
            expected: Some(usize::MAX - 1),
            after: usize::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "usize_max_fails_closed_without_wrap",
        probe: CasProbeKind::CheckedUsize {
            start: usize::MAX,
            expected: None,
            after: usize::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "u32_max_minus_one_reaches_max",
        probe: CasProbeKind::CheckedU32 {
            start: u32::MAX - 1,
            expected: Some(u32::MAX - 1),
            after: u32::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "u32_max_fails_closed_without_wrap",
        probe: CasProbeKind::CheckedU32 {
            start: u32::MAX,
            expected: None,
            after: u32::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "i32_negative_one_crosses_zero",
        probe: CasProbeKind::CheckedI32 {
            start: -1,
            expected: Some(-1),
            after: 0,
        },
    },
    CheckedCasBoundaryCase {
        name: "i32_max_minus_one_reaches_max",
        probe: CasProbeKind::CheckedI32 {
            start: i32::MAX - 1,
            expected: Some(i32::MAX - 1),
            after: i32::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "i32_max_fails_closed_without_signed_overflow",
        probe: CasProbeKind::CheckedI32 {
            start: i32::MAX,
            expected: None,
            after: i32::MAX,
        },
    },
    CheckedCasBoundaryCase {
        name: "below_limit_zero_limit_refuses_immediately",
        probe: CasProbeKind::BelowLimitUsize {
            start: 0,
            limit: 0,
            expected: None,
            after: 0,
        },
    },
    CheckedCasBoundaryCase {
        name: "below_limit_admits_last_slot_below_cap",
        probe: CasProbeKind::BelowLimitUsize {
            start: 63,
            limit: 64,
            expected: Some(63),
            after: 64,
        },
    },
    CheckedCasBoundaryCase {
        name: "below_limit_at_cap_refuses_without_mutation",
        probe: CasProbeKind::BelowLimitUsize {
            start: 64,
            limit: 64,
            expected: None,
            after: 64,
        },
    },
    CheckedCasBoundaryCase {
        name: "below_limit_above_cap_refuses_without_mutation",
        probe: CasProbeKind::BelowLimitUsize {
            start: 99,
            limit: 64,
            expected: None,
            after: 99,
        },
    },
    CheckedCasBoundaryCase {
        name: "saturating_u64_exact_addition",
        probe: CasProbeKind::SaturatingU64 {
            start: 1_250,
            delta: 750,
            expected_prev: 1_250,
            after: 2_000,
        },
    },
    CheckedCasBoundaryCase {
        name: "saturating_u64_clamps_at_max",
        probe: CasProbeKind::SaturatingU64 {
            start: u64::MAX - 10,
            delta: 100,
            expected_prev: u64::MAX - 10,
            after: u64::MAX,
        },
    },
];

#[test]
fn sibling_checked_cas_boundary_table() {
    let mut failures = Vec::new();

    for case in CAS_BOUNDARY_CASES {
        match case.probe {
            CasProbeKind::CheckedU64 {
                start,
                expected,
                after,
            } => {
                let cell = AtomicU64::new(start);
                let got = fetch_checked_add_one_u64(&cell, Ordering::SeqCst);
                let end = cell.load(Ordering::SeqCst);
                if got != expected || end != after {
                    failures.push(format!(
                        "[{}] expected ({expected:?}, {after}), got ({got:?}, {end})",
                        case.name
                    ));
                }
            }
            CasProbeKind::CheckedUsize {
                start,
                expected,
                after,
            } => {
                let cell = AtomicUsize::new(start);
                let got = fetch_checked_add_one_usize(&cell, Ordering::SeqCst);
                let end = cell.load(Ordering::SeqCst);
                if got != expected || end != after {
                    failures.push(format!(
                        "[{}] expected ({expected:?}, {after}), got ({got:?}, {end})",
                        case.name
                    ));
                }
            }
            CasProbeKind::CheckedU32 {
                start,
                expected,
                after,
            } => {
                let cell = AtomicU32::new(start);
                let got = fetch_checked_add_one_u32(&cell, Ordering::SeqCst);
                let end = cell.load(Ordering::SeqCst);
                if got != expected || end != after {
                    failures.push(format!(
                        "[{}] expected ({expected:?}, {after}), got ({got:?}, {end})",
                        case.name
                    ));
                }
            }
            CasProbeKind::CheckedI32 {
                start,
                expected,
                after,
            } => {
                let cell = AtomicI32::new(start);
                let got = fetch_checked_add_one_i32(&cell, Ordering::SeqCst);
                let end = cell.load(Ordering::SeqCst);
                if got != expected || end != after {
                    failures.push(format!(
                        "[{}] expected ({expected:?}, {after}), got ({got:?}, {end})",
                        case.name
                    ));
                }
            }
            CasProbeKind::BelowLimitUsize {
                start,
                limit,
                expected,
                after,
            } => {
                let cell = AtomicUsize::new(start);
                let got = fetch_increment_below_usize(&cell, limit);
                let end = cell.load(Ordering::SeqCst);
                if got != expected || end != after {
                    failures.push(format!(
                        "[{}] expected ({expected:?}, {after}), got ({got:?}, {end})",
                        case.name
                    ));
                }
            }
            CasProbeKind::SaturatingU64 {
                start,
                delta,
                expected_prev,
                after,
            } => {
                let cell = AtomicU64::new(start);
                let got = fetch_saturating_add_u64(&cell, delta);
                let end = cell.load(Ordering::SeqCst);
                if got != expected_prev || end != after {
                    failures.push(format!(
                        "[{}] expected ({expected_prev}, {after}), got ({got}, {end})",
                        case.name
                    ));
                }
            }
        }
    }

    assert!(
        failures.is_empty(),
        "CheckedCasBoundaryCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

struct PanicOnFirstPoll {
    polls: Arc<AtomicUsize>,
}

impl Future for PanicOnFirstPoll {
    type Output = u64;

    fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<u64> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        panic!("poll unwind must not transfer to fallback runtime");
    }
}

#[test]
fn caller_driven_poll_unwind_relays_once_without_fallback_transfer() {
    run_serialized_runtime_test(
        "caller_driven_poll_unwind_relays_once_without_fallback_transfer",
        || {
            let rt = make_ct_runtime();
            let polls = Arc::new(AtomicUsize::new(0));
            let probe_polls = Arc::clone(&polls);

            let unwind = catch_unwind(AssertUnwindSafe(|| {
                rt.block_on(async move {
                    caller_driven_completion(PanicOnFirstPoll { polls: probe_polls }).await
                })
            }));
            drop(rt);

            let payload = unwind.expect_err("caller_driven_completion must relay poll panic");
            assert_eq!(
                payload.downcast_ref::<&'static str>().copied(),
                Some("poll unwind must not transfer to fallback runtime")
            );
            assert_eq!(
                polls.load(Ordering::SeqCst),
                1,
                "panicking future must never be re-polled on fallback transfer"
            );
        },
    );
}

// ============================================================================
// 4. Concurrency, Root-Drop Survival & SplitMix64 Reference-Model Probes
// ============================================================================

struct SlowAsyncCleanupPlugin {
    boundary: parking_lot::Mutex<Option<harness::Boundary>>,
    finished: Arc<AtomicBool>,
    done_tx: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Plugin for SlowAsyncCleanupPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let gate = self
            .boundary
            .lock()
            .take()
            .expect("single initial apply consumes cleanup boundary");
        let finished = Arc::clone(&self.finished);
        let done_tx = self
            .done_tx
            .lock()
            .take()
            .expect("single initial apply consumes completion sender");
        ctx.effect(move || async move {
            gate.stop().await;
            finished.store(true, Ordering::SeqCst);
            let _ = done_tx.send(());
        })
        .expect("live apply generation admits async cleanup");
        Ok(())
    }
}

cordis_test! {
    async fn cancelled_dispose_survives_root_drop_on_owned_completion_runtime() {
        let (gate, mut control) = boundary("root_drop_completion_survival");
        let finished = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();

        // Construct Context off-runtime (via spawn_blocking) so `captured` is None and
        // its lifecycle completion tasks rely strictly on its owned fallback runtime.
        let root = tokio::task::spawn_blocking(Context::new)
            .await
            .expect("off-runtime Context::new");
        let handle = root
            .spawn(PreparedPlugin::from_input(
                SlowAsyncCleanupPlugin {
                    boundary: parking_lot::Mutex::new(Some(gate)),
                    finished: Arc::clone(&finished),
                    done_tx: parking_lot::Mutex::new(Some(done_tx)),
                },
                (),
            ))
            .await
            .expect("spawn SlowAsyncCleanupPlugin");

        let disposing_handle = handle.clone();
        let dispose_task = tokio::spawn(async move {
            let _ = disposing_handle.dispose().await;
        });

        control.entered().await;
        // Cancel the caller's dispose wait AND drop both FiberHandle and Root Context
        // while the async cleanup is still suspended on the fallback runtime.
        dispose_task.abort();
        let _ = dispose_task.await;
        drop(handle);
        drop(root);

        assert!(
            !finished.load(Ordering::SeqCst),
            "cleanup must still be paused at boundary before release"
        );
        control.release();

        done_rx
            .await
            .expect("RuntimeBinding keepalive must finish async cleanup after Root drop");
        assert!(finished.load(Ordering::SeqCst));
    }
}

#[test]
fn detached_work_transfers_to_fallback_when_origin_multi_thread_runtime_shuts_down() {
    run_serialized_runtime_test(
        "detached_work_transfers_to_fallback_when_origin_multi_thread_runtime_shuts_down",
        || {
            let origin_rt = make_mt_runtime("ephemeral-origin-mt");
            let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);

            {
                let _enter = origin_rt.enter();
                detach_completion(async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    let worker = std::thread::current()
                        .name()
                        .unwrap_or("<unnamed>")
                        .to_owned();
                    let _ = finished_tx.send(worker);
                });
            }

            entered_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("detached task polled to Pending on origin multi-thread runtime");
            // Shut down the origin multi-thread runtime immediately; DetachedWork::drop
            // must transfer the pending future onto the completion fallback runtime.
            drop(origin_rt);
            let _ = release_tx.send(());

            let completion_worker = finished_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("transferred DetachedWork must finish on fallback completion runtime");
            assert!(
                completion_worker.starts_with("cordis-completion"),
                "expected completion on cordis-completion worker, got {completion_worker:?}"
            );
        },
    );
}

#[test]
fn splitmix64_contention_matches_reference_quota_and_saturating_sum() {
    const THREADS: usize = 4;
    const OPS_PER_THREAD: usize = 512;
    const QUOTA_LIMIT: usize = 777;

    let quota = Arc::new(AtomicUsize::new(0));
    let sat_sum = Arc::new(AtomicU64::new(u64::MAX - 50_000));
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::with_capacity(THREADS);
    let mut reference_deltas = Vec::with_capacity(THREADS * OPS_PER_THREAD);

    for tid in 0..THREADS {
        let mut rng = SplitMix64::new(0xC02D_1501_u64 ^ (tid as u64 * 0x9E37));
        let mut thread_deltas = Vec::with_capacity(OPS_PER_THREAD);
        for _ in 0..OPS_PER_THREAD {
            let d = (rng.next_u64() % 64) + 1;
            thread_deltas.push(d);
            reference_deltas.push(d);
        }

        let quota = Arc::clone(&quota);
        let sat_sum = Arc::clone(&sat_sum);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut admitted = 0usize;
            for delta in thread_deltas {
                if fetch_increment_below_usize(&quota, QUOTA_LIMIT).is_some() {
                    admitted += 1;
                }
                let _ = fetch_saturating_add_u64(&sat_sum, delta);
            }
            admitted
        }));
    }

    let total_admitted: usize = handles
        .into_iter()
        .map(|h| h.join().expect("CAS worker panicked"))
        .sum();
    let expected_sat = reference_deltas
        .into_iter()
        .fold(u64::MAX - 50_000, u64::saturating_add);

    assert_eq!(total_admitted, QUOTA_LIMIT);
    assert_eq!(quota.load(Ordering::SeqCst), QUOTA_LIMIT);
    assert_eq!(sat_sum.load(Ordering::SeqCst), expected_sat);
}
