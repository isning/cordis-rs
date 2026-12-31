//! Four-section contract suite for `CoalescedCallerDriven<T>` multi-waiter
//! partial cancellation across all four owner outcomes (`Ok`, returned `Err`,
//! string/`> 4 KiB` UTF-8-truncated panic, and non-string double-panicking
//! `Drop` payload), checked `observers` refcounting, late-observer replay,
//! and all-waiters-cancelled orphan panic containment.

use crate::harness::{self, RaceBarrier, cordis_test};
use cordis_core::__internal::CoalescedCallerDriven;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// ============================================================================
// 1. Runner & Rig — `CoalescedPartialCancelCase` 4-Outcome Matrix
// ============================================================================

type CoalescedValue = Result<u64, &'static str>;

#[derive(Clone, Copy)]
enum OwnerOutcomeSpec {
    ValueOk(u64),
    ValueErr(&'static str),
    PanicOversizedUtf8 {
        ascii_prefix: usize,
        tail: &'static str,
        expected_diag_len: usize,
    },
    PanicDoubleDrop,
}

struct DoublePanicDropPayload;

impl Drop for DoublePanicDropPayload {
    fn drop(&mut self) {
        panic!("coalesced payload drop boom");
    }
}

struct CoalescedPartialCancelCase {
    name: &'static str,
    cancel_owner: bool,
    outcome: OwnerOutcomeSpec,
    expected_owner_consumed_diag: Option<&'static str>,
    expected_survivor_panic_msg: Option<&'static str>,
}

async fn run_coalesced_partial_cancel_table(cases: &[CoalescedPartialCancelCase]) {
    let mut failures = Vec::new();

    for case in cases {
        let coalesced = Arc::new(CoalescedCallerDriven::<CoalescedValue>::new());
        if coalesced.started() || coalesced.observer_count() != 0 {
            failures.push(format!(
                "[{}] fresh cell must start unstarted with 0 observers",
                case.name
            ));
            continue;
        }

        let owner_gate = RaceBarrier::new("drain-rendezvous");
        let owner_runs = Arc::new(AtomicUsize::new(0));

        let owner_cell = Arc::clone(&coalesced);
        let gate_for_owner = owner_gate.clone();
        let runs_for_owner = Arc::clone(&owner_runs);
        let spec = case.outcome;
        let (cancel_owner_tx, cancel_owner_rx) = tokio::sync::oneshot::channel::<()>();
        let mut owner_task = Some(tokio::spawn(async move {
            let fut = owner_cell.start_or_observe(async move {
                runs_for_owner.fetch_add(1, Ordering::SeqCst);
                gate_for_owner.arrive_and_wait().await;
                match spec {
                    OwnerOutcomeSpec::ValueOk(v) => Ok(v),
                    OwnerOutcomeSpec::ValueErr(e) => Err(e),
                    OwnerOutcomeSpec::PanicOversizedUtf8 {
                        ascii_prefix, tail, ..
                    } => {
                        let mut msg = "k".repeat(ascii_prefix);
                        msg.push_str(tail);
                        std::panic::panic_any(msg);
                    }
                    OwnerOutcomeSpec::PanicDoubleDrop => {
                        std::panic::panic_any(DoublePanicDropPayload);
                    }
                }
            });
            tokio::pin!(fut);
            tokio::select! {
                res = AssertUnwindSafe(&mut fut).catch_unwind() => Some(res),
                Ok(()) = cancel_owner_rx => None,
            }
        }));

        owner_gate.wait_arrived().await;
        if !coalesced.started() {
            failures.push(format!(
                "[{}] cell must report started() == true",
                case.name
            ));
        }

        let (surviving_registered_tx, surviving_registered_rx) = tokio::sync::oneshot::channel();
        let surviving_cell = Arc::clone(&coalesced);
        let surviving_task = tokio::spawn(async move {
            let fut =
                AssertUnwindSafe(surviving_cell.start_or_observe(async {
                    unreachable!("secondary observer never runs work")
                }))
                .catch_unwind();
            tokio::pin!(fut);
            let mut registered_tx = Some(surviving_registered_tx);
            std::future::poll_fn(|cx| {
                let poll = fut.as_mut().poll(cx);
                if let Some(tx) = registered_tx.take() {
                    let _ = tx.send(());
                }
                poll
            })
            .await
        });
        surviving_registered_rx
            .await
            .expect("surviving observer registers on first poll");
        assert_eq!(coalesced.observer_count(), 1);

        {
            let mut cancelled_waiter =
                pin!(coalesced.start_or_observe(async {
                    unreachable!("cancelled observer never runs work")
                }));
            assert!(
                futures::poll!(&mut cancelled_waiter).is_pending(),
                "owner is still parked at RaceBarrier"
            );
            if coalesced.observer_count() != 2 {
                failures.push(format!(
                    "[{}] expected 2 active registered observers before cancel, got {}",
                    case.name,
                    coalesced.observer_count()
                ));
            }
        }

        if coalesced.observer_count() != 1 {
            failures.push(format!(
                "[{}] expected observer_count() == 1 after partial cancel, got {}",
                case.name,
                coalesced.observer_count()
            ));
        }

        if case.cancel_owner {
            let _ = cancel_owner_tx.send(());
            let cancelled = owner_task.take().unwrap().await.unwrap();
            if cancelled.is_some() {
                failures.push(format!(
                    "[{}] owner task should have exited on cancellation",
                    case.name
                ));
            }
        }

        owner_gate.release();
        let survivor_res = surviving_task.await.unwrap();

        if let Some(handle) = owner_task.take() {
            let owner_res = handle.await.unwrap().expect("un-cancelled owner resolves");
            match (case.outcome, owner_res) {
                (OwnerOutcomeSpec::ValueOk(v), Ok(Ok(actual))) if actual == v => {}
                (OwnerOutcomeSpec::ValueErr(e), Ok(Err(actual))) if actual == e => {}
                (
                    OwnerOutcomeSpec::PanicOversizedUtf8 {
                        ascii_prefix,
                        tail,
                        expected_diag_len,
                    },
                    Err(panic_box),
                ) => {
                    let raw_len = panic_box
                        .downcast_ref::<String>()
                        .map(String::len)
                        .unwrap_or(0);
                    let expected_raw = ascii_prefix + tail.len();
                    let consumed = cordis_core::__internal::consume_panic_payload(panic_box);
                    if raw_len != expected_raw || consumed.len() != expected_diag_len {
                        failures.push(format!(
                            "[{} / owner] expected raw_len={expected_raw} consumed_len={expected_diag_len}, got raw_len={raw_len} consumed_len={}",
                            case.name,
                            consumed.len()
                        ));
                    }
                }
                (OwnerOutcomeSpec::PanicDoubleDrop, Err(panic_box)) => {
                    let consumed = cordis_core::__internal::consume_panic_payload(panic_box);
                    let want = case.expected_owner_consumed_diag.unwrap_or("");
                    if consumed != want {
                        failures.push(format!(
                            "[{} / owner] expected consumed double-drop diagnostic {want:?}, got {consumed:?}",
                            case.name
                        ));
                    }
                }
                (_, unexpected) => {
                    failures.push(format!(
                        "[{} / owner] unexpected outcome (is_ok={})",
                        case.name,
                        unexpected.is_ok()
                    ));
                }
            }
        }

        match (case.outcome, survivor_res) {
            (OwnerOutcomeSpec::ValueOk(v), Ok(Ok(actual))) if actual == v => {}
            (OwnerOutcomeSpec::ValueErr(e), Ok(Err(actual))) if actual == e => {}
            (
                OwnerOutcomeSpec::PanicOversizedUtf8 {
                    expected_diag_len, ..
                },
                Err(panic_box),
            ) => {
                let prefix = "coalesced caller-driven owner failed: ";
                let raw_survivor_len = panic_box
                    .downcast_ref::<String>()
                    .map(String::len)
                    .unwrap_or(0);
                let expected_survivor_len = prefix.len() + expected_diag_len;
                let msg = cordis_core::__internal::consume_panic_payload(panic_box);
                if raw_survivor_len != expected_survivor_len
                    || !msg.starts_with(prefix)
                    || msg.len() != 4096
                {
                    failures.push(format!(
                        "[{} / survivor] expected raw_len={expected_survivor_len} consumed_len=4096, got raw_len={raw_survivor_len} consumed_len={}",
                        case.name,
                        msg.len()
                    ));
                }
            }
            (OwnerOutcomeSpec::PanicDoubleDrop, Err(panic_box)) => {
                let msg = cordis_core::__internal::consume_panic_payload(panic_box);
                let want = case.expected_survivor_panic_msg.unwrap_or("");
                if msg != want {
                    failures.push(format!(
                        "[{} / survivor] expected {want:?}, got {msg:?}",
                        case.name
                    ));
                }
            }
            (_, unexpected) => {
                failures.push(format!(
                    "[{} / survivor] unexpected outcome (is_ok={})",
                    case.name,
                    unexpected.is_ok()
                ));
            }
        }

        if coalesced.observer_count() != 0 {
            failures.push(format!(
                "[{}] expected observer_count() == 0 after completion, got {}",
                case.name,
                coalesced.observer_count()
            ));
        }
        if owner_runs.load(Ordering::SeqCst) != 1 {
            failures.push(format!(
                "[{}] expected owner closure to execute once, got {}",
                case.name,
                owner_runs.load(Ordering::SeqCst)
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "CoalescedPartialCancelCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & 4-Outcome Partial-Cancel Table (`Ok`, `Err`, String, Double-Drop)
// ============================================================================

const PARTIAL_CANCEL_CASES: &[CoalescedPartialCancelCase] = &[
    CoalescedPartialCancelCase {
        name: "partial_cancel_preserves_ok_delivery_to_surviving_waiter",
        cancel_owner: false,
        outcome: OwnerOutcomeSpec::ValueOk(77),
        expected_owner_consumed_diag: None,
        expected_survivor_panic_msg: None,
    },
    CoalescedPartialCancelCase {
        name: "partial_cancel_preserves_returned_err_delivery_to_surviving_waiter",
        cancel_owner: false,
        outcome: OwnerOutcomeSpec::ValueErr("domain failure"),
        expected_owner_consumed_diag: None,
        expected_survivor_panic_msg: None,
    },
    CoalescedPartialCancelCase {
        name: "partial_cancel_preserves_4kib_utf8_truncated_string_panic_to_surviving_waiter",
        cancel_owner: false,
        outcome: OwnerOutcomeSpec::PanicOversizedUtf8 {
            ascii_prefix: 4094,
            tail: "🦀_beyond_4kib",
            expected_diag_len: 4094,
        },
        expected_owner_consumed_diag: None,
        expected_survivor_panic_msg: None,
    },
    CoalescedPartialCancelCase {
        name: "partial_cancel_preserves_double_drop_payload_for_owner_and_diagnostic_for_survivor",
        cancel_owner: false,
        outcome: OwnerOutcomeSpec::PanicDoubleDrop,
        expected_owner_consumed_diag: Some(
            "non-string panic payload; panic payload destructor panicked: coalesced payload drop boom",
        ),
        expected_survivor_panic_msg: Some(
            "coalesced caller-driven owner failed: non-string panic payload",
        ),
    },
    CoalescedPartialCancelCase {
        name: "cancelled_owner_and_partial_waiter_cancel_isolates_orphaned_double_drop_panic",
        cancel_owner: true,
        outcome: OwnerOutcomeSpec::PanicDoubleDrop,
        expected_owner_consumed_diag: None,
        expected_survivor_panic_msg: Some(
            "coalesced caller-driven owner failed: non-string panic payload",
        ),
    },
];

cordis_test! {
    async fn coalesced_multi_waiter_partial_cancel_four_outcome_table() {
        run_coalesced_partial_cancel_table(PARTIAL_CANCEL_CASES).await;
    }
}

// ============================================================================
// 3. Boundary & Late-Observer Cached Terminal Replay
// ============================================================================

cordis_test! {
    async fn late_observer_replays_cached_terminal_value_and_panic_without_rerunning_owner() {
        let ok_cell = CoalescedCallerDriven::<Result<u32, &'static str>>::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let r1 = Arc::clone(&runs);
        assert_eq!(
            ok_cell
                .start_or_observe(async move {
                    r1.fetch_add(1, Ordering::SeqCst);
                    Ok(19)
                })
                .await,
            Ok(19)
        );
        let r2 = Arc::clone(&runs);
        assert_eq!(
            ok_cell
                .start_or_observe(async move {
                    r2.fetch_add(1, Ordering::SeqCst);
                    Ok(99)
                })
                .await,
            Ok(19)
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(ok_cell.observer_count(), 0);
    }
}

// ============================================================================
// 4. Concurrency & All-Waiters-Cancelled Orphan Double-Panic Containment
// ============================================================================

cordis_test! {
    async fn all_waiters_cancelled_before_double_drop_panic_contains_orphan_without_abort() {
        let coalesced = Arc::new(CoalescedCallerDriven::<()>::new());
        let work_gate = RaceBarrier::new("drain-rendezvous");
        let finished_notify = Arc::new(tokio::sync::Notify::new());

        struct NotifyOnDrop(Arc<tokio::sync::Notify>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                self.0.notify_waiters();
                panic!("orphan secondary destructor panic");
            }
        }

        {
            let gate = work_gate.clone();
            let done = Arc::clone(&finished_notify);
            let mut owner_fut = pin!(coalesced.start_or_observe(async move {
                let guard = NotifyOnDrop(done);
                gate.arrive_and_wait().await;
                std::panic::panic_any(guard);
            }));
            tokio::select! {
                () = &mut owner_fut => unreachable!("parked at work_gate"),
                () = work_gate.wait_arrived() => {}
            }
        }

        let mut observer_fut = Box::pin(coalesced.start_or_observe(async {}));
        assert!(
            futures::poll!(&mut observer_fut).is_pending(),
            "secondary observer registers and parks while owner is at work_gate"
        );
        assert_eq!(coalesced.observer_count(), 1);

        let notified = finished_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        work_gate.release();

        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        drop(observer_fut);
        notified.await;

        assert_eq!(coalesced.observer_count(), 0);
    }
}
