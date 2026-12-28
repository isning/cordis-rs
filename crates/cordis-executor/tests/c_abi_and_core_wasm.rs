//! Ticket 10 integration tests: minimal `extern "C"` thin-waist protocol
//! (`c_abi_v1`) shared by native C `.so` shared libraries (`CAbiExecutor`) and
//! traditional C-symbol Core Wasm modules (`WasmtimeExecutor` auto-dispatch).
#![cfg(feature = "experimental-foreign")]
#![allow(missing_docs)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::event::{ListenerOptions, OpaqueWirePayload, observer};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};

use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CAbiLoadError, CAbiUnloadPolicy, CodecId, CodecRequest,
    CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
    WasmArtifactKind, WasmComponentDefinition, WasmtimeExecutor, bind_codec_service,
    detect_wasm_artifact_kind, provide_codec_service,
};
use parking_lot::Mutex;

fn standard_test_authority(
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
        &cordis_plugin_abi::v1::PermissionEntitlements::default(),
        None,
        &policy,
        cordis_plugin_abi::v1::ContainerDirs {
            data_dir: std::path::PathBuf::new(),
            cache_dir: std::path::PathBuf::new(),
            tmp_dir: std::path::PathBuf::new(),
        },
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}


/// Minimal host-side Rust Portable Service (`rust.host.math`) accepting CBOR
/// or JSON `{"a":N,"b":M}` and returning `{"sum":N+M}` in the same codec.
struct RustMathHostExecutor {
    calls: Arc<AtomicUsize>,
}

struct RustMathHostInstance {
    calls: Arc<AtomicUsize>,
    retained: Mutex<Vec<Box<dyn std::any::Any + Send + Sync>>>,
}

impl ForeignInstance for RustMathHostInstance {
    type Error = std::convert::Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        let calls = Arc::clone(&self.calls);
        let retained = &self.retained;
        context.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        ).unwrap();
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "rust.host.math",
            "1.0.0",
            [0u8; 32],
        )
        .expect("contract");
        let publication = provide_codec_service(
            &context,
            ServiceName::from("rust.host.math"),
            contract,
            CodecSet::polyglot_default(),
            move |req: CodecRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let val: serde_json::Value = match req.codec {
                        CodecId::Json => serde_json::from_slice(&req.payload).unwrap(),
                        CodecId::Cbor => ciborium::from_reader(req.payload.as_slice()).unwrap(),
                        _ => unreachable!(),
                    };
                    let a = val.get("a").and_then(|v| v.as_i64()).unwrap_or(0);
                    let b = val.get("b").and_then(|v| v.as_i64()).unwrap_or(0);
                    let out = serde_json::json!({ "sum": a + b });
                    let bytes = match req.codec {
                        CodecId::Json => serde_json::to_vec(&out).unwrap(),
                        CodecId::Cbor => {
                            let mut buf = Vec::new();
                            ciborium::into_writer(&out, &mut buf).unwrap();
                            buf
                        }
                        _ => unreachable!(),
                    };
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: bytes,
                    })
                })
            },
        )
        .expect("provide rust.host.math");
        retained.lock().push(Box::new(publication));
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.retained.lock().clear();
            Ok(())
        })
    }
}

impl PluginExecutor for RustMathHostExecutor {
    type Config = ();
    type Definition = ();
    type Instance = RustMathHostInstance;
    type Error = std::convert::Infallible;

    fn prepare(&self, _: ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate<'a>(
        &'a self,
        _: (),
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            Ok(RustMathHostInstance {
                calls,
                retained: Mutex::new(Vec::new()),
            })
        })
    }
}

/// Helper to call a `Portable` codec service from Rust tests via a tiny
/// ephemeral ForeignPlugin.
async fn call_portable_service(
    root: &Context,
    service: &str,
    preferred: CodecSet,
    codec: CodecId,
    payload: Vec<u8>,
) -> CodecResponse {
    struct CallerExec {
        service: String,
        preferred: CodecSet,
        codec: CodecId,
        payload: Vec<u8>,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    struct CallerInst {
        service: String,
        preferred: CodecSet,
        codec: CodecId,
        payload: Vec<u8>,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    impl ForeignInstance for CallerInst {
        type Error = std::io::Error;
        fn activate<'a>(
            &'a mut self,
            context: ForeignContext,
        ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
            let service = self.service.clone();
            let preferred = self.preferred.clone();
            let codec = self.codec;
            let payload = self.payload.clone();
            let out = Arc::clone(&self.out);
            Box::pin(async move {
                context.bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                ).unwrap();
                let contract = PortableContract::new(
                    "cordis.portable",
                    "codec-v1",
                    service.as_str(),
                    "1.0.0",
                    [0u8; 32],
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
                let svc_name = ServiceName::new(service);
                let bound = bind_codec_service(
                    &context,
                    &svc_name,
                    &contract,
                    &preferred,
                )
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;
                let reply = bound
                    .call_with_codec(codec, "echo", payload)
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                *out.lock() = Some(CodecResponse {
                    codec,
                    payload: reply,
                });
                Ok(())
            })
        }
        fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
            Box::pin(async { Ok(()) })
        }
    }
    impl PluginExecutor for CallerExec {
        type Config = ();
        type Definition = ();
        type Instance = CallerInst;
        type Error = std::io::Error;
        fn prepare(&self, _: ()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn instantiate<'a>(
            &'a self,
            _: (),
        ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
            let service = self.service.clone();
            let preferred = self.preferred.clone();
            let codec = self.codec;
            let payload = self.payload.clone();
            let out = Arc::clone(&self.out);
            Box::pin(async move {
                Ok(CallerInst {
                    service,
                    preferred,
                    codec,
                    payload,
                    out,
                })
            })
        }
    }

    let out = Arc::new(Mutex::new(None));
    let exec = Arc::new(CallerExec {
        service: service.to_owned(),
        preferred,
        codec,
        payload,
        out: Arc::clone(&out),
    });
    let plugin = ForeignPlugin::new("test.caller", exec);
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn caller");
    handle.dispose().await.expect("dispose caller");
    out.lock().take().expect("caller response")
}

fn compile_c_so(name: &str, c_source: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let src_path = dir.path().join(format!("{name}.c"));
    let so_path = dir.path().join(format!("{DLL_PREFIX}{name}{DLL_SUFFIX}"));
    std::fs::write(&src_path, c_source).expect("write c source");

    let cc_env = std::env::var_os("CC");
    let is_msvc = match &cc_env {
        None => cfg!(target_env = "msvc"),
        Some(cc) => Path::new(cc)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("cl")
                    || name.eq_ignore_ascii_case("cl.exe")
                    || name.eq_ignore_ascii_case("clang-cl")
                    || name.eq_ignore_ascii_case("clang-cl.exe")
            }),
    };
    let cc = cc_env.unwrap_or_else(|| if is_msvc { "cl.exe".into() } else { "cc".into() });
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
        "cc failed:
stdout:
{}
stderr:
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    (dir, so_path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_c_shared_library_exchanges_services_and_events_with_rust() {
    let c_src = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef int32_t (*cordis_host_call_fn)(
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

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT uint8_t *cordis_alloc(size_t len) {
    return (uint8_t *)malloc(len == 0 ? 1 : len);
}

CORDIS_TEST_EXPORT void cordis_free(uint8_t *ptr, size_t len) {
    (void)len;
    free(ptr);
}

CORDIS_TEST_EXPORT int32_t cordis_service_dispatch(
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
    /* Echo exact request bytes back in guest-allocated buffer (preserves CBOR or JSON). */
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return -4;
    if (req_len > 0) {
        memcpy(buf, req_ptr, req_len);
    }
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_TEST_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr;
    (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;

    /* 1. Provide service `c.echo` with CBOR + JSON */
    const char *provide_req = "{\"service\":\"c.echo\",\"codecs\":[\"cbor\",\"json\"]}";
    int32_t st = ctx->host_call(
        ctx->user_data, 1, (const uint8_t *)provide_req, strlen(provide_req), &out_ptr, &out_len
    );
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (st != 0) return st;

    /* 2. Call Rust host service `rust.host.math` with {"a":19,"b":23} */
    const char *call_req = "{\"service\":\"rust.host.math\",\"method\":\"add\",\"payload\":{\"a\":19,\"b\":23}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(
        ctx->user_data, 2, (const uint8_t *)call_req, strlen(call_req), &out_ptr, &out_len
    );
    if (st != 0) return st;
    int ok = 0;
    if (out_ptr != NULL && out_len >= 2) {
        for (size_t i = 0; i + 1 < out_len; ++i) {
            if (out_ptr[i] == '4' && out_ptr[i + 1] == '2') { ok = 1; break; }
        }
    }
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (!ok) return -4;

    /* 3. Emit event `c.started` */
    const char *emit_req = "{\"event\":\"c.started\",\"payload\":{\"from\":\"c-so\",\"sum\":42}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(
        ctx->user_data, 3, (const uint8_t *)emit_req, strlen(emit_req), &out_ptr, &out_len
    );
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}
"#;

    let (_so_dir, so_path) = compile_c_so("cordis_t10_valid", c_src);
    let root = Context::new();

    // Observe bridged events emitted by C `.so`
    let observed_events = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let obs_clone = Arc::clone(&observed_events);
    let _obs_reg = root
        .on_wire_with(
            "c.started",
            cordis_core::event::WireCodecMask::from_bits(0x0F),
            observer(move |_, item: OpaqueWirePayload| {
                let obs_clone = Arc::clone(&obs_clone);
                async move {
                    obs_clone
                        .lock()
                        .push(("c.started".to_owned(), item.bytes.as_slice().to_vec()));
                    Ok::<(), std::convert::Infallible>(())
                }
            }),
            ListenerOptions::default(),
        )
        .expect("register wire emit observer");

    // Spawn Rust host math service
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
        .expect("spawn rust math");

    // Load and spawn C `.so` plugin
    let c_exec = CAbiExecutor::new();
    // First verify fail-closed default authority denies privileged C ABI hostcalls
    // (`STATUS_PERMISSION_DENIED`) before granting standard capabilities.
    let denied_c_def = CAbiDefinition::from_path("c.echo.denied", &so_path)
        .with_unload_policy(CAbiUnloadPolicy::UnloadOnDrop);
    let denied_err = root
        .spawn(c_exec.prepare_plugin(denied_c_def).expect("prepare denied C plugin"))
        .await
        .expect_err("default restricted authority must deny C ABI hostcalls");
    assert!(
        denied_err.to_string().contains(&format!(
            "status {}",
            cordis_plugin_abi::c_abi_v1::STATUS_PERMISSION_DENIED
        )),
        "expected STATUS_PERMISSION_DENIED ({}), got: {denied_err}",
        cordis_plugin_abi::c_abi_v1::STATUS_PERMISSION_DENIED
    );
    assert_eq!(c_exec.live_instance_count(), 0);
    assert_eq!(math_calls.load(Ordering::SeqCst), 0);

    let c_def = CAbiDefinition::from_path("c.echo.plugin", &so_path)
        .with_authority(standard_test_authority("c.echo.plugin", &[]))
        .with_unload_policy(CAbiUnloadPolicy::UnloadOnDrop);
    let c_handle = root
        .spawn(c_exec.prepare_plugin(c_def).expect("prepare C plugin"))
        .await
        .expect("spawn C plugin");
    assert_eq!(c_handle.state(), FiberState::Active);
    assert_eq!(c_exec.live_instance_count(), 1);
    assert_eq!(math_calls.load(Ordering::SeqCst), 1);
    assert!(
        observed_events
            .lock()
            .iter()
            .any(|(name, _)| name == "c.started"),
        "expected C .so to emit c.started event"
    );

    // Call C `.so` service `c.echo` using CBOR (negotiated first from universal_polyglot)
    let mut cbor_req = Vec::new();
    ciborium::into_writer(&serde_json::json!({"hello": "c-abi"}), &mut cbor_req).unwrap();
    let cbor_resp = call_portable_service(
        &root,
        "c.echo",
        CodecSet::polyglot_default(),
        CodecId::Cbor,
        cbor_req.clone(),
    )
    .await;
    assert_eq!(cbor_resp.codec, CodecId::Cbor);
    assert_eq!(cbor_resp.payload, cbor_req);

    // Call C `.so` service `c.echo` using JSON
    let json_req = br#"{"hello":"json"}"#.to_vec();
    let json_resp = call_portable_service(
        &root,
        "c.echo",
        CodecSet::new(vec![CodecId::Json]),
        CodecId::Json,
        json_req.clone(),
    )
    .await;
    assert_eq!(json_resp.codec, CodecId::Json);
    assert_eq!(json_resp.payload, json_req);

    c_handle.dispose().await.expect("dispose C plugin");
    assert_eq!(c_exec.live_instance_count(), 0);
    math_handle.dispose().await.expect("dispose rust math");
}

/// Build a Core Wasm Module (`\0asm\x01\x00\x00\x00`) implementing `c_abi_v1`:
/// - imports `("cordis", "cordis_host_call")`
/// - exports `memory`, `cordis_alloc`, `cordis_free`, `cordis_plugin_entry`,
///   `cordis_service_dispatch`
fn build_core_wasm_c_abi_module(trap_in_entry: bool, bad_ptr_in_entry: bool) -> Vec<u8> {
    let entry_body = if trap_in_entry {
        "unreachable"
    } else if bad_ptr_in_entry {
        // Pass an intentionally out-of-bounds pointer (0x7FFF0000) to `cordis_host_call`
        // and propagate the returned error status (-1 = STATUS_INVALID_ARGUMENT).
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
        ;; 1. OP_PROVIDE_SERVICE(1): "{\"service\":\"corewasm.echo\",\"codecs\":[\"cbor\",\"json\"]}"
        (local.set $st
          (call $host_call
            (i32.const 1)
            (i32.const 1024)
            (i32.const 52)
            (i32.const 512)
            (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0))
          (then (return (local.get $st))))

        ;; 2. OP_CALL_SERVICE(2): call `rust.host.math` with {"a":20,"b":22}
        (local.set $st
          (call $host_call
            (i32.const 2)
            (i32.const 1152)
            (i32.const 69)
            (i32.const 512)
            (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0))
          (then (return (local.get $st))))

        ;; 3. OP_EMIT_EVENT(3): emit `corewasm.started`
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wasmtime_executor_auto_routes_core_wasm_c_abi_and_releases_stores() {
    let wasm_bytes = build_core_wasm_c_abi_module(false, false);
    assert_eq!(
        detect_wasm_artifact_kind(&wasm_bytes).unwrap(),
        WasmArtifactKind::CoreModule
    );

    let root = Context::new();
    let observed_events = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let obs_clone = Arc::clone(&observed_events);
    let _obs_reg = root
        .on_wire_with(
            "corewasm.started",
            cordis_core::event::WireCodecMask::from_bits(0x0F),
            observer(move |_, item: OpaqueWirePayload| {
                let obs_clone = Arc::clone(&obs_clone);
                async move {
                    obs_clone
                        .lock()
                        .push(("corewasm.started".to_owned(), item.bytes.as_slice().to_vec()));
                    Ok::<(), std::convert::Infallible>(())
                }
            }),
            ListenerOptions::default(),
        )
        .expect("register wire emit observer");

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
        .expect("spawn rust math");

    let exec = WasmtimeExecutor::new().expect("create WasmtimeExecutor");
    let def = WasmComponentDefinition::from_bytes("corewasm.echo", "corewasm.echo", wasm_bytes)
        .expect("auto-accept Core Wasm Module")
        .with_authority(standard_test_authority("corewasm.echo", &[]));
    assert_eq!(def.artifact_kind(), WasmArtifactKind::CoreModule);

    let handle = root
        .spawn(exec.prepare_plugin(def).expect("prepare Core Wasm"))
        .await
        .expect("spawn Core Wasm");
    assert_eq!(handle.state(), FiberState::Active);
    assert_eq!(exec.live_store_count(), 1);
    assert_eq!(math_calls.load(Ordering::SeqCst), 1);
    assert!(
        observed_events
            .lock()
            .iter()
            .any(|(name, _)| name == "corewasm.started"),
        "expected Core Wasm plugin to emit corewasm.started event"
    );

    // Call Core Wasm service via CBOR
    let mut cbor_req = Vec::new();
    ciborium::into_writer(&serde_json::json!({"from": "rust-to-corewasm"}), &mut cbor_req).unwrap();
    let resp = call_portable_service(
        &root,
        "corewasm.echo",
        CodecSet::polyglot_default(),
        CodecId::Cbor,
        cbor_req.clone(),
    )
    .await;
    assert_eq!(resp.codec, CodecId::Cbor);
    assert_eq!(resp.payload, cbor_req);

    // Dispose -> Store drops cleanly, zero leaks
    handle.dispose().await.expect("dispose Core Wasm");
    assert_eq!(exec.live_store_count(), 0);
    math_handle.dispose().await.expect("dispose math");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_symbols_malformed_buffers_and_guest_traps_fail_cleanly() {
    // 1. C `.so` missing required `cordis_alloc` / `cordis_plugin_entry` symbols
    let (_empty_dir, empty_so) =
        compile_c_so("cordis_t10_empty", "int dummy_symbol(void) { return 0; }\n");
    let c_exec = CAbiExecutor::new();
    let Err(err) = c_exec.prepare_plugin(
        CAbiDefinition::from_path("bad.c", &empty_so)
            .with_unload_policy(CAbiUnloadPolicy::UnloadOnDrop),
    ) else {
        panic!("missing symbols must fail");
    };
    assert!(matches!(err, CAbiLoadError::MissingSymbol { .. }));

    let root = Context::new();
    let wasm_exec = WasmtimeExecutor::new().expect("create WasmtimeExecutor");

    // 2. Core Wasm missing required exports -> structured error, zero leaked stores
    let missing_sym_wasm = wat::parse_str("(module (memory (export \"memory\") 1))").unwrap();
    let def_missing =
        WasmComponentDefinition::from_bytes("bad.syms", "bad.syms", missing_sym_wasm).unwrap();
    let err = root
        .spawn(wasm_exec.prepare_plugin(def_missing).unwrap())
        .await
        .expect_err("missing required Core Wasm exports must fail")
        .to_string();
    assert!(
        err.contains("cordis_alloc") || err.contains("missing"),
        "expected missing export diagnostic, got: {err}"
    );
    assert_eq!(wasm_exec.live_store_count(), 0);

    // 3. Core Wasm trapping with `unreachable` in `cordis_plugin_entry`
    let trap_wasm = build_core_wasm_c_abi_module(true, false);
    let def_trap = WasmComponentDefinition::from_bytes("bad.trap", "bad.trap", trap_wasm).unwrap();
    let err = root
        .spawn(wasm_exec.prepare_plugin(def_trap).unwrap())
        .await
        .expect_err("trapping Core Wasm entry must fail")
        .to_string();
    assert!(
        err.contains("trap") || err.contains("unreachable") || err.contains("cordis_plugin_entry"),
        "expected trap diagnostic, got: {err}"
    );
    assert_eq!(wasm_exec.live_store_count(), 0);

    // 4. Core Wasm passing out-of-bounds buffer pointer to `cordis_host_call`
    let oob_wasm = build_core_wasm_c_abi_module(false, true);
    let def_oob = WasmComponentDefinition::from_bytes("bad.oob", "bad.oob", oob_wasm).unwrap();
    let err = root
        .spawn(wasm_exec.prepare_plugin(def_oob).unwrap())
        .await
        .expect_err("out-of-bounds buffer pointer must fail with STATUS_INVALID_ARGUMENT (-1)")
        .to_string();
    assert!(
        err.contains("-1"),
        "expected STATUS_INVALID_ARGUMENT (-1) diagnostic, got: {err}"
    );
    assert_eq!(wasm_exec.live_store_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn core_wasm_host_call_rejects_invalid_out_ptrs_before_emitting_event() {
    let payload = r#"{"event":"corewasm.should_not_emit","payload":{"ok":true}}"#;
    let payload_escaped = payload.replace('"', "\\\"");
    let payload_len = payload.len();

    let root = Context::new();
    let observed_events = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let obs_clone = Arc::clone(&observed_events);
    let _obs_reg = root
        .on_wire_with(
            "corewasm.should_not_emit",
            cordis_core::event::WireCodecMask::from_bits(0x0F),
            observer(move |_, item: OpaqueWirePayload| {
                let obs_clone = Arc::clone(&obs_clone);
                async move {
                    obs_clone.lock().push((
                        "corewasm.should_not_emit".to_owned(),
                        item.bytes.as_slice().to_vec(),
                    ));
                    Ok::<(), std::convert::Infallible>(())
                }
            }),
            ListenerOptions::default(),
        )
        .expect("register wire emit observer");

    let wasm_exec = WasmtimeExecutor::new().expect("create WasmtimeExecutor");

    // 1 page = 65536 bytes. Each case passes invalid output pointers to `OP_EMIT_EVENT` (3).
    let cases = [
        ("mismatched_ptr_only", 512_i32, 0_i32),
        ("mismatched_len_only", 0_i32, 516_i32),
        ("oob_out_ptr", 65_534_i32, 516_i32),
        ("oob_out_len", 512_i32, 65_536_i32),
        ("overflow_out_ptr", -2_i32, 516_i32),
    ];

    for (case_name, out_ptr_ptr, out_len_ptr) in cases {
        let wat = format!(
            r#"
(module
  (import "cordis" "cordis_host_call"
    (func $host_call (param i32 i32 i32 i32 i32) (result i32)))

  (memory (export "memory") 1)
  (data (i32.const 1024) "{payload_escaped}")

  (func (export "cordis_alloc") (param $len i32) (result i32)
    (i32.const 4096))

  (func (export "cordis_free") (param $ptr i32) (param $len i32)
    nop)

  (func (export "cordis_plugin_entry") (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
    (call $host_call
      (i32.const 3)
      (i32.const 1024)
      (i32.const {payload_len})
      (i32.const {out_ptr_ptr})
      (i32.const {out_len_ptr})))
)
"#
        );
        let wasm_bytes = wat::parse_str(&wat).expect("parse core wasm WAT");
        let plugin_id = format!("bad.outptr.{case_name}");
        let def = WasmComponentDefinition::from_bytes(&plugin_id, &plugin_id, wasm_bytes)
            .expect("create Core Wasm definition");
        let err = root
            .spawn(wasm_exec.prepare_plugin(def).expect("prepare Core Wasm"))
            .await
            .expect_err("invalid output pointers must fail with STATUS_INVALID_ARGUMENT (-1)")
            .to_string();
        assert!(
            err.contains("-1"),
            "case `{case_name}`: expected STATUS_INVALID_ARGUMENT (-1), got: {err}"
        );
        assert!(
            observed_events.lock().is_empty(),
            "case `{case_name}`: event must not be emitted when output pointers are invalid"
        );
        assert_eq!(
            wasm_exec.live_store_count(),
            0,
            "case `{case_name}`: failed store must be released"
        );
    }
}
