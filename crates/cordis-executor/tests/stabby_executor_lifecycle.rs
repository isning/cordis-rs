//! Integration tests for `StabbyExecutor`: real `cdylib` compilation and
//! loading, Stabby v4 ABI canary validation, `SAFE_UNLOAD × NativeUnloadPolicy`
//! matrix, host-driven async lifecycle (`apply`, `spawn_task`, `restart`,
//! `dispose`), and FFI panic containment.

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cordis_core::{Context as CoreContext, FiberState};
use cordis_executor::{NativeUnloadPolicy, StabbyExecutor, StabbyLoadError, StabbyLoadOptions};
use cordis_plugin_abi::stabby_v1::ABI_FLAG_SAFE_UNLOAD;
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
            let target_root = std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .or_else(|| option_env!("CARGO_TARGET_TMPDIR").map(PathBuf::from))
                .unwrap_or_else(|| {
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("fixtures/stabby-lifecycle-fixture/target")
                });
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let status = Command::new(cargo)
                .args(["build", "--offline", "--locked", "--manifest-path"])
                .arg(&manifest)
                .arg("--target-dir")
                .arg(&target_root)
                .status()
                .expect("failed to invoke cargo build for stabby fixture");
            assert!(status.success(), "building stabby fixture cdylib failed");

            let mut target_dir = target_root;
            if let Some(build_target) = std::env::var_os("CARGO_BUILD_TARGET")
                && !build_target.is_empty()
            {
                target_dir.push(build_target);
            }
            target_dir.push("debug");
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

struct SafeUnloadPolicyMatrixCase {
    name: &'static str,
    requested: NativeUnloadPolicy,
    descriptor_flags: u32,
    expected_effective: NativeUnloadPolicy,
}

const SAFE_UNLOAD_POLICY_MATRIX_CASES: &[SafeUnloadPolicyMatrixCase] = &[
    SafeUnloadPolicyMatrixCase {
        name: "unload_on_drop_without_safe_unload_flag_downgrades_to_retain_mapping",
        requested: NativeUnloadPolicy::UnloadOnDrop,
        descriptor_flags: 0,
        expected_effective: NativeUnloadPolicy::RetainMapping,
    },
    SafeUnloadPolicyMatrixCase {
        name: "unload_on_drop_with_safe_unload_flag_honors_unload_on_drop",
        requested: NativeUnloadPolicy::UnloadOnDrop,
        descriptor_flags: ABI_FLAG_SAFE_UNLOAD,
        expected_effective: NativeUnloadPolicy::UnloadOnDrop,
    },
    SafeUnloadPolicyMatrixCase {
        name: "retain_mapping_without_safe_unload_flag_stays_retain_mapping",
        requested: NativeUnloadPolicy::RetainMapping,
        descriptor_flags: 0,
        expected_effective: NativeUnloadPolicy::RetainMapping,
    },
    SafeUnloadPolicyMatrixCase {
        name: "retain_mapping_with_safe_unload_flag_stays_retain_mapping",
        requested: NativeUnloadPolicy::RetainMapping,
        descriptor_flags: ABI_FLAG_SAFE_UNLOAD,
        expected_effective: NativeUnloadPolicy::RetainMapping,
    },
];

#[test]
fn safe_unload_flag_and_native_unload_policy_matrix_table() {
    let mut failures = Vec::new();
    for case in SAFE_UNLOAD_POLICY_MATRIX_CASES {
        let actual = case.requested.effective_for_flags(case.descriptor_flags);
        if actual != case.expected_effective {
            failures.push(format!(
                "{}: expected {:?}, got {:?}",
                case.name, case.expected_effective, actual
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

cordis_test!(
    timeout_ms = 180_000,
    async fn stabby_cdylib_lifecycle_host_driven_async_restart_and_dispose() {
        let so_path = fixture_so_path();
        let executor = Arc::new(
            StabbyExecutor::load(&so_path, StabbyLoadOptions::new())
                .expect("load verified stabby cdylib"),
        );
        assert_eq!(executor.plugin_name(), "fixture.stabby.lifecycle");

        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let log_path = temp_dir.path().join("stabby_lifecycle.log");

        // Config validation rejects empty label during activation (`prepare` runs inside `apply`).
        let invalid_prepared = executor
            .prepare_plugin(json!({
                "label": "   ",
                "log_path": log_path.to_string_lossy(),
            }))
            .expect("prepare_plugin serializes config");
        let invalid_root = CoreContext::new();
        let invalid_spawn = invalid_root.spawn(invalid_prepared).await;
        assert!(
            invalid_spawn.is_err(),
            "empty label must fail activation: {invalid_spawn:?}"
        );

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

        // Wait for generation 2's host-driven task to start before disposing.
        let gen2_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < gen2_deadline {
            if read_lines(&log_path)
                .iter()
                .filter(|l| l.as_str() == "task_start:gen1")
                .count()
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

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
);

cordis_test!(
    timeout_ms = 180_000,
    async fn stabby_cdylib_panic_is_contained_without_aborting_host() {
        let so_path = fixture_so_path();
        let executor = Arc::new(
            StabbyExecutor::load(&so_path, StabbyLoadOptions::new())
                .expect("load verified stabby cdylib"),
        );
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
);

#[test]
fn stabby_rejects_corrupted_and_non_canaried_shared_libraries() {
    let _fd_guard =
        harness::FdLeakGuard::capture("stabby_rejects_corrupted_and_non_canaried_shared_libraries");
    let temp_dir = tempfile::tempdir().expect("create temp dir");

    // 1. Corrupted / non-ELF file is rejected with LibraryLoad.
    let garbage = temp_dir
        .path()
        .join(format!("{DLL_PREFIX}corrupted{DLL_SUFFIX}"));
    std::fs::write(&garbage, b"not a valid shared object").unwrap();
    let err = StabbyExecutor::load(&garbage, StabbyLoadOptions::new())
        .err()
        .expect("corrupted file must fail");
    assert!(
        matches!(err, StabbyLoadError::LibraryLoad { .. }),
        "expected LibraryLoad, got {err:?}"
    );

    // 2. Real C shared library exporting `cordis_stabby_plugin_entry` WITHOUT
    //    `cordis_stabby_plugin_entry_type_report` layout metadata is rejected
    //    with AbiCanaryMismatch instead of UB.
    let c_src = temp_dir.path().join("no_canary.c");
    let c_so = temp_dir
        .path()
        .join(format!("{DLL_PREFIX}no_canary{DLL_SUFFIX}"));
    std::fs::write(
        &c_src,
        "#ifdef _WIN32\n#define CORDIS_TEST_EXPORT __declspec(dllexport)\n#else\n#define CORDIS_TEST_EXPORT\n#endif\nCORDIS_TEST_EXPORT void cordis_stabby_plugin_entry(void) {}\n",
    )
    .unwrap();
    let cc_env = std::env::var_os("CC");
    let is_msvc = match &cc_env {
        None => cfg!(target_env = "msvc"),
        Some(cc) => Path::new(cc)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("cl")
                    || name.eq_ignore_ascii_case("cl.exe")
                    || name.eq_ignore_ascii_case("clang-cl")
                    || name.eq_ignore_ascii_case("clang-cl.exe")
            }),
    };
    let cc = cc_env.unwrap_or_else(|| {
        if is_msvc {
            "cl.exe".into()
        } else {
            "cc".into()
        }
    });
    let mut cmd = Command::new(cc);
    cmd.current_dir(temp_dir.path());
    if is_msvc {
        let c_obj = temp_dir.path().join("no_canary.obj");
        cmd.args([
            "/nologo",
            "/LD",
            "/O2",
            &format!("/Fo:{}", c_obj.display()),
            &format!("/Fe:{}", c_so.display()),
        ])
        .arg(&c_src);
    } else {
        cmd.arg("-shared");
        if !cfg!(windows) {
            cmd.arg("-fPIC");
        }
        cmd.arg(&c_src).arg("-o").arg(&c_so);
    }
    let output = cmd
        .output()
        .expect("cc must be available to compile non-canaried shared object");
    assert!(
        output.status.success(),
        "cc failed to build non-canaried shared library:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let err = StabbyExecutor::load(&c_so, StabbyLoadOptions::new())
        .err()
        .expect("non-canaried shared library must be rejected");
    assert!(
        matches!(err, StabbyLoadError::AbiCanaryMismatch { .. }),
        "expected AbiCanaryMismatch, got {err:?}"
    );
}
