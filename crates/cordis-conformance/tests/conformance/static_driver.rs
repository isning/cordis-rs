//! `StaticDriver`: Layer-3 `BackendConformanceDriver` implementation exercising
//! in-process static Rust [`cordis_core::Plugin`] fibers, [`cordis_plugin_sdk`]
//! wire codecs, `CallerTlsState` hop isolation, and `NativeBridgeService`.

use std::borrow::Cow;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_backend_native::install_native_bridge;
use cordis_core::event::{
    ListenerOptions, OpaqueWirePayload, Routing, WireBytes, WireCodecId, WireCodecMask, observer,
};
use cordis_core::logger::{Exporter, LogRecord};
use cordis_core::service::{PortableContract, Service, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedChange, PreparedPlugin};
use cordis_foreign::error_map::{core_psf, map_codec_service_error};
use cordis_foreign::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    PluginExecutor, bind_codec_service, provide_codec_service,
};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::ffi_util::ffi_guard_with;
use cordis_plugin_abi::v1::{
    AbiError, AbiOutcome, AbiStatusCode, BoundaryLimits, ContractFingerprint, WireCodec,
};
use cordis_plugin_sdk::PluginError;
use cordis_plugin_sdk::context::caller_tls::{
    CallerTlsState, HostCallerAuthority, current_caller_tls_state, enter_local_service_hop_async,
    with_caller_tls_state,
};
use parking_lot::Mutex;

use super::conformance_driver::{BackendConformanceDriver, ConformanceFuture, StatusRoundtripCase};
use super::harness::RaceBarrier;

pub struct StaticDriver;

impl StaticDriver {
    pub const fn new() -> Self {
        Self
    }
}

#[derive(Default)]
struct StaticLogCollector {
    messages: Mutex<Vec<String>>,
}

impl Exporter for StaticLogCollector {
    fn export(&self, record: &LogRecord) {
        self.messages.lock().push(record.text().to_owned());
    }
}

#[derive(Clone)]
struct StaticGenerationService {
    generation: usize,
    calls: Arc<AtomicUsize>,
}

impl Service for StaticGenerationService {
    const NAME: &'static str = "static.conf.service";
}

#[derive(Clone)]
struct StaticLifecyclePlugin {
    calls: Arc<AtomicUsize>,
}

impl Plugin for StaticLifecyclePlugin {
    type Config = usize;
    type Input = usize;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("static.conf.lifecycle")
    }

    fn prepare(&self, cfg: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(cfg)
    }

    async fn apply(&self, ctx: Context, generation: &Self::Input) -> Result<(), Self::ApplyError> {
        let auth = HostCallerAuthority::new(77, *generation as u64);
        let observed = with_caller_tls_state(CallerTlsState::Outbound(auth), || {
            enter_local_service_hop_async(None, async { current_caller_tls_state() })
        })
        .await;
        assert_eq!(observed, CallerTlsState::Inbound(auth));

        let _ = ctx
            .provide(Arc::new(StaticGenerationService {
                generation: *generation,
                calls: Arc::clone(&self.calls),
            }))
            .expect("publish static generation service");
        Ok(())
    }
}

struct ContextCapturer(Arc<Mutex<Option<ForeignContext>>>);
struct CapturedInstance(Arc<Mutex<Option<ForeignContext>>>);

impl ForeignInstance for CapturedInstance {
    type Error = Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .expect("bind reentrant portable execution domain");
        *self.0.lock() = Some(context);
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl PluginExecutor for ContextCapturer {
    type Config = ();
    type Definition = ();
    type Instance = CapturedInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate<'a>(
        &'a self,
        (): (),
    ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(CapturedInstance(slot)) })
    }
}

async fn spawn_foreign_context(
    root: &Context,
    label: &'static str,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(label, Arc::new(ContextCapturer(Arc::clone(&slot))));
    let input = plugin.prepare(()).expect("prepare capturer");
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn capturer");
    let ctx = slot.lock().take().expect("captured ForeignContext");
    (handle, ctx)
}

#[derive(Clone)]
struct ParkedStaticPlugin {
    barrier: RaceBarrier,
    exited: Arc<AtomicBool>,
}

impl Plugin for ParkedStaticPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("static.conf.parked")
    }

    fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        struct ExitMark(Arc<AtomicBool>);
        impl Drop for ExitMark {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _mark = ExitMark(Arc::clone(&self.exited));
        self.barrier.arrive_and_wait().await;
        let _ = ctx.provide(Arc::new(StaticGenerationService {
            generation: 99,
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        Ok(())
    }
}

impl BackendConformanceDriver for StaticDriver {
    fn backend_name(&self) -> &'static str {
        "static"
    }

    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let _bridge = install_native_bridge(&root).expect("install native bridge");
            let calls = Arc::new(AtomicUsize::new(0));
            let plugin = StaticLifecyclePlugin {
                calls: Arc::clone(&calls),
            };
            let input = plugin.prepare(1).unwrap();
            let handle = root
                .spawn(PreparedPlugin::from_input(plugin.clone(), input))
                .await
                .expect("spawn static plugin");
            assert_eq!(handle.state(), FiberState::Active);

            let svc_v1 = root
                .try_service::<StaticGenerationService>()
                .expect("v1 service active");
            assert_eq!(svc_v1.generation, 1);
            svc_v1.calls.fetch_add(1, Ordering::SeqCst);

            handle.restart().await.expect("restart static plugin");
            assert_eq!(handle.state(), FiberState::Active);

            let update_input = plugin.prepare(2).unwrap();
            handle
                .update(PreparedChange::from_input::<StaticLifecyclePlugin>(
                    update_input,
                ))
                .await
                .expect("update static plugin");
            assert_eq!(handle.state(), FiberState::Active);

            let svc_v2 = root
                .try_service::<StaticGenerationService>()
                .expect("v2 service active");
            assert_eq!(svc_v2.generation, 2);
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            handle.dispose().await.expect("dispose static plugin");
            assert_eq!(handle.state(), FiberState::Disposed);
            assert!(root.try_service::<StaticGenerationService>().is_err());
        })
    }

    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let barrier = RaceBarrier::new("static_conformance_apply_close_race");
            let exited = Arc::new(AtomicBool::new(false));
            let plugin = ParkedStaticPlugin {
                barrier: barrier.clone(),
                exited: Arc::clone(&exited),
            };
            let spawn_root = root.clone();
            let mut spawn_task = tokio::spawn(async move {
                spawn_root
                    .spawn(PreparedPlugin::from_input(plugin, ()))
                    .await
            });
            barrier.wait_arrived().await;

            spawn_task.abort();
            barrier.release();
            let _ = (&mut spawn_task).await;
            tokio::task::yield_now().await;

            assert!(
                root.try_service::<StaticGenerationService>().is_err(),
                "cancelled static activation must never leave a late service published"
            );
            let _ = exited.load(Ordering::Acquire);
        })
    }

    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let (prov_fiber, prov_ctx) = spawn_foreign_context(&root, "static.fp.prov").await;
            let (call_fiber, call_ctx) = spawn_foreign_context(&root, "static.fp.call").await;

            let prov_contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "static.fp.locked",
                "1.0.0",
                [0x11; 32],
            )
            .unwrap();
            let pub_guard = provide_codec_service(
                &prov_ctx,
                ServiceName::from("static.fp.locked"),
                prov_contract,
                CodecSet::polyglot_default(),
                Some(ContractFingerprint::from_schema("static.fp.locked.v1")),
                |_req: CodecRequest| {
                    Box::pin(async move {
                        Ok(CodecResponse {
                            codec: CodecId::Json,
                            payload: br#"{"ok":true}"#.to_vec(),
                        })
                    })
                },
            )
            .unwrap();

            let wrong_contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "static.fp.locked",
                "1.0.0",
                [0x22; 32],
            )
            .unwrap();
            let err = match bind_codec_service(
                &call_ctx,
                &ServiceName::from("static.fp.locked"),
                &wrong_contract,
                &CodecSet::single(CodecId::Json),
            ) {
                Ok(_) => panic!("mismatched contract schema must fail closed"),
                Err(err) => err,
            };
            assert_eq!(
                map_codec_service_error(&err).status,
                AbiStatusCode::AbiMismatch
            );

            pub_guard.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let root = Context::new();
            let (prov_fiber, prov_ctx) = spawn_foreign_context(&root, "static.status.prov").await;
            let (call_fiber, call_ctx) = spawn_foreign_context(&root, "static.status.call").await;

            let status = case.status;
            let default_code = case.expected_default_code;
            if status != AbiStatusCode::Ok {
                let sdk_err = PluginError::with_status(status, format!("case {}", case.name));
                assert_eq!(sdk_err.status_code(), status);
                assert_eq!(sdk_err.code, default_code);
            }

            let contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "static.status.svc",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();
            let pub_guard = provide_codec_service(
                &prov_ctx,
                ServiceName::from("static.status.svc"),
                contract.clone(),
                CodecSet::single(CodecId::Json),
                None,
                move |req: CodecRequest| {
                    Box::pin(async move {
                        if status == AbiStatusCode::Ok {
                            Ok(CodecResponse {
                                codec: req.codec,
                                payload: br#""ok""#.to_vec(),
                            })
                        } else {
                            Err(core_psf(status, "status roundtrip"))
                        }
                    })
                },
            )
            .unwrap();

            let bound = bind_codec_service(
                &call_ctx,
                &ServiceName::from("static.status.svc"),
                &contract,
                &CodecSet::single(CodecId::Json),
            )
            .unwrap();
            let res = bound.call("check", br#"{}"#.to_vec()).await;
            if status == AbiStatusCode::Ok {
                assert_eq!(res.expect("Ok status succeeds"), br#""ok""#);
            } else {
                let mapped = map_codec_service_error(&res.expect_err("non-Ok status fails"));
                assert_eq!(mapped.status, status);
                assert_eq!(mapped.code.as_str(), default_code);
            }

            pub_guard.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let received = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let received_cb = Arc::clone(&received);
            let obs_reg = root
                .on_wire_with(
                    "static.conf.event",
                    WireCodecMask::from_bits(0x0F),
                    observer(move |_, payload: OpaqueWirePayload| {
                        let received_cb = Arc::clone(&received_cb);
                        async move {
                            received_cb.lock().push(payload.bytes.as_slice().to_vec());
                            Ok::<(), Infallible>(())
                        }
                    }),
                    ListenerOptions::default(),
                )
                .unwrap();

            let collector = Arc::new(StaticLogCollector::default());
            let exp_reg = root.add_exporter(collector.clone()).unwrap();

            root.logger().info("static-driver-log-canary");
            root.emit_wire(
                "static.conf.event",
                Routing::Unscoped,
                OpaqueWirePayload {
                    codec: WireCodecId::from_bit(1).unwrap(),
                    bytes: WireBytes::Shared(Arc::from(&br#"{"hello":"static"}"#[..])),
                    origin_tag: None,
                },
            )
            .await
            .unwrap();

            assert_eq!(
                received.lock().as_slice(),
                &[br#"{"hello":"static"}"#.to_vec()]
            );
            assert!(
                collector
                    .messages
                    .lock()
                    .iter()
                    .any(|m| m.contains("static-driver-log-canary")),
                "expected structured log entry `static-driver-log-canary`"
            );

            let _ = exp_reg.remove();
            obs_reg.remove();
        })
    }

    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let make_nested_json = |depth: usize| -> AbiBytes {
                let mut out = String::with_capacity(depth * 2 + 1);
                for _ in 0..depth {
                    out.push('[');
                }
                out.push('1');
                for _ in 0..depth {
                    out.push(']');
                }
                AbiBytes::from_vec(out.into_bytes())
            };

            let depth_64 = make_nested_json(64);
            let ok_val: serde_json::Value =
                cordis_plugin_sdk::portable_codec::decode_serde_portable(
                    WireCodec::Json,
                    &depth_64,
                )
                .expect("64-level JSON nesting must succeed");
            assert!(ok_val.is_array());

            let depth_65 = make_nested_json(65);
            let err_65 = cordis_plugin_sdk::portable_codec::decode_serde_portable::<
                serde_json::Value,
            >(WireCodec::Json, &depth_65)
            .expect_err("65-level JSON nesting must fail closed");
            assert_eq!(err_65.status_code(), AbiStatusCode::InvalidArg);
        })
    }

    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let huge_msg = "X".repeat(128 * 1024);
            let outcome: AbiOutcome<u32> = ffi_guard_with(
                |diag| {
                    AbiOutcome::Err(AbiError::new(
                        AbiStatusCode::Internal,
                        AbiStatusCode::Internal.default_code(),
                        diag,
                    ))
                },
                || {
                    std::panic::panic_any(huge_msg);
                },
            );
            match outcome {
                AbiOutcome::Err(err) => {
                    assert_eq!(err.status, AbiStatusCode::Internal);
                    assert_eq!(
                        err.message.as_str().len(),
                        BoundaryLimits::DEFAULT.max_error_message_bytes,
                        "oversized panic payload must be truncated to BoundaryLimits::DEFAULT.max_error_message_bytes"
                    );
                }
                AbiOutcome::Ok(v) => panic!("expected contained panic error, got Ok({v})"),
                AbiOutcome::Panicked(msg) => panic!("unexpected Panicked({msg})"),
            }
        })
    }
}
