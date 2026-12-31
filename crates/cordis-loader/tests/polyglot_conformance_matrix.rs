//! Unified `cordis-loader` polyglot artifact routing & conformance matrix.
#![cfg(feature = "polyglot-routing")]
#![allow(missing_docs)]
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    NativeUnloadPolicy, PluginExecutor, bind_codec_service, provide_codec_service,
};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::plan::{InjectEntry, IsolateEntry, LoadPlanBuilder, PluginEntry, RealmPolicy};
use cordis_loader::routing::{ArtifactKind, UnifiedArtifactResolver, detect_artifact_kind};
use parking_lot::Mutex;

/// Generic portable echo provider used for Static Rust and JS-handler lanes.
struct EchoProviderExec {
    service: String,
    calls: Arc<AtomicUsize>,
}

struct EchoProviderInst {
    service: String,
    calls: Arc<AtomicUsize>,
    retained: Mutex<Vec<Box<dyn std::any::Any + Send + Sync>>>,
}

impl ForeignInstance for EchoProviderInst {
    type Error = Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .unwrap();
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            self.service.as_str(),
            "1.0.0",
            [0u8; 32],
        )
        .expect("contract");
        let calls = Arc::clone(&self.calls);
        let pub_guard = provide_codec_service(
            &context,
            ServiceName::new(self.service.clone()),
            contract,
            CodecSet::polyglot_default(),
            None,
            move |req: CodecRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: req.payload,
                    })
                })
            },
        )
        .expect("provide echo service");
        self.retained.lock().push(Box::new(pub_guard));
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.retained.lock().clear();
            Ok(())
        })
    }
}

impl PluginExecutor for EchoProviderExec {
    type Config = ();
    type Definition = ();
    type Instance = EchoProviderInst;
    type Error = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Self::Error> {
        Ok(())
    }
    fn instantiate<'a>(
        &'a self,
        _: (),
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let service = self.service.clone();
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            Ok(EchoProviderInst {
                service,
                calls,
                retained: Mutex::new(Vec::new()),
            })
        })
    }
}

/// Host math service (`rust.host.math`) callable by C `.so` and Core Wasm.
struct RustMathExec {
    calls: Arc<AtomicUsize>,
}

struct RustMathInst {
    calls: Arc<AtomicUsize>,
    retained: Mutex<Vec<Box<dyn std::any::Any + Send + Sync>>>,
}

impl ForeignInstance for RustMathInst {
    type Error = Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .unwrap();
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "rust.host.math",
            "1.0.0",
            [0u8; 32],
        )
        .expect("contract");
        let calls = Arc::clone(&self.calls);
        let pub_guard = provide_codec_service(
            &context,
            ServiceName::from("rust.host.math"),
            contract,
            CodecSet::polyglot_default(),
            None,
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
                    let payload = match req.codec {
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
                        payload,
                    })
                })
            },
        )
        .expect("provide rust.host.math");
        self.retained.lock().push(Box::new(pub_guard));
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.retained.lock().clear();
            Ok(())
        })
    }
}

impl PluginExecutor for RustMathExec {
    type Config = ();
    type Definition = ();
    type Instance = RustMathInst;
    type Error = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Self::Error> {
        Ok(())
    }
    fn instantiate<'a>(
        &'a self,
        _: (),
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            Ok(RustMathInst {
                calls,
                retained: Mutex::new(Vec::new()),
            })
        })
    }
}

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
                context
                    .bind_portable_execution_domain(
                        cordis_core::__internal::PortableExecutionDomain::reentrant(),
                    )
                    .unwrap();
                let contract = PortableContract::new(
                    "cordis.portable",
                    "codec-v1",
                    service.as_str(),
                    "1.0.0",
                    [0u8; 32],
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
                let svc_name = ServiceName::new(service);
                let bound = bind_codec_service(&context, &svc_name, &contract, &preferred)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                assert_eq!(bound.codec(), codec);
                let reply = bound
                    .call("echo", payload)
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
    let plugin = ForeignPlugin::new("matrix.caller", exec);
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn caller");
    handle.dispose().await.expect("dispose caller");
    out.lock().take().expect("caller response")
}

fn ensure_stabby_lifecycle_so() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../cordis-executor/fixtures/stabby-lifecycle-fixture");
            let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
                .join("stabby-lifecycle-fixture-polyglot-matrix");
            let out = Command::new("cargo")
                .args(["build", "--manifest-path"])
                .arg(fixture_dir.join("Cargo.toml"))
                .arg("--target-dir")
                .arg(&target_dir)
                .arg("--message-format=json")
                .output()
                .expect("build stabby-lifecycle-fixture");
            assert!(
                out.status.success(),
                "stabby-lifecycle-fixture build failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line)
                    && msg.get("reason").and_then(|v| v.as_str()) == Some("compiler-artifact")
                    && msg
                        .get("target")
                        .and_then(|t| t.get("name"))
                        .and_then(|v| v.as_str())
                        == Some("stabby-lifecycle-fixture")
                    && let Some(filenames) = msg.get("filenames").and_then(|v| v.as_array())
                {
                    for f in filenames.iter().filter_map(|v| v.as_str()) {
                        if f.ends_with(std::env::consts::DLL_SUFFIX) {
                            return PathBuf::from(f);
                        }
                    }
                }
            }
            let lib_name = format!(
                "{}stabby_lifecycle_fixture{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_SUFFIX
            );
            target_dir.join("debug").join(lib_name)
        })
        .as_path()
}

fn compile_c_echo_so(dir: &Path) -> PathBuf {
    let c_src = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef int32_t (*cordis_host_call_fn)(
    void *host_ctx, uint32_t op, const uint8_t *req_ptr, size_t req_len,
    uint8_t **out_ptr, size_t *out_len
);
typedef struct { cordis_host_call_fn host_call; void *user_data; } CordisHostContext;

#ifdef _WIN32
#define CORDIS_EXPORT __declspec(dllexport)
#else
#define CORDIS_EXPORT
#endif

CORDIS_EXPORT uint8_t *cordis_alloc(size_t len) { return (uint8_t *)malloc(len == 0 ? 1 : len); }
CORDIS_EXPORT void cordis_free(uint8_t *ptr, size_t len) { (void)len; free(ptr); }

CORDIS_EXPORT int32_t cordis_service_dispatch(
    const uint8_t *svc_ptr, size_t svc_len, uint8_t codec,
    const uint8_t *req_ptr, size_t req_len, uint8_t **out_ptr, size_t *out_len
) {
    (void)svc_ptr; (void)svc_len; (void)codec;
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return -4;
    if (req_len > 0) memcpy(buf, req_ptr, req_len);
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr; (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL; size_t out_len = 0;
    const char *p = "{\"service\":\"c.echo\",\"codecs\":[\"cbor\",\"json\"]}";
    int32_t st = ctx->host_call(ctx->user_data, 1, (const uint8_t *)p, strlen(p), &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (st != 0) return st;
    const char *c = "{\"service\":\"rust.host.math\",\"method\":\"add\",\"payload\":{\"a\":10,\"b\":32}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(ctx->user_data, 2, (const uint8_t *)c, strlen(c), &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (st != 0) return st;
    const char *e = "{\"event\":\"matrix.c.started\",\"payload\":{\"lane\":\"c-so\"}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(ctx->user_data, 3, (const uint8_t *)e, strlen(e), &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}
"#;
    let src_path = dir.join("matrix_c.c");
    let so_path = dir.join(format!(
        "{}matrix_c{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::write(&src_path, c_src).unwrap();
    let cc_env = std::env::var_os("CC");
    let use_msvc = match cc_env.as_deref() {
        Some(cc) => Path::new(cc)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("cl")
                    || name.eq_ignore_ascii_case("cl.exe")
                    || name.eq_ignore_ascii_case("clang-cl")
                    || name.eq_ignore_ascii_case("clang-cl.exe")
            }),
        None => cfg!(target_env = "msvc"),
    };
    let cc = cc_env.unwrap_or_else(|| if use_msvc { "cl.exe" } else { "cc" }.into());
    let mut cmd = Command::new(&cc);
    if use_msvc {
        let obj_path = src_path.with_extension("obj");
        if let Some(parent) = so_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            cmd.current_dir(parent);
        }
        cmd.args(["/nologo", "/LD", "/O2"])
            .arg(format!("/Fo:{}", obj_path.display()))
            .arg(format!("/Fe:{}", so_path.display()))
            .arg(&src_path);
    } else {
        cmd.arg("-shared");
        if !cfg!(windows) {
            cmd.arg("-fPIC");
        }
        cmd.args(["-O2", "-o"]).arg(&so_path).arg(&src_path);
    }
    let out = cmd.output().expect("cc");
    assert!(
        out.status.success(),
        "cc failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    so_path
}

fn write_core_wasm_echo(dir: &Path, trap: bool) -> PathBuf {
    let body = if trap {
        "unreachable"
    } else {
        r#"
        (local $st i32)
        (local.set $st
          (call $host_call (i32.const 1) (i32.const 1024) (i32.const 52) (i32.const 512) (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0)) (then (return (local.get $st))))
        (local.set $st
          (call $host_call (i32.const 2) (i32.const 1152) (i32.const 69) (i32.const 512) (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0)) (then (return (local.get $st))))
        (call $host_call (i32.const 3) (i32.const 1280) (i32.const 50) (i32.const 512) (i32.const 516))
        "#
    };
    let wat = format!(
        r#"
(module
  (import "cordis" "cordis_host_call" (func $host_call (param i32 i32 i32 i32 i32) (result i32)))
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
  (func (export "cordis_free") (param i32 i32) nop)
  (func (export "cordis_service_dispatch")
    (param i32 i32 i32) (param $req_ptr i32) (param $req_len i32)
    (param $out_ptr_ptr i32) (param $out_len_ptr i32) (result i32)
    (local $dst i32) (local $i i32)
    (local.set $dst (call 1 (local.get $req_len)))
    (block $done
      (loop $copy
        (br_if $done (i32.ge_u (local.get $i) (local.get $req_len)))
        (i32.store8 (i32.add (local.get $dst) (local.get $i))
                    (i32.load8_u (i32.add (local.get $req_ptr) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (i32.store (local.get $out_ptr_ptr) (local.get $dst))
    (i32.store (local.get $out_len_ptr) (local.get $req_len))
    (i32.const 0))
  (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
    {body})
)
"#
    );
    let wasm = wat::parse_str(&wat).expect("parse core wasm");
    let path = dir.join(if trap {
        "trap_core.wasm"
    } else {
        "echo_core.wasm"
    });
    std::fs::write(&path, wasm).unwrap();
    path
}

fn entry(key: &str, config: serde_json::Value) -> PluginEntry {
    let mut e = PluginEntry::new(config);
    e.key = Some(key.to_owned());
    e
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_plan_routes_all_artifact_lanes_and_drains_cleanly() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let stabby_so = ensure_stabby_lifecycle_so();
    let c_so = compile_c_echo_so(dir.path());
    let core_wasm = write_core_wasm_echo(dir.path(), false);
    let wasm_comp_path = dir.path().join("marker_component.wasm");
    std::fs::write(&wasm_comp_path, wat::parse_str("(component)").unwrap()).unwrap();
    let js_path = dir.path().join("js_echo.mjs");
    std::fs::write(&js_path, "export const name = 'js.echo';\n").unwrap();
    // 1. Verify automatic artifact detection across all 5 filesystem kinds
    assert_eq!(
        detect_artifact_kind(stabby_so).unwrap(),
        ArtifactKind::StabbyCdylib
    );
    assert_eq!(
        detect_artifact_kind(&c_so).unwrap(),
        ArtifactKind::CAbiCdylib
    );
    assert_eq!(
        detect_artifact_kind(&core_wasm).unwrap(),
        ArtifactKind::CoreWasmModule
    );
    assert_eq!(
        detect_artifact_kind(&wasm_comp_path).unwrap(),
        ArtifactKind::WasmComponent
    );
    assert_eq!(
        detect_artifact_kind(&js_path).unwrap(),
        ArtifactKind::JsPackage
    );
    // 2. Wire one UnifiedArtifactResolver with Standard permission preset
    let perm_cfg = cordis_loader::permissions_host::HostPermissionsConfig::from_toml_str(
        "[permissions]\npreset = \"standard\"\n",
    )
    .expect("parse standard permission config");
    let perm_store = Arc::new(parking_lot::RwLock::new(
        cordis_loader::permissions_host::HostPermissionStore::open(
            dir.path().join("cordis.permissions.lock.json"),
            perm_cfg,
        )
        .expect("open standard permission store"),
    ));
    let resolver = UnifiedArtifactResolver::new()
        .expect("init resolver")
        .with_permission_store(perm_store, dir.path().join("containers"))
        .with_stabby_unload_policy(NativeUnloadPolicy::RetainMapping)
        .with_c_abi_unload_policy(NativeUnloadPolicy::UnloadOnDrop);
    let math_calls = Arc::new(AtomicUsize::new(0));
    let math_calls_c = Arc::clone(&math_calls);
    resolver.register_static("static.math", move |_| {
        let plugin = ForeignPlugin::new(
            "static.math",
            Arc::new(RustMathExec {
                calls: Arc::clone(&math_calls_c),
            }),
        );
        let input = plugin.prepare(())?;
        Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
    });
    let static_echo_calls = Arc::new(AtomicUsize::new(0));
    let static_echo_c = Arc::clone(&static_echo_calls);
    resolver.register_static("static.echo", move |_| {
        let plugin = ForeignPlugin::new(
            "static.echo",
            Arc::new(EchoProviderExec {
                service: "static.echo".to_owned(),
                calls: Arc::clone(&static_echo_c),
            }),
        );
        let input = plugin.prepare(())?;
        Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
    });
    let js_echo_calls = Arc::new(AtomicUsize::new(0));
    let js_echo_c = Arc::clone(&js_echo_calls);
    resolver.register_js_handler(move |path, _| {
        assert!(path.extension().and_then(|e| e.to_str()) == Some("mjs"));
        let plugin = ForeignPlugin::new(
            "js.echo",
            Arc::new(EchoProviderExec {
                service: "js.echo".to_owned(),
                calls: Arc::clone(&js_echo_c),
            }),
        );
        let input = plugin.prepare(())?;
        Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
    });
    resolver.register_artifact_path("stabby.lifecycle", stabby_so);
    resolver.register_artifact_path("c.echo", &c_so);
    resolver.register_artifact_path("core.wasm.echo", &core_wasm);
    resolver.register_artifact_path("js.echo", &js_path);
    // 3. Build ONE declarative LoadPlan covering Static, Stabby .so, C .so, Core Wasm, JS
    let mut builder = LoadPlanBuilder::new();
    builder
        .add_plugin(None, entry("static.math", serde_json::Value::Null))
        .unwrap();
    builder
        .add_plugin(None, entry("static.echo", serde_json::Value::Null))
        .unwrap();
    let stabby_log = dir.path().join("stabby_lifecycle.log");
    builder
        .add_plugin(
            None,
            entry(
                "stabby.lifecycle",
                serde_json::json!({ "label": "matrix", "log_path": stabby_log.to_string_lossy() }),
            ),
        )
        .unwrap();
    builder
        .add_plugin(None, entry("c.echo", serde_json::Value::Null))
        .unwrap();
    builder
        .add_plugin(None, entry("core.wasm.echo", serde_json::Value::Null))
        .unwrap();
    builder
        .add_plugin(None, entry("js.echo", serde_json::Value::Null))
        .unwrap();
    let plan = builder.finish().unwrap();
    let root = Context::new();
    let observed_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let obs_c = Arc::clone(&observed_events);
    let obs_reg = root
        .on_wire_prefix_with(
            "",
            cordis_core::event::WireCodecMask::ALL,
            move |_, name, _| {
                let obs_c = Arc::clone(&obs_c);
                let name = name.to_owned();
                async move {
                    obs_c.lock().push(name);
                    Ok::<Option<cordis_core::event::OpaqueWirePayload>, Infallible>(None)
                }
            },
            cordis_core::event::ListenerOptions::default().global(),
        )
        .expect("register wire event observer");
    let outcome = plan.load(&root, &resolver).await;
    assert_eq!(outcome.entries().len(), 6);
    for row in outcome.entries() {
        match row {
            EntryOutcome::Spawned { fiber_handle, .. } => {
                assert_eq!(fiber_handle.state(), FiberState::Active)
            }
            other => panic!("expected Spawned, got {other:?}"),
        }
    }
    // C `.so` and Core Wasm both called `rust.host.math` during activation
    assert_eq!(math_calls.load(Ordering::SeqCst), 2);
    // Both C `.so` and Core Wasm emitted bridged events
    {
        let evs = observed_events.lock();
        assert!(evs.iter().any(|e| e == "matrix.c.started"));
        assert!(evs.iter().any(|e| e == "corewasm.started"));
    }
    // 4. Cross-lane Service conformance matrix (CBOR + JSON across every lane)
    for svc in ["static.echo", "c.echo", "corewasm.echo", "js.echo"] {
        let mut cbor_req = Vec::new();
        ciborium::into_writer(&serde_json::json!({"target": svc}), &mut cbor_req).unwrap();
        let resp = call_portable_service(
            &root,
            svc,
            CodecSet::polyglot_default(),
            CodecId::Cbor,
            cbor_req.clone(),
        )
        .await;
        assert_eq!(resp.codec, CodecId::Cbor);
        assert_eq!(resp.payload, cbor_req);
        let json_req = format!(r#"{{"target":"{svc}"}}"#).into_bytes();
        let resp_json = call_portable_service(
            &root,
            svc,
            CodecSet::new(vec![CodecId::Json]),
            CodecId::Json,
            json_req.clone(),
        )
        .await;
        assert_eq!(resp_json.codec, CodecId::Json);
        assert_eq!(resp_json.payload, json_req);
    }
    assert_eq!(static_echo_calls.load(Ordering::SeqCst), 2);
    assert_eq!(js_echo_calls.load(Ordering::SeqCst), 2);
    // 5. Full teardown -> zero leaked Stores, C instances, Fibers, or services
    drop(obs_reg);
    let _receipt = outcome.shutdown().await;
    assert_eq!(resolver.live_foreign_count(), 0);
    let snap = root.runtime_snapshot();
    assert!(
        snap.fibers()
            .iter()
            .all(|f| f.state() != FiberState::Active || f.name() == "root"),
        "expected no live plugin fibers after shutdown"
    );
    assert_eq!(snap.services().len(), 0);
    // Verify stabby lifecycle plugin actually executed and recorded its log entry.
    let stabby_log_text =
        std::fs::read_to_string(&stabby_log).expect("stabby lifecycle log must be written");
    assert!(
        stabby_log_text.contains("matrix"),
        "expected stabby lifecycle log to contain 'matrix', got: {stabby_log_text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_convergence_realm_isolation_and_failure_rollback() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let trap_wasm = write_core_wasm_echo(dir.path(), true);
    let resolver = UnifiedArtifactResolver::new().expect("init resolver");
    resolver.register_artifact_path("bad.trap.wasm", &trap_wasm);
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let ca = Arc::clone(&calls_a);
    let cb = Arc::clone(&calls_b);
    resolver.register_static("realm.provider.a", move |_| {
        let plugin = ForeignPlugin::new(
            "realm.provider.a",
            Arc::new(EchoProviderExec {
                service: "shared.slot".to_owned(),
                calls: Arc::clone(&ca),
            }),
        );
        let input = plugin.prepare(())?;
        Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
    });
    resolver.register_static("realm.provider.b", move |_| {
        let plugin = ForeignPlugin::new(
            "realm.provider.b",
            Arc::new(EchoProviderExec {
                service: "shared.slot".to_owned(),
                calls: Arc::clone(&cb),
            }),
        );
        let input = plugin.prepare(())?;
        Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
    });

    // Consumer waiting on `late.svc` via declarative `inject`
    struct WaitPlugin;
    impl Plugin for WaitPlugin {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
            Ok(())
        }
    }
    resolver.register_static("pending.consumer", |req| {
        let mut spec = cordis_core::InjectSpec::none();
        for dep in req.inject() {
            if let InjectEntry::Required(name) = dep {
                spec = spec.require(name.clone());
            }
        }
        Ok::<_, Infallible>(PreparedPlugin::from_input(WaitPlugin, ()).with_inject_overlay(spec))
    });

    // Two isolated providers for the same service name `shared.slot` + one pending consumer + one trapping wasm
    let mut e_a = entry("realm.provider.a", serde_json::Value::Null);
    e_a.isolate.push(IsolateEntry {
        service: "shared.slot".to_owned(),
        policy: RealmPolicy::Private,
    });
    let mut e_b = entry("realm.provider.b", serde_json::Value::Null);
    e_b.isolate.push(IsolateEntry {
        service: "shared.slot".to_owned(),
        policy: RealmPolicy::Private,
    });
    let mut e_wait = entry("pending.consumer", serde_json::Value::Null);
    e_wait
        .inject
        .push(InjectEntry::Required("late.svc".to_owned()));

    let mut builder = LoadPlanBuilder::new();
    builder.add_plugin(None, e_a).unwrap();
    builder.add_plugin(None, e_b).unwrap();
    builder.add_plugin(None, e_wait).unwrap();
    builder
        .add_plugin(None, entry("bad.trap.wasm", serde_json::Value::Null))
        .unwrap();
    let plan = builder.finish().unwrap();

    let root = Context::new();
    let outcome = plan.load(&root, &resolver).await;
    let entries = outcome.entries();

    // Isolated realm providers both succeed without colliding
    assert!(matches!(
        &entries[0],
        EntryOutcome::Spawned { fiber_handle, .. } if fiber_handle.state() == FiberState::Active
    ));
    assert!(matches!(
        &entries[1],
        EntryOutcome::Spawned { fiber_handle, .. } if fiber_handle.state() == FiberState::Active
    ));
    // Pending consumer waits for `late.svc`
    let wait_handle = match &entries[2] {
        EntryOutcome::Spawned { fiber_handle, .. } => {
            assert_eq!(fiber_handle.state(), FiberState::Pending);
            fiber_handle.clone()
        }
        other => panic!("expected Spawned(Pending), got {other:?}"),
    };
    // Trapping wasm fails cleanly without poisoning other entries or leaking Stores
    assert!(matches!(&entries[3], EntryOutcome::Failed { .. }));
    assert_eq!(resolver.live_foreign_count(), 0);

    // Providing `late.svc` converges the Pending consumer to Active!
    let late_provider = ForeignPlugin::new(
        "late.provider",
        Arc::new(EchoProviderExec {
            service: "late.svc".to_owned(),
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let late_input = late_provider.prepare(()).unwrap();
    let late_handle = root
        .spawn(PreparedPlugin::from_input(late_provider, late_input))
        .await
        .expect("spawn late.svc");
    let deadline = Instant::now() + Duration::from_secs(2);
    while wait_handle.state() != FiberState::Active {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pending consumer to converge to Active"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(wait_handle.state(), FiberState::Active);

    // Full teardown -> zero leaks
    late_handle.dispose().await.unwrap();
    let _ = outcome.shutdown().await;
    assert_eq!(resolver.live_foreign_count(), 0);
    let snap = root.runtime_snapshot();
    assert!(
        snap.fibers()
            .iter()
            .all(|f| f.state() != FiberState::Active || f.name() == "root"),
        "expected no live plugin fibers after shutdown"
    );
    assert_eq!(snap.services().len(), 0);
}
