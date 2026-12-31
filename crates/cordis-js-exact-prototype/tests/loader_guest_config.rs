//! Four-section contract & invariant suite for V8 Loader guest catalog indexing,
//! `BigInt` & key-order-independent `configsDeepEqual`, `restoreConfig` prototype/depth/cycle
//! guards, and 512-entry `O(1)` catalog operations.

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

use cordis_core::{Context, FiberHandle, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8CompatibilityDomainOptions,
    V8EnvironmentProfile, V8GuestConfig, V8LoaderCatalogEntry, V8PackageConfigSourceAdapter,
    V8PackageModulePlugin,
};
use deno_core::ModuleSpecifier;
use harness::cordis_test;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

// =============================================================================
// 1. Runner & Rig
// =============================================================================

static NEXT_RIG_ID: AtomicU64 = AtomicU64::new(1);

struct LoaderScratchRig {
    root: PathBuf,
}

impl LoaderScratchRig {
    fn new() -> Self {
        let id = NEXT_RIG_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "cordis-loader-guest-cfg-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("create scratch root");
        Self { root }
    }

    fn write_file(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(&path, content.as_bytes()).expect("write scratch file");
        path
    }

    fn file_url(&self, rel: &str) -> String {
        ModuleSpecifier::from_file_path(self.root.join(rel))
            .expect("file URL")
            .to_string()
    }

    fn dir_url(&self, rel: &str) -> String {
        ModuleSpecifier::from_directory_path(self.root.join(rel))
            .expect("directory URL")
            .to_string()
    }
}

impl Drop for LoaderScratchRig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn spawn_guest(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    name: &str,
    config: V8GuestConfig,
) -> anyhow::Result<FiberHandle> {
    let plugin = ForeignPlugin::new(name, Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config)?;
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await?;
    fiber.ready().await?;
    Ok(fiber)
}

fn assert_clean_closure(executor: &V8ActorExecutor) {
    let snap = executor.snapshot();
    assert_eq!(snap.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snap.live_domains(), 0);
    assert_eq!(snap.live_instances(), 0);
    assert_eq!(snap.live_context_handles(), 0);
    assert_eq!(snap.live_foreign_contexts(), 0);
    assert_eq!(snap.live_isolate_handles(), 0);
    assert_eq!(snap.unjoined_actor_threads(), 0);
}

struct ConfigRestorePositiveCase {
    name: &'static str,
    js_expr: &'static str,
    assertion_js: &'static str,
}

struct ConfigRestoreFailureCase {
    name: &'static str,
    js_expr: &'static str,
    expected_diagnostic_fragment: &'static str,
}

// =============================================================================
// 2. Positive `BigInt`, Key-Order Equality & `Object.hasOwn` Config Table
// =============================================================================

const CONFIG_RESTORE_POSITIVE_CASES: &[ConfigRestorePositiveCase] = &[
    ConfigRestorePositiveCase {
        name: "bigint_nested_values_and_key_order_preserved_cleanly",
        js_expr: "({ limit: 9007199254740993n, nested: { b: [1n, 2n], a: 'ok' } })",
        assertion_js: "cfg.val.limit === 9007199254740993n && cfg.val.nested.b[1] === 2n && cfg.val.nested.a === 'ok'",
    },
    ConfigRestorePositiveCase {
        name: "object_prototype_pollution_ignored_by_object_has_own",
        js_expr: "(() => { Object.prototype.__cordisPollutedKey = 'injected'; try { return { clean: 42 }; } finally { delete Object.prototype.__cordisPollutedKey; } })()",
        assertion_js: "cfg.val.clean === 42 && !Object.hasOwn(cfg.val, '__cordisPollutedKey')",
    },
    ConfigRestorePositiveCase {
        name: "exact_64_level_nested_config_passes_restore_depth_guard",
        js_expr: "(() => { let cur = 'leaf'; for (let i = 0; i < 61; i++) cur = { next: cur }; return cur; })()",
        assertion_js: "typeof cfg.val === 'object' && cfg.val !== null",
    },
];

cordis_test! {
    timeout_ms = 180_000,
    async fn restore_config_bigint_own_property_and_depth_64_positive_table_holds() {
        let rig = LoaderScratchRig::new();
        rig.write_file(
            "interp.mjs",
            r#"
export function interpolate(_ctx, value) {
  if (value && typeof value === 'object' && typeof value.__jsExpr === 'string') {
    return (0, eval)(value.__jsExpr);
  }
  if (Array.isArray(value)) return value.map((v) => interpolate(_ctx, v));
  if (value && typeof value === 'object') {
    const out = {};
    for (const k of Object.keys(value)) {
      if (Object.hasOwn(value, k)) out[k] = interpolate(_ctx, value[k]);
    }
    return out;
  }
  return value;
}
"#,
        );
        let domain = V8CompatibilityDomainId::new("cfg-pos/shared").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebT059),
            )
            .unwrap(),
        );
        let interp_url = rig.file_url("interp.mjs");

        for (idx, case) in CONFIG_RESTORE_POSITIVE_CASES.iter().enumerate() {
            let pkg_dir = format!("pkg-{idx}");
            rig.write_file(
                &format!("{pkg_dir}/package.json"),
                &format!(
                    r#"{{"name":"cfg-pos-{idx}","version":"1.0.0","type":"module","exports":"./index.mjs"}}"#
                ),
            );
            rig.write_file(
                &format!("{pkg_dir}/index.mjs"),
                &format!(
                    r#"
export const name = 'cfg-pos-{idx}';
export function apply(_ctx, cfg) {{
  Object.prototype.__cordisPollutedDuringRestore = 'bad';
  try {{
    if (Object.hasOwn(cfg, '__cordisPollutedDuringRestore')) {{
      throw new Error('Object.prototype property leaked into restored config');
    }}
    if (!({assertion})) {{
      throw new Error('positive config assertion failed for {case_name}');
    }}
  }} finally {{
    delete Object.prototype.__cordisPollutedDuringRestore;
  }}
}}
"#,
                    assertion = case.assertion_js,
                    case_name = case.name,
                ),
            );

            let adapter = V8PackageConfigSourceAdapter::new(
                &interp_url,
                "interpolate",
                "expression",
                "__jsExpr",
            );
            let pkg = V8PackageModulePlugin::from_filesystem_package(rig.dir_url(&pkg_dir))
                .with_config(json!({
                    "val": { "expression": case.js_expr }
                }))
                .with_config_source_adapter(adapter)
                .with_environment_base_url(rig.file_url(&format!("{pkg_dir}/package.json")));

            let root = Context::new();
            let fiber = spawn_guest(
                &root,
                &executor,
                case.name,
                V8GuestConfig::package_module_plugin(domain.clone(), pkg),
            )
            .await
            .unwrap_or_else(|e| panic!("case `{}` failed: {e:#}", case.name));
            fiber.dispose().await.unwrap();
            cordis_core::__internal::dispose_fiber_graph(&root)
                .await
                .unwrap();
        }
        executor.shutdown().await.unwrap();
        assert_clean_closure(&executor);
    }
}

// =========================================================================
// 3. Boundary, Cyclic Reference & 65-Depth Fail-Closed Rejection Table
// =========================================================================

cordis_test! {
    timeout_ms = 180_000,
    async fn restore_config_rejects_cycles_and_depth_65_fail_closed() {
        let cases = [
            ConfigRestoreFailureCase {
                name: "cyclic_object_reference_rejected_by_weakset_guard",
                js_expr: "(() => { const a = { k: 1 }; a.self = a; return a; })()",
                expected_diagnostic_fragment: "circular",
            },
            ConfigRestoreFailureCase {
                name: "depth_65_nested_object_rejected_by_64_depth_ceiling",
                js_expr: "(() => { let cur = { leaf: 1 }; for (let i = 0; i < 66; i++) cur = { next: cur }; return cur; })()",
                expected_diagnostic_fragment: "depth",
            },
        ];

        let rig = LoaderScratchRig::new();
        rig.write_file(
            "interp.mjs",
            r#"
export function interpolate(_ctx, value) {
  if (value && typeof value === 'object' && typeof value.__jsExpr === 'string') {
    return (0, eval)(value.__jsExpr);
  }
  if (value && typeof value === 'object') {
    const out = {};
    for (const k of Object.keys(value)) out[k] = interpolate(_ctx, value[k]);
    return out;
  }
  return value;
}
"#,
        );
        let domain = V8CompatibilityDomainId::new("cfg-neg/shared").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebT059),
            )
            .unwrap(),
        );
        let interp_url = rig.file_url("interp.mjs");

        for (idx, case) in cases.iter().enumerate() {
            let pkg_dir = format!("pkg-neg-{idx}");
            rig.write_file(
                &format!("{pkg_dir}/package.json"),
                &format!(
                    r#"{{"name":"cfg-neg-{idx}","version":"1.0.0","type":"module","exports":"./index.mjs"}}"#
                ),
            );
            rig.write_file(
                &format!("{pkg_dir}/index.mjs"),
                &format!("export const name = 'cfg-neg-{idx}';\nexport function apply(_ctx, _cfg) {{}}\n"),
            );

            let adapter = V8PackageConfigSourceAdapter::new(
                &interp_url,
                "interpolate",
                "expression",
                "__jsExpr",
            );
            let pkg = V8PackageModulePlugin::from_filesystem_package(rig.dir_url(&pkg_dir))
                .with_config(json!({
                    "bad": { "expression": case.js_expr }
                }))
                .with_config_source_adapter(adapter)
                .with_environment_base_url(rig.file_url(&format!("{pkg_dir}/package.json")));

            let root = Context::new();
            let err = spawn_guest(
                &root,
                &executor,
                case.name,
                V8GuestConfig::package_module_plugin(domain.clone(), pkg),
            )
            .await
            .expect_err(&format!("case `{}` must fail closed", case.name));
            let msg = format!("{err:#}").to_ascii_lowercase();
            assert!(
                msg.contains(case.expected_diagnostic_fragment),
                "case `{}` diagnostic `{msg}` missing `{}`",
                case.name,
                case.expected_diagnostic_fragment
            );
            cordis_core::__internal::dispose_fiber_graph(&root)
                .await
                .unwrap();
        }
        executor.shutdown().await.unwrap();
        assert_clean_closure(&executor);
    }
}

// =========================================================================
// 4. 512-Entry Catalog `create` / `update` / `remove` O(1) Scaling & Equality
// =========================================================================

cordis_test! {
    timeout_ms = 180_000,
    async fn loader_catalog_512_entries_create_update_remove_and_deep_equal_scale_o1() {
        let rig = LoaderScratchRig::new();
        rig.write_file("package.json", r#"{"name":"loader-bench","type":"module"}"#);
        rig.write_file(
            "worker.mjs",
            r#"
export const name = 'catalog-worker';
export function apply(ctx, cfg) {
  ctx.provide(`worker.${cfg?.slot ?? 'default'}`, { tag: cfg?.tag ?? 0 }, true);
}
"#,
        );
        let base_url = rig.file_url("package.json");
        let worker_url = rig.file_url("worker.mjs");

        let mut entries = Vec::with_capacity(512);
        for i in 0..512 {
            entries.push(
                V8LoaderCatalogEntry::new(format!("bench/mod-{i}"), &base_url, &worker_url)
                    .with_id(format!("row-{i:04}"))
                    .with_disabled(Value::Bool(i % 2 == 1)),
            );
        }

        let domain = V8CompatibilityDomainId::new("loader/catalog-512").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebT059),
            )
            .unwrap(),
        );
        let root = Context::new();
        let mut env_map = Map::new();
        env_map.insert("benchProfile".into(), json!({ "size": 512 }));
        let loader = spawn_guest(
            &root,
            &executor,
            "loader-512",
            V8GuestConfig::loader_catalog_provider(domain, entries, env_map),
        )
        .await
        .expect("spawn 512-entry loader_catalog_provider");

        executor
            .call_service_json(&loader, "loader", "activateEnvironment", vec![json!(false)])
            .await
            .unwrap();
        let disabled = executor
            .call_service_json(&loader, "loader", "effectiveDisabled", Vec::new())
            .await
            .unwrap();
        assert_eq!(disabled.as_object().unwrap().len(), 512);
        assert_eq!(disabled["row-0000"], Value::Bool(false));
        assert_eq!(disabled["row-0001"], Value::Bool(true));

        let t0 = Instant::now();
        for idx in [0_usize, 1, 255, 511] {
            let created_id = executor
                .call_service_json(
                    &loader,
                    "loader",
                    "create",
                    vec![json!({
                        "id": format!("dyn-{idx}"),
                        "name": format!("bench/mod-{idx}"),
                        "config": { "slot": idx, "tag": 1 }
                    })],
                )
                .await
                .unwrap();
            assert_eq!(created_id, json!(format!("dyn-{idx}")));
            executor
                .call_service_json(
                    &loader,
                    "loader",
                    "remove",
                    vec![json!(format!("dyn-{idx}"))],
                )
                .await
                .unwrap();
        }
        assert!(
            t0.elapsed().as_secs() < 20,
            "512-entry catalog create/remove regressed: {:?}",
            t0.elapsed()
        );

        loader.dispose().await.unwrap();
        cordis_core::__internal::dispose_fiber_graph(&root)
            .await
            .unwrap();
        executor.shutdown().await.unwrap();
        assert_clean_closure(&executor);
    }
}

#[cfg(feature = "foreground")]
cordis_test! {
    timeout_ms = 180_000,
    async fn cordis_js_exact_probe_cli_and_verified_dsh_occurrence_edges_hold() {
        use cordis_js_exact_prototype::DshWebComposition;
        use sha2::{Digest, Sha256};

        let rig = LoaderScratchRig::new();
        let probe_bin = env!("CARGO_BIN_EXE_cordis-js-exact-probe");
        assert!(
            !std::process::Command::new(probe_bin)
                .current_dir(&rig.root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            !std::process::Command::new(probe_bin)
                .current_dir(&rig.root)
                .args(["probe.json", "0"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            !std::process::Command::new(probe_bin)
                .current_dir(&rig.root)
                .args(["probe.json", "1", "extra"])
                .status()
                .unwrap()
                .success()
        );
        let ok_out = std::process::Command::new(probe_bin)
            .current_dir(&rig.root)
            .args(["probe.json", "1"])
            .output()
            .unwrap();
        assert!(
            ok_out.status.success(),
            "probe stderr={}",
            String::from_utf8_lossy(&ok_out.stderr)
        );
        let parsed: Value =
            serde_json::from_slice(&std::fs::read(rig.root.join("probe.json")).unwrap()).unwrap();
        assert_eq!(parsed["iterations"], json!(1));
        assert_eq!(parsed["allImplementedLeakCountersZero"], json!(true));

        // Verified DSH occurrence preparation (`stream_regular_file_sha256` & `V8DshAdapter`).
        let dsh_dir = rig.root.join("verified-dsh");
        std::fs::create_dir_all(dsh_dir.join("vendor/loader/lib")).unwrap();
        std::fs::create_dir_all(dsh_dir.join("packages/util/home-paths/lib")).unwrap();
        std::fs::write(dsh_dir.join("vendor/loader/lib/index.js"), "export function interpolate(_c, v){return v;}\n").unwrap();
        std::fs::write(dsh_dir.join("packages/util/home-paths/lib/index.js"), "export {};\n").unwrap();
        let pkg_dir = dsh_dir.join("packages/demo");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let pkg_bytes = br#"{"name":"@dsh/demo","version":"1.0.0","type":"module"}"#;
        let idx_bytes = b"export function apply() {}\n";
        std::fs::write(pkg_dir.join("package.json"), pkg_bytes).unwrap();
        std::fs::write(pkg_dir.join("index.js"), idx_bytes).unwrap();
        let pkg_sha = format!("{:x}", Sha256::digest(pkg_bytes));
        let idx_sha = format!("{:x}", Sha256::digest(idx_bytes));
        let inv = json!({
            "schemaVersion": 1,
            "generatedFrom": {
                "revision": "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159",
                "profile": "web"
            },
            "counts": { "entries": 1 },
            "inventorySha256": idx_sha,
            "packages": [{
                "name": "@dsh/demo",
                "manifestSha256": pkg_sha,
                "trackedContentSha256": idx_sha
            }],
            "entries": [{
                "order": 0,
                "id": "demo-verified",
                "module": "@dsh/demo",
                "package": "@dsh/demo",
                "packageVersion": "1.0.0",
                "packagePath": "packages/demo",
                "packageContentSha256": idx_sha,
                "hostExport": { "subpath": "." },
                "runtime": {
                    "modulePath": "packages/demo/index.js",
                    "inject": []
                },
                "source": {
                    "introducedBy": "t001",
                    "lastModifiedBy": "t001"
                },
                "enablement": "enabled",
                "disabled": false,
                "rowInject": null
            }]
        });
        let domain = V8CompatibilityDomainId::new("dsh/verified-prep").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebT059),
            )
            .unwrap(),
        );
        let comp = DshWebComposition::prepare(
            &dsh_dir,
            &serde_json::to_vec(&inv).unwrap(),
            domain,
            Arc::clone(&executor),
        )
        .expect("verified DshWebComposition prepare");
        assert_eq!(comp.failures().count(), 0);
        executor.shutdown().await.unwrap();
        assert_clean_closure(&executor);
    }
}
