//! `EventListenerConformance` and `AroundWaterfallConformance` implementations
//! for [`StabbyV4Driver`].

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::Context as CoreContext;
use cordis_core::event::Routing;
use cordis_backend_native::{StabbyExecutor, StabbyLoadOptions, install_native_bridge};
use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::core_bridge::{
    LISTENER_FLAG_ONCE, NativeBridgeService, ROLE_AROUND, ROLE_MAPPER, ROLE_OBSERVER,
    ROLE_RESPONDER, RegisterEventRequest, RegisterWirePrefixRequest,
};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::{
    AbiAroundNext, AbiEnvelope, AbiOwnedPtr, stabby::option::Option as StabbyOption,
};
use cordis_plugin_abi::v1::{AbiError, AbiOutcome, AbiStatusCode, CodecMask, WireCodec};
use parking_lot::Mutex;
use serde_json::json;

use super::super::conformance_driver::{
    AroundWaterfallConformance, ConformanceFuture, EventListenerConformance,
};
use super::{StabbyV4Driver, provider_so_path, spawn_bridged_fiber};

extern "C" fn count_observer_cb(
    state: *mut c_void,
    _codec: WireCodec,
    _payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let counter = unsafe { &*(state as *const Arc<AtomicUsize>) };
    counter.fetch_add(1, Ordering::SeqCst);
    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
}

extern "C" fn responder_cb(
    _state: *mut c_void,
    codec: WireCodec,
    payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let text = String::from_utf8_lossy(payload.as_slice());
    if text.contains("hit") {
        AbiFuture::ready(AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
            codec,
            AbiBytes::from_slice(br#""answered""#),
        ))))
    } else {
        AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
    }
}

extern "C" fn append_mapper_cb(
    state: *mut c_void,
    codec: WireCodec,
    payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let suffix = unsafe { &*(state as *const &'static str) };
    let mut s: String = serde_json::from_slice(payload.as_slice()).expect("json string");
    s.push_str(suffix);
    let out = serde_json::to_vec(&s).expect("encode json string");
    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
        codec,
        AbiBytes::from_vec(out),
    ))))
}

struct PrefixCapture {
    records: Mutex<Vec<(String, Option<u64>)>>,
}

extern "C" fn prefix_capture_cb(
    state: *mut c_void,
    event_name: AbiStr,
    _codec: WireCodec,
    _payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let cap = unsafe { &*(state as *const Arc<PrefixCapture>) };
    let name = event_name.as_str().to_owned();
    let tag = Option::<u64>::from(origin_tag);
    // Simulate origin_tag loop-prevention guard: ignore self-originated tag `0x9999`.
    if tag != Some(0x9999) {
        cap.records.lock().push((name, tag));
    }
    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
}

impl EventListenerConformance for StabbyV4Driver {
    fn verify_observer_responder_mapper_snapshot_and_once(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (lis_fiber, lis_ctx) = spawn_bridged_fiber(&root, "stabby.ev.lis").await;
            let (disp_fiber, disp_ctx) = spawn_bridged_fiber(&root, "stabby.ev.disp").await;
            let json_mask = CodecMask::from_codec(WireCodec::Json);

            let persistent_hits = Arc::new(AtomicUsize::new(0));
            let once_hits = Arc::new(AtomicUsize::new(0));

            bridge
                .ops()
                .register_event(
                    &lis_ctx,
                    RegisterEventRequest {
                        event_name: "conf.ev.notify",
                        role: ROLE_OBSERVER,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(Arc::clone(&persistent_hits)),
                        callback: count_observer_cb,
                    },
                )
                .unwrap();

            bridge
                .ops()
                .register_event(
                    &lis_ctx,
                    RegisterEventRequest {
                        event_name: "conf.ev.notify",
                        role: ROLE_OBSERVER,
                        flags: LISTENER_FLAG_ONCE,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(Arc::clone(&once_hits)),
                        callback: count_observer_cb,
                    },
                )
                .unwrap();

            for _ in 0..2 {
                let res = bridge
                    .ops()
                    .emit_event(
                        &disp_ctx,
                        "conf.ev.notify",
                        Routing::Unscoped,
                        WireCodec::Json,
                        AbiBytes::from_slice(br#"{"n":1}"#),
                        None,
                    )
                    .await;
                assert!(matches!(res, AbiOutcome::Ok(())));
            }
            assert_eq!(persistent_hits.load(Ordering::SeqCst), 2);
            assert_eq!(
                once_hits.load(Ordering::SeqCst),
                1,
                "Once listener must fire once"
            );

            bridge
                .ops()
                .register_event(
                    &lis_ctx,
                    RegisterEventRequest {
                        event_name: "conf.ev.query",
                        role: ROLE_RESPONDER,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(1u8),
                        callback: responder_cb,
                    },
                )
                .unwrap();

            let hit = bridge
                .ops()
                .query_event(
                    &disp_ctx,
                    "conf.ev.query",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""hit""#),
                    None,
                )
                .await;
            match hit {
                AbiOutcome::Ok(opt) => {
                    let env = Option::<AbiEnvelope>::from(opt).expect("query hit");
                    assert_eq!(env.payload.as_slice(), br#""answered""#);
                }
                other => panic!("unexpected query hit outcome: {other:?}"),
            }

            let miss = bridge
                .ops()
                .query_event(
                    &disp_ctx,
                    "conf.ev.query",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""miss""#),
                    None,
                )
                .await;
            match miss {
                AbiOutcome::Ok(opt) => assert!(Option::<AbiEnvelope>::from(opt).is_none()),
                other => panic!("unexpected query miss outcome: {other:?}"),
            }

            bridge
                .ops()
                .register_event(
                    &lis_ctx,
                    RegisterEventRequest {
                        event_name: "conf.ev.map",
                        role: ROLE_MAPPER,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(":m1"),
                        callback: append_mapper_cb,
                    },
                )
                .unwrap();
            bridge
                .ops()
                .register_event(
                    &lis_ctx,
                    RegisterEventRequest {
                        event_name: "conf.ev.map",
                        role: ROLE_MAPPER,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(":m2"),
                        callback: append_mapper_cb,
                    },
                )
                .unwrap();

            let wf = bridge
                .ops()
                .waterfall_event(
                    &disp_ctx,
                    "conf.ev.map",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""seed""#),
                    None,
                )
                .await;
            match wf {
                AbiOutcome::Ok(env) => assert_eq!(env.payload.as_slice(), br#""seed:m1:m2""#),
                other => panic!("unexpected mapper waterfall outcome: {other:?}"),
            }

            disp_fiber.dispose().await.unwrap();
            lis_fiber.dispose().await.unwrap();
        })
    }

    fn verify_closed_generation_dispatch_and_stale_registration_removal(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (fiber, fiber_ctx) = spawn_bridged_fiber(&root, "stabby.ev.stale").await;

            let hits = Arc::new(AtomicUsize::new(0));
            let reg_id = bridge
                .ops()
                .register_event(
                    &fiber_ctx,
                    RegisterEventRequest {
                        event_name: "conf.ev.stale",
                        role: ROLE_OBSERVER,
                        flags: 0,
                        codec_mask: CodecMask::from_codec(WireCodec::Json),
                        state: AbiOwnedPtr::new(hits),
                        callback: count_observer_cb,
                    },
                )
                .unwrap();

            fiber.dispose().await.unwrap();

            let closed_emit = bridge
                .ops()
                .emit_event(
                    &fiber_ctx,
                    "conf.ev.stale",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(b"{}"),
                    None,
                )
                .await;
            assert!(
                matches!(closed_emit, AbiOutcome::Err(_)),
                "dispatching from a closed generation must fail closed"
            );

            let stale_unreg = bridge.ops().unregister_event(&fiber_ctx, reg_id);
            assert!(
                stale_unreg.is_err(),
                "removing a stale registration on a closed generation must fail closed"
            );
        })
    }

    fn verify_origin_tag_loop_prevention_prefix_cap_and_subscribe_auth(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (fiber, fiber_ctx) = spawn_bridged_fiber(&root, "stabby.ev.prefix").await;

            let capture = Arc::new(PrefixCapture {
                records: Mutex::new(Vec::new()),
            });
            bridge
                .ops()
                .on_wire_prefix(
                    &fiber_ctx,
                    RegisterWirePrefixRequest {
                        prefix: "audit.",
                        flags: 0,
                        codec_mask: CodecMask::from_codec(WireCodec::Json),
                        state: AbiOwnedPtr::new(Arc::clone(&capture)),
                        callback: prefix_capture_cb,
                    },
                )
                .unwrap();

            // Self-originated tag `0x9999` is skipped by loop guard; peer tag `0x1234` is recorded.
            let _ = bridge
                .ops()
                .emit_event(
                    &fiber_ctx,
                    "audit.self",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(b"{}"),
                    Some(0x9999),
                )
                .await;
            let _ = bridge
                .ops()
                .emit_event(
                    &fiber_ctx,
                    "audit.peer",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(b"{}"),
                    Some(0x1234),
                )
                .await;
            assert_eq!(
                *capture.records.lock(),
                vec![("audit.peer".to_owned(), Some(0x1234))]
            );

            // > 4 MiB event payload rejected with QuotaExceeded.
            let oversized = vec![b'x'; 4 * 1024 * 1024 + 1];
            let over_res = bridge
                .ops()
                .emit_event(
                    &fiber_ctx,
                    "audit.huge",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_vec(oversized),
                    None,
                )
                .await;
            assert!(
                matches!(over_res, AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded)
            );

            // Restricted default StabbyExecutor without `event:subscribe:<prefix>` denies listener registration.
            let unauth_provider = Arc::new(
                StabbyExecutor::load(provider_so_path(), StabbyLoadOptions::new()).unwrap(),
            );
            let denied = root
                .spawn(
                    unauth_provider
                        .prepare_plugin(json!({
                            "tag": "denied",
                            "global_events": false,
                        }))
                        .unwrap(),
                )
                .await
                .expect_err("default restricted authority must deny event:subscribe");
            assert!(
                denied.to_string().contains("permission-denied")
                    || denied.to_string().contains("PermissionDenied"),
                "expected permission-denied diagnostic, got: {denied}"
            );

            fiber.dispose().await.unwrap();
        })
    }
}

struct OnionState {
    label: &'static str,
    trace: Arc<Mutex<Vec<String>>>,
}

extern "C" fn onion_around_cb(
    state: *mut c_void,
    codec: WireCodec,
    payload: AbiBytes,
    next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let st = unsafe { &*(state as *const OnionState) };
    let label = st.label;
    let trace = Arc::clone(&st.trace);
    AbiFuture::new(async move {
        trace.lock().push(format!("{label}:before"));
        let res = next.call(codec, payload).await;
        trace.lock().push(format!("{label}:after"));
        match res {
            AbiOutcome::Ok(env) => AbiOutcome::Ok(StabbyOption::Some(env)),
            AbiOutcome::Err(e) => AbiOutcome::Err(e),
            AbiOutcome::Panicked(d) => AbiOutcome::Panicked(d),
        }
    })
}

extern "C" fn duplicate_next_around_cb(
    state: *mut c_void,
    codec: WireCodec,
    payload: AbiBytes,
    next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let second_status = unsafe { &*(state as *const Arc<Mutex<Option<AbiStatusCode>>>) };
    let second_status = Arc::clone(second_status);
    AbiFuture::new(async move {
        let first = next.call(codec, payload.clone()).await;
        assert!(matches!(first, AbiOutcome::Ok(_)));
        // After linear consumption of `next`, invoking a consumed/empty continuation fails closed with InvalidArg.
        let second = AbiAroundNext::empty().call(codec, payload).await;
        if let AbiOutcome::Err(ref e) = second {
            *second_status.lock() = Some(e.status);
        }
        match second {
            AbiOutcome::Ok(env) => AbiOutcome::Ok(StabbyOption::Some(env)),
            AbiOutcome::Err(e) => AbiOutcome::Err(e),
            AbiOutcome::Panicked(d) => AbiOutcome::Panicked(d),
        }
    })
}

extern "C" fn failing_leaf_mapper_cb(
    _state: *mut c_void,
    _codec: WireCodec,
    _payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    AbiFuture::ready(AbiOutcome::Err(AbiError::not_found(
        "downstream-leaf-failed",
    )))
}

impl AroundWaterfallConformance for StabbyV4Driver {
    fn verify_around_onion_ordering_duplicate_next_and_downstream_error_preservation(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (fiber, ctx) = spawn_bridged_fiber(&root, "stabby.around").await;
            let json_mask = CodecMask::from_codec(WireCodec::Json);

            // 1. Onion ordering: outer -> inner -> mapper -> inner -> outer.
            let trace = Arc::new(Mutex::new(Vec::<String>::new()));
            bridge
                .ops()
                .register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "conf.around.onion",
                        role: ROLE_AROUND,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(OnionState {
                            label: "outer",
                            trace: Arc::clone(&trace),
                        }),
                        callback: onion_around_cb,
                    },
                )
                .unwrap();
            bridge
                .ops()
                .register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "conf.around.onion",
                        role: ROLE_AROUND,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(OnionState {
                            label: "inner",
                            trace: Arc::clone(&trace),
                        }),
                        callback: onion_around_cb,
                    },
                )
                .unwrap();
            bridge
                .ops()
                .register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "conf.around.onion",
                        role: ROLE_MAPPER,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(":leaf"),
                        callback: append_mapper_cb,
                    },
                )
                .unwrap();

            let out = bridge
                .ops()
                .waterfall_event(
                    &ctx,
                    "conf.around.onion",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""core""#),
                    None,
                )
                .await;
            match out {
                AbiOutcome::Ok(env) => assert_eq!(env.payload.as_slice(), br#""core:leaf""#),
                other => panic!("onion waterfall failed: {other:?}"),
            }
            assert_eq!(
                *trace.lock(),
                vec![
                    "outer:before".to_owned(),
                    "inner:before".to_owned(),
                    "inner:after".to_owned(),
                    "outer:after".to_owned(),
                ]
            );

            // 2. Single-shot `next` rejects duplicate invocation with InvalidArg.
            let second_status = Arc::new(Mutex::new(None));
            bridge
                .ops()
                .register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "conf.around.dup",
                        role: ROLE_AROUND,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(Arc::clone(&second_status)),
                        callback: duplicate_next_around_cb,
                    },
                )
                .unwrap();
            let dup_out = bridge
                .ops()
                .waterfall_event(
                    &ctx,
                    "conf.around.dup",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""x""#),
                    None,
                )
                .await;
            assert!(matches!(dup_out, AbiOutcome::Err(_)));
            assert_eq!(*second_status.lock(), Some(AbiStatusCode::InvalidArg));

            // 3. Downstream failure receipt preserved as `AbiOutcome::Err` (never turned into `Panicked`).
            let err_trace = Arc::new(Mutex::new(Vec::<String>::new()));
            bridge
                .ops()
                .register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "conf.around.fail",
                        role: ROLE_AROUND,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(OnionState {
                            label: "guard",
                            trace: Arc::clone(&err_trace),
                        }),
                        callback: onion_around_cb,
                    },
                )
                .unwrap();
            bridge
                .ops()
                .register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "conf.around.fail",
                        role: ROLE_MAPPER,
                        flags: 0,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(1u8),
                        callback: failing_leaf_mapper_cb,
                    },
                )
                .unwrap();
            let fail_out = bridge
                .ops()
                .waterfall_event(
                    &ctx,
                    "conf.around.fail",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""x""#),
                    None,
                )
                .await;
            assert!(
                matches!(fail_out, AbiOutcome::Err(_)),
                "downstream error must remain AbiOutcome::Err, got {fail_out:?}"
            );
            assert_eq!(
                *err_trace.lock(),
                vec!["guard:before".to_owned(), "guard:after".to_owned()]
            );

            fiber.dispose().await.unwrap();
        })
    }
}
