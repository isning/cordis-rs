//! Four-section specification tests for `cordis perms` atomic lockfile persistence and no-follow confinement.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;

// === 1. Runner & Rig ===

fn cordis_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cordis")
}

fn assert_table_clean(table_name: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{table_name} failed ({} case(s)):\n  - {}",
        failures.len(),
        failures.join("\n  - ")
    );
}

fn write_sample_plugin_manifest(dir: &Path, plugin_id: &str) -> PathBuf {
    fs::create_dir_all(dir).expect("create plugin parent dir");
    let out = Command::new(cordis_bin())
        .args(["new", "--template", "rust", "--out"])
        .arg(dir)
        .arg(plugin_id)
        .output()
        .expect("scaffold plugin via cordis new");
    assert!(
        out.status.success(),
        "cordis new failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir.join(plugin_id).join("cordis.plugin.json")
}

// === 2. Positive & Single-Field Perturbation Table ===

struct PermsPersistCase {
    name: &'static str,
    plugin_id: &'static str,
    lockfile_rel: &'static str,
}

const PERMS_PERSIST_CASES: &[PermsPersistCase] = &[
    PermsPersistCase {
        name: "flat_lockfile_approve_check_and_diff",
        plugin_id: "org.example.alpha",
        lockfile_rel: "cordis.permissions.lock.json",
    },
    PermsPersistCase {
        name: "nested_parent_dir_creation_and_0600_lockfile",
        plugin_id: "org.example.nested",
        lockfile_rel: "state/locks/nested/cordis.permissions.lock.json",
    },
];

fn run_persist_case(case: &PermsPersistCase) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let manifest_path = write_sample_plugin_manifest(&tmp.path().join("plugin"), case.plugin_id);
    let lockfile_path = tmp.path().join(case.lockfile_rel);

    let pre_check = Command::new(cordis_bin())
        .args(["perms", "check", "--lockfile"])
        .arg(&lockfile_path)
        .arg(&manifest_path)
        .output()
        .map_err(|e| e.to_string())?;
    if pre_check.status.code() != Some(2) {
        return Err(format!(
            "unapproved check must return exit code 2, got {:?}",
            pre_check.status.code()
        ));
    }

    let approve = Command::new(cordis_bin())
        .args(["perms", "approve", "--yes", "--lockfile"])
        .arg(&lockfile_path)
        .arg(&manifest_path)
        .output()
        .map_err(|e| e.to_string())?;
    if !approve.status.success() {
        return Err(format!(
            "perms approve failed: {}",
            String::from_utf8_lossy(&approve.stderr)
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::symlink_metadata(&lockfile_path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        if mode != 0o600 {
            return Err(format!("expected 0o600 lockfile mode, got {mode:#o}"));
        }
    }

    let post_check = Command::new(cordis_bin())
        .args(["perms", "check", "--lockfile"])
        .arg(&lockfile_path)
        .arg(&manifest_path)
        .output()
        .map_err(|e| e.to_string())?;
    if !post_check.status.success() {
        return Err(format!(
            "approved check failed: {}",
            String::from_utf8_lossy(&post_check.stderr)
        ));
    }

    let diff = Command::new(cordis_bin())
        .args(["perms", "diff"])
        .arg(&lockfile_path)
        .arg(&manifest_path)
        .output()
        .map_err(|e| e.to_string())?;
    if !diff.status.success() {
        return Err(format!(
            "approved diff failed: {}",
            String::from_utf8_lossy(&diff.stderr)
        ));
    }
    Ok(())
}

#[test]
fn positive_lockfile_persistence_table_holds() {
    let mut failures = Vec::new();
    for case in PERMS_PERSIST_CASES {
        if let Err(detail) = run_persist_case(case) {
            failures.push(format!("[{}] {detail}", case.name));
        }
    }
    assert_table_clean("positive_lockfile_persistence_table", failures);
}

// === 3. Boundary & Fail-Closed Table ===

#[derive(Clone, Copy)]
enum LockfileFaultKind {
    DirectoryTarget,
    #[cfg(unix)]
    SymlinkLeaf,
    #[cfg(unix)]
    SymlinkParentDir,
}

struct PermsFailClosedCase {
    name: &'static str,
    fault: LockfileFaultKind,
    expected_substr: &'static str,
}

const PERMS_FAIL_CLOSED_CASES: &[PermsFailClosedCase] = &[
    PermsFailClosedCase {
        name: "lockfile_target_is_existing_directory",
        fault: LockfileFaultKind::DirectoryTarget,
        expected_substr: "lockfile",
    },
    #[cfg(unix)]
    PermsFailClosedCase {
        name: "lockfile_target_is_symlink_leaf",
        fault: LockfileFaultKind::SymlinkLeaf,
        expected_substr: "lockfile",
    },
    #[cfg(unix)]
    PermsFailClosedCase {
        name: "lockfile_parent_is_symlink_dir",
        fault: LockfileFaultKind::SymlinkParentDir,
        expected_substr: "parent directory",
    },
];

fn run_fail_closed_case(case: &PermsFailClosedCase) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let manifest_path =
        write_sample_plugin_manifest(&tmp.path().join("plugin"), "org.example.failclosed");
    let outside = tmp.path().join("outside_victim.json");
    fs::write(&outside, b"DO_NOT_TOUCH").map_err(|e| e.to_string())?;

    let lockfile_path = match case.fault {
        LockfileFaultKind::DirectoryTarget => {
            let p = tmp.path().join("dir_as_lockfile.json");
            fs::create_dir_all(&p).map_err(|e| e.to_string())?;
            p
        }
        #[cfg(unix)]
        LockfileFaultKind::SymlinkLeaf => {
            let p = tmp.path().join("symlink_lock.json");
            std::os::unix::fs::symlink(&outside, &p).map_err(|e| e.to_string())?;
            p
        }
        #[cfg(unix)]
        LockfileFaultKind::SymlinkParentDir => {
            let outside_dir = tmp.path().join("outside_dir");
            fs::create_dir_all(&outside_dir).map_err(|e| e.to_string())?;
            let link_dir = tmp.path().join("linked_parent");
            std::os::unix::fs::symlink(&outside_dir, &link_dir).map_err(|e| e.to_string())?;
            link_dir.join("cordis.permissions.lock.json")
        }
    };

    let approve = Command::new(cordis_bin())
        .args(["perms", "approve", "--yes", "--lockfile"])
        .arg(&lockfile_path)
        .arg(&manifest_path)
        .output()
        .map_err(|e| e.to_string())?;
    if approve.status.success() {
        return Err("expected perms approve to fail closed".to_owned());
    }
    let stderr = String::from_utf8_lossy(&approve.stderr);
    if !stderr.contains(case.expected_substr) {
        return Err(format!(
            "expected stderr containing {:?}, got {:?}",
            case.expected_substr, stderr
        ));
    }
    if fs::read(&outside).map_err(|e| e.to_string())? != b"DO_NOT_TOUCH" {
        return Err("outside victim file was mutated through symlink!".to_owned());
    }
    Ok(())
}

#[test]
fn boundary_and_fail_closed_lockfile_table_holds() {
    let mut failures = Vec::new();
    for case in PERMS_FAIL_CLOSED_CASES {
        if let Err(detail) = run_fail_closed_case(case) {
            failures.push(format!("[{}] {detail}", case.name));
        }
    }
    assert_table_clean("boundary_and_fail_closed_lockfile_table", failures);
}

// === 4. Concurrency Probe ===

#[test]
fn concurrent_perms_check_against_atomic_approve_never_reads_torn_lockfile() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest_path = Arc::new(write_sample_plugin_manifest(
        &tmp.path().join("plugin"),
        "org.example.concurrent",
    ));
    let lockfile_path = Arc::new(tmp.path().join("cordis.permissions.lock.json"));

    let init = Command::new(cordis_bin())
        .args(["perms", "approve", "--yes", "--lockfile"])
        .arg(&*lockfile_path)
        .arg(&*manifest_path)
        .output()
        .expect("initial approve");
    assert!(init.status.success());

    let writer = {
        let m = Arc::clone(&manifest_path);
        let l = Arc::clone(&lockfile_path);
        thread::spawn(move || {
            for _ in 0..6 {
                let out = Command::new(cordis_bin())
                    .args(["perms", "approve", "--yes", "--lockfile"])
                    .arg(&*l)
                    .arg(&*m)
                    .output()
                    .expect("approve");
                assert!(out.status.success());
            }
        })
    };

    for _ in 0..6 {
        let out = Command::new(cordis_bin())
            .args(["perms", "check", "--lockfile"])
            .arg(&*lockfile_path)
            .arg(&*manifest_path)
            .output()
            .expect("check");
        assert!(
            out.status.success(),
            "concurrent check observed torn lockfile: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    writer.join().expect("writer join");
}
