//! Mixed-lane waterfall transcoder error/panic containment and lane fallback table.

use super::{
    Context, DispatchError, Event, Infallible, ListenerOptions, OpaqueWirePayload, Routing,
    WireCodecMask, WireTranscoder, around, cordis_test, decode_u32_payload, encode_u32_payload,
    harness,
};
use std::io;
use std::sync::Arc;

cordis_test! {
    async fn mixed_waterfall_transcoder_error_panic_and_lane_fallback_table_holds() {
        struct TranscodeProbeEvent;
        impl Event for TranscodeProbeEvent {
            const NAME: &'static str = "roles/transcode-probe";
            type Args = u32;
            type Output = u32;
        }

        // 1. Pure-native fast-path through `waterfall_with_wire_codec` when 0 WireOnly hooks exist.
        let pure_ctx = Context::new();
        let _native_around = pure_ctx
            .on::<TranscodeProbeEvent, _>(around::<TranscodeProbeEvent, _>(
                |_, v: u32, next: cordis_core::event::Next<TranscodeProbeEvent>| async move {
                    Ok::<_, DispatchError>(next.call(v + 3).await? + 10)
                },
            ))
            .unwrap();
        let pure_tc = WireTranscoder::<u32, u32>::new(
            |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
            |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
            |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
            |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
        );
        let pure_out = pure_ctx
            .waterfall_with_wire_codec::<TranscodeProbeEvent, _, _, Infallible>(
                Routing::Unscoped,
                4,
                pure_tc,
                |x| async move { Ok(x * 2) },
            )
            .await
            .unwrap();
        assert_eq!(pure_out, 24);

        // 2. WireOnly -> WireOnly direct return + WireOnly -> Dual native fallback when codec differs.
        let fallback_ctx = Context::new();
        let _w_head = fallback_ctx
            .on_wire_with(
                TranscodeProbeEvent::NAME,
                WireCodecMask::from_bits(0b0011),
                around::<cordis_core::event::WireEvent, _>(
                    |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                        let v = decode_u32_payload(&p);
                        // Switch carrier to codec 0x02 before hitting second WireOnly and Dual(0x01-only).
                        next.call(encode_u32_payload(0x02, v + 1)).await
                    },
                ),
                ListenerOptions::default(),
            )
            .unwrap();
        let _w_second = fallback_ctx
            .on_wire_with(
                TranscodeProbeEvent::NAME,
                WireCodecMask::from_bits(0b0011),
                around::<cordis_core::event::WireEvent, _>(
                    |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                        next.call(p).await
                    },
                ),
                ListenerOptions::default(),
            )
            .unwrap();
        let _dual_narrow = fallback_ctx
            .on_dual_with::<TranscodeProbeEvent, _, _>(
                cordis_core::event::mapper_sync::<TranscodeProbeEvent, _>(|_, v: u32| {
                    Ok::<_, Infallible>(v * 3)
                }),
                cordis_core::event::mapper_sync::<cordis_core::event::WireEvent, _>(|_, p: OpaqueWirePayload| {
                    Ok::<_, Infallible>(p)
                }),
                WireCodecMask::from_bits(0b0001),
                ListenerOptions::default(),
            )
            .unwrap();
        let fb_tc = WireTranscoder::<u32, u32>::new(
            |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
            |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
            |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
            |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
        );
        let fb_out = fallback_ctx
            .waterfall_with_wire_codec::<TranscodeProbeEvent, _, _, Infallible>(
                Routing::Unscoped,
                5,
                fb_tc,
                |x| async move { Ok(x + 1) },
            )
            .await
            .unwrap();
        assert_eq!(fb_out, 19);

        // 3. Transcoder boundary table: encode_args, decode_args, encode_output, decode_output (Err & panic).
        for mode in 0..8u8 {
            let ctx = Context::new();
            let _w = ctx
                .on_wire_with(
                    TranscodeProbeEvent::NAME,
                    WireCodecMask::from_bits(0x01),
                    around::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                            next.call(p).await
                        },
                    ),
                    ListenerOptions::default(),
                )
                .unwrap();
            let _n = ctx
                .on::<TranscodeProbeEvent, _>(around::<TranscodeProbeEvent, _>(
                    |_, v: u32, next: cordis_core::event::Next<TranscodeProbeEvent>| async move {
                        next.call(v + 1).await
                    },
                ))
                .unwrap();

            let tc = WireTranscoder::<u32, u32>::new(
                move |v: &u32| match mode {
                    0 => Err(io::Error::other("enc-args-err")),
                    1 => panic!("enc-args-panic"),
                    _ => Ok(encode_u32_payload(0x01, *v)),
                },
                move |p| match mode {
                    2 => Err(io::Error::other("dec-args-err")),
                    3 => panic!("dec-args-panic"),
                    _ => Ok(decode_u32_payload(&p)),
                },
                move |v: &u32| match mode {
                    4 => Err(io::Error::other("enc-out-err")),
                    5 => panic!("enc-out-panic"),
                    _ => Ok(encode_u32_payload(0x01, *v)),
                },
                move |p| match mode {
                    6 => Err(io::Error::other("dec-out-err")),
                    7 => panic!("dec-out-panic"),
                    _ => Ok(decode_u32_payload(&p)),
                },
            );

            let err = ctx
                .waterfall_with_wire_codec::<TranscodeProbeEvent, _, _, Infallible>(
                    Routing::Unscoped,
                    1,
                    tc,
                    |x| async move { Ok(x) },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, DispatchError::Invocation(_)),
                "mode {mode} expected DispatchError::Invocation, got {err:?}"
            );
        }

        // 4. Wire-to-wire unsupported downstream codec + once hook removed during convert admission.
        {
            let mismatch_ctx = Context::new();
            let _head = mismatch_ctx
                .on_wire_with(
                    TranscodeProbeEvent::NAME,
                    WireCodecMask::from_bits(0b0011),
                    around::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                            let v = decode_u32_payload(&p);
                            next.call(encode_u32_payload(0x02, v)).await
                        },
                    ),
                    ListenerOptions::default(),
                )
                .unwrap();
            let _narrow_wire = mismatch_ctx
                .on_wire_with(
                    TranscodeProbeEvent::NAME,
                    WireCodecMask::from_bits(0b0001),
                    around::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload, next: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                            next.call(p).await
                        },
                    ),
                    ListenerOptions::default(),
                )
                .unwrap();
            let tc = WireTranscoder::<u32, u32>::new(
                |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
                |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
                |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
                |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
            );
            let err = mismatch_ctx
                .waterfall_with_wire_codec::<TranscodeProbeEvent, _, _, Infallible>(
                    Routing::Unscoped,
                    3,
                    tc,
                    |x| async move { Ok(x) },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, DispatchError::WireCodecUnsupported { .. }));

            let skip_ctx = Context::new();
            let once_slot: Arc<parking_lot::Mutex<Option<cordis_core::event::ListenerRegistration>>> =
                Arc::new(parking_lot::Mutex::new(None));
            let w_once = skip_ctx
                .on_wire_with(
                    TranscodeProbeEvent::NAME,
                    WireCodecMask::from_bits(0x01),
                    around::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload, _: cordis_core::event::Next<cordis_core::event::WireEvent>| async move {
                            if !p.bytes.as_slice().is_empty() {
                                panic!("unclaimed once hook must be skipped");
                            }
                            Ok::<_, Infallible>(p)
                        },
                    ),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            *once_slot.lock() = Some(w_once);
            let once_take = Arc::clone(&once_slot);
            let skip_tc = WireTranscoder::<u32, u32>::new(
                move |v: &u32| {
                    if let Some(reg) = once_take.lock().take() {
                        assert!(reg.remove());
                    }
                    Ok::<_, Infallible>(encode_u32_payload(0x01, *v))
                },
                |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
                |v: &u32| Ok::<_, Infallible>(encode_u32_payload(0x01, *v)),
                |p| Ok::<_, Infallible>(decode_u32_payload(&p)),
            );
            let skipped_out = skip_ctx
                .waterfall_with_wire_codec::<TranscodeProbeEvent, _, _, Infallible>(
                    Routing::Unscoped,
                    11,
                    skip_tc,
                    |x| async move { Ok(x + 4) },
                )
                .await
                .unwrap();
            assert_eq!(skipped_out, 15);
        }
    }
}
