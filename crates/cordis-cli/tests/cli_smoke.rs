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

    // Spec v5 Rust template: default = [] cordis-plugin-sdk (no wasm/native features) + export_plugin!
    let rust_cargo = std::fs::read_to_string(base.join("plugin-rust/Cargo.toml")).unwrap();
    assert!(!rust_cargo.contains("wasm-component"));
    assert!(!rust_cargo.contains("cdylib-export"));
    assert!(rust_cargo.contains("cordis-plugin-sdk"));
    let rust_src = std::fs::read_to_string(base.join("plugin-rust/src/lib.rs")).unwrap();
    assert!(rust_src.contains("export_plugin!("));
    assert!(!rust_src.contains("export ="));

    // Spec v5 C template: 4-symbol thin-waist C ABI matching cordis_abi.h
    let c_src = std::fs::read_to_string(base.join("plugin-c/src/plugin.c")).unwrap();
    assert!(!c_src.contains("cordis_plugin_describe"));
    assert!(!c_src.contains("cordis_plugin_apply"));
    assert!(c_src.contains("CORDIS_EXPORT void* cordis_alloc(size_t len);"));
    assert!(c_src.contains("CORDIS_EXPORT void* cordis_alloc(size_t len) {"));
    assert!(c_src.contains("CORDIS_EXPORT void cordis_free(void* ptr, size_t len);"));
    assert!(c_src.contains("CORDIS_EXPORT void cordis_free(void* ptr, size_t len) {"));
    assert!(c_src.contains("CORDIS_EXPORT cordis_status_t cordis_plugin_entry("));
    assert!(c_src.contains("CORDIS_EXPORT cordis_status_t cordis_service_dispatch("));
    assert!(c_src.contains("Read data managed by plugin-c"));
    let c_makefile = std::fs::read_to_string(base.join("plugin-c/Makefile")).unwrap();
    assert!(c_makefile.contains("EXT := dylib"));
    assert!(c_makefile.contains("EXT := dll"));
    assert!(c_makefile.contains("EXT := so"));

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
  "schema_version": 1,
  "plugins": {
    "demo.bot": {
      "plugin_id": "demo.bot",
      "artifact_digest": "0.1.0",
      "approved_permissions": ["fs.read"],
      "approved_hosts": [],
      "approved_env": [],
      "approved_paths": [{"mode": "read", "path": "data"}]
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
    std::fs::write(&empty_lock, r#"{"schema_version": 1, "plugins": {}}"#).unwrap();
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

    // Extensions accept arbitrary keys while unknown top-level keys fail closed
    let mut with_ext = bundle_val.clone();
    with_ext["extensions"] =
        serde_json::json!({ "marketplace.badge": "verified", "future_flag": true });
    let ext_bundle = base.join("ext.bundle.json");
    std::fs::write(&ext_bundle, serde_json::to_string_pretty(&with_ext).unwrap()).unwrap();
    let inspect_ext = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&ext_bundle)
        .output()
        .unwrap();
    assert!(
        inspect_ext.status.success(),
        "extensions should succeed: {}",
        String::from_utf8_lossy(&inspect_ext.stderr)
    );
    with_ext["future_non_security_note"] = serde_json::json!("rejected-top-level");
    std::fs::write(&ext_bundle, serde_json::to_string_pretty(&with_ext).unwrap()).unwrap();
    assert!(!Command::new(cordis_bin()).args(["plugin", "inspect"]).arg(&ext_bundle).output().unwrap().status.success());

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
    assert!(bundle_path.exists(), "cordis.bundle.json must exist");

    let bundle_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).unwrap()).unwrap();
    let artifact_rel = bundle_val["artifacts"][0]["entry"]
        .as_str()
        .expect("bundle artifact path");
    assert!(
        artifact_rel.starts_with("artifacts/native/")
            && artifact_rel.ends_with(&format!("/libplugin.{}", std::env::consts::DLL_EXTENSION)),
        "expected target-qualified native artifact path, got {artifact_rel}"
    );
    let so_path = bundle_dir.join(artifact_rel);
    assert!(so_path.exists(), "compiled libplugin.so must exist at {}", so_path.display());

    // Verify the compiled artifact is a real shared library binary (ELF on Linux / Mach-O on macOS)
    let so_bytes = std::fs::read(&so_path).unwrap();
    assert!(so_bytes.len() > 256, "compiled .so must be a non-empty binary");
    #[cfg(target_os = "linux")]
    assert_eq!(&so_bytes[..4], b"\x7fELF", "expected ELF magic bytes");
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

#[test]
fn cli_accepts_semver_operator_whitespace_and_rejects_mismatched_bundle_abi() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.semver", "--template", "rust", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let plugin_dir = base.join("demo.semver");
    let dist_dir = base.join("dist");
    let fake_wasm = base.join("demo_semver.wasm");
    std::fs::write(&fake_wasm, b"\0asm\x01\0\0\0payload").unwrap();

    // Operator whitespace with comma (`>= 0.6.0, < 1.0.0`) must be accepted.
    let build_comma = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "wasm",
            "--host-compat",
            ">= 0.6.0, < 1.0.0",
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
        build_comma.status.success(),
        "expected `>= 0.6.0, < 1.0.0` to succeed, stderr={}",
        String::from_utf8_lossy(&build_comma.stderr)
    );

    // Space-separated operator whitespace without comma (`>= 0.6.0 < 1.0.0`) must fail closed.
    let build_space = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "wasm",
            "--host-compat",
            ">= 0.6.0 < 1.0.0",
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
        !build_space.status.success(),
        "expected space-separated `>= 0.6.0 < 1.0.0` without comma to fail",
    );

    // BundleManifest::validate must reject incompatible `abi` for `target`.
    let bundle_path = dist_dir.join("cordis.bundle.json");
    let mut bad_abi_bundle: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).unwrap()).unwrap();
    bad_abi_bundle["artifacts"][0]["abi"] = serde_json::json!("c-abi-v1");
    let bad_abi_path = base.join("bad_abi.bundle.json");
    std::fs::write(
        &bad_abi_path,
        serde_json::to_string_pretty(&bad_abi_bundle).unwrap(),
    )
    .unwrap();
    let inspect_bad = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&bad_abi_path)
        .output()
        .unwrap();
    assert!(
        !inspect_bad.status.success(),
        "expected mismatched abi for wasm target to fail"
    );
    let stderr = String::from_utf8_lossy(&inspect_bad.stderr);
    assert!(stderr.contains("c-abi-v1") && stderr.contains("wasm"), "unexpected stderr: {stderr}");
}

#[test]
fn cli_perms_diff_reports_private_listen_and_preserves_scoped_reasons() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let lock_path = base.join("lock.json");
    std::fs::write(&lock_path, r#"{"schema_version": 1, "plugins": {}}"#).unwrap();

    let manifest_path = base.join("scoped.plugin.json");
    std::fs::write(
        &manifest_path,
        r#"{
  "plugin_id": "demo.scoped",
  "version": "0.1.0",
  "permissions": {
    "schema_version": 1,
    "defines": [],
    "required": [
      {
        "domain": "net.listen",
        "targets": ["127.0.0.1:8080"],
        "reason": {
          "en": "Bind local webhook server",
          "zh-CN": "监听本地回调端口"
        }
      },
      {
        "domain": "sys.exec",
        "targets": ["ffmpeg"],
        "reason": {
          "en": "Transcode media streams",
          "zh-CN": "转码媒体流"
        }
      },
      {
        "domain": "custom",
        "targets": ["db.sqlite:write"],
        "reason": {
          "en": "Write plugin SQLite tables",
          "zh-CN": "写入插件数据库"
        }
      }
    ],
    "optional": []
  }
}"#,
    )
    .unwrap();

    let diff_out = Command::new(cordis_bin())
        .args(["perms", "diff", "--locale=zh-CN"])
        .arg(&lock_path)
        .arg(&manifest_path)
        .output()
        .unwrap();
    assert_eq!(
        diff_out.status.code(),
        Some(2),
        "expected exit code 2, stdout={} stderr={}",
        String::from_utf8_lossy(&diff_out.stdout),
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&diff_out.stdout);
    assert!(stdout.contains("net:listen:127.0.0.1:8080"), "got: {stdout}");
    assert!(stdout.contains("监听本地回调端口"));
    assert!(stdout.contains("转码媒体流"));
    assert!(stdout.contains("写入插件数据库"));
}

#[test]
fn cli_supports_dash_inline_values_double_dash_and_bcp47_locale_fallback() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    // Support `--flag=-val` (e.g. `--out=-dash-out`) when running from `base`.
    let out = Command::new(cordis_bin())
        .current_dir(base)
        .args(["new", "--out=-dash-out", "--", "demo.dash"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected `--out=-dash-out -- demo.dash` to succeed, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest_path = base.join("-dash-out/demo.dash/cordis.plugin.json");
    assert!(manifest_path.exists());

    // Copy manifest to a filename starting with `-` and inspect via `--` separator.
    let dash_manifest = base.join("-dash-out/demo.dash/-manifest.json");
    std::fs::copy(&manifest_path, &dash_manifest).unwrap();

    // BCP 47 normalization: `zh_cn` matches `zh-CN.json`.
    let inspect_zh = Command::new(cordis_bin())
        .current_dir(base.join("-dash-out/demo.dash"))
        .args(["plugin", "inspect", "--locale=zh_cn", "--", "-manifest.json"])
        .output()
        .unwrap();
    assert!(
        inspect_zh.status.success(),
        "inspect with zh_cn and -- failed: {}",
        String::from_utf8_lossy(&inspect_zh.stderr)
    );
    let zh_stdout = String::from_utf8_lossy(&inspect_zh.stdout);
    assert!(zh_stdout.contains("从插件数据容器中读取配置与状态文件"));

    // BCP 47 fallback: `en-US` falls back to `en.json`, `fr-CA` falls back to `en.json`.
    for loc in ["en-US", "fr-CA"] {
        let inspect_fb = Command::new(cordis_bin())
            .args(["plugin", "inspect", "--locale", loc])
            .arg(&manifest_path)
            .output()
            .unwrap();
        assert!(inspect_fb.status.success());
        let fb_stdout = String::from_utf8_lossy(&inspect_fb.stdout);
        assert!(
            fb_stdout.contains("Read plugin configuration and state files from its data container."),
            "expected BCP 47 fallback to en.json for locale '{loc}', got: {fb_stdout}"
        );
    }
}

#[cfg(unix)]
#[test]
fn cli_enforces_symlink_confinement_before_creating_dirs_and_rejects_symlink_locales() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.sym", "--template", "rust", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let plugin_dir = base.join("demo.sym");
    let fake_wasm = base.join("demo_sym.wasm");
    std::fs::write(&fake_wasm, b"\0asm\x01\0\0\0payload").unwrap();

    // 1. Symlinked `dist/artifacts -> outside`: must fail BEFORE creating `outside/wasm`.
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let dist_artifacts_escape = base.join("dist_escape");
    std::fs::create_dir_all(&dist_artifacts_escape).unwrap();
    symlink(&outside, dist_artifacts_escape.join("artifacts")).unwrap();

    let res_art = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_artifacts_escape)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(!res_art.status.success());
    assert!(
        !outside.join("wasm").exists(),
        "cmd_build must not create subdirectories through a symlinked artifacts dir"
    );

    // 2. Symlinked `cordis.bundle.json`: must fail before reading or overwriting.
    let dist_bundle_sym = base.join("dist_bundle_sym");
    std::fs::create_dir_all(&dist_bundle_sym).unwrap();
    let victim = base.join("victim.json");
    std::fs::write(&victim, r#"{"sentinel": true}"#).unwrap();
    symlink(&victim, dist_bundle_sym.join("cordis.bundle.json")).unwrap();

    let res_bundle = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_bundle_sym)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(!res_bundle.status.success());
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        r#"{"sentinel": true}"#
    );

    // 3. Symlinked `locales -> .`: rejected by both `cordis build` and `load_locale_catalog`.
    let sym_plugin_dir = base.join("sym_locales_plugin");
    std::fs::create_dir_all(&sym_plugin_dir).unwrap();
    std::fs::write(
        sym_plugin_dir.join("cordis.plugin.json"),
        std::fs::read_to_string(plugin_dir.join("cordis.plugin.json")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        sym_plugin_dir.join("en.json"),
        r#"{"permissions.fs.read": "SHOULD_NOT_LOAD"}"#,
    )
    .unwrap();
    symlink(".", sym_plugin_dir.join("locales")).unwrap();

    let dist_locales_sym = base.join("dist_locales_sym");
    let res_loc_build = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--manifest"])
        .arg(&sym_plugin_dir)
        .args(["--out"])
        .arg(&dist_locales_sym)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(
        !res_loc_build.status.success(),
        "expected build with `locales -> .` symlink to fail"
    );

    let res_loc_inspect = Command::new(cordis_bin())
        .args(["plugin", "inspect", "--locale", "en"])
        .arg(sym_plugin_dir.join("cordis.plugin.json"))
        .output()
        .unwrap();
    assert!(res_loc_inspect.status.success());
    let inspect_stdout = String::from_utf8_lossy(&res_loc_inspect.stdout);
    assert!(
        !inspect_stdout.contains("SHOULD_NOT_LOAD"),
        "load_locale_catalog must reject symlinked `locales -> .` directory"
    );
}

#[test]
fn cli_merges_partial_locale_catalogs_and_strips_posix_locale_suffixes() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let plugin_dir = base.join("demo.i18n");
    std::fs::create_dir_all(plugin_dir.join("locales")).unwrap();

    std::fs::write(
        plugin_dir.join("cordis.plugin.json"),
        r#"{
  "plugin_id": "demo.i18n",
  "version": "1.2.3",
  "locales": "locales",
  "permissions": {
    "schema_version": 1,
    "defines": [
      {
        "name": "demo.i18n:read",
        "level": "normal",
        "description": "$perm.define.read"
      }
    ],
    "required": [
      {
        "domain": "fs.read",
        "targets": ["data"],
        "reason": "$perm.fs.read"
      },
      {
        "domain": "env.read",
        "targets": ["APP_ENV"],
        "reason": "$perm.env.read"
      }
    ],
    "optional": []
  }
}"#,
    )
    .unwrap();

    std::fs::write(
        plugin_dir.join("locales/en.json"),
        r#"{
  "perm.define.read": "EN define read",
  "perm.fs.read": "EN fs read",
  "perm.env.read": "EN env read"
}"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("locales/default.json"),
        r#"{
  "perm.define.read": "DEFAULT define read"
}"#,
    )
    .unwrap();
    // Partial translation: only translates `perm.fs.read`, leaving `perm.define.read`
    // and `perm.env.read` to fall back through `default.json` and `en.json`.
    std::fs::write(
        plugin_dir.join("locales/zh-CN.json"),
        r#"{
  "perm.fs.read": "中文读取数据目录"
}"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("locales/en-US.json"),
        r#"{
  "perm.env.read": "US English env read"
}"#,
    )
    .unwrap();

    // Partial catalog merge for zh-CN: exact tag wins, untranslated keys fall back to default -> en.
    let inspect_zh = Command::new(cordis_bin())
        .args(["plugin", "inspect", "--locale", "zh-CN"])
        .arg(plugin_dir.join("cordis.plugin.json"))
        .output()
        .unwrap();
    assert!(
        inspect_zh.status.success(),
        "inspect zh-CN failed: {}",
        String::from_utf8_lossy(&inspect_zh.stderr)
    );
    let zh_out = String::from_utf8_lossy(&inspect_zh.stdout);
    assert!(zh_out.contains("中文读取数据目录"), "got: {zh_out}");
    assert!(zh_out.contains("DEFAULT define read"), "got: {zh_out}");
    assert!(zh_out.contains("EN env read"), "got: {zh_out}");

    // POSIX `--locale en_US.UTF-8` strips `.UTF-8` and merges en-US over en/default.
    let inspect_posix = Command::new(cordis_bin())
        .args(["plugin", "inspect", "--locale", "en_US.UTF-8"])
        .arg(plugin_dir.join("cordis.plugin.json"))
        .output()
        .unwrap();
    assert!(
        inspect_posix.status.success(),
        "inspect en_US.UTF-8 failed: {}",
        String::from_utf8_lossy(&inspect_posix.stderr)
    );
    let posix_out = String::from_utf8_lossy(&inspect_posix.stdout);
    assert!(posix_out.contains("US English env read"), "got: {posix_out}");
    assert!(posix_out.contains("EN fs read"), "got: {posix_out}");
    assert!(posix_out.contains("EN define read"), "got: {posix_out}");

    // POSIX `@modifier` + `.codeset` also normalizes cleanly.
    let inspect_mod = Command::new(cordis_bin())
        .args(["plugin", "inspect", "--locale=zh_CN.UTF-8@euro"])
        .arg(plugin_dir.join("cordis.plugin.json"))
        .output()
        .unwrap();
    assert!(inspect_mod.status.success());
    let mod_out = String::from_utf8_lossy(&inspect_mod.stdout);
    assert!(mod_out.contains("中文读取数据目录"), "got: {mod_out}");
    assert!(mod_out.contains("EN env read"), "got: {mod_out}");
}

#[test]
fn cli_rejects_non_semver_drive_prefix_and_bad_required_caps() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    // 1. Non-SemVer and whitespace-padded versions in plugin manifest must be rejected.
    for bad_ver in ["", " 1.0.0", "1.0.0 ", "1.0", "not-semver"] {
        let p = base.join("bad_ver.plugin.json");
        std::fs::write(
            &p,
            serde_json::to_string_pretty(&serde_json::json!({
                "plugin_id": "demo.semver.bad",
                "version": bad_ver,
                "permissions": {
                    "schema_version": 1,
                    "defines": [],
                    "required": [],
                    "optional": []
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let out = Command::new(cordis_bin())
            .args(["plugin", "inspect"])
            .arg(&p)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected non-SemVer manifest version '{bad_ver}' to fail"
        );
    }

    let valid_digest = format!("sha256:{}", "a".repeat(64));

    // 2. Non-SemVer version in bundle manifest must be rejected.
    let bad_bundle_ver = base.join("bad_ver.bundle.json");
    std::fs::write(
        &bad_bundle_ver,
        serde_json::to_string_pretty(&serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "demo.bundle.bad",
            "version": "1.2.3 ",
            "host_compat": ">=0.6.0, <1.0.0",
            "permissions": {
                "schema_version": 1,
                "defines": [],
                "required": [],
                "optional": []
            },
            "artifacts": []
        }))
        .unwrap(),
    )
    .unwrap();
    let out_bver = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(&bad_bundle_ver)
        .output()
        .unwrap();
    assert!(!out_bver.status.success());

    // 3. Drive-prefix / colon paths in `entry` or `locales` must be rejected on all platforms.
    for bad_entry in ["C:plugin.wasm", "C:/artifacts/plugin.wasm", "artifacts/a:b.wasm"] {
        let p = base.join("bad_drive.bundle.json");
        std::fs::write(
            &p,
            serde_json::to_string_pretty(&serde_json::json!({
                "bundle_schema": 1,
                "plugin_id": "demo.drive",
                "version": "0.1.0",
                "host_compat": ">=0.6.0, <1.0.0",
                "permissions": {
                    "schema_version": 1,
                    "defines": [],
                    "required": [],
                    "optional": []
                },
                "artifacts": [{
                    "target": "wasm",
                    "abi": "wasm-component-v1",
                    "triple": "wasm32-wasip2",
                    "entry": bad_entry,
                    "artifact_digest": valid_digest,
                    "required_caps": ["cordis:plugin/host@0.1.0"]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let out = Command::new(cordis_bin())
            .args(["plugin", "inspect"])
            .arg(&p)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected drive-prefix/colon entry '{bad_entry}' to fail"
        );
    }

    // 4. Empty, whitespace-only, or NUL-containing `required_caps` must be rejected.
    for bad_cap in ["", "   ", "cordis\0cap"] {
        let p = base.join("bad_caps.bundle.json");
        std::fs::write(
            &p,
            serde_json::to_string_pretty(&serde_json::json!({
                "bundle_schema": 1,
                "plugin_id": "demo.caps",
                "version": "0.1.0",
                "host_compat": ">=0.6.0, <1.0.0",
                "permissions": {
                    "schema_version": 1,
                    "defines": [],
                    "required": [],
                    "optional": []
                },
                "artifacts": [{
                    "target": "wasm",
                    "abi": "wasm-component-v1",
                    "triple": "wasm32-wasip2",
                    "entry": "artifacts/wasm/plugin.wasm",
                    "artifact_digest": valid_digest,
                    "required_caps": [bad_cap]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let out = Command::new(cordis_bin())
            .args(["plugin", "inspect"])
            .arg(&p)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected invalid required_caps '{bad_cap:?}' to fail"
        );
    }
}

#[test]
fn cli_prefixes_rust_keyword_plugin_ids_and_guards_c_makefile_windows() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    for kw in ["match", "type", "async", "mod"] {
        let out = Command::new(cordis_bin())
            .args(["new", kw, "--template", "rust", "--out"])
            .arg(base)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cordis new {kw} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let cargo_toml = std::fs::read_to_string(base.join(kw).join("Cargo.toml")).unwrap();
        assert!(
            cargo_toml.contains(&format!("name = \"cordis-{kw}\"")),
            "expected prefixed crate name for Rust keyword '{kw}', got:\n{cargo_toml}"
        );
    }

    // Verify C Makefile removes `-fPIC` from unconditional CFLAGS and guards Windows cmd.exe.
    let c_out = Command::new(cordis_bin())
        .args(["new", "win.check", "--template", "c", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(c_out.status.success());
    let makefile = std::fs::read_to_string(base.join("win.check/Makefile")).unwrap();
    assert!(makefile.contains("CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2"));
    assert!(makefile.contains("SHLIB_CFLAGS := -fPIC"));
    assert!(makefile.contains("SHLIB_CFLAGS :=\n"));
    assert!(!makefile.contains("CFLAGS += -fPIC"));
    assert!(makefile.contains("SHLIB_LDFLAGS := -shared"));
    assert!(makefile.contains("SHLIB_LDFLAGS := -dynamiclib"));
    assert!(makefile.contains(".PHONY: all clean"));
    assert!(makefile.contains("$(CC) -Iinclude $(CPPFLAGS) $(SHLIB_CFLAGS) $(CFLAGS) $(SHLIB_LDFLAGS) $(LDFLAGS) -o $@ src/plugin.c"));
    assert!(!makefile.contains("CPPFLAGS ?="));
    assert!(!makefile.contains("LDFLAGS ?="));
    assert!(makefile.contains("ifeq ($(OS),Windows_NT)"));
    assert!(makefile.contains("if not exist build mkdir build"));
    assert!(makefile.contains("if exist build rmdir /s /q build"));
}

#[cfg(unix)]
#[test]
fn cli_build_sets_explicit_unix_file_modes_on_persisted_outputs() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.modes", "--template", "rust", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let plugin_dir = base.join("demo.modes");
    let dist_dir = base.join("dist");
    let fake_wasm = base.join("plugin.wasm");
    let fake_native = base.join("libplugin.so");
    std::fs::write(&fake_wasm, b"\0asm\x01\0\0\0wasm").unwrap();
    std::fs::write(&fake_native, b"\x7fELFnative").unwrap();

    let b_wasm = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--manifest"])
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

    let b_native = Command::new(cordis_bin())
        .args(["build", "--target", "native", "--manifest"])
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

    let mode_of = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode_of(&dist_dir.join("cordis.bundle.json")), 0o644);
    assert_eq!(mode_of(&dist_dir.join("locales/en.json")), 0o644);
    let bundle_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dist_dir.join("cordis.bundle.json")).unwrap())
            .unwrap();
    let artifacts = bundle_val["artifacts"].as_array().unwrap();
    let wasm_rel = artifacts
        .iter()
        .find(|a| a["target"] == "wasm")
        .and_then(|a| a["entry"].as_str())
        .expect("wasm artifact path");
    let native_rel = artifacts
        .iter()
        .find(|a| a["target"] == "native")
        .and_then(|a| a["entry"].as_str())
        .expect("native artifact path");
    assert_eq!(mode_of(&dist_dir.join(wasm_rel)), 0o644);
    assert_eq!(mode_of(&dist_dir.join(native_rel)), 0o755);
}

#[test]
fn cli_perms_diff_displays_localized_reasons_for_target_only_escalations() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let plugin_dir = base.join("demo.targets");
    std::fs::create_dir_all(plugin_dir.join("locales")).unwrap();

    // Lockfile already approves `net:connect`, `env:read`, and `fs:read` with initial targets.
    let lock_path = base.join("lock.json");
    std::fs::write(
        &lock_path,
        r#"{
  "schema_version": 1,
  "plugins": {
    "demo.targets": {
      "plugin_id": "demo.targets",
      "artifact_digest": "0.1.0",
      "approved_permissions": ["net:connect", "env:read", "fs:read"],
      "approved_hosts": ["old.example.com:443"],
      "approved_env": ["OLD_VAR"],
      "approved_paths": [{"mode": "read", "path": "data"}]
    }
  }
}"#,
    )
    .unwrap();

    std::fs::write(
        plugin_dir.join("locales/zh-CN.json"),
        r#"{
  "reason.host.new": "连接新的计费网关",
  "reason.env.new": "读取新凭证环境变量",
  "reason.path.new": "读取缓存目录"
}"#,
    )
    .unwrap();

    let manifest_path = plugin_dir.join("cordis.plugin.json");
    std::fs::write(
        &manifest_path,
        r#"{
  "plugin_id": "demo.targets",
  "version": "0.2.0",
  "locales": "locales",
  "permissions": {
    "schema_version": 1,
    "defines": [],
    "required": [
      {
        "domain": "net.connect",
        "targets": ["old.example.com:443"],
        "reason": "Existing host"
      },
      {
        "domain": "net.connect",
        "targets": ["billing.example.com:443"],
        "reason": "$reason.host.new"
      },
      {
        "domain": "env.read",
        "targets": ["OLD_VAR"],
        "reason": "Existing env"
      },
      {
        "domain": "env.read",
        "targets": ["NEW_SECRET_TOKEN"],
        "reason": "$reason.env.new"
      },
      {
        "domain": "fs.read",
        "targets": ["data"],
        "reason": "Existing path"
      },
      {
        "domain": "fs.read",
        "targets": ["cache"],
        "reason": "$reason.path.new"
      }
    ],
    "optional": []
  }
}"#,
    )
    .unwrap();

    let diff_out = Command::new(cordis_bin())
        .args(["perms", "diff", "--locale=zh-CN"])
        .arg(&lock_path)
        .arg(&manifest_path)
        .output()
        .unwrap();
    assert_eq!(
        diff_out.status.code(),
        Some(2),
        "expected exit code 2, stdout={} stderr={}",
        String::from_utf8_lossy(&diff_out.stdout),
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&diff_out.stdout);
    assert!(!stdout.contains("+ permissions:"), "only targets should escalate: {stdout}");
    assert!(stdout.contains("billing.example.com:443: 连接新的计费网关"), "got: {stdout}");
    assert!(stdout.contains("NEW_SECRET_TOKEN: 读取新凭证环境变量"), "got: {stdout}");
    assert!(stdout.contains("fs:read:cache: 读取缓存目录"), "got: {stdout}");
}

#[cfg(unix)]
#[test]
fn cordis_new_c_compiles_with_exported_empty_ldflags_and_cppflags() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let plugin_dir = base.join("demo.envflags");

    let new_out = Command::new(cordis_bin())
        .args(["new", "demo.envflags", "--template", "c", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(
        new_out.status.success(),
        "cordis new --template c failed: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );

    let build_out = Command::new(cordis_bin())
        .env("LDFLAGS", "")
        .env("CPPFLAGS", "")
        .args(["build", "--target", "native", "--manifest"])
        .arg(&plugin_dir)
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "C build with exported empty LDFLAGS/CPPFLAGS failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );

    let bundle_val: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(plugin_dir.join("dist/cordis.bundle.json")).unwrap(),
    )
    .unwrap();
    let artifact_rel = bundle_val["artifacts"][0]["entry"]
        .as_str()
        .expect("bundle artifact path");
    let so_path = plugin_dir.join("dist").join(artifact_rel);
    assert!(so_path.exists(), "compiled shared library must exist at {}", so_path.display());
    let so_bytes = std::fs::read(&so_path).unwrap();
    assert!(so_bytes.len() > 256, "compiled library must be non-empty");
    #[cfg(target_os = "linux")]
    assert_eq!(&so_bytes[..4], b"\x7fELF", "expected ELF magic bytes");
}

#[test]
fn cli_perms_diff_matches_whitespace_padded_fs_targets() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let plugin_dir = base.join("demo.fspad");
    std::fs::create_dir_all(plugin_dir.join("locales")).unwrap();

    let lock_path = base.join("lock.json");
    std::fs::write(
        &lock_path,
        r#"{
  "schema_version": 1,
  "plugins": {
    "demo.fspad": {
      "plugin_id": "demo.fspad",
      "artifact_digest": "0.1.0",
      "approved_permissions": ["fs:read", "fs:write"],
      "approved_hosts": [],
      "approved_env": [],
      "approved_paths": [{"mode": "read", "path": "data"}, {"mode": "write", "path": "state"}]
    }
  }
}"#,
    )
    .unwrap();

    std::fs::write(
        plugin_dir.join("locales/zh-CN.json"),
        r#"{
  "reason.fs.read.padded": "读取带空格缓存目录",
  "reason.fs.write.padded": "写入带空格日志目录"
}"#,
    )
    .unwrap();

    let manifest_path = plugin_dir.join("cordis.plugin.json");
    std::fs::write(
        &manifest_path,
        r#"{
  "plugin_id": "demo.fspad",
  "version": "0.2.0",
  "locales": "locales",
  "permissions": {
    "schema_version": 1,
    "defines": [],
    "required": [
      {
        "domain": "fs.read",
        "targets": ["data"],
        "reason": "Existing read path"
      },
      {
        "domain": "fs.read",
        "targets": ["  ./cache  "],
        "reason": "$reason.fs.read.padded"
      },
      {
        "domain": "fs.write",
        "targets": ["state"],
        "reason": "Existing write path"
      },
      {
        "domain": "fs.write",
        "targets": ["\tlogs/app\n"],
        "reason": "$reason.fs.write.padded"
      }
    ],
    "optional": []
  }
}"#,
    )
    .unwrap();

    let diff_out = Command::new(cordis_bin())
        .args(["perms", "diff", "--locale=zh-CN"])
        .arg(&lock_path)
        .arg(&manifest_path)
        .output()
        .unwrap();
    assert_eq!(
        diff_out.status.code(),
        Some(2),
        "expected exit code 2, stdout={} stderr={}",
        String::from_utf8_lossy(&diff_out.stdout),
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&diff_out.stdout);
    assert!(
        stdout.contains("fs:read:cache: 读取带空格缓存目录"),
        "expected trimmed fs.read reason match, got: {stdout}"
    );
    assert!(
        stdout.contains(&format!("fs:write:logs{}app: 写入带空格日志目录", std::path::MAIN_SEPARATOR)),
        "expected trimmed fs.write reason match, got: {stdout}"
    );
}


#[test]
fn cli_build_wires_wasm_bundle_extension_and_shared_runtime_fails_closed() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.wave5a", "--template", "rust", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let plugin_dir = base.join("demo.wave5a");
    let dist_dir = base.join("dist");
    let fake_wasm = base.join("demo_wave5a.wasm");
    std::fs::write(&fake_wasm, b"\0asm\x01\0\0\0wave5a").unwrap();

    // 1. WasmBundleExtension flags populate extensions.wasm cleanly.
    let build_wasm = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "wasm",
            "--wasm-stack-size",
            "65536",
            "--wasm-opt-level",
            "2",
            "--wasm-max-memory",
            "1048576",
            "--cwasm-cache-subdir",
            "v1/cache",
            "--hibernatable",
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
        build_wasm.status.success(),
        "wasm build with extensions failed: {}",
        String::from_utf8_lossy(&build_wasm.stderr)
    );
    let bundle_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dist_dir.join("cordis.bundle.json")).unwrap())
            .unwrap();
    assert_eq!(bundle_val["extensions"]["wasm"]["stack_size_bytes"], 65536);
    assert_eq!(bundle_val["extensions"]["wasm"]["opt_level"], "2");
    assert_eq!(bundle_val["extensions"]["wasm"]["max_memory_bytes"], 1_048_576);
    assert_eq!(bundle_val["extensions"]["wasm"]["cache_compiled_module"], true);
    assert_eq!(bundle_val["extensions"]["wasm"]["cwasm_cache_subdir"], "v1/cache");
    assert_eq!(bundle_val["extensions"]["wasm"]["hibernatable"], true);

    // 2. --shared-runtime MUST fail closed when sdk-meta/manifest.json is missing (never fabricate or fall back).
    let fake_native = base.join("libdemo_wave5a.so");
    std::fs::write(&fake_native, b"\x7fELFnative").unwrap();
    let empty_store = base.join("runtime-store");
    let fail_missing_meta = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "native",
            "--shared-runtime",
            "--abi-hash",
            "0123456789abcdef",
            "--bundle-sha256",
            &"a".repeat(64),
            "--runtime-store",
        ])
        .arg(&empty_store)
        .args(["--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_native)
        .output()
        .unwrap();
    assert!(
        !fail_missing_meta.status.success(),
        "expected --shared-runtime without sdk-meta to fail closed"
    );
    let stderr = String::from_utf8_lossy(&fail_missing_meta.stderr);
    assert!(
        stderr.contains("sdk-meta") && stderr.contains("refusing to silently fall back"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_runtime_fetch_from_local_mirror_and_gc_reclaims_unreferenced() {
    use cordis_bundle::{RuntimeArchive, SafeRelPath};

    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let mirror_root = base.join("mirror");
    let store_root = base.join("store");
    std::fs::create_dir_all(&mirror_root).unwrap();

    let abi_hash = "0123456789abcdef";
    let mut archive = RuntimeArchive::new(abi_hash).unwrap();
    archive
        .add_file(
            SafeRelPath::parse_single_filename("libstd-test.so").unwrap(),
            b"fake-std-bytes".to_vec(),
        )
        .unwrap();
    let (archive_bytes, bundle_sha256) = archive.encode().unwrap();
    let archive_path = mirror_root.join("rt.cordisrt");
    std::fs::write(&archive_path, &archive_bytes).unwrap();

    let bundle_path = base.join("cordis.bundle.json");
    let bundle_json = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "demo.rt",
        "version": "0.1.0",
        "host_compat": ">=0.6.0, <1.0.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": []
        },
        "artifacts": [
            {
                "target": "native",
                "abi": "stabby-v1",
                "triple": "x86_64-unknown-linux-gnu",
                "entry": "artifacts/native/libdemo_rt.so",
                "artifact_digest": format!("sha256:{}", "c".repeat(64)),
                "required_caps": [],
                "runtime_deps": {
                    "abi_hash": abi_hash,
                    "bundle_sha256": bundle_sha256.as_hex(),
                    "soname": "libstd-test.so",
                    "filename": "libstd-test.so",
                    "url": "file://rt.cordisrt"
                }
            }
        ]
    });
    std::fs::write(
        &bundle_path,
        serde_json::to_string_pretty(&bundle_json).unwrap(),
    )
    .unwrap();

    // 1. Fetch from confined local mirror into RuntimeStore.
    let fetch_out = Command::new(cordis_bin())
        .args(["runtime", "fetch"])
        .arg(&bundle_path)
        .args(["--store"])
        .arg(&store_root)
        .args(["--mirror-root"])
        .arg(&mirror_root)
        .output()
        .unwrap();
    assert!(
        fetch_out.status.success(),
        "cordis runtime fetch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fetch_out.stdout),
        String::from_utf8_lossy(&fetch_out.stderr)
    );
    assert!(
        store_root
            .join("runtimes")
            .join(abi_hash)
            .join(bundle_sha256.as_hex())
            .join("libstd-test.so")
            .is_file()
    );

    // 2. GC with bundle referenced preserves the runtime; GC with no references reclaims it.
    let gc_keep = Command::new(cordis_bin())
        .args(["runtime", "gc", "--json", "--store"])
        .arg(&store_root)
        .args(["--bundle"])
        .arg(&bundle_path)
        .output()
        .unwrap();
    assert!(gc_keep.status.success());
    let keep_report: serde_json::Value =
        serde_json::from_slice(&gc_keep.stdout).expect("parse gc keep json");
    assert_eq!(keep_report["preserved"].as_array().unwrap().len(), 1);
    assert_eq!(keep_report["removed"].as_array().unwrap().len(), 0);

    let gc_sweep = Command::new(cordis_bin())
        .args(["runtime", "gc", "--json", "--store"])
        .arg(&store_root)
        .output()
        .unwrap();
    assert!(gc_sweep.status.success());
    let sweep_report: serde_json::Value =
        serde_json::from_slice(&gc_sweep.stdout).expect("parse gc sweep json");
    assert_eq!(sweep_report["preserved"].as_array().unwrap().len(), 0);
    assert_eq!(sweep_report["removed"].as_array().unwrap().len(), 1);
}
