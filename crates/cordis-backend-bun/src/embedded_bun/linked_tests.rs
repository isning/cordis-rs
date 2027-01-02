//! Pure-memory state-machine verification for [`super::linked::DomainSlot`]
//! and [`super::linked::StartGuard`] (runs under Miri via `embedded-bun-core`
//! without linking `libbun`).

use super::Error;
use super::linked::{DomainSlot, DomainSlotTag};
use parking_lot::Mutex;

#[derive(Clone, Copy, Debug)]
enum SlotEvent {
    Acquire,
    Commit,
    AbortStart,
    CloseOk,
    PanicPoison,
}

struct DomainSlotTransitionCase {
    name: &'static str,
    initial: DomainSlotTag,
    event: SlotEvent,
    expected_tag: DomainSlotTag,
    expected_err: Option<Error>,
}

fn make_slot(tag: DomainSlotTag) -> Mutex<DomainSlot<u32>> {
    let state = match tag {
        DomainSlotTag::Idle => DomainSlot::Idle,
        DomainSlotTag::Starting => DomainSlot::Starting,
        DomainSlotTag::Active => DomainSlot::Active,
        DomainSlotTag::Reaping => DomainSlot::Reaping(77),
        DomainSlotTag::Poisoned => DomainSlot::Poisoned,
    };
    Mutex::new(state)
}

const DOMAIN_SLOT_CASES: &[DomainSlotTransitionCase] = &[
    // --- Idle × 5 events ---
    DomainSlotTransitionCase {
        name: "idle_acquire_enters_starting",
        initial: DomainSlotTag::Idle,
        event: SlotEvent::Acquire,
        expected_tag: DomainSlotTag::Starting,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "idle_commit_refuses_non_starting_overwrite",
        initial: DomainSlotTag::Idle,
        event: SlotEvent::Commit,
        expected_tag: DomainSlotTag::Idle,
        expected_err: Some(Error::Unavailable),
    },
    DomainSlotTransitionCase {
        name: "idle_abort_start_stays_idle",
        initial: DomainSlotTag::Idle,
        event: SlotEvent::AbortStart,
        expected_tag: DomainSlotTag::Idle,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "idle_close_ok_stays_idle",
        initial: DomainSlotTag::Idle,
        event: SlotEvent::CloseOk,
        expected_tag: DomainSlotTag::Idle,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "idle_panic_transitions_to_poisoned",
        initial: DomainSlotTag::Idle,
        event: SlotEvent::PanicPoison,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    // --- Starting × 5 events ---
    DomainSlotTransitionCase {
        name: "starting_acquire_contends_domain_in_use",
        initial: DomainSlotTag::Starting,
        event: SlotEvent::Acquire,
        expected_tag: DomainSlotTag::Starting,
        expected_err: Some(Error::DomainInUse),
    },
    DomainSlotTransitionCase {
        name: "starting_commit_promotes_to_active",
        initial: DomainSlotTag::Starting,
        event: SlotEvent::Commit,
        expected_tag: DomainSlotTag::Active,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "starting_abort_rolls_back_to_idle",
        initial: DomainSlotTag::Starting,
        event: SlotEvent::AbortStart,
        expected_tag: DomainSlotTag::Idle,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "starting_close_ok_resets_to_idle",
        initial: DomainSlotTag::Starting,
        event: SlotEvent::CloseOk,
        expected_tag: DomainSlotTag::Idle,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "starting_panic_poisons_permanently",
        initial: DomainSlotTag::Starting,
        event: SlotEvent::PanicPoison,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    // --- Active × 5 events ---
    DomainSlotTransitionCase {
        name: "active_acquire_contends_domain_in_use",
        initial: DomainSlotTag::Active,
        event: SlotEvent::Acquire,
        expected_tag: DomainSlotTag::Active,
        expected_err: Some(Error::DomainInUse),
    },
    DomainSlotTransitionCase {
        name: "active_commit_refuses_duplicate_commit",
        initial: DomainSlotTag::Active,
        event: SlotEvent::Commit,
        expected_tag: DomainSlotTag::Active,
        expected_err: Some(Error::Unavailable),
    },
    DomainSlotTransitionCase {
        name: "active_abort_does_not_clobber_active",
        initial: DomainSlotTag::Active,
        event: SlotEvent::AbortStart,
        expected_tag: DomainSlotTag::Active,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "active_close_ok_returns_to_idle",
        initial: DomainSlotTag::Active,
        event: SlotEvent::CloseOk,
        expected_tag: DomainSlotTag::Idle,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "active_close_panic_transitions_to_poisoned",
        initial: DomainSlotTag::Active,
        event: SlotEvent::PanicPoison,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    // --- Reaping × 5 events ---
    DomainSlotTransitionCase {
        name: "reaping_acquire_claims_reaper_and_enters_starting",
        initial: DomainSlotTag::Reaping,
        event: SlotEvent::Acquire,
        expected_tag: DomainSlotTag::Starting,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "reaping_commit_refuses_non_starting_overwrite",
        initial: DomainSlotTag::Reaping,
        event: SlotEvent::Commit,
        expected_tag: DomainSlotTag::Reaping,
        expected_err: Some(Error::Unavailable),
    },
    DomainSlotTransitionCase {
        name: "reaping_abort_preserves_reaping_handle",
        initial: DomainSlotTag::Reaping,
        event: SlotEvent::AbortStart,
        expected_tag: DomainSlotTag::Reaping,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "reaping_close_ok_returns_to_idle",
        initial: DomainSlotTag::Reaping,
        event: SlotEvent::CloseOk,
        expected_tag: DomainSlotTag::Idle,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "reaping_panic_poisons_slot",
        initial: DomainSlotTag::Reaping,
        event: SlotEvent::PanicPoison,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    // --- Poisoned × 5 events (terminal absorbing state) ---
    DomainSlotTransitionCase {
        name: "poisoned_acquire_fails_unavailable",
        initial: DomainSlotTag::Poisoned,
        event: SlotEvent::Acquire,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    DomainSlotTransitionCase {
        name: "poisoned_commit_never_overwrites_back_to_active",
        initial: DomainSlotTag::Poisoned,
        event: SlotEvent::Commit,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    DomainSlotTransitionCase {
        name: "poisoned_abort_never_resets_to_idle",
        initial: DomainSlotTag::Poisoned,
        event: SlotEvent::AbortStart,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: None,
    },
    DomainSlotTransitionCase {
        name: "poisoned_close_ok_remains_poisoned",
        initial: DomainSlotTag::Poisoned,
        event: SlotEvent::CloseOk,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
    DomainSlotTransitionCase {
        name: "poisoned_panic_remains_poisoned",
        initial: DomainSlotTag::Poisoned,
        event: SlotEvent::PanicPoison,
        expected_tag: DomainSlotTag::Poisoned,
        expected_err: Some(Error::Unavailable),
    },
];

#[test]
fn miri_domain_slot_five_by_five_transitions_and_poison_invariants() {
    assert_eq!(DOMAIN_SLOT_CASES.len(), 25);
    let mut failures = Vec::new();

    for case in DOMAIN_SLOT_CASES {
        let slot = make_slot(case.initial);
        let outcome: Result<(), Error> = match case.event {
            SlotEvent::Acquire => match DomainSlot::acquire(&slot) {
                Ok((guard, reaper)) => {
                    if case.initial == DomainSlotTag::Reaping && reaper != Some(77) {
                        failures.push(format!(
                            "{}: expected reaper Some(77), got {reaper:?}",
                            case.name
                        ));
                    }
                    std::mem::forget(guard);
                    Ok(())
                }
                Err(err) => Err(err),
            },
            SlotEvent::Commit => {
                let probe_slot = Mutex::new(DomainSlot::<u32>::Idle);
                let (probe_guard, _) = DomainSlot::acquire(&probe_slot).expect("acquire probe");
                *probe_slot.lock() = match case.initial {
                    DomainSlotTag::Idle => DomainSlot::Idle,
                    DomainSlotTag::Starting => DomainSlot::Starting,
                    DomainSlotTag::Active => DomainSlot::Active,
                    DomainSlotTag::Reaping => DomainSlot::Reaping(77),
                    DomainSlotTag::Poisoned => DomainSlot::Poisoned,
                };
                let res = probe_guard.commit();
                let final_tag = probe_slot.lock().tag();
                if final_tag != case.expected_tag || res.err() != case.expected_err {
                    failures.push(format!(
                        "{}: tag={final_tag:?} (expected {:?}), err={:?} (expected {:?})",
                        case.name, case.expected_tag, None::<Error>, case.expected_err
                    ));
                }
                continue;
            }
            SlotEvent::AbortStart => {
                let probe_slot = Mutex::new(DomainSlot::<u32>::Idle);
                let (probe_guard, _) = DomainSlot::acquire(&probe_slot).expect("acquire probe");
                *probe_slot.lock() = match case.initial {
                    DomainSlotTag::Idle => DomainSlot::Idle,
                    DomainSlotTag::Starting => DomainSlot::Starting,
                    DomainSlotTag::Active => DomainSlot::Active,
                    DomainSlotTag::Reaping => DomainSlot::Reaping(77),
                    DomainSlotTag::Poisoned => DomainSlot::Poisoned,
                };
                drop(probe_guard);
                let final_tag = probe_slot.lock().tag();
                if final_tag != case.expected_tag {
                    failures.push(format!(
                        "{}: tag={final_tag:?}, expected {:?}",
                        case.name, case.expected_tag
                    ));
                }
                continue;
            }
            SlotEvent::CloseOk => DomainSlot::finish_close(&slot, true),
            SlotEvent::PanicPoison => DomainSlot::finish_close(&slot, false),
        };

        let got_tag = slot.lock().tag();
        let got_err = outcome.err();
        if got_tag != case.expected_tag || got_err != case.expected_err {
            failures.push(format!(
                "{}: tag={got_tag:?} (expected {:?}), err={got_err:?} (expected {:?})",
                case.name, case.expected_tag, case.expected_err
            ));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn miri_reaper_join_recheck_and_startup_panic_preserve_poisoned_terminal_state() {
    // 1. Concurrent reaper thread poisons the slot while `start()` is unlocked joining reaper:
    //    `verify_after_reaper` + `StartGuard::drop` + `StartGuard::commit` must ALL keep `Poisoned`.
    let slot = Mutex::new(DomainSlot::<u32>::Reaping(9));
    let (guard, reaper) = DomainSlot::acquire(&slot).expect("reaping -> starting");
    assert_eq!(reaper, Some(9));
    assert_eq!(slot.lock().tag(), DomainSlotTag::Starting);

    // Simulate background reaper observing worker panic before `reaper.join()` returns `Ok(())`.
    DomainSlot::poison(&slot);
    assert_eq!(
        DomainSlot::verify_after_reaper(&slot, true),
        Err(Error::Unavailable)
    );
    assert_eq!(guard.commit(), Err(Error::Unavailable));
    assert_eq!(slot.lock().tag(), DomainSlotTag::Poisoned);
    assert_eq!(DomainSlot::begin_reap(&slot, 11), Err(11));
    assert_eq!(slot.lock().tag(), DomainSlotTag::Poisoned);

    // 2. Reaper thread itself panics (`reaper_clean = false`): slot transitions `Starting -> Poisoned`,
    //    and dropping `StartGuard` during unwind must NOT reset `Poisoned` back to `Idle`.
    let slot2 = Mutex::new(DomainSlot::<u32>::Reaping(12));
    let (guard2, _) = DomainSlot::acquire(&slot2).expect("reaping -> starting");
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = guard2;
        let res = DomainSlot::verify_after_reaper(&slot2, false);
        assert_eq!(res, Err(Error::Unavailable));
        panic!("simulated startup unwind after reaper panic");
    }));
    assert!(unwind.is_err());
    assert_eq!(slot2.lock().tag(), DomainSlotTag::Poisoned);
    assert!(matches!(
        DomainSlot::acquire(&slot2),
        Err(Error::Unavailable)
    ));

    // 3. Explicit `StartGuard::poison()` on worker startup thread panic permanently locks out reuse.
    let slot3 = Mutex::new(DomainSlot::<u32>::Idle);
    let (guard3, _) = DomainSlot::acquire(&slot3).expect("idle -> starting");
    assert!(matches!(
        DomainSlot::acquire(&slot3),
        Err(Error::DomainInUse)
    ));
    guard3.poison();
    assert_eq!(slot3.lock().tag(), DomainSlotTag::Poisoned);
    assert!(matches!(
        DomainSlot::acquire(&slot3),
        Err(Error::Unavailable)
    ));
}
