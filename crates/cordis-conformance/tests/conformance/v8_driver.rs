//! `V8Driver`: Layer-3 `BackendConformanceDriver` implementation exercising
//! [`cordis_backend_v8::V8ActorExecutor`] compatibility domains, portable
//! services, contract mismatch rejection, event listeners, and guest fault
//! containment.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_backend_v8::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8CompatibilityDomainOptions,
    V8GuestConfig,
};
use cordis_core::event::{OpaqueWirePayload, QueryOutcome, Routing, WireBytes, WireCodecId};
use cordis_core::logger::{Exporter, LogRecord};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedChange, PreparedPlugin};
use cordis_foreign::error_map::{core_psf, map_codec_service_error};
use cordis_foreign::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    PluginExecutor, bind_codec_service, provide_codec_service,
};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{AbiStatusCode, WireCodec};
use parking_lot::Mutex;

use super::conformance_driver::{BackendConformanceDriver, ConformanceFuture, StatusRoundtripCase};
use super::harness::RaceBarrier;

pub struct V8Driver {
    seq: AtomicUsize,
    shared_domain: Mutex<Option<(V8CompatibilityDomainId, Arc<V8ActorExecutor>)>>,
}

impl V8Driver {
    pub const fn new() -> Self {
        Self {
            seq: AtomicUsize::new(1),
            shared_domain: Mutex::new(None),
        }
    }

    fn ensure_domain(&self) -> (V8CompatibilityDomainId, Arc<V8ActorExecutor>) {
        let mut guard = self.shared_domain.lock();
        if let Some(existing) = guard.as_ref() {
            return existing.clone();
        }
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let id =
            V8CompatibilityDomainId::new(format!("conformance/v8-domain-{n}")).expect("domain id");
        let exec = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                id.clone(),
                V8CompatibilityDomainOptions::default(),
            )
            .expect("start V8 compatibility domain"),
        );
        *guard = Some((id.clone(), Arc::clone(&exec)));
        (id, exec)
    }

    pub async fn shutdown(&self) {
        let taken = self.shared_domain.lock().take();
        if let Some((_, exec)) = taken {
            exec.shutdown().await.expect("shutdown V8 domain");
            let snap = exec.snapshot();
            assert_eq!(snap.terminal(), V8ActorTerminal::Closed);
            assert_eq!(snap.live_instances(), 0);
            assert_eq!(snap.unjoined_actor_threads(), 0);
        }
    }
}

#[derive(Default)]
struct V8LogCollector {
    messages: Mutex<Vec<String>>,
}

impl Exporter for V8LogCollector {
    fn export(&self, record: &LogRecord) {
        self.messages.lock().push(record.text().to_owned());
    }
}

struct HostContextCapturer(Arc<Mutex<Option<ForeignContext>>>);
struct HostCapturedInstance(Arc<Mutex<Option<ForeignContext>>>);

impl ForeignInstance for HostCapturedInstance {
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

impl PluginExecutor for HostContextCapturer {
    type Config = ();
    type Definition = ();
    type Instance = HostCapturedInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate<'a>(
        &'a self,
        (): (),
    ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(HostCapturedInstance(slot)) })
    }
}

async fn spawn_host_foreign_context(
    root: &Context,
    label: &'static str,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(label, Arc::new(HostContextCapturer(Arc::clone(&slot))));
    let input = plugin.prepare(()).expect("prepare host bridge");
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn host bridge");
    let ctx = slot.lock().take().expect("captured ForeignContext");
    (handle, ctx)
}

impl BackendConformanceDriver for V8Driver {
    fn backend_name(&self) -> &'static str {
        "v8"
    }

    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let (domain, v8) = self.ensure_domain();
            let root = Context::new();
            let plugin = ForeignPlugin::new("v8.conf.lifecycle", Arc::clone(&v8));
            let input = Plugin::prepare(
                &plugin,
                V8GuestConfig::portable_service_provider(domain.clone(), "gen-1"),
            )
            .expect("prepare V8 provider");
            let handle = root
                .spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .expect("spawn V8 provider");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(v8.snapshot().live_portable_providers(), 1);

            handle.restart().await.expect("restart V8 provider");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(v8.snapshot().live_portable_providers(), 1);

            let update_plugin = ForeignPlugin::new("v8.conf.lifecycle", Arc::clone(&v8));
            let update_input = Plugin::prepare(
                &update_plugin,
                V8GuestConfig::portable_service_provider(domain, "gen-2"),
            )
            .expect("prepare updated V8 provider");
            handle
                .update(PreparedChange::from_input::<ForeignPlugin<V8ActorExecutor>>(update_input))
                .await
                .expect("update V8 provider");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(v8.snapshot().live_portable_providers(), 1);

            handle.dispose().await.expect("dispose V8 provider");
            assert_eq!(handle.state(), FiberState::Disposed);
            assert_eq!(v8.snapshot().live_portable_providers(), 0);
            assert_eq!(v8.snapshot().live_instances(), 0);
        })
    }

    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let (domain, v8) = self.ensure_domain();
            let root = Context::new();
            let v8_plugin = ForeignPlugin::new("v8.conf.race.peer", Arc::clone(&v8));
            let v8_input = Plugin::prepare(
                &v8_plugin,
                V8GuestConfig::portable_service_provider(domain, "race-peer"),
            )
            .unwrap();
            let v8_handle = root
                .spawn(PreparedPlugin::from_input(v8_plugin, v8_input))
                .await
                .unwrap();

            let (prov_fiber, prov_ctx) = spawn_host_foreign_context(&root, "v8.race.prov").await;
            let (call_fiber, call_ctx) = spawn_host_foreign_context(&root, "v8.race.call").await;

            let barrier = RaceBarrier::new("v8_conformance_close_race");
            let barrier_cb = barrier.clone();
            let exited = Arc::new(AtomicBool::new(false));
            let exited_cb = Arc::clone(&exited);
            let contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "v8.conf.park",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();
            let pub_guard = provide_codec_service(
                &prov_ctx,
                ServiceName::from("v8.conf.park"),
                contract.clone(),
                CodecSet::single(CodecId::Json),
                None,
                move |req: CodecRequest| {
                    let barrier_cb = barrier_cb.clone();
                    let exited_cb = Arc::clone(&exited_cb);
                    Box::pin(async move {
                        barrier_cb.arrive_and_wait().await;
                        exited_cb.store(true, Ordering::Release);
                        Ok(CodecResponse {
                            codec: req.codec,
                            payload: req.payload,
                        })
                    })
                },
            )
            .unwrap();

            let bound = bind_codec_service(
                &call_ctx,
                &ServiceName::from("v8.conf.park"),
                &contract,
                &CodecSet::single(CodecId::Json),
            )
            .unwrap();
            let call_task =
                tokio::spawn(async move { bound.call("park", br#""ok""#.to_vec()).await });
            barrier.wait_arrived().await;

            v8_handle.dispose().await.unwrap();
            barrier.release();
            assert_eq!(call_task.await.unwrap().unwrap(), br#""ok""#);
            assert!(exited.load(Ordering::Acquire));

            pub_guard.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
            assert_eq!(v8.snapshot().live_instances(), 0);
            assert!(
                root.runtime_snapshot()
                    .services()
                    .iter()
                    .all(|s| s.service().starts_with("cordis.internal."))
            );
        })
    }

    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let (domain, v8) = self.ensure_domain();
            let root = Context::new();
            let prov_plugin = ForeignPlugin::new("v8.conf.fp.prov", Arc::clone(&v8));
            let prov_input = Plugin::prepare(
                &prov_plugin,
                V8GuestConfig::portable_service_provider(domain, "fp-prov"),
            )
            .unwrap();
            let prov_handle = root
                .spawn(PreparedPlugin::from_input(prov_plugin, prov_input))
                .await
                .unwrap();

            let published_name = root
                .runtime_snapshot()
                .services()
                .iter()
                .find(|svc| !svc.service().starts_with("cordis.internal."))
                .map(|svc| svc.service().to_owned())
                .expect("V8 portable service published");

            let (call_fiber, call_ctx) = spawn_host_foreign_context(&root, "v8.conf.fp.call").await;
            let wrong_contract = PortableContract::new(
                "cordis.wrong.ns",
                "wrong-pkg",
                published_name.as_str(),
                "9.9.9",
                [0xEE; 32],
            )
            .unwrap();
            let err = match bind_codec_service(
                &call_ctx,
                &ServiceName::new(published_name),
                &wrong_contract,
                &CodecSet::single(CodecId::Json),
            ) {
                Ok(_) => panic!("mismatched contract against V8 provider must fail closed"),
                Err(err) => err,
            };
            assert_eq!(
                map_codec_service_error(&err).status,
                AbiStatusCode::AbiMismatch
            );

            call_fiber.dispose().await.unwrap();
            prov_handle.dispose().await.unwrap();
            assert_eq!(v8.snapshot().live_instances(), 0);
        })
    }

    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let (domain, v8) = self.ensure_domain();
            assert_eq!(v8.snapshot().terminal(), V8ActorTerminal::Running);
            let _ = domain;

            let root = Context::new();
            let (prov_fiber, prov_ctx) = spawn_host_foreign_context(&root, "v8.status.prov").await;
            let (call_fiber, call_ctx) = spawn_host_foreign_context(&root, "v8.status.call").await;

            let status = case.status;
            let default_code = case.expected_default_code;
            let contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "v8.status.svc",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();
            let pub_guard = provide_codec_service(
                &prov_ctx,
                ServiceName::from("v8.status.svc"),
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
                            Err(core_psf(status, "v8 status roundtrip"))
                        }
                    })
                },
            )
            .unwrap();

            let bound = bind_codec_service(
                &call_ctx,
                &ServiceName::from("v8.status.svc"),
                &contract,
                &CodecSet::single(CodecId::Json),
            )
            .unwrap();
            let outcome = bound.call("invoke", br#"{}"#.to_vec()).await;
            if status == AbiStatusCode::Ok {
                assert_eq!(outcome.expect("status Ok succeeds"), br#""ok""#);
            } else {
                let err = map_codec_service_error(&outcome.expect_err("non-Ok status fails"));
                assert_eq!(err.status, status);
                assert_eq!(err.code.as_str(), default_code);
            }

            pub_guard.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let (domain, v8) = self.ensure_domain();
            let root = Context::new();
            let collector = Arc::new(V8LogCollector::default());
            let exp_reg = root.add_exporter(collector.clone()).unwrap();

            let evt_plugin = ForeignPlugin::new("v8.conf.events", Arc::clone(&v8));
            let evt_input = Plugin::prepare(
                &evt_plugin,
                V8GuestConfig::portable_event_query_listener(domain),
            )
            .unwrap();
            let evt_handle = root
                .spawn(PreparedPlugin::from_input(evt_plugin, evt_input))
                .await
                .unwrap();
            assert_eq!(v8.snapshot().live_event_registrations(), 1);

            root.logger().info("v8-driver-log-canary");
            let miss = root
                .query_wire(
                    "v8.conf.unmatched",
                    Routing::Unscoped,
                    OpaqueWirePayload {
                        codec: WireCodecId::from_bit(1).unwrap(),
                        bytes: WireBytes::Shared(Arc::from(&br#"{}"#[..])),
                        origin_tag: None,
                    },
                )
                .await
                .unwrap();
            assert!(!matches!(miss, QueryOutcome::Answer(_)));
            assert!(
                collector
                    .messages
                    .lock()
                    .iter()
                    .any(|m| m.contains("v8-driver-log-canary")),
                "expected structured log entry `v8-driver-log-canary`"
            );

            evt_handle.dispose().await.unwrap();
            let _ = exp_reg.remove();
            assert_eq!(v8.snapshot().live_event_registrations(), 0);
        })
    }

    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let make_nested_json = |depth: usize| -> AbiBytes {
                let mut s = String::with_capacity(depth * 2 + 1);
                for _ in 0..depth {
                    s.push('[');
                }
                s.push('0');
                for _ in 0..depth {
                    s.push(']');
                }
                AbiBytes::from_vec(s.into_bytes())
            };
            let ok_64 = cordis_plugin_sdk::portable_codec::decode_serde_portable::<serde_json::Value>(
                WireCodec::Json,
                &make_nested_json(64),
            );
            assert!(ok_64.is_ok(), "64-deep JSON payload must be accepted");

            let err_65 = cordis_plugin_sdk::portable_codec::decode_serde_portable::<
                serde_json::Value,
            >(WireCodec::Json, &make_nested_json(65))
            .expect_err("65-deep JSON payload must fail closed");
            assert_eq!(err_65.status_code(), AbiStatusCode::InvalidArg);
        })
    }

    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let (domain, v8) = self.ensure_domain();
            let root = Context::new();

            let throw_plugin = ForeignPlugin::new("v8.conf.throw", Arc::clone(&v8));
            let throw_input = Plugin::prepare(&throw_plugin, V8GuestConfig::guest_throw()).unwrap();
            let throw_res = root
                .spawn(PreparedPlugin::from_input(throw_plugin, throw_input))
                .await;
            assert!(
                throw_res.is_err(),
                "guest TypeError during V8 activation must fail closed"
            );
            assert_eq!(
                v8.snapshot().terminal(),
                V8ActorTerminal::Running,
                "contained guest throw must not crash V8 actor thread"
            );

            let healthy_plugin = ForeignPlugin::new("v8.conf.after_throw", Arc::clone(&v8));
            let healthy_input = Plugin::prepare(
                &healthy_plugin,
                V8GuestConfig::portable_service_provider(domain, "healthy-after-throw"),
            )
            .unwrap();
            let healthy_handle = root
                .spawn(PreparedPlugin::from_input(healthy_plugin, healthy_input))
                .await
                .expect("V8 domain must remain healthy after contained guest throw");
            assert_eq!(healthy_handle.state(), FiberState::Active);
            healthy_handle.dispose().await.unwrap();
            assert_eq!(v8.snapshot().live_instances(), 0);
        })
    }
}
