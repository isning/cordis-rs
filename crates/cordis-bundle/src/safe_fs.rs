//! Handle-anchored, TOCTOU-resistant confined filesystem primitives (`ConfinedDir`,
//! parent-pinned `write_file_atomic`, `0o700` OS-CSPRNG temp directories, and single-file-root
//! aware confined target helpers) built atop `cordis-permissions-contract` (`feature = "fs"`).

use std::fs::{self, DirBuilder};
use std::io;
#[cfg(not(unix))]
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

pub use cordis_permissions_contract::SymlinkPolicy;
use cordis_permissions_contract::{
    BoundedReadError, confined_path_equal, confined_path_strip_prefix, join_slash_segments,
};
#[cfg(not(unix))]
use cordis_permissions_contract::{confined_path_starts_with, is_symlink_or_reparse};
use thiserror::Error;

use crate::types::SafeRelPath;

/// Errors returned by confined filesystem operations.
#[derive(Debug, Error)]
pub enum SafeFsError {
    /// A path segment was a symbolic link, reparse point, or escaped the root directory.
    #[error("path `{path}` rejected (symlink or root escape): {detail}")]
    SymlinkOrEscape {
        /// Path that failed confinement.
        path: PathBuf,
        /// Failure detail.
        detail: String,
    },
    /// Opened handle was not a regular file (e.g. directory, FIFO, socket, or device).
    #[error("path `{path}` is not a regular file")]
    NotRegularFile {
        /// Path checked.
        path: PathBuf,
    },
    /// Opened handle was not a directory.
    #[error("path `{path}` is not a directory")]
    NotDirectory {
        /// Path checked.
        path: PathBuf,
    },
    /// File exceeded the configured maximum byte limit.
    #[error("file `{path}` exceeds maximum allowed size of {max_bytes} bytes")]
    TooLarge {
        /// File path.
        path: PathBuf,
        /// Configured byte limit.
        max_bytes: u64,
    },
    /// Opened file descriptor is not owned by the current effective UID.
    #[error("path `{path}` is owned by uid {actual_uid}, expected uid {expected_uid}")]
    UntrustedOwnership {
        /// Path checked.
        path: PathBuf,
        /// Expected effective UID.
        expected_uid: u32,
        /// Actual file owner UID from `fstat`.
        actual_uid: u32,
    },
    /// Opened file descriptor has overly permissive Unix mode bits.
    #[error("path `{path}` has insecure permissions 0o{mode:03o}")]
    InsecurePermissions {
        /// Path checked.
        path: PathBuf,
        /// Permission bits (`mode & 0o777`).
        mode: u32,
    },
    /// Underlying OS I/O error.
    #[error("filesystem I/O failed for `{path}`: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },
}

impl From<BoundedReadError> for SafeFsError {
    fn from(err: BoundedReadError) -> Self {
        match err {
            BoundedReadError::SymlinkOrReparse { path, detail } => {
                Self::SymlinkOrEscape { path, detail }
            }
            BoundedReadError::NotRegularFile { path } => Self::NotRegularFile { path },
            BoundedReadError::TooLarge { path, max_bytes } => Self::TooLarge { path, max_bytes },
            BoundedReadError::Io { path, source } => Self::Io { path, source },
        }
    }
}

/// Ownership and permission policy enforced via `fstat` on an already-opened handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnershipPolicy {
    /// Require file/directory UID to equal the current effective UID (`geteuid()`).
    pub require_current_uid: bool,
    /// Forbid group-write and world-write bits (`mode & 0o022 != 0`).
    pub forbid_group_or_world_write: bool,
    /// Forbid all group and world access bits (`mode & 0o077 != 0`, i.e. owner-only).
    pub forbid_group_or_world_access: bool,
}

impl OwnershipPolicy {
    /// Strict owner-only policy (`uid == geteuid()` and `mode & 0o077 == 0`),
    /// suitable for `.cwasm` caches and private runtime store directories.
    #[must_use]
    pub const fn private_owner_only() -> Self {
        Self {
            require_current_uid: true,
            forbid_group_or_world_write: true,
            forbid_group_or_world_access: true,
        }
    }

    /// Policy requiring ownership by the current UID and rejecting group/world write bits.
    #[must_use]
    pub const fn owner_writable_only() -> Self {
        Self {
            require_current_uid: true,
            forbid_group_or_world_write: true,
            forbid_group_or_world_access: false,
        }
    }
}

/// Verifies ownership and permission bits on an already-opened file descriptor (`fstat`).
pub fn verify_open_file_security(
    file: &fs::File,
    path: &Path,
    policy: OwnershipPolicy,
) -> Result<(), SafeFsError> {
    let meta = file.metadata().map_err(|source| SafeFsError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(SafeFsError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    verify_metadata_security(&meta, path, policy)
}

/// Verifies ownership and permission bits on an already-opened directory descriptor (`fstat`).
pub fn verify_open_dir_security(
    dir: &fs::File,
    path: &Path,
    policy: OwnershipPolicy,
) -> Result<(), SafeFsError> {
    let meta = dir.metadata().map_err(|source| SafeFsError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_dir() {
        return Err(SafeFsError::NotDirectory {
            path: path.to_path_buf(),
        });
    }
    verify_metadata_security(&meta, path, policy)
}

#[cfg(unix)]
fn verify_metadata_security(
    meta: &fs::Metadata,
    path: &Path,
    policy: OwnershipPolicy,
) -> Result<(), SafeFsError> {
    use std::os::unix::fs::MetadataExt as _;

    if policy.require_current_uid {
        // SAFETY: `libc::geteuid()` is a thread-safe POSIX query with no preconditions.
        let expected_uid = unsafe { libc::geteuid() };
        let actual_uid = meta.uid();
        if actual_uid != expected_uid {
            return Err(SafeFsError::UntrustedOwnership {
                path: path.to_path_buf(),
                expected_uid,
                actual_uid,
            });
        }
    }
    let perm = meta.mode() & 0o777;
    if policy.forbid_group_or_world_access && (perm & 0o077) != 0 {
        return Err(SafeFsError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: perm,
        });
    }
    if policy.forbid_group_or_world_write && (perm & 0o022) != 0 {
        return Err(SafeFsError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: perm,
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_metadata_security(
    _meta: &fs::Metadata,
    _path: &Path,
    _policy: OwnershipPolicy,
) -> Result<(), SafeFsError> {
    Ok(())
}

/// Opens a regular file read-only via `cordis-permissions-contract`, enforcing `policy`
/// without blocking on FIFOs and clearing `O_NONBLOCK` on the returned file descriptor.
pub fn open_regular_file(path: &Path, policy: SymlinkPolicy) -> Result<fs::File, SafeFsError> {
    cordis_permissions_contract::open_regular_file(path, policy).map_err(SafeFsError::from)
}

/// Reads an already-opened regular file up to `max_bytes`.
pub fn read_open_file_bounded(
    file: &mut fs::File,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeFsError> {
    cordis_permissions_contract::read_open_file_bounded(file, path, max_bytes)
        .map_err(SafeFsError::from)
}

/// Opens `path` according to `policy` and reads up to `max_bytes`.
pub fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
    policy: SymlinkPolicy,
) -> Result<Vec<u8>, SafeFsError> {
    cordis_permissions_contract::read_regular_file_bounded(path, max_bytes, policy)
        .map_err(SafeFsError::from)
}

/// Opens `path` according to `policy`, reads up to `max_bytes`, and validates UTF-8 fail-closed.
pub fn read_regular_file_utf8_bounded(
    path: &Path,
    max_bytes: u64,
    policy: SymlinkPolicy,
) -> Result<String, SafeFsError> {
    let bytes = read_regular_file_bounded(path, max_bytes, policy)?;
    String::from_utf8(bytes).map_err(|err| SafeFsError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, err),
    })
}

/// Opens an existing directory handle without following a final-component symbolic link
/// or NTFS reparse point (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` / `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`).
pub fn open_dir_nofollow(path: &Path) -> Result<fs::File, SafeFsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                [libc::O_DIRECTORY, libc::O_NOFOLLOW, libc::O_CLOEXEC]
                    .into_iter()
                    .fold(0, std::ops::BitOr::bitor),
            )
            .open(path)
            .map_err(|source| {
                if unix_impl::is_symlink_errno(&source)
                    || (source.raw_os_error() == Some(libc::ENOTDIR)
                        && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()))
                {
                    SafeFsError::SymlinkOrEscape {
                        path: path.to_path_buf(),
                        detail: "refusing to follow directory symbolic link".to_owned(),
                    }
                } else if source.raw_os_error() == Some(libc::ENOTDIR) {
                    SafeFsError::NotDirectory {
                        path: path.to_path_buf(),
                    }
                } else {
                    SafeFsError::Io {
                        path: path.to_path_buf(),
                        source,
                    }
                }
            })
    }

    #[cfg(windows)]
    {
        use cordis_permissions_contract::{
            WIN_FILE_FLAG_BACKUP_SEMANTICS, WIN_FILE_FLAG_OPEN_REPARSE_POINT,
        };
        use std::os::windows::fs::OpenOptionsExt as _;

        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(WIN_FILE_FLAG_BACKUP_SEMANTICS | WIN_FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|source| SafeFsError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if is_symlink_or_reparse(&meta) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: path.to_path_buf(),
                detail: "refusing to follow directory reparse point".to_owned(),
            });
        }
        if !meta.is_dir() {
            return Err(SafeFsError::NotDirectory {
                path: path.to_path_buf(),
            });
        }
        Ok(file)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let meta = fs::symlink_metadata(path).map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if is_symlink_or_reparse(&meta) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: path.to_path_buf(),
                detail: "refusing to follow directory symbolic link".to_owned(),
            });
        }
        if !meta.is_dir() {
            return Err(SafeFsError::NotDirectory {
                path: path.to_path_buf(),
            });
        }
        fs::File::open(path).map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

/// Creates a single private directory (`0o700` on Unix).
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn effective_parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Ensures all parent directories of `target` exist as real non-symlink directories,
/// creating missing segments with mode `0o700` on Unix and failing closed on any
/// symlinked or non-directory ancestor.
pub fn ensure_parent_dirs_nofollow(target: &Path) -> Result<(), SafeFsError> {
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    ensure_dir_chain_nofollow(parent)
}

fn ensure_dir_chain_nofollow(dir: &Path) -> Result<(), SafeFsError> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: dir.to_path_buf(),
                    detail: "parent directory chain must not contain '..' segments".to_owned(),
                });
            }
            Component::Normal(seg) => {
                cur.push(seg);
                match open_dir_nofollow(&cur) {
                    Ok(_) => {}
                    Err(SafeFsError::Io { .. }) => {
                        if let Err(err) = create_private_dir(&cur)
                            && err.kind() != io::ErrorKind::AlreadyExists
                        {
                            return Err(SafeFsError::Io {
                                path: cur.clone(),
                                source: err,
                            });
                        }
                        let _ = open_dir_nofollow(&cur)?;
                    }
                    Err(other) => return Err(other),
                }
            }
        }
    }
    Ok(())
}

/// Ensures `path` (and any missing ancestors) exists as a real, non-symlink private
/// directory (`0o700` on Unix), rejecting symlinked targets or ancestors fail-closed.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    ensure_dir_chain_nofollow(path).map_err(safe_fs_error_to_io)?;
    let dir_file = open_dir_nofollow(path).map_err(safe_fs_error_to_io)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `dir_file` is a live open directory descriptor owned by this stack frame.
        let rc = unsafe { libc::fchmod(dir_file.as_raw_fd(), 0o700) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(unix))]
    let _ = dir_file;
    Ok(())
}

fn safe_fs_error_to_io(err: SafeFsError) -> io::Error {
    match err {
        SafeFsError::Io { source, .. } => source,
        other => io::Error::new(io::ErrorKind::InvalidInput, other.to_string()),
    }
}

fn private_temp_dir_builder(prefix: &str) -> tempfile::Builder<'_, '_> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
}

/// Creates a private temporary directory (`0o700` on Unix) in [`std::env::temp_dir`]
/// backed by OS-CSPRNG randomness via [`tempfile::Builder`].
pub fn create_private_temp_dir(prefix: &str) -> io::Result<tempfile::TempDir> {
    private_temp_dir_builder(prefix).tempdir()
}

/// Creates a private temporary directory (`0o700` on Unix) inside `parent`
/// backed by OS-CSPRNG randomness via [`tempfile::Builder`].
pub fn create_private_temp_dir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    let _pinned = open_dir_nofollow(parent).map_err(safe_fs_error_to_io)?;
    private_temp_dir_builder(prefix).tempdir_in(parent)
}

/// Atomically writes `bytes` to `path` via a parent-pinned temporary sibling file
/// (`open_dir_nofollow(parent)` first, `unix_mode` enforced on Unix, `fsync` before rename,
/// and automatic temporary-file cleanup on any write/sync/rename failure).
pub fn write_file_atomic(path: &Path, bytes: &[u8], unix_mode: u32) -> Result<(), SafeFsError> {
    let Some(leaf_os) = path.file_name() else {
        return Err(SafeFsError::NotRegularFile {
            path: path.to_path_buf(),
        });
    };
    let parent_dir = open_dir_nofollow(effective_parent_dir(path))?;

    #[cfg(unix)]
    {
        unix_impl::write_file_atomic_in_pinned_dir(&parent_dir, leaf_os, path, bytes, unix_mode)
    }

    #[cfg(not(unix))]
    {
        let _ = (&parent_dir, leaf_os, unix_mode);
        if let Ok(existing_meta) = fs::symlink_metadata(path) {
            if is_symlink_or_reparse(&existing_meta) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: path.to_path_buf(),
                    detail: "refusing to overwrite symbolic link or reparse point".to_owned(),
                });
            }
            if existing_meta.is_dir() {
                return Err(SafeFsError::NotRegularFile {
                    path: path.to_path_buf(),
                });
            }
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(".cordis-atomic-")
            .tempfile_in(effective_parent_dir(path))
            .map_err(|source| SafeFsError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        tmp.write_all(bytes).map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        tmp.as_file().sync_all().map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        tmp.persist(path).map_err(|err| SafeFsError::Io {
            path: path.to_path_buf(),
            source: err.error,
        })?;
        Ok(())
    }
}

/// Opens or creates a private (`0o600` on Unix) advisory lock file inside a
/// parent-pinned non-symlink directory without following leaf symlinks, truncating
/// existing contents, or blocking on FIFOs.
pub fn open_advisory_lock_file_nofollow(path: &Path) -> Result<fs::File, SafeFsError> {
    let Some(leaf_os) = path.file_name() else {
        return Err(SafeFsError::NotRegularFile {
            path: path.to_path_buf(),
        });
    };
    let parent_dir = open_dir_nofollow(effective_parent_dir(path))?;

    #[cfg(unix)]
    {
        unix_impl::open_advisory_lock_in_pinned_dir(&parent_dir, leaf_os, path)
    }

    #[cfg(not(unix))]
    {
        let _ = (&parent_dir, leaf_os);
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            opts.custom_flags(cordis_permissions_contract::WIN_FILE_FLAG_OPEN_REPARSE_POINT);
        }
        if let Ok(existing_meta) = fs::symlink_metadata(path) {
            if is_symlink_or_reparse(&existing_meta) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: path.to_path_buf(),
                    detail: "advisory lock file is a symbolic link or reparse point".to_owned(),
                });
            }
            if !existing_meta.is_file() {
                return Err(SafeFsError::NotRegularFile {
                    path: path.to_path_buf(),
                });
            }
        }
        let file = opts.open(path).map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if is_symlink_or_reparse(&meta) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: path.to_path_buf(),
                detail: "advisory lock file handle is a reparse point".to_owned(),
            });
        }
        if !meta.is_file() {
            return Err(SafeFsError::NotRegularFile {
                path: path.to_path_buf(),
            });
        }
        Ok(file)
    }
}

/// Handle-anchored confined directory capability.
///
/// Pins an open, non-symlink directory handle at construction time (`open_root` or `open_subdir`)
/// and executes all relative child lookups, directory listings, bounded reads, and confined
/// writes relative to that pinned handle without repeated `fs::canonicalize` or path-based
/// `fs::read_dir` calls.
#[derive(Debug)]
pub struct ConfinedDir {
    root: PathBuf,
    dir_file: fs::File,
}

impl ConfinedDir {
    /// Pins `root` as a verified, non-symlink directory handle and canonicalizes its root path once.
    pub fn open_root(root: &Path) -> Result<Self, SafeFsError> {
        let dir_file = open_dir_nofollow(root)?;
        #[cfg(unix)]
        let canonical = {
            use std::os::unix::fs::MetadataExt as _;
            let pinned_meta = dir_file.metadata().map_err(|source| SafeFsError::Io {
                path: root.to_path_buf(),
                source,
            })?;
            let canon = fs::canonicalize(root).map_err(|source| SafeFsError::Io {
                path: root.to_path_buf(),
                source,
            })?;
            let canon_meta = fs::symlink_metadata(&canon).map_err(|source| SafeFsError::Io {
                path: canon.clone(),
                source,
            })?;
            if (canon_meta.dev(), canon_meta.ino()) != (pinned_meta.dev(), pinned_meta.ino()) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: root.to_path_buf(),
                    detail: "root directory changed concurrently during open_root".to_owned(),
                });
            }
            canon
        };
        #[cfg(windows)]
        let canonical = cordis_permissions_contract::windows_final_path_for_file(&dir_file)
            .map_err(|source| SafeFsError::Io {
                path: root.to_path_buf(),
                source,
            })?;
        #[cfg(not(any(unix, windows)))]
        let canonical = fs::canonicalize(root).map_err(|source| SafeFsError::Io {
            path: root.to_path_buf(),
            source,
        })?;

        Ok(Self {
            root: canonical,
            dir_file,
        })
    }

    /// Returns the canonicalized root path of this pinned directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Borrows the underlying pinned directory handle.
    #[must_use]
    pub fn as_file(&self) -> &fs::File {
        &self.dir_file
    }

    /// Verifies [`OwnershipPolicy`] against the pinned directory handle via `fstat`.
    pub fn verify_security(&self, policy: OwnershipPolicy) -> Result<(), SafeFsError> {
        verify_open_dir_security(&self.dir_file, &self.root, policy)
    }

    /// Opens a confined child subdirectory `rel` relative to this pinned handle.
    pub fn open_subdir(&self, rel: &SafeRelPath) -> Result<Self, SafeFsError> {
        #[cfg(unix)]
        {
            let (walked, child_file) = unix_impl::walk_subdir(&self.dir_file, &self.root, rel)?;
            Ok(Self {
                root: walked,
                dir_file: child_file,
            })
        }
        #[cfg(not(unix))]
        {
            fallback_impl::open_subdir(&self.root, rel)
        }
    }

    /// Creates all missing directory segments in `rel` (`0o700` on Unix) relative to this
    /// pinned handle, rejecting any symlink or non-directory collision, and returns the
    /// opened child [`ConfinedDir`].
    pub fn mkdir_all(&self, rel: &SafeRelPath) -> Result<Self, SafeFsError> {
        #[cfg(unix)]
        {
            let (walked, child_file) = unix_impl::mkdir_all(&self.dir_file, &self.root, rel)?;
            Ok(Self {
                root: walked,
                dir_file: child_file,
            })
        }
        #[cfg(not(unix))]
        {
            fallback_impl::mkdir_all(&self.root, rel)
        }
    }

    /// Opens a confined regular file `rel` read-only relative to this pinned handle.
    pub fn open_file(&self, rel: &SafeRelPath) -> Result<(PathBuf, fs::File), SafeFsError> {
        #[cfg(unix)]
        {
            unix_impl::open_file(&self.dir_file, &self.root, rel)
        }
        #[cfg(not(unix))]
        {
            fallback_impl::open_file(&self.root, rel)
        }
    }

    /// Lists valid UTF-8 direct entry names (excluding `"."` and `".."`) in deterministic
    /// sorted order directly from the pinned directory handle (`openat(fd, ".")` + `fdopendir`
    /// on Unix with an independent kernel open file description, zero path-based `fs::read_dir`).
    pub fn read_entry_names(&self) -> Result<Vec<String>, SafeFsError> {
        #[cfg(unix)]
        {
            unix_impl::read_entry_names(&self.dir_file, &self.root)
        }
        #[cfg(not(unix))]
        {
            fallback_impl::read_entry_names(&self.dir_file, &self.root)
        }
    }

    /// Opens `rel` confined under this directory and reads up to `max_bytes`.
    pub fn read_file_bounded(
        &self,
        rel: &SafeRelPath,
        max_bytes: u64,
    ) -> Result<Vec<u8>, SafeFsError> {
        let (resolved, mut file) = self.open_file(rel)?;
        read_open_file_bounded(&mut file, &resolved, max_bytes)
    }

    /// Opens `rel` confined under this directory, reads up to `max_bytes`, and validates UTF-8.
    pub fn read_file_utf8_bounded(
        &self,
        rel: &SafeRelPath,
        max_bytes: u64,
    ) -> Result<String, SafeFsError> {
        let (resolved, mut file) = self.open_file(rel)?;
        let bytes = read_open_file_bounded(&mut file, &resolved, max_bytes)?;
        String::from_utf8(bytes).map_err(|err| SafeFsError::Io {
            path: resolved,
            source: io::Error::new(io::ErrorKind::InvalidData, err),
        })
    }

    /// Confined regular-file writer: creates missing intermediate directories (`0o700` on Unix)
    /// without traversing symlinks, opens or creates the leaf with `O_NOFOLLOW` /
    /// `FILE_FLAG_OPEN_REPARSE_POINT` (rejecting live/dangling symlinks, directories, and FIFOs),
    /// truncates and writes `bytes`, and unlinks any newly created file on write/validation failure.
    pub fn write_file(
        &self,
        rel: &SafeRelPath,
        bytes: &[u8],
        unix_mode: u32,
    ) -> Result<PathBuf, SafeFsError> {
        #[cfg(unix)]
        {
            unix_impl::write_file(&self.dir_file, &self.root, rel, bytes, unix_mode)
        }
        #[cfg(not(unix))]
        {
            fallback_impl::write_file(&self.root, rel, bytes, unix_mode)
        }
    }
}

/// Opens a subdirectory `rel` confined under `root`.
pub fn open_confined_dir(
    root: &Path,
    rel: &SafeRelPath,
) -> Result<(PathBuf, fs::File), SafeFsError> {
    let sub = ConfinedDir::open_root(root)?.open_subdir(rel)?;
    Ok((sub.root, sub.dir_file))
}

/// Opens a regular file `rel` confined under `root`.
pub fn open_confined_file(
    root: &Path,
    rel: &SafeRelPath,
) -> Result<(PathBuf, fs::File), SafeFsError> {
    ConfinedDir::open_root(root)?.open_file(rel)
}

/// Creates a nested subdirectory `rel` confined under `root` (`0o700` on Unix).
pub fn mkdir_confined(root: &Path, rel: &SafeRelPath) -> Result<PathBuf, SafeFsError> {
    Ok(ConfinedDir::open_root(root)?.mkdir_all(rel)?.root)
}

/// Opens `rel` confined under `root` and reads up to `max_bytes`.
pub fn read_confined_file_bounded(
    root: &Path,
    rel: &SafeRelPath,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeFsError> {
    ConfinedDir::open_root(root)?.read_file_bounded(rel, max_bytes)
}

fn rel_path_beneath_confined_root(
    dir: &ConfinedDir,
    matched_root: &Path,
    resolved_target: &Path,
) -> Result<SafeRelPath, SafeFsError> {
    let stripped = confined_path_strip_prefix(resolved_target, dir.root())
        .or_else(|| confined_path_strip_prefix(resolved_target, matched_root))
        .ok_or_else(|| SafeFsError::SymlinkOrEscape {
            path: resolved_target.to_path_buf(),
            detail: format!("target escapes confined root `{}`", dir.root().display()),
        })?;
    let mut parts = Vec::new();
    for comp in stripped.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| SafeFsError::SymlinkOrEscape {
                    path: resolved_target.to_path_buf(),
                    detail: "non-UTF-8 path segment in confined target".to_owned(),
                })?;
                parts.push(s);
            }
            _ => {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: resolved_target.to_path_buf(),
                    detail: "forbidden traversal component in confined target".to_owned(),
                });
            }
        }
    }
    let joined = join_slash_segments(parts);
    SafeRelPath::parse(&joined).map_err(|err| SafeFsError::SymlinkOrEscape {
        path: resolved_target.to_path_buf(),
        detail: err.to_string(),
    })
}

/// Single-file-root and directory-root aware confined bounded reader.
///
/// - When `confined_path_equal(resolved_target, matched_root)`, rejects directory roots with
///   [`SafeFsError::NotRegularFile`], pins `open_dir_nofollow(parent)`, and reads the single
///   authorized regular file with `NoFollow`.
/// - Otherwise anchors `ConfinedDir::open_root(matched_root)` and reads the relative subpath.
pub fn read_confined_target_bounded(
    matched_root: &Path,
    resolved_target: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeFsError> {
    if confined_path_equal(resolved_target, matched_root) {
        #[cfg(not(unix))]
        if let Ok(meta) = fs::symlink_metadata(matched_root) {
            if is_symlink_or_reparse(&meta) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: resolved_target.to_path_buf(),
                    detail: "single-file grant root is a symbolic link or reparse point".to_owned(),
                });
            }
            if meta.is_dir() {
                return Err(SafeFsError::NotRegularFile {
                    path: resolved_target.to_path_buf(),
                });
            }
        }
        let Some(leaf_os) = resolved_target.file_name() else {
            return Err(SafeFsError::NotRegularFile {
                path: resolved_target.to_path_buf(),
            });
        };
        let parent_dir = open_dir_nofollow(effective_parent_dir(resolved_target))?;
        #[cfg(unix)]
        {
            let mut file =
                unix_impl::open_leaf_read_in_pinned_dir(&parent_dir, leaf_os, resolved_target)?;
            return read_open_file_bounded(&mut file, resolved_target, max_bytes);
        }
        #[cfg(not(unix))]
        {
            let _ = (parent_dir, leaf_os);
            return read_regular_file_bounded(resolved_target, max_bytes, SymlinkPolicy::NoFollow);
        }
    }

    let dir = ConfinedDir::open_root(matched_root)?;
    let rel = rel_path_beneath_confined_root(&dir, matched_root, resolved_target)?;
    dir.read_file_bounded(&rel, max_bytes)
}

/// UTF-8 counterpart to [`read_confined_target_bounded`].
pub fn read_confined_target_utf8_bounded(
    matched_root: &Path,
    resolved_target: &Path,
    max_bytes: u64,
) -> Result<String, SafeFsError> {
    let bytes = read_confined_target_bounded(matched_root, resolved_target, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| SafeFsError::Io {
        path: resolved_target.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, err),
    })
}

/// Single-file-root and directory-root aware confined regular-file writer.
///
/// - When `confined_path_equal(resolved_target, matched_root)`, rejects directory roots with
///   [`SafeFsError::NotRegularFile`], pins `open_dir_nofollow(parent)`, and writes the single
///   authorized leaf file without following symlinks.
/// - Otherwise anchors `ConfinedDir::open_root(matched_root)` and delegates to [`ConfinedDir::write_file`].
pub fn write_confined_target(
    matched_root: &Path,
    resolved_target: &Path,
    bytes: &[u8],
    unix_mode: u32,
) -> Result<PathBuf, SafeFsError> {
    if confined_path_equal(resolved_target, matched_root) {
        #[cfg(not(unix))]
        if let Ok(meta) = fs::symlink_metadata(matched_root) {
            if is_symlink_or_reparse(&meta) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: resolved_target.to_path_buf(),
                    detail: "single-file grant root is a symbolic link or reparse point".to_owned(),
                });
            }
            if meta.is_dir() {
                return Err(SafeFsError::NotRegularFile {
                    path: resolved_target.to_path_buf(),
                });
            }
        }
        let Some(leaf_os) = resolved_target.file_name() else {
            return Err(SafeFsError::NotRegularFile {
                path: resolved_target.to_path_buf(),
            });
        };
        let parent_dir = open_dir_nofollow(effective_parent_dir(resolved_target))?;
        #[cfg(unix)]
        {
            unix_impl::write_leaf_in_pinned_dir(
                &parent_dir,
                leaf_os,
                resolved_target,
                bytes,
                unix_mode,
            )?;
            return Ok(resolved_target.to_path_buf());
        }
        #[cfg(not(unix))]
        {
            let _ = parent_dir;
            fallback_impl::write_leaf_in_parent(
                effective_parent_dir(resolved_target),
                leaf_os,
                resolved_target,
                bytes,
                unix_mode,
            )?;
            return Ok(resolved_target.to_path_buf());
        }
    }

    let dir = ConfinedDir::open_root(matched_root)?;
    let rel = rel_path_beneath_confined_root(&dir, matched_root, resolved_target)?;
    dir.write_file(&rel, bytes, unix_mode)
}

#[cfg(unix)]
mod unix_impl {
    use std::collections::hash_map::RandomState;
    use std::ffi::{CStr, CString, OsStr};
    use std::fs;
    use std::hash::BuildHasher as _;
    use std::io::{self, Write as _};
    use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::SafeFsError;
    use crate::types::SafeRelPath;

    static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    const PRIVATE_CREATE_MODE: libc::c_uint = 0o600;

    macro_rules! or_c_flags {
        ($($f:expr),+ $(,)?) => {
            [$($f),+].into_iter().fold(0, std::ops::BitOr::bitor)
        };
    }

    pub(super) fn is_symlink_errno(err: &io::Error) -> bool {
        let Some(code) = err.raw_os_error() else {
            return false;
        };
        #[cfg(target_os = "freebsd")]
        if code == libc::EMLINK {
            return true;
        }
        #[cfg(target_os = "netbsd")]
        if code == libc::EFTYPE {
            return true;
        }
        code == libc::ELOOP
    }

    fn clear_nonblock(fd: RawFd) {
        // SAFETY: `fd` is a valid open regular-file descriptor opened with `O_NONBLOCK`.
        unsafe {
            let cur = libc::fcntl(fd, libc::F_GETFL);
            let _ = libc::fcntl(fd, libc::F_SETFL, cur & !libc::O_NONBLOCK);
        }
    }

    fn os_to_cstring(seg: &OsStr, walked: &Path) -> Result<CString, SafeFsError> {
        CString::new(seg.as_bytes()).map_err(|_| SafeFsError::SymlinkOrEscape {
            path: walked.to_path_buf(),
            detail: "interior NUL byte in path segment".to_owned(),
        })
    }

    fn open_child_dir(
        dir_fd: BorrowedFd<'_>,
        segment: &str,
        walked: &Path,
    ) -> Result<OwnedFd, SafeFsError> {
        let c_seg = os_to_cstring(OsStr::new(segment), walked)?;
        // SAFETY: `dir_fd` is a live open directory descriptor and `c_seg` is NUL-terminated.
        let next = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_seg.as_ptr(),
                or_c_flags!(
                    libc::O_RDONLY,
                    libc::O_DIRECTORY,
                    libc::O_NOFOLLOW,
                    libc::O_CLOEXEC
                ),
            )
        };
        if next.is_negative() {
            let err = io::Error::last_os_error();
            if is_symlink_errno(&err)
                || (err.raw_os_error() == Some(libc::ENOTDIR)
                    && check_is_symlink_at(dir_fd.as_raw_fd(), &c_seg))
            {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: walked.to_path_buf(),
                    detail: "intermediate segment is a symbolic link".to_owned(),
                });
            }
            if err.raw_os_error() == Some(libc::ENOTDIR) {
                return Err(SafeFsError::NotDirectory {
                    path: walked.to_path_buf(),
                });
            }
            return Err(SafeFsError::Io {
                path: walked.to_path_buf(),
                source: err,
            });
        }
        // SAFETY: `next >= 0` is a freshly opened owned descriptor from `openat`.
        Ok(unsafe { OwnedFd::from_raw_fd(next) })
    }

    fn check_is_symlink_at(dir_raw_fd: RawFd, c_name: &CStr) -> bool {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_raw_fd` is a valid directory fd and `c_name` is NUL-terminated.
        let rc = unsafe {
            libc::fstatat(
                dir_raw_fd,
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        rc == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
    }

    pub(super) fn walk_subdir(
        root_file: &fs::File,
        root_path: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        use std::os::fd::AsFd as _;

        let mut walked = root_path.to_path_buf();
        let mut current: Option<OwnedFd> = None;
        for seg in rel.segments() {
            walked.push(seg);
            let parent_fd = match &current {
                Some(fd) => fd.as_fd(),
                None => root_file.as_fd(),
            };
            current = Some(open_child_dir(parent_fd, seg, &walked)?);
        }
        let owned = current.expect("SafeRelPath always contains at least one segment");
        Ok((walked, fs::File::from(owned)))
    }

    pub(super) fn mkdir_all(
        root_file: &fs::File,
        root_path: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        use std::os::fd::AsFd as _;

        let mut walked = root_path.to_path_buf();
        let mut current: Option<OwnedFd> = None;
        for seg in rel.segments() {
            walked.push(seg);
            let parent_fd = match &current {
                Some(fd) => fd.as_fd(),
                None => root_file.as_fd(),
            };
            let c_seg = os_to_cstring(OsStr::new(seg), &walked)?;
            // SAFETY: `parent_fd` is a live directory descriptor and `c_seg` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_seg.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(SafeFsError::Io {
                        path: walked,
                        source: err,
                    });
                }
            }
            current = Some(open_child_dir(parent_fd, seg, &walked)?);
        }
        let owned = current.expect("SafeRelPath always contains at least one segment");
        Ok((walked, fs::File::from(owned)))
    }

    pub(super) fn open_leaf_read_in_pinned_dir(
        parent_file: &fs::File,
        leaf_os: &OsStr,
        leaf_path: &Path,
    ) -> Result<fs::File, SafeFsError> {
        let c_leaf = os_to_cstring(leaf_os, leaf_path)?;
        // SAFETY: `parent_file` is a valid directory fd and `c_leaf` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                parent_file.as_raw_fd(),
                c_leaf.as_ptr(),
                or_c_flags!(
                    libc::O_RDONLY,
                    libc::O_NOFOLLOW,
                    libc::O_NONBLOCK,
                    libc::O_CLOEXEC
                ),
            )
        };
        if fd.is_negative() {
            let err = io::Error::last_os_error();
            if is_symlink_errno(&err) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: leaf_path.to_path_buf(),
                    detail: "leaf entry is a symbolic link".to_owned(),
                });
            }
            return Err(SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source: err,
            });
        }
        // SAFETY: `fd >= 0` is a freshly opened owned descriptor from `openat`.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: leaf_path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(SafeFsError::NotRegularFile {
                path: leaf_path.to_path_buf(),
            });
        }
        clear_nonblock(file.as_raw_fd());
        Ok(file)
    }

    pub(super) fn open_file(
        root_file: &fs::File,
        root_path: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        use std::os::fd::AsFd as _;

        let mut segs = rel.segments();
        let leaf = segs
            .next_back()
            .expect("SafeRelPath always contains at least one segment");

        let mut walked = root_path.to_path_buf();
        let mut current: Option<OwnedFd> = None;
        for seg in segs {
            walked.push(seg);
            let parent_fd = match &current {
                Some(fd) => fd.as_fd(),
                None => root_file.as_fd(),
            };
            current = Some(open_child_dir(parent_fd, seg, &walked)?);
        }

        walked.push(leaf);
        let parent_file_owned = current.map(fs::File::from);
        let parent_ref = parent_file_owned.as_ref().unwrap_or(root_file);
        let file = open_leaf_read_in_pinned_dir(parent_ref, OsStr::new(leaf), &walked)?;
        Ok((walked, file))
    }

    fn reset_errno() {
        #[cfg(target_os = "linux")]
        // SAFETY: Thread-local `errno` pointer provided by glibc/musl.
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
        // SAFETY: Thread-local `errno` pointer provided by Darwin/FreeBSD libc.
        unsafe {
            *libc::__error() = 0;
        }
        #[cfg(target_os = "netbsd")]
        // SAFETY: Thread-local `errno` pointer provided by NetBSD libc.
        unsafe {
            *libc::__errno() = 0;
        }
    }

    pub(super) fn read_entry_names(
        dir_file: &fs::File,
        dir_path: &Path,
    ) -> Result<Vec<String>, SafeFsError> {
        // SAFETY: `dir_file` is a valid open directory fd; `openat(fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC)`
        // resolves directly on the pinned directory inode (zero path TOCTOU) while allocating an
        // independent kernel open file description (`f_pos = 0`) so concurrent `&ConfinedDir`
        // callers never race on shared directory seek offsets.
        let stream_fd = unsafe {
            libc::openat(
                dir_file.as_raw_fd(),
                c".".as_ptr(),
                or_c_flags!(libc::O_RDONLY, libc::O_DIRECTORY, libc::O_CLOEXEC),
            )
        };
        if stream_fd.is_negative() {
            return Err(SafeFsError::Io {
                path: dir_path.to_path_buf(),
                source: io::Error::last_os_error(),
            });
        }
        // SAFETY: `stream_fd` ownership passes to `DIR*` on non-null return.
        let dirp = unsafe { libc::fdopendir(stream_fd) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed so `stream_fd` is still owned by us.
            unsafe {
                let _ = libc::close(stream_fd);
            }
            return Err(SafeFsError::Io {
                path: dir_path.to_path_buf(),
                source: err,
            });
        }

        struct DirStreamGuard(*mut libc::DIR);
        impl Drop for DirStreamGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` is a valid `DIR*` returned by `fdopendir`.
                unsafe {
                    let _ = libc::closedir(self.0);
                }
            }
        }
        let _guard = DirStreamGuard(dirp);

        let mut names = Vec::new();
        loop {
            reset_errno();
            // SAFETY: `dirp` is exclusively owned by this stack frame.
            let entry_ptr = unsafe { libc::readdir(dirp) };
            if entry_ptr.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(SafeFsError::Io {
                        path: dir_path.to_path_buf(),
                        source: err,
                    });
                }
                break;
            }
            // SAFETY: `entry_ptr` points to a valid `dirent` with NUL-terminated `d_name`.
            let c_name = unsafe { CStr::from_ptr((*entry_ptr).d_name.as_ptr()) };
            let bytes = c_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if let Ok(utf8) = std::str::from_utf8(bytes) {
                names.push(utf8.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    pub(super) fn open_advisory_lock_in_pinned_dir(
        parent_file: &fs::File,
        leaf_os: &OsStr,
        leaf_path: &Path,
    ) -> Result<fs::File, SafeFsError> {
        let c_leaf = os_to_cstring(leaf_os, leaf_path)?;
        let parent_raw = parent_file.as_raw_fd();

        // SAFETY: `parent_raw` is a live directory fd and `c_leaf` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                parent_raw,
                c_leaf.as_ptr(),
                or_c_flags!(
                    libc::O_RDWR,
                    libc::O_CREAT,
                    libc::O_EXCL,
                    libc::O_NOFOLLOW,
                    libc::O_CLOEXEC
                ),
                PRIVATE_CREATE_MODE,
            )
        };
        if !fd.is_negative() {
            // SAFETY: `fd >= 0` is a freshly created regular-file descriptor owned by us.
            return Ok(unsafe { fs::File::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source: err,
            });
        }

        // SAFETY: `parent_raw` is a live directory fd; opening without `O_CREAT` and with
        // `O_NOFOLLOW | O_NONBLOCK` rejects both live and dangling symlinks and avoids FIFO hangs.
        let existing_fd = unsafe {
            libc::openat(
                parent_raw,
                c_leaf.as_ptr(),
                or_c_flags!(
                    libc::O_RDWR,
                    libc::O_NOFOLLOW,
                    libc::O_NONBLOCK,
                    libc::O_CLOEXEC
                ),
            )
        };
        if existing_fd.is_negative() {
            let open_err = io::Error::last_os_error();
            if is_symlink_errno(&open_err) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: leaf_path.to_path_buf(),
                    detail: "advisory lock file is a symbolic link".to_owned(),
                });
            }
            if open_err.raw_os_error() == Some(libc::EISDIR) {
                return Err(SafeFsError::NotRegularFile {
                    path: leaf_path.to_path_buf(),
                });
            }
            return Err(SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source: open_err,
            });
        }
        // SAFETY: `existing_fd >= 0` is a freshly opened owned descriptor from `openat`.
        let file = unsafe { fs::File::from_raw_fd(existing_fd) };
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: leaf_path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(SafeFsError::NotRegularFile {
                path: leaf_path.to_path_buf(),
            });
        }
        clear_nonblock(file.as_raw_fd());
        Ok(file)
    }

    pub(super) fn write_leaf_in_pinned_dir(
        parent_file: &fs::File,
        leaf_os: &OsStr,
        leaf_path: &Path,
        bytes: &[u8],
        unix_mode: u32,
    ) -> Result<(), SafeFsError> {
        let c_leaf = os_to_cstring(leaf_os, leaf_path)?;
        let parent_raw = parent_file.as_raw_fd();

        // First attempt atomic exclusive creation (`O_CREAT | O_EXCL | O_NOFOLLOW`) with private 0o600 mode
        // before `fchmod` applies the exact `unix_mode`.
        // SAFETY: `parent_raw` is a valid directory fd and `c_leaf` is NUL-terminated.
        let mut fd = unsafe {
            libc::openat(
                parent_raw,
                c_leaf.as_ptr(),
                or_c_flags!(
                    libc::O_WRONLY,
                    libc::O_CREAT,
                    libc::O_EXCL,
                    libc::O_NOFOLLOW,
                    libc::O_CLOEXEC
                ),
                PRIVATE_CREATE_MODE,
            )
        };
        let created_new = if !fd.is_negative() {
            true
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(SafeFsError::Io {
                    path: leaf_path.to_path_buf(),
                    source: err,
                });
            }
            // Existing entry: open WITHOUT `O_CREAT` and WITH `O_NOFOLLOW | O_NONBLOCK`
            // so both live AND dangling symlinks fail with `ELOOP` and FIFOs never block!
            // SAFETY: `parent_raw` is a valid directory fd and `c_leaf` is NUL-terminated.
            fd = unsafe {
                libc::openat(
                    parent_raw,
                    c_leaf.as_ptr(),
                    or_c_flags!(
                        libc::O_WRONLY,
                        libc::O_NOFOLLOW,
                        libc::O_NONBLOCK,
                        libc::O_CLOEXEC
                    ),
                )
            };
            if fd.is_negative() {
                let open_err = io::Error::last_os_error();
                if is_symlink_errno(&open_err) {
                    return Err(SafeFsError::SymlinkOrEscape {
                        path: leaf_path.to_path_buf(),
                        detail: "refusing to write through symbolic link".to_owned(),
                    });
                }
                if open_err.raw_os_error() == Some(libc::EISDIR) {
                    return Err(SafeFsError::NotRegularFile {
                        path: leaf_path.to_path_buf(),
                    });
                }
                return Err(SafeFsError::Io {
                    path: leaf_path.to_path_buf(),
                    source: open_err,
                });
            }
            false
        };

        // SAFETY: `fd >= 0` is a freshly opened owned descriptor from `openat`.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        let write_outcome = (|| -> Result<(), SafeFsError> {
            let meta = file.metadata().map_err(|source| SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source,
            })?;
            if !meta.is_file() {
                return Err(SafeFsError::NotRegularFile {
                    path: leaf_path.to_path_buf(),
                });
            }
            clear_nonblock(file.as_raw_fd());
            if created_new {
                // SAFETY: `file` is a live open regular-file descriptor.
                let rc =
                    unsafe { libc::fchmod(file.as_raw_fd(), (unix_mode & 0o777) as libc::mode_t) };
                if rc != 0 {
                    return Err(SafeFsError::Io {
                        path: leaf_path.to_path_buf(),
                        source: io::Error::last_os_error(),
                    });
                }
            }
            file.set_len(0).map_err(|source| SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source,
            })?;
            file.write_all(bytes).map_err(|source| SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source,
            })?;
            Ok(())
        })();

        if let Err(err) = write_outcome {
            drop(file);
            if created_new {
                // SAFETY: `parent_raw` is valid and `c_leaf` is NUL-terminated.
                unsafe {
                    let _ = libc::unlinkat(parent_raw, c_leaf.as_ptr(), 0);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn write_file(
        root_file: &fs::File,
        root_path: &Path,
        rel: &SafeRelPath,
        bytes: &[u8],
        unix_mode: u32,
    ) -> Result<PathBuf, SafeFsError> {
        use std::os::fd::AsFd as _;

        let mut segs = rel.segments();
        let leaf = segs
            .next_back()
            .expect("SafeRelPath always contains at least one segment");

        let mut walked = root_path.to_path_buf();
        let mut current: Option<OwnedFd> = None;
        for seg in segs {
            walked.push(seg);
            let parent_fd = match &current {
                Some(fd) => fd.as_fd(),
                None => root_file.as_fd(),
            };
            let c_seg = os_to_cstring(OsStr::new(seg), &walked)?;
            // SAFETY: `parent_fd` is a valid directory descriptor and `c_seg` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_seg.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(SafeFsError::Io {
                        path: walked,
                        source: err,
                    });
                }
            }
            current = Some(open_child_dir(parent_fd, seg, &walked)?);
        }

        walked.push(leaf);
        let parent_file_owned = current.map(fs::File::from);
        let parent_ref = parent_file_owned.as_ref().unwrap_or(root_file);
        write_leaf_in_pinned_dir(parent_ref, OsStr::new(leaf), &walked, bytes, unix_mode)?;
        Ok(walked)
    }

    pub(super) fn write_file_atomic_in_pinned_dir(
        parent_file: &fs::File,
        leaf_os: &OsStr,
        dest_path: &Path,
        bytes: &[u8],
        unix_mode: u32,
    ) -> Result<(), SafeFsError> {
        let c_leaf = os_to_cstring(leaf_os, dest_path)?;
        let parent_raw = parent_file.as_raw_fd();

        let pid = std::process::id();
        let mut staged = None;
        for _ in 0..64 {
            let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let rand_token = RandomState::new().hash_one((pid, seq));
            let tmp_name = format!(".cordis-atomic-{pid}-{rand_token:016x}.tmp");
            let c_tmp = CString::new(tmp_name.into_bytes()).expect("ASCII temp filename");
            // SAFETY: `parent_raw` is valid and `c_tmp` is NUL-terminated.
            let fd = unsafe {
                libc::openat(
                    parent_raw,
                    c_tmp.as_ptr(),
                    or_c_flags!(
                        libc::O_WRONLY,
                        libc::O_CREAT,
                        libc::O_EXCL,
                        libc::O_NOFOLLOW,
                        libc::O_CLOEXEC
                    ),
                    PRIVATE_CREATE_MODE,
                )
            };
            if !fd.is_negative() {
                // SAFETY: `fd >= 0` is a freshly opened owned descriptor from `openat`.
                staged = Some((c_tmp, unsafe { fs::File::from_raw_fd(fd) }));
                break;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(SafeFsError::Io {
                path: dest_path.to_path_buf(),
                source: err,
            });
        }
        let Some((c_tmp, mut tmp_file)) = staged else {
            return Err(SafeFsError::Io {
                path: dest_path.to_path_buf(),
                source: io::Error::from(io::ErrorKind::AlreadyExists),
            });
        };

        let stage_res = (|| -> Result<(), SafeFsError> {
            // SAFETY: `tmp_file` is a live open regular-file descriptor; `fchmod` bypasses `umask`.
            let chmod_rc =
                unsafe { libc::fchmod(tmp_file.as_raw_fd(), (unix_mode & 0o777) as libc::mode_t) };
            if chmod_rc != 0 {
                return Err(SafeFsError::Io {
                    path: dest_path.to_path_buf(),
                    source: io::Error::last_os_error(),
                });
            }
            tmp_file
                .write_all(bytes)
                .map_err(|source| SafeFsError::Io {
                    path: dest_path.to_path_buf(),
                    source,
                })?;
            tmp_file.sync_all().map_err(|source| SafeFsError::Io {
                path: dest_path.to_path_buf(),
                source,
            })?;
            // Re-check destination leaf right before `renameat` to refuse replacing a directory or symlink.
            let mut pre_st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `parent_raw` is valid and `c_leaf` is NUL-terminated.
            let pre_rc = unsafe {
                libc::fstatat(
                    parent_raw,
                    c_leaf.as_ptr(),
                    &mut pre_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if pre_rc == 0 {
                let ftype = pre_st.st_mode & libc::S_IFMT;
                if ftype == libc::S_IFLNK {
                    return Err(SafeFsError::SymlinkOrEscape {
                        path: dest_path.to_path_buf(),
                        detail: "refusing to atomically overwrite symbolic link".to_owned(),
                    });
                }
                if ftype == libc::S_IFDIR {
                    return Err(SafeFsError::NotRegularFile {
                        path: dest_path.to_path_buf(),
                    });
                }
            }
            // SAFETY: Both `c_tmp` and `c_leaf` are relative to the pinned `parent_raw` directory fd.
            let ren_rc =
                unsafe { libc::renameat(parent_raw, c_tmp.as_ptr(), parent_raw, c_leaf.as_ptr()) };
            if ren_rc != 0 {
                return Err(SafeFsError::Io {
                    path: dest_path.to_path_buf(),
                    source: io::Error::last_os_error(),
                });
            }
            // `renameat` has committed the atomic replacement; flush parent directory entry
            // best-effort without reporting a false failure after commit.
            let _ = parent_file.sync_all();
            Ok(())
        })();

        drop(tmp_file);
        if let Err(err) = stage_res {
            // SAFETY: `parent_raw` is valid and `c_tmp` is NUL-terminated.
            unsafe {
                let _ = libc::unlinkat(parent_raw, c_tmp.as_ptr(), 0);
            }
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod fallback_impl {
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{self, Write as _};
    use std::path::{Path, PathBuf};

    use super::{
        ConfinedDir, SafeFsError, SymlinkPolicy, confined_path_starts_with, create_private_dir,
        is_symlink_or_reparse, open_dir_nofollow, open_regular_file,
    };
    use crate::types::SafeRelPath;

    fn reject_if_symlink_or_reparse(path: &Path) -> Result<(), SafeFsError> {
        let meta = fs::symlink_metadata(path).map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if is_symlink_or_reparse(&meta) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: path.to_path_buf(),
                detail: "refusing to traverse symbolic link or reparse point".to_owned(),
            });
        }
        Ok(())
    }

    pub(super) fn open_subdir(root: &Path, rel: &SafeRelPath) -> Result<ConfinedDir, SafeFsError> {
        let mut walked = root.to_path_buf();
        for seg in rel.segments() {
            walked.push(seg);
            reject_if_symlink_or_reparse(&walked)?;
        }
        let dir_file = open_dir_nofollow(&walked)?;
        #[cfg(windows)]
        let resolved = cordis_permissions_contract::windows_final_path_for_file(&dir_file)
            .map_err(|source| SafeFsError::Io {
                path: walked.clone(),
                source,
            })?;
        #[cfg(not(windows))]
        let resolved = fs::canonicalize(&walked).map_err(|source| SafeFsError::Io {
            path: walked.clone(),
            source,
        })?;
        if !confined_path_starts_with(&resolved, root) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: resolved,
                detail: "resolved directory escapes confined root".to_owned(),
            });
        }
        Ok(ConfinedDir {
            root: resolved,
            dir_file,
        })
    }

    pub(super) fn mkdir_all(root: &Path, rel: &SafeRelPath) -> Result<ConfinedDir, SafeFsError> {
        let mut walked = root.to_path_buf();
        for seg in rel.segments() {
            walked.push(seg);
            match fs::symlink_metadata(&walked) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) {
                        return Err(SafeFsError::SymlinkOrEscape {
                            path: walked,
                            detail: "intermediate directory is a symbolic link or reparse point"
                                .to_owned(),
                        });
                    }
                    if !meta.is_dir() {
                        return Err(SafeFsError::NotDirectory { path: walked });
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if let Err(create_err) = create_private_dir(&walked)
                        && create_err.kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(SafeFsError::Io {
                            path: walked,
                            source: create_err,
                        });
                    }
                    let _ = open_dir_nofollow(&walked)?;
                }
                Err(source) => {
                    return Err(SafeFsError::Io {
                        path: walked,
                        source,
                    });
                }
            }
        }
        open_subdir(root, rel)
    }

    pub(super) fn open_file(
        root: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        let mut walked = root.to_path_buf();
        let mut segs = rel.segments();
        let leaf = segs
            .next_back()
            .expect("SafeRelPath always contains at least one segment");
        for seg in segs {
            walked.push(seg);
            let _ = open_dir_nofollow(&walked)?;
        }
        walked.push(leaf);
        let file = open_regular_file(&walked, SymlinkPolicy::NoFollow)?;
        #[cfg(windows)]
        let resolved =
            cordis_permissions_contract::windows_final_path_for_file(&file).map_err(|source| {
                SafeFsError::Io {
                    path: walked.clone(),
                    source,
                }
            })?;
        #[cfg(not(windows))]
        let resolved = fs::canonicalize(&walked).map_err(|source| SafeFsError::Io {
            path: walked.clone(),
            source,
        })?;
        if !confined_path_starts_with(&resolved, root) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: resolved,
                detail: "resolved file escapes confined root".to_owned(),
            });
        }
        Ok((resolved, file))
    }

    pub(super) fn read_entry_names(
        _dir_file: &fs::File,
        dir_path: &Path,
    ) -> Result<Vec<String>, SafeFsError> {
        let entries = fs::read_dir(dir_path).map_err(|source| SafeFsError::Io {
            path: dir_path.to_path_buf(),
            source,
        })?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| SafeFsError::Io {
                path: dir_path.to_path_buf(),
                source,
            })?;
            if let Ok(utf8) = entry.file_name().into_string() {
                names.push(utf8);
            }
        }
        names.sort();
        Ok(names)
    }

    #[cfg(windows)]
    fn cleanup_newly_created_windows_file(file: fs::File, leaf_path: &Path) {
        use std::os::windows::io::AsRawHandle as _;

        #[repr(C)]
        struct FileDispositionInfo {
            delete_file: u8,
        }
        const FILE_DISPOSITION_INFO_CLASS: u32 = 4;
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                h_file: *mut std::ffi::c_void,
                file_information_class: u32,
                lp_file_information: *const std::ffi::c_void,
                dw_buffer_size: u32,
            ) -> i32;
        }

        let info = FileDispositionInfo { delete_file: 1 };
        // SAFETY: `file` is an open Win32 file handle and `info` matches `FILE_DISPOSITION_INFO`.
        let rc = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FILE_DISPOSITION_INFO_CLASS,
                (&raw const info).cast(),
                std::mem::size_of::<FileDispositionInfo>() as u32,
            )
        };
        drop(file);
        if rc == 0 {
            let _ = fs::remove_file(leaf_path);
        }
    }

    pub(super) fn write_leaf_in_parent(
        confined_root: &Path,
        leaf_os: &OsStr,
        leaf_path: &Path,
        bytes: &[u8],
        unix_mode: u32,
    ) -> Result<(), SafeFsError> {
        let _ = (leaf_os, unix_mode);
        let mut create_opts = fs::OpenOptions::new();
        create_opts.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            create_opts.custom_flags(cordis_permissions_contract::WIN_FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let (mut file, created_new) = match create_opts.open(leaf_path) {
            Ok(f) => (f, true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let mut open_opts = fs::OpenOptions::new();
                open_opts.write(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    open_opts.custom_flags(
                        cordis_permissions_contract::WIN_FILE_FLAG_OPEN_REPARSE_POINT,
                    );
                }
                let f = open_opts.open(leaf_path).map_err(|source| {
                    if let Ok(sym_meta) = fs::symlink_metadata(leaf_path) {
                        if is_symlink_or_reparse(&sym_meta) {
                            return SafeFsError::SymlinkOrEscape {
                                path: leaf_path.to_path_buf(),
                                detail: "refusing to write through symbolic link or reparse point"
                                    .to_owned(),
                            };
                        }
                        if sym_meta.is_dir() {
                            return SafeFsError::NotRegularFile {
                                path: leaf_path.to_path_buf(),
                            };
                        }
                    }
                    SafeFsError::Io {
                        path: leaf_path.to_path_buf(),
                        source,
                    }
                })?;
                (f, false)
            }
            Err(source) => {
                return Err(SafeFsError::Io {
                    path: leaf_path.to_path_buf(),
                    source,
                });
            }
        };

        let check_and_write = (|| -> Result<(), SafeFsError> {
            let meta = file.metadata().map_err(|source| SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source,
            })?;
            if is_symlink_or_reparse(&meta) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: leaf_path.to_path_buf(),
                    detail: "refusing to write through reparse point".to_owned(),
                });
            }
            if !meta.is_file() {
                return Err(SafeFsError::NotRegularFile {
                    path: leaf_path.to_path_buf(),
                });
            }
            #[cfg(windows)]
            {
                let final_path = cordis_permissions_contract::windows_final_path_for_file(&file)
                    .map_err(|source| SafeFsError::Io {
                        path: leaf_path.to_path_buf(),
                        source,
                    })?;
                if !confined_path_starts_with(&final_path, confined_root) {
                    return Err(SafeFsError::SymlinkOrEscape {
                        path: final_path,
                        detail: "opened file handle escaped confined root".to_owned(),
                    });
                }
            }
            #[cfg(not(windows))]
            let _ = confined_root;

            file.set_len(0).map_err(|source| SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source,
            })?;
            file.write_all(bytes).map_err(|source| SafeFsError::Io {
                path: leaf_path.to_path_buf(),
                source,
            })?;
            Ok(())
        })();

        if let Err(err) = check_and_write {
            if created_new {
                #[cfg(windows)]
                cleanup_newly_created_windows_file(file, leaf_path);
                #[cfg(not(windows))]
                {
                    drop(file);
                    let _ = fs::remove_file(leaf_path);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn write_file(
        root: &Path,
        rel: &SafeRelPath,
        bytes: &[u8],
        unix_mode: u32,
    ) -> Result<PathBuf, SafeFsError> {
        let mut segs = rel.segments();
        let leaf = segs
            .next_back()
            .expect("SafeRelPath always contains at least one segment");
        let parent_parts: Vec<&str> = segs.collect();
        let parent_root = if parent_parts.is_empty() {
            root.to_path_buf()
        } else {
            let parent_rel = SafeRelPath::parse(&parent_parts.join("/")).map_err(|e| {
                SafeFsError::SymlinkOrEscape {
                    path: root.to_path_buf(),
                    detail: e.to_string(),
                }
            })?;
            mkdir_all(root, &parent_rel)?.root
        };
        let leaf_path = parent_root.join(leaf);
        write_leaf_in_parent(root, OsStr::new(leaf), &leaf_path, bytes, unix_mode)?;
        Ok(leaf_path)
    }
}
