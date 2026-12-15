//! Immutable staging for native dynamic libraries loaded via `libloading`.
//!
//! Loading a caller-supplied `.so`/`.dylib`/`.dll` path directly exposes the
//! process to two hazards when the caller overwrites or replaces that path
//! during hot reload:
//! - In-place truncation or overwrite of a live `mmap`ped shared object causes
//!   `SIGBUS` on Linux/Unix.
//! - Re-calling `dlopen` on the same path can return a cached handle to the
//!   previous mapping instead of loading the newly written binary.
//!
//! Staging copies each library into a unique private temporary directory
//! (`0o700` on Unix) using atomic `create_new(true)` (without redundant
//! temporary-file `fsync` / `sync_all()`) and returns a rollback-safe
//! `Arc<StagedFileLease>` that deletes the staged file and directory only when
//! the final `Arc` drops and `retain` was not set.

use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STAGE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Policy controlling how a native dynamic library file is prepared before
/// `dlopen` / `LoadLibrary`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StagePolicy {
    /// Copy the library into a unique private staging directory (`0o700` on
    /// Unix) before loading (default).
    ///
    /// Prevents `SIGBUS` on in-place overwrite and avoids OS `dlopen` path
    /// caching during hot reload of mutable build outputs.
    #[default]
    StageCopy,
    /// Load the library directly from its original immutable path without
    /// creating a temporary staging directory or copying bytes.
    ///
    /// Intended for hash-addressed read-only stores (e.g. `RuntimeStore`)
    /// and read-only system package directories. The source path is
    /// validated to be a regular, non-symlink, read-only file, and the
    /// returned [`StagedFileLease`] is marked retained so `Drop` never
    /// deletes the original file.
    DirectImmutable,
}

#[cfg(unix)]
fn unix_o_nonblock() -> Option<i32> {
    #[allow(unused_assignments)]
    let mut flag = None;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    {
        flag = Some(0x0004);
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6",
        )
    ))]
    {
        flag = Some(0x0080);
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        flag = Some(0x4000);
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "loongarch64",
            target_arch = "csky",
            target_arch = "hexagon",
        )
    ))]
    {
        flag = Some(0o4000);
    }
    flag
}

fn non_regular_file_error(source: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "dynamic library path is not a regular file: {}",
            source.display()
        ),
    )
}

fn open_regular_source_file(source: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let src_file = {
        use std::os::unix::fs::OpenOptionsExt;

        let mut opts = OpenOptions::new();
        opts.read(true);
        if let Some(o_nonblock) = unix_o_nonblock() {
            // Open directly with O_NONBLOCK so FIFOs return immediately without
            // blocking and there is no pre-open metadata TOCTOU window.
            opts.custom_flags(o_nonblock);
        } else if !std::fs::metadata(source)?.is_file() {
            return Err(non_regular_file_error(source));
        }
        opts.open(source)?
    };

    #[cfg(not(unix))]
    let src_file = {
        // Check metadata before opening so non-regular files cannot block
        // `File::open`, and missing files / broken symlinks surface `NotFound`.
        if !std::fs::metadata(source)?.is_file() {
            return Err(non_regular_file_error(source));
        }
        File::open(source)?
    };

    if !src_file.metadata()?.is_file() {
        return Err(non_regular_file_error(source));
    }
    Ok(src_file)
}

/// Shared, rollback-safe lease over a uniquely staged dynamic library file
/// (and optional private staging directory).
///
/// Held jointly by `HotReloadController` (in its active slot and rollback
/// scope) and `StabbyLoadedLibrary`:
/// - If a reload fails before commit, dropping the failed generation's lease
///   deletes the temporary staged file cleanly while the active generation's
///   lease keeps the live file intact for rollback.
/// - On commit under `UnloadOnDrop` (`ABI_FLAG_SAFE_UNLOAD`), once `dlclose`
///   completes and the final `Arc<StagedFileLease>` drops, `Drop` removes
///   `path` (and `dir_to_remove` via `remove_dir_all` if set).
/// - Under `RetainMapping`, `StabbyLoadedLibrary` calls [`Self::retain_on_drop`]
///   so the still-mapped backing file is never unlinked.
#[derive(Debug)]
pub struct StagedFileLease {
    path: PathBuf,
    dir_to_remove: Option<PathBuf>,
    retain: AtomicBool,
}

impl StagedFileLease {
    /// Creates a new shared [`StagedFileLease`] owning `path` and an optional
    /// per-load staging directory `dir_to_remove`.
    pub fn new(path: PathBuf, dir_to_remove: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            path,
            dir_to_remove,
            retain: AtomicBool::new(false),
        })
    }

    /// Path to the immutable staged copy passed to `libloading::Library::new`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Optional per-load staging directory removed via `remove_dir_all` on drop.
    pub fn dir_to_remove(&self) -> Option<&Path> {
        self.dir_to_remove.as_deref()
    }

    /// Marks this staged file as retained on disk so a leaked `RetainMapping`
    /// library never loses its backing file.
    pub fn retain_on_drop(&self) {
        self.retain.store(true, Ordering::Release);
    }

    /// Returns `true` if [`Self::retain_on_drop`] has been called on this lease.
    pub fn is_retained(&self) -> bool {
        self.retain.load(Ordering::Acquire)
    }
}

impl Drop for StagedFileLease {
    fn drop(&mut self) {
        if self.retain.load(Ordering::Acquire) {
            return;
        }
        let _ = std::fs::remove_file(&self.path);
        if let Some(ref dir) = self.dir_to_remove {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Guard owning a uniquely staged copy of a dynamic library and its private
/// parent directory via [`StagedFileLease`].
///
/// Unless [`Self::retain_on_drop`] is called (for `RetainMapping` loads where
/// the OS mapping intentionally stays alive for process lifetime), dropping
/// this guard removes the staged file and its private staging directory.
/// Callers MUST ensure the corresponding `libloading::Library` is dropped
/// before this guard is dropped.
pub(crate) struct StagedLibrary {
    lease: Arc<StagedFileLease>,
}

impl StagedLibrary {
    /// Path to the immutable staged copy passed to `libloading::Library::new`.
    pub(crate) fn path(&self) -> &Path {
        self.lease.path()
    }

    /// Retain the staged file on disk when this guard drops so a leaked
    /// `RetainMapping` library never loses its backing file.
    pub(crate) fn retain_on_drop(&mut self) {
        self.lease.retain_on_drop();
    }

}

/// Validates that `source` refers to an existing regular file and copies it
/// into a freshly created private staging directory (`0o700` on Unix) with an
/// atomic `create_new(true)` file creation (no redundant temporary `sync_all`).
pub(crate) fn stage_dynamic_library(source: &Path) -> io::Result<StagedLibrary> {
    let lease = stage_dynamic_library_lease(source)?;
    Ok(StagedLibrary { lease })
}

/// Prepares a dynamic library file according to `policy` and returns a shared
/// [`Arc<StagedFileLease>`].
///
/// - [`StagePolicy::StageCopy`]: copies `source` into a private temporary
///   staging directory (`0o700` on Unix).
/// - [`StagePolicy::DirectImmutable`]: validates that `source` is a regular,
///   non-symlink, read-only file and returns a retained lease pointing
///   directly at `source` without creating any staging directory or copying
///   bytes.
pub(crate) fn stage_dynamic_library_lease_with_policy(
    source: &Path,
    policy: StagePolicy,
) -> io::Result<Arc<StagedFileLease>> {
    match policy {
        StagePolicy::StageCopy => stage_dynamic_library_lease(source),
        StagePolicy::DirectImmutable => direct_immutable_library_lease(source),
    }
}

fn check_readonly_metadata(source: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(non_regular_file_error(source));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if (mode & 0o222) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "direct immutable library path must be read-only (mode {:04o}): {}",
                    mode & 0o777,
                    source.display()
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        if !meta.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "direct immutable library path must be read-only: {}",
                    source.display()
                ),
            ));
        }
    }
    Ok(())
}

fn direct_immutable_library_lease(source: &Path) -> io::Result<Arc<StagedFileLease>> {
    // Always resolve relative paths to an absolute path so `dlopen`/`LoadLibrary`
    // never treats a bare filename as a system library search name.
    let resolved = if source.is_absolute() {
        source.to_path_buf()
    } else {
        std::env::current_dir()?.join(source)
    };
    let source = resolved.as_path();
    let sym_meta = std::fs::symlink_metadata(source)?;
    if sym_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "direct immutable library path must not be a symlink: {}",
                source.display()
            ),
        ));
    }
    check_readonly_metadata(source, &sym_meta)?;

    // Open with `O_NOFOLLOW | O_NONBLOCK` on Unix and re-verify metadata +
    // device/inode identity on the descriptor so symlinks, FIFOs, or
    // concurrently replaced files are rejected without blocking before `dlopen`.
    #[cfg(unix)]
    let src_file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(source)?
    };
    #[cfg(not(unix))]
    let src_file = open_regular_source_file(source)?;

    let fd_meta = src_file.metadata()?;
    check_readonly_metadata(source, &fd_meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != fd_meta.dev() || sym_meta.ino() != fd_meta.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "direct immutable library path changed concurrently during validation: {}",
                    source.display()
                ),
            ));
        }
    }
    drop(src_file);

    let lease = StagedFileLease::new(source.to_path_buf(), None);
    // Never unlink or delete the caller's immutable original file on drop.
    lease.retain_on_drop();
    Ok(lease)
}

/// Validates that `source` refers to an existing regular file and copies it
/// into a freshly created private staging directory (`0o700` on Unix),
/// returning a shared [`Arc<StagedFileLease>`].
pub(crate) fn stage_dynamic_library_lease(source: &Path) -> io::Result<Arc<StagedFileLease>> {
    let mut src_file = open_regular_source_file(source)?;

    let pid = std::process::id();
    let time_part = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let base_tmp = std::env::temp_dir();

    let mut stage_dir = None;
    for _ in 0..64 {
        let seq = STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
        let nonce = time_part.wrapping_add(seq);
        let candidate = base_tmp.join(format!("cordis-exec-stage-{pid}-{nonce:016x}"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => {
                stage_dir = Some(candidate);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let stage_dir = stage_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique staging directory for dynamic library",
        )
    })?;

    let file_name = source
        .file_name()
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from(format!("plugin{}", std::env::consts::DLL_SUFFIX)));
    let staged_path = stage_dir.join(file_name);

    // Construct the lease before opening/copying so any error below cleans up
    // the partially created file and private directory automatically.
    let lease = StagedFileLease::new(staged_path, Some(stage_dir));

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o700);
    }

    let mut dst_file = open_opts.open(lease.path())?;
    io::copy(&mut src_file, &mut dst_file)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dst_file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
    }

    drop(dst_file);
    Ok(lease)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_regular_file_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libexample.so");
        std::fs::write(&src, b"dummy-elf-bytes").expect("write source");

        let staged_path;
        let stage_dir;
        {
            let staged = stage_dynamic_library(&src).expect("stage library");
            staged_path = staged.path().to_path_buf();
            stage_dir = staged_path.parent().expect("parent dir").to_path_buf();
            assert_ne!(staged_path, src);
            assert_eq!(
                std::fs::read(&staged_path).expect("read staged"),
                b"dummy-elf-bytes"
            );

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = std::fs::metadata(&stage_dir)
                    .expect("dir metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(dir_mode, 0o700);
                let file_mode = std::fs::metadata(&staged_path)
                    .expect("file metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(file_mode, 0o500);
            }
        }

        assert!(!staged_path.exists(), "staged file should be cleaned up");
        assert!(!stage_dir.exists(), "stage dir should be cleaned up");
    }

    #[test]
    fn retain_on_drop_keeps_staged_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libretained.so");
        std::fs::write(&src, b"retained-bytes").expect("write source");

        let staged_path;
        let stage_dir;
        {
            let mut staged = stage_dynamic_library(&src).expect("stage library");
            staged.retain_on_drop();
            staged_path = staged.path().to_path_buf();
            stage_dir = staged_path.parent().expect("parent dir").to_path_buf();
        }

        assert!(staged_path.exists(), "retained staged file must stay on disk");
        // Clean up after verifying retention behavior in test.
        let _ = std::fs::remove_file(&staged_path);
        let _ = std::fs::remove_dir(&stage_dir);
    }

    #[test]
    fn shared_lease_deletes_only_when_last_arc_drops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libshared.so");
        std::fs::write(&src, b"shared-lease-bytes").expect("write source");

        let lease_a = stage_dynamic_library_lease(&src).expect("stage library lease");
        let lease_b = Arc::clone(&lease_a);
        let staged_path = lease_a.path().to_path_buf();
        let stage_dir = staged_path.parent().expect("parent dir").to_path_buf();

        drop(lease_a);
        assert!(
            staged_path.exists(),
            "file must remain while second lease clone is alive"
        );

        drop(lease_b);
        assert!(
            !staged_path.exists(),
            "file must be removed once final lease drops"
        );
        assert!(
            !stage_dir.exists(),
            "stage dir must be removed once final lease drops"
        );
    }

    #[test]
    fn rejects_directory_and_missing_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_err = stage_dynamic_library(dir.path())
            .err()
            .expect("directory must fail");
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        let missing = dir.path().join("does_not_exist.so");
        let missing_err = stage_dynamic_library(&missing)
            .err()
            .expect("missing file must fail");
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("libfifo.so");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo must succeed");

        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_for_thread = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(stage_dynamic_library(&fifo_for_thread).map(|_| ()));
        });

        let result = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("stage_dynamic_library must not block on FIFO");
        let err = result.expect_err("FIFO must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn direct_immutable_accepts_readonly_regular_file_and_retains_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libimmutable.so");
        std::fs::write(&src, b"immutable-bytes").expect("write source");

        // Writable file must be rejected before setting read-only permissions.
        let writable_err =
            stage_dynamic_library_lease_with_policy(&src, StagePolicy::DirectImmutable)
                .expect_err("writable file must be rejected under DirectImmutable");
        assert_eq!(writable_err.kind(), io::ErrorKind::InvalidInput);

        // Directory must be rejected.
        let dir_err =
            stage_dynamic_library_lease_with_policy(dir.path(), StagePolicy::DirectImmutable)
                .expect_err("directory must be rejected under DirectImmutable");
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        // Mark read-only and verify direct immutable lease.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444");
        }
        #[cfg(not(unix))]
        {
            let mut perms = std::fs::metadata(&src).expect("meta").permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&src, perms).expect("set readonly");
        }

        // Symlink to read-only file must still be rejected.
        #[cfg(unix)]
        {
            let link = dir.path().join("liblink.so");
            std::os::unix::fs::symlink(&src, &link).expect("symlink");
            let sym_err =
                stage_dynamic_library_lease_with_policy(&link, StagePolicy::DirectImmutable)
                    .expect_err("symlink must be rejected under DirectImmutable");
            assert_eq!(sym_err.kind(), io::ErrorKind::InvalidInput);
        }

        {
            let lease =
                stage_dynamic_library_lease_with_policy(&src, StagePolicy::DirectImmutable)
                    .expect("read-only regular file must succeed");
            assert_eq!(lease.path(), src.as_path());
            assert!(lease.dir_to_remove().is_none());
            assert!(lease.is_retained());
        }

        assert!(
            src.exists(),
            "DirectImmutable drop must NEVER delete the original immutable file"
        );
        assert_eq!(
            std::fs::read(&src).expect("read original"),
            b"immutable-bytes"
        );
    }
}
