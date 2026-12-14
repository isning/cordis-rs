//! Integration tests for host `cordis.toml` permission policy, lockfile hot-reload upgrade gating,
//! multi-target `cordis.bundle.json` routing, N-1 golden artifact regression, and negative
//! security invariants (#279, #280, #283).

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use cordis_core::{Context, FiberState};
use cordis_loader::bundle_routing::{
    BundleRoutingError, BundleSelectionPolicy, HostBundleManifest, current_host_triple,
};
use cordis_loader::hot_reload::{HotReloadController, HotReloadError, HotReloadPolicy};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::permissions_host::{
    HostPermissionStore, HostPermissionsConfig, PermissionHostError,
};
use cordis_loader::plan::{LoadPlanBuilder, PluginEntry};
use cordis_loader::routing::{
    ArtifactKind, ArtifactRoutingError, UnifiedArtifactResolver,
    validate_bundle_target_matches_kind,
};
use cordis_permissions::PermissionError;
use cordis_plugin_abi::v1::{LocalizedText, PermissionEntitlements, PermissionRequirement};
use cordis_plugin_sdk::permissions::ContainerDirs;
use parking_lot::RwLock;
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    format!("sha256:{s}")
}

fn sample_container(root: &Path) -> ContainerDirs {
    let dirs = ContainerDirs {
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        tmp_dir: root.join("tmp"),
    };
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    std::fs::create_dir_all(&dirs.cache_dir).unwrap();
    std::fs::create_dir_all(&dirs.tmp_dir).unwrap();
    dirs
}

fn minimal_core_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32) (i32.const 0))
        )
        "#,
    )
    .expect("valid minimal core wasm")
}

fn compile_minimal_c_abi_lib(dir: &Path, stem: &str) -> PathBuf {
    let c_src = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#ifdef _WIN32
#define CORDIS_EXPORT __declspec(dllexport)
#else
#define CORDIS_EXPORT
#endif
CORDIS_EXPORT uint8_t *cordis_alloc(size_t size) { return (uint8_t *)malloc(size ? size : 1); }
CORDIS_EXPORT void cordis_free(uint8_t *ptr, size_t size) { (void)size; free(ptr); }
CORDIS_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)raw_ctx; (void)cfg_ptr; (void)cfg_len;
    return 0;
}
"#;
    let src_path = dir.join(format!("{stem}.c"));
    let lib_path = dir.join(format!(
        "{}{stem}{}",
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
        if let Some(parent) = lib_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            cmd.current_dir(parent);
        }
        cmd.args(["/nologo", "/LD", "/O2"])
            .arg(format!("/Fo:{}", obj_path.display()))
            .arg(format!("/Fe:{}", lib_path.display()))
            .arg(&src_path);
    } else {
        cmd.arg("-shared");
        if !cfg!(windows) {
            cmd.arg("-fPIC");
        }
        cmd.args(["-O2", "-o"]).arg(&lib_path).arg(&src_path);
    }
    let out = cmd.output().expect("cc");
    assert!(
        out.status.success(),
        "cc failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    lib_path
}

#[test]
fn cordis_toml_policy_presets_and_deny_precedence_are_enforced() {
    let toml_src = r#"
[permissions]
preset = "restricted"
allow_hosts = ["global.example.com:443"]

[permissions.plugins."demo.weather"]
preset = "standard"
allow = ["net.connect", "env.read"]
deny = ["env.read"]
allow_hosts = ["api.weather.example:443", "blocked.example:443"]
deny_hosts = ["blocked.example:443"]
allow_env = ["PUBLIC_WEATHER_KEY"]
"#;

    let cfg = HostPermissionsConfig::from_toml_str(toml_src).expect("parse cordis.toml");
    let root = tempfile::TempDir::new().expect("create tempdir");
    let dirs = sample_container(root.path());
    let lock_path = root.path().join("cordis.permissions.lock.json");

    let store = HostPermissionStore::open(&lock_path, cfg).expect("open store");
    let entitlements = PermissionEntitlements::default();
    let checker = store
        .compile_checker("demo.weather", &entitlements, dirs)
        .expect("compile checker");

    // `net.connect` allowed by plugin override; `api.weather.example:443` allowed.
    assert!(checker.check_permission("net.connect").is_ok());
    assert!(
        checker
            .check_net_host(
                "api.weather.example:443",
                Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
            )
            .is_ok()
    );
    // `deny_hosts` overrides `allow_hosts` (`deny > allow`).
    assert!(
        checker
            .check_net_host(
                "blocked.example:443",
                Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
            )
            .is_err()
    );
    // `deny` overrides `allow` for `env.read`.
    assert!(checker.check_permission("env.read").is_err());
}

#[test]
fn hot_reload_lockfile_persists_and_blocks_privilege_escalation() {
    let root = tempfile::TempDir::new().expect("create tempdir");
    let dirs = sample_container(root.path());
    let lock_path = root.path().join("cordis.permissions.lock.json");

    let cfg = HostPermissionsConfig::from_toml_str("[permissions]\npreset = \"standard\"\n")
        .expect("parse policy");
    let mut store = HostPermissionStore::open(&lock_path, cfg.clone()).expect("open store");

    let v1_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "fs.read".to_owned(),
            targets: vec!["data".to_owned()],
            reason: LocalizedText::Plain("read data".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };

    store
        .approve_and_persist("demo.reload", "sha256:v1", &v1_entitlements)
        .expect("approve v1");
    assert!(lock_path.exists());

    // Re-open from disk to prove persistence across restarts.
    let reopened = HostPermissionStore::open(&lock_path, cfg).expect("reopen lockfile");

    // Same-or-subset entitlements hot-reload succeeds.
    let ok_checker = reopened
        .evaluate_hot_reload_upgrade(
            "demo.reload",
            "sha256:v1-patch",
            &v1_entitlements,
            dirs.clone(),
        )
        .expect("same-permission hot reload should succeed");
    assert!(ok_checker.check_permission("fs.read").is_ok());

    // Escalated v2 requesting `net.connect` is blocked with PrivilegeEscalationBlocked.
    let v2_escalated = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data".to_owned()],
                reason: LocalizedText::Plain("read data".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "net.connect".to_owned(),
                targets: vec!["exfil.example.com:443".to_owned()],
                reason: LocalizedText::Plain("new outbound host".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };

    let err = reopened
        .evaluate_hot_reload_upgrade("demo.reload", "sha256:v2", &v2_escalated, dirs)
        .expect_err("escalated hot reload must be blocked");
    match err {
        PermissionHostError::PrivilegeEscalationBlocked { plugin_id, diff } => {
            assert_eq!(plugin_id, "demo.reload");
            assert!(diff.added_permissions.contains("net:connect"));
            assert!(diff.added_hosts.contains("exfil.example.com:443"));
        }
        other => panic!("unexpected error variant: {other}"),
    }
}

#[tokio::test]
async fn multi_target_bundle_routing_sha256_and_n_minus_1_golden_fixture() {
    // 1. N-1 frozen golden v1 bundle fixture must load, pass SHA-256 verification, and
    //    instantiate/activate end-to-end through UnifiedArtifactResolver + LoadPlan.
    let golden_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden_v1");
    let golden_bundle = HostBundleManifest::from_file(&golden_dir.join("cordis.bundle.json"))
        .expect("load golden v1");
    assert_eq!(golden_bundle.plugin_id, "cordis.golden-v1");
    let selected_golden = golden_bundle
        .select_artifact(&golden_dir, BundleSelectionPolicy::PreferWasm)
        .expect("select golden wasm");
    assert_eq!(selected_golden.artifact.target, "wasm");
    assert!(selected_golden.resolved_path.exists());

    let golden_resolver = UnifiedArtifactResolver::new().expect("create golden resolver");
    golden_resolver.register_artifact_path("cordis.golden-v1", &golden_dir);
    let mut golden_entry = PluginEntry::new(serde_json::json!({}));
    golden_entry.key = Some("cordis.golden-v1".to_owned());
    let mut golden_builder = LoadPlanBuilder::new();
    golden_builder
        .add_plugin(None, golden_entry)
        .expect("add golden plugin entry");
    let golden_plan = golden_builder.finish().expect("finish golden plan");
    let golden_ctx = Context::new();
    let golden_outcome = golden_plan.load(&golden_ctx, &golden_resolver).await;
    assert!(
        golden_outcome.is_ok(),
        "golden v1 core-wasm-v1 fixture must activate cleanly"
    );
    match &golden_outcome.entries()[0] {
        EntryOutcome::Spawned { fiber_handle, .. } => {
            assert_eq!(fiber_handle.state(), FiberState::Active);
        }
        other => panic!("expected Spawned for golden_v1, got {other:?}"),
    }
    let _ = golden_outcome.shutdown().await;
    assert_eq!(golden_resolver.live_foreign_count(), 0);

    // 2. Multi-target bundle selects wasm under PreferWasm and native under PreferNative.
    let bundle_dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_dir = bundle_dir.path().join("artifacts/wasm");
    let native_dir = bundle_dir.path().join("artifacts/native");
    std::fs::create_dir_all(&wasm_dir).unwrap();
    std::fs::create_dir_all(&native_dir).unwrap();

    let wasm_bytes = b"\0asm\x01\0\0\0wasm-bin";
    let native_bytes = b"\x7fELFnative-bin";
    std::fs::write(wasm_dir.join("mod.wasm"), wasm_bytes).unwrap();
    std::fs::write(native_dir.join("libmod.so"), native_bytes).unwrap();

    let bundle_json = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "demo.router",
        "version": "1.2.0",
        "host_compat": ">= 0.6.0 < 1.0.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": []
        },
        "artifacts": [
            {
                "target": "wasm",
                "abi": "wasm-component-v1",
                "triple": "wasm32-wasip2",
                "entry": "artifacts/wasm/mod.wasm",
                "artifact_digest": sha256_hex(wasm_bytes),
                "required_caps": ["cordis:plugin/host@0.1.0"]
            },
            {
                "target": "native",
                "abi": "stabby-v1",
                "triple": current_host_triple(),
                "entry": "artifacts/native/libmod.so",
                "artifact_digest": sha256_hex(native_bytes),
                "required_caps": ["cordis.abi.v1"]
            }
        ],
        "extensions": { "future_non_security": 123 }
    });
    let bundle_path = bundle_dir.path().join("cordis.bundle.json");
    std::fs::write(
        &bundle_path,
        serde_json::to_string_pretty(&bundle_json).unwrap(),
    )
    .unwrap();

    let parsed = HostBundleManifest::from_file(&bundle_path).expect("parse multi-target bundle");
    let pick_wasm = parsed
        .select_artifact(bundle_dir.path(), BundleSelectionPolicy::PreferWasm)
        .expect("prefer wasm");
    assert_eq!(pick_wasm.artifact.target, "wasm");

    let pick_native = parsed
        .select_artifact(bundle_dir.path(), BundleSelectionPolicy::PreferNative)
        .expect("prefer native");
    assert_eq!(pick_native.artifact.target, "native");

    // 3. Tampered artifact binary must fail SHA-256 verification.
    std::fs::write(wasm_dir.join("mod.wasm"), b"\0asm\x01\0\0\0TAMPERED").unwrap();
    let err = parsed
        .select_artifact(bundle_dir.path(), BundleSelectionPolicy::PreferWasm)
        .expect_err("tampered wasm must fail digest verification");
    assert!(matches!(err, BundleRoutingError::DigestMismatch { .. }));

    // 4. Fail-Closed on future permissions.schema_version.
    let mut bad_schema = bundle_json;
    bad_schema["permissions"]["schema_version"] = serde_json::json!(99);
    assert!(matches!(
        HostBundleManifest::from_json_str(&bad_schema.to_string()),
        Err(BundleRoutingError::Invalid(_))
    ));
}

#[tokio::test]
async fn unified_artifact_resolver_unwraps_bundle_and_rejects_tampered_sha256() {
    let bundle_dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_dir = bundle_dir.path().join("artifacts/wasm");
    std::fs::create_dir_all(&wasm_dir).unwrap();
    let wasm_bytes = minimal_core_wasm();
    let wasm_path = wasm_dir.join("plugin.wasm");
    std::fs::write(&wasm_path, &wasm_bytes).unwrap();

    let bundle_json = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "demo.bundle-resolver",
        "version": "1.0.0",
        "host_compat": ">=0.6.0 <1.0.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": []
        },
        "artifacts": [
            {
                "target": "wasm",
                "abi": "core-wasm-v1",
                "triple": "wasm32-unknown-unknown",
                "entry": "artifacts/wasm/plugin.wasm",
                "artifact_digest": sha256_hex(&wasm_bytes),
                "required_caps": ["cordis.abi.v1"]
            }
        ],
        "extensions": {}
    });
    let bundle_path = bundle_dir.path().join("cordis.bundle.json");
    std::fs::write(
        &bundle_path,
        serde_json::to_string_pretty(&bundle_json).unwrap(),
    )
    .unwrap();

    let resolver = UnifiedArtifactResolver::new().expect("create resolver");
    resolver.register_artifact_path("demo.bundle-resolver", &bundle_path);

    let mut entry = PluginEntry::new(serde_json::json!({}));
    entry.key = Some("demo.bundle-resolver".to_owned());
    let mut builder = LoadPlanBuilder::new();
    builder.add_plugin(None, entry).expect("add plugin entry");
    let plan = builder.finish().expect("finish plan");

    let ctx = Context::new();
    let outcome = plan.load(&ctx, &resolver).await;
    assert!(
        outcome.is_ok(),
        "valid bundle must load cleanly through LoadPlan"
    );
    assert_eq!(outcome.fiber_handles().count(), 1);
    let _ = outcome.shutdown().await;

    // Tamper with the underlying .wasm binary; LoadPlan resolution must fail SHA-256 verification.
    let mut tampered = wasm_bytes;
    tampered.push(0x00);
    std::fs::write(&wasm_path, &tampered).unwrap();
    let tampered_outcome = plan.load(&Context::new(), &resolver).await;
    assert!(
        !tampered_outcome.is_ok(),
        "tampered bundle must fail SHA-256 verification"
    );
    assert_eq!(tampered_outcome.fiber_handles().count(), 0);
}

#[tokio::test]
async fn hot_reload_controller_enforces_bundle_permission_upgrade_gate_end_to_end() {
    let root = tempfile::TempDir::new().expect("create tempdir");
    let bundle_dir = root.path().join("bundle");
    let wasm_dir = bundle_dir.join("artifacts/wasm");
    std::fs::create_dir_all(&wasm_dir).unwrap();

    let wasm_bytes = minimal_core_wasm();
    let wasm_digest = sha256_hex(&wasm_bytes);
    std::fs::write(wasm_dir.join("plugin.wasm"), &wasm_bytes).unwrap();

    let v1_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "fs.read".to_owned(),
            targets: vec!["data".to_owned()],
            reason: LocalizedText::Plain("read data".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };

    let write_bundle = |version: &str, entitlements: &PermissionEntitlements| {
        let manifest = serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "demo.gated-reload",
            "version": version,
            "host_compat": ">=0.6.0 <1.0.0",
            "permissions": entitlements,
            "artifacts": [
                {
                    "target": "wasm",
                    "abi": "core-wasm-v1",
                    "triple": "wasm32-wasip2",
                    "entry": "artifacts/wasm/plugin.wasm",
                    "artifact_digest": wasm_digest,
                    "required_caps": ["cordis.abi.v1"]
                }
            ],
            "extensions": {}
        });
        std::fs::write(
            bundle_dir.join("cordis.bundle.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    };

    write_bundle("1.0.0", &v1_entitlements);

    let lock_path = root.path().join("cordis.permissions.lock.json");
    let cfg = HostPermissionsConfig::from_toml_str("[permissions]\npreset = \"standard\"\n")
        .expect("parse host policy");
    let mut store = HostPermissionStore::open(&lock_path, cfg).expect("open store");
    store
        .approve_and_persist("demo.gated-reload", &wasm_digest, &v1_entitlements)
        .expect("approve v1");
    let shared_store = Arc::new(RwLock::new(store));

    let controller = HotReloadController::new(
        Context::new(),
        root.path().join("staging"),
        HotReloadPolicy::default(),
    )
    .expect("create controller")
    .with_permission_store(Arc::clone(&shared_store), root.path().join("containers"));

    // 1. Mount v1 bundle directly via bundle directory.
    let receipt_v1 = controller
        .mount(
            "demo.gated-reload",
            &bundle_dir,
            serde_json::json!({}),
            vec![],
        )
        .await
        .expect("mount v1 bundle");
    assert_eq!(receipt_v1.new_generation, 1);

    // 2. Update cordis.bundle.json on disk with escalated v2 permissions (`net.connect`).
    let v2_escalated = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data".to_owned()],
                reason: LocalizedText::Plain("read data".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "net.connect".to_owned(),
                targets: vec!["api.example.com:443".to_owned()],
                reason: LocalizedText::Plain("new outbound API".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };
    write_bundle("2.0.0", &v2_escalated);

    // 3. Hot reload MUST be blocked before draining generation 1.
    let err = controller
        .reload("demo.gated-reload", None)
        .await
        .expect_err("escalated reload must be blocked");
    assert!(matches!(
        err,
        HotReloadError::Permission(PermissionHostError::PrivilegeEscalationBlocked { .. })
    ));
    let (active_gen, _, _, _) = controller
        .current_generation("demo.gated-reload")
        .expect("generation 1 remains active");
    assert_eq!(active_gen, 1);

    // 4. After explicit host approval persisted to lockfile, hot reload succeeds to generation 2.
    shared_store
        .write()
        .approve_and_persist("demo.gated-reload", &wasm_digest, &v2_escalated)
        .expect("approve v2");
    let receipt_v2 = controller
        .reload("demo.gated-reload", None)
        .await
        .expect("approved v2 reload must succeed");
    assert_eq!(receipt_v2.previous_generation, Some(1));
    assert_eq!(receipt_v2.new_generation, 2);

    controller.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn hot_reload_without_lockfile_allows_unchanged_entitlements_and_blocks_escalation() {
    let root = tempfile::TempDir::new().expect("create tempdir");
    let bundle_dir = root.path().join("bundle");
    let wasm_dir = bundle_dir.join("artifacts/wasm");
    std::fs::create_dir_all(&wasm_dir).unwrap();

    let wasm_bytes = minimal_core_wasm();
    let wasm_digest = sha256_hex(&wasm_bytes);
    std::fs::write(wasm_dir.join("plugin.wasm"), &wasm_bytes).unwrap();

    let v1_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "fs.read".to_owned(),
            targets: vec!["data".to_owned()],
            reason: LocalizedText::Plain("read data".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };
    let write_bundle = |entitlements: &PermissionEntitlements| {
        let manifest = serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "demo.toml-only",
            "version": "1.0.0",
            "host_compat": ">=0.6.0 <1.0.0",
            "permissions": entitlements,
            "artifacts": [{
                "target": "wasm",
                "abi": "core-wasm-v1",
                "triple": "wasm32-wasip1",
                "entry": "artifacts/wasm/plugin.wasm",
                "artifact_digest": wasm_digest,
                "required_caps": ["cordis.abi.v1"]
            }],
            "extensions": {}
        });
        std::fs::write(
            bundle_dir.join("cordis.bundle.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    };
    write_bundle(&v1_entitlements);

    // No lockfile entry exists; plugin is authorized solely via cordis.toml.
    let lock_path = root.path().join("cordis.permissions.lock.json");
    let cfg = HostPermissionsConfig::from_toml_str(
        "[permissions]\npreset = \"standard\"\nallow = [\"fs.read\"]\n",
    )
    .expect("parse host policy");
    let store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, cfg).expect("open store"),
    ));

    let controller = HotReloadController::new(
        Context::new(),
        root.path().join("staging"),
        HotReloadPolicy::default(),
    )
    .expect("create controller")
    .with_permission_store(store, root.path().join("containers"));

    controller
        .mount("demo.toml-only", &bundle_dir, serde_json::json!({}), vec![])
        .await
        .expect("mount under cordis.toml without lockfile");

    // Unchanged entitlements reload must succeed without PrivilegeEscalationBlocked.
    let r2 = controller
        .reload("demo.toml-only", None)
        .await
        .expect("unchanged reload under cordis.toml must succeed");
    assert_eq!(r2.new_generation, 2);

    // Escalating entitlements must still be blocked.
    let v2_escalated = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data".to_owned()],
                reason: LocalizedText::Plain("read data".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "env.read".to_owned(),
                targets: vec!["SECRET_KEY".to_owned()],
                reason: LocalizedText::Plain("escalate".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };
    write_bundle(&v2_escalated);
    let err = controller
        .reload("demo.toml-only", None)
        .await
        .expect_err("escalated reload must be blocked");
    assert!(matches!(
        err,
        HotReloadError::Permission(PermissionHostError::PrivilegeEscalationBlocked { .. })
    ));

    controller.shutdown_all().await.expect("shutdown");
}

#[test]
fn bundle_negative_security_invariants() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_bytes = minimal_core_wasm();
    let digest = sha256_hex(&wasm_bytes);

    let make_manifest = |schema: u32, host_compat: &str, entry: &str, caps: serde_json::Value| {
        serde_json::json!({
            "bundle_schema": schema,
            "plugin_id": "demo.neg",
            "version": "1.0.0",
            "host_compat": host_compat,
            "permissions": {
                "schema_version": 1,
                "defines": [],
                "required": [],
                "optional": []
            },
            "artifacts": [{
                "target": "wasm",
                "abi": "core-wasm-v1",
                "triple": "wasm32-wasip2",
                "entry": entry,
                "artifact_digest": digest,
                "required_caps": caps
            }],
            "extensions": {}
        })
    };

    // 1. `../` path traversal in entry is rejected.
    let traversal = make_manifest(1, ">=0.6.0 <1.0.0", "../escape.wasm", serde_json::json!([]));
    assert!(matches!(
        HostBundleManifest::from_json_str(&traversal.to_string()),
        Err(BundleRoutingError::Invalid(_))
    ));

    // 2. `bundle_schema > 1` is rejected fail-closed.
    let future_schema = make_manifest(2, ">=0.6.0 <1.0.0", "mod.wasm", serde_json::json!([]));
    assert!(matches!(
        HostBundleManifest::from_json_str(&future_schema.to_string()),
        Err(BundleRoutingError::Invalid(_))
    ));

    // 3. `host_compat` semver mismatch is rejected.
    let bad_compat = make_manifest(1, ">=99.0.0", "mod.wasm", serde_json::json!([]));
    assert!(matches!(
        HostBundleManifest::from_json_str(&bad_compat.to_string()),
        Err(BundleRoutingError::Invalid(_))
    ));

    // 4. Empty capability identifier is rejected during validate().
    let empty_cap = make_manifest(1, ">=0.6.0 <1.0.0", "mod.wasm", serde_json::json!([""]));
    assert!(matches!(
        HostBundleManifest::from_json_str(&empty_cap.to_string()),
        Err(BundleRoutingError::Invalid(_))
    ));

    // 5. Unsupported `required_caps` skips the artifact and fails closed with NoCompatibleArtifact.
    let unsupported_cap = make_manifest(
        1,
        ">=0.6.0 <1.0.0",
        "mod.wasm",
        serde_json::json!(["cordis.future.cap@9.0.0"]),
    );
    let parsed_cap = HostBundleManifest::from_json_str(&unsupported_cap.to_string())
        .expect("syntactically valid cap");
    assert!(matches!(
        parsed_cap.select_artifact(dir.path(), BundleSelectionPolicy::PreferWasm),
        Err(BundleRoutingError::NoCompatibleArtifact { .. })
    ));

    // 6. Target-spoofing check (`validate_bundle_target_matches_kind`) rejects mismatches.
    let spoof_err = validate_bundle_target_matches_kind(
        "wasm",
        "core-wasm-v1",
        ArtifactKind::CAbiCdylib,
        Path::new("artifacts/wasm/fake.wasm"),
    )
    .expect_err("target spoofing must be rejected");
    assert!(matches!(
        spoof_err,
        ArtifactRoutingError::Bundle(BundleRoutingError::Invalid(_))
    ));

    // 7. Symlink escape outside bundle directory is rejected on Unix.
    #[cfg(unix)]
    {
        let bundle_sub = dir.path().join("bundle_sym");
        std::fs::create_dir_all(&bundle_sub).unwrap();
        let outside_file = dir.path().join("outside.wasm");
        std::fs::write(&outside_file, &wasm_bytes).unwrap();
        std::os::unix::fs::symlink(&outside_file, bundle_sub.join("link.wasm")).unwrap();

        let sym_manifest =
            make_manifest(1, ">=0.6.0 <1.0.0", "link.wasm", serde_json::json!([]));
        let parsed_sym =
            HostBundleManifest::from_json_str(&sym_manifest.to_string()).expect("parse manifest");
        let err = parsed_sym
            .select_artifact(&bundle_sub, BundleSelectionPolicy::PreferWasm)
            .expect_err("symlink escape must be rejected");
        assert!(matches!(err, BundleRoutingError::Invalid(_)));
    }
}

#[tokio::test]
async fn restricted_preset_and_deny_native_load_block_bundle_and_raw_native_libs() {
    let root = tempfile::TempDir::new().expect("create tempdir");
    let raw_lib = compile_minimal_c_abi_lib(root.path(), "restricted_native");
    let raw_bytes = std::fs::read(&raw_lib).unwrap();

    // Build a bundle wrapping the same native library.
    let bundle_dir = root.path().join("native_bundle");
    let native_sub = bundle_dir.join("artifacts/native");
    std::fs::create_dir_all(&native_sub).unwrap();
    let bundled_name = raw_lib.file_name().unwrap().to_string_lossy().into_owned();
    std::fs::write(native_sub.join(&bundled_name), &raw_bytes).unwrap();
    let bundle_json = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "demo.native-blocked",
        "version": "1.0.0",
        "host_compat": ">=0.6.0 <1.0.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": []
        },
        "artifacts": [{
            "target": "native",
            "abi": "c-abi-v1",
            "triple": current_host_triple(),
            "entry": format!("artifacts/native/{bundled_name}"),
            "artifact_digest": sha256_hex(&raw_bytes),
            "required_caps": ["cordis.abi.v1"]
        }],
        "extensions": {}
    });
    std::fs::write(
        bundle_dir.join("cordis.bundle.json"),
        serde_json::to_string_pretty(&bundle_json).unwrap(),
    )
    .unwrap();

    let lock_path = root.path().join("cordis.permissions.lock.json");
    let restricted_cfg =
        HostPermissionsConfig::from_toml_str("[permissions]\npreset = \"restricted\"\n")
            .expect("parse restricted policy");
    let restricted_store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, restricted_cfg).expect("open store"),
    ));

    let resolver = UnifiedArtifactResolver::new()
        .expect("create resolver")
        .with_bundle_policy(BundleSelectionPolicy::PreferNative)
        .with_permission_store(Arc::clone(&restricted_store), root.path().join("containers"));

    let load_single = |key: &str| {
        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some(key.to_owned());
        let mut builder = LoadPlanBuilder::new();
        builder.add_plugin(None, entry).expect("add plugin");
        builder.finish().expect("finish plan")
    };

    // 1. Bundle native library blocked under Restricted preset.
    resolver.register_artifact_path("demo.native-blocked", &bundle_dir);
    let bundle_outcome = load_single("demo.native-blocked")
        .load(&Context::new(), &resolver)
        .await;
    match &bundle_outcome.entries()[0] {
        EntryOutcome::Failed { failure, .. } => {
            assert!(
                failure.to_string().contains("sys:native-load"),
                "expected sys:native-load denial, got: {failure}"
            );
        }
        other => panic!("expected Failed for bundled native lib under Restricted, got {other:?}"),
    }

    // 2. Raw non-bundle native library blocked under Restricted preset via UnifiedArtifactResolver.
    resolver.register_artifact_path("demo.raw-native", &raw_lib);
    let raw_outcome = load_single("demo.raw-native")
        .load(&Context::new(), &resolver)
        .await;
    match &raw_outcome.entries()[0] {
        EntryOutcome::Failed { failure, .. } => {
            assert!(
                failure.to_string().contains("sys:native-load"),
                "expected sys:native-load denial, got: {failure}"
            );
        }
        other => panic!("expected Failed for raw native lib under Restricted, got {other:?}"),
    }

    // 3. Raw non-bundle native library blocked under Restricted preset via HotReloadController.
    let controller = HotReloadController::new(
        Context::new(),
        root.path().join("staging"),
        HotReloadPolicy::default(),
    )
    .expect("create controller")
    .with_permission_store(Arc::clone(&restricted_store), root.path().join("containers"));
    let hr_err = controller
        .mount("demo.raw-native", &raw_lib, serde_json::json!({}), vec![])
        .await
        .expect_err("HotReloadController must block raw native lib under Restricted preset");
    assert!(matches!(
        hr_err,
        HotReloadError::Permission(PermissionHostError::Compile(
            PermissionError::Denied { ref permission, .. }
        )) if permission == "sys:native-load"
    ));

    // 4. Explicit `deny = ["sys:native-load"]` blocks native library even under Trusted preset.
    let deny_cfg = HostPermissionsConfig::from_toml_str(
        "[permissions]\npreset = \"trusted\"\ndeny = [\"sys:native-load\"]\n",
    )
    .expect("parse deny policy");
    let deny_store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, deny_cfg).expect("open deny store"),
    ));
    resolver.set_permission_store(deny_store, root.path().join("containers"));
    let deny_outcome = load_single("demo.raw-native")
        .load(&Context::new(), &resolver)
        .await;
    match &deny_outcome.entries()[0] {
        EntryOutcome::Failed { failure, .. } => {
            assert!(
                failure.to_string().contains("sys:native-load"),
                "expected sys:native-load denial, got: {failure}"
            );
        }
        other => panic!("expected Failed for explicit sys:native-load deny, got {other:?}"),
    }

    controller.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn hot_reload_native_bundle_mount_and_reload_with_alias_key_ne_plugin_id() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let bundle_dir = dir.path().join("native_alias_bundle");
    std::fs::create_dir_all(&bundle_dir).unwrap();

    let lib_path = compile_minimal_c_abi_lib(&bundle_dir, "alias_native");
    let lib_name = lib_path.file_name().unwrap().to_str().unwrap().to_owned();
    let lib_bytes = std::fs::read(&lib_path).unwrap();
    let digest = sha256_hex(&lib_bytes);

    let manifest = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "org.example.native_real",
        "version": "1.0.0",
        "host_compat": ">=0.1.0",
        "artifacts": [
            {
                "target": "native",
                "abi": "c-abi-v1",
                "triple": current_host_triple(),
                "entry": lib_name,
                "artifact_digest": digest,
                "required_caps": ["cordis.abi.v1"]
            }
        ]
    });
    std::fs::write(
        bundle_dir.join("cordis.bundle.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // Global preset is Restricted, while per-plugin policy for `org.example.native_real` is Standard.
    // Mounting with alias key `custom.alias.key` != `org.example.native_real` must check
    // `sys:native-load` against `bundle.plugin_id` (`org.example.native_real`) and succeed.
    let toml_src = r#"
[permissions]
preset = "restricted"

[permissions.plugins."org.example.native_real"]
preset = "standard"
"#;
    let cfg = HostPermissionsConfig::from_toml_str(toml_src).expect("parse toml");
    let lock_path = dir.path().join("cordis.permissions.lock.json");
    let store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, cfg).expect("open store"),
    ));

    let controller = HotReloadController::new(
        Context::new(),
        dir.path().join("staging"),
        HotReloadPolicy::default(),
    )
    .expect("create controller")
    .with_bundle_policy(BundleSelectionPolicy::PreferNative)
    .with_permission_store(store, dir.path().join("containers"));

    let receipt = controller
        .mount("custom.alias.key", &bundle_dir, serde_json::json!({}), vec![])
        .await
        .expect("mount with alias key != bundle.plugin_id must succeed");
    assert_eq!(receipt.logical_key, "custom.alias.key");
    assert_eq!(receipt.artifact_kind, ArtifactKind::CAbiCdylib);

    let reload_receipt = controller
        .reload("custom.alias.key", None)
        .await
        .expect("reload with alias key != bundle.plugin_id must succeed");
    assert_eq!(reload_receipt.new_generation, 2);

    controller.shutdown_all().await.expect("shutdown_all");
}

#[test]
fn multi_artifact_bundle_required_caps_fallback_selects_compatible_artifact() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_future = minimal_core_wasm();
    let mut wasm_compat = minimal_core_wasm();
    // Append a harmless custom section byte change so digests differ, or just use valid wasm.
    // Two distinct valid minimal wasm modules:
    let wasm_compat_2 = wat::parse_str(
        r#"
        (module
            (memory (export "memory") 2)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32) (i32.const 0))
        )
        "#,
    )
    .expect("valid second wasm");
    wasm_compat.clear();
    wasm_compat.extend_from_slice(&wasm_compat_2);

    std::fs::write(dir.path().join("future.wasm"), &wasm_future).unwrap();
    std::fs::write(dir.path().join("compat.wasm"), &wasm_compat).unwrap();

    let manifest_json = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "org.example.caps_fallback",
        "version": "1.0.0",
        "artifacts": [
            {
                "target": "wasm",
                "abi": "core-wasm-v1",
                "triple": "wasm32-unknown-unknown",
                "entry": "future.wasm",
                "artifact_digest": sha256_hex(&wasm_future),
                "required_caps": ["cordis.abi.v1", "cordis.future.v99"]
            },
            {
                "target": "wasm",
                "abi": "core-wasm-v1",
                "triple": "wasm32-unknown-unknown",
                "entry": "compat.wasm",
                "artifact_digest": sha256_hex(&wasm_compat),
                "required_caps": ["cordis.abi.v1"]
            }
        ]
    });
    let manifest_path = dir.path().join("cordis.bundle.json");
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest_json).unwrap(),
    )
    .unwrap();

    let manifest = HostBundleManifest::from_file(&manifest_path).expect("parse manifest");

    // Default host caps do NOT include `cordis.future.v99`, so router must skip `future.wasm`
    // and fall back to `compat.wasm`.
    let selected = manifest
        .select_artifact(dir.path(), BundleSelectionPolicy::PreferWasm)
        .expect("must fall back to compatible artifact");
    assert_eq!(selected.artifact.entry, "compat.wasm");
    assert_eq!(selected.bytes, wasm_compat);

    // When the host explicitly supports `cordis.future.v99`, router picks `future.wasm`.
    let selected_future = manifest
        .select_artifact_with_caps(
            dir.path(),
            BundleSelectionPolicy::PreferWasm,
            &["cordis.abi.v1", "cordis.future.v99"],
        )
        .expect("select future artifact when cap is supported");
    assert_eq!(selected_future.artifact.entry, "future.wasm");

    // When no artifact's caps are satisfied, returns NoCompatibleArtifact.
    let err = manifest
        .select_artifact_with_caps(dir.path(), BundleSelectionPolicy::PreferWasm, &[])
        .expect_err("must fail when no artifact caps are satisfied");
    assert!(matches!(err, BundleRoutingError::NoCompatibleArtifact { .. }));
}

#[test]
fn detect_artifact_kind_does_not_reject_js_file_starting_with_mz() {
    use cordis_loader::routing::{detect_artifact_kind, detect_artifact_kind_from_bytes};

    let dir = tempfile::TempDir::new().expect("create tempdir");
    let js_path = dir.path().join("plugin.js");
    // Valid JS file starting with ASCII "MZ" and longer than 64 bytes.
    let js_src = b"MZ = { version: 1, description: 'valid JavaScript module starting with MZ header bytes' };
export default MZ;
";
    std::fs::write(&js_path, js_src).unwrap();

    assert_eq!(
        detect_artifact_kind(&js_path).expect("detect_artifact_kind on JS starting with MZ"),
        ArtifactKind::JsPackage
    );
    assert_eq!(
        detect_artifact_kind_from_bytes(&js_path, js_src)
            .expect("detect_artifact_kind_from_bytes on JS starting with MZ"),
        ArtifactKind::JsPackage
    );
}

#[test]
fn detect_artifact_kind_classifies_fat_macho_universal_dylib() {
    use cordis_loader::routing::detect_artifact_kind_from_bytes;

    // Build a minimal valid 64-bit little-endian Mach-O MH_DYLIB slice exporting `_cordis_plugin_entry`.
    let build_macho_slice = |cpu_type: u32, cpu_subtype: u32| -> Vec<u8> {
        let sym_name = b"\0_cordis_plugin_entry\0";
        let mach_header_size: u32 = 32;
        let symtab_cmd_size: u32 = 24;
        let symoff: u32 = mach_header_size + symtab_cmd_size; // 56
        let nlist64_size: u32 = 16;
        let stroff: u32 = symoff + nlist64_size; // 72
        let strsize: u32 = sym_name.len() as u32;

        let mut slice = Vec::new();
        // mach_header_64 (32 bytes)
        slice.extend_from_slice(&0xfeedfacfu32.to_le_bytes()); // MH_MAGIC_64
        slice.extend_from_slice(&cpu_type.to_le_bytes());
        slice.extend_from_slice(&cpu_subtype.to_le_bytes());
        slice.extend_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        slice.extend_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        slice.extend_from_slice(&symtab_cmd_size.to_le_bytes()); // sizeofcmds
        slice.extend_from_slice(&0u32.to_le_bytes()); // flags
        slice.extend_from_slice(&0u32.to_le_bytes()); // reserved
        // symtab_command (24 bytes): LC_SYMTAB = 0x2
        slice.extend_from_slice(&0x2u32.to_le_bytes()); // cmd
        slice.extend_from_slice(&symtab_cmd_size.to_le_bytes()); // cmdsize
        slice.extend_from_slice(&symoff.to_le_bytes()); // symoff
        slice.extend_from_slice(&1u32.to_le_bytes()); // nsyms
        slice.extend_from_slice(&stroff.to_le_bytes()); // stroff
        slice.extend_from_slice(&strsize.to_le_bytes()); // strsize
        // nlist_64 (16 bytes): external defined symbol (N_SECT | N_EXT = 0x0e | 0x01 = 0x0f), n_sect = 1
        slice.extend_from_slice(&1u32.to_le_bytes()); // n_strx = 1 ("_cordis_plugin_entry")
        slice.push(0x0f); // n_type = N_SECT | N_EXT
        slice.push(1); // n_sect = 1
        slice.extend_from_slice(&0u16.to_le_bytes()); // n_desc
        slice.extend_from_slice(&0u64.to_le_bytes()); // n_value
        // string table
        slice.extend_from_slice(sym_name);
        slice
    };

    const CPU_TYPE_X86_64: u32 = 0x0100_0007;
    const CPU_SUBTYPE_X86_64_ALL: u32 = 3;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;
    const CPU_SUBTYPE_ARM64_ALL: u32 = 0;

    let x86_64_slice = build_macho_slice(CPU_TYPE_X86_64, CPU_SUBTYPE_X86_64_ALL);
    let arm64_slice = build_macho_slice(CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64_ALL);

    // Wrap both x86_64 and arm64 slices in a Fat Mach-O 32-bit container
    // (big-endian header: FAT_MAGIC = 0xCAFEBABE, nfat_arch = 2).
    let x86_64_offset: u32 = 4096;
    let arm64_offset: u32 = 8192;
    let mut fat = Vec::with_capacity(arm64_offset as usize + arm64_slice.len());
    fat.extend_from_slice(&0xcafebabeu32.to_be_bytes()); // FAT_MAGIC
    fat.extend_from_slice(&2u32.to_be_bytes()); // nfat_arch = 2
    // fat_arch #1: X86_64
    fat.extend_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
    fat.extend_from_slice(&CPU_SUBTYPE_X86_64_ALL.to_be_bytes());
    fat.extend_from_slice(&x86_64_offset.to_be_bytes());
    fat.extend_from_slice(&(x86_64_slice.len() as u32).to_be_bytes());
    fat.extend_from_slice(&12u32.to_be_bytes()); // align (2^12 = 4096)
    // fat_arch #2: ARM64
    fat.extend_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
    fat.extend_from_slice(&CPU_SUBTYPE_ARM64_ALL.to_be_bytes());
    fat.extend_from_slice(&arm64_offset.to_be_bytes());
    fat.extend_from_slice(&(arm64_slice.len() as u32).to_be_bytes());
    fat.extend_from_slice(&12u32.to_be_bytes()); // align (2^12 = 4096)
    fat.resize(x86_64_offset as usize, 0);
    fat.extend_from_slice(&x86_64_slice);
    fat.resize(arm64_offset as usize, 0);
    fat.extend_from_slice(&arm64_slice);

    let kind = detect_artifact_kind_from_bytes(Path::new("libuniversal.dylib"), &fat)
        .expect("Fat Mach-O universal dylib must be classified as CAbiCdylib");
    assert_eq!(kind, ArtifactKind::CAbiCdylib);
}

#[test]
fn bundle_manifest_from_file_enforces_size_cap_and_rejects_symlink() {
    let dir = tempfile::TempDir::new().expect("create tempdir");

    // 1. Oversized manifest (> 1 MiB) is rejected.
    let huge_path = dir.path().join("huge.bundle.json");
    let huge = vec![b' '; 1024 * 1024 + 16];
    std::fs::write(&huge_path, &huge).unwrap();
    let err = HostBundleManifest::from_file(&huge_path)
        .expect_err("oversized bundle manifest must be rejected");
    assert!(matches!(err, BundleRoutingError::Invalid(_)), "got: {err:?}");

    // 2. Symlink manifest is rejected on Unix.
    #[cfg(unix)]
    {
        let real_path = dir.path().join("real.bundle.json");
        std::fs::write(&real_path, r#"{"bundle_schema":1,"plugin_id":"org.example.sym"}"#).unwrap();
        let link_path = dir.path().join("link.bundle.json");
        std::os::unix::fs::symlink(&real_path, &link_path).unwrap();
        let sym_err = HostBundleManifest::from_file(&link_path)
            .expect_err("symlink bundle manifest must be rejected");
        assert!(matches!(sym_err, BundleRoutingError::Io { .. }), "got: {sym_err:?}");
    }
}

#[tokio::test]
async fn raw_non_bundle_wasm_routes_through_host_permission_store() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_path = dir.path().join("raw.wasm");
    std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

    let cfg = HostPermissionsConfig::from_toml_str(
        r#"[permissions]
preset = "restricted"
"#,
    )
    .expect("parse toml");
    let lock_path = dir.path().join("cordis.permissions.lock.json");
    let store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, cfg).expect("open store"),
    ));
    let containers = dir.path().join("containers");

    let resolver = UnifiedArtifactResolver::new()
        .expect("create resolver")
        .with_permission_store(store, &containers);

    // Valid plugin ID creates container dirs and compiles checker via HostPermissionStore.
    resolver.register_artifact_path("org.example.raw_wasm", &wasm_path);
    let mut entry = PluginEntry::new(serde_json::json!({}));
    entry.key = Some("org.example.raw_wasm".to_owned());
    let mut builder = LoadPlanBuilder::new();
    builder.add_plugin(None, entry).expect("add plugin entry");
    let plan = builder.finish().expect("finish plan");
    let ctx = Context::new();
    let outcome = plan.load(&ctx, &resolver).await;
    assert!(
        outcome.is_ok(),
        "raw wasm with valid plugin_id must resolve and activate cleanly"
    );
    let _ = outcome.shutdown().await;
    assert!(
        containers.join("org.example.raw_wasm").join("data").is_dir(),
        "raw wasm must be routed through HostPermissionStore and create container dirs"
    );

    // Invalid plugin ID (path traversal) must be rejected fail-closed by HostPermissionStore.
    resolver.register_artifact_path("../escape", &wasm_path);
    let mut bad_entry = PluginEntry::new(serde_json::json!({}));
    bad_entry.key = Some("../escape".to_owned());
    let mut bad_builder = LoadPlanBuilder::new();
    bad_builder
        .add_plugin(None, bad_entry)
        .expect("add bad plugin entry");
    let bad_plan = bad_builder.finish().expect("finish bad plan");
    let bad_ctx = Context::new();
    let bad_outcome = bad_plan.load(&bad_ctx, &resolver).await;
    assert!(
        !bad_outcome.is_ok(),
        "raw wasm with invalid plugin_id must be rejected by HostPermissionStore"
    );
    let _ = bad_outcome.shutdown().await;
}

#[test]
fn host_permission_store_rejects_mismatched_lockfile_plugin_id() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let lock_path = dir.path().join("cordis.permissions.lock.json");
    std::fs::write(
        &lock_path,
        r#"{
  "version": 1,
  "plugins": {
    "plugin.a": {
      "plugin_id": "plugin.b",
      "artifact_digest": "sha256:0000",
      "approved_permissions": ["net:connect"],
      "approved_hosts": ["api.example.com"],
      "approved_env": [],
      "approved_paths": []
    }
  }
}"#,
    )
    .expect("write mismatched lockfile");

    let err = HostPermissionStore::open(&lock_path, HostPermissionsConfig::default())
        .expect_err("lockfile entry with mismatched plugin_id must be rejected on open");
    assert!(
        err.to_string().contains("mismatched plugin_id"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn trusted_preset_hot_reload_blocks_optional_to_required_promotion_without_lockfile() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let bundle_dir = dir.path().join("trusted_opt_promo");
    let wasm_dir = bundle_dir.join("artifacts/wasm");
    std::fs::create_dir_all(&wasm_dir).unwrap();
    let wasm_bytes = minimal_core_wasm();
    let digest = sha256_hex(&wasm_bytes);
    std::fs::write(wasm_dir.join("plugin.wasm"), &wasm_bytes).unwrap();

    // v1 declares `custom: db:admin` as OPTIONAL (not granted under Trusted preset without lockfile).
    let v1_manifest = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "org.example.trusted_promo",
        "version": "1.0.0",
        "host_compat": ">=0.1.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": [{
                "domain": "custom",
                "targets": ["db:admin"],
                "reason": "Optional admin access"
            }]
        },
        "artifacts": [{
            "target": "wasm",
            "abi": "core-wasm-v1",
            "triple": "wasm32-unknown-unknown",
            "entry": "artifacts/wasm/plugin.wasm",
            "artifact_digest": digest,
            "required_caps": ["cordis.abi.v1"]
        }]
    });
    let manifest_path = bundle_dir.join("cordis.bundle.json");
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&v1_manifest).unwrap(),
    )
    .unwrap();

    // Trusted preset, NO lockfile entry.
    let cfg = HostPermissionsConfig::from_toml_str("[permissions]\npreset = \"trusted\"\n")
        .expect("parse trusted policy");
    let lock_path = dir.path().join("cordis.permissions.lock.json");
    let store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, cfg).expect("open store"),
    ));

    let controller = HotReloadController::new(
        Context::new(),
        dir.path().join("staging"),
        HotReloadPolicy::default(),
    )
    .expect("create controller")
    .with_permission_store(store, dir.path().join("containers"));

    controller
        .mount(
            "org.example.trusted_promo",
            &bundle_dir,
            serde_json::json!({}),
            vec![],
        )
        .await
        .expect("v1 mount under Trusted preset must succeed");

    // v2 promotes `db:admin` from optional -> required.
    let v2_manifest = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "org.example.trusted_promo",
        "version": "2.0.0",
        "host_compat": ">=0.1.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [{
                "domain": "custom",
                "targets": ["db:admin"],
                "reason": "Promoted admin access"
            }],
            "optional": []
        },
        "artifacts": [{
            "target": "wasm",
            "abi": "core-wasm-v1",
            "triple": "wasm32-unknown-unknown",
            "entry": "artifacts/wasm/plugin.wasm",
            "artifact_digest": digest,
            "required_caps": ["cordis.abi.v1"]
        }]
    });
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&v2_manifest).unwrap(),
    )
    .unwrap();

    let err = controller
        .reload("org.example.trusted_promo", None)
        .await
        .expect_err("promoting optional -> required under Trusted without lockfile must be blocked");
    assert!(
        matches!(
            err,
            HotReloadError::Permission(PermissionHostError::PrivilegeEscalationBlocked { .. })
        ),
        "expected PrivilegeEscalationBlocked, got: {err:?}"
    );

    controller.shutdown_all().await.expect("shutdown_all");
}

#[tokio::test]
async fn hot_reload_blocks_wasm_to_native_lane_escalation() {
    let dir = tempfile::tempdir().unwrap();
    let bundle_dir = dir.path().join("bundle");
    let wasm_dir = bundle_dir.join("artifacts/wasm");
    let native_dir = bundle_dir.join("artifacts/native");
    std::fs::create_dir_all(&wasm_dir).unwrap();
    std::fs::create_dir_all(&native_dir).unwrap();

    let wasm_bytes = minimal_core_wasm();
    let wasm_path = wasm_dir.join("plugin.wasm");
    std::fs::write(&wasm_path, &wasm_bytes).unwrap();
    let wasm_digest = sha256_hex(&wasm_bytes);

    let native_lib_path = compile_minimal_c_abi_lib(&native_dir, "lane_escape_native");
    let native_file_name = native_lib_path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let native_rel = format!("artifacts/native/{native_file_name}");
    let native_bytes = std::fs::read(&native_lib_path).unwrap();
    let native_digest = sha256_hex(&native_bytes);

    let v1_manifest = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "org.example.lane_escape",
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
            "entry": "artifacts/wasm/plugin.wasm",
            "artifact_digest": wasm_digest,
            "required_caps": ["cordis.abi.v1"]
        }]
    });
    let manifest_path = bundle_dir.join("cordis.bundle.json");
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&v1_manifest).unwrap(),
    )
    .unwrap();

    let cfg = HostPermissionsConfig::from_toml_str("[permissions]\npreset = \"standard\"\n")
        .expect("parse standard policy");
    let lock_path = dir.path().join("cordis.permissions.lock.json");
    let store = Arc::new(RwLock::new(
        HostPermissionStore::open(&lock_path, cfg).expect("open store"),
    ));

    let controller = HotReloadController::new(
        Context::new(),
        dir.path().join("staging"),
        HotReloadPolicy::default(),
    )
    .expect("create controller")
    .with_permission_store(store, dir.path().join("containers"));

    controller
        .mount(
            "org.example.lane_escape",
            &bundle_dir,
            serde_json::json!({}),
            vec![],
        )
        .await
        .expect("v1 wasm mount must succeed");

    // v2 drops wasm and substitutes an unsandboxed native cdylib with identical permissions.
    let v2_manifest = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "org.example.lane_escape",
        "version": "2.0.0",
        "host_compat": ">=0.1.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": []
        },
        "artifacts": [{
            "target": "native",
            "abi": "c-abi-v1",
            "triple": cordis_loader::bundle_routing::current_host_triple(),
            "entry": native_rel,
            "artifact_digest": native_digest,
            "required_caps": ["cordis.abi.v1"]
        }]
    });
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&v2_manifest).unwrap(),
    )
    .unwrap();

    let err = controller
        .reload("org.example.lane_escape", None)
        .await
        .expect_err("hot-reload from wasm to unsandboxed native cdylib must be denied");
    assert!(
        matches!(
            err,
            HotReloadError::Permission(PermissionHostError::Compile(
                cordis_permissions::PermissionError::Denied { ref permission, .. }
            )) if permission == "sys:native-load"
        ),
        "expected sys:native-load denial on wasm->native hot-reload, got: {err:?}"
    );

    controller.shutdown_all().await.expect("shutdown_all");
}
