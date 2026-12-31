//! Host executor stream limits, event codec mask intersection, and dual-lane cache invariants.

#![cfg(feature = "experimental-foreign")]

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll, Waker};

use cordis_core::event::{
    DispatchError, ListenerOptions, OpaqueWirePayload, Routing, WireBytes, observer,
};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context as CoreContext, Plugin, PreparedPlugin};
use cordis_executor::{
    CodecCacheTarget, CodecId, CodecResponse, CodecSet, CordisStreamError, CordisStreamHub,
    CordisStreamLimits, ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin,
    PluginExecutor, PortableCodecCache, provide_codec_service,
};
use parking_lot::Mutex;

// ============================================================================
// Section 1 — Local Semantic Rig
// ============================================================================

struct CaptureContextExecutor(Arc<Mutex<Option<ForeignContext>>>);

struct CaptureContextInstance {
    slot: Arc<Mutex<Option<ForeignContext>>>,
}

impl ForeignInstance for CaptureContextInstance {
    type Error = std::convert::Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        let slot = Arc::clone(&self.slot);
        Box::pin(async move {
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .unwrap();
            *slot.lock() = Some(context);
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl PluginExecutor for CaptureContextExecutor {
    type Config = ();
    type Definition = ();
    type Instance = CaptureContextInstance;
    type Error = std::convert::Infallible;

    fn prepare(&self, _config: Self::Config) -> Result<Self::Definition, Self::Error> {
        Ok(())
    }

    fn instantiate<'a>(
        &'a self,
        _definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(CaptureContextInstance { slot }) })
    }
}

async fn spawn_captured_context(
    root: &CoreContext,
    name: &'static str,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(name, Arc::new(CaptureContextExecutor(Arc::clone(&slot))));
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn captured context");
    let ctx = slot.lock().take().expect("captured ForeignContext");
    (handle, ctx)
}

// ============================================================================
// Section 2 — Functional & 1:1 Single-Field Perturbation Table (`CordisStreamLimits`)
// ============================================================================

struct StreamLimitPerturbationCase {
    name: &'static str,
    limits: CordisStreamLimits,
    probe_streams: usize,
    probe_frame_ascii_len: usize,
    probe_unconsumed_sends: usize,
    expect_open_ok: bool,
    expect_frame_ok: bool,
    expect_all_sends_immediate: bool,
}

const STREAM_LIMIT_PERTURBATION_CASES: &[StreamLimitPerturbationCase] = &[
    // Pair 1: `max_concurrent_streams` flipped alone (1 vs 2) for opening 2 streams.
    StreamLimitPerturbationCase {
        name: "max_concurrent_streams_1_rejects_second_stream",
        limits: CordisStreamLimits {
            max_concurrent_streams: 1,
            max_frame_bytes: 64,
            initial_credit: 2,
        },
        probe_streams: 2,
        probe_frame_ascii_len: 8,
        probe_unconsumed_sends: 1,
        expect_open_ok: false,
        expect_frame_ok: true,
        expect_all_sends_immediate: true,
    },
    StreamLimitPerturbationCase {
        name: "max_concurrent_streams_2_admits_second_stream",
        limits: CordisStreamLimits {
            max_concurrent_streams: 2,
            max_frame_bytes: 64,
            initial_credit: 2,
        },
        probe_streams: 2,
        probe_frame_ascii_len: 8,
        probe_unconsumed_sends: 1,
        expect_open_ok: true,
        expect_frame_ok: true,
        expect_all_sends_immediate: true,
    },
    // Pair 2: `max_frame_bytes` flipped alone (16 vs 64) for sending a 24-byte ASCII string.
    StreamLimitPerturbationCase {
        name: "max_frame_bytes_16_rejects_24_byte_payload",
        limits: CordisStreamLimits {
            max_concurrent_streams: 2,
            max_frame_bytes: 16,
            initial_credit: 2,
        },
        probe_streams: 1,
        probe_frame_ascii_len: 24,
        probe_unconsumed_sends: 1,
        expect_open_ok: true,
        expect_frame_ok: false,
        expect_all_sends_immediate: true,
    },
    StreamLimitPerturbationCase {
        name: "max_frame_bytes_64_admits_24_byte_payload",
        limits: CordisStreamLimits {
            max_concurrent_streams: 2,
            max_frame_bytes: 64,
            initial_credit: 2,
        },
        probe_streams: 1,
        probe_frame_ascii_len: 24,
        probe_unconsumed_sends: 1,
        expect_open_ok: true,
        expect_frame_ok: true,
        expect_all_sends_immediate: true,
    },
    // Pair 3: `initial_credit` flipped alone (1 vs 3) for 2 unconsumed sends.
    StreamLimitPerturbationCase {
        name: "initial_credit_1_parks_second_unconsumed_send_on_backpressure",
        limits: CordisStreamLimits {
            max_concurrent_streams: 2,
            max_frame_bytes: 64,
            initial_credit: 1,
        },
        probe_streams: 1,
        probe_frame_ascii_len: 4,
        probe_unconsumed_sends: 2,
        expect_open_ok: true,
        expect_frame_ok: true,
        expect_all_sends_immediate: false,
    },
    StreamLimitPerturbationCase {
        name: "initial_credit_3_admits_second_unconsumed_send_without_parking",
        limits: CordisStreamLimits {
            max_concurrent_streams: 2,
            max_frame_bytes: 64,
            initial_credit: 3,
        },
        probe_streams: 1,
        probe_frame_ascii_len: 4,
        probe_unconsumed_sends: 2,
        expect_open_ok: true,
        expect_frame_ok: true,
        expect_all_sends_immediate: true,
    },
];

// ============================================================================
// Section 3 & 4 — Boundary, Cache Rebind & Stream Lifecycle Tests
// ============================================================================

cordis_test!(
    async fn cordis_stream_limits_single_field_perturbation_table() {
        let mut failures = Vec::new();
        for case in STREAM_LIMIT_PERTURBATION_CASES {
            let root = CoreContext::new();
            let (handle, fctx) = spawn_captured_context(&root, "inv.stream.table").await;
            let hub = CordisStreamHub::new(&fctx, case.limits).expect("create stream hub");

            let mut opened = Vec::new();
            let mut open_ok = true;
            for _ in 0..case.probe_streams {
                match hub.open_stream::<String>() {
                    Ok(pair) => opened.push(pair),
                    Err(_) => {
                        open_ok = false;
                        break;
                    }
                }
            }
            if open_ok != case.expect_open_ok {
                failures.push(format!(
                    "{}: expected open_ok={}, got {}",
                    case.name, case.expect_open_ok, open_ok
                ));
            }

            if open_ok && let Some((tx, _rx)) = opened.first() {
                let payload = "a".repeat(case.probe_frame_ascii_len);
                let mut all_immediate = true;
                let mut frame_ok = true;
                for _ in 0..case.probe_unconsumed_sends {
                    let mut fut = Box::pin(tx.send(&payload));
                    let mut cx = TaskContext::from_waker(Waker::noop());
                    match Pin::new(&mut fut).poll(&mut cx) {
                        Poll::Ready(Ok(())) => {}
                        Poll::Ready(Err(_)) => {
                            frame_ok = false;
                            break;
                        }
                        Poll::Pending => {
                            all_immediate = false;
                            break;
                        }
                    }
                }
                if frame_ok != case.expect_frame_ok {
                    failures.push(format!(
                        "{}: expected frame_ok={}, got {}",
                        case.name, case.expect_frame_ok, frame_ok
                    ));
                }
                if all_immediate != case.expect_all_sends_immediate {
                    failures.push(format!(
                        "{}: expected all_immediate={}, got {}",
                        case.name, case.expect_all_sends_immediate, all_immediate
                    ));
                }
            }

            drop(opened);
            handle.dispose().await.unwrap();
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
);

cordis_test!(
    async fn portable_codec_cache_negotiates_in_o1_and_rebinds_on_stale_occurrence() {
        let root = CoreContext::new();
        let (h_prov1, prov1_ctx) = spawn_captured_context(&root, "inv.prov1").await;
        let (h_prov2, prov2_ctx) = spawn_captured_context(&root, "inv.prov2").await;
        let (h_cons, cons_ctx) = spawn_captured_context(&root, "inv.cons").await;

        let svc = ServiceName::new("inv.codec.service");
        let contract = PortableContract::new("cordis.inv", "codec-v1", "echo", "1.0.0", [1u8; 32])
            .expect("valid contract");

        let prov1_calls = Arc::new(AtomicUsize::new(0));
        let prov1_calls_cb = Arc::clone(&prov1_calls);
        let pub1 = provide_codec_service(
            &prov1_ctx,
            svc.clone(),
            contract.clone(),
            CodecSet::polyglot_default(),
            None,
            move |req| {
                let calls = Arc::clone(&prov1_calls_cb);
                Box::pin(async move {
                    assert_ne!(req.method, "__cordis/codecs", "probe RPC must never occur");
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: format!("v1:{}:{}", req.codec.as_str(), req.method).into_bytes(),
                    })
                })
            },
        )
        .expect("publish v1");

        let cache = PortableCodecCache::new();
        let bound = cache
            .get_or_bind(0, &cons_ctx, &svc, &contract, &CodecSet::polyglot_default())
            .expect("O(1) bind from codec_mask");
        assert_eq!(bound.codec(), CodecId::Cbor);
        assert_eq!(
            prov1_calls.load(Ordering::SeqCst),
            0,
            "O(1) codec_mask bind must issue zero RPCs"
        );

        let target = CodecCacheTarget {
            realm_key: 0,
            context: &cons_ctx,
            name: &svc,
            contract: &contract,
            fingerprint: None,
        };
        let (codec1, resp1) = cache
            .call_with_invalidation(target, &CodecSet::polyglot_default(), "ping", |_codec| {
                Ok(b"hi".to_vec())
            })
            .await
            .expect("call v1");
        assert_eq!(codec1, CodecId::Cbor);
        assert_eq!(resp1, b"v1:cbor:ping");
        assert_eq!(prov1_calls.load(Ordering::SeqCst), 1);

        // Unpublish v1 and publish v2 with JSON-only codec_mask.
        let _ = pub1.remove();
        let _pub2 = provide_codec_service(
            &prov2_ctx,
            svc.clone(),
            contract.clone(),
            CodecSet::new(vec![CodecId::Json]),
            None,
            move |req| {
                Box::pin(async move {
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: format!("v2:{}:{}", req.codec.as_str(), req.method).into_bytes(),
                    })
                })
            },
        )
        .expect("publish v2");

        // Cached v1 ref hits StaleOccurrence -> auto-invalidates -> rebinds in O(1) to JSON v2.
        let (codec2, resp2) = cache
            .call_with_invalidation(target, &CodecSet::polyglot_default(), "ping", |_codec| {
                Ok(b"hi".to_vec())
            })
            .await
            .expect("auto-rebind to v2");
        assert_eq!(codec2, CodecId::Json);
        assert_eq!(resp2, b"v2:json:ping");

        h_cons.dispose().await.unwrap();
        h_prov2.dispose().await.unwrap();
        h_prov1.dispose().await.unwrap();
    }
);

cordis_test!(
    async fn direct_mixed_bucket_event_codec_mask_and_toctou_fallback_with_once_listener() {
        let root = CoreContext::new();
        let event = "inv.toctou.event";

        // No wire listeners -> empty intersection identity is 0xFF (all codecs allowed).
        assert_eq!(
            root.event_wire_codec_mask(event, &cordis_core::event::Routing::Unscoped)
                .bits(),
            0xFF
        );

        let seen_all = Arc::new(Mutex::new(
            Vec::<(cordis_core::event::WireCodecId, Vec<u8>)>::new(),
        ));
        let seen_all_cb = Arc::clone(&seen_all);
        let rkyv_and_polyglot = root
            .on_wire_with(
                event,
                cordis_core::event::WireCodecMask::from_bits(
                    CodecId::Rkyv.to_bit() | CodecId::Cbor.to_bit() | CodecId::Json.to_bit(),
                ),
                observer(move |_ctx, payload: OpaqueWirePayload| {
                    let seen = Arc::clone(&seen_all_cb);
                    async move {
                        seen.lock()
                            .push((payload.codec, payload.bytes.as_slice().to_vec()));
                        Ok::<(), std::convert::Infallible>(())
                    }
                }),
                ListenerOptions::default(),
            )
            .expect("register persistent listener");

        assert_eq!(
            root.event_wire_codec_mask(event, &cordis_core::event::Routing::Unscoped)
                .bits(),
            CodecId::Rkyv.to_bit() | CodecId::Cbor.to_bit() | CodecId::Json.to_bit()
        );

        // Register a polyglot `once` listener (CBOR | JSON only): live intersection narrows.
        let once_hits = Arc::new(AtomicUsize::new(0));
        let once_hits_cb = Arc::clone(&once_hits);
        let once_reg = root
            .on_wire_with(
                event,
                cordis_core::event::WireCodecMask::from_bits(
                    CodecId::Cbor.to_bit() | CodecId::Json.to_bit(),
                ),
                observer(move |_ctx, _payload: OpaqueWirePayload| {
                    let hits = Arc::clone(&once_hits_cb);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok::<(), std::convert::Infallible>(())
                    }
                }),
                ListenerOptions::default().once(),
            )
            .expect("register once listener");

        assert_eq!(
            root.event_wire_codec_mask(event, &cordis_core::event::Routing::Unscoped)
                .bits(),
            CodecId::Cbor.to_bit() | CodecId::Json.to_bit(),
            "EventStore::wire_codec_mask must reflect live intersection with polyglot once listener"
        );

        // Simulated TOCTOU: emitter tries RKYV -> preflight rejects with WireCodecUnsupported.
        let err = root
            .emit_wire(
                event,
                Routing::Unscoped,
                OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from_bit(CodecId::Rkyv.to_bit())
                        .unwrap(),
                    bytes: WireBytes::Shared(Arc::from(b"rkyv-bytes".as_slice())),
                    origin_tag: None,
                },
            )
            .await
            .expect_err("RKYV emit must fail preflight while polyglot listener is active");
        assert!(
            matches!(err, DispatchError::WireCodecUnsupported { .. }),
            "expected DispatchError::WireCodecUnsupported, got {err:?}"
        );
        assert_eq!(once_hits.load(Ordering::SeqCst), 0);
        assert!(seen_all.lock().is_empty());

        // Emitter falls back to JSON and retries once -> succeeds and consumes `once` listener.
        root.emit_wire(
            event,
            Routing::Unscoped,
            OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from_bit(CodecId::Json.to_bit()).unwrap(),
                bytes: WireBytes::Shared(Arc::from(br#"{"fallback":true}"#.as_slice())),
                origin_tag: None,
            },
        )
        .await
        .expect("JSON fallback retry must succeed");
        assert_eq!(once_hits.load(Ordering::SeqCst), 1);
        assert_eq!(seen_all.lock().len(), 1);
        assert_eq!(u8::from(seen_all.lock()[0].0), CodecId::Json.to_bit());

        // After `once` listener is consumed, live mask widens back to include RKYV!
        assert_eq!(
            root.event_wire_codec_mask(event, &cordis_core::event::Routing::Unscoped)
                .bits(),
            CodecId::Rkyv.to_bit() | CodecId::Cbor.to_bit() | CodecId::Json.to_bit()
        );

        // Subsequent RKYV emit now succeeds cleanly.
        root.emit_wire(
            event,
            Routing::Unscoped,
            OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from_bit(CodecId::Rkyv.to_bit()).unwrap(),
                bytes: WireBytes::Shared(Arc::from(b"rkyv-fast".as_slice())),
                origin_tag: None,
            },
        )
        .await
        .expect("RKYV emit succeeds after once listener retired");
        assert_eq!(once_hits.load(Ordering::SeqCst), 1);
        assert_eq!(seen_all.lock().len(), 2);
        assert_eq!(u8::from(seen_all.lock()[1].0), CodecId::Rkyv.to_bit());

        let _ = once_reg.remove();
        let _ = rkyv_and_polyglot.remove();
    }
);

cordis_test!(
    async fn cordis_stream_enforces_max_concurrent_streams_and_max_frame_bytes() {
        let root = CoreContext::new();
        let (handle, fctx) = spawn_captured_context(&root, "inv.stream.plugin").await;

        let hub = CordisStreamHub::new(
            &fctx,
            CordisStreamLimits {
                max_concurrent_streams: 2,
                max_frame_bytes: 32,
                initial_credit: 4,
            },
        )
        .expect("create stream hub");

        let (tx1, mut rx1) = hub.open_stream::<String>().expect("stream 1");
        let (tx2, rx2) = hub.open_stream::<String>().expect("stream 2");
        assert_eq!(hub.active_streams(), 2);

        // Third concurrent stream must be rejected.
        let err = hub
            .open_stream::<String>()
            .err()
            .expect("3rd stream must exceed max_concurrent_streams");
        assert!(matches!(
            err,
            CordisStreamError::MaxConcurrentStreamsExceeded { limit: 2 }
        ));

        // Oversized frame (> 32 bytes) must be rejected before touching core stream.
        let huge = "x".repeat(64);
        let frame_err = tx1
            .send(&huge)
            .await
            .expect_err("oversized frame must be rejected");
        assert!(matches!(
            frame_err,
            CordisStreamError::FrameTooLarge { limit: 32, .. }
        ));

        // Valid typed frame round-trips cleanly.
        tx1.send(&"hello-stream".to_owned())
            .await
            .expect("send valid frame");
        let received = rx1
            .recv()
            .await
            .expect("recv valid frame")
            .expect("non-empty item");
        assert_eq!(received, "hello-stream");

        // Dropping both halves of stream 2 releases its slot for a new stream.
        drop(tx2);
        drop(rx2);
        assert_eq!(hub.active_streams(), 1);
        let (tx3, rx3) = hub.open_stream::<u32>().expect("slot freed for stream 3");
        assert_eq!(hub.active_streams(), 2);
        tx3.send(&42).await.expect("send u32");
        let mut rx3 = rx3;
        assert_eq!(rx3.recv().await.unwrap(), Some(42));

        tx1.finish();
        drop(rx1);
        tx3.finish();
        drop(rx3);
        assert_eq!(hub.active_streams(), 0);

        handle.dispose().await.unwrap();
    }
);
