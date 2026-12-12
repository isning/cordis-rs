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
int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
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
    let out = Command::new("cc")
        .args(["-shared", "-fPIC", "-O2", "-o"])
        .arg(&lib_path)
        .arg(&src_path)
        .output()
        .expect("cc");
    assert!(
        out.status.success(),
        "cc failed: {}",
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
