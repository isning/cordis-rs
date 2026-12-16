//! Confined, TOCTOU-resistant filesystem helpers backed by `libc` on Unix.
//!
//! Replaces hand-written per-platform syscall/flag tables and `symlink_metadata`
//! pre-checks with segment-by-segment `openat(..., O_NOFOLLOW | O_CLOEXEC)` and
//! `fstat` verification on already-opened file descriptors.

use std::fs::{self, DirBuilder};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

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
///
/// On non-Unix platforms this checks that `file` is accessible and returns `Ok(())`.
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

/// Opens a subdirectory `rel` confined under `root`, rejecting any symbolic link
/// along every path segment via `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`.
pub fn open_confined_dir(
    root: &Path,
    rel: &SafeRelPath,
) -> Result<(PathBuf, fs::File), SafeFsError> {
    #[cfg(unix)]
    {
        unix_impl::open_confined_dir(root, rel)
    }
    #[cfg(not(unix))]
    {
        fallback_impl::open_confined_dir(root, rel)
    }
}

/// Opens a regular file `rel` confined under `root`, walking every parent segment
/// with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and opening the leaf with
/// `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
pub fn open_confined_file(
    root: &Path,
    rel: &SafeRelPath,
) -> Result<(PathBuf, fs::File), SafeFsError> {
    #[cfg(unix)]
    {
        unix_impl::open_confined_file(root, rel)
    }
    #[cfg(not(unix))]
    {
        fallback_impl::open_confined_file(root, rel)
    }
}

/// Creates a nested subdirectory `rel` confined under `root` with mode `0o700` on Unix,
/// verifying every intermediate and final segment is a real directory (not a symlink).
pub fn mkdir_confined(root: &Path, rel: &SafeRelPath) -> Result<PathBuf, SafeFsError> {
    #[cfg(unix)]
    {
        unix_impl::mkdir_confined(root, rel)
    }
    #[cfg(not(unix))]
    {
        fallback_impl::mkdir_confined(root, rel)
    }
}

/// Opens a single file path read-only without following symlinks and without blocking on FIFOs,
/// verifying via `fstat` that the opened descriptor is a regular file.
pub fn open_regular_file_nofollow(path: &Path) -> Result<fs::File, SafeFsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        let file = opts.open(path).map_err(|source| {
            if unix_impl::is_symlink_errno(&source) {
                SafeFsError::SymlinkOrEscape {
                    path: path.to_path_buf(),
                    detail: "refusing to follow symbolic link".to_owned(),
                }
            } else {
                SafeFsError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(SafeFsError::NotRegularFile {
                path: path.to_path_buf(),
            });
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        fallback_impl::open_regular_file_nofollow(path)
    }
}

/// Reads an already-opened regular file up to `max_bytes`, failing closed with
/// [`SafeFsError::TooLarge`] if the file exceeds `max_bytes`.
pub fn read_open_file_bounded(
    file: &mut fs::File,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeFsError> {
    let meta = file.metadata().map_err(|source| SafeFsError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(SafeFsError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    if meta.len() > max_bytes {
        return Err(SafeFsError::TooLarge {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(SafeFsError::TooLarge {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    Ok(buf)
}

/// Opens `rel` confined under `root` and reads up to `max_bytes`.
pub fn read_confined_file_bounded(
    root: &Path,
    rel: &SafeRelPath,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeFsError> {
    let (resolved, mut file) = open_confined_file(root, rel)?;
    read_open_file_bounded(&mut file, &resolved, max_bytes)
}

/// Opens `path` with `O_NOFOLLOW` and reads up to `max_bytes`.
pub fn read_regular_file_bounded_nofollow(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, SafeFsError> {
    let mut file = open_regular_file_nofollow(path)?;
    read_open_file_bounded(&mut file, path, max_bytes)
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

/// Recursively creates private directories (`0o700` on Unix).
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(unix)]
mod unix_impl {
    use std::ffi::CString;
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::{Path, PathBuf};

    use super::SafeFsError;
    use crate::types::SafeRelPath;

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

    fn open_root_dir(root: &Path) -> Result<(PathBuf, OwnedFd), SafeFsError> {
        let canonical = fs::canonicalize(root).map_err(|source| SafeFsError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(&canonical)
            .map_err(|source| SafeFsError::Io {
                path: canonical.clone(),
                source,
            })?;
        Ok((canonical, OwnedFd::from(file)))
    }

    fn open_child_dir(
        dir_fd: &OwnedFd,
        segment: &str,
        walked: &Path,
    ) -> Result<OwnedFd, SafeFsError> {
        let c_seg = CString::new(segment.as_bytes()).map_err(|_| SafeFsError::SymlinkOrEscape {
            path: walked.to_path_buf(),
            detail: "interior NUL byte in path segment".to_owned(),
        })?;
        // SAFETY: `dir_fd` is a valid open directory descriptor and `c_seg` is a
        // NUL-terminated path segment.
        let next = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            let err = io::Error::last_os_error();
            if is_symlink_errno(&err)
                || (err.raw_os_error() == Some(libc::ENOTDIR)
                    && fs::symlink_metadata(walked).is_ok_and(|m| m.file_type().is_symlink()))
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

    pub(super) fn open_confined_dir(
        root: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        let (mut walked, mut dir_fd) = open_root_dir(root)?;
        for seg in rel.segments() {
            walked.push(seg);
            dir_fd = open_child_dir(&dir_fd, seg, &walked)?;
        }
        Ok((walked, fs::File::from(dir_fd)))
    }

    pub(super) fn open_confined_file(
        root: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        let (mut walked, mut dir_fd) = open_root_dir(root)?;
        let segments: Vec<&str> = rel.segments().collect();
        let (leaf, parents) = segments
            .split_last()
            .expect("SafeRelPath always has at least one segment");
        for &seg in parents {
            walked.push(seg);
            dir_fd = open_child_dir(&dir_fd, seg, &walked)?;
        }

        walked.push(leaf);
        let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| SafeFsError::SymlinkOrEscape {
            path: walked.clone(),
            detail: "interior NUL byte in filename".to_owned(),
        })?;
        // SAFETY: `dir_fd` is a valid open directory descriptor and `c_leaf` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_leaf.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if is_symlink_errno(&err) {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: walked,
                    detail: "leaf entry is a symbolic link".to_owned(),
                });
            }
            return Err(SafeFsError::Io {
                path: walked,
                source: err,
            });
        }
        // SAFETY: `fd >= 0` is a freshly opened owned descriptor from `openat`.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: walked.clone(),
            source,
        })?;
        if !meta.is_file() {
            return Err(SafeFsError::NotRegularFile { path: walked });
        }
        Ok((walked, file))
    }

    pub(super) fn mkdir_confined(root: &Path, rel: &SafeRelPath) -> Result<PathBuf, SafeFsError> {
        let (mut walked, mut dir_fd) = open_root_dir(root)?;
        for seg in rel.segments() {
            walked.push(seg);
            let c_seg = CString::new(seg.as_bytes()).map_err(|_| SafeFsError::SymlinkOrEscape {
                path: walked.clone(),
                detail: "interior NUL byte in directory name".to_owned(),
            })?;
            // SAFETY: `dir_fd` is an open directory descriptor and `c_seg` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), c_seg.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(SafeFsError::Io {
                        path: walked,
                        source: err,
                    });
                }
            }
            dir_fd = open_child_dir(&dir_fd, seg, &walked)?;
        }
        Ok(walked)
    }
}

#[cfg(not(unix))]
mod fallback_impl {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{SafeFsError, create_private_dir};
    use crate::types::SafeRelPath;

    fn reject_if_symlink_or_reparse(path: &Path) -> Result<(), SafeFsError> {
        let meta = fs::symlink_metadata(path).map_err(|source| SafeFsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        #[cfg(windows)]
        let is_reparse = {
            use std::os::windows::fs::MetadataExt as _;
            (meta.file_attributes() & 0x0400) != 0
        };
        #[cfg(not(windows))]
        let is_reparse = false;
        if meta.file_type().is_symlink() || is_reparse {
            return Err(SafeFsError::SymlinkOrEscape {
                path: path.to_path_buf(),
                detail: "refusing to traverse symbolic link or reparse point".to_owned(),
            });
        }
        Ok(())
    }

    pub(super) fn open_regular_file_nofollow(path: &Path) -> Result<fs::File, SafeFsError> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            let file = opts.open(path).map_err(|source| SafeFsError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let meta = file.metadata().map_err(|source| SafeFsError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: path.to_path_buf(),
                    detail: "refusing to follow reparse point".to_owned(),
                });
            }
            if !meta.is_file() {
                return Err(SafeFsError::NotRegularFile {
                    path: path.to_path_buf(),
                });
            }
            return Ok(file);
        }
        #[cfg(not(windows))]
        {
            reject_if_symlink_or_reparse(path)?;
            let file = opts.open(path).map_err(|source| SafeFsError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let meta = file.metadata().map_err(|source| SafeFsError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if !meta.is_file() {
                return Err(SafeFsError::NotRegularFile {
                    path: path.to_path_buf(),
                });
            }
            Ok(file)
        }
    }

    pub(super) fn open_confined_dir(
        root: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        let canonical_root = fs::canonicalize(root).map_err(|source| SafeFsError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let mut walked = canonical_root.clone();
        for seg in rel.segments() {
            walked.push(seg);
            reject_if_symlink_or_reparse(&walked)?;
        }
        let resolved = fs::canonicalize(&walked).map_err(|source| SafeFsError::Io {
            path: walked.clone(),
            source,
        })?;
        if !resolved.starts_with(&canonical_root) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: resolved,
                detail: "resolved directory escapes root".to_owned(),
            });
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT opens the directory
            // handle itself without following NTFS junctions or directory symlinks.
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = opts.open(&resolved).map_err(|source| SafeFsError::Io {
            path: resolved.clone(),
            source,
        })?;
        let meta = file.metadata().map_err(|source| SafeFsError::Io {
            path: resolved.clone(),
            source,
        })?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(SafeFsError::SymlinkOrEscape {
                    path: resolved,
                    detail: "refusing to follow reparse point".to_owned(),
                });
            }
        }
        if !meta.is_dir() {
            return Err(SafeFsError::NotDirectory { path: resolved });
        }
        Ok((resolved, file))
    }

    pub(super) fn open_confined_file(
        root: &Path,
        rel: &SafeRelPath,
    ) -> Result<(PathBuf, fs::File), SafeFsError> {
        let canonical_root = fs::canonicalize(root).map_err(|source| SafeFsError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let mut walked = canonical_root.clone();
        for seg in rel.segments() {
            walked.push(seg);
            reject_if_symlink_or_reparse(&walked)?;
        }
        let file = open_regular_file_nofollow(&walked)?;
        let resolved = fs::canonicalize(&walked).map_err(|source| SafeFsError::Io {
            path: walked.clone(),
            source,
        })?;
        if !resolved.starts_with(&canonical_root) {
            return Err(SafeFsError::SymlinkOrEscape {
                path: resolved,
                detail: "resolved file escapes root".to_owned(),
            });
        }
        Ok((resolved, file))
    }

    pub(super) fn mkdir_confined(root: &Path, rel: &SafeRelPath) -> Result<PathBuf, SafeFsError> {
        let canonical_root = fs::canonicalize(root).map_err(|source| SafeFsError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let mut walked = canonical_root.clone();
        for seg in rel.segments() {
            walked.push(seg);
            match fs::symlink_metadata(&walked) {
                Ok(meta) => {
                    reject_if_symlink_or_reparse(&walked)?;
                    if !meta.is_dir() {
                        return Err(SafeFsError::NotDirectory { path: walked });
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if let Err(create_err) = create_private_dir(&walked) {
                        if create_err.kind() == std::io::ErrorKind::AlreadyExists {
                            reject_if_symlink_or_reparse(&walked)?;
                            let meta = fs::symlink_metadata(&walked).map_err(|source| {
                                SafeFsError::Io {
                                    path: walked.clone(),
                                    source,
                                }
                            })?;
                            if !meta.is_dir() {
                                return Err(SafeFsError::NotDirectory { path: walked });
                            }
                        } else {
                            return Err(SafeFsError::Io {
                                path: walked.clone(),
                                source: create_err,
                            });
                        }
                    }
                }
                Err(source) => {
                    return Err(SafeFsError::Io {
                        path: walked,
                        source,
                    });
                }
            }
        }
        Ok(walked)
    }
}
