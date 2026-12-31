//! Forward and invariant tests for:
//! - `ServiceSnapshot::portable_descriptor()` (Item 3 Core)
//! - `Context::on_wire_prefix_with` prefix-matched wire event hooks (Item 3 Core)

use crate::harness::{self, cordis_test};

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use cordis_core::Service;
use cordis_core::event::{
    DispatchError, ListenerOptions, OpaqueWirePayload, QueryOutcome, Routing, WireBytes,
    WireCodecId, WireCodecMask, observer_sync,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn codec_id(bit: u8) -> WireCodecId {
    WireCodecId::from_bit(bit).expect("valid codec bit")
}

fn wire_payload(codec: u8, bytes: &[u8], origin_tag: Option<u64>) -> OpaqueWirePayload {
    OpaqueWirePayload {
        codec: codec_id(codec),
        bytes: WireBytes::Shared(Arc::from(bytes)),
        origin_tag,
    }
}

#[cfg(feature = "experimental-foreign")]
mod portable_descriptor_invariants {
    use super::*;
    use cordis_core::__internal::{
        PortableExecutionDomain, capture_foreign_context, portable_endpoint,
    };
    use cordis_core::service::{
        MultiLanePayload, PortableContract, PortableValueNode, ServiceName, ValuePacket,
    };

    struct NativeOnlySvc;
    impl Service for NativeOnlySvc {
        const NAME: &'static str = "p2.item3.native-only";
    }

    struct MultiLaneSvc;
    impl Service for MultiLaneSvc {
        const NAME: &'static str = "p2.item3.multi-lane";
    }

    fn contract(name: &str, digest_byte: u8) -> PortableContract {
        PortableContract::new("cordis.test", "p2", name, "1.0.0", [digest_byte; 32]).unwrap()
    }

    fn unit_packet() -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        }
    }

    cordis_test! {
            async fn service_snapshot_exposes_portable_descriptor_only_for_portable_and_multi_lane_slots() {
                let root = Context::new();
                let foreign = capture_foreign_context(&root).unwrap();
                foreign
                    .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
                    .unwrap();

                // 1. Native-only service
                let _native_pub = root.provide(Arc::new(NativeOnlySvc)).unwrap();

                // 2. Portable-only service
                let portable_name = ServiceName::new("p2.item3.portable-only");
                let portable_contract = contract("portable-only", 0x11);
                let portable_mask = WireCodecMask::from_bits(0b0000_0110);
                let _portable_pub = foreign
                    .provide_multi_lane(
                        portable_name.clone(),
                        MultiLanePayload::new().with_portable(
                            portable_contract.clone(),
                            portable_mask,
                            None,
                            portable_endpoint(|_req: ValuePacket| async move { Ok(unit_packet()) }),
                        ),
                    )
                    .unwrap();

                // 3. MultiLane service (Native + Portable)
                let multi_name = ServiceName::new(MultiLaneSvc::NAME);
                let multi_contract = contract("multi-lane", 0x22);
                let multi_mask_v1 = WireCodecMask::from_bits(0b0000_0011);
                let multi_pub = foreign
                    .provide_multi_lane(
                        multi_name.clone(),
                        MultiLanePayload::new()
                            .with_native(Arc::new(MultiLaneSvc))
                            .with_portable(
                                multi_contract.clone(),
                                multi_mask_v1,
                                None,
                                portable_endpoint(|_req: ValuePacket| async move { Ok(unit_packet()) }),
                            ),
                    )
                    .unwrap();

                let snap = root.runtime_snapshot();

                let native_snap = snap
                    .services()
                    .iter()
                    .find(|s| s.service() == NativeOnlySvc::NAME)
                    .expect("native-only service in snapshot");
                assert!(
                    native_snap.portable_descriptor().is_none(),
                    "native-only slot must report None for portable_descriptor()"
                );

                let portable_snap = snap
                    .services()
                    .iter()
                    .find(|s| s.service() == portable_name.as_str())
                    .expect("portable-only service in snapshot");
                assert_eq!(
                    portable_snap.portable_descriptor(),
                    Some((&portable_contract, portable_mask)),
                    "portable-only slot must expose (PortableContract, codec_mask)"
                );

                let multi_snap = snap
                    .services()
                    .iter()
                    .find(|s| s.service() == MultiLaneSvc::NAME)
                    .expect("multi-lane service in snapshot");
                assert_eq!(
                    multi_snap.portable_descriptor(),
                    Some((&multi_contract, multi_mask_v1)),
                    "multi-lane slot must expose (PortableContract, codec_mask)"
                );

                // Updating the multi-lane slot atomically updates the snapshot's codec_mask.
                let multi_mask_v2 = WireCodecMask::from_bits(0b0000_1001);
                multi_pub
                    .set(
                        MultiLanePayload::new()
                            .with_native(Arc::new(MultiLaneSvc))
                            .with_portable(
                                multi_contract.clone(),
                                multi_mask_v2,
                                None,
                                portable_endpoint(|_req: ValuePacket| async move { Ok(unit_packet()) }),
                            ),
                    )
                    .unwrap();

                let snap_v2 = root.runtime_snapshot();
                let multi_snap_v2 = snap_v2
                    .services()
                    .iter()
                    .find(|s| s.service() == MultiLaneSvc::NAME)
                    .expect("updated multi-lane service in snapshot");
                assert_eq!(
                    multi_snap_v2.portable_descriptor(),
                    Some((&multi_contract, multi_mask_v2))
                );
            }
    }
}

cordis_test! {
    async fn wire_prefix_matches_delivers_exact_name_and_origin_tag_and_skips_non_matching() {
        let root = Context::new();
        type SeenEvent = (String, u8, Vec<u8>, Option<u64>);
        let seen: Arc<Mutex<Vec<SeenEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();

        let reg = root
            .on_wire_prefix_with(
                "ns/",
                WireCodecMask::from_bits(0b0000_0011),
                move |_ctx, event_name, payload| {
                    let seen_cb = seen_cb.clone();
                    let name = event_name.to_owned();
                    async move {
                        seen_cb.lock().push((
                            name,
                            payload.codec.as_u8(),
                            payload.bytes.as_slice().to_vec(),
                            payload.origin_tag,
                        ));
                        Ok::<_, Infallible>(None)
                    }
                },
                ListenerOptions::default(),
            )
            .unwrap();

        // Matching events
        root.emit_wire(
            "ns/alpha",
            Routing::Unscoped,
            wire_payload(0b0000_0001, b"hello", Some(0xCAFE_BABE)),
        )
        .await
        .unwrap();
        root.emit_wire(
            "ns/beta/deep",
            Routing::Unscoped,
            wire_payload(0b0000_0010, b"world", None),
        )
        .await
        .unwrap();

        // Non-matching events must NOT fire the prefix listener
        root.emit_wire(
            "other/alpha",
            Routing::Unscoped,
            wire_payload(0b0000_0001, b"skip-1", Some(1)),
        )
        .await
        .unwrap();
        root.emit_wire(
            "n/alpha",
            Routing::Unscoped,
            wire_payload(0b0000_0001, b"skip-2", Some(2)),
        )
        .await
        .unwrap();

        {
            let records = seen.lock();
            assert_eq!(records.len(), 2);
            assert_eq!(
                records[0],
                (
                    "ns/alpha".to_owned(),
                    0b0000_0001,
                    b"hello".to_vec(),
                    Some(0xCAFE_BABE)
                )
            );
            assert_eq!(
                records[1],
                (
                    "ns/beta/deep".to_owned(),
                    0b0000_0010,
                    b"world".to_vec(),
                    None
                )
            );
        }

        // Explicit removal unregisters immediately
        assert!(reg.remove());
        root.emit_wire(
            "ns/after-remove",
            Routing::Unscoped,
            wire_payload(0b0000_0001, b"gone", Some(99)),
        )
        .await
        .unwrap();
        assert_eq!(seen.lock().len(), 2);
    }
}

cordis_test! {
    async fn wire_prefix_codec_mask_intersection_and_preflight_negotiation() {
        let root = Context::new();

        // Exact wire listener on "bridge/ping" accepts bits 0b0011 (JSON | CBOR)
        let _exact = root
            .on_wire_with(
                "bridge/ping",
                WireCodecMask::from_bits(0b0000_0011),
                observer_sync(|_ctx, _p: OpaqueWirePayload| Ok::<_, Infallible>(())),
                ListenerOptions::default(),
            )
            .unwrap();
        assert_eq!(
            root.event_wire_codec_mask("bridge/ping", &Routing::Unscoped),
            WireCodecMask::from_bits(0b0000_0011)
        );

        // Prefix wire listener on "bridge/" accepts bits 0b0110 (CBOR | RKYV)
        let prefix_reg = root
            .on_wire_prefix_with(
                "bridge/",
                WireCodecMask::from_bits(0b0000_0110),
                |_ctx, _name, _p| async move { Ok::<_, Infallible>(None) },
                ListenerOptions::default(),
            )
            .unwrap();

        // Intersection for "bridge/ping" is 0b0011 & 0b0110 = 0b0010
        assert_eq!(
            root.event_wire_codec_mask("bridge/ping", &Routing::Unscoped),
            WireCodecMask::from_bits(0b0000_0010)
        );
        // For an event with no exact listener, only the prefix mask applies
        assert_eq!(
            root.event_wire_codec_mask("bridge/other", &Routing::Unscoped),
            WireCodecMask::from_bits(0b0000_0110)
        );
        // Unrelated event remains WireCodecMask::ALL
        assert_eq!(
            root.event_wire_codec_mask("unrelated/event", &Routing::Unscoped),
            WireCodecMask::ALL
        );

        // Preflight rejects codec bit 0b0001 (not supported by prefix listener)
        let err = root
            .emit_wire(
                "bridge/ping",
                Routing::Unscoped,
                wire_payload(0b0000_0001, b"{}", None),
            )
            .await
            .expect_err("codec bit WireCodecMask::from_bits(0b0001) must fail preflight negotiation");
        assert!(matches!(
            err,
            DispatchError::WireCodecUnsupported {
                incoming_codec,
                bucket_codec_mask,
            } if incoming_codec == codec_id(0b0000_0001)
                && bucket_codec_mask == WireCodecMask::from_bits(0b0000_0010)
        ));

        // Codec bit 0b0010 succeeds
        root.emit_wire(
            "bridge/ping",
            Routing::Unscoped,
            wire_payload(0b0000_0010, b"cbor", None),
        )
        .await
        .unwrap();

        // After removing the prefix listener, mask restores to exact bucket's 0b0011
        assert!(prefix_reg.remove());
        assert_eq!(
            root.event_wire_codec_mask("bridge/ping", &Routing::Unscoped),
            WireCodecMask::from_bits(0b0000_0011)
        );
        assert_eq!(
            root.event_wire_codec_mask("bridge/other", &Routing::Unscoped),
            WireCodecMask::ALL
        );
    }
}

cordis_test! {
    async fn wire_prefix_participates_in_query_wire_and_waterfall_wire() {
        let root = Context::new();

        // Query responder on "rpc/" prefix
        let _query_reg = root
            .on_wire_prefix_with(
                "rpc/",
                WireCodecMask::from_bits(0b0000_0001),
                |_ctx, event_name, payload| {
                    let name = event_name.to_owned();
                    async move {
                        if name == "rpc/echo" {
                            let mut out = name.into_bytes();
                            out.push(b':');
                            out.extend_from_slice(payload.bytes.as_slice());
                            Ok::<_, Infallible>(Some(OpaqueWirePayload {
                                codec: payload.codec,
                                bytes: WireBytes::Shared(Arc::from(out)),
                                origin_tag: payload.origin_tag,
                            }))
                        } else {
                            Ok(None)
                        }
                    }
                },
                ListenerOptions::default(),
            )
            .unwrap();

        let answered = root
            .query_wire(
                "rpc/echo",
                Routing::Unscoped,
                wire_payload(0b0000_0001, b"42", Some(7)),
            )
            .await
            .unwrap();
        match answered {
            QueryOutcome::Answer(p) => {
                assert_eq!(p.bytes.as_slice(), b"rpc/echo:42");
                assert_eq!(p.origin_tag, Some(7));
            }
            QueryOutcome::Miss => panic!("expected Answer from prefix query hook"),
        }

        let missed = root
            .query_wire(
                "rpc/unhandled",
                Routing::Unscoped,
                wire_payload(0b0000_0001, b"42", None),
            )
            .await
            .unwrap();
        assert!(matches!(missed, QueryOutcome::Miss));

        // Waterfall transformer on "wf/" prefix
        let _wf_reg = root
            .on_wire_prefix_with(
                "wf/",
                WireCodecMask::from_bits(0b0000_0001),
                |_ctx, event_name, payload| {
                    let name = event_name.to_owned();
                    async move {
                        let mut out = payload.bytes.as_slice().to_vec();
                        out.extend_from_slice(format!("|{name}").as_bytes());
                        Ok::<_, Infallible>(Some(OpaqueWirePayload {
                            codec: payload.codec,
                            bytes: WireBytes::Shared(Arc::from(out)),
                            origin_tag: payload.origin_tag,
                        }))
                    }
                },
                ListenerOptions::default(),
            )
            .unwrap();

        let transformed = root
            .waterfall_wire(
                "wf/step",
                Routing::Unscoped,
                wire_payload(0b0000_0001, b"init", Some(123)),
                |mut p| async move {
                    let mut out = p.bytes.as_slice().to_vec();
                    out.extend_from_slice(b"|tail");
                    p.bytes = WireBytes::Shared(Arc::from(out));
                    Ok::<_, Infallible>(p)
                },
            )
            .await
            .unwrap();
        assert_eq!(transformed.bytes.as_slice(), b"init|wf/step|tail");
        assert_eq!(transformed.origin_tag, Some(123));
    }
}

cordis_test! {
    async fn wire_prefix_once_and_fiber_dispose_cleanup() {
        use cordis_core::observation::{ListenerChange, RuntimeObservation};

        let root = Context::new();
        let (obs_tx, mut obs_rx) = tokio::sync::mpsc::unbounded_channel();
        root.observe_runtime(observer_sync(move |_ctx, record: RuntimeObservation| {
            if let RuntimeObservation::ListenerRegistration {
                change,
                listener,
                event,
                ..
            } = record
            {
                let _ = obs_tx.send((change, listener, event));
            }
            Ok::<_, Infallible>(())
        }))
        .unwrap();

        let once_hits = Arc::new(AtomicUsize::new(0));
        let once_hits_cb = once_hits.clone();

        let _once_reg = root
            .on_wire_prefix_with(
                "once/",
                WireCodecMask::from_bits(0b0000_0001),
                move |_ctx, _name, _p| {
                    once_hits_cb.fetch_add(1, Ordering::SeqCst);
                    async move { Ok::<_, Infallible>(None) }
                },
                ListenerOptions::default().once(),
            )
            .unwrap();
        assert_eq!(
            root.event_wire_codec_mask("once/a", &Routing::Unscoped),
            WireCodecMask::from_bits(0b0000_0001)
        );

        root.emit_wire(
            "once/a",
            Routing::Unscoped,
            wire_payload(0b0000_0001, b"1", None),
        )
        .await
        .unwrap();
        // Claiming once must remove the prefix hook and restore codec mask
        assert_eq!(once_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            root.event_wire_codec_mask("once/a", &Routing::Unscoped),
            WireCodecMask::ALL
        );

        let reg_obs = tokio::time::timeout(std::time::Duration::from_secs(2), obs_rx.recv())
            .await
            .expect("timed out waiting for Registered observation")
            .expect("observation channel closed");
        let unreg_obs = tokio::time::timeout(std::time::Duration::from_secs(2), obs_rx.recv())
            .await
            .expect("timed out waiting for Unregistered observation")
            .expect("observation channel closed");
        assert_eq!(reg_obs.0, ListenerChange::Registered);
        assert_eq!(unreg_obs.0, ListenerChange::Unregistered);
        assert_eq!(
            reg_obs.1, unreg_obs.1,
            "Registered and Unregistered must reference the same listener id"
        );
        assert_eq!(reg_obs.2, "once/");
        assert_eq!(
            reg_obs.2, unreg_obs.2,
            "Registered and Unregistered must report identical semantic event prefix"
        );

        root.emit_wire(
            "once/b",
            Routing::Unscoped,
            wire_payload(0b0000_0001, b"2", None),
        )
        .await
        .unwrap();
        assert_eq!(once_hits.load(Ordering::SeqCst), 1);

        // Fiber disposal must automatically clean up prefix hooks
        let fiber_hits = Arc::new(AtomicUsize::new(0));
        struct PrefixPlugin(Arc<AtomicUsize>);
        impl Plugin for PrefixPlugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;
            fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
                Ok(())
            }
            async fn apply(&self, ctx: Context, _: &()) -> Result<(), Self::ApplyError> {
                let hits = self.0.clone();
                let _ = ctx
                    .on_wire_prefix_with(
                        "plugin/",
                        WireCodecMask::from_bits(0b0000_0100),
                        move |_ctx, _name, _p| {
                            hits.fetch_add(1, Ordering::SeqCst);
                            async move { Ok::<_, Infallible>(None) }
                        },
                        ListenerOptions::default(),
                    )
                    .unwrap();
                Ok(())
            }
        }

        let handle = root
            .spawn(PreparedPlugin::from_input(
                PrefixPlugin(fiber_hits.clone()),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(
            root.event_wire_codec_mask("plugin/ev", &Routing::Unscoped),
            WireCodecMask::from_bits(0b0000_0100)
        );

        root.emit_wire(
            "plugin/ev",
            Routing::Unscoped,
            wire_payload(0b0000_0100, b"a", None),
        )
        .await
        .unwrap();
        assert_eq!(fiber_hits.load(Ordering::SeqCst), 1);

        handle.dispose().await.unwrap();
        assert_eq!(
            root.event_wire_codec_mask("plugin/ev", &Routing::Unscoped),
            WireCodecMask::ALL
        );

        root.emit_wire(
            "plugin/ev",
            Routing::Unscoped,
            wire_payload(0b0000_0100, b"b", None),
        )
        .await
        .unwrap();
        assert_eq!(fiber_hits.load(Ordering::SeqCst), 1);
    }
}

cordis_test! {
    async fn waterfall_with_wire_codec_enforces_wire_prefix_codec_mask() {
        struct PrefixedWaterfallEvent;
        impl cordis_core::event::Event for PrefixedWaterfallEvent {
            const NAME: &'static str = "wf/transform";
            type Args = u32;
            type Output = u32;
        }

        let root = Context::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let _reg = root
            .on_wire_prefix_with(
                "wf/",
                WireCodecMask::from_bits(0b0000_0001),
                move |_ctx, _name, payload| {
                    hits_cb.fetch_add(1, Ordering::SeqCst);
                    async move { Ok::<_, Infallible>(Some(payload)) }
                },
                ListenerOptions::default().once(),
            )
            .unwrap();

        let bad_transcoder = cordis_core::event::WireTranscoder::<u32, u32>::new(
            |v: &u32| {
                Ok::<_, Infallible>(OpaqueWirePayload {
                    codec: codec_id(0b0000_0010),
                    bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                    origin_tag: None,
                })
            },
            |w: OpaqueWirePayload| {
                Ok::<_, Infallible>(u32::from_le_bytes(w.bytes.as_slice().try_into().unwrap()))
            },
            |v: &u32| {
                Ok::<_, Infallible>(OpaqueWirePayload {
                    codec: codec_id(0b0000_0010),
                    bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                    origin_tag: None,
                })
            },
            |w: OpaqueWirePayload| {
                Ok::<_, Infallible>(u32::from_le_bytes(w.bytes.as_slice().try_into().unwrap()))
            },
        );

        let err = root
            .waterfall_with_wire_codec::<PrefixedWaterfallEvent, _, _, Infallible>(
                Routing::Unscoped,
                7,
                bad_transcoder,
                |x| async move { Ok(x + 1) },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                DispatchError::WireCodecUnsupported {
                    incoming_codec,
                    bucket_codec_mask,
                } if incoming_codec == codec_id(0b0000_0010)
                    && bucket_codec_mask == WireCodecMask::from_bits(0b0000_0001)
            ),
            "expected WireCodecUnsupported, got {err:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "mismatched codec must not invoke WirePrefix hook"
        );

        // Because the rejected codec did not consume the `once` hook, a matching codec succeeds.
        let good_transcoder = cordis_core::event::WireTranscoder::<u32, u32>::new(
            |v: &u32| {
                Ok::<_, Infallible>(OpaqueWirePayload {
                    codec: codec_id(0b0000_0001),
                    bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                    origin_tag: None,
                })
            },
            |w: OpaqueWirePayload| {
                Ok::<_, Infallible>(u32::from_le_bytes(w.bytes.as_slice().try_into().unwrap()))
            },
            |v: &u32| {
                Ok::<_, Infallible>(OpaqueWirePayload {
                    codec: codec_id(0b0000_0001),
                    bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                    origin_tag: None,
                })
            },
            |w: OpaqueWirePayload| {
                Ok::<_, Infallible>(u32::from_le_bytes(w.bytes.as_slice().try_into().unwrap()))
            },
        );
        let out = root
            .waterfall_with_wire_codec::<PrefixedWaterfallEvent, _, _, Infallible>(
                Routing::Unscoped,
                7,
                good_transcoder,
                |x| async move { Ok(x + 1) },
            )
            .await
            .unwrap();
        assert_eq!(out, 8);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
