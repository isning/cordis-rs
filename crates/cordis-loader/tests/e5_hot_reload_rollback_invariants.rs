//! Forward / invariant tests for Phase 3 E5 in `cordis-loader`:
//! - Rollback-safe `Arc<StagedFileLease>`: failed pre-commit reload keeps the
//!   active plugin intact and removes the failed staged file cleanly.
//! - Post-drain spawn failure rolls back cleanly without `ENOENT` because
//!   `HotReloadController` keeps `old_staged_lease` alive across `dispose` +
//!   `spawn`, while removing the failed new staged file.
//! - Successful reload cleans retired staged files under `UnloadOnDrop` /
//!   non-retained artifacts, and retains retired backing files under
//!   `RetainMapping` (including standalone `cdylib`s gated by missing
//!   `ABI_FLAG_SAFE_UNLOAD`).

#![cfg(feature = "polyglot-routing")]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use cordis_core::{Context, FiberState};
use cordis_executor::{CAbiUnloadPolicy, StabbyUnloadPolicy};
use cordis_loader::hot_reload::{HotReloadController, HotReloadError, HotReloadPolicy};
use cordis_loader::routing::ArtifactKind;
use serde_json::json;

fn stabby_lifecycle_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../cordis-executor/fixtures/stabby-lifecycle-fixture/Cargo.toml");
        let target_root = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .or_else(|| option_env!("CARGO_TARGET_TMPDIR").map(PathBuf::from))
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../cordis-executor/fixtures/stabby-lifecycle-fixture/target")
            });
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .args(["build", "--offline", "--manifest-path"])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(&target_root)
            .status()
            .expect("invoke cargo build for stabby lifecycle fixture");
        assert!(status.success(), "building stabby lifecycle fixture failed");

        let mut target_dir = target_root;
        if let Some(build_target) = std::env::var_os("CARGO_BUILD_TARGET")
            && !build_target.is_empty()
        {
            target_dir.push(build_target);
        }
        target_dir.push("debug");
        let path = target_dir.join(format!("{DLL_PREFIX}stabby_lifecycle_fixture{DLL_SUFFIX}"));
        assert!(path.exists(), "expected cdylib at {}", path.display());
        path
    })
    .clone()
}

fn write_core_wasm(dest: &Path, version: i32, fail_apply: bool) {
    let entry_body = if fail_apply {
        "(i32.const -1)"
    } else {
        "(i32.const 0)"
    };
    let wat = format!(
        r#"(module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32) {entry_body})
            (func (export "cordis_plugin_version") (result i32) (i32.const {version}))
        )"#
    );
    let wasm = wat::parse_str(&wat).expect("compile core wasm wat");
    std::fs::write(dest, wasm).expect("write core wasm");
}

fn staging_entries(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .expect("read staging dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_pre_commit_reload_cleans_staged_file_and_preserves_active_generation() {
    let base = tempfile::tempdir().expect("tempdir");
    let staging = base.path().join("staging");
    let log_path = base.path().join("lifecycle.log");
    let so_path = base.path().join(format!("{DLL_PREFIX}e5_live{DLL_SUFFIX}"));
    std::fs::copy(stabby_lifecycle_so_path(), &so_path).expect("copy fixture");

    let root = Context::new();
    let controller = HotReloadController::new(
        root,
        &staging,
        HotReloadPolicy {
            stabby_unload_policy: StabbyUnloadPolicy::UnloadOnDrop,
            c_abi_unload_policy: CAbiUnloadPolicy::RetainMapping,
            drain_timeout: Duration::from_secs(2),
        },
    )
    .expect("create HotReloadController");

    let r1 = controller
        .mount(
            "e5.stabby",
            &so_path,
            json!({ "label": "gen1", "log_path": log_path.to_string_lossy() }),
            vec![],
        )
        .await
        .expect("mount gen1");
    assert_eq!(r1.artifact_kind, ArtifactKind::StabbyCdylib);
    assert_eq!(r1.fiber_handle.state(), FiberState::Active);
    assert_eq!(staging_entries(&staging).len(), 1);

    // Overwrite source with corrupt bytes -> reload fails during prepare BEFORE commit.
    std::fs::write(&so_path, b"corrupt-non-elf-payload").expect("corrupt source");
    let err = controller
        .reload("e5.stabby", None)
        .await
        .expect_err("corrupt reload must fail");
    assert!(matches!(err, HotReloadError::Routing(_)));

    // Active generation stays untouched and the failed staged temp file was cleaned up!
    assert_eq!(r1.fiber_handle.state(), FiberState::Active);
    let (gen_num, active_staged, _, _) = controller
        .current_generation("e5.stabby")
        .expect("gen1 still mounted");
    assert_eq!(gen_num, 1);
    assert_eq!(active_staged, r1.staged_path);
    assert_eq!(
        staging_entries(&staging),
        vec![r1.staged_path.clone()],
        "failed pre-commit staged file must be removed cleanly"
    );

    // Restore valid binary and reload -> succeeds; because standalone cdylib lacks
    // ABI_FLAG_SAFE_UNLOAD, `StabbyLoadedLibrary` enforces RetainMapping and retains
    // gen1's backing staged file so the OS mapping never loses its file.
    std::fs::copy(stabby_lifecycle_so_path(), &so_path).expect("restore fixture");
    let r2 = controller
        .reload(
            "e5.stabby",
            Some(json!({ "label": "gen2", "log_path": log_path.to_string_lossy() })),
        )
        .await
        .expect("reload gen2");
    assert_eq!(r2.new_generation, 3); // gen2 was the failed staging attempt
    assert_eq!(r1.fiber_handle.state(), FiberState::Disposed);
    assert_eq!(r2.fiber_handle.state(), FiberState::Active);
    assert!(
        r1.staged_path.exists(),
        "standalone cdylib without ABI_FLAG_SAFE_UNLOAD must retain its backing file under RetainMapping"
    );

    controller.shutdown_all().await.expect("shutdown_all");
    assert!(
        r2.staged_path.exists(),
        "RetainMapping backing file must remain after shutdown_all"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_drain_spawn_failure_rolls_back_via_lease_and_successful_reload_cleans_retired_file() {
    let base = tempfile::tempdir().expect("tempdir");
    let staging = base.path().join("staging");
    let wasm_path = base.path().join("plugin.wasm");
    write_core_wasm(&wasm_path, 1, false);

    let root = Context::new();
    let controller = HotReloadController::new(root, &staging, HotReloadPolicy::default())
        .expect("create HotReloadController");

    // Mount v1
    let r1 = controller
        .mount("e5.wasm", &wasm_path, serde_json::Value::Null, vec![])
        .await
        .expect("mount v1");
    assert_eq!(r1.new_generation, 1);
    assert!(r1.staged_path.exists());

    // Overwrite with v2 that passes prepare but FAILS apply (post-drain spawn failure).
    write_core_wasm(&wasm_path, 2, true);
    let err = controller
        .reload("e5.wasm", None)
        .await
        .expect_err("failing apply must fail reload");
    assert!(matches!(err, HotReloadError::SpawnFailed { .. }));

    // Rollback kept gen 1's staged file alive via `Arc<StagedFileLease>` (zero ENOENT),
    // restored gen 1, and cleaned up the failed gen 2 staged file.
    let (gen_num, active_path, _, _) = controller
        .current_generation("e5.wasm")
        .expect("rolled back to gen 1");
    assert_eq!(gen_num, 1);
    assert_eq!(active_path, r1.staged_path);
    assert_eq!(
        staging_entries(&staging),
        vec![r1.staged_path.clone()],
        "failed post-drain staged file must be cleaned while rolled-back lease stays intact"
    );

    // Overwrite with healthy v3 -> commit succeeds and retired gen 1 staged file is deleted!
    write_core_wasm(&wasm_path, 3, false);
    let r3 = controller
        .reload("e5.wasm", None)
        .await
        .expect("reload v3");
    assert_eq!(r3.previous_generation, Some(1));
    assert!(
        !r1.staged_path.exists(),
        "retired staged file must be deleted on successful commit when not retained"
    );
    assert_eq!(staging_entries(&staging), vec![r3.staged_path.clone()]);

    controller.shutdown_all().await.expect("shutdown_all");
    assert!(
        !r3.staged_path.exists(),
        "final staged file must be cleaned on shutdown_all"
    );
}
