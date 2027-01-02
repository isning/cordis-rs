//! `WasmComponent040Driver`: Layer-3 `BackendConformanceDriver` and
//! `FullCodecConformance` implementation exercising real Wasmtime Components
//! targeting canonical `cordis:plugin@0.4.0`.

#[path = "wasm_driver_codecs.rs"]
mod wasm_driver_codecs;
#[path = "wasm_driver_events.rs"]
mod wasm_driver_events;
#[path = "wasm_driver_isolation.rs"]
mod wasm_driver_isolation;
#[path = "wasm_driver_streams.rs"]
mod wasm_driver_streams;
#[path = "wasm_driver_wat.rs"]
mod wasm_driver_wat;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cordis_backend_native::install_native_bridge;
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::event::{ListenerOptions, OpaqueWirePayload, observer};
use cordis_core::logger::{Exporter, LogRecord};
use cordis_core::service::{PortableContract, PortableServiceFailure, ServiceName};
use cordis_core::{Context as CoreContext, FiberHandle, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    PluginExecutor, provide_codec_service,
};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{CallPortableRequest, NativeBridgeService};
use cordis_plugin_abi::v1::{
    AbiOutcome, AbiStatusCode, BoundaryLimits, ContractFingerprint, WireCodec,
};
use parking_lot::Mutex;

use super::conformance_driver::{BackendConformanceDriver, ConformanceFuture, StatusRoundtripCase};
use super::harness::RaceBarrier;

#[derive(Default)]
struct WasmLogCollector {
    messages: Mutex<Vec<String>>,
}

impl Exporter for WasmLogCollector {
    fn export(&self, record: &LogRecord) {
        self.messages.lock().push(record.text().to_owned());
    }
}

pub struct WasmComponent040Driver;

impl WasmComponent040Driver {
    pub const fn new() -> Self {
        Self
    }
}

pub(super) fn wasm_authority(
    plugin_id: &str,
    extra_allow: &[&str],
) -> Arc<cordis_permissions::PluginAuthority> {
    let allow: std::collections::BTreeSet<String> = ["event:query", "event:waterfall"]
        .into_iter()
        .chain(extra_allow.iter().copied())
        .map(str::to_owned)
        .collect();
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
        allow,
        ..Default::default()
    };
    let grant = cordis_permissions::PermissionGrant::compile(
        plugin_id,
        &cordis_permissions::PermissionEntitlements::default(),
        None,
        &policy,
        None,
    )
    .expect("compile wasm conformance authority");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

struct BridgedCapturer {
    name: String,
    slot: Arc<Mutex<Option<CoreContext>>>,
}

impl Plugin for BridgedCapturer {
    type Config = ();
    type Input = ();
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::convert::Infallible;

    fn name(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.name)
    }

    fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
        Ok(())
    }

    async fn apply(&self, ctx: CoreContext, (): &()) -> Result<(), Self::ApplyError> {
        *self.slot.lock() = Some(ctx);
        Ok(())
    }
}

pub(super) async fn spawn_bridged_caller(
    root: &CoreContext,
    name: &str,
) -> (FiberHandle, CoreContext) {
    let slot = Arc::new(Mutex::new(None));
    let handle = root
        .spawn(PreparedPlugin::from_input(
            BridgedCapturer {
                name: name.to_owned(),
                slot: Arc::clone(&slot),
            },
            (),
        ))
        .await
        .expect("spawn bridged caller");
    let ctx = slot.lock().take().expect("captured CoreContext");
    (handle, ctx)
}

struct ForeignCapturer(Arc<Mutex<Option<ForeignContext>>>, bool);
struct ForeignCapturedInst(Arc<Mutex<Option<ForeignContext>>>, bool);

impl ForeignInstance for ForeignCapturedInst {
    type Error = std::convert::Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
        if self.1 {
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .unwrap();
        }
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
        let bind = self.1;
        Box::pin(async move { Ok(ForeignCapturedInst(slot, bind)) })
    }
}

pub(super) async fn spawn_foreign_host(
    root: &CoreContext,
    name: &str,
    bind_domain: bool,
) -> (FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        name.to_owned(),
        Arc::new(ForeignCapturer(Arc::clone(&slot), bind_domain)),
    );
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn foreign host");
    let ctx = slot.lock().take().expect("captured ForeignContext");
    (handle, ctx)
}

impl BackendConformanceDriver for WasmComponent040Driver {
    fn backend_name(&self) -> &'static str {
        "wasm-0.4.0"
    }

    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().expect("WasmtimeExecutor");
            let wasm = wasm_driver_wat::build_base_conformance_component(None);
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.conf.lc.call").await;

            let def =
                WasmComponentDefinition::from_bytes("wasm.conf.lc", "wasm.conf.lc", wasm.clone())
                    .unwrap()
                    .with_authority(wasm_authority("wasm.conf.lc", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .expect("spawn wasm 0.4.0 plugin");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(executor.live_store_count(), 1);

            let out1 = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "echo",
                        payload: AbiBytes::from_slice(br#"{"gen":1}"#),
                    },
                )
                .await;
            assert!(
                matches!(out1, AbiOutcome::Ok(ref e) if e.payload.as_slice() == br#"{"gen":1}"#)
            );

            handle.restart().await.expect("restart wasm 0.4.0 plugin");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(executor.live_store_count(), 1);

            let next_def =
                WasmComponentDefinition::from_bytes("wasm.conf.lc", "wasm.conf.lc", wasm)
                    .unwrap()
                    .with_config(CodecId::Json, vec![0])
                    .with_authority(wasm_authority("wasm.conf.lc", &[]));
            handle
                .update(executor.prepare_change(next_def).unwrap())
                .await
                .expect("update wasm 0.4.0 plugin");
            assert_eq!(handle.state(), FiberState::Active);

            let out2 = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "echo",
                        payload: AbiBytes::from_slice(br#"{"gen":3}"#),
                    },
                )
                .await;
            assert!(
                matches!(out2, AbiOutcome::Ok(ref e) if e.payload.as_slice() == br#"{"gen":3}"#)
            );

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
            assert_eq!(handle.state(), FiberState::Disposed);
            assert_eq!(executor.live_store_count(), 0);
            assert!(
                root.runtime_snapshot().services().iter().all(|s| {
                    s.service().starts_with("cordis.internal.")
                        || s.service().starts_with("__cordis/")
                }),
                "expected only internal host services after dispose, got: {:?}",
                root.runtime_snapshot().services()
            );
        })
    }

    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().expect("executor");
            let root = CoreContext::new();
            let (host_fiber, host_ctx) =
                spawn_foreign_host(&root, "wasm.conf.park.host", true).await;

            let barrier = RaceBarrier::new("wasm_040_activate_close_barrier");
            let barrier_svc = barrier.clone();
            let park_contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "host.park",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();
            let park_pub = provide_codec_service(
                &host_ctx,
                ServiceName::new("host.park"),
                park_contract,
                CodecSet::single(CodecId::Json),
                None,
                move |_req: CodecRequest| {
                    let b = barrier_svc.clone();
                    Box::pin(async move {
                        b.arrive_and_wait().await;
                        Ok::<_, PortableServiceFailure>(CodecResponse {
                            codec: CodecId::Json,
                            payload: br#"{"ok":true}"#.to_vec(),
                        })
                    })
                },
            )
            .unwrap();

            let wasm = wasm_driver_wat::build_base_conformance_component(None);
            let def = WasmComponentDefinition::from_bytes("wasm.conf.race", "wasm.conf.race", wasm)
                .unwrap()
                .with_config(CodecId::Json, vec![3])
                .with_authority(wasm_authority("wasm.conf.race", &[]));
            let prepared = executor.prepare(def).unwrap();
            let mut inst = executor.instantiate(prepared).await.unwrap();
            let (guest_fiber, guest_fctx) =
                spawn_foreign_host(&root, "wasm.conf.race.f", false).await;

            {
                let mut act_fut = inst.activate(guest_fctx);
                tokio::select! {
                    _ = &mut act_fut => panic!("activate must park at host.park barrier"),
                    () = barrier.wait_arrived() => {}
                }
            }
            // Dispose the backing generation and close `inst` after cancelled `activate`.
            let closed = Arc::new(AtomicBool::new(false));
            let closed_bg = Arc::clone(&closed);
            guest_fiber.dispose().await.unwrap();
            let close_task = tokio::spawn(async move {
                let _ = inst.close().await;
                closed_bg.store(true, Ordering::Release);
            });
            barrier.release();
            close_task.await.unwrap();
            assert!(closed.load(Ordering::Acquire));
            assert!(
                !root
                    .runtime_snapshot()
                    .services()
                    .iter()
                    .any(|s| s.service() == "wasm.late.svc"),
                "cancelled/closed Wasm generation must never leak late service publication"
            );

            park_pub.remove().unwrap();
            host_fiber.dispose().await.unwrap();
            assert_eq!(executor.live_store_count(), 0);
        })
    }

    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let fp_v1 = ContractFingerprint::from_schema("wasm.040.contract.v1");
            let fp_v2 = ContractFingerprint::from_schema("wasm.040.contract.v2");

            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = wasm_driver_wat::build_base_conformance_component(Some(fp_v1.0.get()));
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.fp.caller").await;

            let def = WasmComponentDefinition::from_bytes("wasm.fp.prov", "wasm.fp.prov", wasm)
                .unwrap()
                .with_authority(wasm_authority("wasm.fp.prov", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let ok_res = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: Some(fp_v1),
                        codec: WireCodec::Json,
                        method: "echo",
                        payload: AbiBytes::from_slice(br#"{"v":1}"#),
                    },
                )
                .await;
            assert!(matches!(ok_res, AbiOutcome::Ok(_)));

            let bad_res = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: Some(fp_v2),
                        codec: WireCodec::Json,
                        method: "echo",
                        payload: AbiBytes::from_slice(br#"{"v":2}"#),
                    },
                )
                .await;
            match bad_res {
                AbiOutcome::Err(e) => assert_eq!(e.status, AbiStatusCode::AbiMismatch),
                other => panic!("expected AbiMismatch, got {other:?}"),
            }

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = wasm_driver_wat::build_base_conformance_component(None);
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.st.caller").await;

            let def = WasmComponentDefinition::from_bytes("wasm.st.prov", "wasm.st.prov", wasm)
                .unwrap()
                .with_authority(wasm_authority("wasm.st.prov", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let mut req = Vec::with_capacity(1 + case.expected_default_code.len());
            req.push(case.raw_u32 as u8);
            req.extend_from_slice(case.expected_default_code.as_bytes());

            let out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "status",
                        payload: AbiBytes::from_vec(req),
                    },
                )
                .await;

            if case.status == AbiStatusCode::Ok {
                match out {
                    AbiOutcome::Ok(env) => assert_eq!(env.payload.as_slice(), br#""ok""#),
                    other => panic!("case `{}` expected Ok, got {other:?}", case.name),
                }
            } else {
                match out {
                    AbiOutcome::Err(err) => {
                        assert_eq!(
                            err.status, case.status,
                            "case `{}` status mismatch",
                            case.name
                        );
                        assert_eq!(
                            err.code.as_str(),
                            case.expected_default_code,
                            "case `{}` code mismatch",
                            case.name
                        );
                    }
                    other => panic!("case `{}` expected Err, got {other:?}", case.name),
                }
            }

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let events = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let events_cb = Arc::clone(&events);
            let obs = root
                .on_wire_with(
                    "wasm.conf.ev",
                    cordis_core::event::WireCodecMask::from_bits(0x0F),
                    observer(move |_, item: OpaqueWirePayload| {
                        let events_cb = Arc::clone(&events_cb);
                        async move {
                            events_cb.lock().push(item.bytes.as_slice().to_vec());
                            Ok::<(), std::convert::Infallible>(())
                        }
                    }),
                    ListenerOptions::default().global(),
                )
                .unwrap();

            let collector = Arc::new(WasmLogCollector::default());
            let exp_reg = root.add_exporter(collector.clone()).unwrap();

            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = wasm_driver_wat::build_base_conformance_component(None);
            let def = WasmComponentDefinition::from_bytes("wasm.emit.log", "wasm.emit.log", wasm)
                .unwrap()
                .with_config(CodecId::Json, vec![2])
                .with_authority(wasm_authority("wasm.emit.log", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            assert_eq!(events.lock().len(), 1);
            assert!(
                collector
                    .messages
                    .lock()
                    .iter()
                    .any(|m| m.contains("wasm-040-log-canary")),
                "expected structured log record containing `wasm-040-log-canary`"
            );

            handle.dispose().await.unwrap();
            let _ = exp_reg.remove();
            obs.remove();
        })
    }

    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = wasm_driver_wat::build_base_conformance_component(None);
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.depth.c").await;

            let def = WasmComponentDefinition::from_bytes("wasm.depth.p", "wasm.depth.p", wasm)
                .unwrap()
                .with_authority(wasm_authority("wasm.depth.p", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let make_json = |depth: usize| -> Vec<u8> {
                let mut s = String::with_capacity(depth * 2 + 1);
                for _ in 0..depth {
                    s.push('[');
                }
                s.push('1');
                for _ in 0..depth {
                    s.push(']');
                }
                s.into_bytes()
            };

            let ok_64 = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "depth",
                        payload: AbiBytes::from_vec(make_json(64)),
                    },
                )
                .await;
            assert!(matches!(ok_64, AbiOutcome::Ok(_)));

            let err_65 = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "depth",
                        payload: AbiBytes::from_vec(make_json(65)),
                    },
                )
                .await;
            assert!(
                matches!(err_65, AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg)
            );

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = wasm_driver_wat::build_base_conformance_component(None);
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.trap.c").await;

            let def = WasmComponentDefinition::from_bytes("wasm.trap.p", "wasm.trap.p", wasm)
                .unwrap()
                .with_authority(wasm_authority("wasm.trap.p", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            // 1. Over-64-KiB error message is bounded cleanly without aborting host.
            let big_err = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "bigerr",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await;
            match big_err {
                AbiOutcome::Err(e) => {
                    assert_eq!(e.status, AbiStatusCode::Internal);
                    assert!(e.message.len() <= BoundaryLimits::DEFAULT.max_error_message_bytes);
                }
                other => panic!("expected bounded Internal error, got {other:?}"),
            }

            // 2. Explicit Wasm `unreachable` trap is contained as `AbiStatusCode::Internal`
            // and increments `ExecutorMetrics::traps_total`.
            let trap_out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wasm.conf.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "trap",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await;
            match trap_out {
                AbiOutcome::Err(e) => assert_eq!(e.status, AbiStatusCode::Internal),
                other => panic!("expected contained trap error, got {other:?}"),
            }
            assert!(executor.metrics().snapshot().traps_total >= 1);

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
            assert_eq!(executor.live_store_count(), 0);
        })
    }
}
