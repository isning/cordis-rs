//! End-to-end smoke tests for `cordis-cli` scaffolding, localized inspection, and permission diff gates.

use std::process::Command;

fn cordis_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cordis")
}

#[test]
fn cli_scaffolds_rust_and_c_templates_and_inspects_locales() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let templates = [
        ("plugin-rust", "rust", "src/lib.rs"),
        ("plugin-c", "c", "src/plugin.c"),
    ];

    for (name, template, expected_src) in templates {
        let out = Command::new(cordis_bin())
            .args(["new", "--template", template, "--out"])
            .arg(base)
            .arg(name)
            .output()
            .expect("run cordis new");
        assert!(
            out.status.success(),
            "cordis new failed for {template}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let root = base.join(name);
        assert!(root.join("cordis.plugin.json").exists());
        assert!(root.join("locales/en.json").exists());
        assert!(root.join("locales/zh-CN.json").exists());
        assert!(root.join(expected_src).exists());

        // Manifest must remain target-agnostic (no hardcoded runtime/entry) and use locale keys.
        let manifest_text = std::fs::read_to_string(root.join("cordis.plugin.json")).unwrap();
        assert!(!manifest_text.contains("\"runtime\""));
        assert!(!manifest_text.contains("\"entry\""));
        assert!(manifest_text.contains("\"$permissions.fs.read\""));
        assert!(manifest_text.contains("\"$permissions.define.read\""));

        // Inspect with zh-CN locale using `--locale=...` syntax.
        let inspect = Command::new(cordis_bin())
            .args(["plugin", "inspect"])
            .arg(root.join("cordis.plugin.json"))
            .arg("--locale=zh-CN")
            .output()
            .expect("run cordis plugin inspect");
        assert!(
            inspect.status.success(),
            "inspect failed: {}",
            String::from_utf8_lossy(&inspect.stderr)
        );
        let stdout = String::from_utf8_lossy(&inspect.stdout);
        assert!(stdout.contains(name));
        assert!(stdout.contains("从插件数据容器中读取配置与状态文件"));
        assert!(stdout.contains(&format!("{name}:read")));
    }

    // Rust template must expose both wasm and native build features from one source.
    let rust_cargo = std::fs::read_to_string(base.join("plugin-rust/Cargo.toml")).unwrap();
    assert!(rust_cargo.contains("wasm = [\"cordis-plugin-sdk/wasm-component\"]"));
    assert!(rust_cargo.contains("native = [\"cordis-plugin-sdk/cdylib-export\"]"));
    let rust_src = std::fs::read_to_string(base.join("plugin-rust/src/lib.rs")).unwrap();
    assert!(!rust_src.contains("export ="));

    // C template must export symbols with CORDIS_EXPORT and align defines in CORDIS_PLUGIN_DEFINE.
    let c_src = std::fs::read_to_string(base.join("plugin-c/src/plugin.c")).unwrap();
    assert!(c_src.contains("CORDIS_EXPORT void* cordis_alloc"));
    assert!(c_src.contains("CORDIS_EXPORT void cordis_free"));
    assert!(c_src.contains("CORDIS_EXPORT int32_t cordis_plugin_entry"));
    assert!(c_src.contains("CORDIS_EXPORT cordis_status_t cordis_plugin_apply"));
    assert!(c_src.contains("Read data managed by plugin-c"));

    // Deprecated split / JS templates and invalid plugin IDs must be rejected.
    for (id, tpl) in [
        ("bad-wasm", "rust-wasm"),
        ("bad-native", "rust-native"),
        ("bad-js", "js-ts"),
        ("../escape", "rust"),
    ] {
        let res = Command::new(cordis_bin())
            .args(["new", id, "--template", tpl, "--out"])
            .arg(base)
            .output()
            .expect("run cordis new invalid");
        assert!(!res.status.success(), "expected failure for ({id}, {tpl})");
    }

    // Subcommand --help must succeed and options expecting values must reject `-...` values.
    for help_args in [
        vec!["new", "--help"],
        vec!["build", "-h"],
        vec!["plugin", "inspect", "--help"],
        vec!["perms", "diff", "-h"],
    ] {
        let help = Command::new(cordis_bin())
            .args(&help_args)
            .output()
            .expect("run subcommand help");
        assert!(help.status.success(), "expected help success for {help_args:?}");
    }
    let bad_val = Command::new(cordis_bin())
        .args(["new", "demo.bad", "--template", "--out"])
        .output()
        .expect("run missing option value");
    assert!(!bad_val.status.success());
}

#[test]
fn cli_perms_diff_blocks_privilege_escalation_with_exit_code_2() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.bot", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let manifest_path = base.join("demo.bot/cordis.plugin.json");
    let lock_path = base.join("cordis.permissions.lock.json");

    std::fs::write(
        &lock_path,
        r#"{
  "version": 1,
  "plugins": {
    "demo.bot": {
      "plugin_id": "demo.bot",
      "artifact_digest": "0.1.0",
      "approved_permissions": ["fs.read"],
      "approved_hosts": [],
      "approved_env": [],
      "approved_paths": ["fs.read:data"]
    }
  }
}"#,
    )
    .unwrap();

    let ok_diff = Command::new(cordis_bin())
        .args(["perms", "diff"])
        .arg(&lock_path)
        .arg(&manifest_path)
        .output()
        .unwrap();
    assert_eq!(
        ok_diff.status.code(),
        Some(0),
        "expected clean diff, got stdout={} stderr={}",
        String::from_utf8_lossy(&ok_diff.stdout),
        String::from_utf8_lossy(&ok_diff.stderr)
    );

    let upgraded_manifest = base.join("upgraded.plugin.json");
    std::fs::write(
        &upgraded_manifest,
        r#"{
  "plugin_id": "demo.bot",
  "version": "0.2.0",
  "permissions": {
    "schema_version": 1,
    "defines": [],
    "required": [
      {
        "domain": "fs.read",
        "targets": ["data"],
        "reason": "Read data"
      },
      {
        "domain": "net.connect",
        "targets": ["api.example.com:443"],
        "reason": {
          "en": "Call upstream API",
          "zh-CN": "调用上游 API"
        }
      }
    ],
    "optional": []
  }
}"#,
    )
    .unwrap();

    let escalated = Command::new(cordis_bin())
        .args(["perms", "diff", "--locale=zh-CN"])
        .arg(&lock_path)
        .arg(&upgraded_manifest)
        .output()
        .unwrap();
    assert_eq!(
        escalated.status.code(),
        Some(2),
        "expected exit code 2 for privilege escalation, got stdout={} stderr={}",
        String::from_utf8_lossy(&escalated.stdout),
        String::from_utf8_lossy(&escalated.stderr)
    );
    let stdout = String::from_utf8_lossy(&escalated.stdout);
    assert!(stdout.contains("REAPPROVAL_REQUIRED"));
    assert!(stdout.contains("api.example.com:443"));
    assert!(stdout.contains("调用上游 API"));
}

#[test]
fn cli_build_emits_multi_target_bundle_and_enforces_dual_track_compat() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.multi", "--template", "rust", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let plugin_dir = base.join("demo.multi");
    let dist_dir = base.join("dist");
    let fake_wasm = base.join("demo_multi.wasm");
    let fake_native = base.join("libdemo_multi.so");
    std::fs::write(&fake_wasm, b"\0asm\x01\0\0\0wasm-payload").unwrap();
    std::fs::write(&fake_native, b"\x7fELFnative-payload").unwrap();

    // Build wasm target into bundle with custom --abi and --host-compat
    let b_wasm = Command::new(cordis_bin())
        .args([
            "build",
            "--target=wasm",
            "--abi=core-wasm-v1",
            "--host-compat",
            ">=0.6.0, <2.0.0",
            "--manifest",
        ])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(
        b_wasm.status.success(),
        "wasm build failed: {}",
        String::from_utf8_lossy(&b_wasm.stderr)
    );

    // Build native target into the same bundle (accumulates both targets in artifacts[])
    let b_native = Command::new(cordis_bin())
        .args(["build", "--target", "native", "--abi", "c-abi-v1", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_native)
        .output()
        .unwrap();
    assert!(
        b_native.status.success(),
        "native build failed: {}",
        String::from_utf8_lossy(&b_native.stderr)
    );

    // Invalid --abi and invalid --host-compat must be rejected.
    let bad_abi = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--abi", "c-abi-v1", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(!bad_abi.status.success());

    let incompatible_rust_abi = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--abi", "core-wasm-v1", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .output()
        .unwrap();
    assert!(!incompatible_rust_abi.status.success());

    let bad_host_compat = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "wasm",
            "--host-compat",
            "not-a-semver",
            "--manifest",
        ])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(!bad_host_compat.status.success());

    let bundle_path = dist_dir.join("cordis.bundle.json");
    assert!(bundle_path.exists());
    let bundle_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(bundle_val["bundle_schema"], 1);
    assert_eq!(bundle_val["plugin_id"], "demo.multi");
    assert_eq!(bundle_val["host_compat"], ">=0.6.0, <2.0.0");
    let artifacts = bundle_val["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 2);
    for art in artifacts {
        let digest = art["artifact_digest"].as_str().unwrap();
        assert!(digest.starts_with("sha256:") && digest.len() == 71);
        let rel = art["entry"].as_str().unwrap();
        assert!(dist_dir.join(rel).exists());
    }

    // `cordis plugin inspect` consumes cordis.bundle.json directly
    let inspect = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&bundle_path)
        .args(["--locale", "zh-CN"])
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "bundle inspect failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let stdout = String::from_utf8_lossy(&inspect.stdout);
    assert!(stdout.contains("Bundle Artifacts (2)"));
    assert!(stdout.contains("core-wasm-v1"));
    assert!(stdout.contains("c-abi-v1"));
    assert!(stdout.contains("从插件数据容器中读取配置与状态文件"));

    // Bundle-based `cordis perms diff` with `--locale zh-CN`
    let empty_lock = base.join("empty.lock.json");
    std::fs::write(&empty_lock, r#"{"version": 1, "plugins": {}}"#).unwrap();
    let bundle_diff = Command::new(cordis_bin())
        .args(["perms", "diff", "--locale", "zh-CN"])
        .arg(&empty_lock)
        .arg(&bundle_path)
        .output()
        .unwrap();
    assert_eq!(
        bundle_diff.status.code(),
        Some(2),
        "expected exit code 2 for unapproved bundle permissions: stdout={} stderr={}",
        String::from_utf8_lossy(&bundle_diff.stdout),
        String::from_utf8_lossy(&bundle_diff.stderr)
    );
    let diff_stdout = String::from_utf8_lossy(&bundle_diff.stdout);
    assert!(diff_stdout.contains("REAPPROVAL_REQUIRED"));
    assert!(diff_stdout.contains("从插件数据容器中读取配置与状态文件"));

    // Must-Ignore: unknown non-security extensions & top-level metadata are tolerated
    let mut with_ext = bundle_val.clone();
    with_ext["extensions"] =
        serde_json::json!({ "marketplace.badge": "verified", "future_flag": true });
    with_ext["future_non_security_note"] = serde_json::json!("ignored-by-v1");
    let ext_bundle = base.join("ext.bundle.json");
    std::fs::write(&ext_bundle, serde_json::to_string_pretty(&with_ext).unwrap()).unwrap();
    let inspect_ext = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&ext_bundle)
        .output()
        .unwrap();
    assert!(
        inspect_ext.status.success(),
        "Must-Ignore extension should succeed: {}",
        String::from_utf8_lossy(&inspect_ext.stderr)
    );

    // Fail-Closed: higher permissions.schema_version must be rejected
    let mut bad_schema = bundle_val.clone();
    bad_schema["permissions"]["schema_version"] = serde_json::json!(99);
    let bad_schema_path = base.join("bad_schema.bundle.json");
    std::fs::write(
        &bad_schema_path,
        serde_json::to_string_pretty(&bad_schema).unwrap(),
    )
    .unwrap();
    let fail_schema = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&bad_schema_path)
        .output()
        .unwrap();
    assert!(!fail_schema.status.success());

    // Fail-Closed: unknown built-in permission domain must be rejected
    let mut bad_domain = bundle_val;
    bad_domain["permissions"]["required"] = serde_json::json!([
        { "domain": "kernel.ptrace", "targets": [], "reason": "escape" }
    ]);
    let bad_domain_path = base.join("bad_domain.bundle.json");
    std::fs::write(
        &bad_domain_path,
        serde_json::to_string_pretty(&bad_domain).unwrap(),
    )
    .unwrap();
    let fail_domain = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&bad_domain_path)
        .output()
        .unwrap();
    assert!(!fail_domain.status.success());
}

#[cfg(unix)]
#[test]
fn cordis_new_c_real_compile_bundle_and_inspect() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let plugin_dir = base.join("demo.cplugin");

    // 1. Scaffold a C11 plugin with vendored `include/cordis_abi.h`
    let new_out = Command::new(cordis_bin())
        .args(["new", "demo.cplugin", "--template", "c", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(
        new_out.status.success(),
        "cordis new --template c failed: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    assert!(plugin_dir.join("include/cordis_abi.h").exists());
    assert!(plugin_dir.join("Makefile").exists());
    assert!(plugin_dir.join("src/plugin.c").exists());

    // 2. Run REAL `cordis build --target native` (invokes `make` + `cc -std=c11 -Wall -Wextra -Werror`)
    let build_out = Command::new(cordis_bin())
        .args(["build", "--target", "native", "--manifest"])
        .arg(&plugin_dir)
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "real C cordis build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );

    let bundle_dir = plugin_dir.join("dist");
    let bundle_path = bundle_dir.join("cordis.bundle.json");
    let so_path = bundle_dir.join("artifacts/native/libplugin.so");
    assert!(bundle_path.exists(), "cordis.bundle.json must exist");
    assert!(so_path.exists(), "compiled libplugin.so must exist");

    // Verify the compiled artifact is a real shared library binary (ELF on Linux / Mach-O on macOS)
    let so_bytes = std::fs::read(&so_path).unwrap();
    assert!(so_bytes.len() > 256, "compiled .so must be a non-empty binary");
    #[cfg(target_os = "linux")]
    assert_eq!(&so_bytes[..4], b"\x7fELF", "expected ELF magic bytes");

    let bundle_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(bundle_val["plugin_id"], "demo.cplugin");
    let artifacts = bundle_val["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0]["target"], "native");
    assert_eq!(artifacts[0]["abi"], "c-abi-v1");
    assert!(
        artifacts[0]["artifact_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );

    // 3. `cordis plugin inspect` succeeds on the real compiled bundle
    let inspect = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&bundle_path)
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "inspect failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let stdout = String::from_utf8_lossy(&inspect.stdout);
    assert!(stdout.contains("c-abi-v1"));
}
