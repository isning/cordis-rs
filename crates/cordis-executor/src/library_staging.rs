//! Immutable staging and unified RAII dynamic-library handle for native
//! executors (`StabbyExecutor` and `CAbiExecutor`).
//!
//! Loading a caller-supplied `.so`/`.dylib`/`.dll` path directly exposes the
//! process to two hazards when the caller overwrites or replaces that path
//! during hot reload:
//! - In-place truncation or overwrite of a live `mmap`ped shared object causes
//!   `SIGBUS` on Linux/Unix.
//! - Re-calling `dlopen` on the same path can return a cached handle to the
//!   previous mapping instead of loading the newly written binary.
//!
//! Staging copies each library (or writes in-memory verified bytes) into a
//! unique private temporary directory (`0o700` on Unix) using atomic
//! `create_new(true)` and returns a rollback-safe `Arc<StagedFileLease>` that
//! deletes the staged file and directory only when the final `Arc` drops and
//! `retain` was not set.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cordis_bundle::safe_fs::{self, SafeFsError, SymlinkPolicy};
use cordis_plugin_abi::stabby_v1::ABI_FLAG_SAFE_UNLOAD;

/// Policy controlling how a native dynamic library file is prepared before
/// `dlopen` / `LoadLibrary`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StagePolicy {
    /// Copy the library into a unique private staging directory (`0o700` on
    /// Unix) before loading (default).
    #[default]
    StageCopy,
    /// Load the library directly from its original immutable path without
    /// creating a temporary staging directory or copying bytes.
    DirectImmutable,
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

fn safe_fs_to_io(err: SafeFsError) -> io::Error {
    match err {
        SafeFsError::Io { source, .. } => source,
        SafeFsError::NotRegularFile { path } => non_regular_file_error(&path),
        other => io::Error::new(io::ErrorKind::InvalidInput, other.to_string()),
    }
}

/// Shared, rollback-safe lease over a uniquely staged dynamic library file
/// (and optional private staging directory).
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

    let src_file =
        safe_fs::open_regular_file(source, SymlinkPolicy::NoFollow).map_err(safe_fs_to_io)?;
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
    lease.retain_on_drop();
    Ok(lease)
}

fn stage_copy_library_lease(source: &Path) -> io::Result<Arc<StagedFileLease>> {
    let mut src_file =
        safe_fs::open_regular_file(source, SymlinkPolicy::Follow).map_err(safe_fs_to_io)?;
    let stage_dir =
        safe_fs::create_private_temp_dir(&format!("cordis-exec-stage-{}-", std::process::id()))?
            .keep();

    let file_name = source
        .file_name()
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from(format!("plugin{}", std::env::consts::DLL_SUFFIX)));
    let staged_path = stage_dir.join(file_name);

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

/// Prepares a dynamic library file according to `policy` and returns a shared
/// [`Arc<StagedFileLease>`].
pub fn stage_dynamic_library_lease(
    source: &Path,
    policy: StagePolicy,
) -> io::Result<Arc<StagedFileLease>> {
    match policy {
        StagePolicy::StageCopy => stage_copy_library_lease(source),
        StagePolicy::DirectImmutable => direct_immutable_library_lease(source),
    }
}

/// Stages in-memory verified shared-library bytes directly into a freshly
/// created private read-only (`0o500` on Unix) temporary file governed by an
/// [`Arc<StagedFileLease>`].
pub fn stage_dynamic_library_bytes_lease(
    verified_bytes: &[u8],
    file_stem: &str,
) -> io::Result<Arc<StagedFileLease>> {
    let sanitized: String = file_stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let stem = if sanitized.is_empty() {
        "plugin"
    } else {
        sanitized.as_str()
    };
    let stage_dir =
        safe_fs::create_private_temp_dir(&format!("cordis-exec-bytes-{}-", std::process::id()))?
            .keep();
    let file_name = format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        stem,
        std::env::consts::DLL_SUFFIX
    );
    let staged_path = stage_dir.join(file_name);
    let lease = StagedFileLease::new(staged_path, Some(stage_dir));

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o700);
    }
    let mut dst_file = open_opts.open(lease.path())?;
    dst_file.write_all(verified_bytes)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dst_file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
    }
    #[cfg(not(unix))]
    {
        let mut perms = dst_file.metadata()?.permissions();
        perms.set_readonly(true);
        dst_file.set_permissions(perms)?;
    }

    drop(dst_file);
    Ok(lease)
}

/// Policy governing whether a loaded native dynamic library (`dlopen` /
/// `LoadLibrary`) is unloaded on drop or intentionally retained in process
/// memory (`AP-38`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NativeUnloadPolicy {
    /// Keep the OS mapping alive for process lifetime (default when a plugin
    /// does not opt into safe unload).
    #[default]
    RetainMapping,
    /// Run `dlclose` / `FreeLibrary` when the final library handle drops and
    /// release the staged copy.
    UnloadOnDrop,
}

impl NativeUnloadPolicy {
    /// Computes the effective unload policy for a plugin reporting
    /// `descriptor_flags`: [`Self::UnloadOnDrop`] takes effect only when both
    /// requested by the caller AND [`ABI_FLAG_SAFE_UNLOAD`] is set.
    #[must_use]
    pub const fn effective_for_flags(self, descriptor_flags: u32) -> Self {
        match self {
            Self::UnloadOnDrop if (descriptor_flags & ABI_FLAG_SAFE_UNLOAD) != 0 => {
                Self::UnloadOnDrop
            }
            _ => Self::RetainMapping,
        }
    }
}

/// Unified RAII handle owning a `dlopen`ed [`libloading::Library`], its
/// [`StagedFileLease`], optional [`crate::runtime_store::PreloadedRuntime`],
/// and [`NativeUnloadPolicy`].
///
/// Field drop order + [`Drop`] guarantee `dlclose` runs *before* the staged
/// file lease or preloaded shared runtime can be released, and
/// [`NativeUnloadPolicy::RetainMapping`] retains both the OS mapping and its
/// backing file + preloaded runtime for process lifetime.
pub(crate) struct LoadedNativeLibraryHandle {
    library: Option<libloading::Library>,
    lease: Arc<StagedFileLease>,
    preloaded_runtime: Option<Arc<crate::runtime_store::PreloadedRuntime>>,
    unload_policy: NativeUnloadPolicy,
}

impl LoadedNativeLibraryHandle {
    /// Stages `source` according to `stage_policy` and opens the native library.
    pub(crate) fn load_from_path(
        source: &Path,
        stage_policy: StagePolicy,
        unload_policy: NativeUnloadPolicy,
        preloaded_runtime: Option<Arc<crate::runtime_store::PreloadedRuntime>>,
    ) -> io::Result<Self> {
        let lease = stage_dynamic_library_lease(source, stage_policy)?;
        Self::load_from_lease(lease, unload_policy, preloaded_runtime)
    }

    /// Opens an already-staged [`StagedFileLease`] with OS-appropriate `dlopen`
    /// flags (`RTLD_NOW | RTLD_LOCAL` on Linux).
    pub(crate) fn load_from_lease(
        lease: Arc<StagedFileLease>,
        unload_policy: NativeUnloadPolicy,
        preloaded_runtime: Option<Arc<crate::runtime_store::PreloadedRuntime>>,
    ) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        if let Some(ref runtime) = preloaded_runtime
            && let Some(stage_dir) = lease.dir_to_remove()
        {
            runtime
                .stage_macos_symlinks(stage_dir)
                .map_err(|err| io::Error::other(err.to_string()))?;
        }

        let load_path = lease.path();
        #[cfg(target_os = "linux")]
        let library: libloading::Library = {
            let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
            // SAFETY: `load_path` is a validated staged or immutable library file.
            let unix_lib = unsafe { libloading::os::unix::Library::open(Some(load_path), flags) }
                .map_err(|err| io::Error::other(err.to_string()))?;
            unix_lib.into()
        };
        #[cfg(target_os = "windows")]
        let library: libloading::Library = {
            if preloaded_runtime.is_some() {
                const FLAGS: u32 = 0x0000_0400 | 0x0000_1000;
                // SAFETY: `load_path` is a validated staged or immutable library file.
                let win_lib =
                    unsafe { libloading::os::windows::Library::load_with_flags(load_path, FLAGS) }
                        .map_err(|err| io::Error::other(err.to_string()))?;
                win_lib.into()
            } else {
                // SAFETY: `load_path` is a validated staged or immutable library file.
                unsafe { libloading::Library::new(load_path) }
                    .map_err(|err| io::Error::other(err.to_string()))?
            }
        };
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let library: libloading::Library = {
            // SAFETY: `load_path` is a validated staged or immutable library file.
            unsafe { libloading::Library::new(load_path) }
                .map_err(|err| io::Error::other(err.to_string()))?
        };

        Ok(Self {
            library: Some(library),
            lease,
            preloaded_runtime,
            unload_policy,
        })
    }

    /// Borrows the underlying `libloading::Library`.
    #[inline]
    pub(crate) fn library(&self) -> &libloading::Library {
        self.library
            .as_ref()
            .expect("LoadedNativeLibraryHandle library stays Some until Drop")
    }

    /// Borrows the backing [`StagedFileLease`].
    #[inline]
    pub(crate) fn lease(&self) -> &Arc<StagedFileLease> {
        &self.lease
    }

    /// Returns the effective [`NativeUnloadPolicy`].
    #[inline]
    pub(crate) fn unload_policy(&self) -> NativeUnloadPolicy {
        self.unload_policy
    }

    /// Updates the effective [`NativeUnloadPolicy`] (for example after reading
    /// [`ABI_FLAG_SAFE_UNLOAD`] from a guest descriptor before returning).
    #[inline]
    pub(crate) fn set_unload_policy(&mut self, policy: NativeUnloadPolicy) {
        self.unload_policy = policy;
    }

    /// Returns the attached [`crate::runtime_store::PreloadedRuntime`], if any.
    #[inline]
    pub(crate) fn preloaded_runtime(&self) -> Option<&Arc<crate::runtime_store::PreloadedRuntime>> {
        self.preloaded_runtime.as_ref()
    }
}

impl Drop for LoadedNativeLibraryHandle {
    fn drop(&mut self) {
        if let Some(lib) = self.library.take() {
            match self.unload_policy {
                NativeUnloadPolicy::RetainMapping => {
                    self.lease.retain_on_drop();
                    if let Some(rt) = self.preloaded_runtime.take() {
                        std::mem::forget(rt);
                    }
                    std::mem::forget(lib);
                }
                NativeUnloadPolicy::UnloadOnDrop => {
                    // Drop `lib` (`dlclose`) strictly BEFORE `self.lease` or
                    // `self.preloaded_runtime` drop.
                    drop(lib);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_regular_file_and_bytes_and_cleans_up_on_drop() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "stages_regular_file_and_bytes_and_cleans_up_on_drop",
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libexample.so");
        std::fs::write(&src, b"dummy-elf-bytes").expect("write source");

        let staged_path;
        let stage_dir;
        {
            let lease =
                stage_dynamic_library_lease(&src, StagePolicy::StageCopy).expect("stage library");
            staged_path = lease.path().to_path_buf();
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
        assert!(!staged_path.exists());
        assert!(!stage_dir.exists());

        let bytes_path;
        let bytes_dir;
        {
            let bytes_lease = stage_dynamic_library_bytes_lease(b"in-memory-cdylib", "demo.plugin")
                .expect("stage bytes");
            bytes_path = bytes_lease.path().to_path_buf();
            bytes_dir = bytes_lease.dir_to_remove().unwrap().to_path_buf();
            assert_eq!(
                std::fs::read(&bytes_path).expect("read staged bytes"),
                b"in-memory-cdylib"
            );
        }
        assert!(!bytes_path.exists());
        assert!(!bytes_dir.exists());
    }

    #[test]
    fn retain_on_drop_and_effective_unload_flags_matrix() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "retain_on_drop_and_effective_unload_flags_matrix",
        );
        assert_eq!(
            NativeUnloadPolicy::RetainMapping.effective_for_flags(0),
            NativeUnloadPolicy::RetainMapping
        );
        assert_eq!(
            NativeUnloadPolicy::RetainMapping.effective_for_flags(ABI_FLAG_SAFE_UNLOAD),
            NativeUnloadPolicy::RetainMapping
        );
        assert_eq!(
            NativeUnloadPolicy::UnloadOnDrop.effective_for_flags(0),
            NativeUnloadPolicy::RetainMapping
        );
        assert_eq!(
            NativeUnloadPolicy::UnloadOnDrop.effective_for_flags(ABI_FLAG_SAFE_UNLOAD),
            NativeUnloadPolicy::UnloadOnDrop
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libretained.so");
        std::fs::write(&src, b"retained-bytes").expect("write source");

        let staged_path;
        let stage_dir;
        {
            let lease =
                stage_dynamic_library_lease(&src, StagePolicy::StageCopy).expect("stage library");
            lease.retain_on_drop();
            staged_path = lease.path().to_path_buf();
            stage_dir = staged_path.parent().expect("parent dir").to_path_buf();
        }

        assert!(
            staged_path.exists(),
            "retained staged file must stay on disk"
        );
        let _ = std::fs::remove_file(&staged_path);
        let _ = std::fs::remove_dir(&stage_dir);
    }

    #[test]
    fn concurrent_shared_leases_delete_only_when_final_arc_drops() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "concurrent_shared_leases_delete_only_when_final_arc_drops",
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libshared.so");
        std::fs::write(&src, b"shared-lease-bytes").expect("write source");

        let lease =
            stage_dynamic_library_lease(&src, StagePolicy::StageCopy).expect("stage library lease");
        let staged_path = lease.path().to_path_buf();
        let stage_dir = staged_path.parent().expect("parent dir").to_path_buf();

        let barrier = Arc::new(std::sync::Barrier::new(5));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let c = Arc::clone(&lease);
            let b = Arc::clone(&barrier);
            let p = staged_path.clone();
            threads.push(std::thread::spawn(move || {
                b.wait();
                assert!(p.exists());
                drop(c);
            }));
        }
        barrier.wait();
        for t in threads {
            t.join().expect("join");
        }
        assert!(
            staged_path.exists(),
            "file must remain while anchor lease is still held"
        );
        drop(lease);
        assert!(!staged_path.exists());
        assert!(!stage_dir.exists());
    }

    #[test]
    fn rejects_directory_missing_and_fifo_without_blocking() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "rejects_directory_missing_and_fifo_without_blocking",
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_err = stage_dynamic_library_lease(dir.path(), StagePolicy::StageCopy)
            .expect_err("directory must fail");
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        let missing = dir.path().join("does_not_exist.so");
        let missing_err = stage_dynamic_library_lease(&missing, StagePolicy::StageCopy)
            .expect_err("missing file must fail");
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);

        #[cfg(unix)]
        {
            let fifo = dir.path().join("libfifo.so");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("spawn mkfifo");
            assert!(status.success(), "mkfifo must succeed");

            let (tx, rx) = std::sync::mpsc::channel();
            let fifo_for_thread = fifo.clone();
            std::thread::spawn(move || {
                let _ = tx.send(
                    stage_dynamic_library_lease(&fifo_for_thread, StagePolicy::StageCopy)
                        .map(|_| ()),
                );
            });

            let result = rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("stage_dynamic_library_lease must not block on FIFO");
            let err = result.expect_err("FIFO must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn direct_immutable_accepts_readonly_regular_file_and_rejects_symlinks() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "direct_immutable_accepts_readonly_regular_file_and_rejects_symlinks",
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("libimmutable.so");
        std::fs::write(&src, b"immutable-bytes").expect("write source");

        let writable_err = stage_dynamic_library_lease(&src, StagePolicy::DirectImmutable)
            .expect_err("writable file must be rejected under DirectImmutable");
        assert_eq!(writable_err.kind(), io::ErrorKind::InvalidInput);

        let dir_err = stage_dynamic_library_lease(dir.path(), StagePolicy::DirectImmutable)
            .expect_err("directory must be rejected under DirectImmutable");
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444");
            let link = dir.path().join("liblink.so");
            std::os::unix::fs::symlink(&src, &link).expect("symlink");
            let sym_err = stage_dynamic_library_lease(&link, StagePolicy::DirectImmutable)
                .expect_err("symlink must be rejected under DirectImmutable");
            assert_eq!(sym_err.kind(), io::ErrorKind::InvalidInput);
        }
        #[cfg(not(unix))]
        {
            let mut perms = std::fs::metadata(&src).expect("meta").permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&src, perms).expect("set readonly");
        }

        {
            let lease = stage_dynamic_library_lease(&src, StagePolicy::DirectImmutable)
                .expect("read-only regular file must succeed");
            assert_eq!(lease.path(), src.as_path());
            assert!(lease.dir_to_remove().is_none());
            assert!(lease.is_retained());
        }

        assert!(src.exists());
        assert_eq!(
            std::fs::read(&src).expect("read original"),
            b"immutable-bytes"
        );
    }

    #[test]
    fn stage_bytes_stem_sanitization_and_set_unload_policy_contracts_hold() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "stage_bytes_stem_sanitization_and_set_unload_policy_contracts_hold",
        );
        let lease = stage_dynamic_library_bytes_lease(b"bytes", "abc_123-xyz/bad:ch")
            .expect("stage sanitized bytes lease");
        let fname = lease
            .path()
            .file_name()
            .and_then(|s| s.to_str())
            .expect("utf8 filename");
        assert!(
            fname.contains("abc_123-xyz_bad_ch"),
            "expected alphanumeric, '_', and '-' preserved and others mapped to '_', got `{fname}`"
        );
        drop(lease);

        let mut handle = LoadedNativeLibraryHandle {
            library: None,
            lease: StagedFileLease::new(PathBuf::from("/tmp/nonexistent"), None),
            preloaded_runtime: None,
            unload_policy: NativeUnloadPolicy::UnloadOnDrop,
        };
        assert_eq!(handle.unload_policy(), NativeUnloadPolicy::UnloadOnDrop);
        handle.set_unload_policy(NativeUnloadPolicy::RetainMapping);
        assert_eq!(handle.unload_policy(), NativeUnloadPolicy::RetainMapping);
        handle.set_unload_policy(NativeUnloadPolicy::UnloadOnDrop);
        assert_eq!(handle.unload_policy(), NativeUnloadPolicy::UnloadOnDrop);
    }
}
