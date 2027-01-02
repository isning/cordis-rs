//! Section 4 of `bun_ffi_boundary_safety`: double-panic `Drop` containment across
//! all 39 `extern "C" fn` entrypoints and multi-runtime `RUNTIMES` slot isolation
//! with reentrant interrupt callback lock-freedom.

use crate::{ffi, noop_interrupt, noop_managed_reply, noop_portable_reply, noop_provider_wake};
use cordis_backend_bun::bun_ffi_boundary::{BunEventRemoveStatus, BunFfiTestHarness};
use std::ffi::c_char;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

#[test]
fn bun_ffi_entrypoints_contain_panicking_payload_drops() {
    crate::harness::with_serialized_fd_guard(
        "bun_ffi_double_panic_drops",
        || {},
        || {
            static DOUBLE_PANIC_STEPS: AtomicUsize = AtomicUsize::new(0);
            DOUBLE_PANIC_STEPS.store(0, Ordering::SeqCst);

            let harness = BunFfiTestHarness::new();
            let rid = harness.runtime_id();
            let json = c"{}";

            let check_step = |label: &'static str, expected_steps: usize| {
                assert_eq!(
                    DOUBLE_PANIC_STEPS.load(Ordering::SeqCst),
                    expected_steps,
                    "double-panic payload was not both thrown and dropped inside `{label}`"
                );
            };

            let mut step = 0usize;
            macro_rules! verify_guard {
                ($label:literal, $call:expr, $check:expr) => {{
                    ffi::arm_double_panic_once(&DOUBLE_PANIC_STEPS);
                    let out = $call;
                    step += 2;
                    check_step($label, step);
                    $check(out);
                }};
            }

            verify_guard!(
                "configure_interrupt",
                ffi::configure_interrupt(rid, Some(noop_interrupt)),
                |v| assert_eq!(v, 0)
            );
            verify_guard!("detach_interrupt", ffi::detach_interrupt(rid), |()| {});
            verify_guard!("fence_worker", ffi::fence_worker(rid), |()| {});
            verify_guard!("register", ffi::register(rid), |v| assert_eq!(v, -1));
            verify_guard!(
                "publish_package_reply",
                unsafe { ffi::publish_package_reply(json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "configure_managed_reply",
                ffi::configure_managed_reply(Some(noop_managed_reply)),
                |v| assert_eq!(v, 0)
            );
            verify_guard!("detach_managed_reply", ffi::detach_managed_reply(), |()| {});
            verify_guard!(
                "update_managed",
                unsafe { ffi::update_managed(1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "configure_portable_reply",
                ffi::configure_portable_reply(Some(noop_portable_reply)),
                |()| {}
            );
            verify_guard!(
                "detach_portable_reply",
                ffi::detach_portable_reply(),
                |()| {}
            );
            verify_guard!(
                "take_portable_reply",
                ffi::take_portable_reply(1),
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "retire_portable_references",
                ffi::retire_portable_references(1),
                |()| {}
            );
            verify_guard!(
                "configure_portable_provider",
                ffi::configure_portable_provider(Some(noop_provider_wake)),
                |()| {}
            );
            verify_guard!(
                "provide_portable",
                unsafe { ffi::provide_portable(1, 1, json.as_ptr()) },
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "take_portable_provider_call",
                ffi::take_portable_provider_call(1),
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "finish_portable_provider_call",
                unsafe { ffi::finish_portable_provider_call(1, json.as_ptr()) },
                |()| {}
            );
            verify_guard!(
                "resolve_portable",
                unsafe { ffi::resolve_portable(1, json.as_ptr()) },
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "invoke_portable",
                unsafe { ffi::invoke_portable(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "register_portable_event",
                unsafe { ffi::register_portable_event(1, 1, 0, json.as_ptr()) },
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "remove_portable_event",
                ffi::remove_portable_event(1, 1),
                |v| assert_eq!(v, BunEventRemoveStatus::StaleRegistration as u8)
            );
            verify_guard!(
                "query_portable_event",
                unsafe { ffi::query_portable_event(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "start_portable_waterfall",
                unsafe { ffi::start_portable_waterfall(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "resume_portable_waterfall",
                unsafe { ffi::resume_portable_waterfall(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "call_portable_next",
                unsafe { ffi::call_portable_next(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "consume_event_failure_receipt",
                ffi::consume_event_failure_receipt(1, 1),
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "acknowledge_provider_retirement",
                ffi::acknowledge_provider_retirement(1),
                |()| {}
            );
            verify_guard!(
                "issue_capability",
                unsafe { ffi::issue_capability(1, 1, json.as_ptr()) },
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "move_capability",
                unsafe { ffi::move_capability(1, 1, json.as_ptr()) },
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "borrow_capability",
                ffi::borrow_capability(1, 1),
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!("drop_capability_ref", ffi::drop_capability_ref(1), |()| {});
            verify_guard!(
                "invoke_capability",
                unsafe { ffi::invoke_capability(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "release_capability",
                ffi::release_capability(1, 1),
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "open_capability_stream",
                ffi::open_capability_stream(1, 4),
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "send_capability_stream",
                unsafe { ffi::send_capability_stream(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "grant_capability_stream",
                ffi::grant_capability_stream(1, 4),
                |p: *mut c_char| assert!(p.is_null())
            );
            verify_guard!(
                "receive_capability_stream",
                ffi::receive_capability_stream(1, 1),
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "close_capability_stream",
                ffi::close_capability_stream(1, 1, 2),
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "close_capability_receiver",
                ffi::close_capability_receiver(1, 2),
                |v| assert_eq!(v, 0)
            );
            verify_guard!(
                "invoke_with_claims",
                unsafe { ffi::invoke_with_claims(1, 1, json.as_ptr()) },
                |v| assert_eq!(v, 0)
            );

            assert_eq!(
                step,
                39 * 2,
                "all registered C-FFI entrypoints must be covered"
            );
        },
    );
}

#[test]
fn multi_runtime_slots_isolate_controls_and_allow_reentrant_interrupt_callbacks() {
    crate::harness::with_serialized_fd_guard(
        "bun_ffi_multi_runtime_slots",
        || {},
        || {
            static REENTRANT_TARGET_ID: AtomicU32 = AtomicU32::new(0);
            static REENTRANT_CALLS: AtomicUsize = AtomicUsize::new(0);
            static SIBLING_CALLS: AtomicUsize = AtomicUsize::new(0);

            extern "C" fn reentrant_interrupt() {
                let rid = REENTRANT_TARGET_ID.load(Ordering::SeqCst);
                REENTRANT_CALLS.fetch_add(1, Ordering::SeqCst);
                assert!(ffi::runtime_slot_exists(rid));
                ffi::fence_worker(rid);
                ffi::detach_interrupt(rid);
                assert_eq!(ffi::configure_interrupt(rid, Some(noop_interrupt)), 1);
                ffi::detach_interrupt(rid);
            }

            extern "C" fn sibling_interrupt() {
                SIBLING_CALLS.fetch_add(1, Ordering::SeqCst);
            }

            REENTRANT_CALLS.store(0, Ordering::SeqCst);
            SIBLING_CALLS.store(0, Ordering::SeqCst);

            let harness_a = BunFfiTestHarness::new();
            let harness_b = BunFfiTestHarness::new();
            let id_a = harness_a.runtime_id();
            let id_b = harness_b.runtime_id();
            assert_ne!(id_a, id_b);
            assert!(ffi::runtime_slot_exists(id_a));
            assert!(ffi::runtime_slot_exists(id_b));

            REENTRANT_TARGET_ID.store(id_a, Ordering::SeqCst);
            assert_eq!(ffi::configure_interrupt(id_a, Some(reentrant_interrupt)), 1);
            assert_eq!(ffi::configure_interrupt(id_b, Some(sibling_interrupt)), 1);

            harness_a
                .trigger_interrupt()
                .expect("reentrant interrupt on runtime A must not deadlock");
            assert_eq!(REENTRANT_CALLS.load(Ordering::SeqCst), 1);
            assert_eq!(SIBLING_CALLS.load(Ordering::SeqCst), 0);
            assert!(harness_a.trigger_interrupt().is_err());

            drop(harness_a);
            assert!(!ffi::runtime_slot_exists(id_a));
            assert!(ffi::runtime_slot_exists(id_b));

            harness_b
                .trigger_interrupt()
                .expect("sibling runtime B interrupt still active");
            assert_eq!(SIBLING_CALLS.load(Ordering::SeqCst), 1);

            drop(harness_b);
            assert!(!ffi::runtime_slot_exists(id_b));
        },
    );
}
