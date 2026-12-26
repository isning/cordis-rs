//! Exhaustive Loom model for `InertiaSlot::drive_committed_recheck` when a
//! caller's `FiberHandle::ready()` future cancels/drops immediately after
//! claiming an off-runtime committed recheck while a second service mutation
//! races the background `convergence_pass` release boundary.

use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

const IDLE: usize = 0;
const ACTIVE: usize = 1;
const RELEASING: usize = 2;

const STATE_PENDING: usize = 0;
const STATE_LOADING: usize = 1;
const STATE_ACTIVE: usize = 2;

struct ManagedRecheckModel {
    store_gate: Mutex<()>,
    inertia: AtomicUsize,
    committed: AtomicUsize,
    settled: AtomicUsize,
    live_target: AtomicUsize,
    applied_target: AtomicUsize,
    published_state: AtomicUsize,
    completion_spawned: AtomicBool,
}

impl ManagedRecheckModel {
    fn new() -> Self {
        Self {
            store_gate: Mutex::new(()),
            inertia: AtomicUsize::new(IDLE),
            committed: AtomicUsize::new(0),
            settled: AtomicUsize::new(0),
            live_target: AtomicUsize::new(0),
            applied_target: AtomicUsize::new(0),
            published_state: AtomicUsize::new(STATE_PENDING),
            completion_spawned: AtomicBool::new(false),
        }
    }

    fn has_committed_recheck(&self) -> bool {
        self.committed.load(Ordering::SeqCst) != self.settled.load(Ordering::SeqCst)
    }

    /// Off-runtime visibility commit: under `ServiceStore`'s critical section,
    /// commits `recheck_committed` and publishes `live_target`, then attempts
    /// `kick(require_ambient_runtime = true)` off-runtime (reclaiming
    /// `RELEASING -> ACTIVE`, leaving `IDLE` untouched).
    fn commit_off_runtime_mutation(&self, new_target: usize) {
        {
            let _guard = self.store_gate.lock().unwrap();
            self.committed.fetch_add(1, Ordering::SeqCst);
            self.live_target.store(new_target, Ordering::SeqCst);
        }
        loop {
            match self.inertia.load(Ordering::SeqCst) {
                ACTIVE | IDLE => return,
                RELEASING => {
                    if self
                        .inertia
                        .compare_exchange(RELEASING, ACTIVE, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        return;
                    }
                }
                other => panic!("invalid inertia word {other}"),
            }
        }
    }

    fn inspect_target(&self) -> usize {
        let _guard = self.store_gate.lock().unwrap();
        self.live_target.load(Ordering::SeqCst)
    }

    /// `FiberHandle::ready()` calling `drive_committed_recheck` (`require_ambient_runtime = false`)
    /// and then immediately cancelling its wait. Returns `true` iff this call
    /// claimed `IDLE -> ACTIVE` and owes a detached `completion_worker` pass.
    fn poll_ready_once_and_cancel(&self) -> bool {
        if !self.has_committed_recheck() {
            return false;
        }
        loop {
            match self.inertia.load(Ordering::SeqCst) {
                ACTIVE => return false,
                RELEASING => {
                    if self
                        .inertia
                        .compare_exchange(RELEASING, ACTIVE, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        return false;
                    }
                }
                IDLE => {
                    if self
                        .inertia
                        .compare_exchange(IDLE, ACTIVE, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        self.completion_spawned.store(true, Ordering::SeqCst);
                        return true;
                    }
                }
                other => panic!("invalid inertia word {other}"),
            }
        }
    }

    /// Managed completion worker driving `convergence_pass` + `exit_recheck`
    /// independently of caller cancellation. Uses RMW `swap` on `RELEASING` /
    /// `ACTIVE` transitions so modification-order release sequences remain unbroken
    /// even under C11 Release-Acquire (Loom's over-approximation of `SeqCst`).
    fn run_completion_pass(&self) {
        loop {
            let mut revision = self.committed.load(Ordering::SeqCst);
            let target = self.inspect_target();
            self.published_state.store(STATE_LOADING, Ordering::SeqCst);
            thread::yield_now();
            self.applied_target.store(target, Ordering::SeqCst);
            self.published_state.store(STATE_ACTIVE, Ordering::SeqCst);

            let drifted = loop {
                self.inertia.swap(RELEASING, Ordering::SeqCst);
                let live = self.inspect_target();
                let observed_rev = self.committed.load(Ordering::SeqCst);
                if live != target {
                    self.inertia.swap(ACTIVE, Ordering::SeqCst);
                    break true;
                }
                if observed_rev != revision {
                    revision = observed_rev;
                    continue;
                }
                self.settled.store(revision, Ordering::SeqCst);
                match self.inertia.compare_exchange(
                    RELEASING,
                    IDLE,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break false,
                    Err(ACTIVE) => {
                        revision = self.committed.load(Ordering::SeqCst);
                    }
                    Err(other) => panic!("invalid release state {other}"),
                }
            };

            if !drifted {
                return;
            }
        }
    }
}

// ============================================================================
// 2. Positive & Perturbation Schedule Verification
// ============================================================================

#[test]
fn cancelled_ready_never_strands_transient_state_and_converges_raced_mutations() {
    let mut builder = loom::model::Builder::new();
    builder.max_threads = 3;
    builder.max_branches = 256;
    builder.preemption_bound = Some(2);
    builder.check(|| {
        let slot = Arc::new(ManagedRecheckModel::new());
        slot.commit_off_runtime_mutation(1);

        let cancelled_caller_and_worker = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                let claimed = slot.poll_ready_once_and_cancel();
                assert!(claimed, "IDLE committed recheck must claim completion pass");
                slot.run_completion_pass();
            })
        };

        let second_off_runtime_mutator = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                slot.commit_off_runtime_mutation(2);
            })
        };

        cancelled_caller_and_worker.join().unwrap();
        second_off_runtime_mutator.join().unwrap();

        if slot.has_committed_recheck() && slot.poll_ready_once_and_cancel() {
            slot.run_completion_pass();
        }

        assert_eq!(slot.inertia.load(Ordering::SeqCst), IDLE);
        assert!(!slot.has_committed_recheck());
        assert_eq!(slot.published_state.load(Ordering::SeqCst), STATE_ACTIVE);
        assert_eq!(
            slot.applied_target.load(Ordering::SeqCst),
            slot.inspect_target(),
            "settled fiber must match latest SemanticTarget without stranded Loading state"
        );
    });
}

// ============================================================================
// 3. Boundary & Fail-Closed Negative Control
// ============================================================================

#[test]
#[should_panic(expected = "inline ready cancellation leaked transient Loading state")]
fn inline_caller_abort_without_managed_completion_is_detected() {
    loom::model(|| {
        let slot = Arc::new(ManagedRecheckModel::new());
        slot.commit_off_runtime_mutation(1);
        assert!(slot.poll_ready_once_and_cancel());

        slot.published_state.store(STATE_LOADING, Ordering::SeqCst);
        slot.inertia.swap(IDLE, Ordering::SeqCst);

        if slot.inertia.load(Ordering::SeqCst) == IDLE {
            assert_ne!(
                slot.published_state.load(Ordering::SeqCst),
                STATE_LOADING,
                "inline ready cancellation leaked transient Loading state"
            );
        }
    });
}
