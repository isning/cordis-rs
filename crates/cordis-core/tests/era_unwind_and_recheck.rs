//! Integration contract suite for managed `InertiaSlot::drive_committed_recheck`
//! background convergence across non-Tokio caller cancellation and `era_swap`
//! `AbandonSlotOnDrop` unwind safety across pre-claim and post-claim destructor panics.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::convert::Infallible;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll, Waker};

use cordis_core::lifecycle::{EraSwapError, LifecycleOperation};
use cordis_core::{
    Context, FiberHandle, FiberState, InjectSpec, Plugin, PreparedChange, PreparedPlugin,
    RootConfig, Service,
};
use harness::{boundary, cordis_test};
use parking_lot::Mutex;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct DriftSignal(u64);

impl Service for DriftSignal {
    const NAME: &'static str = "managed-recheck/drift-signal";
}

struct ControlledDependent {
    applies: Arc<AtomicUsize>,
    seen_values: Arc<Mutex<Vec<u64>>>,
    worker_names: Arc<Mutex<Vec<String>>>,
    pause_on_apply: Option<usize>,
    gate: Arc<Mutex<Option<harness::Boundary>>>,
}

impl Plugin for ControlledDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(DriftSignal::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(&self, ctx: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        let applies = Arc::clone(&self.applies);
        let seen_values = Arc::clone(&self.seen_values);
        let worker_names = Arc::clone(&self.worker_names);
        let pause_on_apply = self.pause_on_apply;
        let gate = Arc::clone(&self.gate);
        async move {
            let ordinal = applies.fetch_add(1, Ordering::SeqCst) + 1;
            let current_thread = std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_owned();
            worker_names.lock().push(current_thread);
            let value = ctx
                .try_service::<DriftSignal>()
                .expect("required DriftSignal visible during apply")
                .0;
            seen_values.lock().push(value);
            let maybe_boundary = if pause_on_apply == Some(ordinal) {
                gate.lock().take()
            } else {
                None
            };
            if let Some(boundary) = maybe_boundary {
                boundary.stop().await;
            }
            Ok(())
        }
    }
}

fn poll_ready_once_off_tokio_and_drop(
    handle: &FiberHandle,
) -> Poll<Result<FiberState, cordis_core::lifecycle::ReadyError>> {
    let cloned = handle.clone();
    std::thread::spawn(move || {
        let mut fut = Box::pin(cloned.ready());
        let waker = Waker::noop();
        let mut cx = TaskContext::from_waker(waker);
        let first_poll = fut.as_mut().poll(&mut cx);
        drop(fut);
        first_poll
    })
    .join()
    .expect("off-runtime single-poll caller thread must not panic")
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum OffRuntimeMutation {
    ProvideInitial(u64),
    ReplaceOccurrence(u64),
    RemovePublication,
    TargetNeutralPayloadSet(u64),
}

struct ManagedRecheckCase {
    name: &'static str,
    use_explicit_runtime: bool,
    mutation: OffRuntimeMutation,
    expected_state: FiberState,
    expected_applies: usize,
    expected_last_seen: Option<u64>,
    expected_worker_prefix: Option<&'static str>,
}

const MANAGED_RECHECK_CASES: &[ManagedRecheckCase] = &[
    ManagedRecheckCase {
        name: "off_runtime_provide_converges_on_fallback_after_cancelled_non_tokio_ready",
        use_explicit_runtime: false,
        mutation: OffRuntimeMutation::ProvideInitial(11),
        expected_state: FiberState::Active,
        expected_applies: 1,
        expected_last_seen: Some(11),
        expected_worker_prefix: Some("cordis-completion"),
    },
    ManagedRecheckCase {
        name: "off_runtime_provide_converges_on_explicit_runtime_after_cancelled_non_tokio_ready",
        use_explicit_runtime: true,
        mutation: OffRuntimeMutation::ProvideInitial(22),
        expected_state: FiberState::Active,
        expected_applies: 1,
        expected_last_seen: Some(22),
        expected_worker_prefix: Some("tokio-rt-worker"),
    },
    ManagedRecheckCase {
        name: "off_runtime_occurrence_replacement_reapplies_once_on_completion_executor",
        use_explicit_runtime: false,
        mutation: OffRuntimeMutation::ReplaceOccurrence(33),
        expected_state: FiberState::Active,
        expected_applies: 2,
        expected_last_seen: Some(33),
        expected_worker_prefix: Some("cordis-completion"),
    },
    ManagedRecheckCase {
        name: "off_runtime_remove_transitions_to_pending_after_cancelled_non_tokio_ready",
        use_explicit_runtime: false,
        mutation: OffRuntimeMutation::RemovePublication,
        expected_state: FiberState::Pending,
        expected_applies: 1,
        expected_last_seen: Some(1),
        expected_worker_prefix: None,
    },
    ManagedRecheckCase {
        name: "off_runtime_target_neutral_set_acknowledges_revision_without_reapply",
        use_explicit_runtime: false,
        mutation: OffRuntimeMutation::TargetNeutralPayloadSet(99),
        expected_state: FiberState::Active,
        expected_applies: 1,
        expected_last_seen: Some(1),
        expected_worker_prefix: None,
    },
];

cordis_test! {
async fn managed_recheck_perturbation_table_converges_across_non_tokio_ready_cancellation() {
    let explicit_handle = tokio::runtime::Handle::current();
    let mut failures = Vec::new();

    for case in MANAGED_RECHECK_CASES {
        let root = if case.use_explicit_runtime {
            Context::with_config(RootConfig::new().with_runtime(explicit_handle.clone()))
        } else {
            tokio::task::spawn_blocking(Context::new)
                .await
                .expect("off-runtime Context::new")
        };

        let initial_pub = match case.mutation {
            OffRuntimeMutation::ProvideInitial(_) => None,
            OffRuntimeMutation::ReplaceOccurrence(_)
            | OffRuntimeMutation::RemovePublication
            | OffRuntimeMutation::TargetNeutralPayloadSet(_) => {
                Some(root.provide(Arc::new(DriftSignal(1))).unwrap())
            }
        };

        let applies = Arc::new(AtomicUsize::new(0));
        let seen_values = Arc::new(Mutex::new(Vec::new()));
        let worker_names = Arc::new(Mutex::new(Vec::new()));

        let pause_target = match case.mutation {
            OffRuntimeMutation::ProvideInitial(_) => Some(1),
            OffRuntimeMutation::ReplaceOccurrence(_) => Some(2),
            OffRuntimeMutation::RemovePublication
            | OffRuntimeMutation::TargetNeutralPayloadSet(_) => None,
        };
        let (gate_opt, mut ctrl_opt) = if pause_target.is_some() {
            let (b, c) = boundary("managed_recheck_apply_mid_flight");
            (Some(b), Some(c))
        } else {
            (None, None)
        };

        let dependent = root
            .spawn(PreparedPlugin::from_input(
                ControlledDependent {
                    applies: Arc::clone(&applies),
                    seen_values: Arc::clone(&seen_values),
                    worker_names: Arc::clone(&worker_names),
                    pause_on_apply: pause_target,
                    gate: Arc::new(Mutex::new(gate_opt)),
                },
                (),
            ))
            .await
            .expect("spawn ControlledDependent");

        // Commit the Service visibility mutation on a bare OS thread (no Tokio runtime)
        // so `kick()` leaves the durable recheck revision outstanding on an IDLE slot.
        let held_pub = std::thread::spawn({
            let root = root.clone();
            let mutation = case.mutation;
            move || match mutation {
                OffRuntimeMutation::ProvideInitial(v) => {
                    Some(root.provide(Arc::new(DriftSignal(v))).unwrap())
                }
                OffRuntimeMutation::ReplaceOccurrence(v) => {
                    initial_pub.expect("initial publication").remove().unwrap();
                    Some(root.provide(Arc::new(DriftSignal(v))).unwrap())
                }
                OffRuntimeMutation::RemovePublication => {
                    initial_pub.expect("initial publication").remove().unwrap();
                    None
                }
                OffRuntimeMutation::TargetNeutralPayloadSet(v) => {
                    let pub_handle = initial_pub.expect("initial publication");
                    pub_handle.set(Arc::new(DriftSignal(v))).unwrap();
                    Some(pub_handle)
                }
            }
        })
        .join()
        .expect("off-runtime service mutation thread");

        // Poll `dependent.ready()` once on a bare OS thread (zero Tokio context) and
        // immediately drop the future!
        let _first_poll = poll_ready_once_off_tokio_and_drop(&dependent);

        if let Some(ctrl) = ctrl_opt.as_mut() {
            ctrl.entered().await;
        }
        if let Some(ctrl) = ctrl_opt.take() {
            ctrl.release();
        }

        let final_state = dependent.ready().await.unwrap();
        let got_applies = applies.load(Ordering::SeqCst);
        let got_last_seen = seen_values.lock().last().copied();
        let last_worker = worker_names.lock().last().cloned();

        if final_state != case.expected_state {
            failures.push(format!(
                "[{}] expected final state {:?}, got {:?}",
                case.name, case.expected_state, final_state
            ));
        }
        if got_applies != case.expected_applies {
            failures.push(format!(
                "[{}] expected {} applies, got {}",
                case.name, case.expected_applies, got_applies
            ));
        }
        if got_last_seen != case.expected_last_seen {
            failures.push(format!(
                "[{}] expected last seen {:?}, got {:?}",
                case.name, case.expected_last_seen, got_last_seen
            ));
        }
        if let Some(prefix) = case.expected_worker_prefix {
            let ok = last_worker
                .as_deref()
                .is_some_and(|name| name.starts_with(prefix));
            if !ok {
                failures.push(format!(
                    "[{}] expected completion worker prefix {:?}, got {:?}",
                    case.name, prefix, last_worker
                ));
            }
        }

        dependent.dispose().await.unwrap();
        drop(held_pub);
    }

    assert!(
        failures.is_empty(),
        "ManagedRecheckCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
}

// ============================================================================
// 3. Boundary & Fail-Closed Table (Pre-Claim Recursion & Contract Refusals)
// ============================================================================

struct SelfSwappingDependent {
    source_slot: Arc<Mutex<Option<FiberHandle>>>,
    observed_err: Arc<Mutex<Option<EraSwapError>>>,
}

#[derive(Clone, Copy, Debug)]
struct ProviderPayload(u64);

struct EraProvider;

impl Plugin for EraProvider {
    type Config = ProviderPayload;
    type Input = ProviderPayload;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, cfg: ProviderPayload) -> Result<ProviderPayload, Infallible> {
        Ok(cfg)
    }

    async fn apply(&self, ctx: Context, input: &ProviderPayload) -> Result<(), Infallible> {
        let _ = ctx.provide(Arc::new(DriftSignal(input.0))).unwrap();
        Ok(())
    }
}

struct OtherPlugin;

impl Plugin for OtherPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        Ok(())
    }
}

impl Plugin for SelfSwappingDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(DriftSignal::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        let source = self
            .source_slot
            .lock()
            .clone()
            .expect("source handle installed before dependent apply");
        let res = source
            .era_swap(PreparedChange::from_input::<EraProvider>(ProviderPayload(
                2,
            )))
            .await;
        *self.observed_err.lock() = res.err();
        Ok(())
    }
}

// ============================================================================
// 4. Concurrency & Destructor-Unwind Slot-Release Probes (`cordis_test!`)
// ============================================================================

struct BombInput {
    armed: Arc<AtomicBool>,
}

impl Drop for BombInput {
    fn drop(&mut self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            panic!("injected dependent final-Arc destructor panic during era_swap");
        }
    }
}

struct BombDependent;

impl Plugin for BombDependent {
    type Config = ();
    type Input = BombInput;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(DriftSignal::NAME)
    }

    fn prepare(&self, (): ()) -> Result<BombInput, Infallible> {
        unreachable!("constructed via PreparedPlugin::from_input")
    }

    async fn apply(&self, _: Context, _: &BombInput) -> Result<(), Infallible> {
        Ok(())
    }
}

cordis_test! {
    async fn era_swap_dependent_recursion_and_mismatch_leave_inertia_slot_usable() {
        let root = Context::new();
        let source = root
            .spawn(PreparedPlugin::from_input(EraProvider, ProviderPayload(1)))
            .await
            .expect("spawn EraProvider");

        // 1. Contract mismatch fails closed before claiming or poisoning the slot.
        let mismatch = source
            .era_swap(PreparedChange::from_input::<OtherPlugin>(()))
            .await
            .expect_err("mismatched PreparedChange must fail closed");
        assert!(matches!(mismatch, EraSwapError::PluginContractMismatch));

        // 2. Dependent settle attempting `source.era_swap(...)` hits `recursion_err`
        //    after `source.slot.claim().await`; `AbandonSlotOnDrop` (`owns_terminal_claim == false`)
        //    must release `source.slot` cleanly so subsequent `era_swap` and `dispose` succeed!
        let source_slot = Arc::new(Mutex::new(Some(source.clone())));
        let observed_err = Arc::new(Mutex::new(None));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                SelfSwappingDependent {
                    source_slot,
                    observed_err: Arc::clone(&observed_err),
                },
                (),
            ))
            .await
            .expect("spawn SelfSwappingDependent");

        let err = observed_err
            .lock()
            .take()
            .expect("dependent apply observed recursion refusal");
        match err {
            EraSwapError::Recursion(rec) => {
                assert_eq!(rec.operation(), LifecycleOperation::EraSwap);
            }
            other => panic!("expected EraSwapError::Recursion, got {other:?}"),
        }

        // Verify `source.slot` was released by `AbandonSlotOnDrop` and is not wedged:
        assert_eq!(source.ready().await.unwrap(), FiberState::Active);
        dependent.dispose().await.unwrap();

        let successor = source
            .era_swap(PreparedChange::from_input::<EraProvider>(ProviderPayload(9)))
            .await
            .expect("source slot remained healthy for legitimate era_swap");
        assert_eq!(successor.state(), FiberState::Active);
        successor.dispose().await.unwrap();
    }

    async fn era_swap_racing_concurrent_dispose_and_dependent_unwind_never_wedges_slot() {
        let root = Context::new();
        let source_cleaned = Arc::new(AtomicBool::new(false));
        let (older_cleanup_gate, mut older_cleanup_ctrl) =
            boundary("era_swap_source_older_async_cleanup");
        let (newer_cleanup_gate, mut newer_cleanup_ctrl) =
            boundary("era_swap_source_newer_async_cleanup");
        struct TrackedSource {
            cleaned: Arc<AtomicBool>,
            async_gates: Arc<Mutex<Option<(harness::Boundary, harness::Boundary)>>>,
        }
        impl Plugin for TrackedSource {
            type Config = ProviderPayload;
            type Input = ProviderPayload;
            type PrepareError = Infallible;
            type ApplyError = Infallible;
            fn prepare(&self, c: ProviderPayload) -> Result<ProviderPayload, Infallible> {
                Ok(c)
            }
            async fn apply(&self, ctx: Context, input: &ProviderPayload) -> Result<(), Infallible> {
                let _ = ctx.provide(Arc::new(DriftSignal(input.0))).unwrap();
                let flag = Arc::clone(&self.cleaned);
                if let Some((older_gate, newer_gate)) = self.async_gates.lock().take() {
                    // Registered first -> runs second during LIFO drain.
                    ctx.effect(move || async move {
                        older_gate.stop().await;
                        flag.store(true, Ordering::SeqCst);
                    })
                    .unwrap();
                    // Registered second -> runs first during LIFO drain.
                    ctx.effect(move || async move {
                        newer_gate.stop().await;
                    })
                    .unwrap();
                } else {
                    ctx.effect_sync(move || {
                        flag.store(true, Ordering::SeqCst);
                    })
                    .unwrap();
                }
                Ok(())
            }
        }

        let source = root
            .spawn(PreparedPlugin::from_input(
                TrackedSource {
                    cleaned: Arc::clone(&source_cleaned),
                    async_gates: Arc::new(Mutex::new(Some((
                        older_cleanup_gate,
                        newer_cleanup_gate,
                    )))),
                },
                ProviderPayload(1),
            ))
            .await
            .expect("spawn TrackedSource");

        let bomb_armed = Arc::new(AtomicBool::new(false));
        let bomb = root
            .spawn(PreparedPlugin::from_input(
                BombDependent,
                BombInput {
                    armed: Arc::clone(&bomb_armed),
                },
            ))
            .await
            .expect("spawn BombDependent");

        // Verify normal dispose of BombDependent + subsequent era_swap + dispose never wedges
        // even when BombInput panics during teardown containment.
        bomb.dispose().await.unwrap();
        bomb_armed.store(true, Ordering::SeqCst);
        let drop_unwind = catch_unwind(AssertUnwindSafe(|| drop(bomb)));
        assert!(drop_unwind.is_err(), "BombInput drop panicked as armed");

        let source_for_swap = source.clone();
        let swap_task = tokio::spawn(async move {
            source_for_swap
                .era_swap(PreparedChange::from_input::<TrackedSource>(
                    ProviderPayload(2),
                ))
                .await
        });

        // Step through the two LIFO async cleanups (`newer` -> `older`).
        // If `AbandonSlotOnDrop` failed to disarm after `spawn_completion`, a duplicate
        // `complete_claimed_dispose` task would wake when `newer` finishes, observe no
        // unclaimed tokens left in `disposables` once the owner claims `older`, and
        // prematurely transition `source` to `Disposed` while `older` is still running.
        newer_cleanup_ctrl.entered().await;
        newer_cleanup_ctrl.release();
        older_cleanup_ctrl.entered().await;

        let mut dispose_waiter = Box::pin(source.dispose());
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            source.state(),
            FiberState::Unloading,
            "source must remain Unloading until all LIFO async cleanups finish"
        );
        let premature =
            std::future::poll_fn(|cx| Poll::Ready(dispose_waiter.as_mut().poll(cx))).await;
        assert!(
            premature.is_pending(),
            "source.dispose() must remain Pending while older LIFO async cleanup is still in flight"
        );
        assert!(
            !source_cleaned.load(Ordering::SeqCst),
            "async cleanup flag must not be set before older barrier release"
        );

        older_cleanup_ctrl.release();
        assert_eq!(dispose_waiter.await, Ok(()));
        assert_eq!(source.state(), FiberState::Disposed);
        let successor = swap_task
            .await
            .expect("join era_swap task")
            .expect("era_swap succeeds cleanly after dependent destructor unwind");
        assert!(
            source_cleaned.load(Ordering::SeqCst),
            "old era async cleanup ran to completion"
        );
        successor.dispose().await.unwrap();
    }
}
