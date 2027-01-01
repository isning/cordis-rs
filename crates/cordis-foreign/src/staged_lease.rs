//! Pure RAII temporary file lease for staging verified binary artifacts.
//!
//! Zero `dlopen` / `libloading` dependency. Callers write verified bytes into
//! a private temporary directory (`0o700` on Unix) and hand the resulting
//! `Arc<StagedFileLease>` to backends that require an immutable file path.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Shared, rollback-safe lease over a uniquely staged artifact file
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

    /// Creates a [`StagedFileLease`] from a temporary file path whose parent
    /// directory should be removed when the final lease drops.
    pub fn from_temp_path(path: PathBuf, dir_to_remove: Option<PathBuf>) -> Arc<Self> {
        Self::new(path, dir_to_remove)
    }

    /// Path to the immutable staged file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Optional per-load staging directory removed via `remove_dir_all` on drop.
    pub fn dir_to_remove(&self) -> Option<&Path> {
        self.dir_to_remove.as_deref()
    }

    /// Marks this staged file as retained on disk so a leaked mapping never
    /// loses its backing file.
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

/// Writes `verified_bytes` into a freshly created private read-only (`0o500` on
/// Unix) temporary file governed by an [`Arc<StagedFileLease>`].
pub fn stage_bytes_to_temp_file(
    verified_bytes: &[u8],
    file_stem: &str,
    prefix: &str,
    suffix: &str,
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
    let stage_dir = tempfile::Builder::new()
        .prefix(&format!("cordis-stage-{}-", std::process::id()))
        .tempdir()?
        .keep();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let staged_path = stage_dir.join(format!("{prefix}{stem}{suffix}"));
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
    dst_file.sync_all()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dst_file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
    }
    #[cfg(not(unix))]
    {
        let mut perms = dst_file.metadata()?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(lease.path(), perms)?;
    }

    Ok(lease)
}
