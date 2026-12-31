//! Extracted C-ABI opcode boundary table (`CAbiOpcodeBoundaryCase`),
//! `c-abi-rss-fixture` fail-closed pointer checks, and `CAbiInFlightTracker`
//! concurrent `close()` drain verification (runs under `ci/asan-ffi-gate.sh`).

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CodecId, CodecSet, CordisServiceDispatchFn, ForeignPlugin,
    NativeUnloadPolicy, StagePolicy,
};
use cordis_plugin_abi::c_abi_v1::{
    OP_CALL_SERVICE, OP_EMIT_EVENT, OP_LOG, OP_PROVIDE_SERVICE, STATUS_CODEC_UNSUPPORTED,
    STATUS_INTERNAL, STATUS_INVALID_ARG, STATUS_NOT_FOUND, STATUS_OK, STATUS_UNAVAILABLE,
};

use super::harness::{self, RaceBarrier, cordis_test};
use super::{RustMathHostExecutor, standard_test_authority};

pub(super) fn compile_c_so(name: &str, c_source: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let src_path = dir.path().join(format!("{name}.c"));
    let so_path = dir.path().join(format!("{DLL_PREFIX}{name}{DLL_SUFFIX}"));
    std::fs::write(&src_path, c_source).expect("write c source");

    let cc_env = std::env::var_os("CC");
    let is_msvc = match &cc_env {
        None => cfg!(target_env = "msvc"),
        Some(cc) => Path::new(cc)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                n.eq_ignore_ascii_case("cl")
                    || n.eq_ignore_ascii_case("cl.exe")
                    || n.eq_ignore_ascii_case("clang-cl")
                    || n.eq_ignore_ascii_case("clang-cl.exe")
            }),
    };
    let cc = cc_env.unwrap_or_else(|| {
        if is_msvc {
            "cl.exe".into()
        } else {
            "cc".into()
        }
    });
    let mut cmd = Command::new(cc);
    cmd.current_dir(dir.path());
    if is_msvc {
        let obj_path = dir.path().join(format!("{name}.obj"));
        cmd.args([
            "/nologo",
            "/LD",
            "/O2",
            &format!("/Fo:{}", obj_path.display()),
            &format!("/Fe:{}", so_path.display()),
        ])
        .arg(&src_path);
    } else {
        cmd.arg("-shared");
        if !cfg!(windows) {
            cmd.arg("-fPIC");
        }
        cmd.args(["-O2", "-o"]).arg(&so_path).arg(&src_path);
    }
    let output = cmd.output().expect("invoke cc compiler");
    assert!(
        output.status.success(),
        "cc failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    (dir, so_path)
}

pub(super) fn build_core_wasm_c_abi_module(trap_in_entry: bool, bad_ptr_in_entry: bool) -> Vec<u8> {
    let entry_body = if trap_in_entry {
        "unreachable"
    } else if bad_ptr_in_entry {
        r#"
        (call $host_call
          (i32.const 1)
          (i32.const 2147418112)
          (i32.const 16)
          (i32.const 0)
          (i32.const 0))
        "#
    } else {
        r#"
        (local $st i32)
        (local.set $st
          (call $host_call
            (i32.const 1)
            (i32.const 1024)
            (i32.const 52)
            (i32.const 512)
            (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0))
          (then (return (local.get $st))))
        (local.set $st
          (call $host_call
            (i32.const 2)
            (i32.const 1152)
            (i32.const 69)
            (i32.const 512)
            (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0))
          (then (return (local.get $st))))
        (call $host_call
          (i32.const 3)
          (i32.const 1280)
          (i32.const 50)
          (i32.const 512)
          (i32.const 516))
        "#
    };

    let wat = format!(
        r#"
(module
  (import "cordis" "cordis_host_call"
    (func $host_call (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 4096))
  (data (i32.const 1024) "{{\"service\":\"corewasm.echo\",\"codecs\":[\"cbor\",\"json\"]}}")
  (data (i32.const 1152) "{{\"service\":\"rust.host.math\",\"method\":\"add\",\"payload\":{{\"a\":20,\"b\":22}}}}")
  (data (i32.const 1280) "{{\"event\":\"corewasm.started\",\"payload\":{{\"ok\":true}}}}")
  (func (export "cordis_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 16))))
    (local.get $ptr))
  (func (export "cordis_free") (param $ptr i32) (param $len i32)
    nop)
  (func (export "cordis_service_dispatch")
    (param $svc_ptr i32) (param $svc_len i32) (param $codec i32)
    (param $req_ptr i32) (param $req_len i32)
    (param $out_ptr_ptr i32) (param $out_len_ptr i32)
    (result i32)
    (local $dst i32)
    (local $i i32)
    (local.set $dst (call 1 (local.get $req_len)))
    (block $done
      (loop $copy
        (br_if $done (i32.ge_u (local.get $i) (local.get $req_len)))
        (i32.store8
          (i32.add (local.get $dst) (local.get $i))
          (i32.load8_u (i32.add (local.get $req_ptr) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (i32.store (local.get $out_ptr_ptr) (local.get $dst))
    (i32.store (local.get $out_len_ptr) (local.get $req_len))
    (i32.const 0))
  (func (export "cordis_plugin_entry") (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
    {entry_body})
)
"#
    );
    wat::parse_str(&wat).expect("parse core wasm WAT")
}

struct CAbiOpcodeBoundaryCase {
    name: &'static str,
    op: u32,
    payload: Vec<u8>,
    fail_alloc: bool,
    expected_status: u32,
}

fn nested_json_array(depth: usize) -> String {
    let mut s = String::with_capacity(depth * 2 + 1);
    for _ in 0..depth {
        s.push('[');
    }
    s.push('1');
    for _ in 0..depth {
        s.push(']');
    }
    s
}

fn build_c_abi_rss_fixture_so() -> PathBuf {
    let manifest =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/c-abi-rss-fixture/Cargo.toml");
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/c-abi-rss-fixture/target")
        });
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--offline", "--locked", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_root)
        .status()
        .expect("build c-abi-rss-fixture");
    assert!(status.success(), "c-abi-rss-fixture build failed");
    let mut dir = target_root;
    if let Some(t) = std::env::var_os("CARGO_BUILD_TARGET")
        && !t.is_empty()
    {
        dir.push(t);
    }
    dir.push("debug");
    dir.join(format!("{DLL_PREFIX}c_abi_rss_fixture{DLL_SUFFIX}"))
}

cordis_test!(
    timeout_ms = 180_000,
    async fn native_c_shared_library_opcode_boundary_and_in_flight_close_drain() {
        let probe_c_src = r#"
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

static volatile int g_fail_alloc = 0;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT uint8_t *cordis_alloc(size_t len) {
    if (g_fail_alloc) return NULL;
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
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return 10;
    if (req_len > 0) memcpy(buf, req_ptr, req_len);
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

/* cfg_ptr format: [op_le_u32 (4B), fail_alloc (1B), payload...] */
CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    if (!cfg_ptr || cfg_len < 5) return 1;
    uint32_t op = (uint32_t)cfg_ptr[0]
        | ((uint32_t)cfg_ptr[1] << 8)
        | ((uint32_t)cfg_ptr[2] << 16)
        | ((uint32_t)cfg_ptr[3] << 24);
    g_fail_alloc = (cfg_ptr[4] != 0) ? 1 : 0;
    const uint8_t *req_ptr = cfg_len > 5 ? (cfg_ptr + 5) : NULL;
    size_t req_len = cfg_len - 5;

    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;
    uint32_t st = ctx->host_call(ctx->user_data, op, req_ptr, req_len, &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    g_fail_alloc = 0;
    return st;
}
"#;
        let (_probe_dir, probe_so) = compile_c_so("cordis_c_abi_opcode_probe", probe_c_src);
        let root = Context::new();
        let math_calls = Arc::new(AtomicUsize::new(0));
        let math_plugin = ForeignPlugin::new(
            "rust.host.math.provider",
            Arc::new(RustMathHostExecutor {
                calls: Arc::clone(&math_calls),
            }),
        );
        let math_input = math_plugin.prepare(()).unwrap();
        let math_handle = root
            .spawn(PreparedPlugin::from_input(math_plugin, math_input))
            .await
            .expect("spawn rust.host.math");

        // `{"event":"c.depth","payload":<arr>}` wraps `<arr>` inside 1 outer object -> 63 array brackets = total depth 64; 64 brackets = total depth 65.
        let depth_64_emit = format!(
            r#"{{"event":"c.depth","payload":{}}}"#,
            nested_json_array(63)
        );
        let depth_65_emit = format!(
            r#"{{"event":"c.depth","payload":{}}}"#,
            nested_json_array(64)
        );

        let cases = [
            CAbiOpcodeBoundaryCase {
                name: "op_provide_service_valid",
                op: OP_PROVIDE_SERVICE,
                payload: br#"{"service":"c.probe.svc","codecs":["json"]}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_OK,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_provide_service_unknown_json_field_rejected",
                op: OP_PROVIDE_SERVICE,
                payload: br#"{"service":"c.probe.svc","extra":1}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_provide_service_rkyv_codec_unsupported",
                op: OP_PROVIDE_SERVICE,
                payload: br#"{"service":"c.probe.svc","codecs":["rkyv"]}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_CODEC_UNSUPPORTED,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_provide_service_null_cordis_alloc_rolls_back_with_internal",
                op: OP_PROVIDE_SERVICE,
                payload: br#"{"service":"c.probe.rollback","codecs":["json"]}"#.to_vec(),
                fail_alloc: true,
                expected_status: STATUS_INTERNAL,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_call_service_valid",
                op: OP_CALL_SERVICE,
                payload: br#"{"service":"rust.host.math","method":"add","payload":{"a":7,"b":8}}"#
                    .to_vec(),
                fail_alloc: false,
                expected_status: STATUS_OK,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_call_service_unknown_json_field_rejected",
                op: OP_CALL_SERVICE,
                payload: br#"{"service":"rust.host.math","unknown":true}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_call_service_missing_target_not_found",
                op: OP_CALL_SERVICE,
                payload: br#"{"service":"rust.host.missing","payload":{}}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_NOT_FOUND,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_emit_event_depth_64_accepted",
                op: OP_EMIT_EVENT,
                payload: depth_64_emit.into_bytes(),
                fail_alloc: false,
                expected_status: STATUS_OK,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_emit_event_depth_65_rejected",
                op: OP_EMIT_EVENT,
                payload: depth_65_emit.into_bytes(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_emit_event_unknown_json_field_rejected",
                op: OP_EMIT_EVENT,
                payload: br#"{"event":"c.ev","payload":{},"bogus":1}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_log_valid_utf8",
                op: OP_LOG,
                payload: b"hello from c-abi table".to_vec(),
                fail_alloc: false,
                expected_status: STATUS_OK,
            },
            CAbiOpcodeBoundaryCase {
                name: "op_log_invalid_utf8_rejected",
                op: OP_LOG,
                payload: vec![0xFF, 0xFE],
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_4_on_event_returns_unavailable",
                op: 4,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_6_stream_open_returns_unavailable",
                op: 6,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_7_stream_send_returns_unavailable",
                op: 7,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_8_stream_recv_returns_unavailable",
                op: 8,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_9_stream_close_returns_unavailable",
                op: 9,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_10_caller_info_returns_unavailable",
                op: 10,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unexposed_op_11_container_dir_returns_unavailable",
                op: 11,
                payload: br#"{}"#.to_vec(),
                fail_alloc: false,
                expected_status: STATUS_UNAVAILABLE,
            },
            CAbiOpcodeBoundaryCase {
                name: "unknown_op_0_returns_invalid_arg",
                op: 0,
                payload: Vec::new(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "unknown_op_12_returns_invalid_arg",
                op: 12,
                payload: Vec::new(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
            CAbiOpcodeBoundaryCase {
                name: "unknown_op_99_returns_invalid_arg",
                op: 99,
                payload: Vec::new(),
                fail_alloc: false,
                expected_status: STATUS_INVALID_ARG,
            },
        ];

        let c_exec = CAbiExecutor::new();
        let loaded = CAbiExecutor::load_library(
            &probe_so,
            StagePolicy::StageCopy,
            NativeUnloadPolicy::UnloadOnDrop,
            None,
        )
        .expect("preload opcode probe library");

        for (idx, case) in cases.iter().enumerate() {
            let mut cfg = Vec::with_capacity(5 + case.payload.len());
            cfg.extend_from_slice(&case.op.to_le_bytes());
            cfg.push(u8::from(case.fail_alloc));
            cfg.extend_from_slice(&case.payload);
            let plugin_id = format!("c.probe.{idx}");
            let def = CAbiDefinition::from_loaded(&plugin_id, Arc::clone(&loaded))
                .with_config_bytes(cfg)
                .with_authority(standard_test_authority(&plugin_id, &[]));
            let res = root.spawn(c_exec.prepare_plugin(def).unwrap()).await;
            if case.expected_status == STATUS_OK {
                let handle = res.unwrap_or_else(|e| {
                    panic!("case `{}` expected STATUS_OK, got err: {e}", case.name)
                });
                handle.dispose().await.expect("dispose probe instance");
            } else {
                let err = res.err().unwrap_or_else(|| {
                    panic!(
                        "case `{}` expected failure status {}",
                        case.name, case.expected_status
                    )
                });
                assert!(
                    err.to_string()
                        .contains(&format!("status {}", case.expected_status)),
                    "case `{}`: expected status {}, got: {err}",
                    case.name,
                    case.expected_status
                );
            }
        }
        drop(loaded);

        // Verify `c-abi-rss-fixture` rejects null `out_ptr` / `out_len` fail-closed (`STATUS_INVALID_ARG`).
        let rss_so = build_c_abi_rss_fixture_so();
        {
            let lib = unsafe { libloading::Library::new(&rss_so).expect("open c-abi-rss-fixture") };
            let dispatch: CordisServiceDispatchFn = unsafe {
                *lib.get::<CordisServiceDispatchFn>(b"cordis_service_dispatch\0")
                    .expect("lookup cordis_service_dispatch")
            };
            let mut dummy_ptr: *mut u8 = std::ptr::null_mut();
            let mut dummy_len: usize = 0;
            let st_null_ptr = unsafe {
                dispatch(
                    std::ptr::null(),
                    0,
                    2,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    &mut dummy_len,
                )
            };
            let st_null_len = unsafe {
                dispatch(
                    std::ptr::null(),
                    0,
                    2,
                    std::ptr::null(),
                    0,
                    &mut dummy_ptr,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(st_null_ptr, STATUS_INVALID_ARG);
            assert_eq!(st_null_len, STATUS_INVALID_ARG);
        }

        // Verify `CAbiInFlightTracker` blocks `close()` until an in-flight `cordis_service_dispatch` exits.
        let drain_c_src = r#"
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
static volatile gate_hook_fn g_on_dispatch = NULL;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT void cordis_install_gate_hook(gate_hook_fn fn) {
    g_on_dispatch = fn;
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
    gate_hook_fn hook = g_on_dispatch;
    if (hook) hook();
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return 10;
    if (req_len > 0) memcpy(buf, req_ptr, req_len);
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr;
    (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;
    const char *req = "{\"service\":\"c.drain.svc\",\"codecs\":[\"json\"]}";
    uint32_t st = ctx->host_call(ctx->user_data, 1, (const uint8_t *)req, strlen(req), &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}
"#;
        let (_drain_dir, drain_so) = compile_c_so("cordis_c_abi_drain", drain_c_src);
        let mut perms = std::fs::metadata(&drain_so)
            .expect("stat drain_so")
            .permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&drain_so, perms).expect("chmod readonly drain_so");
        static DRAIN_BARRIER: parking_lot::Mutex<Option<RaceBarrier>> =
            parking_lot::Mutex::new(None);
        static DISPATCH_EXITED: AtomicBool = AtomicBool::new(false);
        extern "C" fn on_dispatch_park() {
            let barrier = DRAIN_BARRIER.lock().clone();
            if let Some(b) = barrier {
                b.arrive_and_wait_blocking();
            }
            DISPATCH_EXITED.store(true, Ordering::Release);
        }

        DISPATCH_EXITED.store(false, Ordering::Release);
        let barrier = RaceBarrier::new("c_abi_in_flight_close_drain");
        *DRAIN_BARRIER.lock() = Some(barrier.clone());

        let direct_lib =
            unsafe { libloading::Library::new(&drain_so).expect("open drain_so directly") };
        unsafe {
            let install: unsafe extern "C" fn(extern "C" fn()) = *direct_lib
                .get(b"cordis_install_gate_hook\0")
                .expect("lookup cordis_install_gate_hook");
            install(on_dispatch_park);
        }

        let drain_def = CAbiDefinition::from_path("c.drain.plugin", &drain_so)
            .with_stage_policy(StagePolicy::DirectImmutable)
            .with_unload_policy(NativeUnloadPolicy::RetainMapping)
            .with_authority(standard_test_authority("c.drain.plugin", &[]));
        let drain_handle = root
            .spawn(c_exec.prepare_plugin(drain_def).unwrap())
            .await
            .expect("spawn drain C plugin");

        struct CaptureCallerExec(Arc<parking_lot::Mutex<Option<cordis_executor::ForeignContext>>>);
        struct CaptureCallerInst(Arc<parking_lot::Mutex<Option<cordis_executor::ForeignContext>>>);
        impl cordis_executor::ForeignInstance for CaptureCallerInst {
            type Error = std::convert::Infallible;
            fn activate<'a>(
                &'a mut self,
                ctx: cordis_executor::ForeignContext,
            ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
                ctx.bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .expect("bind portable execution domain");
                *self.0.lock() = Some(ctx);
                Box::pin(async { Ok(()) })
            }
            fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
                Box::pin(async { Ok(()) })
            }
        }
        impl cordis_executor::PluginExecutor for CaptureCallerExec {
            type Config = ();
            type Definition = ();
            type Instance = CaptureCallerInst;
            type Error = std::convert::Infallible;
            fn prepare(&self, (): ()) -> Result<(), Self::Error> {
                Ok(())
            }
            fn instantiate<'a>(
                &'a self,
                (): (),
            ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>>
            {
                let slot = Arc::clone(&self.0);
                Box::pin(async move { Ok(CaptureCallerInst(slot)) })
            }
        }
        let caller_slot = Arc::new(parking_lot::Mutex::new(None));
        let caller_plugin = cordis_executor::ForeignPlugin::new(
            "c.drain.caller",
            Arc::new(CaptureCallerExec(Arc::clone(&caller_slot))),
        );
        let caller_input = cordis_core::Plugin::prepare(&caller_plugin, ()).unwrap();
        let caller_fiber = root
            .spawn(cordis_core::PreparedPlugin::from_input(
                caller_plugin,
                caller_input,
            ))
            .await
            .expect("spawn drain caller");
        let caller_fctx = caller_slot
            .lock()
            .take()
            .expect("captured caller ForeignContext");
        let svc_name = cordis_core::service::ServiceName::new("c.drain.svc");
        let contract = cordis_core::service::PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "c.drain.svc",
            "1.0.0",
            [0u8; 32],
        )
        .unwrap();
        let preferred = CodecSet::new(vec![CodecId::Json]);
        let bound_svc =
            cordis_executor::bind_codec_service(&caller_fctx, &svc_name, &contract, &preferred)
                .expect("bind c.drain.svc");

        let call_task =
            tokio::spawn(
                async move { bound_svc.call("echo", br#"{"drain":true}"#.to_vec()).await },
            );

        barrier.wait_arrived().await;
        let dispose_finished = Arc::new(AtomicBool::new(false));
        let dispose_finished_flag = Arc::clone(&dispose_finished);
        let dispose_task = tokio::spawn(async move {
            drain_handle
                .dispose()
                .await
                .expect("dispose drain C plugin");
            dispose_finished_flag.store(true, Ordering::Release);
        });
        tokio::task::yield_now().await;
        assert!(
            !dispose_finished.load(Ordering::Acquire),
            "dispose() must wait for in-flight C service dispatch to finish"
        );

        barrier.release();
        match call_task.await.expect("join call_task") {
            Ok(payload) => assert_eq!(payload, br#"{"drain":true}"#),
            Err(err) => {
                let msg = err.to_string();
                assert!(
                    msg.contains("stale")
                        || msg.contains("cancelled")
                        || msg.contains("unavailable")
                        || msg.contains("draining"),
                    "unexpected drain error: {msg}"
                );
            }
        }
        dispose_task.await.expect("dispose completes after drain");
        assert!(
            DISPATCH_EXITED.load(Ordering::Acquire),
            "dispose() must block until in-flight C dispatch exits"
        );
        *DRAIN_BARRIER.lock() = None;
        drop(direct_lib);

        caller_fiber.dispose().await.expect("dispose drain caller");
        math_handle.dispose().await.expect("dispose rust.host.math");
    }
);
