//! Forward and invariant tests for C1 multi-lane ServiceSlot, RwLock store, and Fiber inverted index.

#![cfg(all(feature = "internal-api", feature = "experimental-foreign"))]

use cordis_core::event::WireCodecMask;

use cordis_core::__internal::{
    ForeignContextCapability, PortableExecutionDomain, capture_foreign_context, portable_endpoint,
};
use cordis_core::event::observer_sync;
use cordis_core::observation::RuntimeObservation;
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError, MultiLanePayload,
    MultiLanePublishError, MultiLaneSetError, PortableContract, PortableServiceError,
    PortableValueNode, ServiceLookupError, ServiceName, ValuePacket,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin, Service};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct MultiSvc(u64);
impl Service for MultiSvc {
    const NAME: &'static str = "c1.multi-lane.service";
}

struct ConflictingNative;
impl Service for ConflictingNative {
    const NAME: &'static str = "c1.multi-lane.service";
}

struct SingleNative;
impl Service for SingleNative {
    const NAME: &'static str = "c1.single-lane.exclusive";
}

fn portable_contract(name: &str, digest_byte: u8) -> PortableContract {
    PortableContract::new("cordis.test", "c1", name, "1.0.0", [digest_byte; 32]).unwrap()
}

fn el_contract(name: &str) -> ExecutorLocalContract {
    ExecutorLocalContract::new("test-exec", "abi-v1", name)
}

fn int_packet(v: i64) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Signed(v)],
    }
}

harness::cordis_test! {
async fn multi_lane_publication_and_atomic_set_share_occurrence_and_preserve_codec_mask() {
    let root = Context::new();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_cb = observed.clone();
    root.observe_runtime(observer_sync(move |_ctx, obs: RuntimeObservation| {
        observed_cb.lock().push(obs);
        Ok::<(), Infallible>(())
    }))
    .unwrap();

    let foreign = capture_foreign_context(&root).unwrap();
    foreign
        .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
        .unwrap();

    let name = ServiceName::new(MultiSvc::NAME);
    let el_c = el_contract("multi");
    let el_v1 = foreign.bind_executor_local_value(el_c.clone()).unwrap();
    let p_c = portable_contract("multi", 7);

    let payload_v1 = MultiLanePayload::new()
        .with_native(Arc::new(MultiSvc(10)))
        .with_executor_local(el_c.clone(), el_v1.clone())
        .with_portable(
            p_c.clone(),
            WireCodecMask::from_bits(0b0000_0101),
            None,
            portable_endpoint(|_req: ValuePacket| async move { Ok(int_packet(10)) }),
        );

    let publication = foreign
        .provide_multi_lane(name.clone(), payload_v1)
        .unwrap();
    let pub_id = publication.publication_id();

    // All three lanes resolve from the single slot under the same occurrence.
    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 10);
    let el_ref = foreign.try_executor_local(&name, &el_c).unwrap();
    assert_eq!(el_ref.value().unwrap(), el_v1);
    let p_ref = foreign.try_portable(&name, &p_c).unwrap();
    assert_eq!(p_ref.publication_id(), pub_id);
    assert_eq!(p_ref.codec_mask(), WireCodecMask::from_bits(0b0000_0101));
    let resp = p_ref.invoke(int_packet(0)).await.unwrap();
    assert_eq!(resp, int_packet(10));

    // Atomic set() updates all three lanes under the same occurrence_id.
    let el_v2 = foreign.bind_executor_local_value(el_c.clone()).unwrap();
    let payload_v2 = MultiLanePayload::new()
        .with_native(Arc::new(MultiSvc(20)))
        .with_executor_local(el_c.clone(), el_v2.clone())
        .with_portable(
            p_c.clone(),
            WireCodecMask::from_bits(0b0000_0111),
            None,
            portable_endpoint(|_req: ValuePacket| async move { Ok(int_packet(20)) }),
        );
    publication.set(payload_v2).unwrap();

    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 20);
    assert_eq!(el_ref.value().unwrap(), el_v2);
    // Existing PortableServiceRef still points to the same occurrence, and fresh
    // lookups see the updated codec_mask.
    let resp2 = p_ref.invoke(int_packet(0)).await.unwrap();
    assert_eq!(resp2, int_packet(20));
    let p_ref2 = foreign.try_portable(&name, &p_c).unwrap();
    assert_eq!(p_ref2.publication_id(), pub_id);
    assert_eq!(p_ref2.codec_mask(), WireCodecMask::from_bits(0b0000_0111));

    // Public RuntimeObservation::ServiceVisibility exposes portable_descriptor()
    // under `experimental-foreign` while remaining non-exhaustive and zero-serde.
    // Wait briefly for detached observation delivery.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let found = observed.lock().iter().any(|obs| {
                matches!(
                    obs,
                    RuntimeObservation::ServiceVisibility {
                        service,
                        realm: _,
                        previous: None,
                        current: Some(id),
                        ..
                    } if service == MultiSvc::NAME && *id == pub_id
                ) && obs.portable_descriptor()
                    == Some((&p_c, WireCodecMask::from_bits(0b0000_0101)))
            });
            if found {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ServiceVisibility observation delivered with portable_descriptor");

    publication.remove().unwrap();
    assert!(matches!(
        root.try_service::<MultiSvc>(),
        Err(ServiceLookupError::Unavailable { .. })
    ));
    assert!(matches!(
        foreign.try_executor_local(&name, &el_c),
        Err(ExecutorLocalLookupError::Unavailable { .. })
    ));
    assert!(matches!(
        foreign.try_portable(&name, &p_c),
        Err(PortableServiceError::Unavailable { .. })
    ));
}
}

#[test]
fn runtime_wide_contract_binding_enforces_single_lane_exclusivity_and_multi_lane_monotonicity() {
    // 1. SingleLane Native vs ExecutorLocal remains mutually exclusive across realms.
    let single_rt = Context::new();
    let _native_pub = single_rt.provide(Arc::new(SingleNative)).unwrap();
    let isolated_single = single_rt.with_isolated_service(SingleNative::NAME);
    let foreign_single = capture_foreign_context(&isolated_single).unwrap();
    let el_c = el_contract("excl");
    let el_v = foreign_single
        .bind_executor_local_value(el_c.clone())
        .unwrap();
    assert!(matches!(
        foreign_single.provide_executor_local(
            ServiceName::new(SingleNative::NAME),
            el_c.clone(),
            el_v,
        ),
        Err(ExecutorLocalPublishError::ContractMismatch { .. })
    ));

    // 2. MultiLane binds per-lane contracts monotonically across realms and rejects mismatches.
    let multi_rt = Context::new();
    let foreign_a = capture_foreign_context(&multi_rt).unwrap();
    let name = ServiceName::new(MultiSvc::NAME);
    let _pub_a = foreign_a
        .provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_native(Arc::new(MultiSvc(1))),
        )
        .unwrap();

    // Realm B adds the executor_local lane monotonically under the same MultiLane ServiceName.
    let realm_b = multi_rt.with_isolated_service(MultiSvc::NAME);
    let foreign_b = capture_foreign_context(&realm_b).unwrap();
    let el_v_b = foreign_b.bind_executor_local_value(el_c.clone()).unwrap();
    let pub_b = foreign_b
        .provide_multi_lane(
            name.clone(),
            MultiLanePayload::new()
                .with_native(Arc::new(MultiSvc(2)))
                .with_executor_local(el_c.clone(), el_v_b),
        )
        .unwrap();

    // Realm C rejects a conflicting native TypeId on the same ServiceName.
    let realm_c = multi_rt.with_isolated_service(MultiSvc::NAME);
    let foreign_c = capture_foreign_context(&realm_c).unwrap();
    assert!(matches!(
        foreign_c.provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_native(Arc::new(ConflictingNative)),
        ),
        Err(MultiLanePublishError::ContractMismatch { .. })
    ));

    // Realm C also rejects a conflicting ExecutorLocalContract.
    let other_el_c = el_contract("different");
    let other_el_v = foreign_c
        .bind_executor_local_value(other_el_c.clone())
        .unwrap();
    assert!(matches!(
        foreign_c.provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_executor_local(other_el_c, other_el_v),
        ),
        Err(MultiLanePublishError::ContractMismatch { .. })
    ));

    // Atomic set() with a conflicting native type is rejected without disturbing current values.
    assert!(matches!(
        pub_b.set(MultiLanePayload::new().with_native(Arc::new(ConflictingNative))),
        Err(MultiLaneSetError::ContractMismatch { .. })
    ));
    assert_eq!(realm_b.try_service::<MultiSvc>().unwrap().0, 2);
}

#[test]
fn rwlock_concurrent_reads_never_observe_torn_multi_lane_updates() {
    let root = Context::new();
    let foreign = capture_foreign_context(&root).unwrap();
    let name = ServiceName::new(MultiSvc::NAME);
    let el_c = el_contract("concurrent");

    let values: Vec<_> = (0..64)
        .map(|_| foreign.bind_executor_local_value(el_c.clone()).unwrap())
        .collect();

    let pub_handle = foreign
        .provide_multi_lane(
            name.clone(),
            MultiLanePayload::new()
                .with_native(Arc::new(MultiSvc(0)))
                .with_executor_local(el_c.clone(), values[0].clone()),
        )
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let root_r = root.clone();
        let foreign_r = foreign.clone();
        let name_r = name.clone();
        let el_c_r = el_c.clone();
        let done_r = done.clone();
        readers.push(std::thread::spawn(move || {
            while !done_r.load(Ordering::Relaxed) {
                let n = root_r.try_service::<MultiSvc>().unwrap().0;
                assert!(n < 64);
                let _el = foreign_r
                    .try_executor_local(&name_r, &el_c_r)
                    .unwrap()
                    .value()
                    .unwrap();
            }
        }));
    }

    for i in 1..64u64 {
        pub_handle
            .set(
                MultiLanePayload::new()
                    .with_native(Arc::new(MultiSvc(i)))
                    .with_executor_local(el_c.clone(), values[i as usize].clone()),
            )
            .unwrap();
    }

    done.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.join().unwrap();
    }
    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 63);
    assert_eq!(
        foreign
            .try_executor_local(&name, &el_c)
            .unwrap()
            .value()
            .unwrap(),
        values[63]
    );
}

struct MultiProviderPlugin(Arc<Mutex<Option<ForeignContextCapability>>>);
impl Plugin for MultiProviderPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let cap = capture_foreign_context(&ctx).unwrap();
        let _pub = cap
            .provide_multi_lane(
                ServiceName::new(MultiSvc::NAME),
                MultiLanePayload::new().with_native(Arc::new(MultiSvc(99))),
            )
            .unwrap();
        *self.0.lock() = Some(cap);
        Ok(())
    }
}

harness::cordis_test! {
async fn fiber_teardown_withdraws_multi_lane_slot_and_allows_clean_republish() {
    let root = Context::new();
    let captured = Arc::new(Mutex::new(None));
    let fiber = root
        .spawn(PreparedPlugin::from_input(
            MultiProviderPlugin(captured.clone()),
            (),
        ))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 99);

    fiber.dispose().await.unwrap();
    assert!(matches!(
        root.try_service::<MultiSvc>(),
        Err(ServiceLookupError::Unavailable { .. })
    ));

    // Re-publish cleanly on root after fiber teardown.
    let _rep = root
        .provide_multi_lane(
            ServiceName::new(MultiSvc::NAME),
            MultiLanePayload::new().with_native(Arc::new(MultiSvc(100))),
        )
        .unwrap();
    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 100);
}
}

#[test]
fn multi_lane_set_enforces_exact_lane_set_equality() {
    let root = Context::new();
    let foreign = capture_foreign_context(&root).unwrap();
    let name = ServiceName::new(MultiSvc::NAME);
    let el_c = el_contract("exact-lanes");
    let el_v1 = foreign.bind_executor_local_value(el_c.clone()).unwrap();
    let el_v2 = foreign.bind_executor_local_value(el_c.clone()).unwrap();

    // Publish with Native only.
    let publication = foreign
        .provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_native(Arc::new(MultiSvc(1))),
        )
        .unwrap();

    // Rejects adding a previously absent lane (None -> Some).
    let err_add = publication
        .set(
            MultiLanePayload::new()
                .with_native(Arc::new(MultiSvc(2)))
                .with_executor_local(el_c.clone(), el_v1.clone()),
        )
        .unwrap_err();
    assert!(matches!(
        err_add,
        cordis_core::service::MultiLaneSetError::ContractMismatch { .. }
    ));

    // Exact same lane set succeeds.
    publication
        .set(MultiLanePayload::new().with_native(Arc::new(MultiSvc(2))))
        .unwrap();
    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 2);
    publication.remove().unwrap();

    // Publish with Native + ExecutorLocal.
    let publication2 = foreign
        .provide_multi_lane(
            name.clone(),
            MultiLanePayload::new()
                .with_native(Arc::new(MultiSvc(10)))
                .with_executor_local(el_c.clone(), el_v1),
        )
        .unwrap();

    // Rejects dropping an active lane (Some -> None).
    let err_drop = publication2
        .set(MultiLanePayload::new().with_native(Arc::new(MultiSvc(20))))
        .unwrap_err();
    assert!(matches!(
        err_drop,
        cordis_core::service::MultiLaneSetError::ContractMismatch { .. }
    ));

    // Exact same lane set (both Native and ExecutorLocal) succeeds.
    publication2
        .set(
            MultiLanePayload::new()
                .with_native(Arc::new(MultiSvc(20)))
                .with_executor_local(el_c, el_v2),
        )
        .unwrap();
    assert_eq!(root.try_service::<MultiSvc>().unwrap().0, 20);
}

#[path = "../../../tests/support/harness.rs"]
mod harness;

harness::cordis_test! {
async fn multi_lane_portable_fingerprint_monotonicity_and_status_roundtrip_tables_hold() {
    use cordis_core::service::{PortableFailureStatus, PortableServiceFailure};
    use std::num::NonZeroU64;

    struct MultiLaneFingerprintCase {
        label: &'static str,
        initial_fp: Option<u64>,
        second_fp: Option<u64>,
        third_fp: Option<u64>,
        expect_second_ok: bool,
        expect_third_ok: bool,
    }

    const FP_CASES: &[MultiLaneFingerprintCase] = &[
        MultiLaneFingerprintCase {
            label: "none_then_none_then_some_latches_monotonically",
            initial_fp: None,
            second_fp: None,
            third_fp: Some(0xABCD_1234),
            expect_second_ok: true,
            expect_third_ok: true,
        },
        MultiLaneFingerprintCase {
            label: "some_then_matching_some_compatible",
            initial_fp: Some(0xABCD_1234),
            second_fp: Some(0xABCD_1234),
            third_fp: Some(0xABCD_1234),
            expect_second_ok: true,
            expect_third_ok: true,
        },
        MultiLaneFingerprintCase {
            label: "some_then_different_some_rejected",
            initial_fp: Some(0xABCD_1234),
            second_fp: Some(0xABCD_9999),
            third_fp: Some(0xABCD_1234),
            expect_second_ok: false,
            expect_third_ok: true,
        },
        MultiLaneFingerprintCase {
            label: "none_then_some_latches_and_rejects_conflicting_third",
            initial_fp: None,
            second_fp: Some(0xABCD_1234),
            third_fp: Some(0xABCD_9999),
            expect_second_ok: true,
            expect_third_ok: false,
        },
        MultiLaneFingerprintCase {
            label: "some_then_none_preserves_latched_fp_and_rejects_conflicting_third",
            initial_fp: Some(0xABCD_1234),
            second_fp: None,
            third_fp: Some(0xABCD_9999),
            expect_second_ok: true,
            expect_third_ok: false,
        },
    ];

    let mut failures = Vec::new();
    for case in FP_CASES {
        let root = Context::new();
        let cap_a = capture_foreign_context(&root).unwrap();
        cap_a
            .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
            .unwrap();

        let realm_b = root.with_isolated_service(MultiSvc::NAME);
        let cap_b = capture_foreign_context(&realm_b).unwrap();
        let realm_c = root.with_isolated_service(MultiSvc::NAME);
        let cap_c = capture_foreign_context(&realm_c).unwrap();
        let name = ServiceName::new(MultiSvc::NAME);
        let p_c = portable_contract("fp-probe", 0x55);
        let fp1 = case.initial_fp.and_then(NonZeroU64::new);
        let fp2 = case.second_fp.and_then(NonZeroU64::new);
        let fp3 = case.third_fp.and_then(NonZeroU64::new);

        let pub_a = cap_a
            .provide_multi_lane(
                name.clone(),
                MultiLanePayload::new().with_portable(
                    p_c.clone(),
                    WireCodecMask::from_bits(0x01),
                    fp1,
                    portable_endpoint(|req| async move { Ok(req) }),
                ),
            )
            .unwrap();

        let p_ref = cap_a.try_portable(&name, &p_c).unwrap();
        if p_ref.contract_fingerprint() != fp1 {
            failures.push(format!(
                "{}: initial contract_fingerprint()={:?}, expected={:?}",
                case.label,
                p_ref.contract_fingerprint(),
                fp1
            ));
        }

        let second_res = cap_b.provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_portable(
                p_c.clone(),
                WireCodecMask::from_bits(0x01),
                fp2,
                portable_endpoint(|req| async move { Ok(req) }),
            ),
        );
        let set_res = pub_a.set(MultiLanePayload::new().with_portable(
            p_c.clone(),
            WireCodecMask::from_bits(0x01),
            fp2,
            portable_endpoint(|req| async move { Ok(req) }),
        ));

        if case.expect_second_ok {
            if second_res.is_err() || set_res.is_err() {
                failures.push(format!(
                    "{}: expected second compatibility, got publish={:?} set={:?}",
                    case.label,
                    second_res.err(),
                    set_res.err()
                ));
            }
        } else if !matches!(second_res, Err(MultiLanePublishError::ContractMismatch { .. }))
            || !matches!(set_res, Err(MultiLaneSetError::ContractMismatch { .. }))
        {
            failures.push(format!(
                "{}: expected second ContractMismatch, got publish={:?} set={:?}",
                case.label,
                second_res.err(),
                set_res.err()
            ));
        }

        let third_res = cap_c.provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_portable(
                p_c.clone(),
                WireCodecMask::from_bits(0x01),
                fp3,
                portable_endpoint(|req| async move { Ok(req) }),
            ),
        );
        let third_set = pub_a.set(MultiLanePayload::new().with_portable(
            p_c.clone(),
            WireCodecMask::from_bits(0x01),
            fp3,
            portable_endpoint(|req| async move { Ok(req) }),
        ));

        if case.expect_third_ok {
            if third_res.is_err() || third_set.is_err() {
                failures.push(format!(
                    "{}: expected third compatibility, got publish={:?} set={:?}",
                    case.label,
                    third_res.err(),
                    third_set.err()
                ));
            }
        } else if !matches!(third_res, Err(MultiLanePublishError::ContractMismatch { .. }))
            || !matches!(third_set, Err(MultiLaneSetError::ContractMismatch { .. }))
        {
            failures.push(format!(
                "{}: expected third ContractMismatch, got publish={:?} set={:?}",
                case.label,
                third_res.err(),
                third_set.err()
            ));
        }
    }

    // Exhaustive 14-variant PortableFailureStatus table (discriminants 1..=14).
    const ALL_STATUSES: &[(PortableFailureStatus, u8)] = &[
        (PortableFailureStatus::InvalidArg, 1),
        (PortableFailureStatus::NotFound, 2),
        (PortableFailureStatus::PermissionDenied, 3),
        (PortableFailureStatus::Timeout, 4),
        (PortableFailureStatus::Cancelled, 5),
        (PortableFailureStatus::BackpressureFull, 6),
        (PortableFailureStatus::QuotaExceeded, 7),
        (PortableFailureStatus::Draining, 8),
        (PortableFailureStatus::Internal, 9),
        (PortableFailureStatus::AbiMismatch, 10),
        (PortableFailureStatus::Unavailable, 11),
        (PortableFailureStatus::CodecUnsupported, 12),
        (PortableFailureStatus::PolledAfterCompletion, 13),
        (PortableFailureStatus::CodecChanged, 14),
    ];

    let root = Context::new();
    let cap = capture_foreign_context(&root).unwrap();
    cap.bind_portable_execution_domain(PortableExecutionDomain::reentrant())
        .unwrap();
    let name = ServiceName::new("c1.status.roundtrip");
    let p_c = portable_contract("status", 0x77);
    let publication = cap
        .provide_multi_lane(
            name.clone(),
            MultiLanePayload::new().with_portable(
                p_c.clone(),
                WireCodecMask::from_bits(0x01),
                None,
                portable_endpoint(|req: ValuePacket| async move {
                    let code_idx = match req.nodes[0] {
                        PortableValueNode::Signed(v) => v as usize,
                        _ => 0,
                    };
                    let (status, raw) = ALL_STATUSES[code_idx];
                    Err(PortableServiceFailure {
                        code: format!("status-{raw}"),
                        message: "synthetic failure".into(),
                        receipt: None,
                        status: Some(status),
                    })
                }),
            ),
        )
        .unwrap();

    let p_ref = cap.try_portable(&name, &p_c).unwrap();
    for (idx, &(expected_status, expected_raw)) in ALL_STATUSES.iter().enumerate() {
        if (expected_status as u8) != expected_raw {
            failures.push(format!(
                "discriminant mismatch for {expected_status:?}: got {}, expected {expected_raw}",
                expected_status as u8
            ));
        }
        match p_ref.invoke(int_packet(idx as i64)).await {
            Err(PortableServiceError::Provider(failure)) if failure.status == Some(expected_status) => {}
            other => failures.push(format!(
                "status roundtrip idx={idx} got {other:?}, expected {expected_status:?}"
            )),
        }
    }
    publication.remove().unwrap();

    assert!(
        failures.is_empty(),
        "MultiLaneFingerprint / PortableFailureStatus table failed:\n{}",
        failures.join("\n")
    );
}

async fn pending_invocation_slot_guard_decrements_on_poll_panic_so_dispose_settles() {
    let root = Context::new();
    let provider_ctx_slot = Arc::new(Mutex::new(None));
    struct ProviderPlugin(Arc<Mutex<Option<Context>>>);
    impl Plugin for ProviderPlugin {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
            *self.0.lock() = Some(ctx);
            Ok(())
        }
    }
    let provider_handle = root
        .spawn(PreparedPlugin::from_input(
            ProviderPlugin(provider_ctx_slot.clone()),
            (),
        ))
        .await
        .unwrap();
    let provider_ctx = provider_ctx_slot.lock().take().unwrap();
    let provider_cap = capture_foreign_context(&provider_ctx).unwrap();
    provider_cap
        .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
        .unwrap();

    let caller_cap = capture_foreign_context(&root).unwrap();
    caller_cap
        .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
        .unwrap();

    let svc_name = ServiceName::new("c1.panic.pending_guard");
    let p_c = portable_contract("panic-guard", 0x91);
    let _pub = provider_cap
        .provide_multi_lane(
            svc_name.clone(),
            MultiLanePayload::new().with_portable(
                p_c.clone(),
                WireCodecMask::from_bits(0x01),
                None,
                portable_endpoint(|_req: ValuePacket| async move {
                    tokio::task::yield_now().await;
                    panic!("provider callback panic after pending poll");
                }),
            ),
        )
        .unwrap();

    let p_ref = caller_cap.try_portable(&svc_name, &p_c).unwrap();
    let err = p_ref
        .invoke(int_packet(7))
        .await
        .expect_err("panicking provider must surface ProviderPanicked");
    assert!(matches!(
        err,
        PortableServiceError::ProviderPanicked { ref diagnostic }
            if diagnostic.contains("provider callback panic after pending poll")
    ));

    // If `PendingInvocationSlotGuard` failed to decrement the in-flight slot counter
    // during unwind, `provider_handle.dispose()` would deadlock waiting for drain.
    provider_handle.dispose().await.unwrap();
    assert_eq!(provider_handle.state(), FiberState::Disposed);
}
}
