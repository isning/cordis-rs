//! `CAbiV1Driver`: Layer-3 `BackendConformanceDriver` implementation exercising
//! real compiled C shared libraries loaded through [`CAbiExecutor`].

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use cordis_core::event::{ListenerOptions, OpaqueWirePayload, observer};
use cordis_core::logger::{Exporter, LogRecord};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedChange, PreparedPlugin};
use cordis_executor::error_map::map_codec_service_error;
use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CodecId, CodecRequest, CodecResponse, CodecSet, ForeignContext,
    ForeignInstance, ForeignPlugin, NativeUnloadPolicy, PluginExecutor, StagePolicy,
    bind_codec_service, provide_codec_service,
};
use cordis_plugin_abi::c_abi_v1::{
    OP_CALL_SERVICE, OP_EMIT_EVENT, OP_LOG, OP_PROVIDE_SERVICE, STATUS_ABI_MISMATCH,
    STATUS_CODEC_UNSUPPORTED, STATUS_INVALID_ARG, STATUS_OK, STATUS_UNAVAILABLE,
};
use cordis_plugin_abi::v1::{AbiStatusCode, ContractFingerprint};
use parking_lot::Mutex;

use super::conformance_driver::{BackendConformanceDriver, ConformanceFuture, StatusRoundtripCase};
use super::harness::RaceBarrier;

#[derive(Default)]
struct CapturingExporter {
    records: Mutex<Vec<String>>,
}

impl Exporter for CapturingExporter {
    fn export(&self, record: &LogRecord) {
        let msg = record.text().to_owned();
        self.records.lock().push(msg);
    }
}

pub struct CAbiV1Driver;

impl CAbiV1Driver {
    pub const fn new() -> Self {
        Self
    }

    pub async fn verify_unsupported_capabilities_fail_closed(&self) {
        let so_path = conformance_c_so_path();
        let exec = CAbiExecutor::new();
        let loaded = CAbiExecutor::load_library(
            so_path,
            StagePolicy::StageCopy,
            NativeUnloadPolicy::UnloadOnDrop,
            None,
        )
        .expect("load C conformance .so");
        let root = Context::new();

        for bad_codec in ["rkyv", "postcard"] {
            let req = format!(r#"{{"service":"c.bad.codec","codecs":["{bad_codec}"]}}"#);
            let status =
                run_raw_host_op(&root, &exec, &loaded, OP_PROVIDE_SERVICE, req.as_bytes()).await;
            assert_eq!(
                status, STATUS_CODEC_UNSUPPORTED,
                "C-ABI v1 must reject `{bad_codec}` with STATUS_CODEC_UNSUPPORTED"
            );
        }

        for unexposed_op in [4_u32, 6, 7, 8, 9, 10, 11] {
            let status = run_raw_host_op(&root, &exec, &loaded, unexposed_op, b"{}").await;
            assert_eq!(
                status, STATUS_UNAVAILABLE,
                "C-ABI v1 unexposed opcode {unexposed_op} must return STATUS_UNAVAILABLE"
            );
        }
    }
}

fn standard_authority(plugin_id: &str) -> Arc<cordis_permissions::PluginAuthority> {
    let allow: std::collections::BTreeSet<String> = ["event:query", "event:waterfall"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
        allow,
        ..Default::default()
    };
    let grant = cordis_permissions::PermissionGrant::compile(
        plugin_id,
        &cordis_plugin_abi::v1::PermissionEntitlements::default(),
        None,
        &policy,
        None,
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

fn conformance_c_so_path() -> &'static Path {
    static BUILT: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &BUILT
        .get_or_init(|| {
            let c_src = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t (*cordis_host_call_fn)(
    void *host_ctx,
    uint32_t op,
    const uint8_t *req_ptr,
    size_t req_len,
    uint8_t **out_ptr,
    size_t *out_len
);

typedef struct {
    cordis_host_call_fn host_call;
    void *user_data;
} CordisHostContext;

typedef void (*gate_hook_fn)(void);
static volatile gate_hook_fn g_dispatch_hook = NULL;
static volatile uint32_t g_activations = 0;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT void cordis_set_dispatch_hook(gate_hook_fn fn) {
    g_dispatch_hook = fn;
}

CORDIS_TEST_EXPORT uint32_t cordis_activation_count(void) {
    return g_activations;
}

CORDIS_TEST_EXPORT uint8_t *cordis_alloc(size_t len) {
    return (uint8_t *)malloc(len == 0 ? 1 : len);
}

CORDIS_TEST_EXPORT void cordis_free(uint8_t *ptr, size_t len) {
    (void)len;
    free(ptr);
}

CORDIS_TEST_EXPORT uint32_t cordis_service_dispatch(
    const uint8_t *svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t *req_ptr,
    size_t req_len,
    uint8_t **out_ptr,
    size_t *out_len
) {
    (void)svc_ptr;
    (void)svc_len;
    (void)codec;
    if (req_ptr && req_len >= 9 && memcmp(req_ptr, "\"status:", 8) == 0) {
        uint32_t code = 0;
        for (size_t i = 8; i < req_len && req_ptr[i] >= '0' && req_ptr[i] <= '9'; ++i) {
            code = code * 10 + (uint32_t)(req_ptr[i] - '0');
        }
        if (code != 0) {
            return code;
        }
        const char *ok_json = "\"ok\"";
        size_t n = strlen(ok_json);
        uint8_t *buf = cordis_alloc(n);
        if (!buf) return 9;
        memcpy(buf, ok_json, n);
        *out_ptr = buf;
        *out_len = n;
        return 0;
    }
    if (req_ptr && req_len == 16 && memcmp(req_ptr, "\"fault:oversize\"", 16) == 0) {
        uint8_t *buf = cordis_alloc(8);
        if (!buf) return 9;
        memset(buf, 'X', 8);
        *out_ptr = buf;
        *out_len = 20000000;
        return 0;
    }
    if (req_ptr && req_len == 16 && memcmp(req_ptr, "\"fault:null_ptr\"", 16) == 0) {
        *out_ptr = NULL;
        *out_len = 8;
        return 0;
    }
    if (req_ptr && req_len == 6 && memcmp(req_ptr, "\"park\"", 6) == 0) {
        gate_hook_fn hook = g_dispatch_hook;
        if (hook) hook();
    }
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return 9;
    if (req_len > 0) memcpy(buf, req_ptr, req_len);
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;

    if (!cfg_ptr || cfg_len == 0 || cfg_ptr[0] == 0) {
        g_activations += 1;
        const char *req = "{\"service\":\"c.conf.svc\",\"codecs\":[\"cbor\",\"json\"]}";
        uint32_t st = ctx->host_call(
            ctx->user_data, 1, (const uint8_t *)req, strlen(req), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    if (cfg_ptr[0] == 1) {
        if (cfg_len < 5) return 1;
        uint32_t op = (uint32_t)cfg_ptr[1]
            | ((uint32_t)cfg_ptr[2] << 8)
            | ((uint32_t)cfg_ptr[3] << 16)
            | ((uint32_t)cfg_ptr[4] << 24);
        const uint8_t *p = cfg_len > 5 ? (cfg_ptr + 5) : NULL;
        size_t n = cfg_len - 5;
        uint32_t st = ctx->host_call(ctx->user_data, op, p, n, &out_ptr, &out_len);
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    if (cfg_ptr[0] == 2) {
        const char *ev = "{\"event\":\"c.conf.ev\",\"payload\":{\"ok\":true}}";
        uint32_t st = ctx->host_call(
            ctx->user_data, 3, (const uint8_t *)ev, strlen(ev), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        if (st != 0) return st;
        out_ptr = NULL;
        out_len = 0;
        const char *msg = "c-abi-log-canary";
        st = ctx->host_call(
            ctx->user_data, 5, (const uint8_t *)msg, strlen(msg), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    if (cfg_ptr[0] == 3) {
        gate_hook_fn hook = g_dispatch_hook;
        if (hook) hook();
        const char *req = "{\"service\":\"c.conf.late\",\"codecs\":[\"json\"]}";
        uint32_t st = ctx->host_call(
            ctx->user_data, 1, (const uint8_t *)req, strlen(req), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    return 1;
}
"#;
            let dir = tempfile::tempdir().expect("create C conformance tempdir");
            let src_path = dir.path().join("c_abi_conformance.c");
            let so_path = dir
                .path()
                .join(format!("{DLL_PREFIX}c_abi_conformance{DLL_SUFFIX}"));
            std::fs::write(&src_path, c_src).expect("write C conformance source");
            let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
            let mut cmd = Command::new(cc);
            cmd.current_dir(dir.path()).arg("-shared");
            if !cfg!(windows) {
                cmd.arg("-fPIC");
            }
            cmd.args(["-O2", "-o"]).arg(&so_path).arg(&src_path);
            let out = cmd.output().expect("compile C conformance .so");
            assert!(
                out.status.success(),
                "cc failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let mut perms = std::fs::metadata(&so_path).unwrap().permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&so_path, perms).unwrap();
            (dir, so_path)
        })
        .1
}

async fn run_raw_host_op(
    root: &Context,
    exec: &CAbiExecutor,
    loaded: &Arc<cordis_executor::LoadedCAbiLibrary>,
    op: u32,
    payload: &[u8],
) -> u32 {
    let mut cfg = Vec::with_capacity(5 + payload.len());
    cfg.push(1);
    cfg.extend_from_slice(&op.to_le_bytes());
    cfg.extend_from_slice(payload);
    let def = CAbiDefinition::from_loaded("c.conf.raw", Arc::clone(loaded))
        .with_config_bytes(cfg)
        .with_authority(standard_authority("c.conf.raw"));
    match root.spawn(exec.prepare_plugin(def).unwrap()).await {
        Ok(handle) => {
            handle.dispose().await.expect("dispose raw op instance");
            STATUS_OK
        }
        Err(err) => {
            let msg = err.to_string();
            let marker = "status ";
            let pos = msg
                .find(marker)
                .unwrap_or_else(|| panic!("expected `status <N>` in `{msg}`"));
            msg[pos + marker.len()..]
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|digits| digits.parse::<u32>().ok())
                .unwrap_or_else(|| panic!("failed to parse status code from `{msg}`"))
        }
    }
}

struct ContextCapturer(Arc<Mutex<Option<ForeignContext>>>, bool);
struct CapturedInst(Arc<Mutex<Option<ForeignContext>>>, bool);

impl ForeignInstance for CapturedInst {
    type Error = std::convert::Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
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
    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl PluginExecutor for ContextCapturer {
    type Config = ();
    type Definition = ();
    type Instance = CapturedInst;
    type Error = std::convert::Infallible;
    fn prepare(&self, (): ()) -> Result<(), Self::Error> {
        Ok(())
    }
    fn instantiate<'a>(
        &'a self,
        (): (),
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let slot = Arc::clone(&self.0);
        let bind_domain = self.1;
        Box::pin(async move { Ok(CapturedInst(slot, bind_domain)) })
    }
}

async fn spawn_context_with_domain(
    root: &Context,
    bind_domain: bool,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        "c.conf.caller",
        Arc::new(ContextCapturer(Arc::clone(&slot), bind_domain)),
    );
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn caller fiber");
    let ctx = slot.lock().take().expect("captured ForeignContext");
    (handle, ctx)
}

async fn spawn_caller_context(root: &Context) -> (cordis_core::FiberHandle, ForeignContext) {
    spawn_context_with_domain(root, true).await
}

async fn invoke_c_service_json(
    caller_ctx: &ForeignContext,
    service: &str,
    payload: Vec<u8>,
) -> Result<Vec<u8>, AbiStatusCode> {
    let contract =
        PortableContract::new("cordis.portable", "codec-v1", service, "1.0.0", [0u8; 32])
            .expect("contract");
    let bound = bind_codec_service(
        caller_ctx,
        &ServiceName::new(service),
        &contract,
        &CodecSet::single(CodecId::Json),
    )
    .map_err(|e| map_codec_service_error(&e).status)?;
    bound
        .call("invoke", payload)
        .await
        .map_err(|e| map_codec_service_error(&e).status)
}

impl BackendConformanceDriver for CAbiV1Driver {
    fn backend_name(&self) -> &'static str {
        "c-abi-v1"
    }

    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let so_path = conformance_c_so_path();
            let exec = CAbiExecutor::new();
            let root = Context::new();

            let def = CAbiDefinition::from_path("c.conf.lifecycle", so_path)
                .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
                .with_authority(standard_authority("c.conf.lifecycle"));
            let handle = root
                .spawn(exec.prepare_plugin(def).unwrap())
                .await
                .expect("spawn C conformance plugin");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(exec.live_instance_count(), 1);

            let (caller_fiber, caller_ctx) = spawn_caller_context(&root).await;
            let echoed = invoke_c_service_json(&caller_ctx, "c.conf.svc", br#"{"gen":1}"#.to_vec())
                .await
                .expect("call gen 1");
            assert_eq!(echoed, br#"{"gen":1}"#);

            handle.restart().await.expect("restart C plugin");
            assert_eq!(handle.state(), FiberState::Active);
            assert_eq!(exec.live_instance_count(), 1);

            let update_def = CAbiDefinition::from_path("c.conf.lifecycle", so_path)
                .with_config_bytes(vec![0])
                .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
                .with_authority(standard_authority("c.conf.lifecycle"));
            let as_plugin = exec.plugin("c.conf.lifecycle", cordis_core::InjectSpec::none());
            let change_input = as_plugin.prepare(update_def.into()).unwrap();
            handle
                .update(PreparedChange::from_input::<ForeignPlugin<CAbiExecutor>>(
                    change_input,
                ))
                .await
                .expect("update C plugin");
            assert_eq!(handle.state(), FiberState::Active);

            let echoed_after =
                invoke_c_service_json(&caller_ctx, "c.conf.svc", br#"{"gen":3}"#.to_vec())
                    .await
                    .expect("call after update");
            assert_eq!(echoed_after, br#"{"gen":3}"#);

            caller_fiber.dispose().await.unwrap();
            handle.dispose().await.expect("dispose C plugin");
            assert_eq!(handle.state(), FiberState::Disposed);
            assert_eq!(exec.live_instance_count(), 0);
            assert!(root.runtime_snapshot().services().is_empty());
        })
    }

    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            static PARK_BARRIER: parking_lot::Mutex<Option<RaceBarrier>> =
                parking_lot::Mutex::new(None);
            static DISPATCH_EXITED: AtomicBool = AtomicBool::new(false);
            extern "C" fn park_hook() {
                let b = PARK_BARRIER.lock().clone();
                if let Some(barrier) = b {
                    barrier.arrive_and_wait_blocking();
                }
                DISPATCH_EXITED.store(true, Ordering::Release);
            }

            DISPATCH_EXITED.store(false, Ordering::Release);
            let so_path = conformance_c_so_path();
            let barrier = RaceBarrier::new("c_abi_conformance_close_barrier");
            *PARK_BARRIER.lock() = Some(barrier.clone());

            let direct_lib =
                unsafe { libloading::Library::new(so_path).expect("open conformance .so") };
            unsafe {
                let set_hook: unsafe extern "C" fn(Option<extern "C" fn()>) = *direct_lib
                    .get(b"cordis_set_dispatch_hook\0")
                    .expect("cordis_set_dispatch_hook");
                set_hook(Some(park_hook));
            }

            let exec = CAbiExecutor::new();
            let root = Context::new();
            let def = CAbiDefinition::from_path("c.conf.race", so_path)
                .with_stage_policy(StagePolicy::DirectImmutable)
                .with_unload_policy(NativeUnloadPolicy::RetainMapping)
                .with_authority(standard_authority("c.conf.race"));
            let handle = root.spawn(exec.prepare_plugin(def).unwrap()).await.unwrap();
            let (caller_fiber, caller_ctx) = spawn_caller_context(&root).await;

            let caller_for_task = caller_ctx.clone();
            let call_task = tokio::spawn(async move {
                invoke_c_service_json(&caller_for_task, "c.conf.svc", br#""park""#.to_vec()).await
            });

            barrier.wait_arrived().await;
            let dispose_done = Arc::new(AtomicBool::new(false));
            let dispose_flag = Arc::clone(&dispose_done);
            let dispose_task = tokio::spawn(async move {
                handle.dispose().await.unwrap();
                dispose_flag.store(true, Ordering::Release);
            });
            tokio::task::yield_now().await;
            assert!(!dispose_done.load(Ordering::Acquire));

            barrier.release();
            match call_task.await.unwrap() {
                Ok(reply) => assert_eq!(reply, br#""park""#),
                Err(status) => assert!(
                    matches!(
                        status,
                        AbiStatusCode::Unavailable
                            | AbiStatusCode::Cancelled
                            | AbiStatusCode::Draining
                    ),
                    "unexpected in-flight drain status: {status:?}"
                ),
            }
            dispose_task.await.unwrap();
            assert!(
                DISPATCH_EXITED.load(Ordering::Acquire),
                "dispose() must block until in-flight C dispatch exits"
            );

            // Also verify mid-`activate()` cancellation holds `CAbiInFlightGuard`
            // until `cordis_plugin_entry` returns and prevents late service publication.
            DISPATCH_EXITED.store(false, Ordering::Release);
            let entry_barrier = RaceBarrier::new("c_abi_conformance_entry_cancel_barrier");
            *PARK_BARRIER.lock() = Some(entry_barrier.clone());

            let cancel_def: CAbiDefinition =
                CAbiDefinition::from_path("c.conf.entry_race", so_path)
                    .with_config_bytes(vec![3])
                    .with_stage_policy(StagePolicy::DirectImmutable)
                    .with_unload_policy(NativeUnloadPolicy::RetainMapping)
                    .with_authority(standard_authority("c.conf.entry_race"))
                    .into();
            let prepared_def = exec.prepare(cancel_def).unwrap();
            let mut cancel_inst = exec.instantiate(prepared_def).await.unwrap();
            let (entry_host_fiber, entry_fctx) = spawn_context_with_domain(&root, false).await;
            {
                let mut activate_fut = cancel_inst.activate(entry_fctx);
                tokio::select! {
                    _ = &mut activate_fut => panic!("activate must stay parked at entry_barrier"),
                    () = entry_barrier.wait_arrived() => {}
                }
            }
            let close_done = Arc::new(AtomicBool::new(false));
            let close_flag = Arc::clone(&close_done);
            let close_task = tokio::spawn(async move {
                cancel_inst.close().await.unwrap();
                close_flag.store(true, Ordering::Release);
            });
            tokio::task::yield_now().await;
            assert!(
                !close_done.load(Ordering::Acquire),
                "close() must wait for cancelled in-flight cordis_plugin_entry to exit"
            );
            entry_barrier.release();
            close_task.await.unwrap();
            assert!(DISPATCH_EXITED.load(Ordering::Acquire));

            unsafe {
                let set_hook: unsafe extern "C" fn(Option<extern "C" fn()>) =
                    *direct_lib.get(b"cordis_set_dispatch_hook\0").unwrap();
                set_hook(None);
            }
            *PARK_BARRIER.lock() = None;
            drop(direct_lib);

            entry_host_fiber.dispose().await.unwrap();
            caller_fiber.dispose().await.unwrap();
            assert!(root.runtime_snapshot().services().is_empty());
        })
    }

    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let (host_fiber, host_ctx) = spawn_caller_context(&root).await;
            let contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "host.fp.locked",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();
            let pub_guard = provide_codec_service(
                &host_ctx,
                ServiceName::from("host.fp.locked"),
                contract,
                CodecSet::polyglot_default(),
                Some(ContractFingerprint::from_schema("host.fp.locked.v1")),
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

            let exec = CAbiExecutor::new();
            let loaded = CAbiExecutor::load_library(
                conformance_c_so_path(),
                StagePolicy::StageCopy,
                NativeUnloadPolicy::UnloadOnDrop,
                None,
            )
            .unwrap();
            let status = run_raw_host_op(
                &root,
                &exec,
                &loaded,
                OP_CALL_SERVICE,
                br#"{"service":"host.fp.locked","payload":{}}"#,
            )
            .await;
            assert_eq!(status, STATUS_ABI_MISMATCH);

            pub_guard.remove().unwrap();
            host_fiber.dispose().await.unwrap();
        })
    }

    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let exec = CAbiExecutor::new();
            let root = Context::new();
            let def = CAbiDefinition::from_path("c.conf.status", conformance_c_so_path())
                .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
                .with_authority(standard_authority("c.conf.status"));
            let handle = root.spawn(exec.prepare_plugin(def).unwrap()).await.unwrap();
            let (caller_fiber, caller_ctx) = spawn_caller_context(&root).await;

            let req = format!(r#""status:{}""#, case.raw_u32).into_bytes();
            let result = invoke_c_service_json(&caller_ctx, "c.conf.svc", req).await;
            if case.status == AbiStatusCode::Ok {
                assert_eq!(result.expect("status 0 succeeds"), br#""ok""#);
            } else {
                let err_status = result.expect_err("non-zero status must fail");
                assert_eq!(
                    err_status, case.status,
                    "case `{}`: expected {:?}, got {:?}",
                    case.name, case.status, err_status
                );
            }

            caller_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let events = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let events_cb = Arc::clone(&events);
            let obs_reg = root
                .on_wire_with(
                    "c.conf.ev",
                    cordis_core::event::WireCodecMask::from_bits(0x0F),
                    observer(move |_, item: OpaqueWirePayload| {
                        let events_cb = Arc::clone(&events_cb);
                        async move {
                            events_cb.lock().push(item.bytes.as_slice().to_vec());
                            Ok::<(), std::convert::Infallible>(())
                        }
                    }),
                    ListenerOptions::default(),
                )
                .unwrap();

            let exporter = Arc::new(CapturingExporter::default());
            let exp_reg = root.add_exporter(exporter.clone()).unwrap();

            let exec = CAbiExecutor::new();
            let def = CAbiDefinition::from_path("c.conf.emitlog", conformance_c_so_path())
                .with_config_bytes(vec![2])
                .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
                .with_authority(standard_authority("c.conf.emitlog"));
            let handle = root.spawn(exec.prepare_plugin(def).unwrap()).await.unwrap();

            assert_eq!(events.lock().len(), 1);
            assert!(
                exporter
                    .records
                    .lock()
                    .iter()
                    .any(|m| m.contains("c-abi-log-canary")),
                "expected structured log record containing `c-abi-log-canary`"
            );

            handle.dispose().await.unwrap();
            let _ = exp_reg.remove();
            obs_reg.remove();
        })
    }

    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = Context::new();
            let exec = CAbiExecutor::new();
            let loaded = CAbiExecutor::load_library(
                conformance_c_so_path(),
                StagePolicy::StageCopy,
                NativeUnloadPolicy::UnloadOnDrop,
                None,
            )
            .unwrap();

            let make_nested = |brackets: usize| -> Vec<u8> {
                let mut arr = String::with_capacity(brackets * 2 + 1);
                for _ in 0..brackets {
                    arr.push('[');
                }
                arr.push('1');
                for _ in 0..brackets {
                    arr.push(']');
                }
                format!(r#"{{"event":"c.conf.depth","payload":{arr}}}"#).into_bytes()
            };

            let st_64 =
                run_raw_host_op(&root, &exec, &loaded, OP_EMIT_EVENT, &make_nested(63)).await;
            assert_eq!(st_64, STATUS_OK, "depth 64 must be accepted");

            let st_65 =
                run_raw_host_op(&root, &exec, &loaded, OP_EMIT_EVENT, &make_nested(64)).await;
            assert_eq!(st_65, STATUS_INVALID_ARG, "depth 65 must fail closed");

            let st_log = run_raw_host_op(&root, &exec, &loaded, OP_LOG, &[0xFF]).await;
            assert_eq!(st_log, STATUS_INVALID_ARG);
        })
    }

    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let exec = CAbiExecutor::new();
            let root = Context::new();
            let def = CAbiDefinition::from_path("c.conf.fault", conformance_c_so_path())
                .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
                .with_authority(standard_authority("c.conf.fault"));
            let handle = root.spawn(exec.prepare_plugin(def).unwrap()).await.unwrap();
            let (caller_fiber, caller_ctx) = spawn_caller_context(&root).await;

            let oversize =
                invoke_c_service_json(&caller_ctx, "c.conf.svc", br#""fault:oversize""#.to_vec())
                    .await
                    .expect_err("oversize >16 MiB reply must fail closed");
            assert_eq!(oversize, AbiStatusCode::QuotaExceeded);

            let null_ptr =
                invoke_c_service_json(&caller_ctx, "c.conf.svc", br#""fault:null_ptr""#.to_vec())
                    .await
                    .expect_err("null reply buffer with non-zero length must fail closed");
            assert_eq!(null_ptr, AbiStatusCode::InvalidArg);

            let ok_after =
                invoke_c_service_json(&caller_ctx, "c.conf.svc", br#"{"alive":true}"#.to_vec())
                    .await
                    .expect("healthy after contained faults");
            assert_eq!(ok_after, br#"{"alive":true}"#);

            caller_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }
}
