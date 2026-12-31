//! End-to-end V8 sandbox permission enforcement tests for official JS/TS plugins (#277 & #278).

use crate::harness::{self, cordis_test};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use cordis_js_exact_prototype::permissions::{
    compatibility_runtime_for_package, load_js_package_entitlements,
};
use cordis_permissions::{ContainerDirs, PermissionPolicyConfig, PermissionPreset};
use deno_core::ModuleSpecifier;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "cordis-js-perms-{}-{}-{}",
        std::process::id(),
        label,
        id
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn package_json_auto_assembles_entitlements_and_falls_back_cleanly() {
    // 1. Official package.json with scoped name & cordis.permissions
    let pkg_dir = unique_temp_dir("pkg_json");
    std::fs::write(
        pkg_dir.join("package.json"),
        r#"{
  "name": "@cordisjs/plugin-weather",
  "version": "1.0.0",
  "cordis": {
    "locales": "locales",
    "permissions": {
      "schema_version": 1,
      "required": [
        {
          "domain": "net.connect",
          "targets": ["api.weather.example:443"],
          "reason": "Fetch weather forecast"
        }
      ]
    }
  }
}"#,
    )
    .unwrap();

    let loaded = load_js_package_entitlements(&pkg_dir).expect("parse package.json");
    assert_eq!(loaded.plugin_id, "cordisjs.plugin-weather");
    assert_eq!(loaded.locales.as_deref(), Some("locales"));
    assert_eq!(loaded.permissions.required.len(), 1);
    assert_eq!(loaded.permissions.required[0].domain(), "net.connect");

    // 2. Plain package.json without cordis.permissions falls back to fail-closed empty permissions
    let bare_dir = unique_temp_dir("bare_pkg");
    std::fs::write(
        bare_dir.join("package.json"),
        r#"{ "name": "cordis-plugin-echo", "version": "0.1.0" }"#,
    )
    .unwrap();
    let bare = load_js_package_entitlements(&bare_dir).expect("parse bare package.json");
    assert_eq!(bare.plugin_id, "cordis-plugin-echo");
    assert!(bare.permissions.required.is_empty());

    // 3. Companion cordis.plugin.json fallback when package.json lacks cordis.permissions
    let companion_dir = unique_temp_dir("companion");
    std::fs::write(
        companion_dir.join("package.json"),
        r#"{ "name": "@demo/js", "version": "0.1.0" }"#,
    )
    .unwrap();
    std::fs::write(
        companion_dir.join("cordis.plugin.json"),
        r#"{
  "plugin_id": "demo.js",
  "permissions": {
    "schema_version": 1,
    "required": [
      { "domain": "env.read", "targets": ["PUBLIC_KEY"], "reason": "Read public key" }
    ]
  }
}"#,
    )
    .unwrap();
    let comp = load_js_package_entitlements(&companion_dir).expect("load companion");
    assert_eq!(comp.plugin_id, "demo.js");
    assert_eq!(comp.permissions.required.len(), 1);

    // 4. Mismatched package.json name vs companion cordis.plugin.json plugin_id must be rejected
    let mismatch_dir = unique_temp_dir("companion_mismatch");
    std::fs::write(
        mismatch_dir.join("package.json"),
        r#"{ "name": "demo-js", "version": "0.1.0" }"#,
    )
    .unwrap();
    std::fs::write(
        mismatch_dir.join("cordis.plugin.json"),
        r#"{
  "plugin_id": "demo.js",
  "permissions": {
    "schema_version": 1,
    "required": []
  }
}"#,
    )
    .unwrap();
    let mismatch_err = load_js_package_entitlements(&mismatch_dir)
        .expect_err("mismatched plugin_id must be rejected");
    assert!(
        mismatch_err.to_string().contains("does not match"),
        "unexpected mismatch error: {mismatch_err}"
    );

    // 5. Companion-only cordis.plugin.json (no package.json) + safe/unsafe locales validation
    let only_comp_dir = unique_temp_dir("companion_only");
    std::fs::write(
        only_comp_dir.join("cordis.plugin.json"),
        r#"{
  "plugin_id": "demo.companion-only",
  "locales": "locales",
  "permissions": { "schema_version": 1, "required": [] }
}"#,
    )
    .unwrap();
    let only_comp = load_js_package_entitlements(&only_comp_dir).expect("companion-only manifest");
    assert_eq!(only_comp.plugin_id, "demo.companion-only");
    assert_eq!(only_comp.locales.as_deref(), Some("locales"));

    #[cfg(unix)]
    {
        let outside_locales = unique_temp_dir("outside_locales");
        std::os::unix::fs::symlink(&outside_locales, only_comp_dir.join("locales")).unwrap();
        let sym_err = load_js_package_entitlements(&only_comp_dir)
            .expect_err("symlinked locales dir must fail closed");
        assert!(sym_err.to_string().contains("locales"));
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn js_runtime_ops_and_module_loader_enforce_fs_env_net_boundaries() {
    let root = unique_temp_dir("v8_sandbox");
    let pkg_dir = root.join("pkg");
    let outside_dir = root.join("outside");
    let container_root = root.join("container");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("secret.mjs"), "export const secret = 42;").unwrap();
    std::fs::write(outside_dir.join("secret.txt"), "top-secret").unwrap();
    std::fs::write(
        pkg_dir.join("helper.mjs"),
        "export const ok = 'from-helper';",
    )
    .unwrap();

    std::fs::write(
        pkg_dir.join("package.json"),
        r#"{
  "name": "@demo/sandbox-js",
  "version": "0.1.0",
  "cordis": {
    "permissions": {
      "schema_version": 1,
      "required": [
        { "domain": "fs.read", "targets": ["data"], "reason": "Read plugin data" },
        { "domain": "fs.write", "targets": ["data"], "reason": "Write plugin data" },
        { "domain": "env.read", "targets": ["ALLOWED_ENV"], "reason": "Read public env" },
        { "domain": "net.connect", "targets": ["api.example.com:443"], "reason": "Call API" }
      ]
    }
  }
}"#,
    )
    .unwrap();

    let dirs = ContainerDirs {
        data_dir: container_root.join("data"),
        cache_dir: container_root.join("cache"),
        tmp_dir: container_root.join("tmp"),
    };
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    std::fs::create_dir_all(&dirs.cache_dir).unwrap();
    std::fs::create_dir_all(&dirs.tmp_dir).unwrap();
    let allowed_file = dirs.data_dir.join("hello.txt");
    std::fs::write(&allowed_file, "cordis-ok").unwrap();

    let mut host_env = BTreeMap::new();
    host_env.insert("ALLOWED_ENV".to_owned(), "public-val".to_owned());
    host_env.insert("SECRET_TOKEN".to_owned(), "do-not-leak".to_owned());

    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["fs.read", "fs.write", "env.read", "net.connect"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        allow_hosts: ["api.example.com:443"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        allow_env: ["ALLOWED_ENV"].into_iter().map(str::to_owned).collect(),
        ..Default::default()
    };

    let (mut runtime, _checker) =
        compatibility_runtime_for_package(pkg_dir.clone(), &policy, None, dirs.clone(), host_env)
            .expect("build confined JS runtime");

    // 1. In-package ESM import succeeds
    let entry_ok = pkg_dir.join("entry_ok.mjs");
    std::fs::write(
        &entry_ok,
        "import { ok } from './helper.mjs'; globalThis.__helperOk = ok;",
    )
    .unwrap();
    let spec_ok = ModuleSpecifier::from_file_path(&entry_ok).unwrap();
    let mod_id = runtime
        .load_main_es_module(&spec_ok)
        .await
        .expect("load in-package module");
    let eval = runtime.mod_evaluate(mod_id);
    runtime
        .run_event_loop(Default::default())
        .await
        .expect("run loop");
    eval.await.expect("eval in-package");

    // 2. Out-of-package ESM import (`../outside/secret.mjs`) is blocked by ModuleLoader
    let entry_escape = pkg_dir.join("entry_escape.mjs");
    std::fs::write(
        &entry_escape,
        "import { secret } from '../outside/secret.mjs'; globalThis.__escaped = secret;",
    )
    .unwrap();
    let spec_escape = ModuleSpecifier::from_file_path(&entry_escape).unwrap();
    let err = runtime
        .load_side_es_module(&spec_escape)
        .await
        .expect_err("out-of-package import must be denied");
    assert!(
        err.to_string().contains("permission") || err.to_string().contains("outside"),
        "unexpected error: {err}"
    );

    // 2b. Uppercase-scheme internal module bypass attempts (`CORDIS:host`, `CORDIS:internal-portable`) are blocked
    for (idx, internal_spec) in [
        "CORDIS:host",
        "CORDIS:internal-portable",
        "cordis:host?v=1",
        "cordis:host#frag",
        "cordis:internal-portable?x=1",
        "cordis:internal-bridge",
        "cordis:internal-bridge?v=1",
        "ext:cordis_internal_bridge/internal_bridge.js",
    ]
    .into_iter()
    .enumerate()
    {
        let entry_internal = pkg_dir.join(format!("entry_internal_{idx}.mjs"));
        std::fs::write(
            &entry_internal,
            format!("import * as m from '{internal_spec}'; globalThis.__internalLeak = m;"),
        )
        .unwrap();
        let spec_internal = ModuleSpecifier::from_file_path(&entry_internal).unwrap();
        let internal_err = runtime
            .load_side_es_module(&spec_internal)
            .await
            .expect_err("direct import of internal cordis module must be denied");
        assert!(
            internal_err.to_string().contains("confined")
                || internal_err.to_string().contains("permission"),
            "unexpected internal module error for {internal_spec}: {internal_err}"
        );
    }

    // 3. V8 ops: container FS read/write allowed; outside FS read denied; allowlisted env allowed;
    //    secret env denied; allowlisted public net allowed; unlisted host & metadata SSRF denied.
    let allowed_path_js = serde_json::to_string(&allowed_file.to_string_lossy()).unwrap();
    let write_path_js =
        serde_json::to_string(&dirs.data_dir.join("written.txt").to_string_lossy()).unwrap();
    let outside_path_js =
        serde_json::to_string(&outside_dir.join("secret.txt").to_string_lossy()).unwrap();

    let script = format!(
        r#"
        (async () => {{
            const results = {{}};
            results.denoHidden = !("Deno" in globalThis);
            results.bootstrapHidden = !("__bootstrap" in globalThis);
            results.cordisCoreHidden = !("__cordisCore" in globalThis);
            results.cordisOpsHidden = !("__cordisOps" in globalThis);

            results.fsReadOk = cordisFs.readTextFile({allowed_path_js});
            cordisFs.writeTextFile({write_path_js}, "written-by-js");
            results.fsWriteOk = cordisFs.readTextFile({write_path_js});

            try {{
                cordisFs.readTextFile({outside_path_js});
                results.fsEscapeBlocked = false;
            }} catch (e) {{
                results.fsEscapeBlocked = String(e).includes("permission denied");
            }}

            results.envAllowed = process.env.ALLOWED_ENV;
            try {{
                void process.env.SECRET_TOKEN;
                results.envSecretBlocked = false;
            }} catch (e) {{
                results.envSecretBlocked = String(e).includes("permission denied");
            }}

            try {{
                await fetch("https://api.example.com/v1");
                results.netAllowed = true;
            }} catch (e) {{
                const msg = String(e);
                results.netAllowed = !msg.includes("permission denied") && msg.includes("transport");
            }}

            try {{
                await fetch("https://evil.example.com/v1");
                results.netUnlistedBlocked = false;
            }} catch (e) {{
                results.netUnlistedBlocked = String(e).includes("permission denied");
            }}

            try {{
                await fetch("http://169.254.169.254/latest/meta-data/");
                results.netSsrfBlocked = false;
            }} catch (e) {{
                results.netSsrfBlocked = String(e).includes("permission denied");
            }}

            globalThis.__sandboxCheckOut = JSON.stringify(results);
        }})();
        "#
    );

    runtime
        .execute_script("<sandbox-check>", script)
        .expect("execute sandbox script");
    runtime
        .run_event_loop(Default::default())
        .await
        .expect("run sandbox check loop");
    let val = runtime
        .execute_script("<sandbox-check-read>", "globalThis.__sandboxCheckOut")
        .expect("read sandbox check output");
    deno_core::scope!(scope, runtime);
    let local = deno_core::v8::Local::new(scope, val);
    let json_str = local.to_rust_string_lossy(scope);
    let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    assert_eq!(parsed["denoHidden"], true);
    assert_eq!(parsed["bootstrapHidden"], true);
    assert_eq!(parsed["cordisCoreHidden"], true);
    assert_eq!(parsed["cordisOpsHidden"], true);
    assert_eq!(parsed["fsReadOk"], "cordis-ok");
    assert_eq!(parsed["fsWriteOk"], "written-by-js");
    assert_eq!(parsed["fsEscapeBlocked"], true);
    assert_eq!(parsed["envAllowed"], "public-val");
    assert_eq!(parsed["envSecretBlocked"], true);
    assert_eq!(parsed["netAllowed"], true);
    assert_eq!(parsed["netUnlistedBlocked"], true);
    assert_eq!(parsed["netSsrfBlocked"], true);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn js_standard_shims_and_v8_actor_executor_enforce_sandbox() {
    let root = unique_temp_dir("actor_shim");
    let pkg_dir = root.join("pkg");
    let container_root = root.join("container");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(
        pkg_dir.join("package.json"),
        r#"{
  "name": "@demo/actor-sandbox",
  "version": "1.0.0",
  "cordis": {
    "permissions": {
      "schema_version": 1,
      "required": [
        { "domain": "fs.read", "targets": ["data"], "reason": "Read data" },
        { "domain": "env.read", "targets": ["PUBLIC_TOKEN"], "reason": "Read public token" },
        { "domain": "net.connect", "targets": ["api.example.com:443"], "reason": "Call API" }
      ]
    }
  }
}"#,
    )
    .unwrap();

    let dirs = ContainerDirs {
        data_dir: container_root.join("data"),
        cache_dir: container_root.join("cache"),
        tmp_dir: container_root.join("tmp"),
    };
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    std::fs::create_dir_all(&dirs.cache_dir).unwrap();
    std::fs::create_dir_all(&dirs.tmp_dir).unwrap();
    let data_file = dirs.data_dir.join("note.txt");
    std::fs::write(&data_file, "shim-hello").unwrap();

    let mut host_env = BTreeMap::new();
    host_env.insert("PUBLIC_TOKEN".to_owned(), "pub-123".to_owned());
    host_env.insert("PRIVATE_KEY".to_owned(), "secret-xyz".to_owned());

    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["fs.read", "env.read", "net.connect"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        allow_hosts: ["api.example.com:443"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        allow_env: ["PUBLIC_TOKEN"].into_iter().map(str::to_owned).collect(),
        ..Default::default()
    };

    // 1. Verify standard JS shims (`process.env`, `cordisFs`, `fetch`) in V8
    let (mut runtime, _checker) = compatibility_runtime_for_package(
        pkg_dir.clone(),
        &policy,
        None,
        dirs.clone(),
        host_env.clone(),
    )
    .expect("build confined runtime with shims");

    let data_file_js = serde_json::to_string(&data_file.to_string_lossy()).unwrap();
    let script = format!(
        r#"
        (async () => {{
          const out = {{}};
          out.bootstrapHidden = !("__bootstrap" in globalThis);
          out.envOk = process.env.PUBLIC_TOKEN;
          try {{
            void process.env.PRIVATE_KEY;
            out.envBlocked = false;
          }} catch (e) {{
            out.envBlocked = String(e).includes("permission denied");
          }}
          out.fsOk = cordisFs.readTextFile({data_file_js});
          try {{
            await fetch("https://api.example.com/status");
            out.fetchOk = true;
          }} catch (e) {{
            const msg = String(e);
            out.fetchOk = !msg.includes("permission denied") && msg.includes("transport");
          }}
          try {{
            await fetch("http://169.254.169.254/latest/meta-data/");
            out.ssrfBlocked = false;
          }} catch (e) {{
            out.ssrfBlocked = String(e).includes("permission denied");
          }}
          globalThis.__shimOut = JSON.stringify(out);
        }})();
        "#
    );
    runtime.execute_script("<shim-test>", script).unwrap();
    runtime.run_event_loop(Default::default()).await.unwrap();
    let val = runtime
        .execute_script("<shim-read>", "globalThis.__shimOut")
        .unwrap();
    deno_core::scope!(scope, runtime);
    let local = deno_core::v8::Local::new(scope, val);
    let parsed: serde_json::Value =
        serde_json::from_str(&local.to_rust_string_lossy(scope)).unwrap();
    assert_eq!(parsed["bootstrapHidden"], true);
    assert_eq!(parsed["envOk"], "pub-123");
    assert_eq!(parsed["envBlocked"], true);
    assert_eq!(parsed["fsOk"], "shim-hello");
    assert_eq!(parsed["fetchOk"], true);
    assert_eq!(parsed["ssrfBlocked"], true);

    // 2. Verify V8ActorExecutor::start_confined_package boots and shuts down cleanly
    let domain =
        cordis_js_exact_prototype::V8CompatibilityDomainId::new("cordis-v8-actor/sandbox-test")
            .unwrap();
    let actor = cordis_js_exact_prototype::V8ActorExecutor::start_confined_package(
        domain,
        cordis_js_exact_prototype::permissions::JsPackageSandboxConfig {
            package_root: pkg_dir,
            policy,
            lock_entry: None,
            container_dirs: dirs,
            host_env,
        },
    )
    .expect("start confined V8ActorExecutor");
    actor.shutdown().await.expect("shutdown confined actor");
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn confined_import_cordis_and_start_confined_package_work_without_global_leaks() {
    use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
    use cordis_executor::ForeignPlugin;
    use cordis_js_exact_prototype::{
        V8ActorExecutor, V8CompatibilityDomainId, V8GuestConfig, V8PackageModulePlugin,
    };
    use std::sync::Arc;

    let root = unique_temp_dir("p0_confined_cordis");
    let pkg_dir = root.join("pkg");
    let container_root = root.join("container");
    std::fs::create_dir_all(&pkg_dir).unwrap();

    let manifest = br#"{
  "name": "@demo/confined-cordis",
  "version": "1.0.0",
  "type": "module",
  "exports": "./index.mjs",
  "cordis": {
    "permissions": {
      "schema_version": 1,
      "required": []
    }
  }
}"#;
    std::fs::write(pkg_dir.join("package.json"), manifest).unwrap();
    let entry_source = r#"
import { Context } from 'cordis';
export function apply(ctx) {
  if ("Deno" in globalThis) throw new Error('Deno leaked');
  if ("__bootstrap" in globalThis) throw new Error('__bootstrap leaked');
  if ("__cordisCore" in globalThis) throw new Error('__cordisCore leaked');
  if ("__cordisOps" in globalThis) throw new Error('__cordisOps leaked');
  if (typeof Context !== 'function') throw new Error('Context export missing');
  const localCtx = new Context();
  if (!localCtx) throw new Error('failed to construct Context');
  globalThis.__confinedPackageApplied = true;
}
"#;
    std::fs::write(pkg_dir.join("index.mjs"), entry_source).unwrap();

    let dirs = ContainerDirs {
        data_dir: container_root.join("data"),
        cache_dir: container_root.join("cache"),
        tmp_dir: container_root.join("tmp"),
    };
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    std::fs::create_dir_all(&dirs.cache_dir).unwrap();
    std::fs::create_dir_all(&dirs.tmp_dir).unwrap();

    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: [
            "service.provide",
            "service.call",
            "event.emit",
            "event.subscribe",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        ..Default::default()
    };

    // 1. Direct `import { Context } from 'cordis'` in confined JsRuntime succeeds while globals stay stripped.
    let (mut runtime, _checker) = compatibility_runtime_for_package(
        pkg_dir.clone(),
        &policy,
        None,
        dirs.clone(),
        BTreeMap::new(),
    )
    .expect("build confined runtime");

    let check_entry = pkg_dir.join("check_cordis_import.mjs");
    std::fs::write(
        &check_entry,
        r#"
import { Context } from 'cordis';
const ctx = new Context();
globalThis.__cordisImportOk = JSON.stringify({
  hasContext: typeof Context === 'function' && typeof ctx.on === 'function',
  denoHidden: !("Deno" in globalThis),
  bootstrapHidden: !("__bootstrap" in globalThis),
  coreHidden: !("__cordisCore" in globalThis),
  opsHidden: !("__cordisOps" in globalThis),
});
"#,
    )
    .unwrap();
    let spec = ModuleSpecifier::from_file_path(&check_entry).unwrap();
    let mod_id = runtime
        .load_main_es_module(&spec)
        .await
        .expect("import 'cordis' must succeed in confined runtime");
    let eval = runtime.mod_evaluate(mod_id);
    runtime.run_event_loop(Default::default()).await.unwrap();
    eval.await.unwrap();

    let out = runtime
        .execute_script("<read-cordis-import>", "globalThis.__cordisImportOk")
        .unwrap();
    let parsed: serde_json::Value = {
        deno_core::scope!(scope, runtime);
        let local = deno_core::v8::Local::new(scope, out);
        serde_json::from_str(&local.to_rust_string_lossy(scope)).unwrap()
    };
    assert_eq!(parsed["hasContext"], true);
    assert_eq!(parsed["denoHidden"], true);
    assert_eq!(parsed["bootstrapHidden"], true);
    assert_eq!(parsed["coreHidden"], true);
    assert_eq!(parsed["opsHidden"], true);

    // 2. V8ActorExecutor::start_confined_package activates a real JS package importing 'cordis'.
    let domain = V8CompatibilityDomainId::new("cordis-v8-actor/p0-confined-pkg").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_confined_package(
            domain.clone(),
            cordis_js_exact_prototype::permissions::JsPackageSandboxConfig {
                package_root: pkg_dir.clone(),
                policy,
                lock_entry: None,
                container_dirs: dirs,
                host_env: BTreeMap::new(),
            },
        )
        .expect("start confined V8ActorExecutor"),
    );

    let root_url = ModuleSpecifier::from_directory_path(&pkg_dir)
        .unwrap()
        .to_string();
    let guest_config = V8GuestConfig::package_module_plugin(
        domain.clone(),
        V8PackageModulePlugin::new(root_url.clone(), manifest, entry_source),
    );
    let base = ForeignPlugin::new("demo-confined-cordis", Arc::clone(&executor));
    let definition = Plugin::prepare(&base, guest_config).unwrap();
    let plugin = base.with_inject(definition.executor_definition().inject());
    let prepared = PreparedPlugin::from_input(plugin, definition);

    let host_ctx = Context::new();
    let fiber = host_ctx
        .spawn(prepared)
        .await
        .expect("confined package plugin must activate cleanly");
    assert_eq!(fiber.state(), FiberState::Active);
    fiber.dispose().await.expect("dispose confined fiber");

    // 3. Confined filesystem package activation via ConfinedDir (`from_filesystem_package`)
    let fs_guest_config = V8GuestConfig::package_module_plugin(
        domain,
        V8PackageModulePlugin::from_filesystem_package(root_url),
    );
    let fs_base = ForeignPlugin::new("demo-confined-fs-pkg", Arc::clone(&executor));
    let fs_def = Plugin::prepare(&fs_base, fs_guest_config).unwrap();
    let fs_plugin = fs_base.with_inject(fs_def.executor_definition().inject());
    let fs_prepared = PreparedPlugin::from_input(fs_plugin, fs_def);
    let fs_fiber = host_ctx
        .spawn(fs_prepared)
        .await
        .expect("confined filesystem package plugin must activate cleanly");
    assert_eq!(fs_fiber.state(), FiberState::Active);
    fs_fiber.dispose().await.expect("dispose confined fs fiber");
    executor.shutdown().await.expect("shutdown confined actor");
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn confined_esm_size_cap_and_restricted_ops_are_enforced() {
    let root = unique_temp_dir("p1_esm_cap_and_ops");
    let pkg_dir = root.join("pkg");
    let container_root = root.join("container");
    std::fs::create_dir_all(&pkg_dir).unwrap();

    // Package with no service/event permissions under Restricted preset
    std::fs::write(
        pkg_dir.join("package.json"),
        r#"{
  "name": "@demo/restricted-ops",
  "version": "1.0.0",
  "cordis": {
    "permissions": {
      "schema_version": 1,
      "required": []
    }
  }
}"#,
    )
    .unwrap();

    // Create an oversized >16 MiB ESM file inside the package root
    let big_file = pkg_dir.join("oversized.mjs");
    let mut big_bytes = b"export const big = '".to_vec();
    big_bytes.resize(16 * 1024 * 1024 + 64, b'a');
    big_bytes.extend_from_slice(b"';\n");
    std::fs::write(&big_file, &big_bytes).unwrap();

    let dirs = ContainerDirs {
        data_dir: container_root.join("data"),
        cache_dir: container_root.join("cache"),
        tmp_dir: container_root.join("tmp"),
    };
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    std::fs::create_dir_all(&dirs.cache_dir).unwrap();
    std::fs::create_dir_all(&dirs.tmp_dir).unwrap();

    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        deny: [
            "service.provide",
            "service.call",
            "event.emit",
            "event.subscribe",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        ..Default::default()
    };

    let (mut runtime, _checker) =
        compatibility_runtime_for_package(pkg_dir.clone(), &policy, None, dirs, BTreeMap::new())
            .expect("build restricted confined runtime");

    // 1. Oversized ESM module (> 16 MiB) must be rejected by confined module loader
    let big_spec = ModuleSpecifier::from_file_path(&big_file).unwrap();
    let size_err = runtime
        .load_side_es_module(&big_spec)
        .await
        .expect_err("oversized confined ESM module must be rejected");
    assert!(
        size_err.to_string().contains("size limit") || size_err.to_string().contains("16"),
        "unexpected size limit error: {size_err}"
    );

    // 2. Denied service/event ops through `import 'cordis'` must be blocked by JsSandboxState
    let ops_entry = pkg_dir.join("check_denied_ops.mjs");
    std::fs::write(
        &ops_entry,
        r#"
import { Context } from 'cordis';
const ctx = new Context();
const out = {
  bootstrapHidden: !("__bootstrap" in globalThis),
};
try {
  ctx.provide('demoSvc', { ok: true });
  out.provideBlocked = false;
} catch (e) {
  out.provideBlocked = String(e).includes('permission denied');
}
try {
  ctx.on('r5.event', () => {});
  out.subscribeBlocked = false;
} catch (e) {
  out.subscribeBlocked = String(e).includes('permission denied');
}
globalThis.__deniedOpsOut = JSON.stringify(out);
"#,
    )
    .unwrap();
    let ops_spec = ModuleSpecifier::from_file_path(&ops_entry).unwrap();
    let mod_id = runtime.load_main_es_module(&ops_spec).await.unwrap();
    let eval = runtime.mod_evaluate(mod_id);
    runtime.run_event_loop(Default::default()).await.unwrap();
    eval.await.unwrap();

    let out = runtime
        .execute_script("<read-denied-ops>", "globalThis.__deniedOpsOut")
        .unwrap();
    let parsed: serde_json::Value = {
        deno_core::scope!(scope, runtime);
        let local = deno_core::v8::Local::new(scope, out);
        serde_json::from_str(&local.to_rust_string_lossy(scope)).unwrap()
    };
    assert_eq!(parsed["bootstrapHidden"], true);
    assert_eq!(parsed["provideBlocked"], true);
    assert_eq!(parsed["subscribeBlocked"], true);
}
}
