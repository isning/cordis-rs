//! `FullCodecConformance` and `ZeroCopyAlignmentConformance` implementations
//! for [`StabbyV4Driver`].

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_backend_native::{
    NativeUnloadPolicy, StabbyExecutor, StabbyLoadOptions, install_native_bridge,
};
use cordis_core::Context as CoreContext;
use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::core_bridge::{
    CallPortableRequest, NativeBridgeService, PortableLaneSpec, ProvideServiceRequest,
};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiOwnedPtr};
use cordis_plugin_abi::v1::{AbiOutcome, CodecMask, WireCodec};
use cordis_plugin_sdk::cordis_data;
use cordis_plugin_sdk::portable_codec::{decode_portable, encode_portable};

use super::super::conformance_driver::{
    ConformanceFuture, FullCodecConformance, ZeroCopyAlignmentConformance,
};
use super::{StabbyV4Driver, echo_portable_cb, lifecycle_so_path, spawn_bridged_fiber};

#[cordis_data]
#[derive(PartialEq, Eq)]
struct FourCodecCanary {
    seq: u64,
    label: String,
    bytes: Vec<u8>,
}

impl FullCodecConformance for StabbyV4Driver {
    fn verify_four_codec_roundtrip_and_trailing_bytes_rejection(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.4c.p").await;
            let (call_fiber, call_ctx) = spawn_bridged_fiber(&root, "stabby.4c.c").await;

            let calls = Arc::new(AtomicUsize::new(0));
            let pub_handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "stabby.fourcodec.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::ALL,
                            state: AbiOwnedPtr::new(Arc::clone(&calls)),
                            dispatch: echo_portable_cb,
                        }),
                    },
                )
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
                let value = FourCodecCanary {
                    seq: idx as u64 + 100,
                    label: format!("codec-{codec:?}"),
                    bytes: vec![0xAA, 0x55, idx as u8],
                };
                let encoded = encode_portable(codec, &value).expect("encode_portable");
                let env = match bridge
                    .ops()
                    .call_portable(
                        &call_ctx,
                        CallPortableRequest {
                            name: "stabby.fourcodec.svc",
                            contract_fingerprint: None,
                            codec,
                            method: "echo",
                            payload: encoded,
                        },
                    )
                    .await
                {
                    AbiOutcome::Ok(env) => env,
                    other => panic!("codec {codec:?} call failed: {other:?}"),
                };
                assert_eq!(env.codec, codec);
                let decoded: FourCodecCanary =
                    decode_portable(codec, &env.payload).expect("decode_portable roundtrip");
                assert_eq!(decoded, value);

                let mut corrupted = env.payload.as_slice().to_vec();
                corrupted.extend_from_slice(b"TRAILING_GARBAGE");
                assert!(
                    decode_portable::<FourCodecCanary>(codec, &AbiBytes::from_vec(corrupted))
                        .is_err(),
                    "codec {codec:?} must reject trailing garbage bytes"
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 4);

            pub_handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_in_place_publication_set_preserves_occurrence_id(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            extern "C" fn tag_v1_cb(
                _state: *mut c_void,
                _method: AbiStr,
                codec: WireCodec,
                _payload: AbiBytes,
            ) -> AbiFuture<AbiEnvelope> {
                AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
                    codec,
                    AbiBytes::from_slice(b"\"v1\""),
                )))
            }
            extern "C" fn tag_v2_cb(
                _state: *mut c_void,
                _method: AbiStr,
                codec: WireCodec,
                _payload: AbiBytes,
            ) -> AbiFuture<AbiEnvelope> {
                AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
                    codec,
                    AbiBytes::from_slice(b"\"v2\""),
                )))
            }

            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.set.p").await;
            let (call_fiber, call_ctx) = spawn_bridged_fiber(&root, "stabby.set.c").await;

            let pub_handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "stabby.inplace.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::from_codec(WireCodec::Json),
                            state: AbiOwnedPtr::new(1u8),
                            dispatch: tag_v1_cb,
                        }),
                    },
                )
                .unwrap();

            let occ_before = root
                .runtime_snapshot()
                .services()
                .iter()
                .find(|s| s.service() == "stabby.inplace.svc")
                .expect("published service in snapshot")
                .id()
                .clone();

            pub_handle
                .set(ProvideServiceRequest {
                    name: "stabby.inplace.svc".to_owned(),
                    static_native: None,
                    native_abi: None,
                    portable: Some(PortableLaneSpec {
                        contract_fingerprint: None,
                        codec_mask: CodecMask::from_codec(WireCodec::Json),
                        state: AbiOwnedPtr::new(2u8),
                        dispatch: tag_v2_cb,
                    }),
                })
                .expect("in-place set() succeeds");

            let occ_after = root
                .runtime_snapshot()
                .services()
                .iter()
                .find(|s| s.service() == "stabby.inplace.svc")
                .expect("published service after set")
                .id()
                .clone();
            assert_eq!(
                occ_before, occ_after,
                "in-place BridgedPublicationHandle::set must preserve ServiceOccurrenceId"
            );

            let out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "stabby.inplace.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "tag",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await;
            match out {
                AbiOutcome::Ok(env) => assert_eq!(env.payload.as_slice(), b"\"v2\""),
                other => panic!("expected v2 response after set(), got {other:?}"),
            }

            pub_handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }
}

impl ZeroCopyAlignmentConformance for StabbyV4Driver {
    fn verify_host_owned_abi_bytes_16b_alignment_and_pointer_identity(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = StabbyExecutor::load(
                lifecycle_so_path(),
                StabbyLoadOptions::new().with_unload_policy(NativeUnloadPolicy::UnloadOnDrop),
            )
            .expect("load stabby cdylib for HostOwnedAbiBytes lease check");

            let canary: Vec<u8> = (0..64_u8).map(|i| i.wrapping_mul(17) ^ 0xA5).collect();
            let abi_bytes = AbiBytes::from_vec(canary.clone());
            let owned = executor.wrap_owned_bytes(abi_bytes);
            assert!(
                owned.is_aligned_16(),
                "HostOwnedAbiBytes slab must satisfy 16-byte alignment"
            );
            let original_ptr = owned.as_slice().as_ptr();
            assert_eq!((original_ptr as usize) % 16, 0);

            let wire_bytes = owned.into_wire_bytes();
            assert_eq!(
                wire_bytes.as_slice().as_ptr(),
                original_ptr,
                "HostOwnedAbiBytes::into_wire_bytes() must transfer payload with zero reallocation/copy"
            );
            assert_eq!((wire_bytes.as_slice().as_ptr() as usize) % 16, 0);

            drop(executor);
            assert_eq!(wire_bytes.as_slice(), canary.as_slice());
            drop(wire_bytes);
        })
    }
}
