//! `FullCodecConformance` implementation for [`WasmComponent040Driver`].

use cordis_core::Context as CoreContext;
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_backend_native::install_native_bridge;
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{CallPortableRequest, NativeBridgeService};
use cordis_plugin_abi::v1::{AbiOutcome, CodecMask, WireCodec};
use cordis_plugin_sdk::cordis_data;
use cordis_plugin_sdk::portable_codec::{decode_portable, encode_portable};

use super::super::conformance_driver::{ConformanceFuture, FullCodecConformance};
use super::wasm_driver_wat::build_base_conformance_component;
use super::{WasmComponent040Driver, spawn_bridged_caller, wasm_authority};

#[cordis_data]
#[derive(PartialEq, Eq)]
struct WasmFourCodecCanary {
    seq: u64,
    tag: String,
    data: Vec<u8>,
}

impl FullCodecConformance for WasmComponent040Driver {
    fn verify_four_codec_roundtrip_and_trailing_bytes_rejection(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = build_base_conformance_component(None);
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.4c.caller").await;

            let def = WasmComponentDefinition::from_bytes("wasm.4c.prov", "wasm.4c.prov", wasm)
                .unwrap()
                .with_authority(wasm_authority("wasm.4c.prov", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            for (idx, codec) in [
                WireCodec::Rkyv,
                WireCodec::Cbor,
                WireCodec::Json,
                WireCodec::Postcard,
            ]
            .into_iter()
            .enumerate()
            {
                let expected = WasmFourCodecCanary {
                    seq: 1_000 + idx as u64,
                    tag: format!("wasm-040-{codec:?}"),
                    data: vec![0xDE, 0xAD, 0xBE, idx as u8],
                };
                let encoded = encode_portable(codec, &expected).expect("encode_portable");
                let env = match bridge
                    .ops()
                    .call_portable(
                        &call_ctx,
                        CallPortableRequest {
                            name: "wasm.conf.svc",
                            contract_fingerprint: None,
                            codec,
                            method: "echo",
                            payload: encoded,
                        },
                    )
                    .await
                {
                    AbiOutcome::Ok(env) => env,
                    other => panic!("wasm 4-codec {codec:?} failed: {other:?}"),
                };
                assert_eq!(env.codec, codec);
                let decoded: WasmFourCodecCanary =
                    decode_portable(codec, &env.payload).expect("decode_portable roundtrip");
                assert_eq!(decoded, expected);

                let mut trailing = env.payload.as_slice().to_vec();
                trailing.extend_from_slice(b"EXTRA");
                assert!(
                    decode_portable::<WasmFourCodecCanary>(codec, &AbiBytes::from_vec(trailing))
                        .is_err(),
                    "codec {codec:?} must reject trailing bytes"
                );
            }

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_in_place_publication_set_preserves_occurrence_id(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            use cordis_plugin_abi::core_bridge::{PortableLaneSpec, ProvideServiceRequest};
            use cordis_plugin_abi::future::AbiFuture;
            use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiOwnedPtr};

            extern "C" fn v1_cb(
                _s: *mut std::ffi::c_void,
                _m: cordis_plugin_abi::bytes::AbiStr,
                c: WireCodec,
                _p: AbiBytes,
            ) -> AbiFuture<AbiEnvelope> {
                AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
                    c,
                    AbiBytes::from_slice(b"\"wasm-v1\""),
                )))
            }
            extern "C" fn v2_cb(
                _s: *mut std::ffi::c_void,
                _m: cordis_plugin_abi::bytes::AbiStr,
                c: WireCodec,
                _p: AbiBytes,
            ) -> AbiFuture<AbiEnvelope> {
                AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
                    c,
                    AbiBytes::from_slice(b"\"wasm-v2\""),
                )))
            }

            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_caller(&root, "wasm.set.p").await;
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.set.c").await;

            let handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "wasm.inplace.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::ALL,
                            state: AbiOwnedPtr::new(1u8),
                            dispatch: v1_cb,
                        }),
                    },
                )
                .unwrap();
            let occ1 = root
                .runtime_snapshot()
                .services()
                .iter()
                .find(|s| s.service() == "wasm.inplace.svc")
                .unwrap()
                .id()
                .clone();

            handle
                .set(ProvideServiceRequest {
                    name: "wasm.inplace.svc".to_owned(),
                    static_native: None,
                    native_abi: None,
                    portable: Some(PortableLaneSpec {
                        contract_fingerprint: None,
                        codec_mask: CodecMask::ALL,
                        state: AbiOwnedPtr::new(2u8),
                        dispatch: v2_cb,
                    }),
                })
                .unwrap();
            let occ2 = root
                .runtime_snapshot()
                .services()
                .iter()
                .find(|s| s.service() == "wasm.inplace.svc")
                .unwrap()
                .id()
                .clone();
            assert_eq!(occ1, occ2);

            let out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.inplace.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "get",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await;
            assert!(matches!(out, AbiOutcome::Ok(ref e) if e.payload.as_slice() == b"\"wasm-v2\""));

            handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }
}
