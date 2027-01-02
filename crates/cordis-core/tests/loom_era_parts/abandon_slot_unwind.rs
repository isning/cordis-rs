//! Exhaustive Loom model for `AbandonSlotOnDrop` unwind safety in `era_swap`
//! interleaving with concurrent `dispose()` and slot-claim waiters.

use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

const INERTIA_IDLE: usize = 0;
const INERTIA_ACTIVE: usize = 1;

struct EraUnwindModel {
    inertia: AtomicUsize,
    teardown_claimed: AtomicBool,
    dispose_complete: AtomicBool,
}

impl EraUnwindModel {
    fn new() -> Self {
        Self {
            inertia: AtomicUsize::new(INERTIA_IDLE),
            teardown_claimed: AtomicBool::new(false),
            dispose_complete: AtomicBool::new(false),
        }
    }

    fn spin_claim_slot(&self) {
        while self
            .inertia
            .compare_exchange(
                INERTIA_IDLE,
                INERTIA_ACTIVE,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            thread::yield_now();
        }
    }

    fn abandon_slot(&self) {
        self.inertia.store(INERTIA_IDLE, Ordering::SeqCst);
    }

    fn complete_claimed_dispose(&self) {
        self.abandon_slot();
        self.dispose_complete.store(true, Ordering::SeqCst);
    }

    /// Concurrent `FiberHandle::dispose()` racing an unwinding `era_swap`.
    fn concurrent_dispose(&self) {
        // Fast check or claim: if `teardown_claimed` is already set, join `dispose_complete`.
        if self.teardown_claimed.load(Ordering::SeqCst) {
            while !self.dispose_complete.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            return;
        }
        self.spin_claim_slot();
        let already = self.teardown_claimed.swap(true, Ordering::SeqCst);
        if already {
            self.abandon_slot();
            while !self.dispose_complete.load(Ordering::SeqCst) {
                thread::yield_now();
            }
        } else {
            self.complete_claimed_dispose();
        }
    }
}

struct ModelAbandonSlotGuard {
    model: Arc<EraUnwindModel>,
    armed: bool,
    owns_terminal_claim: bool,
}

impl Drop for ModelAbandonSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.owns_terminal_claim {
            // Production spawns `fiber.complete_claimed_dispose()` on `RuntimeBinding`.
            self.model.complete_claimed_dispose();
        } else {
            self.model.abandon_slot();
        }
    }
}

// ============================================================================
// 2. Positive & Perturbation Exhaustive Schedules
// ============================================================================

#[test]
fn pre_claim_unwind_releases_inertia_active_for_racing_dispose() {
    loom::model(|| {
        let model = Arc::new(EraUnwindModel::new());

        let unwinding_swap = {
            let model = Arc::clone(&model);
            thread::spawn(move || {
                model.spin_claim_slot();
                let guard = ModelAbandonSlotGuard {
                    model: Arc::clone(&model),
                    armed: true,
                    owns_terminal_claim: false,
                };
                thread::yield_now();
                // Simulate pre-claim unwind (`recursion_err` or snapshot drop panic
                // before `claim_terminal_while_gated`).
                drop(guard);
            })
        };

        let disposer = {
            let model = Arc::clone(&model);
            thread::spawn(move || {
                model.concurrent_dispose();
            })
        };

        unwinding_swap.join().unwrap();
        disposer.join().unwrap();

        assert_eq!(model.inertia.load(Ordering::SeqCst), INERTIA_IDLE);
        assert!(model.teardown_claimed.load(Ordering::SeqCst));
        assert!(model.dispose_complete.load(Ordering::SeqCst));
    });
}

#[test]
fn post_claim_unwind_completes_terminal_barrier_for_joining_disposer() {
    loom::model(|| {
        let model = Arc::new(EraUnwindModel::new());

        let unwinding_swap = {
            let model = Arc::clone(&model);
            thread::spawn(move || {
                model.spin_claim_slot();
                let mut guard = ModelAbandonSlotGuard {
                    model: Arc::clone(&model),
                    armed: true,
                    owns_terminal_claim: false,
                };
                let already = model.teardown_claimed.swap(true, Ordering::SeqCst);
                if !already {
                    guard.owns_terminal_claim = true;
                }
                thread::yield_now();
                // Simulate `drop(retained_snapshot)` panic after winning terminal claim.
                drop(guard);
            })
        };

        let disposer = {
            let model = Arc::clone(&model);
            thread::spawn(move || {
                model.concurrent_dispose();
            })
        };

        unwinding_swap.join().unwrap();
        disposer.join().unwrap();

        assert_eq!(model.inertia.load(Ordering::SeqCst), INERTIA_IDLE);
        assert!(model.teardown_claimed.load(Ordering::SeqCst));
        assert!(model.dispose_complete.load(Ordering::SeqCst));
    });
}

// ============================================================================
// 3. Boundary & Fail-Closed Negative Control
// ============================================================================

/// Negative control: if a post-claim unwind merely abandoned `InertiaSlot`
/// without completing the already-claimed terminal teardown, `teardown_claimed`
/// stays `true` while `dispose_complete` stays `false`, wedging every joiner.
#[test]
#[should_panic(expected = "post-claim bare slot abandon wedged terminal disposal")]
fn post_claim_bare_abandon_without_terminal_completion_is_detected() {
    loom::model(|| {
        let model = Arc::new(EraUnwindModel::new());
        model.spin_claim_slot();
        assert!(!model.teardown_claimed.swap(true, Ordering::SeqCst));

        // Buggy guard that ignores `owns_terminal_claim`:
        model.abandon_slot();

        assert!(
            model.dispose_complete.load(Ordering::SeqCst),
            "post-claim bare slot abandon wedged terminal disposal"
        );
    });
}
