use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Resolves the canonical prebuilt shared-library fixture path for `stem`.
///
/// When `CORDIS_FIXTURE_DIR` (or `target/test-fixtures/{asan,default}`) already
/// contains `{DLL_PREFIX}{stem}{DLL_SUFFIX}`, returns immediately with zero
/// subprocess spawns. On a fresh checkout where the fixture is absent, acquires
/// an advisory lockfile and invokes `scripts/build-test-fixtures.sh` once.
pub fn fixture_dylib_path(stem: &str) -> PathBuf {
    let root = workspace_root();
    let dir = resolve_fixture_dir(&root);
    let path = dir.join(format!("{DLL_PREFIX}{stem}{DLL_SUFFIX}"));
    if path.is_file() {
        return path;
    }

    let lock_dir = dir.parent().unwrap_or(&dir);
    let _ = std::fs::create_dir_all(lock_dir);
    let lock_path = lock_dir.join(".build.lock");
    let _guard = acquire_lock(&lock_path);

    if path.is_file() {
        return path;
    }

    let script = root.join("scripts").join("build-test-fixtures.sh");
    let mut cmd = Command::new("bash");
    cmd.arg(&script)
        .current_dir(&root)
        .env("CORDIS_FIXTURE_DIR", &dir);
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", script.display()));
    assert!(
        output.status.success(),
        "scripts/build-test-fixtures.sh failed (status={}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        path.is_file(),
        "fixture '{}' was not produced at {}",
        stem,
        path.display()
    );
    path
}

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest_dir.ancestors() {
        if ancestor
            .join("scripts")
            .join("build-test-fixtures.sh")
            .is_file()
        {
            return ancestor.to_path_buf();
        }
    }
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn resolve_fixture_dir(root: &Path) -> PathBuf {
    if let Ok(explicit) = std::env::var("CORDIS_FIXTURE_DIR")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    let cc = std::env::var("CC").unwrap_or_default();
    let cflags = std::env::var("CFLAGS").unwrap_or_default();
    let rustflags = std::env::var("RUSTFLAGS").unwrap_or_default();
    let profile = if [cc.as_str(), cflags.as_str(), rustflags.as_str()]
        .into_iter()
        .any(|v| {
            v.contains("sanitize=address") || v.contains("sanitizer=address") || v.contains("asan")
        }) {
        "asan"
    } else {
        "default"
    };
    let target_base = std::env::var("CARGO_TARGET_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    target_base.join("test-fixtures").join(profile)
}

struct LockGuard {
    _file: std::fs::File,
}

#[cfg(unix)]
fn acquire_lock(lock_path: &Path) -> LockGuard {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .unwrap_or_else(|e| panic!("failed to open lockfile {}: {e}", lock_path.display()));
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    unsafe {
        let rc = libc_flock(fd, LOCK_EX);
        assert_eq!(rc, 0, "flock failed on {}", lock_path.display());
    }
    LockGuard { _file: file }
}

#[cfg(unix)]
const LOCK_EX: std::ffi::c_int = 2;

#[cfg(unix)]
const LOCK_UN: std::ffi::c_int = 8;

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "flock"]
    fn libc_flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
}

#[cfg(unix)]
impl Drop for LockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        let fd = self._file.as_raw_fd();
        unsafe {
            let _ = libc_flock(fd, LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
fn acquire_lock(lock_path: &Path) -> LockGuard {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .unwrap_or_else(|e| panic!("failed to open lockfile {}: {e}", lock_path.display()));
    LockGuard { _file: file }
}
