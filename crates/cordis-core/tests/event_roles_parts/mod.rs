//! Four-section mixed-lane clone-accounting, dynamic live-tail wire codec mask,
//! and serialized portable waterfall reentrancy verification.

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

use cordis_core::Context;
use cordis_core::event::{
    DispatchError, Event, ListenerOptions, OpaqueWirePayload, QueryOutcome, Routing, WireBytes,
    WireCodecId, WireCodecMask, WireTranscoder, around, observer_sync, responder_sync,
};
use harness::cordis_test;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// 1. Runner & Rig
struct CloneTrackedArgs {
    value: u32,
    clones: Arc<AtomicUsize>,
}

impl Clone for CloneTrackedArgs {
    fn clone(&self) -> Self {
        self.clones.fetch_add(1, Ordering::SeqCst);
        Self {
            value: self.value,
            clones: Arc::clone(&self.clones),
        }
    }
}

struct CloneAccountingEvent;
impl Event for CloneAccountingEvent {
    const NAME: &'static str = "roles/clone-accounting";
    type Args = CloneTrackedArgs;
    type Output = u32;
}

#[derive(Clone, Copy)]
enum LaneStep {
    Native,
    Dual,
    Wire,
}

struct MixedLaneCloneCountCase {
    label: &'static str,
    pipeline: &'static [LaneStep],
    expected_clones: usize,
    expected_encodes: usize,
    expected_native_sum: usize,
    expected_wire_hits: usize,
}

fn codec_id(bit: u8) -> WireCodecId {
    WireCodecId::from_bit(bit).expect("single-bit codec")
}

fn encode_u32_payload(bit: u8, v: u32) -> OpaqueWirePayload {
    OpaqueWirePayload {
        codec: codec_id(bit),
        bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
        origin_tag: None,
    }
}

fn decode_u32_payload(p: &OpaqueWirePayload) -> u32 {
    let arr: [u8; 4] = p.bytes.as_slice().try_into().expect("4-byte u32");
    u32::from_le_bytes(arr)
}

fn assert_all_ok(suite: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{suite} failed ({} case(s)):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// 2. Positive & Single-Field Perturbation Table
const EMIT_CLONE_CASES: &[MixedLaneCloneCountCase] = &[
    MixedLaneCloneCountCase {
        label: "pure_native_moves_into_final_listener_with_n_minus_1_clones",
        pipeline: &[LaneStep::Native, LaneStep::Dual, LaneStep::Native],
        expected_clones: 2,
        expected_encodes: 0,
        expected_native_sum: 21,
        expected_wire_hits: 0,
    },
    MixedLaneCloneCountCase {
        label: "trailing_wire_only_pre_encodes_and_moves_into_last_native_with_single_clone",
        pipeline: &[LaneStep::Native, LaneStep::Dual, LaneStep::Wire],
        expected_clones: 1,
        expected_encodes: 1,
        expected_native_sum: 14,
        expected_wire_hits: 1,
    },
    MixedLaneCloneCountCase {
        label: "leading_wire_only_followed_by_two_native_clones_only_once",
        pipeline: &[LaneStep::Wire, LaneStep::Native, LaneStep::Native],
        expected_clones: 1,
        expected_encodes: 1,
        expected_native_sum: 14,
        expected_wire_hits: 1,
    },
    MixedLaneCloneCountCase {
        label: "pure_wire_only_performs_zero_native_clones_and_single_encode",
        pipeline: &[LaneStep::Wire, LaneStep::Wire],
        expected_clones: 0,
        expected_encodes: 1,
        expected_native_sum: 0,
        expected_wire_hits: 2,
    },
];

cordis_test! {
    async fn mixed_lane_emit_and_query_clone_accounting_table_holds() {
        let mut failures = Vec::new();

        for case in EMIT_CLONE_CASES {
            let ctx = Context::new();
            let native_sum = Arc::new(AtomicUsize::new(0));
            let wire_hits = Arc::new(AtomicUsize::new(0));
            let mut regs = Vec::new();

            for step in case.pipeline {
                match step {
                    LaneStep::Native => {
                        let ns = Arc::clone(&native_sum);
                        regs.push(
                            ctx.on::<CloneAccountingEvent, _>(observer_sync(
                                move |_, args: CloneTrackedArgs| {
                                    ns.fetch_add(args.value as usize, Ordering::SeqCst);
                                    Ok::<_, Infallible>(())
                                },
                            ))
                            .unwrap(),
                        );
                    }
                    LaneStep::Dual => {
                        let ns = Arc::clone(&native_sum);
                        let wh = Arc::clone(&wire_hits);
                        regs.push(
                            ctx.on_dual_with::<CloneAccountingEvent, _, _>(
                                observer_sync(move |_, args: CloneTrackedArgs| {
                                    ns.fetch_add(args.value as usize, Ordering::SeqCst);
                                    Ok::<_, Infallible>(())
                                }),
                                observer_sync(move |_, _: OpaqueWirePayload| {
                                    wh.fetch_add(1, Ordering::SeqCst);
                                    Ok::<_, Infallible>(())
                                }),
                                WireCodecMask::from_bits(0b0001),
                                ListenerOptions::default(),
                            )
                            .unwrap(),
                        );
                    }
                    LaneStep::Wire => {
                        let wh = Arc::clone(&wire_hits);
                        regs.push(
                            ctx.on_wire_with(
                                CloneAccountingEvent::NAME,
                                WireCodecMask::from_bits(0b0001),
                                observer_sync(move |_, p: OpaqueWirePayload| {
                                    assert_eq!(decode_u32_payload(&p), 7);
                                    wh.fetch_add(1, Ordering::SeqCst);
                                    Ok::<_, Infallible>(())
                                }),
                                ListenerOptions::default(),
                            )
                            .unwrap(),
                        );
                    }
                }
            }

            let clones = Arc::new(AtomicUsize::new(0));
            let encodes = Arc::new(AtomicUsize::new(0));
            let enc_cb = Arc::clone(&encodes);
            let input = CloneTrackedArgs {
                value: 7,
                clones: Arc::clone(&clones),
            };

            ctx.emit_with_wire_codec::<CloneAccountingEvent, _, Infallible>(
                Routing::Unscoped,
                input,
                move |args| {
                    enc_cb.fetch_add(1, Ordering::SeqCst);
                    Ok(encode_u32_payload(0b0001, args.value))
                },
            )
            .await
            .unwrap();

            if clones.load(Ordering::SeqCst) != case.expected_clones {
                failures.push(format!(
                    "[{}] clones={}, expected={}",
                    case.label,
                    clones.load(Ordering::SeqCst),
                    case.expected_clones
                ));
            }
            if encodes.load(Ordering::SeqCst) != case.expected_encodes {
                failures.push(format!(
                    "[{}] encodes={}, expected={}",
                    case.label,
                    encodes.load(Ordering::SeqCst),
                    case.expected_encodes
                ));
            }
            if native_sum.load(Ordering::SeqCst) != case.expected_native_sum {
                failures.push(format!(
                    "[{}] native_sum={}, expected={}",
                    case.label,
                    native_sum.load(Ordering::SeqCst),
                    case.expected_native_sum
                ));
            }
            if wire_hits.load(Ordering::SeqCst) != case.expected_wire_hits {
                failures.push(format!(
                    "[{}] wire_hits={}, expected={}",
                    case.label,
                    wire_hits.load(Ordering::SeqCst),
                    case.expected_wire_hits
                ));
            }
            drop(regs);
        }

        // Verify exact same non-stolen lazy wire preservation on query_with_wire_codec:
        // [Native miss, Native miss, Wire answer] -> 2 clones (not stolen on 2nd native!) + 1 encode.
        {
            let ctx = Context::new();
            let _r1 = ctx
                .on::<CloneAccountingEvent, _>(responder_sync(|_, _: CloneTrackedArgs| {
                    Ok::<_, Infallible>(None)
                }))
                .unwrap();
            let _r2 = ctx
                .on::<CloneAccountingEvent, _>(responder_sync(|_, _: CloneTrackedArgs| {
                    Ok::<_, Infallible>(None)
                }))
                .unwrap();
            let _r3 = ctx
                .on_wire_with(
                    CloneAccountingEvent::NAME,
                    WireCodecMask::from_bits(0b0001),
                    responder_sync(|_, p: OpaqueWirePayload| {
                        let v = decode_u32_payload(&p);
                        Ok::<_, Infallible>(Some(encode_u32_payload(0b0001, v * 10)))
                    }),
                    ListenerOptions::default(),
                )
                .unwrap();

            let clones = Arc::new(AtomicUsize::new(0));
            let encodes = Arc::new(AtomicUsize::new(0));
            let enc_cb = Arc::clone(&encodes);
            let out = ctx
                .query_with_wire_codec::<CloneAccountingEvent, _, Infallible, _, Infallible>(
                    Routing::Unscoped,
                    CloneTrackedArgs {
                        value: 9,
                        clones: Arc::clone(&clones),
                    },
                    move |args| {
                        enc_cb.fetch_add(1, Ordering::SeqCst);
                        Ok(encode_u32_payload(0b0001, args.value))
                    },
                    |p| Ok(decode_u32_payload(&p)),
                )
                .await
                .unwrap();
            if out != QueryOutcome::Answer(90)
                || clones.load(Ordering::SeqCst) != 2
                || encodes.load(Ordering::SeqCst) != 1
            {
                failures.push(format!(
                    "[query_trailing_wire] out={out:?}, clones={}, encodes={}",
                    clones.load(Ordering::SeqCst),
                    encodes.load(Ordering::SeqCst)
                ));
            }
        }

        assert_all_ok("MIXED_LANE_CLONE_CASES", failures);
    }
}

// 3. Boundary & Fail-Closed Live-Tail Wire Mask Table
struct WaterfallTailMaskCase {
    label: &'static str,
    remove_narrow_tail_mid_flight: bool,
    expect_ok: Option<u32>,
}

const WATERFALL_TAIL_MASK_CASES: &[WaterfallTailMaskCase] = &[
    WaterfallTailMaskCase {
        label: "active_narrow_tail_rejects_unsupported_transcoder_codec",
        remove_narrow_tail_mid_flight: false,
        expect_ok: None,
    },
    WaterfallTailMaskCase {
        label: "mid_flight_removal_of_narrow_tail_widens_live_mask_and_succeeds",
        remove_narrow_tail_mid_flight: true,
        expect_ok: Some(18),
    },
];

cordis_test! {
    async fn mixed_waterfall_recomputes_live_wire_tail_codec_mask_dynamically() {
        struct MixedWfEvent;
        impl Event for MixedWfEvent {
            const NAME: &'static str = "roles/mixed-wf-live-mask";
            type Args = u32;
            type Output = u32;
        }

        let mut failures = Vec::new();
        for case in WATERFALL_TAIL_MASK_CASES {
            let ctx = Context::new();
            let narrow_slot: Arc<
                parking_lot::Mutex<Option<cordis_core::event::ListenerRegistration>>,
            > = Arc::new(parking_lot::Mutex::new(None));
            let narrow_for_head = Arc::clone(&narrow_slot);
            let remove_mid = case.remove_narrow_tail_mid_flight;

            // Hook 1 (Native Around): optionally removes Hook 3 before invoking downstream.
            let _h1 = ctx
                .on::<MixedWfEvent, _>(around::<MixedWfEvent, _>(
                    move |_, v: u32, next: cordis_core::event::Next<MixedWfEvent>| {
                        let narrow_for_head = Arc::clone(&narrow_for_head);
                        async move {
                            if remove_mid
                                && let Some(reg) = narrow_for_head.lock().take()
                            {
                                assert!(reg.remove());
                            }
                            next.call(v + 1).await
                        }
                    },
                ))
                .unwrap();

            // Hook 2 (WireOnly Around): supports 0b0011 (both 0x01 and 0x02).
            let _h2 = ctx
                .on_wire_with(
                    MixedWfEvent::NAME,
                    WireCodecMask::from_bits(0b0011),
                    around::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                            let v = decode_u32_payload(&p);
                            next.call(encode_u32_payload(p.codec.as_u8(), v * 2)).await
                        },
                    ),
                    ListenerOptions::default(),
                )
                .unwrap();

            // Hook 3 (WireOnly Around): supports ONLY 0b0010 (0x02).
            let h3 = ctx
                .on_wire_with(
                    MixedWfEvent::NAME,
                    WireCodecMask::from_bits(0b0010),
                    around::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                            next.call(p).await
                        },
                    ),
                    ListenerOptions::default(),
                )
                .unwrap();
            *narrow_slot.lock() = Some(h3);

            // Transcoder emits codec 0b0001 (supported by h2, unsupported by h3).
            let transcoder = WireTranscoder::<u32, u32>::new(
                |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0b0001, *v)),
                |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
                |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0b0001, *v)),
                |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
            );

            let res = ctx
                .waterfall_with_wire_codec::<MixedWfEvent, _, _, Infallible>(
                    Routing::Unscoped,
                    7,
                    transcoder,
                    |x| async move { Ok(x + 2) },
                )
                .await;

            match (res, case.expect_ok) {
                (Ok(val), Some(exp)) if val == exp => {}
                (
                    Err(DispatchError::WireCodecUnsupported {
                        incoming_codec,
                        bucket_codec_mask,
                    }),
                    None,
                ) if incoming_codec == codec_id(0b0001)
                    && bucket_codec_mask == WireCodecMask::from_bits(0b0010) => {}
                (actual, exp) => {
                    failures.push(format!(
                        "[{}] got {actual:?}, expected {exp:?}",
                        case.label
                    ));
                }
            }
                    drop(narrow_slot.lock().take());
        }

        assert_all_ok("WATERFALL_TAIL_MASK_CASES", failures);
    }
}

// 4. Serialized Portable Execution-Domain Waterfall Reentrancy Guard
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
cordis_test! {
    async fn serialized_portable_domain_waterfall_self_reentry_fails_closed_with_correlation() {
        use cordis_core::__internal::{
            ForeignContextCapability, PortableExecutionDomain, capture_foreign_context,
        };
        use cordis_core::event::{
            PortableAroundFailure, PortableEventContract, PortableNext, PortableNextError,
        };
        use cordis_core::service::{PortableContract, PortableValueNode, ValuePacket};
        use cordis_core::{Plugin, PreparedPlugin};

        struct SerializedDomainPlugin(Arc<parking_lot::Mutex<Option<ForeignContextCapability>>>);
        impl Plugin for SerializedDomainPlugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;
            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }
            async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
                let cap = capture_foreign_context(&ctx).unwrap();
                cap.bind_portable_execution_domain(PortableExecutionDomain::serialized())
                    .unwrap();
                *self.0.lock() = Some(cap);
                Ok(())
            }
        }

        let root = Context::new();
        let caller_cap = capture_foreign_context(&root).unwrap();
        caller_cap
            .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
            .unwrap();

        let slot = Arc::new(parking_lot::Mutex::new(None));
        let handle = root
            .spawn(PreparedPlugin::from_input(
                SerializedDomainPlugin(Arc::clone(&slot)),
                (),
            ))
            .await
            .unwrap();
        let ser_cap = slot.lock().clone().expect("serialized capability");
        let ser_gen = ser_cap.enter().unwrap();

        let p_type = PortableContract::new("cordis.test", "ev", "Val", "1.0.0", [0x44; 32]).unwrap();
        let ev_contract =
            PortableEventContract::new("roles/portable-reentry", p_type.clone(), p_type).unwrap();

        let map_next_err = |err: PortableNextError| match err {
            PortableNextError::Invocation(inv) => PortableAroundFailure::Invocation(inv),
            other => PortableAroundFailure::RuntimePanic(other.to_string()),
        };

        let _outer = ser_gen
            .on_portable_around(
                ev_contract.clone(),
                Arc::new(move |pkt: ValuePacket, next: PortableNext| async move {
                    next.call(pkt).await.map_err(map_next_err)
                }),
                ListenerOptions::default(),
            )
            .unwrap();

        let inner_runs = Arc::new(AtomicUsize::new(0));
        let inner_runs_cb = Arc::clone(&inner_runs);
        let inner = ser_gen
            .on_portable_around(
                ev_contract.clone(),
                Arc::new(move |pkt: ValuePacket, next: PortableNext| {
                    let inner_runs_cb = Arc::clone(&inner_runs_cb);
                    async move {
                        inner_runs_cb.fetch_add(1, Ordering::SeqCst);
                        next.call(pkt).await.map_err(map_next_err)
                    }
                }),
                ListenerOptions::default(),
            )
            .unwrap();
        let inner_id = inner.correlation_id();

        let tail_runs = Arc::new(AtomicUsize::new(0));
        let tail_runs_cb = Arc::clone(&tail_runs);
        let outcome = caller_cap
            .enter()
            .unwrap()
            .waterfall_portable(
                ev_contract,
                Routing::Unscoped,
                ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Signed(5)],
                },
                move |pkt| {
                    let tail_runs_cb = Arc::clone(&tail_runs_cb);
                    async move {
                        tail_runs_cb.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, PortableAroundFailure>(pkt)
                    }
                },
            )
            .await
            .unwrap();

        match outcome {
            Err(DispatchError::Invocation(inv)) => {
                assert_eq!(inv.registration_id(), Some(&inner_id));
                assert_eq!(
                    inv.portable_failure().map(|p| p.code.as_str()),
                    Some("execution-domain-reentry-unsupported")
                );
            }
            other => panic!("expected self-reentry Invocation failure, got {other:?}"),
        }
        assert_eq!(inner_runs.load(Ordering::SeqCst), 0);
        assert_eq!(tail_runs.load(Ordering::SeqCst), 0);

        handle.dispose().await.unwrap();
    }
}

mod transcode;
