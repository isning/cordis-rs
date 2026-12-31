use super::*;
use core::future::Future;
use core::pin::Pin;
use core::ptr::NonNull;
use core::task::{Context as TaskContext, Poll, Waker};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// =========================================================================
// 1. Runner & Rig
// =========================================================================

fn poll_ready<T: Send + 'static>(mut fut: AbiFuture<T>) -> AbiOutcome<T> {
    let mut cx = TaskContext::from_waker(Waker::noop());
    match Pin::new(&mut fut).poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("expected immediate Poll::Ready in unit table"),
    }
}

#[stabby::stabby]
#[repr(C)]
struct TamperedEntryV3 {
    abi_version: u32,
    descriptor: extern "C" fn() -> AbiPluginDescriptor,
}
#[cfg(not(miri))]
type TamperedEntryFn = extern "C" fn(u32) -> AbiOutcome<TamperedEntryV3>;

#[cfg(not(miri))]
#[stabby::stabby]
#[repr(C)]
struct TrailingFieldEntry {
    abi_version: u32,
    descriptor: extern "C" fn() -> AbiOutcome<AbiPluginDescriptor>,
    apply: extern "C" fn(host: AbiHostContext, config_json: AbiBytes) -> AbiFuture<()>,
    extra_tail: u64,
}
#[cfg(not(miri))]
type TrailingFieldEntryFn = extern "C" fn(u32) -> AbiOutcome<TrailingFieldEntry>;

// =========================================================================
// 2. Positive & Single-Field Perturbation Table
// =========================================================================

#[cfg(not(miri))]
struct TypeReportCheckCase {
    name: &'static str,
    report: &'static stabby::abi::report::TypeReport,
    expected_compatible: bool,
}

#[test]
fn stabby_v4_constants_and_type_report_compatibility_table() {
    assert_eq!(ABI_VERSION, 4);
    assert_eq!(STABBY_ABI_VERSION_STR, "4");
    assert_eq!(ENTRY_SYMBOL, b"cordis_stabby_plugin_entry");
    assert_eq!(
        ENTRY_REPORT_SYMBOL,
        b"cordis_stabby_plugin_entry_type_report"
    );

    assert!(is_type_report_compatible(
        <AbiPluginDescriptor as stabby::IStable>::REPORT,
        <AbiPluginDescriptor as stabby::IStable>::REPORT,
    ));
    assert!(!is_type_report_compatible(
        <AbiPluginDescriptor as stabby::IStable>::REPORT,
        <TamperedEntryV3 as stabby::IStable>::REPORT,
    ));

    #[cfg(not(miri))]
    {
        let expected = <PluginEntryFn as stabby::IStable>::REPORT;
        let cases = [
            TypeReportCheckCase {
                name: "exact_plugin_entry_fn_v4",
                report: <PluginEntryFn as stabby::IStable>::REPORT,
                expected_compatible: true,
            },
            TypeReportCheckCase {
                name: "tampered_descriptor_return_and_missing_apply",
                report: <TamperedEntryFn as stabby::IStable>::REPORT,
                expected_compatible: false,
            },
            TypeReportCheckCase {
                name: "trailing_extra_field_detected_by_gen_id",
                report: <TrailingFieldEntryFn as stabby::IStable>::REPORT,
                expected_compatible: false,
            },
        ];

        let mut failures = Vec::new();
        for case in &cases {
            let actual = is_type_report_compatible(expected, case.report);
            if actual != case.expected_compatible {
                failures.push(format!(
                    "{}: expected compatible={}, got {}",
                    case.name, case.expected_compatible, actual
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "TypeReport compatibility table failures:\n{}",
            failures.join("\n")
        );
    }
}

#[test]
fn abi_envelope_ensure_host_owned_preserves_host_slab_and_copies_foreign_once() {
    static FOREIGN_DROPS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn noop_clone(_: NonNull<u8>) {}
    extern "C" fn count_drop(_: NonNull<u8>) {
        FOREIGN_DROPS.fetch_add(1, Ordering::SeqCst);
    }
    static FOREIGN_VT: AbiBytesVtable = AbiBytesVtable {
        clone_fn: noop_clone,
        drop_fn: count_drop,
    };

    let host_env = AbiEnvelope::new(WireCodec::Cbor, AbiBytes::from_slice(b"host-16b"));
    let host_ensured = host_env.ensure_host_owned();
    assert_eq!(
        host_env.payload.as_slice().as_ptr(),
        host_ensured.payload.as_slice().as_ptr(),
        "host-owned AbiEnvelope must clone RC slab in O(1) without reallocating"
    );

    #[repr(C, align(16))]
    struct Aligned16([u8; 16]);
    let buf = Aligned16(*b"foreign-envelope");
    let ptr = NonNull::new(buf.0.as_ptr() as *mut u8).expect("non-null");
    let foreign_bytes = unsafe { AbiBytes::from_raw_parts(ptr, 16, NonNull::from(&FOREIGN_VT)) };
    let foreign_env = AbiEnvelope::new(WireCodec::Rkyv, foreign_bytes);
    let materialized = foreign_env.ensure_host_owned();
    assert!(materialized.payload.is_host_owned());
    assert_eq!(materialized.codec, WireCodec::Rkyv);
    assert_eq!(materialized.payload.as_slice(), b"foreign-envelope");
    assert_ne!(
        materialized.payload.as_slice().as_ptr(),
        foreign_env.payload.as_slice().as_ptr()
    );
    drop(foreign_env);
    assert_eq!(FOREIGN_DROPS.load(Ordering::SeqCst), 1);
    assert_eq!(materialized.payload.as_slice(), b"foreign-envelope");
}

// =========================================================================
// 3. Boundary & Fail-Closed Table
// =========================================================================

struct NullContextCallCase {
    name: &'static str,
    run: fn() -> AbiStatusCode,
}

#[test]
fn null_abi_host_context_fails_closed_with_unavailable_across_all_methods() {
    assert!(AbiHostContext::NULL.is_null());
    assert!(AbiHostContext::NULL.vtable_ref().is_none());
    assert!(AbiHostContext::NULL.clone().is_null());

    let cases = [
        NullContextCallCase {
            name: "generation",
            run: || match AbiHostContext::NULL.generation() {
                AbiOutcome::Err(e) => e.status,
                other => panic!("expected Err, got {other:?}"),
            },
        },
        NullContextCallCase {
            name: "with_isolated_service",
            run: || match AbiHostContext::NULL
                .with_isolated_service(AbiStr::from_str_slice("svc.alpha"))
            {
                AbiOutcome::Err(e) => e.status,
                other => panic!("expected Err, got {other:?}"),
            },
        },
        NullContextCallCase {
            name: "with_service_realms",
            run: || match AbiHostContext::NULL.with_service_realms(StabbyVec::new()) {
                AbiOutcome::Err(e) => e.status,
                other => panic!("expected Err, got {other:?}"),
            },
        },
        NullContextCallCase {
            name: "with_child_scope",
            run: || match AbiHostContext::NULL.with_child_scope() {
                AbiOutcome::Err(e) => e.status,
                other => panic!("expected Err, got {other:?}"),
            },
        },
    ];

    let mut failures = Vec::new();
    for case in &cases {
        let status = (case.run)();
        if status != AbiStatusCode::Unavailable {
            failures.push(format!(
                "{}: expected Unavailable, got {status:?}",
                case.name
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "AbiHostContext::NULL fail-closed table failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn abi_around_next_single_consumption_and_uncalled_drop_table() {
    struct DropTracker(Arc<AtomicUsize>);
    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    extern "C" fn echo_next(
        ctx: AbiOwnedPtr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        drop(ctx);
        AbiFuture::ok(AbiEnvelope::new(codec, payload))
    }

    // Case 1: Empty continuation fails closed with InvalidArg.
    let empty = AbiAroundNext::default();
    assert!(!empty.is_present());
    match poll_ready(empty.call(WireCodec::Json, AbiBytes::EMPTY)) {
        AbiOutcome::Err(err) => assert_eq!(err.status, AbiStatusCode::InvalidArg),
        other => panic!("expected InvalidArg on empty AbiAroundNext, got {other:?}"),
    }

    // Case 2: Live continuation invokes once and drops state once.
    let drops_called = Arc::new(AtomicUsize::new(0));
    let live = AbiAroundNext::new(
        AbiOwnedPtr::new(DropTracker(Arc::clone(&drops_called))),
        echo_next,
    );
    assert!(live.is_present());
    match poll_ready(live.call(WireCodec::Postcard, AbiBytes::from_slice(b"ok"))) {
        AbiOutcome::Ok(env) => {
            assert_eq!(env.codec, WireCodec::Postcard);
            assert_eq!(env.payload.as_slice(), b"ok");
        }
        other => panic!("expected Ok from live AbiAroundNext, got {other:?}"),
    }
    assert_eq!(drops_called.load(Ordering::SeqCst), 1);

    // Case 3: Uncalled live continuation still drops its host state exactly once.
    let drops_uncalled = Arc::new(AtomicUsize::new(0));
    let uncalled = AbiAroundNext::new(
        AbiOwnedPtr::new(DropTracker(Arc::clone(&drops_uncalled))),
        echo_next,
    );
    drop(uncalled);
    assert_eq!(drops_uncalled.load(Ordering::SeqCst), 1);
}

// =========================================================================
// 4. Concurrency / Resource / Complexity Probes
// =========================================================================

#[test]
fn abi_owned_ptr_into_raw_and_panicking_destructor_isolation() {
    let drops = Arc::new(AtomicUsize::new(0));
    struct PanicOnDrop(Arc<AtomicUsize>);
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("destructor panic contained by AbiOwnedPtr");
        }
    }

    let owned = AbiOwnedPtr::new(PanicOnDrop(Arc::clone(&drops)));
    assert!(!owned.is_null());
    let (ptr, drop_fn) = owned.into_raw();
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "into_raw must suppress automatic Drop"
    );

    let restored = unsafe { AbiOwnedPtr::from_raw(ptr, drop_fn) };
    drop(restored);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}
