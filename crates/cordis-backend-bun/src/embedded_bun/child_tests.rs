//! Pure-memory wire-encoding bijection and transactional child lifecycle tests
//! for [`super::child::ActivationStatus`] and [`super::child::BunChild`].

use super::child::{ActivationStatus, BunChild};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;

struct ActivationWireEncodingCase {
    name: &'static str,
    status: ActivationStatus,
    expected_tag: u8,
    expected_projection: u32,
}

#[test]
fn miri_activation_wire_encoding_bijection_and_unsigned_full_range() {
    let cases = [
        ActivationWireEncodingCase {
            name: "pending_admission_tag_zero",
            status: ActivationStatus::PendingAdmission,
            expected_tag: 0,
            expected_projection: 0,
        },
        ActivationWireEncodingCase {
            name: "initial_admitted_tag_one",
            status: ActivationStatus::InitialAdmitted,
            expected_tag: 1,
            expected_projection: 0,
        },
        ActivationWireEncodingCase {
            name: "failed_tag_two",
            status: ActivationStatus::Failed,
            expected_tag: 2,
            expected_projection: 0,
        },
        ActivationWireEncodingCase {
            name: "cancelled_tag_three",
            status: ActivationStatus::Cancelled,
            expected_tag: 3,
            expected_projection: 0,
        },
        ActivationWireEncodingCase {
            name: "waiting_dependencies_tag_four",
            status: ActivationStatus::WaitingDependencies,
            expected_tag: 4,
            expected_projection: 0,
        },
        ActivationWireEncodingCase {
            name: "reactivated_min_nonzero_u32",
            status: ActivationStatus::Reactivated(NonZeroU32::MIN),
            expected_tag: 5,
            expected_projection: 1,
        },
        ActivationWireEncodingCase {
            name: "reactivated_i32_max_boundary",
            status: ActivationStatus::Reactivated(NonZeroU32::new(i32::MAX as u32).unwrap()),
            expected_tag: 5,
            expected_projection: i32::MAX as u32,
        },
        ActivationWireEncodingCase {
            name: "reactivated_high_bit_set_no_sign_collision",
            status: ActivationStatus::Reactivated(NonZeroU32::new(0x8000_0000).unwrap()),
            expected_tag: 5,
            expected_projection: 0x8000_0000,
        },
        ActivationWireEncodingCase {
            name: "reactivated_u32_max_no_wraparound",
            status: ActivationStatus::Reactivated(NonZeroU32::MAX),
            expected_tag: 5,
            expected_projection: u32::MAX,
        },
    ];

    let mut seen_packed = Vec::with_capacity(cases.len());
    for case in &cases {
        let (tag, proj) = case.status.to_wire_parts();
        assert_eq!(tag, case.expected_tag, "case={}", case.name);
        assert_eq!(proj, case.expected_projection, "case={}", case.name);

        let packed = case.status.pack_wire();
        assert_eq!(
            (packed >> 32) as u8,
            case.expected_tag,
            "case={}",
            case.name
        );
        assert_eq!(
            packed as u32, case.expected_projection,
            "case={}",
            case.name
        );
        assert!(
            !seen_packed.contains(&packed),
            "duplicate packed representation in case={}",
            case.name
        );
        seen_packed.push(packed);
    }
}

#[test]
fn miri_projection_claim_guard_rolls_back_on_drop_and_commits_out_of_lock() {
    static OBSERVED_CALLBACK: AtomicU64 = AtomicU64::new(0);

    extern "C" fn capture_waiter(id: i32, tag: u8, projection_id: u32) {
        let encoded = ((id as u32 as u64) << 40) | ((tag as u64) << 32) | (projection_id as u64);
        OBSERVED_CALLBACK.store(encoded, Ordering::SeqCst);
    }

    let child = BunChild::new(7, "bun/miri-child".to_owned(), 1);
    assert!(!child.is_projected());

    // 1. Registering `wait` while `PendingAdmission` returns `(0, 0)` and arms waiter.
    assert_eq!(child.wait(capture_waiter), 0);

    // 2. Claiming projection then dropping before `commit` rolls `projecting` back
    //    without flipping `projected`, allowing retry on the initial `executor.id` slot.
    {
        let guard = child.claim_projection().expect("initial claim");
        assert!(guard.is_first());
        assert!(
            child.claim_projection().is_err(),
            "concurrent projection claim while projecting must fail closed"
        );
        drop(guard);
    }
    assert!(
        !child.is_projected(),
        "aborted ProjectionClaimGuard must not mark child projected"
    );

    // 3. Second claim still sees `is_first() == true` and commits `Reactivated` / `InitialAdmitted`.
    let guard = child.claim_projection().expect("retry claim");
    assert!(guard.is_first());
    let (tx, mut rx) = oneshot::channel();
    OBSERVED_CALLBACK.store(0, Ordering::SeqCst);
    let auto_notify = guard.commit(7, ActivationStatus::InitialAdmitted, tx);
    assert!(!auto_notify, "armed waiter consumes notification directly");
    assert!(child.is_projected());

    let recorded = OBSERVED_CALLBACK.load(Ordering::SeqCst);
    assert_eq!((recorded >> 40) as u32, 7);
    assert_eq!(((recorded >> 32) & 0xff) as u8, 1);
    assert_eq!(recorded as u32, 0);

    assert!(child.finish(true));
    assert_eq!(rx.try_recv(), Ok(true));

    // 4. Subsequent reactivation claim observes `is_first() == false` and carries high-bit `NonZeroU32`.
    let guard2 = child.claim_projection().expect("reactivation claim");
    assert!(!guard2.is_first());
    let (tx2, _rx2) = oneshot::channel();
    let reactivated_id = NonZeroU32::new(0x9000_0042).unwrap();
    let auto_notify2 = guard2.commit(7, ActivationStatus::Reactivated(reactivated_id), tx2);
    assert!(auto_notify2);
    assert_eq!(child.wait(capture_waiter), ((5u64) << 32) | 0x9000_0042u64);

    // 5. Disposal claim while apply is pending cancels the apply channel and rejects duplicate dispose.
    extern "C" fn noop_dispose(_id: i32, _ok: i32) {}
    assert!(child.claim_dispose(noop_dispose));
    assert!(!child.claim_dispose(noop_dispose));
    assert!(child.claim_projection().is_err());
    assert_eq!(child.detach_waiter(), None);
}
