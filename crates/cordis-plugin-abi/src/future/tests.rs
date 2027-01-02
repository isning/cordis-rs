use super::*;
use crate::v1::AbiStatusCode;
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Wake;

// =========================================================================
// 1. Runner & Rig
// =========================================================================

#[derive(Clone, Copy)]
enum TransitionMode {
    ImmediateOk,
    ImmediateErr,
    PendingThenOk,
    PollPanics,
}

struct AbiFutureTransitionCase {
    name: &'static str,
    mode: TransitionMode,
    expect_first_pending: bool,
    expected_terminal_tag: &'static str,
}

struct ParkedWakerSlot(std::sync::atomic::AtomicPtr<Waker>);

impl ParkedWakerSlot {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicPtr::new(core::ptr::null_mut()))
    }

    fn store(&self, waker: Waker) {
        let prev = self
            .0
            .swap(Box::into_raw(Box::new(waker)), Ordering::SeqCst);
        if !prev.is_null() {
            drop(unsafe { Box::from_raw(prev) });
        }
    }

    fn take(&self) -> Option<Waker> {
        let ptr = self.0.swap(core::ptr::null_mut(), Ordering::SeqCst);
        if ptr.is_null() {
            None
        } else {
            Some(*unsafe { Box::from_raw(ptr) })
        }
    }
}

impl Drop for ParkedWakerSlot {
    fn drop(&mut self) {
        let _ = self.take();
    }
}

struct StepFuture {
    mode: TransitionMode,
    polled_once: bool,
    saved_waker: Arc<ParkedWakerSlot>,
    drops: Arc<AtomicUsize>,
}

impl Future for StepFuture {
    type Output = AbiOutcome<u32>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        match self.mode {
            TransitionMode::ImmediateOk => Poll::Ready(AbiOutcome::Ok(77)),
            TransitionMode::ImmediateErr => {
                Poll::Ready(AbiOutcome::Err(AbiError::not_found("missing")))
            }
            TransitionMode::PendingThenOk => {
                if !self.polled_once {
                    self.polled_once = true;
                    self.saved_waker.store(cx.waker().clone());
                    Poll::Pending
                } else {
                    Poll::Ready(AbiOutcome::Ok(88))
                }
            }
            TransitionMode::PollPanics => panic!("guest poll boom"),
        }
    }
}

impl Drop for StepFuture {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

struct CountWake {
    wakes: AtomicUsize,
}

impl Wake for CountWake {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

// =========================================================================
// 2. Positive & Single-Field Perturbation Table
// =========================================================================

const TRANSITION_CASES: &[AbiFutureTransitionCase] = &[
    AbiFutureTransitionCase {
        name: "immediate_ready_ok_transitions_to_completed",
        mode: TransitionMode::ImmediateOk,
        expect_first_pending: false,
        expected_terminal_tag: "ok:77",
    },
    AbiFutureTransitionCase {
        name: "immediate_ready_err_preserves_status",
        mode: TransitionMode::ImmediateErr,
        expect_first_pending: false,
        expected_terminal_tag: "err:NotFound",
    },
    AbiFutureTransitionCase {
        name: "pending_promotes_waker_with_lease_then_completes",
        mode: TransitionMode::PendingThenOk,
        expect_first_pending: true,
        expected_terminal_tag: "ok:88",
    },
    AbiFutureTransitionCase {
        name: "poll_panic_normalized_and_marks_completed",
        mode: TransitionMode::PollPanics,
        expect_first_pending: false,
        expected_terminal_tag: "panicked:guest poll boom",
    },
];

#[test]
fn abi_future_transition_table_and_waker_lease_retention_hold() {
    let mut failures = Vec::new();
    for case in TRANSITION_CASES {
        let lease: Arc<dyn Any + Send + Sync> = Arc::new(12345u64);
        let drops = Arc::new(AtomicUsize::new(0));
        let saved_waker = Arc::new(ParkedWakerSlot::new());
        let mut fut = AbiFuture::new_with_waker_lease(
            StepFuture {
                mode: case.mode,
                polled_once: false,
                saved_waker: Arc::clone(&saved_waker),
                drops: Arc::clone(&drops),
            },
            Arc::clone(&lease),
        );

        let wake_state = Arc::new(CountWake {
            wakes: AtomicUsize::new(0),
        });
        let std_waker = Waker::from(Arc::clone(&wake_state));
        let mut cx = TaskContext::from_waker(&std_waker);

        let first = Pin::new(&mut fut).poll(&mut cx);
        let terminal = if case.expect_first_pending {
            assert!(matches!(first, Poll::Pending));
            // Promoted `Waker` retains an extra strong reference to `lease`
            // in addition to `fut.waker_lease` and our local `lease`.
            assert_eq!(Arc::strong_count(&lease), 3);
            let parked = saved_waker.take().expect("parked waker");
            parked.wake_by_ref();
            assert_eq!(wake_state.wakes.load(Ordering::SeqCst), 1);
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(out) => {
                    // Future completed and dropped `fut.waker_lease`; `parked` still pins `lease`!
                    assert_eq!(Arc::strong_count(&lease), 2);
                    drop(parked);
                    assert_eq!(Arc::strong_count(&lease), 1);
                    out
                }
                Poll::Pending => panic!("second poll remained Pending"),
            }
        } else {
            match first {
                Poll::Ready(out) => out,
                Poll::Pending => panic!("expected Ready on first poll"),
            }
        };

        let tag = match &terminal {
            AbiOutcome::Ok(v) => format!("ok:{v}"),
            AbiOutcome::Err(e) => format!("err:{:?}", e.status),
            AbiOutcome::Panicked(m) => format!("panicked:{m}"),
        };
        if tag != case.expected_terminal_tag {
            failures.push(format!(
                "transition `{}`: got `{tag}`, expected `{}`",
                case.name, case.expected_terminal_tag
            ));
        }
        if drops.load(Ordering::SeqCst) != 1 {
            failures.push(format!(
                "transition `{}`: inner future drop count != 1",
                case.name
            ));
        }

        // Re-poll after completion deterministically returns `PolledAfterCompletion`.
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Ready(AbiOutcome::Err(e)) if e.status == AbiStatusCode::PolledAfterCompletion => {
            }
            other => failures.push(format!(
                "transition `{}`: unexpected repoll {other:?}",
                case.name
            )),
        }
        drop(fut);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// =========================================================================
// 3. Boundary & Fail-Closed Destructor Table
// =========================================================================

#[test]
fn early_drop_while_pending_or_unpolled_drops_payload_once() {
    for poll_before_drop in [false, true] {
        let drops = Arc::new(AtomicUsize::new(0));
        let saved_waker = Arc::new(ParkedWakerSlot::new());
        let mut fut = AbiFuture::new(StepFuture {
            mode: TransitionMode::PendingThenOk,
            polled_once: false,
            saved_waker: Arc::clone(&saved_waker),
            drops: Arc::clone(&drops),
        });
        if poll_before_drop {
            let mut cx = TaskContext::from_waker(Waker::noop());
            assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        }
        drop(saved_waker);
        drop(fut);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

// =========================================================================
// 4. Concurrency & Cross-Thread Waker Balance Probe
// =========================================================================

#[test]
fn cross_thread_ffi_waker_clone_wake_and_drop_refcounts_converge_to_zero() {
    static LIVE_HANDLES: AtomicUsize = AtomicUsize::new(0);
    static WAKE_CALLS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn custom_wake(data: *const c_void) {
        assert!(!data.is_null());
        WAKE_CALLS.fetch_add(1, Ordering::SeqCst);
    }
    extern "C" fn custom_clone(data: *const c_void) -> *const c_void {
        assert!(!data.is_null());
        LIVE_HANDLES.fetch_add(1, Ordering::SeqCst);
        data
    }
    extern "C" fn custom_drop(data: *const c_void) {
        assert!(!data.is_null());
        LIVE_HANDLES.fetch_sub(1, Ordering::SeqCst);
    }
    static CUSTOM_VTABLE: FfiWakerVtable = FfiWakerVtable {
        wake: custom_wake,
        clone_data: custom_clone,
        drop: custom_drop,
    };

    LIVE_HANDLES.store(1, Ordering::SeqCst);
    WAKE_CALLS.store(0, Ordering::SeqCst);
    let root_waker = unsafe {
        FfiWaker::from_raw_parts(
            core::ptr::dangling::<u8>().cast::<c_void>(),
            NonNull::from_ref(&CUSTOM_VTABLE),
        )
    };
    let std_waker = root_waker.into_std_waker();

    let workers = 4usize;
    let barrier = Barrier::new(workers);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let cloned = std_waker.clone();
            let bar = &barrier;
            scope.spawn(move || {
                bar.wait();
                let ffi = FfiWaker::from_std_waker(&cloned);
                ffi.wake_by_ref();
                drop(ffi);
                cloned.wake();
            });
        }
    });
    drop(std_waker);

    assert_eq!(WAKE_CALLS.load(Ordering::SeqCst), workers * 2);
    assert_eq!(LIVE_HANDLES.load(Ordering::SeqCst), 0);
}
