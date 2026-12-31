//! Forward invariant tests for portable wire codecs, depth limits,
//! aligned byte buffers, and `#[cordis_data]` serde attributes.
#![allow(missing_docs, dead_code)]

use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::{
    AbiBytes, AbiStatusCode, AlignedBytes, PluginResult, WireCodec, decode_portable,
    encode_portable,
};

#[cordis_data]
#[derive(PartialEq, Eq)]
struct BigArrayFrame {
    digest: [u8; 64],
    raw: AlignedBytes,
}

#[test]
fn cordis_data_big_array_and_aligned_bytes_roundtrip_all_codecs() {
    let mut digest = [0u8; 64];
    for (i, b) in digest.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    let frame = BigArrayFrame {
        digest,
        raw: AlignedBytes::from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42]),
    };

    for codec in [
        WireCodec::Json,
        WireCodec::Cbor,
        WireCodec::Postcard,
        WireCodec::Rkyv,
    ] {
        let encoded = encode_portable(codec, &frame).expect("encode");
        assert_eq!(
            encoded.as_slice().as_ptr() as usize % cordis_plugin_sdk::ABI_BYTES_ALIGN,
            0
        );
        let decoded: BigArrayFrame = decode_portable(codec, &encoded).expect("decode");
        assert_eq!(decoded, frame);
        let raw_bytes: &[u8] = &decoded.raw;
        assert_eq!(
            raw_bytes.as_ptr() as usize % cordis_plugin_sdk::ABI_BYTES_ALIGN,
            0
        );
    }
}

#[cordis_data]
struct SimplePayload {
    x: i64,
}

#[test]
fn decode_portable_rejects_excessive_json_nesting_depth() {
    let mut deep = String::new();
    for _ in 0..80 {
        deep.push('[');
    }
    deep.push('1');
    for _ in 0..80 {
        deep.push(']');
    }
    let bytes = AbiBytes::from_slice(deep.as_bytes());
    let err = decode_portable::<SimplePayload>(WireCodec::Json, &bytes)
        .expect_err("must reject deep JSON");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
}

#[test]
fn aligned_bytes_cbor_rejects_forged_huge_array_length_without_oom() {
    // 5-byte CBOR array header declaring 0xFFFF_FFFF elements (4 GiB)
    let forged = AbiBytes::from_slice(&[0x9A, 0xFF, 0xFF, 0xFF, 0xFF]);
    let err = decode_portable::<AlignedBytes>(WireCodec::Cbor, &forged)
        .expect_err("forged CBOR length must error cleanly without OOM");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
}

#[test]
fn postcard_depth_limited_deserializer_preserves_binary_human_readable_flag() {
    let addr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 42, 7));
    let bytes = encode_portable(WireCodec::Postcard, &addr).expect("encode IpAddr postcard");
    let decoded: std::net::IpAddr =
        decode_portable(WireCodec::Postcard, &bytes).expect("decode IpAddr postcard");
    assert_eq!(decoded, addr);
}

#[cordis_service(name = "acme.hygiene_mask", portable)]
#[allow(dead_code)]
trait MaskNamedSvc {
    async fn codec_mask(&self) -> PluginResult<u32>;
}

#[test]
fn cordis_data_respects_nested_serde_attrs_before_custom_with_and_service_method_named_codec_mask()
{
    mod custom_arr {
        use serde::{Deserialize, Deserializer, Serialize, Serializer};
        pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
            v.as_slice().serialize(s)
        }
        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
            let v = Vec::<u8>::deserialize(d)?;
            v.try_into()
                .map_err(|_| serde::de::Error::custom("expected 64 bytes"))
        }
    }

    #[cordis_data]
    #[derive(PartialEq, Eq)]
    struct NestedAttrArr {
        #[serde(rename(serialize = "buf", deserialize = "buf"), with = "custom_arr")]
        data: [u8; 64],
    }

    let sample = NestedAttrArr { data: [7u8; 64] };
    let enc = encode_portable(WireCodec::Json, &sample).expect("encode");
    let dec: NestedAttrArr = decode_portable(WireCodec::Json, &enc).expect("decode");
    assert_eq!(dec, sample);
}

#[test]
fn portable_return_decoder_stream_context_and_trailing_bytes_contracts_hold() {
    use cordis_plugin_sdk::__private::PortableReturnDecoder;
    use cordis_plugin_sdk::{AbiStreamRxHandle, CordisStreamRx, PluginError, WireResult};

    // Postcard & CBOR trailing bytes rejection.
    let mut pc = encode_portable(WireCodec::Postcard, &42u32)
        .unwrap()
        .as_slice()
        .to_vec();
    pc.push(0xFF);
    assert_eq!(
        decode_portable::<u32>(WireCodec::Postcard, &AbiBytes::from_vec(pc))
            .unwrap_err()
            .status_code(),
        AbiStatusCode::InvalidArg
    );
    let mut cb = encode_portable(WireCodec::Cbor, &42u32)
        .unwrap()
        .as_slice()
        .to_vec();
    cb.push(0x00);
    assert_eq!(
        decode_portable::<u32>(WireCodec::Cbor, &AbiBytes::from_vec(cb))
            .unwrap_err()
            .status_code(),
        AbiStatusCode::InvalidArg
    );

    // PortableReturnDecoder tuple-with-stream fail-closed without Context & Err passthrough.
    let fake_rx = AbiStreamRxHandle::new(1, WireCodec::Json);
    let ok_right = encode_portable(
        WireCodec::Json,
        &WireResult::<(u32, AbiStreamRxHandle), PluginError>::Ok((7, fake_rx)),
    )
    .unwrap();
    let dec_right = PortableReturnDecoder::<(u32, CordisStreamRx<u32>)>::new();
    let Err(e_right) = dec_right.decode_return(None, WireCodec::Json, &ok_right) else {
        panic!("expected Unavailable without Context");
    };
    assert_eq!(e_right.status_code(), AbiStatusCode::Unavailable);
    let err_right = encode_portable(
        WireCodec::Json,
        &WireResult::<(u32, AbiStreamRxHandle), PluginError>::Err(PluginError::with_status(
            AbiStatusCode::NotFound,
            "missing",
        )),
    )
    .unwrap();
    assert!(matches!(
        dec_right
            .decode_return(None, WireCodec::Json, &err_right)
            .unwrap(),
        WireResult::Err(_)
    ));

    let ok_left = encode_portable(
        WireCodec::Json,
        &WireResult::<(AbiStreamRxHandle, u32), PluginError>::Ok((fake_rx, 9)),
    )
    .unwrap();
    let dec_left = PortableReturnDecoder::<(CordisStreamRx<u32>, u32)>::new();
    let Err(e_left) = dec_left.decode_return(None, WireCodec::Json, &ok_left) else {
        panic!("expected Unavailable without Context");
    };
    assert_eq!(e_left.status_code(), AbiStatusCode::Unavailable);
    let err_left = encode_portable(
        WireCodec::Json,
        &WireResult::<(AbiStreamRxHandle, u32), PluginError>::Err(PluginError::with_status(
            AbiStatusCode::NotFound,
            "missing",
        )),
    )
    .unwrap();
    assert!(matches!(
        dec_left
            .decode_return(None, WireCodec::Json, &err_left)
            .unwrap(),
        WireResult::Err(_)
    ));

    // Null Stabby host context fail-closed paths across async events, derivation, caller & container dirs.
    let null_ctx = Context::from_stabby(cordis_plugin_abi::stabby_v1::AbiHostContext::NULL);
    assert!(null_ctx.with_child_scope().is_err());
    assert!(null_ctx.with_isolated_service("svc.x").is_err());
    assert!(null_ctx.caller_plugin_id().is_none());
    assert!(!null_ctx.caller_has_permission("perm.x"));
    assert_eq!(
        null_ctx.data_dir().unwrap_err().status_code(),
        AbiStatusCode::Unavailable
    );
    assert_eq!(
        null_ctx.cache_dir().unwrap_err().status_code(),
        AbiStatusCode::Unavailable
    );
    assert_eq!(
        null_ctx.tmp_dir().unwrap_err().status_code(),
        AbiStatusCode::Unavailable
    );
    null_ctx.log(cordis_plugin_sdk::LogLevel::Info, "target", "msg");

    let mut fut = std::pin::pin!(async {
        assert!(
            null_ctx
                .emit_portable(
                    "ev.null",
                    cordis_plugin_sdk::Routing::Unscoped,
                    &1u32,
                    cordis_plugin_sdk::CodecMask::ALL,
                )
                .await
                .is_err()
        );
        assert!(
            null_ctx
                .query_portable::<u32, u32>(
                    "ev.null",
                    cordis_plugin_sdk::Routing::Unscoped,
                    &1u32,
                    cordis_plugin_sdk::CodecMask::ALL,
                )
                .await
                .is_err()
        );
        assert!(
            null_ctx
                .waterfall_portable(
                    "ev.null",
                    cordis_plugin_sdk::Routing::Unscoped,
                    &1u32,
                    cordis_plugin_sdk::CodecMask::ALL,
                )
                .await
                .is_err()
        );
    });
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(matches!(
        fut.as_mut().poll(&mut cx),
        std::task::Poll::Ready(())
    ));

    // Exercise AbiBytesWriter, ArchivedView::clone, StreamHandleKind::as_u8, IntoBounded*, and malformed Postcard varints.
    let mut w_cap = cordis_plugin_abi::bytes::AbiBytesWriter::with_capacity(32);
    w_cap.try_write_bytes(b"hello").unwrap();
    assert_eq!(w_cap.finish().as_slice(), b"hello");
    let w_def = cordis_plugin_abi::bytes::AbiBytesWriter::default();
    assert!(w_def.finish().is_empty());
    assert!(AbiBytes::empty().ensure_host_owned().is_empty());

    let rkyv_bytes = encode_portable(WireCodec::Rkyv, &12345u32).unwrap();
    let view =
        cordis_plugin_abi::bytes::ArchivedView::<u32>::access(rkyv_bytes).expect("valid view");
    let view_cloned = view.clone();
    assert_eq!(*view_cloned, 12345u32);

    assert_eq!(
        cordis_plugin_abi::v1::AbiHandleKind::ServiceRealm.as_u8(),
        1
    );
    assert_eq!(cordis_plugin_abi::v1::AbiHandleKind::Scope.as_u8(), 2);
    use cordis_plugin_abi::bytes::AbiStr;
    use cordis_plugin_abi::v1::{IntoBoundedAbiStr, IntoBoundedString};
    let owned_s = String::from("bounded-check");
    assert_eq!((&owned_s).into_bounded_abi_str().as_str(), "bounded-check");
    assert_eq!((&owned_s).into_bounded_string(), "bounded-check");
    let over_abi = AbiStr::from("z".repeat(5000).as_str());
    assert!(over_abi.into_bounded_abi_str().as_str().len() <= 65536);

    assert!(
        decode_portable::<String>(
            WireCodec::Postcard,
            &AbiBytes::from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
        )
        .is_err()
    );

    // Trailing bytes on Postcard decode and byte-buf visitor roundtrips.
    assert!(
        decode_portable::<u8>(WireCodec::Postcard, &AbiBytes::from_slice(&[0x07, 0x99])).is_err()
    );
    let aligned_in = cordis_plugin_sdk::AlignedBytes::from_slice(b"byte-buf-payload");
    for codec in [WireCodec::Cbor, WireCodec::Postcard, WireCodec::Json] {
        let enc = encode_portable(codec, &aligned_in).expect("encode AlignedBytes");
        let dec: cordis_plugin_sdk::AlignedBytes =
            decode_portable(codec, &enc).expect("decode AlignedBytes");
        assert_eq!(dec.as_ref(), b"byte-buf-payload");
    }

    // Exercise Stabby vtable retry exhaustion (`CodecChanged`), `AbiOutcome::Err`,
    // and `AbiOutcome::Panicked` across `portable_service_codec_mask` and portable events.
    {
        use cordis_plugin_abi::future::AbiFuture;
        use cordis_plugin_abi::stabby_v1::{
            AbiAroundNext, AbiEnvelope, AbiHostContext, AbiHostVtable, AbiNativeServiceLease,
            AbiOwnedPtr, AbiPortableServiceEntry, AbiProvideServiceRequest, AbiRealmMapping,
            AbiStreamPair, AbiTypeReport, EventCallbackFn, PortableServiceObserverFn,
            WirePrefixCallbackFn, stabby::option::Option as StabbyOption,
            stabby::vec::Vec as StabbyVec,
        };
        use cordis_plugin_abi::v1::{
            AbiContainerDirKind, AbiError, AbiHandleKind, AbiOutcome, BoundaryLimits,
            ContractFingerprint, LogLevel,
        };
        use core::ffi::c_void;

        extern "C" fn m_gen(_: *mut c_void) -> u64 {
            1
        }
        extern "C" fn m_eff(
            _: *mut c_void,
            _: extern "C" fn(*mut c_void),
            _: AbiOwnedPtr,
        ) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_aeff(
            _: *mut c_void,
            _: extern "C" fn(*mut c_void) -> AbiFuture<()>,
            _: AbiOwnedPtr,
        ) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_spawn(_: *mut c_void, _: AbiFuture<()>) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_prov(hd: *mut c_void, req: AbiProvideServiceRequest) -> AbiOutcome<u64> {
            if hd as usize == 1
                && let Some(p) =
                    Option::<cordis_plugin_abi::stabby_v1::AbiPortableServiceLane>::from(
                        req.portable_lane,
                    )
            {
                let mut f_null = std::pin::pin!((p.dispatch)(
                    core::ptr::null_mut(),
                    AbiStr::from("m"),
                    WireCodec::Json,
                    AbiBytes::empty(),
                ));
                let mut tcx = std::task::Context::from_waker(std::task::Waker::noop());
                let _ = f_null.as_mut().poll(&mut tcx);
                let mut f_valid = std::pin::pin!((p.dispatch)(
                    p.state.as_ptr(),
                    AbiStr::from("m"),
                    WireCodec::Json,
                    AbiBytes::empty(),
                ));
                let _ = f_valid.as_mut().poll(&mut tcx);
            }
            AbiOutcome::Ok(7)
        }
        extern "C" fn m_unpub(hd: *mut c_void, _: u64) -> AbiOutcome<()> {
            if hd as usize == 1 {
                AbiOutcome::Err(AbiError::not_found("gone"))
            } else {
                AbiOutcome::Panicked(AbiStr::from("unpub-panic"))
            }
        }
        extern "C" fn m_nat(
            _: *mut c_void,
            _: AbiStr,
            _: AbiTypeReport,
        ) -> AbiOutcome<AbiNativeServiceLease> {
            AbiOutcome::Err(AbiError::not_found("n"))
        }
        static MASK_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        extern "C" fn m_svc_mask(hd: *mut c_void, _: AbiStr) -> AbiOutcome<CodecMask> {
            match hd as usize {
                1 => AbiOutcome::Err(AbiError::not_found("no-svc")),
                3 => AbiOutcome::Ok(CodecMask::EMPTY),
                4 => match MASK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                    0 | 1 => AbiOutcome::Ok(CodecMask::ALL),
                    2 => AbiOutcome::Err(AbiError::not_found("gone-mid-call")),
                    _ => AbiOutcome::Panicked(AbiStr::from("mask-call-panic")),
                },
                _ => AbiOutcome::Panicked(AbiStr::from("mask-panic")),
            }
        }
        extern "C" fn m_call_svc(
            _: *mut c_void,
            _: AbiStr,
            _: StabbyOption<ContractFingerprint>,
            _: WireCodec,
            _: AbiStr,
            _: AbiBytes,
        ) -> AbiFuture<AbiEnvelope> {
            AbiFuture::err(AbiError::unavailable("u"))
        }
        extern "C" fn m_list(_: *mut c_void) -> AbiOutcome<StabbyVec<AbiPortableServiceEntry>> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_obs(
            _: *mut c_void,
            _: AbiOwnedPtr,
            _: PortableServiceObserverFn,
        ) -> AbiOutcome<u64> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_unobs(_: *mut c_void, _: u64) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_reg_ev(
            hd: *mut c_void,
            _: AbiStr,
            role: u8,
            _: u8,
            _: CodecMask,
            state: AbiOwnedPtr,
            cb: EventCallbackFn,
        ) -> AbiOutcome<u64> {
            if hd as usize == 1 && role == 3 {
                extern "C" fn panic_next(
                    _: AbiOwnedPtr,
                    _: WireCodec,
                    _: AbiBytes,
                ) -> AbiFuture<AbiEnvelope> {
                    AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("around-next-panicked")))
                }
                let mut tcx = std::task::Context::from_waker(std::task::Waker::noop());
                let next_null = AbiAroundNext::new(AbiOwnedPtr::null(), panic_next);
                let mut f0 = std::pin::pin!(cb(
                    core::ptr::null_mut(),
                    WireCodec::Json,
                    AbiBytes::from_slice(b"1"),
                    next_null,
                ));
                let _ = f0.as_mut().poll(&mut tcx);
                let next_pan = AbiAroundNext::new(AbiOwnedPtr::null(), panic_next);
                let mut f1 = std::pin::pin!(cb(
                    state.as_ptr(),
                    WireCodec::Json,
                    AbiBytes::from_slice(b"1"),
                    next_pan,
                ));
                let _ = f1.as_mut().poll(&mut tcx);
            }
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_unreg_ev(_: *mut c_void, _: u64) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_ev_mask(_: *mut c_void, _: AbiStr, _: StabbyOption<u64>) -> CodecMask {
            CodecMask::from_codec(WireCodec::Json)
        }
        extern "C" fn m_pfx(
            _: *mut c_void,
            _: AbiStr,
            _: u8,
            _: CodecMask,
            _: AbiOwnedPtr,
            _: WirePrefixCallbackFn,
        ) -> AbiOutcome<u64> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_emit(
            hd: *mut c_void,
            _: AbiStr,
            _: StabbyOption<u64>,
            _: WireCodec,
            _: AbiBytes,
            _: StabbyOption<u64>,
        ) -> AbiFuture<()> {
            if hd as usize == 1 {
                AbiFuture::err(AbiError::codec_changed("narrowed"))
            } else {
                AbiFuture::err(AbiError::permission_denied("denied"))
            }
        }
        extern "C" fn m_query(
            hd: *mut c_void,
            _: AbiStr,
            _: StabbyOption<u64>,
            _: WireCodec,
            _: AbiBytes,
            _: StabbyOption<u64>,
        ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
            if hd as usize == 1 {
                AbiFuture::err(AbiError::codec_changed("narrowed"))
            } else {
                AbiFuture::err(AbiError::permission_denied("denied"))
            }
        }
        extern "C" fn m_wf(
            hd: *mut c_void,
            _: AbiStr,
            _: StabbyOption<u64>,
            _: WireCodec,
            _: AbiBytes,
            _: StabbyOption<u64>,
        ) -> AbiFuture<AbiEnvelope> {
            if hd as usize == 1 {
                AbiFuture::err(AbiError::codec_changed("narrowed"))
            } else {
                AbiFuture::err(AbiError::permission_denied("denied"))
            }
        }
        extern "C" fn m_realm(_: *mut c_void) -> AbiOutcome<u64> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_iso(_: *mut c_void, _: AbiStr) -> AbiOutcome<*mut c_void> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_realms(
            _: *mut c_void,
            _: StabbyVec<AbiRealmMapping>,
        ) -> AbiOutcome<*mut c_void> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_scope(_: *mut c_void) -> AbiOutcome<u64> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_cscope(_: *mut c_void) -> AbiOutcome<*mut c_void> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_drop_h(_: *mut c_void, _: AbiHandleKind, _: u64) {}
        extern "C" fn m_log(_: *mut c_void, _: LogLevel, _: AbiStr, _: AbiStr) {}
        extern "C" fn m_clone(hd: *mut c_void) -> *mut c_void {
            hd
        }
        extern "C" fn m_drop(_: *mut c_void) {}
        extern "C" fn m_caller(hd: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>> {
            if hd as usize == 1 {
                AbiOutcome::Ok(StabbyOption::Some(AbiStr::from("caller.mock")))
            } else {
                AbiOutcome::Ok(StabbyOption::None())
            }
        }
        extern "C" fn m_perm(_: *mut c_void, _: AbiStr) -> bool {
            false
        }
        extern "C" fn m_dir(_: *mut c_void, _: AbiContainerDirKind) -> AbiOutcome<AbiStr> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_sopen(_: *mut c_void, _: u32) -> AbiOutcome<AbiStreamPair> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_ssend(_: *mut c_void, _: u64, _: WireCodec, _: AbiBytes) -> AbiFuture<()> {
            AbiFuture::err(AbiError::unavailable("u"))
        }
        extern "C" fn m_srecv(_: *mut c_void, _: u64) -> AbiFuture<StabbyOption<AbiEnvelope>> {
            AbiFuture::err(AbiError::unavailable("u"))
        }
        extern "C" fn m_sgrant(_: *mut c_void, _: u64, _: u32) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_sclose(hd: *mut c_void, _: u64) -> AbiOutcome<()> {
            if hd as usize == 3 {
                AbiOutcome::Ok(())
            } else {
                AbiOutcome::Err(AbiError::unavailable("u"))
            }
        }
        extern "C" fn m_sexp(_: *mut c_void, _: u64) -> AbiOutcome<u64> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }
        extern "C" fn m_sclm(hd: *mut c_void, _: u64, _: u64) -> AbiOutcome<()> {
            if hd as usize == 3 {
                AbiOutcome::Ok(())
            } else {
                AbiOutcome::Err(AbiError::unavailable("u"))
            }
        }
        extern "C" fn m_srll(_: *mut c_void, _: u64, _: u64) -> AbiOutcome<()> {
            AbiOutcome::Err(AbiError::unavailable("u"))
        }

        static MOCK_VT: AbiHostVtable = AbiHostVtable {
            generation: m_gen,
            register_effect: m_eff,
            register_async_effect: m_aeff,
            spawn_task: m_spawn,
            provide_service: m_prov,
            unpublish_service: m_unpub,
            lookup_native_service: m_nat,
            portable_service_codec_mask: m_svc_mask,
            call_portable_service: m_call_svc,
            list_portable_services: m_list,
            observe_portable_services: m_obs,
            unregister_portable_observer: m_unobs,
            register_event_listener: m_reg_ev,
            unregister_event: m_unreg_ev,
            event_codec_mask: m_ev_mask,
            on_wire_prefix: m_pfx,
            emit_event: m_emit,
            query_event: m_query,
            waterfall_event: m_wf,
            new_service_realm: m_realm,
            with_isolated_service: m_iso,
            with_service_realms: m_realms,
            scope: m_scope,
            with_child_scope: m_cscope,
            drop_handle: m_drop_h,
            log: m_log,
            clone_host: m_clone,
            drop_host: m_drop,
            caller_plugin_id: m_caller,
            caller_has_permission: m_perm,
            container_dir: m_dir,
            stream_open: m_sopen,
            stream_send: m_ssend,
            stream_recv: m_srecv,
            stream_grant: m_sgrant,
            stream_close: m_sclose,
            stream_prepare_export_rx: m_sexp,
            stream_claim_rx: m_sclm,
            stream_close_if_unclaimed: m_srll,
        };

        let _ = (
            BoundaryLimits::DEFAULT,
            core::mem::size_of::<AbiAroundNext>(),
        );
        #[derive(rkyv::Archive, rkyv::Serialize)]
        struct AlwaysFailSer;
        impl serde::Serialize for AlwaysFailSer {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("custom-ser-failure"))
            }
        }
        for c in [WireCodec::Json, WireCodec::Cbor, WireCodec::Postcard] {
            assert_eq!(
                encode_portable(c, &AlwaysFailSer)
                    .unwrap_err()
                    .status_code(),
                AbiStatusCode::InvalidArg
            );
        }

        #[derive(rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
        struct ByteBufProbe(Vec<u8>);
        impl<'de> serde::Deserialize<'de> for ByteBufProbe {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = ByteBufProbe;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("byte buf")
                    }
                    fn visit_byte_buf<E: serde::de::Error>(
                        self,
                        v: Vec<u8>,
                    ) -> Result<Self::Value, E> {
                        Ok(ByteBufProbe(v))
                    }
                }
                d.deserialize_byte_buf(V)
            }
        }
        let mut raw_cb = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(vec![1, 2, 3]), &mut raw_cb).unwrap();
        let probe: ByteBufProbe =
            cordis_plugin_sdk::decode_portable(WireCodec::Cbor, &AbiBytes::from_vec(raw_cb))
                .unwrap();
        assert_eq!(probe.0, [1, 2, 3]);
        let mut trailing_p = postcard::to_allocvec(&42u32).unwrap();
        trailing_p.push(0xAA);
        assert!(
            cordis_plugin_sdk::decode_portable::<u32>(
                WireCodec::Postcard,
                &AbiBytes::from_vec(trailing_p),
            )
            .is_err()
        );

        use cordis_plugin_sdk::__private::PortableReturnDecoder as PRD;
        use cordis_plugin_sdk::{
            AbiStreamRxHandle, CordisStreamRx as SRx, PluginError, WireResult,
        };
        let stabby_ok = Context::from_stabby(unsafe {
            AbiHostContext::from_raw_parts(std::ptr::without_provenance_mut(3), &MOCK_VT)
        });
        let jb = || AbiBytes::from_slice(b"4");
        let mut noop_cx = std::task::Context::from_waker(std::task::Waker::noop());
        let h_rx = AbiStreamRxHandle::new(7, WireCodec::Json);
        let enc_mr = encode_portable(
            WireCodec::Json,
            &WireResult::<_, PluginError>::Ok((7u32, h_rx)),
        )
        .unwrap();
        let _ = PRD::<(u32, SRx<u32>)>::new()
            .decode_return(Some(&stabby_ok), WireCodec::Json, &enc_mr)
            .unwrap();
        let enc_rm = encode_portable(
            WireCodec::Json,
            &WireResult::<_, PluginError>::Ok((h_rx, 9u32)),
        )
        .unwrap();
        let _ = PRD::<(SRx<u32>, u32)>::new()
            .decode_return(Some(&stabby_ok), WireCodec::Json, &enc_rm)
            .unwrap();

        let null_hc =
            unsafe { AbiHostContext::from_raw_parts(core::ptr::null_mut(), core::ptr::null()) };
        assert!(format!("{null_hc:?}").contains("AbiHostContext"));
        assert_eq!(
            PluginError::from(cordis_plugin_sdk::ServiceError::NotFound {
                service: "x".into()
            })
            .status_code(),
            AbiStatusCode::NotFound
        );
        let ctx_m4 = Context::from_stabby(unsafe {
            AbiHostContext::from_raw_parts(std::ptr::without_provenance_mut(4), &MOCK_VT)
        });
        let p1 = ctx_m4.service::<MaskNamedSvcService>().unwrap();
        let p2 = ctx_m4.service::<MaskNamedSvcService>().unwrap();
        let mut pf = std::pin::pin!(async {
            assert!(p1.codec_mask().await.is_err());
            assert!(p2.codec_mask().await.is_err());
        });
        let _ = pf.as_mut().poll(&mut noop_cx);

        for mode in [1usize, 2usize, 3usize] {
            let host = unsafe {
                AbiHostContext::from_raw_parts(std::ptr::without_provenance_mut(mode), &MOCK_VT)
            };
            let ctx_m = Context::from_stabby(host);
            let m_all = CodecMask::ALL;
            let ru = cordis_plugin_sdk::Routing::Unscoped;
            assert_eq!(ctx_m.portable_service_codec_mask("svc"), CodecMask::EMPTY);
            assert!(
                ctx_m
                    .on_portable::<u32, _, _>("ev.empty", CodecMask::EMPTY, |_| async { Ok(()) })
                    .is_err()
            );
            let _ = ctx_m.on_portable_around::<u32, _, _>(
                "ev.ar",
                m_all,
                cordis_plugin_sdk::ListenerOptions::default(),
                |x, n| async move { n.call(x).await },
            );
            assert!(ctx_m.service::<MaskNamedSvcService>().is_err());
            let dyn_h = ctx_m
                .provide_dynamic_portable("dyn.svc", m_all, |_m, _c, b| async move { Ok(b) })
                .expect("provide dynamic");
            assert!(dyn_h.remove().is_err());

            let mut af = std::pin::pin!(async {
                assert!(
                    ctx_m
                        .waterfall_wire_raw("ev.m", ru.clone(), WireCodec::Json, jb(), None)
                        .await
                        .is_err()
                );
                assert!(
                    ctx_m
                        .call_dynamic_portable("dyn.s", "m", WireCodec::Json, AbiBytes::empty())
                        .await
                        .is_err()
                );
                assert!(
                    ctx_m
                        .emit_portable("ev.m", ru.clone(), &1u32, m_all)
                        .await
                        .is_err()
                );
                assert!(
                    ctx_m
                        .query_portable::<u32, u32>("ev.m", ru.clone(), &1u32, m_all)
                        .await
                        .is_err()
                );
                assert!(
                    ctx_m
                        .waterfall_portable("ev.m", ru, &1u32, m_all)
                        .await
                        .is_err()
                );
            });
            assert!(matches!(
                af.as_mut().poll(&mut noop_cx),
                std::task::Poll::Ready(())
            ));
        }
    }
}
