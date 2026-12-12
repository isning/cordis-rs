//! Integration tests for `StabbyExecutor`: real `cdylib` compilation and
//! loading, `StabbyLibrary` ABI canary validation, host-driven async lifecycle
//! (`apply`, `spawn_task`, `restart`, `dispose`), and FFI panic containment.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cordis_core::{Context as CoreContext, FiberState};
use cordis_executor::{StabbyExecutor, StabbyLoadError};
use serde_json::json;

fn fixture_so_path() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            if let Some(override_path) = std::env::var_os("CORDIS_TEST_STABBY_LIFECYCLE_SO") {
                let path = PathBuf::from(override_path);
                assert!(
                    path.exists(),
                    "CORDIS_TEST_STABBY_LIFECYCLE_SO does not exist: {}",
                    path.display()
                );
                return path;
            }
            let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/stabby-lifecycle-fixture/Cargo.toml");
            let status = Command::new("cargo")
                .args(["build", "--manifest-path"])
                .arg(&manifest)
                .status()
                .expect("failed to invoke cargo build for stabby fixture");
            assert!(status.success(), "building stabby fixture cdylib failed");

            let target_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/stabby-lifecycle-fixture/target/debug");
            let lib_name = format!("{DLL_PREFIX}stabby_lifecycle_fixture{DLL_SUFFIX}");
            let path = target_dir.join(lib_name);
            assert!(path.exists(), "expected cdylib at {}", path.display());
            path
        })
        .clone()
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn stabby_cdylib_lifecycle_host_driven_async_restart_and_dispose() {
    let so_path = fixture_so_path();
    let executor = Arc::new(StabbyExecutor::load(&so_path).expect("load verified stabby cdylib"));
    assert_eq!(executor.plugin_name(), "fixture.stabby.lifecycle");

    let temp_dir = tempfile::tempdir().expect("create temp dir");
    let log_path = temp_dir.path().join("stabby_lifecycle.log");

    // Pre-admission config validation rejects empty label synchronously.
    let invalid = executor.prepare_plugin(json!({
        "label": "   ",
        "log_path": log_path.to_string_lossy(),
    }));
    assert!(matches!(invalid, Err(StabbyLoadError::PluginFailed { .. })));

    let prepared = executor
        .prepare_plugin(json!({
            "label": "gen1",
            "log_path": log_path.to_string_lossy(),
        }))
        .expect("valid config prepares cleanly");

    let root = CoreContext::new();
    let handle = root.spawn(prepared).await.expect("spawn stabby fiber");
    assert_eq!(handle.state(), FiberState::Active);

    // Wait for the host-driven background task spawned from the cdylib
    // to record `task_start:gen1` without blocking the Tokio worker thread.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if read_lines(&log_path).iter().any(|l| l == "task_start:gen1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let lines = read_lines(&log_path);
    assert!(lines.contains(&"apply:gen1".to_owned()), "lines={lines:?}");
    assert!(
        lines.contains(&"task_start:gen1".to_owned()),
        "lines={lines:?}"
    );

    // Restart drains generation 1 (cancelling task + running effect) and starts generation 2.
    handle.restart().await.expect("restart stabby fiber");
    assert_eq!(handle.state(), FiberState::Active);

    let after_restart = read_lines(&log_path);
    assert!(
        after_restart.contains(&"task_drop:gen1".to_owned()),
        "restart should cancel & drop host-driven task: {after_restart:?}"
    );
    assert!(
        after_restart.contains(&"effect:gen1".to_owned()),
        "restart should run generation cleanup effect: {after_restart:?}"
    );

    // Dispose drains the active generation cleanly.
    handle.dispose().await.expect("dispose stabby fiber");
    assert_eq!(handle.state(), FiberState::Disposed);

    let after_dispose = read_lines(&log_path);
    assert_eq!(
        after_dispose
            .iter()
            .filter(|l| l.as_str() == "effect:gen1")
            .count(),
        2,
        "both generations must run effect_sync on teardown: {after_dispose:?}"
    );
    assert_eq!(
        after_dispose
            .iter()
            .filter(|l| l.as_str() == "task_drop:gen1")
            .count(),
        2,
        "both generations must cancel & drop host-driven tasks: {after_dispose:?}"
    );

}

#[tokio::test]
async fn stabby_cdylib_panic_is_contained_without_aborting_host() {
    let so_path = fixture_so_path();
    let executor = Arc::new(StabbyExecutor::load(&so_path).expect("load verified stabby cdylib"));
    let temp_dir = tempfile::tempdir().expect("create temp dir");
    let log_path = temp_dir.path().join("stabby_panic.log");

    let prepared = executor
        .prepare_plugin(json!({
            "label": "boom",
            "log_path": log_path.to_string_lossy(),
            "mode": "panic",
        }))
        .expect("prepare succeeds before apply panics");

    let root = CoreContext::new();
    let err = root
        .spawn(prepared)
        .await
        .expect_err("panic in cdylib apply must return structured spawn error");
    let msg = err.to_string();
    assert!(
        msg.contains("intentional cdylib panic for boom"),
        "expected panic diagnostic in error, got: {msg}"
    );

}

#[test]
fn stabby_rejects_corrupted_and_non_canaried_shared_libraries() {
    let temp_dir = tempfile::tempdir().expect("create temp dir");

    // 1. Corrupted / non-ELF file is rejected with LibraryLoad.
    let garbage = temp_dir.path().join(format!("{DLL_PREFIX}corrupted{DLL_SUFFIX}"));
    std::fs::write(&garbage, b"not a valid shared object").unwrap();
    let err = StabbyExecutor::load(&garbage)
        .err()
        .expect("corrupted file must fail");
    assert!(
        matches!(err, StabbyLoadError::LibraryLoad { .. }),
        "expected LibraryLoad, got {err:?}"
    );

    // 2. Real C shared library exporting the symbol name WITHOUT stabby layout
    //    canaries is rejected with AbiCanaryMismatch instead of UB.
    let c_src = temp_dir.path().join("no_canary.c");
    let c_so = temp_dir.path().join(format!("{DLL_PREFIX}no_canary{DLL_SUFFIX}"));
    std::fs::write(
        &c_src,
        "void cordis_stabby_plugin_entry_v1(void) {}\n",
    )
    .unwrap();
    let status = Command::new("cc")
        .args(["-shared", "-fPIC"])
        .arg(&c_src)
        .arg("-o")
        .arg(&c_so)
        .status()
        .expect("cc must be available to compile non-canaried shared object");
    assert!(status.success(), "cc failed to build non-canaried shared library");

    let err = StabbyExecutor::load(&c_so)
        .err()
        .expect("non-canaried shared library must be rejected");
    assert!(
        matches!(err, StabbyLoadError::AbiCanaryMismatch { .. }),
        "expected AbiCanaryMismatch, got {err:?}"
    );
}
