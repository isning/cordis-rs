//! Cross-boundary integration tests for T07:
//! - Identical unmodified Rust plugins compiled as static Fibers and `stabby`
//!   `cdylib` `.so` artifacts
//! - Zero-serialization borrowed `&str` / `&[u8]` and `#[cordis_data]` structs +
//!   `#[repr(C, u8)]` enums across static ↔ `.so` and `.so` ↔ `.so`
//! - Scoped Events (`Observer`, `Responder`, `Mapper`, `Around`) and
//!   `ServiceRealm` isolation across static and `cdylib` Fibers.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use cordis_core::{Context as CoreContext, FiberState};
use cordis_executor::{StabbyExecutor, install_native_bridge};
use cordis_plugin_sdk::prelude::*;
use serde_json::json;
use stabby_interop_contract::{
    ConsumerCfg, ConsumerReport, ProviderCfg, run_consumer, run_provider,
};

#[cordis_plugin(name = "interop.static.provider")]
async fn static_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    run_provider(ctx, cfg).await
}

#[cordis_plugin(name = "interop.static.consumer", inject = ["sdk.interop.calc"])]
async fn static_consumer(ctx: Context, cfg: ConsumerCfg) -> PluginResult {
    run_consumer(ctx, cfg).await
}

fn build_fixture(dir_name: &str, crate_stem: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir_name)
        .join("Cargo.toml");
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_TARGET_TMPDIR").map(PathBuf::from))
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures")
                .join(dir_name)
                .join("target")
        });
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_root)
        .status()
        .expect("failed to invoke cargo build for fixture");
    assert!(status.success(), "building fixture `{dir_name}` failed");

    let mut target_dir = target_root;
    if let Some(build_target) = std::env::var_os("CARGO_BUILD_TARGET")
        && !build_target.is_empty()
    {
        target_dir.push(build_target);
    }
    target_dir.push("debug");
    let lib_name = format!("{DLL_PREFIX}{crate_stem}{DLL_SUFFIX}");
    let path = target_dir.join(lib_name);
    assert!(path.exists(), "expected cdylib at {}", path.display());
    path
}

fn standard_test_authority(plugin_id: &str) -> std::sync::Arc<cordis_permissions::PluginAuthority> {
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
        ..Default::default()
    };
    let grant = cordis_permissions::PermissionGrant::compile(
        plugin_id,
        &cordis_permissions::PermissionEntitlements::default(),
        None,
        &policy,
        cordis_permissions::ContainerDirs {
            data_dir: std::path::PathBuf::new(),
            cache_dir: std::path::PathBuf::new(),
            tmp_dir: std::path::PathBuf::new(),
        },
    )
    .expect("compile standard test authority");
    std::sync::Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

fn provider_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-provider-fixture", "stabby_provider_fixture"))
        .clone()
}

fn consumer_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-consumer-fixture", "stabby_consumer_fixture"))
        .clone()
}

fn read_report(path: &Path) -> ConsumerReport {
    let raw = std::fs::read_to_string(path).expect("consumer report file must exist");
    serde_json::from_str(&raw).expect("valid ConsumerReport JSON")
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn static_and_stabby_cdylib_bidirectional_interop_services_and_events() {
    let provider_exec =
        Arc::new(StabbyExecutor::load(provider_so_path()).expect("load provider cdylib").with_authority(standard_test_authority("stabby.provider")));
    let consumer_exec =
        Arc::new(StabbyExecutor::load(consumer_so_path()).expect("load consumer cdylib").with_authority(standard_test_authority("stabby.consumer")));

    // --- Direction A: .so provider -> static consumer ---
    {
        let root = CoreContext::new();
        let _bridge = install_native_bridge(&root).expect("install native bridge");
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let log_path = temp_dir.path().join("dir_a_obs.log");
        let report_path = temp_dir.path().join("dir_a_report.json");

        let provider = root
            .spawn(
                provider_exec
                    .prepare_plugin(json!({
                        "tag": "so-v1",
                        "log_path": log_path.to_string_lossy(),
                        "global_events": false
                    }))
                    .expect("prepare .so provider"),
            )
            .await
            .expect("spawn .so provider");
        assert_eq!(provider.ready().await.unwrap(), FiberState::Active);

        let consumer = root
            .spawn(
                static_consumer
                    .prepare_plugin(ConsumerCfg {
                        report_path: report_path.to_string_lossy().into_owned(),
                        scoped_events: false,
                    })
                    .expect("prepare static consumer"),
            )
            .await
            .expect("spawn static consumer");
        assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

        let report = read_report(&report_path);
        assert_eq!(
            report,
            ConsumerReport {
                tag: "so-v1".to_owned(),
                borrowed_len: 604, // "cordis".len() * 100 + 4 bytes (zero-copy)
                sum: 7,
                scaled: 100,
                query_answer: Some("pong:so-v1:ping:42".to_owned()),
                pipeline_output: "around<so-v1>([map:so-v1]body)".to_owned(),
            }
        );
        assert_eq!(read_lines(&log_path), vec!["obs:so-v1:hello".to_owned()]);

        consumer.dispose().await.unwrap();
        provider.dispose().await.unwrap();
    }

    // --- Direction B: static provider -> .so consumer ---
    {
        let root = CoreContext::new();
        let _bridge = install_native_bridge(&root).expect("install native bridge");
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let log_path = temp_dir.path().join("dir_b_obs.log");
        let report_path = temp_dir.path().join("dir_b_report.json");

        let provider = root
            .spawn(
                static_provider
                    .prepare_plugin(ProviderCfg {
                        tag: "static-v1".to_owned(),
                        log_path: Some(log_path.to_string_lossy().into_owned()),
                        global_events: false,
                    })
                    .expect("prepare static provider"),
            )
            .await
            .expect("spawn static provider");
        assert_eq!(provider.ready().await.unwrap(), FiberState::Active);

        let consumer = root
            .spawn(
                consumer_exec
                    .prepare_plugin(json!({
                        "report_path": report_path.to_string_lossy(),
                        "scoped_events": false
                    }))
                    .expect("prepare .so consumer"),
            )
            .await
            .expect("spawn .so consumer");
        assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

        let report = read_report(&report_path);
        assert_eq!(
            report,
            ConsumerReport {
                tag: "static-v1".to_owned(),
                borrowed_len: 604,
                sum: 7,
                scaled: 100,
                query_answer: Some("pong:static-v1:ping:42".to_owned()),
                pipeline_output: "around<static-v1>([map:static-v1]body)".to_owned(),
            }
        );
        assert_eq!(
            read_lines(&log_path),
            vec!["obs:static-v1:hello".to_owned()]
        );

        consumer.dispose().await.unwrap();
        provider.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn stabby_cdylib_to_cdylib_interop_with_service_realm_and_scope_isolation() {
    let provider_exec =
        Arc::new(StabbyExecutor::load(provider_so_path()).expect("load provider cdylib").with_authority(standard_test_authority("stabby.provider")));
    let consumer_exec =
        Arc::new(StabbyExecutor::load(consumer_so_path()).expect("load consumer cdylib").with_authority(standard_test_authority("stabby.consumer")));

    let root = CoreContext::new();
    let _bridge = install_native_bridge(&root).expect("install native bridge");

    // Two isolated tenants sharing one Runtime, each with its own ServiceRealm
    // and descendant Scope.
    let tenant_a = root
        .with_isolated_service("sdk.interop.calc")
        .with_child_scope();
    let tenant_b = root
        .with_isolated_service("sdk.interop.calc")
        .with_child_scope();

    let temp_dir = tempfile::tempdir().expect("create temp dir");
    let log_a = temp_dir.path().join("tenant_a_obs.log");
    let log_b = temp_dir.path().join("tenant_b_obs.log");
    let report_a = temp_dir.path().join("tenant_a_report.json");
    let report_b = temp_dir.path().join("tenant_b_report.json");

    let prov_a = tenant_a
        .spawn(
            provider_exec
                .prepare_plugin(json!({
                    "tag": "tenant-a",
                    "log_path": log_a.to_string_lossy(),
                    "global_events": false
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    let prov_b = tenant_b
        .spawn(
            provider_exec
                .prepare_plugin(json!({
                    "tag": "tenant-b",
                    "log_path": log_b.to_string_lossy(),
                    "global_events": false
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_a.ready().await.unwrap(), FiberState::Active);
    assert_eq!(prov_b.ready().await.unwrap(), FiberState::Active);

    let cons_a = tenant_a
        .spawn(
            consumer_exec
                .prepare_plugin(json!({
                    "report_path": report_a.to_string_lossy(),
                    "scoped_events": true
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    let cons_b = tenant_b
        .spawn(
            consumer_exec
                .prepare_plugin(json!({
                    "report_path": report_b.to_string_lossy(),
                    "scoped_events": true
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cons_a.ready().await.unwrap(), FiberState::Active);
    assert_eq!(cons_b.ready().await.unwrap(), FiberState::Active);

    let rep_a = read_report(&report_a);
    let rep_b = read_report(&report_b);
    // Each tenant's .so consumer resolved ONLY its own isolated ServiceRealm's .so provider.
    assert_eq!(rep_a.tag, "tenant-a");
    assert_eq!(rep_a.borrowed_len, 604);
    assert_eq!(rep_a.sum, 7);
    assert_eq!(rep_a.scaled, 100);
    assert_eq!(rep_b.tag, "tenant-b");
    assert_eq!(rep_b.borrowed_len, 604);
    assert_eq!(rep_b.sum, 7);
    assert_eq!(rep_b.scaled, 100);

    // Sibling Fiber scopes are isolated under `Routing::Scoped`: neither consumer's
    // scoped query reached the sibling provider's non-global listener (`Miss`).
    assert_eq!(rep_a.query_answer, None);
    assert_eq!(rep_b.query_answer, None);
    assert!(read_lines(&log_a).is_empty());
    assert!(read_lines(&log_b).is_empty());

    // Registering a global listener on a .so provider makes it reachable under
    // `Routing::Scoped` across descendant scopes, matching static `ListenerOptions::global()`.
    let global_log = temp_dir.path().join("global_obs.log");
    let global_report = temp_dir.path().join("global_report.json");
    let tenant_c = root
        .with_isolated_service("sdk.interop.calc")
        .with_child_scope();
    let prov_c = tenant_c
        .spawn(
            provider_exec
                .prepare_plugin(json!({
                    "tag": "global-c",
                    "log_path": global_log.to_string_lossy(),
                    "global_events": true
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_c.ready().await.unwrap(), FiberState::Active);

    let cons_c = tenant_c
        .spawn(
            consumer_exec
                .prepare_plugin(json!({
                    "report_path": global_report.to_string_lossy(),
                    "scoped_events": true
                }))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cons_c.ready().await.unwrap(), FiberState::Active);

    let rep_c = read_report(&global_report);
    assert_eq!(rep_c.tag, "global-c");
    assert_eq!(
        rep_c.query_answer.as_deref(),
        Some("pong:global-c:ping:42")
    );
    assert_eq!(
        rep_c.pipeline_output,
        "around<global-c>([map:global-c]body)"
    );
    assert_eq!(read_lines(&global_log), vec!["obs:global-c:hello".to_owned()]);

    cons_c.dispose().await.unwrap();
    prov_c.dispose().await.unwrap();

    cons_a.dispose().await.unwrap();
    cons_b.dispose().await.unwrap();
    prov_a.dispose().await.unwrap();
    prov_b.dispose().await.unwrap();
}
