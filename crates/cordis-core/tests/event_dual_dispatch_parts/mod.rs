//! Contract-mismatch, ErrorKind mapping, and mixed-lane dispatch boundary tables.

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

use super::{
    CalcEvent, ConflictingCalcEvent, Context, DispatchError, Event, Infallible, ListenerOptions,
    OpaqueWirePayload, QueryOutcome, Routing, WireCodecMask, codec_id, decode_u32, encode_u32,
    mapper_sync, observer_sync, responder_sync,
};
use cordis_core::event::{
    DispatchErrorKind, EventOperation, ListenerRegistration, ListenerRegistrationErrorKind,
    ListenerRole,
};
use std::io;
use std::sync::Arc;

harness::cordis_test! {
    async fn unified_event_contract_mismatch_and_error_kind_tables_hold() {
        struct DispatchConflictCase {
            label: &'static str,
            mode: u8,
        }

        const CASES: &[DispatchConflictCase] = &[
            DispatchConflictCase {
                label: "emit_conflict",
                mode: 0,
            },
            DispatchConflictCase {
                label: "query_conflict",
                mode: 1,
            },
            DispatchConflictCase {
                label: "waterfall_conflict",
                mode: 2,
            },
        ];

        let mut failures = Vec::new();
        for case in CASES {
            let ctx = Context::new();
            let _bound = ctx
                .on::<CalcEvent, _>(observer_sync(|_, _: u32| Ok::<_, Infallible>(())))
                .unwrap();

            let err = match case.mode {
                0 => ctx
                    .emit::<ConflictingCalcEvent>(Routing::Unscoped, "bad".to_owned())
                    .await
                    .unwrap_err(),
                1 => ctx
                    .query::<ConflictingCalcEvent>(Routing::Unscoped, "bad".to_owned())
                    .await
                    .unwrap_err(),
                _ => ctx
                    .waterfall::<ConflictingCalcEvent, _, _, Infallible>(
                        Routing::Unscoped,
                        "bad".to_owned(),
                        |_| async { Ok(0u32) },
                    )
                    .await
                    .unwrap_err(),
            };

            if err.kind() != DispatchErrorKind::ContractMismatch {
                failures.push(format!("{}: kind={:?}", case.label, err.kind()));
            }
            if !matches!(
                err,
                DispatchError::EventContractMismatch { ref event } if event == CalcEvent::NAME
            ) {
                failures.push(format!("{}: unexpected error {err:?}", case.label));
            }
        }

        // Verify remaining DispatchError::kind() and ListenerRegistrationError::kind() mappings.
        let foreign_ctx = Context::new();
        let local_ctx = Context::new();
        let foreign_err = local_ctx
            .emit::<CalcEvent>(Routing::Scoped(foreign_ctx.scope()), 1)
            .await
            .unwrap_err();
        if foreign_err.kind() != DispatchErrorKind::ForeignScope {
            failures.push(format!("foreign scope kind={:?}", foreign_err.kind()));
        }

        let _mapper = local_ctx
            .on::<CalcEvent, _>(mapper_sync(|_, v: u32| Ok::<_, Infallible>(v + 1)))
            .unwrap();
        let role_err = local_ctx
            .emit::<CalcEvent>(Routing::Unscoped, 1)
            .await
            .unwrap_err();
        if role_err.kind() != DispatchErrorKind::IncompatibleRole
            || !matches!(
                role_err,
                DispatchError::IncompatibleRole {
                    operation: EventOperation::Emit,
                    role: ListenerRole::Mapper,
                }
            )
        {
            failures.push(format!("incompatible role error={role_err:?}"));
        }

        let Err(dual_err) = local_ctx
            .on_dual_with::<CalcEvent, _, _>(
                observer_sync(|_, _: u32| Ok::<_, Infallible>(())),
                responder_sync(|_, p: OpaqueWirePayload| Ok::<_, Infallible>(Some(p))),
                WireCodecMask::from_bits(0b0001),
                ListenerOptions::default(),
            )
        else {
            panic!("expected dual role mismatch");
        };
        if dual_err.kind() != ListenerRegistrationErrorKind::RoleMismatch {
            failures.push(format!("dual mismatch kind={:?}", dual_err.kind()));
        }
        let Err(mismatch_reg) = local_ctx
            .on::<ConflictingCalcEvent, _>(observer_sync(|_, _: String| Ok::<_, Infallible>(())))
        else {
            panic!("expected registration contract mismatch");
        };
        if mismatch_reg.kind() != ListenerRegistrationErrorKind::ContractMismatch {
            failures.push(format!("reg mismatch kind={:?}", mismatch_reg.kind()));
        }

        // Remaining DispatchErrorKind & ListenerRegistrationErrorKind arms + mixed emit/query errors.
        let err_ctx = Context::new();
        let child_a = err_ctx.with_child_scope();
        let child_b = err_ctx.with_child_scope();
        let tomb = err_ctx
            .on_wire_with(
                CalcEvent::NAME,
                WireCodecMask::from_bits(0b0001),
                responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                ListenerOptions::default(),
            )
            .unwrap();
        assert!(tomb.remove());
        let _ineligible = child_b
            .on_wire_with(
                CalcEvent::NAME,
                WireCodecMask::from_bits(0b0001),
                responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                ListenerOptions::default(),
            )
            .unwrap();
        let _w_first = err_ctx
            .on_wire_with(
                CalcEvent::NAME,
                WireCodecMask::from_bits(0b0011),
                responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                ListenerOptions::default(),
            )
            .unwrap();
        let _w_narrow = err_ctx
            .on_wire_with(
                CalcEvent::NAME,
                WireCodecMask::from_bits(0b0010),
                responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                ListenerOptions::default(),
            )
            .unwrap();

        let unsupported_q = err_ctx
            .query_with_wire_codec::<CalcEvent, _, io::Error, _, io::Error>(
                Routing::Scoped(child_a.scope()),
                1,
                |v| Ok(encode_u32(codec_id(0b0001), *v)),
                |p| decode_u32(&p),
            )
            .await
            .unwrap_err();
        if unsupported_q.kind() != DispatchErrorKind::WireCodecUnsupported {
            failures.push(format!("unsupported_q kind={:?}", unsupported_q.kind()));
        }

        let miss_q = err_ctx
            .query_with_wire_codec::<CalcEvent, _, io::Error, _, io::Error>(
                Routing::Scoped(child_a.scope()),
                1,
                |v| Ok(encode_u32(codec_id(0b0010), *v)),
                |p| decode_u32(&p),
            )
            .await
            .unwrap();
        if miss_q != QueryOutcome::Miss {
            failures.push(format!("expected Miss, got {miss_q:?}"));
        }

        let enc_err_emit = err_ctx
            .emit_with_wire_codec::<CalcEvent, _, io::Error>(
                Routing::Scoped(child_a.scope()),
                1,
                |_| Err(io::Error::other("enc-boom")),
            )
            .await
            .unwrap_err();
        if enc_err_emit.kind() != DispatchErrorKind::InvocationFailure {
            failures.push(format!("enc_err_emit kind={:?}", enc_err_emit.kind()));
        }

        let par_ctx = Context::new();
        let _p1 = par_ctx
            .on::<CalcEvent, _>(observer_sync(|_, _: u32| {
                Err::<(), _>(io::Error::other("par-boom"))
            }))
            .unwrap();
        let par_err = par_ctx
            .emit_parallel::<CalcEvent>(Routing::Unscoped, 1)
            .await
            .unwrap_err();
        if par_err.kind() != DispatchErrorKind::ParallelFailure {
            failures.push(format!("par_err kind={:?}", par_err.kind()));
        }

        // Cross-lane filtering, mid-query unregistration, and mixed query move-order matrix.
        {
            let mix_ctx = Context::new();
            let ma = mix_ctx.with_child_scope();
            let mb = mix_ctx.with_child_scope();
            let sib_w = mb
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0001),
                    observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
                    ListenerOptions::default(),
                )
                .unwrap();
            mix_ctx
                .emit_with_wire_codec::<CalcEvent, _, Infallible>(
                    Routing::Scoped(ma.scope()),
                    9,
                    |v| Ok(encode_u32(codec_id(0b0001), *v)),
                )
                .await
                .unwrap();

            let n_obs = mix_ctx
                .on::<CalcEvent, _>(observer_sync(|_, _: u32| Ok::<_, Infallible>(())))
                .unwrap();
            let w_obs = mix_ctx
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0001),
                    observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
                    ListenerOptions::default(),
                )
                .unwrap();
            mix_ctx
                .emit::<CalcEvent>(Routing::Unscoped, 3)
                .await
                .unwrap();
            mix_ctx
                .emit_wire(
                    CalcEvent::NAME,
                    Routing::Unscoped,
                    encode_u32(codec_id(0b0001), 3),
                )
                .await
                .unwrap();
            assert!(sib_w.remove() && n_obs.remove() && w_obs.remove());

            let r2_slot: Arc<parking_lot::Mutex<Option<ListenerRegistration>>> =
                Arc::new(parking_lot::Mutex::new(None));
            let r2_take = Arc::clone(&r2_slot);
            let r1 = mix_ctx
                .on::<CalcEvent, _>(responder_sync(move |_, _: u32| {
                    if let Some(reg) = r2_take.lock().take() {
                        assert!(reg.remove());
                    }
                    Ok::<_, Infallible>(None)
                }))
                .unwrap();
            let r2 = mix_ctx
                .on::<CalcEvent, _>(responder_sync(|_, _: u32| Ok::<_, Infallible>(Some(99))))
                .unwrap();
            *r2_slot.lock() = Some(r2);
            let w_resp = mix_ctx
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0001),
                    responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                    ListenerOptions::default(),
                )
                .unwrap();
            assert_eq!(
                mix_ctx
                    .query::<CalcEvent>(Routing::Unscoped, 5)
                    .await
                    .unwrap(),
                QueryOutcome::Miss
            );
            assert_eq!(
                mix_ctx
                    .query_wire(
                        CalcEvent::NAME,
                        Routing::Unscoped,
                        encode_u32(codec_id(0b0001), 5),
                    )
                    .await
                    .unwrap(),
                QueryOutcome::Miss
            );
            assert!(r1.remove() && w_resp.remove());

            let wm = mix_ctx
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0001),
                    responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                    ListenerOptions::default(),
                )
                .unwrap();
            let na = mix_ctx
                .on::<CalcEvent, _>(responder_sync(|_, v: u32| {
                    Ok::<_, Infallible>(Some(v + 10))
                }))
                .unwrap();
            assert_eq!(
                mix_ctx
                    .query_with_wire_codec::<CalcEvent, _, Infallible, _, Infallible>(
                        Routing::Unscoped,
                        7,
                        |v| Ok(encode_u32(codec_id(0b0001), *v)),
                        |p| Ok(decode_u32(&p).unwrap()),
                    )
                    .await
                    .unwrap(),
                QueryOutcome::Answer(17)
            );
            assert!(wm.remove() && na.remove());

            let once_slot: Arc<parking_lot::Mutex<Option<ListenerRegistration>>> =
                Arc::new(parking_lot::Mutex::new(None));
            let w_once = mix_ctx
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0011),
                    responder_sync(|_, _: OpaqueWirePayload| {
                        Ok::<_, Infallible>(Some(encode_u32(codec_id(0b0001), 999)))
                    }),
                    ListenerOptions::default().once(),
                )
                .unwrap();
            *once_slot.lock() = Some(w_once);
            let w_inelig = mb
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0011),
                    responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                    ListenerOptions::default(),
                )
                .unwrap();
            let w_live_miss = mix_ctx
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0011),
                    responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                    ListenerOptions::default(),
                )
                .unwrap();
            let n_ans = mix_ctx
                .on::<CalcEvent, _>(responder_sync(|_, v: u32| {
                    Ok::<_, Infallible>(Some(v + 20))
                }))
                .unwrap();
            let w_tail_unused = mix_ctx
                .on_wire_with(
                    CalcEvent::NAME,
                    WireCodecMask::from_bits(0b0011),
                    responder_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(None)),
                    ListenerOptions::default(),
                )
                .unwrap();
            let once_take = Arc::clone(&once_slot);
            assert_eq!(
                mix_ctx
                    .query_with_wire_codec::<CalcEvent, _, Infallible, _, Infallible>(
                        Routing::Scoped(ma.scope()),
                        8,
                        move |v| {
                            if let Some(reg) = once_take.lock().take() {
                                assert!(reg.remove());
                            }
                            Ok(encode_u32(codec_id(0b0001), *v))
                        },
                        |p| Ok(decode_u32(&p).unwrap()),
                    )
                    .await
                    .unwrap(),
                QueryOutcome::Answer(28)
            );
            assert!(
                w_inelig.remove()
                    && w_live_miss.remove()
                    && n_ans.remove()
                    && w_tail_unused.remove()
            );
        }

        assert!(
            failures.is_empty(),
            "ContractMismatch / ErrorKind table failed:\n{}",
            failures.join("\n")
        );
    }
}
