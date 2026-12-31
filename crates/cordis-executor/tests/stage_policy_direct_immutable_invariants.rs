//! Forward and invariant tests for `StagePolicy::DirectImmutable` and `StagedFileLease`:
//! - Loading a real compiled read-only `cdylib` with `StagePolicy::DirectImmutable`
//!   creates ZERO new `cordis-exec-stage-*` directories in `std::env::temp_dir()`.
//! - Writable files and symlinks are rejected with `io::ErrorKind::InvalidInput`.
//! - Multi-cloned `Arc<StagedFileLease>` removes its backing directory only when
//!   the final strong reference drops.
//! - Dropping the loaded `StabbyExecutor` NEVER deletes or modifies the original
//!   immutable library file on disk.

#![cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use std::collections::HashSet;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use serde_json::json;

use cordis_core::Context as CoreContext;
use cordis_executor::{
    NativeUnloadPolicy, StabbyExecutor, StabbyLoadError, StabbyLoadOptions, StagePolicy,
    stage_dynamic_library_bytes_lease,
};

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
        .args(["build", "--offline", "--locked", "--manifest-path"])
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

fn lifecycle_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-lifecycle-fixture", "stabby_lifecycle_fixture"))
        .clone()
}

fn list_stage_dirs_for_current_pid() -> HashSet<OsString> {
    let prefix = format!("cordis-exec-stage-{}-", std::process::id());
    let tmp = std::env::temp_dir();
    std::fs::read_dir(&tmp)
        .expect("read temp_dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().starts_with(&prefix))
        .collect()
}

struct LeaseCloneCleanupCase {
    name: &'static str,
    clone_count: usize,
    mark_retained: bool,
    expect_exists_after_final_drop: bool,
}

const LEASE_CLONE_CLEANUP_CASES: &[LeaseCloneCleanupCase] = &[
    LeaseCloneCleanupCase {
        name: "multi_cloned_transient_lease_cleans_up_only_on_final_drop",
        clone_count: 4,
        mark_retained: false,
        expect_exists_after_final_drop: false,
    },
    LeaseCloneCleanupCase {
        name: "multi_cloned_retained_lease_preserves_staged_file_after_final_drop",
        clone_count: 4,
        mark_retained: true,
        expect_exists_after_final_drop: true,
    },
];

#[test]
fn multi_clone_staged_file_lease_cleanup_table() {
    let _fd_guard = harness::FdLeakGuard::capture("multi_clone_staged_file_lease_cleanup_table");
    let mut failures = Vec::new();
    for case in LEASE_CLONE_CLEANUP_CASES {
        let lease = stage_dynamic_library_bytes_lease(b"fake-staged-binary", "probe")
            .expect("stage bytes lease");
        let staged_path = lease.path().to_path_buf();
        let stage_dir = lease.dir_to_remove().map(Path::to_path_buf);
        if case.mark_retained {
            lease.retain_on_drop();
        }
        let mut clones: Vec<_> = (0..case.clone_count).map(|_| Arc::clone(&lease)).collect();
        drop(lease);
        while clones.len() > 1 {
            clones.pop();
            if !staged_path.exists() {
                failures.push(format!(
                    "{}: staged file deleted prematurely while {} clones remained",
                    case.name,
                    clones.len()
                ));
                break;
            }
        }
        clones.clear();
        if staged_path.exists() != case.expect_exists_after_final_drop {
            failures.push(format!(
                "{}: expected exists={} after final drop, got {}",
                case.name,
                case.expect_exists_after_final_drop,
                staged_path.exists()
            ));
        }
        let _ = std::fs::remove_file(&staged_path);
        if let Some(dir) = stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

cordis_test!(
    timeout_ms = 60_000,
    async fn direct_immutable_loads_real_cdylib_without_staging_dir_and_preserves_original_on_drop()
    {
        let built_so = lifecycle_so_path();
        let dir = tempfile::tempdir().expect("tempdir");
        let immutable_so = dir
            .path()
            .join(format!("{DLL_PREFIX}immutable_fixture{DLL_SUFFIX}"));
        std::fs::copy(&built_so, &immutable_so).expect("copy cdylib to immutable path");
        let expected_bytes = std::fs::read(&immutable_so).expect("read original bytes");

        let before_dirs = list_stage_dirs_for_current_pid();

        // 1. Writable file must be rejected under DirectImmutable without creating staging dirs.
        let err = StabbyExecutor::load(
            &immutable_so,
            StabbyLoadOptions::new().with_stage_policy(StagePolicy::DirectImmutable),
        )
        .err()
        .expect("writable cdylib must be rejected under DirectImmutable");
        match err {
            StabbyLoadError::Io(io_err) => assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput),
            other => panic!("expected InvalidInput Io error for writable file, got {other:?}"),
        }
        assert_eq!(
            list_stage_dirs_for_current_pid(),
            before_dirs,
            "rejected DirectImmutable load must create 0 staging directories"
        );

        // 2. Mark the cdylib read-only (0o555 on Unix so it remains readable + executable).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&immutable_so, std::fs::Permissions::from_mode(0o555))
                .expect("chmod 0555");
        }
        #[cfg(not(unix))]
        {
            let mut perms = std::fs::metadata(&immutable_so)
                .expect("meta")
                .permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&immutable_so, perms).expect("set readonly");
        }

        // 3. Symlink to a read-only cdylib must still be rejected on Unix.
        #[cfg(unix)]
        {
            let symlink_so = dir
                .path()
                .join(format!("{DLL_PREFIX}immutable_symlink{DLL_SUFFIX}"));
            std::os::unix::fs::symlink(&immutable_so, &symlink_so).expect("create symlink");
            let sym_err = StabbyExecutor::load(
                &symlink_so,
                StabbyLoadOptions::new().with_stage_policy(StagePolicy::DirectImmutable),
            )
            .err()
            .expect("symlink must be rejected under DirectImmutable");
            match sym_err {
                StabbyLoadError::Io(io_err) => {
                    assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput)
                }
                other => panic!("expected InvalidInput Io error for symlink, got {other:?}"),
            }
        }

        // 4. Load the real read-only cdylib with DirectImmutable and verify 0 new staging dirs.
        {
            let executor = StabbyExecutor::load(
                &immutable_so,
                StabbyLoadOptions::new()
                    .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
                    .with_stage_policy(StagePolicy::DirectImmutable),
            )
            .expect("DirectImmutable load of read-only cdylib must succeed");

            let during_dirs = list_stage_dirs_for_current_pid();
            let new_dirs: Vec<_> = during_dirs.difference(&before_dirs).collect();
            assert!(
                new_dirs.is_empty(),
                "DirectImmutable must create 0 cordis-exec-stage-* dirs, found: {new_dirs:?}"
            );

            // Execute the plugin lifecycle in a real cordis-core Context to prove the mapping works.
            let executor = Arc::new(executor);
            assert_eq!(executor.plugin_name(), "fixture.stabby.lifecycle");
            let log_path = dir.path().join("direct_immutable.log");
            let prepared = executor
                .prepare_plugin(json!({
                    "label": "direct-immutable",
                    "log_path": log_path.to_string_lossy(),
                }))
                .expect("prepare stabby plugin");
            let ctx = CoreContext::new();
            let handle = ctx.spawn(prepared).await.expect("spawn plugin");
            handle.dispose().await.expect("dispose plugin");
            drop(executor);
        }

        // 5. After executor + library drop, the original immutable file must remain intact.
        assert!(
            immutable_so.exists(),
            "original immutable cdylib must NEVER be deleted after library drop"
        );
        assert_eq!(
            std::fs::read(&immutable_so).expect("read original after drop"),
            expected_bytes
        );

        let after_dirs = list_stage_dirs_for_current_pid();
        let leaked_dirs: Vec<_> = after_dirs.difference(&before_dirs).collect();
        assert!(
            leaked_dirs.is_empty(),
            "DirectImmutable must leave 0 new staging dirs after drop, found: {leaked_dirs:?}"
        );
    }
);
