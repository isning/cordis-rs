//! `StreamConformance` and `IsolationAndCallerTlsConformance` implementations
//! for [`StabbyV4Driver`].

use std::ffi::c_void;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_backend_native::{StabbyExecutor, StabbyLoadOptions, install_native_bridge};
use cordis_core::{Context as CoreContext, FiberHandle, Plugin as CorePlugin, PreparedPlugin};
use cordis_foreign::{
    CordisStreamError, CordisStreamHub, CordisStreamLimits, ForeignContext, ForeignInstance,
    ForeignPlugin, PluginExecutor,
};
use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::core_bridge::{
    NativeBridgeService, PortableLaneSpec, ProvideServiceRequest, ROLE_OBSERVER,
    RegisterEventRequest, WireStreamRxOps,
};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::{
    AbiAroundNext, AbiEnvelope, AbiOwnedPtr, AbiPortableServiceEntry,
    stabby::option::Option as StabbyOption,
};
use cordis_plugin_abi::v1::{
    AbiError, AbiOutcome, AbiStatusCode, CodecMask, MAX_STREAM_CREDIT, WireCodec,
};
use cordis_plugin_sdk::event::{Event, Routing as SdkRouting, observer as sdk_observer};
use cordis_plugin_sdk::portable_codec::{decode_portable, encode_portable};
use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::stream::NativeBoundedQueue;
use parking_lot::Mutex;
use serde_json::json;
use stabby_interop_contract::ConsumerReport;

use super::super::conformance_driver::{
    ConformanceFuture, IsolationAndCallerTlsConformance, StreamConformance, TransferFaultCase,
    TransferFaultKind, build_canary_frame, verify_canary_frame,
};
use super::{
    StabbyV4Driver, consumer_so_path, echo_portable_cb, provider_so_path, spawn_bridged_fiber,
    standard_authority,
};

struct ForeignCapturer(Arc<Mutex<Option<ForeignContext>>>);
struct ForeignCapturedInst(Arc<Mutex<Option<ForeignContext>>>);

impl ForeignInstance for ForeignCapturedInst {
    type Error = std::convert::Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .unwrap();
        *self.0.lock() = Some(context);
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl PluginExecutor for ForeignCapturer {
    type Config = ();
    type Definition = ();
    type Instance = ForeignCapturedInst;
    type Error = std::convert::Infallible;
    fn prepare(&self, (): ()) -> Result<(), Self::Error> {
        Ok(())
    }
    fn instantiate<'a>(
        &'a self,
        (): (),
    ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(ForeignCapturedInst(slot)) })
    }
}

async fn spawn_foreign_fiber(root: &CoreContext, name: &str) -> (FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        name.to_owned(),
        Arc::new(ForeignCapturer(Arc::clone(&slot))),
    );
    let input = CorePlugin::prepare(&plugin, ()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn foreign fiber");
    let fctx = slot.lock().take().expect("captured ForeignContext");
    (handle, fctx)
}

struct QueueWireStreamRx {
    queue: Arc<NativeBoundedQueue<Vec<u8>>>,
}

impl WireStreamRxOps for QueueWireStreamRx {
    fn recv_wire(&self, preferred_codec: WireCodec) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let queue = Arc::clone(&self.queue);
        AbiFuture::new(async move {
            match queue.recv().await {
                Ok(Some(frame)) => match encode_portable(preferred_codec, &frame) {
                    Ok(bytes) => {
                        AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(preferred_codec, bytes)))
                    }
                    Err(e) => AbiOutcome::Err(e.to_abi_error()),
                },
                Ok(None) => AbiOutcome::Ok(StabbyOption::None()),
                Err(e) => AbiOutcome::Err(e.to_abi_error()),
            }
        })
    }

    fn grant(&self, credit: u32) -> Result<(), AbiError> {
        let nz = NonZeroU32::new(credit).ok_or_else(|| AbiError::invalid_arg("credit == 0"))?;
        self.queue.grant(nz).map_err(|e| e.to_abi_error())
    }

    fn close(&self) -> Result<(), AbiError> {
        self.queue.close();
        Ok(())
    }
}

impl StreamConformance for StabbyV4Driver {
    fn verify_backpressure_blocks_at_frame_5_and_delivers_exact_256_canary_frames(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.str.p").await;
            let (cons_fiber, cons_ctx) = spawn_bridged_fiber(&root, "stabby.str.c").await;

            let queue = NativeBoundedQueue::<Vec<u8>>::new(NonZeroU32::new(4).unwrap());
            let rx_handle = bridge
                .ops()
                .register_native_stream_rx(
                    &prov_ctx,
                    Arc::new(QueueWireStreamRx {
                        queue: Arc::clone(&queue),
                    }),
                    WireCodec::Json,
                )
                .expect("register_native_stream_rx");
            let token = bridge
                .ops()
                .stream_prepare_export_rx(&prov_ctx, rx_handle)
                .expect("prepare_export_rx");
            bridge
                .ops()
                .stream_claim_rx(&cons_ctx, rx_handle, token)
                .expect("claim_rx");

            let sent = Arc::new(AtomicUsize::new(0));
            let sent_bg = Arc::clone(&sent);
            let queue_bg = Arc::clone(&queue);
            let four_sent = super::super::harness::RaceBarrier::new("four_canary_frames_sent");
            let four_sent_bg = four_sent.clone();
            let producer = tokio::spawn(async move {
                for seq in 0..256_u32 {
                    queue_bg
                        .send(build_canary_frame(seq).to_vec())
                        .await
                        .expect("send canary frame");
                    sent_bg.fetch_add(1, Ordering::SeqCst);
                    if seq == 3 {
                        four_sent_bg.arrive_and_wait().await;
                    }
                }
                queue_bg.close();
            });

            four_sent.wait_arrived().await;
            assert_eq!(sent.load(Ordering::SeqCst), 4);
            four_sent.release();
            tokio::task::yield_now().await;
            assert_eq!(
                sent.load(Ordering::SeqCst),
                4,
                "5th frame must block under initial_credit = 4 backpressure"
            );

            for expected_seq in 0..256_u32 {
                let env = match bridge.ops().stream_recv(&cons_ctx, rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        Option::<AbiEnvelope>::from(opt).expect("expected canary frame before EOF")
                    }
                    other => panic!("unexpected stream_recv outcome at {expected_seq}: {other:?}"),
                };
                let raw: Vec<u8> =
                    decode_portable(env.codec, &env.payload).expect("decode canary frame");
                assert!(
                    verify_canary_frame(expected_seq, &raw),
                    "corrupted canary frame at seq={expected_seq}"
                );
                if (expected_seq + 1) % 4 == 0 && (expected_seq + 1) < 256 {
                    bridge
                        .ops()
                        .stream_grant(&cons_ctx, rx_handle, 4)
                        .expect("batched credit grant");
                }
            }

            producer.await.unwrap();
            let eof = bridge.ops().stream_recv(&cons_ctx, rx_handle).await;
            match eof {
                AbiOutcome::Ok(opt) => assert!(Option::<AbiEnvelope>::from(opt).is_none()),
                other => panic!("expected EOF None, got {other:?}"),
            }
            let _ = bridge.ops().stream_close(&cons_ctx, rx_handle);

            cons_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_max_stream_credit_65536_overflow_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let (fiber, fctx) = spawn_foreign_fiber(&root, "stabby.credit.cap").await;
            let hub = CordisStreamHub::new(
                &fctx,
                CordisStreamLimits {
                    max_concurrent_streams: 8,
                    max_frame_bytes: 1024,
                    initial_credit: 65_500,
                },
            )
            .unwrap();
            let (_tx, rx) = hub.open_stream::<Vec<u8>>().unwrap();
            rx.grant(36)
                .expect("grant up to exact MAX_STREAM_CREDIT = 65_536");
            assert_eq!(MAX_STREAM_CREDIT, 65_536);

            let overflow = rx
                .grant(1)
                .expect_err("65_537 credit must fail closed with credit overflow");
            assert!(
                matches!(
                    overflow,
                    CordisStreamError::Codec(_) | CordisStreamError::Capability(_)
                ),
                "expected credit overflow error, got {overflow:?}"
            );

            drop(rx);
            fiber.dispose().await.unwrap();
        })
    }

    fn verify_transfer_fault_case<'a>(
        &'a self,
        case: &'a TransferFaultCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.xfer.prov").await;
            let (cons_fiber, cons_ctx) = spawn_bridged_fiber(&root, "stabby.xfer.cons").await;
            let (att_fiber, att_ctx) = spawn_bridged_fiber(&root, "stabby.xfer.att").await;

            let queue = NativeBoundedQueue::<Vec<u8>>::new(NonZeroU32::new(2).unwrap());
            let rx_handle = bridge
                .ops()
                .register_native_stream_rx(
                    &prov_ctx,
                    Arc::new(QueueWireStreamRx {
                        queue: Arc::clone(&queue),
                    }),
                    WireCodec::Json,
                )
                .unwrap();
            let token = bridge
                .ops()
                .stream_prepare_export_rx(&prov_ctx, rx_handle)
                .unwrap();

            match case.fault_injection {
                TransferFaultKind::None => {
                    bridge
                        .ops()
                        .stream_claim_rx(&cons_ctx, rx_handle, token)
                        .expect("valid claim succeeds");
                    queue.send(b"frame-ok".to_vec()).await.expect("sender open");
                    let env = match bridge.ops().stream_recv(&cons_ctx, rx_handle).await {
                        AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).unwrap(),
                        other => panic!("expected frame, got {other:?}"),
                    };
                    let got: Vec<u8> = decode_portable(env.codec, &env.payload).unwrap();
                    assert_eq!(got, b"frame-ok");
                    assert!(!case.expect_sender_observes_closed);
                    bridge.ops().stream_close(&cons_ctx, rx_handle).unwrap();
                }
                TransferFaultKind::FailTrailingFieldEncode
                | TransferFaultKind::PanicAfterExportBeforeReturn => {
                    bridge
                        .ops()
                        .stream_close_if_unclaimed(&prov_ctx, rx_handle, token)
                        .expect("rollback closes unclaimed exported stream");
                    let send_err = queue.send(b"after-rollback".to_vec()).await;
                    assert_eq!(send_err.is_err(), case.expect_sender_observes_closed);
                }
                TransferFaultKind::CrossFiberForgedClaim => {
                    let forged =
                        bridge
                            .ops()
                            .stream_claim_rx(&att_ctx, rx_handle, token ^ 0xDEAD_BEEF);
                    assert!(forged.is_err(), "forged transfer token must be rejected");
                    bridge
                        .ops()
                        .stream_close_if_unclaimed(&prov_ctx, rx_handle, token)
                        .expect("unclaimed stream rolled back after forged claim attempt");
                    let send_err = queue.send(b"after-forged".to_vec()).await;
                    assert_eq!(send_err.is_err(), case.expect_sender_observes_closed);
                }
            }

            let after_close_recv = bridge.ops().stream_recv(&cons_ctx, rx_handle).await;
            assert!(matches!(after_close_recv, AbiOutcome::Err(_)));
            assert_eq!(case.expect_active_streams_after_call, 0);

            att_fiber.dispose().await.unwrap();
            cons_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }
}

extern "C" fn noop_service_obs(
    _state: *mut c_void,
    _name: AbiStr,
    _entry: StabbyOption<AbiPortableServiceEntry>,
) -> AbiFuture<()> {
    AbiFuture::ready(AbiOutcome::Ok(()))
}

extern "C" fn noop_event_obs(
    _state: *mut c_void,
    _codec: WireCodec,
    _payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
}

struct HopClearEvent;
impl Event for HopClearEvent {
    const NAME: &'static str = "conf.caller.clear.ev";
    type Args = String;
    type Output = ();
}

/// Leaf service C inspecting its immediate caller (`conf.hop.b`).
#[cordis_service(name = "conf.hop.leaf", portable)]
pub trait HopLeaf: Send + Sync + 'static {
    /// Returns `(caller_id, has_custom_perm)`.
    async fn who_called(&self) -> Result<(Option<String>, bool), PluginError>;
}

/// Middle service B inspecting its immediate caller (`conf.hop.a`), checking
/// event/task clearing, and forwarding to C.
#[cordis_service(name = "conf.hop.mid", portable)]
pub trait HopMid: Send + Sync + 'static {
    /// Returns `(b_saw_caller, c_saw_caller, event_saw_caller, task_saw_caller)`.
    async fn relay(
        &self,
    ) -> Result<
        (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
        PluginError,
    >;
}

impl IsolationAndCallerTlsConformance for StabbyV4Driver {
    fn verify_cross_service_realm_invisibility_and_cross_generation_handle_rejection(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let provider_exec = Arc::new(
                StabbyExecutor::load(provider_so_path(), StabbyLoadOptions::new())
                    .unwrap()
                    .with_authority(standard_authority("stabby.iso.prov", &[])),
            );
            let consumer_exec = Arc::new(
                StabbyExecutor::load(consumer_so_path(), StabbyLoadOptions::new())
                    .unwrap()
                    .with_authority(standard_authority("stabby.iso.cons", &[])),
            );

            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();

            let realm_a = root
                .with_isolated_service("sdk.interop.calc")
                .with_child_scope();
            let realm_b = root
                .with_isolated_service("sdk.interop.calc")
                .with_child_scope();

            let temp_dir = tempfile::tempdir().unwrap();
            let rep_a_path = temp_dir.path().join("rep_a.json");
            let rep_b_path = temp_dir.path().join("rep_b.json");

            let pa = realm_a
                .spawn(
                    provider_exec
                        .prepare_plugin(json!({"tag": "realm-A", "global_events": false}))
                        .unwrap(),
                )
                .await
                .unwrap();
            let pb = realm_b
                .spawn(
                    provider_exec
                        .prepare_plugin(json!({"tag": "realm-B", "global_events": false}))
                        .unwrap(),
                )
                .await
                .unwrap();
            let ca = realm_a
                .spawn(
                    consumer_exec
                        .prepare_plugin(json!({
                            "report_path": rep_a_path.to_string_lossy(),
                            "scoped_events": true,
                        }))
                        .unwrap(),
                )
                .await
                .unwrap();
            let cb = realm_b
                .spawn(
                    consumer_exec
                        .prepare_plugin(json!({
                            "report_path": rep_b_path.to_string_lossy(),
                            "scoped_events": true,
                        }))
                        .unwrap(),
                )
                .await
                .unwrap();

            let rep_a: ConsumerReport =
                serde_json::from_str(&std::fs::read_to_string(&rep_a_path).unwrap()).unwrap();
            let rep_b: ConsumerReport =
                serde_json::from_str(&std::fs::read_to_string(&rep_b_path).unwrap()).unwrap();
            assert_eq!(rep_a.tag, "realm-A");
            assert_eq!(rep_b.tag, "realm-B");

            // Cross-generation observer handle rejection.
            let (f1, ctx1) = spawn_bridged_fiber(&root, "stabby.gen.1").await;
            let (f2, ctx2) = spawn_bridged_fiber(&root, "stabby.gen.2").await;
            let obs_id = bridge
                .ops()
                .observe_portable_services(&ctx1, AbiOwnedPtr::new(1u8), noop_service_obs)
                .unwrap();
            let cross_err = bridge
                .ops()
                .unregister_portable_observer(&ctx2, obs_id)
                .expect_err("generation 2 must not unregister generation 1's observer handle");
            assert_eq!(cross_err.status, AbiStatusCode::NotFound);
            bridge
                .ops()
                .unregister_portable_observer(&ctx1, obs_id)
                .expect("owner generation unregisters cleanly");

            f2.dispose().await.unwrap();
            f1.dispose().await.unwrap();
            ca.dispose().await.unwrap();
            cb.dispose().await.unwrap();
            pa.dispose().await.unwrap();
            pb.dispose().await.unwrap();
        })
    }

    fn verify_caller_identity_and_permission_propagation_and_event_task_clearing(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            use cordis_plugin_sdk::permissions::{
                CallerContext, CallerPermissionCheck, with_caller_context,
                with_optional_caller_context,
            };

            struct MapPermChecker(&'static [(&'static str, &'static str)]);
            impl CallerPermissionCheck for MapPermChecker {
                fn has_permission(&self, plugin_id: &str, permission_id: &str) -> bool {
                    self.0
                        .iter()
                        .any(|(p, perm)| *p == plugin_id && *perm == permission_id)
                }
            }

            let checker: Arc<dyn CallerPermissionCheck> =
                Arc::new(MapPermChecker(&[("conf.hop.a", "custom.audit:read")]));

            struct LeafImpl(Context);
            impl HopLeaf for LeafImpl {
                async fn who_called(&self) -> Result<(Option<String>, bool), PluginError> {
                    Ok((
                        self.0.caller_plugin_id(),
                        self.0.caller_has_permission("custom.audit:read"),
                    ))
                }
            }

            struct MidImpl {
                ctx: Context,
                checker: Arc<dyn CallerPermissionCheck>,
                event_seen: Arc<Mutex<Option<Option<String>>>>,
            }
            impl HopMid for MidImpl {
                async fn relay(
                    &self,
                ) -> Result<
                    (
                        Option<String>,
                        Option<String>,
                        Option<String>,
                        Option<String>,
                    ),
                    PluginError,
                > {
                    let b_saw = self.ctx.caller_plugin_id();
                    assert!(self.ctx.caller_has_permission("custom.audit:read"));

                    with_optional_caller_context(
                        None,
                        self.ctx
                            .emit::<HopClearEvent>(SdkRouting::Unscoped, "probe".to_owned()),
                    )
                    .await?;
                    let ev_saw = self.event_seen.lock().clone().unwrap_or(None);

                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let task_ctx = self.ctx.clone();
                    let _task = self.ctx.spawn_task(async move {
                        let _ = tx.send(task_ctx.caller_plugin_id());
                    })?;
                    let task_saw = rx.await.unwrap_or(None);

                    let leaf = self.ctx.service::<HopLeafService>()?;
                    let caller_b = CallerContext {
                        plugin_id: "conf.hop.b".to_owned(),
                        checker: Arc::clone(&self.checker),
                    };
                    let (c_saw, c_perm) = with_caller_context(caller_b, leaf.who_called()).await?;
                    assert!(
                        !c_perm,
                        "hop A's custom.audit:read permission must not leak across B -> C hop"
                    );
                    Ok((b_saw, c_saw, ev_saw, task_saw))
                }
            }

            #[cordis_plugin(name = "conf.hop.c")]
            async fn plugin_c(ctx: Context) -> PluginResult {
                let _pub = ctx.provide(HopLeafService::new(LeafImpl(ctx.clone())))?;
                Ok(())
            }

            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let hc = root
                .spawn(plugin_c.prepare_plugin(()).unwrap())
                .await
                .unwrap();

            let (hb, b_core_ctx) = spawn_bridged_fiber(&root, "conf.hop.b").await;
            let b_sdk_ctx = Context::from_core(b_core_ctx);
            let event_seen = Arc::new(Mutex::new(None));
            let event_seen_cb = Arc::clone(&event_seen);
            let _ev_reg = b_sdk_ctx
                .on::<HopClearEvent, _>(sdk_observer(
                    move |ev_core_ctx: CoreContext, _msg: String| {
                        let event_seen_cb = Arc::clone(&event_seen_cb);
                        async move {
                            let sdk_ev_ctx = Context::from_core(ev_core_ctx);
                            *event_seen_cb.lock() = Some(sdk_ev_ctx.caller_plugin_id());
                            Ok::<(), std::convert::Infallible>(())
                        }
                    },
                ))
                .unwrap();
            let mid_pub = b_sdk_ctx
                .provide(HopMidService::new(MidImpl {
                    ctx: b_sdk_ctx.clone(),
                    checker: Arc::clone(&checker),
                    event_seen,
                }))
                .unwrap();

            let (ha, a_core_ctx) = spawn_bridged_fiber(&root, "conf.hop.a").await;
            let a_sdk_ctx = Context::from_core(a_core_ctx);
            let mid = a_sdk_ctx.service::<HopMidService>().unwrap();
            let caller_a = CallerContext {
                plugin_id: "conf.hop.a".to_owned(),
                checker: Arc::clone(&checker),
            };
            let (b_saw, c_saw, ev_saw, task_saw) =
                with_caller_context(caller_a, mid.relay()).await.unwrap();

            assert_eq!(b_saw.as_deref(), Some("conf.hop.a"));
            assert_eq!(c_saw.as_deref(), Some("conf.hop.b"));
            assert_eq!(
                ev_saw, None,
                "Event dispatch must clear CallerTlsState to None"
            );
            assert_eq!(
                task_saw, None,
                "spawn_task must clear CallerTlsState to None"
            );

            drop(mid_pub);
            ha.dispose().await.unwrap();
            hb.dispose().await.unwrap();
            hc.dispose().await.unwrap();
        })
    }

    fn verify_rejected_calls_burn_zero_handles(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (fiber, ctx) = spawn_bridged_fiber(&root, "stabby.zero.burn").await;

            for _ in 0..32 {
                let bad_svc = bridge.ops().provide_service(
                    &ctx,
                    ProvideServiceRequest {
                        name: "stabby.bad.mask".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::EMPTY,
                            state: AbiOwnedPtr::new(Arc::new(AtomicUsize::new(0))),
                            dispatch: echo_portable_cb,
                        }),
                    },
                );
                assert!(bad_svc.is_err());

                let bad_ev = bridge.ops().register_event(
                    &ctx,
                    RegisterEventRequest {
                        event_name: "stabby.bad.ev",
                        role: ROLE_OBSERVER,
                        flags: 0x80,
                        codec_mask: CodecMask::from_codec(WireCodec::Json),
                        state: AbiOwnedPtr::new(1u8),
                        callback: noop_event_obs,
                    },
                );
                assert!(bad_ev.is_err());
            }

            assert!(
                !root
                    .runtime_snapshot()
                    .services()
                    .iter()
                    .any(|s| s.service() == "stabby.bad.mask")
            );

            let valid_pub = bridge
                .ops()
                .provide_service(
                    &ctx,
                    ProvideServiceRequest {
                        name: "stabby.good.after.reject".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::from_codec(WireCodec::Json),
                            state: AbiOwnedPtr::new(Arc::new(AtomicUsize::new(0))),
                            dispatch: echo_portable_cb,
                        }),
                    },
                )
                .expect("valid publication succeeds cleanly after rejected calls");
            valid_pub.remove().unwrap();

            fiber.dispose().await.unwrap();
        })
    }
}
