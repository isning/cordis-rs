//! `StabbyV4Driver`: Layer-3 `BackendConformanceDriver` implementation
//! exercising real `stabby` v4 `cdylib` fixtures, [`StabbyExecutor`],
//! [`HostOwnedAbiBytes`], and [`NativeBridgeService`].

#[path = "stabby_driver_codecs.rs"]
mod stabby_driver_codecs;
#[path = "stabby_driver_events.rs"]
mod stabby_driver_events;
#[path = "stabby_driver_streams_isolation.rs"]
mod stabby_driver_streams_isolation;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use cordis_core::logger::{Exporter, LogRecord};
use cordis_core::{Context as CoreContext, FiberHandle, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{StabbyExecutor, StabbyLoadOptions, install_native_bridge};
use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::core_bridge::{
    CallPortableRequest, NativeBridgeService, PortableLaneSpec, ProvideServiceRequest,
};
use cordis_plugin_abi::ffi_util::ffi_guard;
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiOwnedPtr};
use cordis_plugin_abi::v1::{
    AbiError, AbiOutcome, AbiStatusCode, BoundaryLimits, CodecMask, ContractFingerprint, WireCodec,
};
use parking_lot::Mutex;
use serde_json::json;
use stabby_interop_contract::ConsumerReport;

use super::conformance_driver::{BackendConformanceDriver, ConformanceFuture, StatusRoundtripCase};
use super::harness::RaceBarrier;

#[derive(Default)]
struct LogCollector {
    messages: Mutex<Vec<String>>,
}

impl Exporter for LogCollector {
    fn export(&self, record: &LogRecord) {
        let msg = record.text().to_owned();
        self.messages.lock().push(msg);
    }
}

pub struct StabbyV4Driver;

impl StabbyV4Driver {
    pub const fn new() -> Self {
        Self
    }
}

pub(super) fn build_stabby_fixture(dir_name: &str, crate_stem: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir_name)
        .join("Cargo.toml");
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_TARGET_TMPDIR").map(PathBuf::from))
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/stabby-fixtures")
        });
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--offline", "--locked", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_root)
        .status()
        .expect("invoke cargo build for stabby fixture");
    assert!(
        status.success(),
        "building stabby fixture `{dir_name}` failed"
    );

    let mut target_dir = target_root;
    if let Some(build_target) = std::env::var_os("CARGO_BUILD_TARGET")
        && !build_target.is_empty()
    {
        target_dir.push(build_target);
    }
    target_dir.push("debug");
    let path = target_dir.join(format!("{DLL_PREFIX}{crate_stem}{DLL_SUFFIX}"));
    assert!(path.exists(), "expected cdylib at {}", path.display());
    path
}

pub(super) fn lifecycle_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        build_stabby_fixture("stabby-lifecycle-fixture", "stabby_lifecycle_fixture")
    })
    .clone()
}

pub(super) fn provider_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_stabby_fixture("stabby-provider-fixture", "stabby_provider_fixture"))
        .clone()
}

pub(super) fn consumer_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_stabby_fixture("stabby-consumer-fixture", "stabby_consumer_fixture"))
        .clone()
}

pub(super) fn standard_authority(
    plugin_id: &str,
    extra_allow: &[&str],
) -> Arc<cordis_permissions::PluginAuthority> {
    let allow: std::collections::BTreeSet<String> =
        extra_allow.iter().copied().map(str::to_owned).collect();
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
    .expect("compile standard test authority");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

struct CoreContextCapturer {
    name: String,
    slot: Arc<Mutex<Option<CoreContext>>>,
}

impl Plugin for CoreContextCapturer {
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

pub(super) async fn spawn_bridged_fiber(
    root: &CoreContext,
    name: &str,
) -> (FiberHandle, CoreContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = CoreContextCapturer {
        name: name.to_owned(),
        slot: Arc::clone(&slot),
    };
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, ()))
        .await
        .expect("spawn bridged fiber");
    let core_ctx = slot.lock().take().expect("captured fiber CoreContext");
    (handle, core_ctx)
}

pub(super) extern "C" fn echo_portable_cb(
    state: *mut c_void,
    _method: AbiStr,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    let counter = unsafe { &*(state as *const Arc<AtomicUsize>) };
    counter.fetch_add(1, Ordering::SeqCst);
    AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(codec, payload)))
}

struct StatusProbeState {
    status: AbiStatusCode,
    code: &'static str,
}

extern "C" fn status_probe_cb(
    state: *mut c_void,
    _method: AbiStr,
    codec: WireCodec,
    _payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    let probe = unsafe { &*(state as *const StatusProbeState) };
    if probe.status == AbiStatusCode::Ok {
        AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
            codec,
            AbiBytes::from_slice(br#""ok""#),
        )))
    } else {
        AbiFuture::err(AbiError::new(
            probe.status,
            probe.code,
            format!("probe:{}", probe.code),
        ))
    }
}

extern "C" fn bounded_depth_cb(
    _state: *mut c_void,
    _method: AbiStr,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    let bytes = payload.as_slice().to_vec();
    let ok = match codec {
        WireCodec::Json => check_json_depth(&bytes, 64),
        WireCodec::Cbor => ciborium::from_reader::<serde_json::Value, _>(bytes.as_slice()).is_ok(),
        WireCodec::Rkyv | WireCodec::Postcard => false,
    };
    if ok {
        AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
            codec,
            AbiBytes::from_slice(br#"{"accepted":true}"#),
        )))
    } else {
        AbiFuture::err(AbiError::invalid_arg("nesting depth exceeded 64 levels"))
    }
}

fn check_json_depth(bytes: &[u8], max_depth: usize) -> bool {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for &b in bytes {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    serde_json::from_slice::<serde_json::Value>(bytes).is_ok()
}

extern "C" fn large_panic_dispatch_cb(
    _state: *mut c_void,
    _method: AbiStr,
    _codec: WireCodec,
    _payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    AbiFuture::new(async move {
        let huge = "P".repeat(6_144);
        panic!("oversized-stabby-panic:{huge}");
    })
}

impl BackendConformanceDriver for StabbyV4Driver {
    fn backend_name(&self) -> &'static str {
        "stabby-v4"
    }

    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = Arc::new(
                StabbyExecutor::load(lifecycle_so_path(), StabbyLoadOptions::new())
                    .expect("load stabby lifecycle cdylib"),
            );
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let log_path = temp_dir.path().join("lifecycle.log");

            let root = CoreContext::new();
            let handle = root
                .spawn(
                    executor
                        .prepare_plugin(json!({
                            "label": "gen1",
                            "log_path": log_path.to_string_lossy(),
                        }))
                        .unwrap(),
                )
                .await
                .expect("spawn stabby lifecycle fiber");
            assert_eq!(handle.state(), FiberState::Active);

            handle
                .update(
                    executor
                        .prepare_change(json!({
                            "label": "gen2",
                            "log_path": log_path.to_string_lossy(),
                        }))
                        .unwrap(),
                )
                .await
                .expect("update stabby fiber");
            assert_eq!(handle.state(), FiberState::Active);

            handle.restart().await.expect("restart stabby fiber");
            assert_eq!(handle.state(), FiberState::Active);

            handle.dispose().await.expect("dispose stabby fiber");
            assert_eq!(handle.state(), FiberState::Disposed);

            let log_raw = std::fs::read_to_string(&log_path).unwrap_or_default();
            assert!(log_raw.contains("apply:gen1"), "log={log_raw}");
            assert!(log_raw.contains("effect:gen1"), "log={log_raw}");
            assert!(log_raw.contains("apply:gen2"), "log={log_raw}");
            assert!(log_raw.contains("effect:gen2"), "log={log_raw}");
        })
    }

    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (fiber, fiber_ctx) = spawn_bridged_fiber(&root, "stabby.race.pub").await;

            let barrier = RaceBarrier::new("stabby_late_provide_barrier");
            let after_dispose = RaceBarrier::new("stabby_after_dispose_gate");
            let b_worker = barrier.clone();
            let g_worker = after_dispose.clone();
            let bridge_worker = Arc::clone(&bridge);
            let ctx_worker = fiber_ctx.clone();

            let late_task = tokio::spawn(async move {
                b_worker.arrive_and_wait().await;
                g_worker.arrive_and_wait().await;
                let calls = Arc::new(AtomicUsize::new(0));
                bridge_worker.ops().provide_service(
                    &ctx_worker,
                    ProvideServiceRequest {
                        name: "stabby.late.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::from_codec(WireCodec::Json),
                            state: AbiOwnedPtr::new(calls),
                            dispatch: echo_portable_cb,
                        }),
                    },
                )
            });

            barrier.wait_arrived().await;
            fiber
                .dispose()
                .await
                .expect("dispose fiber while worker parked");
            barrier.release();
            after_dispose.wait_arrived().await;
            after_dispose.release();

            let late_res = late_task.await.unwrap();
            assert!(
                late_res.is_err(),
                "late provide_service after fiber close must fail closed"
            );
            assert!(
                !root
                    .runtime_snapshot()
                    .services()
                    .iter()
                    .any(|s| s.service() == "stabby.late.svc"),
                "closed generation must never publish orphaned services"
            );
        })
    }

    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.fp.prov").await;
            let (call_fiber, call_ctx) = spawn_bridged_fiber(&root, "stabby.fp.call").await;

            let calls = Arc::new(AtomicUsize::new(0));
            let fp_v1 = ContractFingerprint::from_schema("stabby.contract.v1");
            let fp_v2 = ContractFingerprint::from_schema("stabby.contract.v2");

            let pub_handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "stabby.fp.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: Some(fp_v1),
                            codec_mask: CodecMask::from_codec(WireCodec::Json),
                            state: AbiOwnedPtr::new(Arc::clone(&calls)),
                            dispatch: echo_portable_cb,
                        }),
                    },
                )
                .expect("provide fingerprinted service");

            let ok_out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "stabby.fp.svc",
                        contract_fingerprint: Some(fp_v1),
                        codec: WireCodec::Json,
                        method: "ping",
                        payload: AbiBytes::from_slice(br#"{"v":1}"#),
                    },
                )
                .await;
            assert!(matches!(ok_out, AbiOutcome::Ok(_)));
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            let mismatch_out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "stabby.fp.svc",
                        contract_fingerprint: Some(fp_v2),
                        codec: WireCodec::Json,
                        method: "ping",
                        payload: AbiBytes::from_slice(br#"{"v":2}"#),
                    },
                )
                .await;
            match mismatch_out {
                AbiOutcome::Err(err) => assert_eq!(err.status, AbiStatusCode::AbiMismatch),
                other => panic!("expected AbiMismatch on fingerprint mismatch, got {other:?}"),
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            pub_handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.st.prov").await;
            let (call_fiber, call_ctx) = spawn_bridged_fiber(&root, "stabby.st.call").await;

            let pub_handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "stabby.status.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::from_codec(WireCodec::Json),
                            state: AbiOwnedPtr::new(StatusProbeState {
                                status: case.status,
                                code: case.expected_default_code,
                            }),
                            dispatch: status_probe_cb,
                        }),
                    },
                )
                .unwrap();

            let outcome = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "stabby.status.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "probe",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await;

            if case.status == AbiStatusCode::Ok {
                match outcome {
                    AbiOutcome::Ok(env) => assert_eq!(env.payload.as_slice(), br#""ok""#),
                    other => panic!("case `{}` expected Ok, got {other:?}", case.name),
                }
            } else {
                match outcome {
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

            pub_handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let provider_exec = Arc::new(
                StabbyExecutor::load(provider_so_path(), StabbyLoadOptions::new())
                    .unwrap()
                    .with_authority(standard_authority("stabby.conf.prov", &[])),
            );
            let consumer_exec = Arc::new(
                StabbyExecutor::load(consumer_so_path(), StabbyLoadOptions::new())
                    .unwrap()
                    .with_authority(standard_authority("stabby.conf.cons", &[])),
            );

            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let (log_fiber, log_ctx) = spawn_bridged_fiber(&root, "stabby.log.probe").await;
            let collector = Arc::new(LogCollector::default());
            let _exp = log_ctx.add_exporter(collector.clone()).unwrap();
            log_ctx.logger().info("stabby-v4-log-canary");

            let temp_dir = tempfile::tempdir().unwrap();
            let log_path = temp_dir.path().join("obs.log");
            let report_path = temp_dir.path().join("report.json");

            let prov = root
                .spawn(
                    provider_exec
                        .prepare_plugin(json!({
                            "tag": "conf-so",
                            "log_path": log_path.to_string_lossy(),
                            "global_events": false,
                        }))
                        .unwrap(),
                )
                .await
                .unwrap();
            let cons = root
                .spawn(
                    consumer_exec
                        .prepare_plugin(json!({
                            "report_path": report_path.to_string_lossy(),
                            "scoped_events": false,
                        }))
                        .unwrap(),
                )
                .await
                .unwrap();

            let report: ConsumerReport =
                serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
            assert_eq!(report.tag, "conf-so");
            assert_eq!(
                std::fs::read_to_string(&log_path).unwrap().trim(),
                "obs:conf-so:hello"
            );
            assert!(
                collector
                    .messages
                    .lock()
                    .iter()
                    .any(|m| m.contains("stabby-v4-log-canary"))
            );

            cons.dispose().await.unwrap();
            prov.dispose().await.unwrap();
            log_fiber.dispose().await.unwrap();
        })
    }

    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.depth.p").await;
            let (call_fiber, call_ctx) = spawn_bridged_fiber(&root, "stabby.depth.c").await;

            let pub_handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "stabby.depth.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::POLYGLOT,
                            state: AbiOwnedPtr::new(1u8),
                            dispatch: bounded_depth_cb,
                        }),
                    },
                )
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
                        name: "stabby.depth.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "check",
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
                        name: "stabby.depth.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "check",
                        payload: AbiBytes::from_vec(make_json(65)),
                    },
                )
                .await;
            assert!(
                matches!(err_65, AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg)
            );

            pub_handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = Arc::new(
                StabbyExecutor::load(lifecycle_so_path(), StabbyLoadOptions::new()).unwrap(),
            );
            let temp_dir = tempfile::tempdir().unwrap();
            let log_path = temp_dir.path().join("panic.log");
            let root = CoreContext::new();
            let err = root
                .spawn(
                    executor
                        .prepare_plugin(json!({
                            "label": "conf-boom",
                            "log_path": log_path.to_string_lossy(),
                            "mode": "panic",
                        }))
                        .unwrap(),
                )
                .await
                .expect_err("cdylib panic must return structured spawn error");
            assert!(
                err.to_string()
                    .contains("intentional cdylib panic for conf-boom")
            );

            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (prov_fiber, prov_ctx) = spawn_bridged_fiber(&root, "stabby.p4k.p").await;
            let (call_fiber, call_ctx) = spawn_bridged_fiber(&root, "stabby.p4k.c").await;
            let pub_handle = bridge
                .ops()
                .provide_service(
                    &prov_ctx,
                    ProvideServiceRequest {
                        name: "stabby.panic4k.svc".to_owned(),
                        static_native: None,
                        native_abi: None,
                        portable: Some(PortableLaneSpec {
                            contract_fingerprint: None,
                            codec_mask: CodecMask::from_codec(WireCodec::Json),
                            state: AbiOwnedPtr::new(1u8),
                            dispatch: large_panic_dispatch_cb,
                        }),
                    },
                )
                .unwrap();

            let out = bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "stabby.panic4k.svc",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "boom",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await;
            match out {
                AbiOutcome::Err(e) => {
                    assert_eq!(e.status, AbiStatusCode::Internal);
                    assert!(e.message.len() <= BoundaryLimits::DEFAULT.max_error_message_bytes);
                }
                other => panic!("expected Internal error on >4 KiB panic, got {other:?}"),
            }

            struct BombOnDrop;
            impl Drop for BombOnDrop {
                fn drop(&mut self) {
                    panic!("secondary panic inside Drop");
                }
            }
            struct BombPayload(BombOnDrop);
            let fallback = ffi_guard(99_u32, || {
                std::panic::panic_any(BombPayload(BombOnDrop));
            });
            assert_eq!(fallback, 99);

            pub_handle.remove().unwrap();
            call_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }
}
