//! Ticket 12 end-to-end dynamic plugin hot reload tests:
//! - Versioned/content-hashed staging preventing `SIGBUS` on in-place overwrite
//! - Full `FiberHandle` generation draining (`era_swap`)
//! - Safe native `cdylib` unload policy (`RetainMapping`) across repeated reloads
//! - Dependent Fiber re-convergence & zero Wasm Store / instance leaks
#![cfg(feature = "polyglot-routing")]
#![allow(missing_docs)]

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin};
use cordis_executor::{
    CodecId, CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    PluginExecutor, bind_codec_service,
};
use cordis_loader::hot_reload::{HotReloadController, HotReloadError, HotReloadPolicy};
use cordis_loader::routing::{ArtifactKind, ArtifactRoutingError};
use parking_lot::Mutex;

fn standard_permission_store(
    base: &Path,
) -> (
    Arc<parking_lot::RwLock<cordis_loader::permissions_host::HostPermissionStore>>,
    std::path::PathBuf,
) {
    let lock_path = base.join("cordis.permissions.lock.json");
    let container_root = base.join("containers");
    let cfg = cordis_loader::permissions_host::HostPermissionsConfig::from_toml_str(
        "[permissions]\npreset = \"standard\"\n",
    )
    .expect("parse standard permission config");
    let store = cordis_loader::permissions_host::HostPermissionStore::open(&lock_path, cfg)
        .expect("open standard permission store");
    (Arc::new(parking_lot::RwLock::new(store)), container_root)
}

async fn call_service_json(root: &Context, service: &str) -> serde_json::Value {
    struct CallerExec {
        service: String,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    struct CallerInst {
        service: String,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    impl ForeignInstance for CallerInst {
        type Error = std::io::Error;
        fn activate<'a>(
            &'a mut self,
            context: ForeignContext,
        ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
            let service = self.service.clone();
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
                let bound = bind_codec_service(
                    &context,
                    &svc_name,
                    &contract,
                    &CodecSet::new(vec![CodecId::Json]),
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
                let reply = bound
                    .call("version", b"{}".to_vec())
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                *out.lock() = Some(CodecResponse {
                    codec: CodecId::Json,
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
            let out = Arc::clone(&self.out);
            Box::pin(async move { Ok(CallerInst { service, out }) })
        }
    }

    let out = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        "hotreload.caller",
        Arc::new(CallerExec {
            service: service.to_owned(),
            out: Arc::clone(&out),
        }),
    );
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn caller");
    handle.dispose().await.expect("dispose caller");
    let resp = out.lock().take().expect("caller response");
    serde_json::from_slice(&resp.payload).expect("valid json reply")
}

/// Dependent Rust plugin that counts how many times it has converged to Active
/// (and how many times its cleanup ran on dependency withdrawal).
struct DependentConsumer {
    service: String,
    activations: Arc<AtomicUsize>,
    cleanups: Arc<AtomicUsize>,
}

impl Plugin for DependentConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(self.service.clone())
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        self.activations.fetch_add(1, Ordering::SeqCst);
        let cleanups = Arc::clone(&self.cleanups);
        let _ = ctx.effect_sync(move || {
            cleanups.fetch_add(1, Ordering::SeqCst);
        });
        Ok(())
    }
}

async fn wait_for_active_generation(
    handle: &cordis_core::FiberHandle,
    counter: &AtomicUsize,
    target: usize,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while counter.load(Ordering::SeqCst) < target || handle.state() != FiberState::Active {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for dependent Fiber activations to reach {target} and Active (got {}, {:?})",
            counter.load(Ordering::SeqCst),
            handle.state()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn compile_versioned_c_so(so_path: &Path, service: &str, version_tag: &str) {
    let c_src = format!(
        r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef int32_t (*cordis_host_call_fn)(
    void *host_ctx, uint32_t op, const uint8_t *req_ptr, size_t req_len,
    uint8_t **out_ptr, size_t *out_len
);
typedef struct {{ cordis_host_call_fn host_call; void *user_data; }} CordisHostContext;

#ifdef _WIN32
#define CORDIS_EXPORT __declspec(dllexport)
#else
#define CORDIS_EXPORT
#endif

CORDIS_EXPORT uint8_t *cordis_alloc(size_t len) {{ return (uint8_t *)malloc(len == 0 ? 1 : len); }}
CORDIS_EXPORT void cordis_free(uint8_t *ptr, size_t len) {{ (void)len; free(ptr); }}

CORDIS_EXPORT int32_t cordis_service_dispatch(
    const uint8_t *svc_ptr, size_t svc_len, uint8_t codec,
    const uint8_t *req_ptr, size_t req_len, uint8_t **out_ptr, size_t *out_len
) {{
    (void)svc_ptr; (void)svc_len; (void)codec; (void)req_ptr; (void)req_len;
    const char *reply = "{{\"version\":\"{version_tag}\"}}";
    size_t len = strlen(reply);
    uint8_t *buf = cordis_alloc(len);
    if (!buf) return -4;
    memcpy(buf, reply, len);
    *out_ptr = buf;
    *out_len = len;
    return 0;
}}

CORDIS_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {{
    (void)cfg_ptr; (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL; size_t out_len = 0;
    const char *p = "{{\"service\":\"{service}\",\"codecs\":[\"json\",\"cbor\"]}}";
    int32_t st = ctx->host_call(ctx->user_data, 1, (const uint8_t *)p, strlen(p), &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}}
"#
    );
    let src_path = so_path.with_extension("c");
    std::fs::write(&src_path, c_src).unwrap();
    // Overwrite `so_path` directly in-place to prove versioned staging prevents SIGBUS!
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
        cmd.args(["-O2", "-o"]).arg(so_path).arg(&src_path);
    }
    let out = cmd.output().expect("cc");
    assert!(
        out.status.success(),
        "cc failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_versioned_core_wasm(wasm_path: &Path, version_digit: u8) {
    // Provide service `live.wasm.svc` (len 52) and return `{"ver":<digit>}` (len 9).
    let provide_str = r#"{\"service\":\"live.wasm.svc\",\"codecs\":[\"json\",\"cbor\"]}"#;
    let provide_len = r#"{"service":"live.wasm.svc","codecs":["json","cbor"]}"#.len();
    let reply_str = format!(r#"{{\"ver\":{version_digit}}}"#);
    let reply_len = format!(r#"{{"ver":{version_digit}}}"#).len();

    let wat = format!(
        r#"
(module
  (import "cordis" "cordis_host_call" (func $host_call (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 4096))
  (data (i32.const 1024) "{provide_str}")
  (data (i32.const 1200) "{reply_str}")
  (func (export "cordis_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 16))))
    (local.get $ptr))
  (func (export "cordis_free") (param i32 i32) nop)
  (func (export "cordis_service_dispatch")
    (param i32 i32 i32 i32 i32)
    (param $out_ptr_ptr i32) (param $out_len_ptr i32) (result i32)
    (local $dst i32) (local $i i32)
    (local.set $dst (call 1 (i32.const {reply_len})))
    (block $done
      (loop $copy
        (br_if $done (i32.ge_u (local.get $i) (i32.const {reply_len})))
        (i32.store8 (i32.add (local.get $dst) (local.get $i))
                    (i32.load8_u (i32.add (i32.const 1200) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (i32.store (local.get $out_ptr_ptr) (local.get $dst))
    (i32.store (local.get $out_len_ptr) (i32.const {reply_len}))
    (i32.const 0))
  (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
    (call $host_call (i32.const 1) (i32.const 1024) (i32.const {provide_len}) (i32.const 512) (i32.const 516)))
)
"#
    );
    let wasm = wat::parse_str(&wat).expect("parse versioned core wasm");
    std::fs::write(wasm_path, wasm).unwrap();
}

fn ensure_stabby_lifecycle_so() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../cordis-executor/fixtures/stabby-lifecycle-fixture");
            let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
                .join("stabby-lifecycle-fixture-dynamic-hot-reload");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_native_so_in_place_overwrite_reconverges_dependents_without_sigbus() {
    let base = tempfile::TempDir::new().expect("create tempdir");
    let staging = base.path().join("staging");
    let so_path = base.path().join(format!(
        "{}live_plugin{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));

    // Compile v1
    compile_versioned_c_so(&so_path, "live.so.svc", "v1");

    let root = Context::new();
    let (perm_store, container_root) = standard_permission_store(base.path());
    let controller = HotReloadController::new(root.clone(), &staging, HotReloadPolicy::default())
        .expect("create HotReloadController")
        .with_permission_store(perm_store, container_root);

    // Mount v1
    let r1 = controller
        .mount("live.so", &so_path, serde_json::Value::Null, vec![])
        .await
        .expect("mount v1");
    assert_eq!(r1.previous_generation, None);
    assert_eq!(r1.new_generation, 1);
    assert_eq!(r1.artifact_kind, ArtifactKind::CAbiCdylib);
    assert_ne!(r1.staged_path, so_path);
    assert_eq!(
        call_service_json(&root, "live.so.svc").await,
        serde_json::json!({"version": "v1"})
    );

    // Spawn dependent Fiber watching `live.so.svc`
    let activations = Arc::new(AtomicUsize::new(0));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let dep = DependentConsumer {
        service: "live.so.svc".to_owned(),
        activations: Arc::clone(&activations),
        cleanups: Arc::clone(&cleanups),
    };
    let dep_handle = root
        .spawn(PreparedPlugin::from_input(dep, ()))
        .await
        .expect("spawn dependent");
    wait_for_active_generation(&dep_handle, &activations, 1).await;
    assert_eq!(dep_handle.state(), FiberState::Active);

    // Overwrite `liblive_plugin.so` IN-PLACE on disk with v2 while v1 is active (no SIGBUS!)
    compile_versioned_c_so(&so_path, "live.so.svc", "v2");
    let r2 = controller.reload("live.so", None).await.expect("reload v2");
    assert_eq!(r2.previous_generation, Some(1));
    assert_eq!(r2.new_generation, 2);
    assert_ne!(r2.staged_path, r1.staged_path);
    assert_ne!(r2.sha256_hex, r1.sha256_hex);
    assert_eq!(r1.fiber_handle.state(), FiberState::Disposed);
    assert_eq!(r2.fiber_handle.state(), FiberState::Active);
    assert!(
        !r1.staged_path.exists(),
        "retired gen 1 ArtifactStagingDir copy should be deleted even under RetainMapping"
    );

    // Dependent Fiber cleaned up gen 1 and re-converged onto gen 2!
    wait_for_active_generation(&dep_handle, &activations, 2).await;
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(dep_handle.state(), FiberState::Active);
    assert_eq!(
        call_service_json(&root, "live.so.svc").await,
        serde_json::json!({"version": "v2"})
    );

    // Overwrite IN-PLACE again with v3 -> repeated reload with RetainMapping never segfaults
    compile_versioned_c_so(&so_path, "live.so.svc", "v3");
    let r3 = controller.reload("live.so", None).await.expect("reload v3");
    assert_eq!(r3.previous_generation, Some(2));
    assert_eq!(r3.new_generation, 3);
    wait_for_active_generation(&dep_handle, &activations, 3).await;
    assert_eq!(
        call_service_json(&root, "live.so.svc").await,
        serde_json::json!({"version": "v3"})
    );

    // Corrupt overwrite fails fast with CAbiLoad and preserves running v3 generation!
    std::fs::write(&so_path, b"not-a-valid-elf-library").unwrap();
    let corrupt_err = controller
        .reload("live.so", None)
        .await
        .expect_err("corrupt overwrite must fail reload");
    assert!(
        matches!(
            corrupt_err,
            HotReloadError::Routing(ArtifactRoutingError::CAbiLoad { .. })
        ),
        "expected CAbiLoad error on corrupt native library, got: {corrupt_err}"
    );
    assert_eq!(
        call_service_json(&root, "live.so.svc").await,
        serde_json::json!({"version": "v3"})
    );
    assert!(
        !r2.staged_path.exists(),
        "retired gen 2 ArtifactStagingDir copy should be deleted even under RetainMapping"
    );

    dep_handle.dispose().await.unwrap();
    controller.shutdown_all().await.unwrap();
    assert_eq!(controller.resolver().live_foreign_count(), 0);
    assert!(
        !r3.staged_path.exists(),
        "gen 3 ArtifactStagingDir copy should be deleted on shutdown_all even under RetainMapping"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_wasm_module_drains_stores_and_observes_updated_behavior() {
    let base = tempfile::TempDir::new().expect("create tempdir");
    let staging = base.path().join("staging");
    let wasm_path = base.path().join("live_plugin.wasm");

    write_versioned_core_wasm(&wasm_path, 1);

    let root = Context::new();
    let (perm_store, container_root) = standard_permission_store(base.path());
    let controller = HotReloadController::new(root.clone(), &staging, HotReloadPolicy::default())
        .expect("create HotReloadController")
        .with_permission_store(perm_store, container_root);

    let r1 = controller
        .mount("live.wasm", &wasm_path, serde_json::Value::Null, vec![])
        .await
        .expect("mount wasm v1");
    assert_eq!(r1.artifact_kind, ArtifactKind::CoreWasmModule);
    assert_eq!(controller.resolver().wasm_executor().live_store_count(), 1);
    assert_eq!(
        call_service_json(&root, "live.wasm.svc").await,
        serde_json::json!({"ver": 1})
    );

    let activations = Arc::new(AtomicUsize::new(0));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let dep = DependentConsumer {
        service: "live.wasm.svc".to_owned(),
        activations: Arc::clone(&activations),
        cleanups: Arc::clone(&cleanups),
    };
    let dep_handle = root
        .spawn(PreparedPlugin::from_input(dep, ()))
        .await
        .expect("spawn dependent");
    wait_for_active_generation(&dep_handle, &activations, 1).await;

    // Overwrite `.wasm` on disk with v2 and reload
    write_versioned_core_wasm(&wasm_path, 2);
    let r2 = controller
        .reload("live.wasm", None)
        .await
        .expect("reload wasm v2");
    assert_eq!(r2.previous_generation, Some(1));
    assert_eq!(r2.new_generation, 2);
    assert_eq!(r1.fiber_handle.state(), FiberState::Disposed);
    // Previous Wasm Store was completely drained before gen 2 spawned!
    assert_eq!(controller.resolver().wasm_executor().live_store_count(), 1);

    wait_for_active_generation(&dep_handle, &activations, 2).await;
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(
        call_service_json(&root, "live.wasm.svc").await,
        serde_json::json!({"ver": 2})
    );

    dep_handle.dispose().await.unwrap();
    controller.shutdown_all().await.unwrap();
    assert_eq!(controller.resolver().wasm_executor().live_store_count(), 0);
    assert_eq!(controller.resolver().live_foreign_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_stabby_cdylib_enforces_retain_mapping_across_repeated_reloads() {
    let base = tempfile::TempDir::new().expect("create tempdir");
    let staging = base.path().join("staging");

    let src_stabby = ensure_stabby_lifecycle_so();
    let live_stabby = base.path().join(format!(
        "{}live_stabby{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::copy(src_stabby, &live_stabby).unwrap();
    let log_path = base.path().join("stabby_reload.log");

    let root = Context::new();
    let controller = HotReloadController::new(root.clone(), &staging, HotReloadPolicy::default())
        .expect("create HotReloadController");

    let r1 = controller
        .mount(
            "live.stabby",
            &live_stabby,
            serde_json::json!({ "label": "gen-1", "log_path": log_path.to_string_lossy() }),
            vec![],
        )
        .await
        .expect("mount stabby gen 1");
    assert_eq!(r1.artifact_kind, ArtifactKind::StabbyCdylib);
    assert_eq!(r1.fiber_handle.state(), FiberState::Active);

    // Reload gen 2 & gen 3 with in-place copy overwrite + new configs
    std::fs::copy(src_stabby, &live_stabby).unwrap();
    let r2 = controller
        .reload(
            "live.stabby",
            Some(serde_json::json!({ "label": "gen-2", "log_path": log_path.to_string_lossy() })),
        )
        .await
        .expect("reload stabby gen 2");
    assert_eq!(r1.fiber_handle.state(), FiberState::Disposed);
    assert_eq!(r2.fiber_handle.state(), FiberState::Active);
    assert_ne!(r1.staged_path, r2.staged_path);

    std::fs::copy(src_stabby, &live_stabby).unwrap();
    let r3 = controller
        .reload(
            "live.stabby",
            Some(serde_json::json!({ "label": "gen-3", "log_path": log_path.to_string_lossy() })),
        )
        .await
        .expect("reload stabby gen 3");
    assert_eq!(r2.fiber_handle.state(), FiberState::Disposed);
    assert_eq!(r3.fiber_handle.state(), FiberState::Active);
    assert_ne!(r2.staged_path, r3.staged_path);

    controller.shutdown_all().await.unwrap();
    assert_eq!(r3.fiber_handle.state(), FiberState::Disposed);

    let log_text = std::fs::read_to_string(&log_path).expect("read stabby lifecycle log");
    assert!(log_text.contains("gen-1"));
    assert!(log_text.contains("gen-2"));
    assert!(log_text.contains("gen-3"));
}

#[path = "../../../tests/support/harness.rs"]
mod harness;

harness::cordis_test! {
    timeout_ms = 30_000,
    async fn hot_reload_bundle_transition_guards_and_fat_macho_header_rejections_hold() {
        use sha2::{Digest as _, Sha256};

        let base = tempfile::TempDir::new().expect("create tempdir");
        // Invalid non-directory staging parent path fails closed (`hot_reload.rs:292-294`).
        let regular_file = base.path().join("not_a_dir");
        std::fs::write(&regular_file, b"file").unwrap();
        assert!(
            HotReloadController::new(
                Context::new(),
                regular_file.join("staging"),
                HotReloadPolicy::default(),
            )
            .is_err()
        );

        // Truncated Fat Mach-O 32-bit (`0xCAFEBABE`) and 64-bit (`0xCAFEBABF`) headers
        // fail closed during native object routing (`routing.rs:606-616`).
        let staging = base.path().join("staging");
        let controller = HotReloadController::new(
            Context::new(),
            &staging,
            HotReloadPolicy::default(),
        )
        .expect("create controller");
        for (name, magic) in [
            ("fat32.dylib", [0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00]),
            ("fat64.dylib", [0xCA, 0xFE, 0xBA, 0xBF, 0x00, 0x00]),
        ] {
            let p = base.path().join(name);
            std::fs::write(&p, magic).unwrap();
            let err = controller
                .mount("bad.macho", &p, serde_json::Value::Null, vec![])
                .await
                .expect_err("truncated Fat Mach-O must fail closed");
            assert!(matches!(
                err,
                HotReloadError::Routing(ArtifactRoutingError::CAbiLoad { .. })
            ));
        }

        // Raw non-bundle -> bundle manifest upgrade rejection (`hot_reload.rs:1669-1675`).
        let noop_wasm_bytes = wat::parse_str(
            r#"(module
                (memory (export "memory") 1)
                (func (export "cordis_alloc") (param i32) (result i32) (i32.const 64))
                (func (export "cordis_free") (param i32 i32))
                (func (export "cordis_plugin_entry") (param i32 i32) (result i32) (i32.const 0))
            )"#,
        )
        .expect("compile noop core wasm");
        let raw_slot = base.path().join("raw_to_bundle_slot");
        std::fs::write(&raw_slot, &noop_wasm_bytes).unwrap();
        let (perm_store, container_root) = standard_permission_store(base.path());
        let bundle_ctrl = HotReloadController::new(
            Context::new(),
            base.path().join("staging_bundle"),
            HotReloadPolicy::default(),
        )
        .expect("bundle controller")
        .with_permission_store(perm_store, container_root);

        bundle_ctrl
            .mount("raw.plugin", &raw_slot, serde_json::Value::Null, vec![])
            .await
            .expect("mount raw wasm");
        let wasm_digest = format!("sha256:{:x}", Sha256::digest(&noop_wasm_bytes));
        let make_manifest = |plugin_id: &str| {
            serde_json::json!({
                "bundle_schema": 1,
                "plugin_id": plugin_id,
                "version": "1.0.0",
                "host_compat": ">=0.1.0",
                "permissions": {
                    "schema_version": 1,
                    "defines": [],
                    "required": [],
                    "optional": []
                },
                "artifacts": [{
                    "target": "wasm",
                    "abi": "core-wasm-v1",
                    "triple": "wasm32-unknown-unknown",
                    "entry": "plugin.wasm",
                    "artifact_digest": wasm_digest,
                    "required_caps": ["cordis.abi.v1"]
                }]
            })
        };
        std::fs::remove_file(&raw_slot).unwrap();
        std::fs::create_dir_all(&raw_slot).unwrap();
        std::fs::write(raw_slot.join("plugin.wasm"), &noop_wasm_bytes).unwrap();
        std::fs::write(
            raw_slot.join("cordis.bundle.json"),
            serde_json::to_string_pretty(&make_manifest("org.example.raw_promoted")).unwrap(),
        )
        .unwrap();
        let promote_err = bundle_ctrl
            .reload("raw.plugin", None)
            .await
            .expect_err("raw->bundle transition must be rejected");
        assert!(promote_err
            .to_string()
            .contains("cannot transition raw non-bundle plugin"));

        // Bundle `plugin_id` mutation & bundle -> non-bundle downgrade rejections (`1650-1686`).
        let bdir = base.path().join("bundle_mut");
        std::fs::create_dir_all(&bdir).unwrap();
        let bwasm = bdir.join("plugin.wasm");
        std::fs::write(&bwasm, &noop_wasm_bytes).unwrap();
        let manifest_file = bdir.join("cordis.bundle.json");
        std::fs::write(
            &manifest_file,
            serde_json::to_string_pretty(&make_manifest("org.example.bundle_one")).unwrap(),
        )
        .unwrap();
        bundle_ctrl
            .mount("org.example.bundle_one", &bdir, serde_json::json!({}), vec![])
            .await
            .expect("mount initial bundle");

        std::fs::write(
            &manifest_file,
            serde_json::to_string_pretty(&make_manifest("org.example.bundle_two")).unwrap(),
        )
        .unwrap();
        let id_err = bundle_ctrl
            .reload("org.example.bundle_one", None)
            .await
            .expect_err("bundle plugin_id change must be rejected");
        assert!(id_err.to_string().contains("plugin_id changed"));

        std::fs::remove_file(&manifest_file).unwrap();
        let downgrade_err = bundle_ctrl
            .reload("org.example.bundle_one", None)
            .await
            .expect_err("bundle->non-bundle downgrade must be rejected");
        assert!(downgrade_err
            .to_string()
            .contains("cannot downgrade bundle plugin"));

        bundle_ctrl.shutdown_all().await.unwrap();
    }
}
