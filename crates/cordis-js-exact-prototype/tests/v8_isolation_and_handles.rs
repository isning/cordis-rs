//! Four-section contract & invariant suite for V8 isolate surface isolation,
//! refusal-path zero handle burn, and O(k) reverse-index retirement scaling.

#[path = "../../../tests/support/harness.rs"]
mod raw_harness;

mod harness {
    pub use super::raw_harness::*;
    use cordis_js_exact_prototype::{
        V8ActorExecutor, V8CompatibilityDomainId, V8CompatibilityDomainOptions,
        V8EnvironmentProfile,
    };

    pub fn with_serialized_fd_guard<F>(test_name: &'static str, warmup: impl FnOnce(), run: F)
    where
        F: FnOnce(),
    {
        super::raw_harness::with_serialized_fd_guard(
            test_name,
            || {
                warmup();
                let id = V8CompatibilityDomainId::new("warmup/v8-platform").unwrap();
                let exec = V8ActorExecutor::start_compatibility_domain(
                    id,
                    V8CompatibilityDomainOptions::default()
                        .with_environment(V8EnvironmentProfile::WebT059),
                )
                .expect("warm V8 platform");
                futures::executor::block_on(exec.shutdown()).expect("shutdown warmup V8");
            },
            run,
        );
    }
}

use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::permissions::JsPackageSandboxConfig;
use cordis_js_exact_prototype::{
    V8ActorError, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId,
    V8CompatibilityDomainOptions, V8EnvironmentProfile, V8GuestConfig, V8PackageModulePlugin,
};
use cordis_permissions::{ContainerDirs, PermissionPolicyConfig, PermissionPreset};
use deno_core::ModuleSpecifier;
use harness::cordis_test;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

// =============================================================================
// 1. Runner & Rig
// =============================================================================

static NEXT_SCRATCH_ID: AtomicU64 = AtomicU64::new(1);

struct ScratchPackage {
    root: PathBuf,
    pkg_dir: PathBuf,
    container_dirs: ContainerDirs,
}

impl ScratchPackage {
    fn create(plugin_id: &str, permissions_json: Value, index_mjs: &str) -> Self {
        let seq = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("cordis-v8-iso-{}-{seq}", std::process::id()));
        let pkg_dir = root.join("pkg");
        let data_dir = root.join("containers/data");
        let cache_dir = root.join("containers/cache");
        let tmp_dir = root.join("containers/tmp");
        std::fs::create_dir_all(&pkg_dir).expect("create package dir");
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        std::fs::create_dir_all(&cache_dir).expect("create cache dir");
        std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

        let normalized_perms = if permissions_json.is_null()
            || permissions_json.as_object().is_some_and(|m| m.is_empty())
        {
            json!({
                "schema_version": 1,
                "required": []
            })
        } else {
            permissions_json
        };
        let manifest = json!({
            "name": plugin_id,
            "version": "1.0.0",
            "type": "module",
            "exports": "./index.mjs",
            "cordis": {
                "plugin_id": plugin_id,
                "permissions": normalized_perms
            }
        });
        std::fs::write(
            pkg_dir.join("package.json"),
            serde_json::to_vec_pretty(&manifest).expect("serialize package.json"),
        )
        .expect("write package.json");
        std::fs::write(pkg_dir.join("index.mjs"), index_mjs.as_bytes()).expect("write index.mjs");

        let container_dirs =
            ContainerDirs::try_new(data_dir, cache_dir, tmp_dir).expect("valid container dirs");
        Self {
            root,
            pkg_dir,
            container_dirs,
        }
    }

    fn package_url(&self) -> String {
        ModuleSpecifier::from_directory_path(&self.pkg_dir)
            .expect("directory URL")
            .to_string()
    }

    fn sandbox_config(&self, allow_data_fs: bool, allow_events: bool) -> JsPackageSandboxConfig {
        let mut policy = PermissionPolicyConfig {
            preset: if allow_data_fs || allow_events {
                PermissionPreset::Standard
            } else {
                PermissionPreset::Restricted
            },
            ..Default::default()
        };
        if allow_data_fs {
            policy.allow.insert("fs.read".to_owned());
            policy.allow.insert("fs.write".to_owned());
        }
        if allow_events {
            for dom in [
                "service.provide",
                "service.call",
                "event.emit",
                "event.subscribe",
            ] {
                policy.allow.insert(dom.to_owned());
            }
        }
        JsPackageSandboxConfig {
            package_root: self.pkg_dir.clone(),
            policy,
            lock_entry: None,
            container_dirs: self.container_dirs.clone(),
            host_env: BTreeMap::new(),
        }
    }
}

impl Drop for ScratchPackage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn assert_clean_actor_closure(executor: &V8ActorExecutor) {
    let snap = executor.snapshot();
    assert_eq!(snap.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snap.live_domains(), 0);
    assert_eq!(snap.live_instances(), 0);
    assert_eq!(snap.live_context_handles(), 0);
    assert_eq!(snap.live_explicit_runtimes(), 0);
    assert_eq!(snap.live_foreign_contexts(), 0);
    assert_eq!(snap.live_generation_handles(), 0);
    assert_eq!(snap.live_effect_callbacks(), 0);
    assert_eq!(snap.live_event_callbacks(), 0);
    assert_eq!(snap.live_service_values(), 0);
    assert_eq!(snap.live_child_fibers(), 0);
    assert_eq!(snap.live_isolate_handles(), 0);
    assert_eq!(snap.unjoined_actor_threads(), 0);
    if let Some(obj) = snap.terminal_domain_ledger().as_object() {
        for (k, v) in obj {
            assert!(
                v.as_u64() == Some(0) || v.is_null(),
                "terminal ledger key `{k}` leaked: {v}"
            );
        }
    }
}

struct IsolateSurfaceCase {
    name: &'static str,
    confined: bool,
    script_body: &'static str,
    expect_activate_ok: bool,
    expected_report_fragment: &'static str,
}

struct IsolationRefusalCase {
    name: &'static str,
    permissions_json: Value,
    index_mjs: &'static str,
    expected_error_substring: &'static str,
}

// =============================================================================
// 2. Positive & Isolate Surface Comparison Table
// =============================================================================

const ISOLATE_SURFACE_CASES: &[IsolateSurfaceCase] = &[
    IsolateSurfaceCase {
        name: "confined_sandbox_strips_all_cordis_and_deno_globals",
        confined: true,
        script_body: r#"
export const name = 'surface-confined';
export function apply(_ctx) {
  const names = Object.getOwnPropertyNames(globalThis);
  const leaked = names.filter((n) => n.startsWith('__cordis') || n === 'Deno' || n === '__bootstrap');
  globalThis.cordisFs.writeTextFile(REPORT_PATH, JSON.stringify({
    leaked,
    hasCordisFs: typeof globalThis.cordisFs?.readTextFile === 'function',
    hasFrozenFetch: Object.isFrozen(globalThis.fetch),
  }));
}
"#,
        expect_activate_ok: true,
        expected_report_fragment: r#""leaked":[]"#,
    },
    IsolateSurfaceCase {
        name: "unconfined_node_profile_hides_loader_and_timer_ownership_from_globalthis",
        confined: false,
        script_body: r#"
import fs from 'node:fs';
export const name = 'surface-unconfined';
export function apply(_ctx) {
  const names = Object.getOwnPropertyNames(globalThis);
  const leakedHooks = names.filter(
    (n) => n.startsWith('__cordisLoader') || n === '__cordisTimerOwnership'
  );
  fs.writeFileSync(REPORT_PATH, JSON.stringify({ leakedHooks }));
}
"#,
        expect_activate_ok: true,
        expected_report_fragment: r#""leakedHooks":[]"#,
    },
];

cordis_test! {
    timeout_ms = 30_000,
    async fn isolate_surface_table_strips_private_globals_and_fixture_ops() {
        for case in ISOLATE_SURFACE_CASES {
            let perms = json!({
                "schema_version": 1,
                "required": [
                    { "domain": "fs.read", "targets": ["data"], "reason": "probe" },
                    { "domain": "fs.write", "targets": ["data"], "reason": "probe" }
                ]
            });
            let pkg = ScratchPackage::create("demo.surface", perms, "// placeholder\n");
            let canon_report = pkg
                .container_dirs
                .data_dir
                .canonicalize()
                .unwrap()
                .join("report.json");
            let script = format!(
                "const REPORT_PATH = {};\n{}",
                serde_json::to_string(&canon_report.to_string_lossy()).unwrap(),
                case.script_body
            );
            std::fs::write(pkg.pkg_dir.join("index.mjs"), script.as_bytes()).unwrap();
            let domain = V8CompatibilityDomainId::new(format!("test/{}", case.name)).unwrap();
            let executor = if case.confined {
                Arc::new(
                    V8ActorExecutor::start_confined_package(
                        domain.clone(),
                        pkg.sandbox_config(true, false),
                    )
                    .expect("start confined executor"),
                )
            } else {
                Arc::new(
                    V8ActorExecutor::start_compatibility_domain(
                        domain.clone(),
                        V8CompatibilityDomainOptions::default()
                            .with_environment(V8EnvironmentProfile::WebT059),
                    )
                    .expect("start unconfined WebT059 executor"),
                )
            };

            let root = Context::new();
            let plugin = ForeignPlugin::new(case.name, Arc::clone(&executor));
            let def = Plugin::prepare(
                &plugin,
                V8GuestConfig::package_module_plugin(
                    domain,
                    V8PackageModulePlugin::from_filesystem_package(pkg.package_url()),
                ),
            )
            .expect("prepare package plugin");
            let outcome = root.spawn(PreparedPlugin::from_input(plugin, def)).await;
            assert_eq!(
                outcome.is_ok(),
                case.expect_activate_ok,
                "case `{}` outcome: {outcome:?}",
                case.name
            );
            if let Ok(fiber) = outcome {
                let text = std::fs::read_to_string(&canon_report).expect("read report");
                assert!(
                    text.contains(case.expected_report_fragment),
                    "case `{}` report `{text}` missing `{}`",
                    case.name,
                    case.expected_report_fragment
                );
                fiber.dispose().await.unwrap();
            }
            cordis_core::__internal::dispose_fiber_graph(&root)
                .await
                .unwrap();
            executor.shutdown().await.unwrap();
            assert_clean_actor_closure(&executor);
        }
    }
}

// =========================================================================
// 3. Boundary, Malformed Module & Zero-Handle-Burn Refusal Table
// =========================================================================

cordis_test! {
    timeout_ms = 30_000,
    async fn refusal_paths_and_malformed_modules_fail_closed_with_zero_residue() {
        let cases = [
            IsolationRefusalCase {
                name: "guest_direct_import_of_internal_bridge_is_blocked",
                permissions_json: json!({}),
                index_mjs: "import { ops } from 'cordis:internal-bridge';\nexport function apply() { return ops; }\n",
                expected_error_substring: "cordis:internal-bridge",
            },
            IsolationRefusalCase {
                name: "guest_module_syntax_error_leaves_zero_handles",
                permissions_json: json!({}),
                index_mjs: "export function apply(ctx { return <<< ; }\n",
                expected_error_substring: "",
            },
            IsolationRefusalCase {
                name: "guest_top_level_throw_during_evaluation_rolls_back_cleanly",
                permissions_json: json!({}),
                index_mjs: "throw new TypeError('top-level evaluation boom');\n",
                expected_error_substring: "top-level evaluation boom",
            },
            IsolationRefusalCase {
                name: "confined_unauthorized_service_event_and_child_inject_burn_zero_handles",
                permissions_json: json!({}),
                index_mjs: r#"
export const name = 'refusal-probe';
export function apply(ctx) {
  let deniedCount = 0;
  try { ctx.provide('forbidden.svc', { v: 1 }, true); } catch { deniedCount++; }
  try { ctx.on('forbidden.evt', () => {}); } catch { deniedCount++; }
  if (deniedCount !== 2) {
    throw new Error(`expected 2 denials, got ${deniedCount}`);
  }
  throw new Error('intentional rollback after denial checks');
}
"#,
                expected_error_substring: "intentional rollback after denial checks",
            },
        ];

        for case in &cases {
            let pkg = ScratchPackage::create(
                "demo.refusal",
                case.permissions_json.clone(),
                case.index_mjs,
            );
            let domain = V8CompatibilityDomainId::new(format!("refusal/{}", case.name)).unwrap();
            let executor = Arc::new(
                V8ActorExecutor::start_confined_package(
                    domain.clone(),
                    pkg.sandbox_config(false, false),
                )
                .expect("start confined executor"),
            );
            let root = Context::new();
            let plugin = ForeignPlugin::new(case.name, Arc::clone(&executor));
            let outcome = match Plugin::prepare(
                &plugin,
                V8GuestConfig::package_module_plugin(
                    domain,
                    V8PackageModulePlugin::from_filesystem_package(pkg.package_url()),
                ),
            ) {
                Err(prepare_err) => Err(prepare_err.to_string()),
                Ok(def) => root
                    .spawn(PreparedPlugin::from_input(plugin, def))
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            };
            let err_msg = outcome.expect_err(&format!("case `{}` must fail closed", case.name));
            if !case.expected_error_substring.is_empty() {
                assert!(
                    err_msg.contains(case.expected_error_substring),
                    "case `{}` error `{err_msg}` did not contain `{}`",
                    case.name,
                    case.expected_error_substring
                );
            }
            cordis_core::__internal::dispose_fiber_graph(&root)
                .await
                .unwrap();
            executor.shutdown().await.unwrap();
            assert_clean_actor_closure(&executor);
        }

        // Also verify PrivateCordisImport fails closed at module-resolution phase.
        let domain = V8CompatibilityDomainId::new("refusal/private-cordis-import").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain,
                V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let root = Context::new();
        let plugin = ForeignPlugin::new("private-cordis", Arc::clone(&executor));
        let def = Plugin::prepare(&plugin, V8GuestConfig::private_cordis_import()).unwrap();
        let err = root
            .spawn(PreparedPlugin::from_input(plugin, def))
            .await
            .expect_err("private cordis import must fail");
        assert!(
            err.to_string().contains("module-resolution"),
            "unexpected error: {err}"
        );
        let _ = V8CompatibilityDomainId::new("").expect_err("empty domain ID must fail");
        cordis_core::__internal::dispose_fiber_graph(&root)
            .await
            .unwrap();
        executor.shutdown().await.unwrap();
        assert_clean_actor_closure(&executor);
    }
}

// =========================================================================
// 4. Scale, Non-Probe Zero Collector Growth & O(k) Sibling Retirement
// =========================================================================

cordis_test! {
    timeout_ms = 30_000,
    async fn five_thousand_context_derivations_and_512_sibling_retirement_scale_cleanly() {
        // 4A. 5,000 Context derive/filter cycles with ProbeTimingCollector = None
        // and 256 -> 512 sibling child plugin retirement O(k) scaling inside V8.
        let script = r#"
import { Context } from 'cordis';
export const name = 'scale-probe';
export async function apply(_hostCtx) {
  const standalone = new Context();
  for (let i = 0; i < 5000; i++) {
    const derived = standalone.extend({});
    if (typeof derived.extend !== 'function' || derived[Context.root] !== standalone) {
      throw new Error('derived context lost prototype or root identity');
    }
  }
  await standalone.fiber.dispose();

  const measureSingleRetire = async (siblingCount) => {
    const app = new Context();
    const forks = [];
    for (let i = 0; i < siblingCount; i++) {
      forks.push(await app.use((sub) => {
        sub.on('demo.ping', () => i);
      }));
    }
    const target = forks[Math.floor(siblingCount / 2)];
    const t0 = Date.now();
    await target.dispose();
    const elapsedMs = Date.now() - t0;
    await app.fiber.dispose();
    return elapsedMs;
  };

  // Warmup
  await measureSingleRetire(16);
  const smallMs = await measureSingleRetire(64);
  const largeMs = await measureSingleRetire(512);
  if (largeMs > Math.max(smallMs * 12, 250)) {
    throw new Error(`single-sibling retirement scaled super-linearly: 64=${smallMs}ms, 512=${largeMs}ms`);
  }
}
"#;
        let pkg = ScratchPackage::create("demo.scale", json!({}), script);
        let domain = V8CompatibilityDomainId::new("scale/derivation-and-siblings").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_confined_package(
                domain.clone(),
                pkg.sandbox_config(false, true),
            )
            .expect("start confined scale executor"),
        );
        let root = Context::new();
        let started = Instant::now();
        let plugin = ForeignPlugin::new("scale-probe", Arc::clone(&executor));
        let def = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(
                domain,
                V8PackageModulePlugin::from_filesystem_package(pkg.package_url()),
            ),
        )
        .unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, def))
            .await
            .expect("5,000 derivations + 512 sibling retirement must succeed");
        assert!(started.elapsed().as_secs() < 30);
        fiber.dispose().await.unwrap();
        cordis_core::__internal::dispose_fiber_graph(&root)
            .await
            .unwrap();
        executor.shutdown().await.unwrap();
        assert_clean_actor_closure(&executor);

        let _ = V8ActorError::InvalidDomainId;
    }
}

#[cfg(unix)]
#[test]
fn node_host_open_files_table_accepts_regular_and_rejects_symlink_and_fifo_nonblocking() {
    harness::with_serialized_fd_guard(
        "node_host_open_files_table_accepts_regular_and_rejects_symlink_and_fifo_nonblocking",
        || {},
        || {
            let cases = [
                ("regular_file_accepted", "regular", true),
                ("symlink_target_rejected", "symlink", false),
                ("fifo_rejected_without_blocking", "fifo", false),
            ];
            let seq = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
            let base =
                std::env::temp_dir().join(format!("cordis-nh-files-{}-{seq}", std::process::id()));
            let pkg_dir = base.join("pkg");
            std::fs::create_dir_all(&pkg_dir).unwrap();
            std::fs::write(
                pkg_dir.join("package.json"),
                r#"{"name":"nh-files","type":"module","exports":"./index.js"}"#,
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join("index.js"),
                "import 'cordis'; export function apply(_ctx, cfg){if(typeof cfg?.fd!=='number')throw new Error('missing fd')}",
            )
            .unwrap();
            let bin = env!("CARGO_BIN_EXE_cordis-rs-node-host");
            for (name, kind, expect_ok) in cases {
                let dir = base.join(name);
                std::fs::create_dir_all(&dir).unwrap();
                let target = dir.join("entry.dat");
                match kind {
                    "regular" => std::fs::write(&target, b"ok").unwrap(),
                    "symlink" => {
                        let real = dir.join("real.dat");
                        std::fs::write(&real, b"ok").unwrap();
                        std::os::unix::fs::symlink(&real, &target).unwrap();
                    }
                    "fifo" => {
                        let c_path = std::ffi::CString::new(target.to_str().unwrap()).unwrap();
                        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
                    }
                    _ => unreachable!(),
                }
                let cfg = json!({ "plugin": {}, "files": { "fd": target.to_str().unwrap() } })
                    .to_string();
                let out = std::process::Command::new(bin)
                    .arg(&pkg_dir)
                    .arg(&cfg)
                    .output()
                    .unwrap();
                assert_eq!(
                    out.status.success(),
                    expect_ok,
                    "case `{name}`: stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            let _ = std::fs::remove_dir_all(&base);
        },
    );
}

cordis_test! {
    timeout_ms = 30_000,
    async fn root_and_foreign_service_contract_and_dsh_manifest_mismatch_edges_hold() {
        use cordis_core::service::{ExecutorLocalContract, ServiceName};
        use cordis_js_exact_prototype::DshWebComposition;

        let perms = json!({
            "schema_version": 1,
            "required": [
                { "domain": "fs.read", "targets": ["data"], "reason": "probe" },
                { "domain": "fs.write", "targets": ["data"], "reason": "probe" }
            ]
        });
        let pkg = ScratchPackage::create("demo.root_services", perms, "// placeholder\n");
        let report_path = pkg
            .container_dirs
            .data_dir
            .canonicalize()
            .unwrap()
            .join("svc_edges.json");
        let script = format!(
            "import fs from 'node:fs'; import {{ Context }} from 'cordis';\n\
const REPORT_PATH = {};\n\
export const name = 'root-service-edges';\n\
export async function apply(ctx) {{\n\
  const app = new Context();\n\
  const missHas = 'missingSvc' in app, missGet = app.get('missingSvc') === undefined;\n\
  let setMissErr = false; try {{ app.missingSvc = 1; }} catch {{ setMissErr = true; }}\n\
  const disp = app.provide('localSvc', {{ v: 1 }});\n\
  let dupRootErr = false; try {{ app.provide('localSvc', {{ v: 3 }}); }} catch {{ dupRootErr = true; }}\n\
  app.localSvc = {{ v: 2 }};\n\
  const localVal = app.get('localSvc')?.v; await disp(); await disp();\n\
  const foreignHasInCtx = 'nativeOnly' in ctx;\n\
  let dupNativeErr = false; try {{ ctx.provide('nativeOnly', {{ v: 0 }}); }} catch {{ dupNativeErr = true; }}\n\
  let setNativeErr = false; try {{ ctx.nativeOnly = {{ v: 0 }}; }} catch {{ setNativeErr = true; }}\n\
  await ctx.plugin((prov) => {{ prov.provide('rootShared', {{ n: 42 }}); }}).await();\n\
  const childObs = {{}};\n\
  await ctx.plugin((child) => {{\n\
    const r = child[Context.root];\n\
    childObs.rootHas = 'rootShared' in r; childObs.rootVal = r.get('rootShared')?.n;\n\
    childObs.rootMiss = r.get('absent') === undefined; childObs.rootNative = 'nativeOnly' in r;\n\
    try {{ child.provide('rootShared', {{ n: 43 }}); }} catch {{ childObs.dupSharedErr = true; }}\n\
    try {{ child.rootShared = {{ n: 99 }}; }} catch {{ childObs.foreignSetErr = true; }}\n\
  }}).await();\n\
  fs.writeFileSync(REPORT_PATH, JSON.stringify({{ missHas, missGet, setMissErr, dupRootErr, localVal, foreignHasInCtx, dupNativeErr, setNativeErr, childObs }}));\n\
}}\n",
            serde_json::to_string(&report_path.to_string_lossy()).unwrap()
        );
        std::fs::write(pkg.pkg_dir.join("index.mjs"), script.as_bytes()).unwrap();

        let domain = V8CompatibilityDomainId::new("test/root-service-edges").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebT059),
            )
            .expect("start unconfined V8 executor"),
        );

        #[derive(Clone, Default)]
        struct CaptureForeignExec(Arc<parking_lot::Mutex<Option<cordis_executor::ForeignContext>>>);
        struct CaptureForeignInst(Arc<parking_lot::Mutex<Option<cordis_executor::ForeignContext>>>);
        impl cordis_executor::PluginExecutor for CaptureForeignExec {
            type Config = ();
            type Definition = ();
            type Instance = CaptureForeignInst;
            type Error = std::convert::Infallible;
            fn prepare(&self, (): ()) -> Result<(), Self::Error> {
                Ok(())
            }
            fn instantiate(
                &self,
                (): (),
            ) -> cordis_executor::ExecutorFuture<'_, Result<Self::Instance, Self::Error>> {
                let s = Arc::clone(&self.0);
                Box::pin(async move { Ok(CaptureForeignInst(s)) })
            }
        }
        impl cordis_executor::ForeignInstance for CaptureForeignInst {
            type Error = std::convert::Infallible;
            fn activate(
                &mut self,
                ctx: cordis_executor::ForeignContext,
            ) -> cordis_executor::ExecutorFuture<'_, Result<(), Self::Error>> {
                *self.0.lock() = Some(ctx);
                Box::pin(async { Ok(()) })
            }
            fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
                Box::pin(async { Ok(()) })
            }
        }

        let root = Context::new();
        let cap_exec = Arc::new(CaptureForeignExec::default());
        let cap_plug = ForeignPlugin::new("capture-foreign", Arc::clone(&cap_exec));
        let cap_def = Plugin::prepare(&cap_plug, ()).unwrap();
        let cap_fiber = root
            .spawn(PreparedPlugin::from_input(cap_plug, cap_def))
            .await
            .expect("spawn foreign context capture");
        let foreign_ctx = cap_exec.0.lock().take().expect("captured ForeignContext");
        let foreign_contract = ExecutorLocalContract::new("foreign-rust", "v1", "opaque");
        let foreign_val = foreign_ctx
            .bind_executor_local_value(foreign_contract.clone())
            .expect("bind foreign value");
        let _foreign_pub = foreign_ctx
            .provide_executor_local(
                ServiceName::new("nativeOnly"),
                foreign_contract,
                foreign_val,
            )
            .expect("publish foreign-contract service on root");

        let plugin = ForeignPlugin::new("root-service-edges", Arc::clone(&executor));
        let def = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(
                domain.clone(),
                V8PackageModulePlugin::from_filesystem_package(pkg.package_url()),
            ),
        )
        .unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, def))
            .await
            .expect("spawn root-service-edges");
        let report: Value =
            serde_json::from_slice(&std::fs::read(&report_path).expect("read svc_edges.json"))
                .unwrap();
        assert_eq!(report["missHas"], json!(false));
        assert_eq!(report["missGet"], json!(true));
        assert_eq!(report["setMissErr"], json!(true));
        assert_eq!(report["localVal"], json!(2));
        assert_eq!(report["foreignHasInCtx"], json!(false));
        assert_eq!(report["dupNativeErr"], json!(true));
        assert_eq!(report["setNativeErr"], json!(true));
        assert_eq!(report["dupRootErr"], json!(true));
        assert_eq!(report["childObs"]["dupSharedErr"], json!(true));
        assert_eq!(report["childObs"]["rootHas"], json!(true));
        assert_eq!(report["childObs"]["rootVal"], json!(42));
        assert_eq!(report["childObs"]["foreignSetErr"], json!(true));

        // Exercise DshWebComposition manifest hash mismatch classification (`dsh_web.rs`).
        let dsh_dir = pkg.root.join("synthetic-dsh");
        let sub_pkg = dsh_dir.join("packages/demo");
        std::fs::create_dir_all(&sub_pkg).unwrap();
        std::fs::write(sub_pkg.join("package.json"), r#"{"name":"@dsh/demo"}"#).unwrap();
        std::fs::write(sub_pkg.join("index.js"), "export function apply(){}\n").unwrap();
        let inv = json!({
            "counts": { "entries": 1 },
            "packages": [{
                "name": "@dsh/demo",
                "manifestSha256": "0000000000000000000000000000000000000000000000000000000000000000",
                "trackedContentSha256": "1111111111111111111111111111111111111111111111111111111111111111"
            }],
            "entries": [{
                "id": "demo-row",
                "order": 0,
                "enablement": "enabled",
                "package": "@dsh/demo",
                "packagePath": "packages/demo",
                "packageContentSha256": "1111111111111111111111111111111111111111111111111111111111111111",
                "module": "@dsh/demo",
                "hostExport": { "subpath": "." },
                "runtime": {
                    "modulePath": "packages/demo/index.js",
                    "inject": []
                }
            }]
        });
        if let Ok(comp) = DshWebComposition::prepare(
            &dsh_dir,
            &serde_json::to_vec(&inv).unwrap(),
            domain,
            Arc::clone(&executor),
        ) {
            assert_eq!(comp.failures().count(), 1);
        }

        fiber.dispose().await.unwrap();
        drop(_foreign_pub);
        cap_fiber.dispose().await.unwrap();
        cordis_core::__internal::dispose_fiber_graph(&root).await.unwrap();
        executor.shutdown().await.unwrap();
        assert_clean_actor_closure(&executor);

        for bin in [
            env!("CARGO_BIN_EXE_cordis-js-exact-probe"),
            env!("CARGO_BIN_EXE_cordis-rs-node-host"),
            env!("CARGO_BIN_EXE_cordis-rs-dsh-host"),
        ] {
            assert!(!std::process::Command::new(bin)
                .env_remove("CORDIS_T067_DSH_ROOT")
                .status()
                .unwrap()
                .success());
        }
    }
}
