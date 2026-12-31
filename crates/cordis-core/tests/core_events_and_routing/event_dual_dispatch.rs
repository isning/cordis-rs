//! Forward & invariant tests for C2: per-EventName mixed buckets, WireBytes,
//! 3-way HookLane, dual-dispatch seams, and atomic bucket_wire_codec_mask.


use cordis_core::Context;
use cordis_core::event::{
    DispatchError, Event, ListenerOptions, ListenerRegistrationError, OpaqueWirePayload,
    QueryOutcome, Routing, WireBytes, WireEvent, WireTranscoder, around, mapper_sync,
    observer_sync, responder_sync,
};
use cordis_core::event::{WireCodecId, WireCodecMask};
use event_dual_dispatch_parts::harness;
use std::convert::Infallible;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CalcEvent;
impl Event for CalcEvent {
    const NAME: &'static str = "c2/calc";
    type Args = u32;
    type Output = u32;
}

struct ConflictingCalcEvent;
impl Event for ConflictingCalcEvent {
    const NAME: &'static str = CalcEvent::NAME;
    type Args = String;
    type Output = u32;
}

fn codec_id(bit: u8) -> WireCodecId {
    WireCodecId::from_bit(bit).expect("valid codec bit")
}

fn encode_u32(codec: WireCodecId, value: u32) -> OpaqueWirePayload {
    OpaqueWirePayload {
        codec,
        bytes: WireBytes::Shared(Arc::from(value.to_le_bytes().as_slice())),
        origin_tag: Some(7),
    }
}

fn decode_u32(payload: &OpaqueWirePayload) -> Result<u32, io::Error> {
    let bytes: [u8; 4] = payload
        .bytes
        .as_slice()
        .try_into()
        .map_err(|_| io::Error::other("invalid u32 wire bytes"))?;
    Ok(u32::from_le_bytes(bytes))
}

#[test]
fn wire_bytes_shared_and_owned_maintain_zero_copy_identity() {
    let shared_arc: Arc<[u8]> = Arc::from([10u8, 20, 30, 40].as_slice());
    let shared_ptr = shared_arc.as_ptr();
    let shared = WireBytes::Shared(shared_arc);
    assert_eq!(shared.clone().as_ptr(), shared_ptr);
    assert_eq!(shared.as_ref(), &[10, 20, 30, 40]);

    #[repr(align(16))]
    struct Aligned16([u8; 16]);
    impl AsRef<[u8]> for Aligned16 {
        fn as_ref(&self) -> &[u8] {
            &self.0[..4]
        }
    }
    let aligned = Arc::new(Aligned16([
        10, 20, 30, 40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ]));
    let aligned_ptr = aligned.0.as_ptr();
    let owned = WireBytes::Owned(aligned);
    assert_eq!(owned.clone().as_ptr(), aligned_ptr);
    assert_eq!(owned.as_ptr() as usize % 16, 0);
    assert_eq!(shared, owned);
}

harness::cordis_test! {
async fn native_and_dual_only_bucket_performs_zero_wire_encoding() {
    let ctx = Context::new();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let dual_native_hits = Arc::new(AtomicUsize::new(0));
    let dual_wire_hits = Arc::new(AtomicUsize::new(0));

    let nh = native_hits.clone();
    let _native = ctx
        .on::<CalcEvent, _>(observer_sync(move |_, v: u32| {
            nh.fetch_add(v as usize, Ordering::SeqCst);
            Ok::<_, Infallible>(())
        }))
        .unwrap();

    let dnh = dual_native_hits.clone();
    let dwh = dual_wire_hits.clone();
    let _dual = ctx
        .on_dual_with::<CalcEvent, _, _>(
            observer_sync(move |_, v: u32| {
                dnh.fetch_add(v as usize, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }),
            observer_sync(move |_, _: OpaqueWirePayload| {
                dwh.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }),
            WireCodecMask::from_bits(0b0001),
            ListenerOptions::default(),
        )
        .unwrap();

    let encode_calls = Arc::new(AtomicUsize::new(0));
    let ec = encode_calls.clone();
    ctx.emit_with_wire_codec::<CalcEvent, _, io::Error>(Routing::Unscoped, 5, move |v| {
        ec.fetch_add(1, Ordering::SeqCst);
        Ok(encode_u32(codec_id(0b0001), *v))
    })
    .await
    .unwrap();

    assert_eq!(encode_calls.load(Ordering::SeqCst), 0);
    assert_eq!(native_hits.load(Ordering::SeqCst), 5);
    assert_eq!(dual_native_hits.load(Ordering::SeqCst), 5);
    assert_eq!(dual_wire_hits.load(Ordering::SeqCst), 0);

    // Wire-originated emit invokes Dual::wire and skips NativeOnly.
    ctx.emit_wire(
        CalcEvent::NAME,
        Routing::Unscoped,
        encode_u32(codec_id(0b0001), 7),
    )
    .await
    .unwrap();
    assert_eq!(native_hits.load(Ordering::SeqCst), 5);
    assert_eq!(dual_wire_hits.load(Ordering::SeqCst), 1);
}

async fn dual_once_single_fire_and_synchronous_codec_mask_recomputation() {
    let ctx = Context::new();
    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::ALL
    );

    let native_fires = Arc::new(AtomicUsize::new(0));
    let wire_fires = Arc::new(AtomicUsize::new(0));
    let nf = native_fires.clone();
    let wf = wire_fires.clone();

    let reg = ctx
        .on_dual_with::<CalcEvent, _, _>(
            observer_sync(move |_, _: u32| {
                nf.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }),
            observer_sync(move |_, _: OpaqueWirePayload| {
                wf.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }),
            WireCodecMask::from_bits(0b0010),
            ListenerOptions::default().once(),
        )
        .unwrap();

    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::from_bits(0b0010)
    );

    // First emit consumes the single-entry Dual once listener via Native lane.
    ctx.emit::<CalcEvent>(Routing::Unscoped, 1).await.unwrap();
    assert_eq!(native_fires.load(Ordering::SeqCst), 1);
    assert_eq!(wire_fires.load(Ordering::SeqCst), 0);
    // Mask must be synchronously recomputed back to WireCodecMask::ALL immediately upon once claim.
    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::ALL
    );
    // Registration was already consumed.
    assert!(!reg.remove());

    // Subsequent wire emit must NOT fire the already-consumed Dual entry.
    ctx.emit_wire(
        CalcEvent::NAME,
        Routing::Unscoped,
        encode_u32(codec_id(0b0010), 1),
    )
    .await
    .unwrap();
    assert_eq!(native_fires.load(Ordering::SeqCst), 1);
    assert_eq!(wire_fires.load(Ordering::SeqCst), 0);
}

async fn atomic_preflight_bucket_wire_codec_mask_validation_and_updates() {
    let ctx = Context::new();
    assert_eq!(
        ctx.event_wire_codec_mask(CalcEvent::NAME, &Routing::Unscoped),
        WireCodecMask::ALL
    );

    let wire_hits = Arc::new(AtomicUsize::new(0));
    let wh = wire_hits.clone();
    let wire_reg = ctx
        .on_wire_with(
            CalcEvent::NAME,
            WireCodecMask::from_bits(0b0011),
            observer_sync(move |_, _: OpaqueWirePayload| {
                wh.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }),
            ListenerOptions::default(),
        )
        .unwrap();
    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::from_bits(0b0011)
    );

    let dual_reg = ctx
        .on_dual_with::<CalcEvent, _, _>(
            observer_sync(|_, _: u32| Ok::<_, Infallible>(())),
            observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
            WireCodecMask::from_bits(0b0101),
            ListenerOptions::default(),
        )
        .unwrap();
    // Bitwise-AND of WireCodecMask::from_bits(0b0011) and WireCodecMask::from_bits(0b0101) == WireCodecMask::from_bits(0b0001).
    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::from_bits(0b0001)
    );

    // Unsupported codec bit WireCodecMask::from_bits(0b0010) is rejected atomically in preflight() without invoking hooks.
    let err = ctx
        .emit_wire(
            CalcEvent::NAME,
            Routing::Unscoped,
            encode_u32(codec_id(0b0010), 99),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        DispatchError::WireCodecUnsupported {
            incoming_codec,
            bucket_codec_mask,
        } if incoming_codec == codec_id(0b0010)
            && bucket_codec_mask == WireCodecMask::from_bits(0b0001)
    ));
    assert_eq!(wire_hits.load(Ordering::SeqCst), 0);

    // Supported codec bit WireCodecMask::from_bits(0b0001) succeeds.
    ctx.emit_wire(
        CalcEvent::NAME,
        Routing::Unscoped,
        encode_u32(codec_id(0b0001), 99),
    )
    .await
    .unwrap();
    assert_eq!(wire_hits.load(Ordering::SeqCst), 1);

    // Removing the Dual listener immediately widens the bucket mask back to WireCodecMask::from_bits(0b0011).
    assert!(dual_reg.remove());
    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::from_bits(0b0011)
    );
    ctx.emit_wire(
        CalcEvent::NAME,
        Routing::Unscoped,
        encode_u32(codec_id(0b0010), 100),
    )
    .await
    .unwrap();
    assert_eq!(wire_hits.load(Ordering::SeqCst), 2);

    assert!(wire_reg.remove());
    assert_eq!(
        ctx.wire_codec_mask::<CalcEvent>(&Routing::Unscoped),
        WireCodecMask::ALL
    );
}

async fn mixed_lane_query_with_wire_codec_encodes_and_decodes_lazily() {
    let ctx = Context::new();

    // First: Dual responder misses on input 10, answers on input 20.
    let _dual = ctx
        .on_dual_with::<CalcEvent, _, _>(
            responder_sync(|_, v: u32| Ok::<_, Infallible>((v == 20).then_some(v * 2))),
            responder_sync::<WireEvent, _>(|_, p: OpaqueWirePayload| {
                let v = decode_u32(&p)?;
                Ok::<_, io::Error>((v == 20).then(|| encode_u32(p.codec, v * 2)))
            }),
            WireCodecMask::from_bits(0b0001),
            ListenerOptions::default(),
        )
        .unwrap();

    // Second: WireOnly responder answers input 10 -> 100.
    let _wire = ctx
        .on_wire_with(
            CalcEvent::NAME,
            WireCodecMask::from_bits(0b0001),
            responder_sync::<WireEvent, _>(|_, p: OpaqueWirePayload| {
                let v = decode_u32(&p)?;
                Ok::<_, io::Error>((v == 10).then(|| encode_u32(p.codec, v * 10)))
            }),
            ListenerOptions::default(),
        )
        .unwrap();

    // Case 1: Dual answers natively -> 0 encoding, 0 decoding.
    let enc_calls = Arc::new(AtomicUsize::new(0));
    let dec_calls = Arc::new(AtomicUsize::new(0));
    let ec = enc_calls.clone();
    let dc = dec_calls.clone();
    let ans = ctx
        .query_with_wire_codec::<CalcEvent, _, io::Error, _, io::Error>(
            Routing::Unscoped,
            20,
            move |v| {
                ec.fetch_add(1, Ordering::SeqCst);
                Ok(encode_u32(codec_id(0b0001), *v))
            },
            move |p| {
                dc.fetch_add(1, Ordering::SeqCst);
                decode_u32(&p)
            },
        )
        .await
        .unwrap();
    assert_eq!(ans, QueryOutcome::Answer(40));
    assert_eq!(enc_calls.load(Ordering::SeqCst), 0);
    assert_eq!(dec_calls.load(Ordering::SeqCst), 0);

    // Case 2: Dual misses, WireOnly answers -> 1 encode, 1 decode.
    let ec = enc_calls.clone();
    let dc = dec_calls.clone();
    let ans = ctx
        .query_with_wire_codec::<CalcEvent, _, io::Error, _, io::Error>(
            Routing::Unscoped,
            10,
            move |v| {
                ec.fetch_add(1, Ordering::SeqCst);
                Ok(encode_u32(codec_id(0b0001), *v))
            },
            move |p| {
                dc.fetch_add(1, Ordering::SeqCst);
                decode_u32(&p)
            },
        )
        .await
        .unwrap();
    assert_eq!(ans, QueryOutcome::Answer(100));
    assert_eq!(enc_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dec_calls.load(Ordering::SeqCst), 1);
}

async fn mixed_lane_waterfall_with_wire_codec_transcodes_only_at_lane_boundaries() {
    let ctx = Context::new();
    let dual_native_runs = Arc::new(AtomicUsize::new(0));
    let dual_wire_runs = Arc::new(AtomicUsize::new(0));

    // Hook 1: NativeOnly Around: args + 1 on entry, output + 100 on return.
    let _h1 = ctx
        .on::<CalcEvent, _>(around::<CalcEvent, _>(
            |_, args: u32, next: cordis_core::event::Next<CalcEvent>| async move {
                let out = next.call(args + 1).await?;
                Ok::<_, DispatchError>(out + 100)
            },
        ))
        .unwrap();

    // Hook 2: Dual Mapper (follows NativeOnly -> runs in Native lane with 0 transcoding): args * 2.
    let dnr = dual_native_runs.clone();
    let dwr = dual_wire_runs.clone();
    let _h2 = ctx
        .on_dual_with::<CalcEvent, _, _>(
            mapper_sync::<CalcEvent, _>(move |_, args: u32| {
                dnr.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(args * 2)
            }),
            mapper_sync::<WireEvent, _>(move |_, p: OpaqueWirePayload| {
                dwr.fetch_add(1, Ordering::SeqCst);
                let v = decode_u32(&p)?;
                Ok::<_, io::Error>(encode_u32(p.codec, v * 2))
            }),
            WireCodecMask::from_bits(0b0001),
            ListenerOptions::default(),
        )
        .unwrap();

    // Hook 3: WireOnly Around (Native -> Wire transition = 1 encode_args; return = 1 encode_output):
    // args + 3 on entry, output + 200 on return.
    let _h3 = ctx
        .on_wire_with(
            CalcEvent::NAME,
            WireCodecMask::from_bits(0b0001),
            around::<WireEvent, _>(
                |_, p: OpaqueWirePayload, next: cordis_core::event::Next<WireEvent>| async move {
                    let v = decode_u32(&p).map_err(|e| io::Error::other(e.to_string()))?;
                    let out = next
                        .call(encode_u32(p.codec, v + 3))
                        .await
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    let ov = decode_u32(&out)?;
                    Ok::<_, io::Error>(encode_u32(out.codec, ov + 200))
                },
            ),
            ListenerOptions::default(),
        )
        .unwrap();

    // Hook 4: Dual Mapper (follows WireOnly -> stays in Wire lane with 0 transcoding!): args + 4.
    let dnr2 = dual_native_runs.clone();
    let dwr2 = dual_wire_runs.clone();
    let _h4 = ctx
        .on_dual_with::<CalcEvent, _, _>(
            mapper_sync::<CalcEvent, _>(move |_, args: u32| {
                dnr2.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(args + 4)
            }),
            mapper_sync::<WireEvent, _>(move |_, p: OpaqueWirePayload| {
                dwr2.fetch_add(1, Ordering::SeqCst);
                let v = decode_u32(&p)?;
                Ok::<_, io::Error>(encode_u32(p.codec, v + 4))
            }),
            WireCodecMask::from_bits(0b0001),
            ListenerOptions::default(),
        )
        .unwrap();

    // Hook 5: NativeOnly Mapper (Wire -> Native transition = 1 decode_args): args * 10.
    let _h5 = ctx
        .on::<CalcEvent, _>(mapper_sync::<CalcEvent, _>(|_, args: u32| {
            Ok::<_, Infallible>(args * 10)
        }))
        .unwrap();

    let encode_args_n = Arc::new(AtomicUsize::new(0));
    let decode_args_n = Arc::new(AtomicUsize::new(0));
    let encode_out_n = Arc::new(AtomicUsize::new(0));
    let decode_out_n = Arc::new(AtomicUsize::new(0));

    let ea = encode_args_n.clone();
    let da = decode_args_n.clone();
    let eo = encode_out_n.clone();
    let do_ = decode_out_n.clone();
    let transcoder = WireTranscoder::new(
        move |v: &u32| {
            ea.fetch_add(1, Ordering::SeqCst);
            Ok::<_, io::Error>(encode_u32(codec_id(0b0001), *v))
        },
        move |p: OpaqueWirePayload| {
            da.fetch_add(1, Ordering::SeqCst);
            decode_u32(&p)
        },
        move |v: &u32| {
            eo.fetch_add(1, Ordering::SeqCst);
            Ok::<_, io::Error>(encode_u32(codec_id(0b0001), *v))
        },
        move |p: OpaqueWirePayload| {
            do_.fetch_add(1, Ordering::SeqCst);
            decode_u32(&p)
        },
    );

    // Input 2:
    // h1 (Native): 2 + 1 = 3
    // h2 (Dual->Native): 3 * 2 = 6
    // h3 (WireOnly): 6 + 3 = 9
    // h4 (Dual->Wire): 9 + 4 = 13
    // h5 (NativeOnly): 13 * 10 = 130
    // tail (Native): 130 + 5 = 135
    // h3 return (WireOnly): 135 + 200 = 335
    // h1 return (NativeOnly): 335 + 100 = 435
    let output = ctx
        .waterfall_with_wire_codec::<CalcEvent, _, _, Infallible>(
            Routing::Unscoped,
            2,
            transcoder,
            |args| async move { Ok(args + 5) },
        )
        .await
        .unwrap();

    assert_eq!(output, 435);
    assert_eq!(dual_native_runs.load(Ordering::SeqCst), 1);
    assert_eq!(dual_wire_runs.load(Ordering::SeqCst), 1);
    assert_eq!(encode_args_n.load(Ordering::SeqCst), 1);
    assert_eq!(decode_args_n.load(Ordering::SeqCst), 1);
    assert_eq!(encode_out_n.load(Ordering::SeqCst), 1);
    assert_eq!(decode_out_n.load(Ordering::SeqCst), 1);
}
}

#[test]
fn wire_coexists_with_native_while_conflicting_native_types_still_fail() {
    let ctx = Context::new();
    let _wire = ctx
        .on_wire_with(
            CalcEvent::NAME,
            WireCodecMask::from_bits(0b0001),
            observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
            ListenerOptions::default(),
        )
        .unwrap();
    let _native = ctx
        .on::<CalcEvent, _>(observer_sync(|_, _: u32| Ok::<_, Infallible>(())))
        .unwrap();

    // Conflicting Native TypeId on the same EventName must still be rejected.
    let conflict =
        ctx.on::<ConflictingCalcEvent, _>(observer_sync(|_, _: String| Ok::<_, Infallible>(())));
    assert!(matches!(
        conflict,
        Err(ListenerRegistrationError::EventContractMismatch {
            ref event
        }) if event == CalcEvent::NAME
    ));
}

#[test]
fn on_dual_with_rejects_mismatched_native_and_wire_roles() {
    let ctx = Context::new();
    let Err(err) = ctx.on_dual_with::<CalcEvent, _, _>(
        observer_sync(|_, _: u32| Ok::<_, Infallible>(())),
        responder_sync(|_, p: OpaqueWirePayload| Ok::<_, Infallible>(Some(p))),
        WireCodecMask::from_bits(0b0001),
        ListenerOptions::default(),
    ) else {
        panic!("mismatched dual roles must be rejected");
    };
    assert!(matches!(
        err,
        ListenerRegistrationError::DualRoleMismatch { .. }
    ));
}

#[path = "../event_dual_dispatch_parts/mod.rs"]
mod event_dual_dispatch_parts;
