//! Hash-addressed shared native runtime store (`S2`) and cross-platform
//! dynamic library preloading (`RTLD_NOW | RTLD_LOCAL`, macOS `@loader_path`
//! staging symlinks, Windows `AddDllDirectory`).
//!
//! Pure archive verification, extraction, atomic installation, and GC are
//! delegated to [`cordis_bundle::runtime_store`] (zero `Command::new("curl")`
//! subprocesses per `AP-40`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use thiserror::Error;

pub use cordis_bundle::fetcher::RuntimeFetcher;
pub use cordis_bundle::runtime_store::{
    AbiHashInputs, GcReport, RUNTIME_ARCHIVE_MAGIC, RUNTIME_ARCHIVE_VERSION, RuntimeArchive,
    RuntimeCacheKey, RuntimeDeps, SdkMetaCrateEntry, SdkMetaManifest,
    read_elf_soname, verify_elf_soname,
};
pub use cordis_bundle::types::{SafeRelPath, Sha256Digest, TargetTriple};

/// Computes the lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    Sha256Digest::from_bytes(bytes).as_hex().to_owned()
}

/// Errors returned by [`RuntimeStore`] operations in `cordis-executor`.
#[derive(Debug, Error)]
pub enum RuntimeStoreError {
    /// Underlying `cordis-bundle` runtime store error (validation, fetch, SHA-256, archive, SONAME, safe_fs).
    #[error(transparent)]
    Bundle(#[from] cordis_bundle::runtime_store::RuntimeStoreError),
    /// Preloading a shared runtime library via OS dynamic loader failed.
    #[error("failed to preload runtime library `{path}`: {detail}")]
    PreloadFailed {
        /// Path to the shared library.
        path: PathBuf,
        /// OS loader error detail.
        detail: String,
    },
    /// Underlying filesystem I/O error.
    #[error("runtime store I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Active lease over a preloaded shared native runtime (`libstd` + optional
/// `cordis-plugin-sdk` dylib) tied to `StabbyLoadedLibrary`.
///
/// - **Linux**: holds `RTLD_NOW | RTLD_LOCAL` `libloading::Library` handles in
///   dependency order so `DT_NEEDED` resolution succeeds by `DT_SONAME` without
///   global symbol interposition across coexisting runtime hashes.
/// - **macOS**: records the store directory and library filenames so per-load
///   staging directories symlink them for `@loader_path` resolution.
/// - **Windows**: holds the `DLL_DIRECTORY_COOKIE` from `AddDllDirectory` and
///   releases it via `RemoveDllDirectory` on drop.
pub struct PreloadedRuntime {
    abi_hash: String,
    bundle_sha256: Sha256Digest,
    store_dir: PathBuf,
    std_filename: SafeRelPath,
    sdk_filename: Option<SafeRelPath>,
    #[cfg(target_os = "linux")]
    _loaded_handles: Vec<libloading::Library>,
    #[cfg(target_os = "windows")]
    dll_dir_cookie: Option<usize>,
}

// SAFETY: `PreloadedRuntime` only holds immutable metadata, OS library handles
// that remain mapped for its lifetime, or a Windows `DLL_DIRECTORY_COOKIE`
// released on final `Drop`.
unsafe impl Send for PreloadedRuntime {}
unsafe impl Sync for PreloadedRuntime {}

impl std::fmt::Debug for PreloadedRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreloadedRuntime")
            .field("abi_hash", &self.abi_hash)
            .field("bundle_sha256", &self.bundle_sha256)
            .field("store_dir", &self.store_dir)
            .field("std_filename", &self.std_filename)
            .field("sdk_filename", &self.sdk_filename)
            .finish()
    }
}

#[cfg(target_os = "windows")]
impl Drop for PreloadedRuntime {
    fn drop(&mut self) {
        if let Some(cookie) = self.dll_dir_cookie.take() {
            // SAFETY: `cookie` was returned by `AddDllDirectory` for `self.store_dir`.
            unsafe {
                windows_dll_dir::remove_dll_directory(cookie);
            }
        }
    }
}

impl PreloadedRuntime {
    /// Returns the 16-hex `abi_hash` for this runtime lease.
    #[must_use]
    pub fn abi_hash(&self) -> &str {
        &self.abi_hash
    }

    /// Returns the 64-hex `bundle_sha256` for this runtime lease.
    #[must_use]
    pub fn bundle_sha256(&self) -> &str {
        self.bundle_sha256.as_hex()
    }

    /// Returns the hash-addressed directory containing the runtime libraries.
    #[must_use]
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// Returns the `libstd` filename inside [`Self::store_dir`].
    #[must_use]
    pub fn std_filename(&self) -> &str {
        self.std_filename.as_str()
    }

    /// Returns the optional `cordis-plugin-sdk` dylib filename inside [`Self::store_dir`].
    #[must_use]
    pub fn sdk_filename(&self) -> Option<&str> {
        self.sdk_filename.as_ref().map(SafeRelPath::as_str)
    }

    /// On macOS, creates `@loader_path` symlinks inside `stage_dir` pointing to
    /// this runtime's shared libraries in the hash-addressed store.
    #[cfg(target_os = "macos")]
    pub(crate) fn stage_macos_symlinks(&self, stage_dir: &Path) -> Result<(), RuntimeStoreError> {
        use std::os::unix::fs::symlink;
        let std_src = self.store_dir.join(self.std_filename.as_str());
        let std_dst = stage_dir.join(self.std_filename.as_str());
        if !std_dst.exists() {
            symlink(&std_src, &std_dst)?;
        }
        if let Some(ref sdk_file) = self.sdk_filename {
            let sdk_src = self.store_dir.join(sdk_file.as_str());
            let sdk_dst = stage_dir.join(sdk_file.as_str());
            if !sdk_dst.exists() {
                symlink(&sdk_src, &sdk_dst)?;
            }
        }
        Ok(())
    }
}

/// Content- and ABI-hash-addressed shared native runtime store (`S2`) with
/// in-process `PreloadedRuntime` deduplication keyed by [`RuntimeCacheKey`]
/// (including `sdk_filename` and `sdk_soname`, `AP-62`).
#[derive(Debug)]
pub struct RuntimeStore {
    inner: cordis_bundle::runtime_store::RuntimeStore,
    preloaded: Mutex<HashMap<RuntimeCacheKey, Weak<PreloadedRuntime>>>,
    gc_lock: parking_lot::RwLock<()>,
}

impl RuntimeStore {
    /// Creates a [`RuntimeStore`] rooted at `root` with no auto-fetch backend (fail-closed).
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let abs_root = if root.is_absolute() {
            root
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(root)
        } else {
            root
        };
        Self {
            inner: cordis_bundle::runtime_store::RuntimeStore::new(abs_root),
            preloaded: Mutex::new(HashMap::new()),
            gc_lock: parking_lot::RwLock::new(()),
        }
    }

    /// Attaches a [`RuntimeFetcher`] used by [`Self::ensure_runtime`] on cache misses.
    #[must_use]
    pub fn with_fetcher(mut self, fetcher: Arc<dyn RuntimeFetcher>) -> Self {
        self.inner = self.inner.with_fetcher(fetcher);
        self
    }

    /// Sets the maximum allowed archive download size in bytes.
    #[must_use]
    pub fn with_max_fetch_bytes(mut self, max_bytes: u64) -> Self {
        self.inner = self.inner.with_max_fetch_bytes(max_bytes);
        self
    }

    /// Returns the underlying pure [`cordis_bundle::runtime_store::RuntimeStore`].
    #[must_use]
    pub fn bundle_store(&self) -> &cordis_bundle::runtime_store::RuntimeStore {
        &self.inner
    }

    /// Returns the root directory of this store.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.inner.root()
    }

    /// Returns the hash-addressed directory `<root>/runtimes/<abi_hash>/<bundle_sha256>`.
    #[must_use]
    pub fn runtime_dir(&self, abi_hash: &str, bundle_sha256: &Sha256Digest) -> PathBuf {
        self.inner.runtime_dir(abi_hash, bundle_sha256)
    }

    /// Returns the `(host_triple, target_triple)`-keyed dev archive directory
    /// inside a runtime store entry.
    #[must_use]
    pub fn sdk_meta_dir(
        &self,
        abi_hash: &str,
        bundle_sha256: &Sha256Digest,
        host_triple: &TargetTriple,
        target_triple: &TargetTriple,
    ) -> PathBuf {
        self.inner
            .sdk_meta_dir(abi_hash, bundle_sha256, host_triple, target_triple)
    }

    /// Installs a runtime archive or single-library payload into the store
    /// after strictly verifying `SHA-256(bytes) == deps.bundle_sha256`.
    pub fn install_verified_bytes(
        &self,
        deps: &RuntimeDeps,
        bytes: &[u8],
    ) -> Result<PathBuf, RuntimeStoreError> {
        let _gc = self.gc_lock.read();
        Ok(self.inner.install_verified_bytes(deps, bytes)?)
    }

    /// Ensures the runtime described by `deps` is present and SHA-256 verified
    /// in the local store, auto-fetching via the configured [`RuntimeFetcher`]
    /// if missing.
    pub fn ensure_runtime(&self, deps: &RuntimeDeps) -> Result<PathBuf, RuntimeStoreError> {
        let _gc = self.gc_lock.read();
        Ok(self.inner.ensure_runtime(deps)?)
    }

    /// Ensures the runtime is installed and returns a shared [`Arc<PreloadedRuntime>`]
    /// lease keyed by [`RuntimeCacheKey`] (covering `abi_hash`, `bundle_sha256`,
    /// `filename`, `sdk_filename`, and `sdk_soname`).
    pub fn preload(&self, deps: &RuntimeDeps) -> Result<Arc<PreloadedRuntime>, RuntimeStoreError> {
        let _gc = self.gc_lock.read();
        let store_dir = self.inner.ensure_runtime(deps)?;
        let key = deps.cache_key();
        {
            let cache = self.preloaded.lock();
            if let Some(weak) = cache.get(&key)
                && let Some(existing) = weak.upgrade()
            {
                return Ok(existing);
            }
        }

        let preloaded = preload_from_dir(deps, store_dir)?;
        let arc = Arc::new(preloaded);
        let mut cache = self.preloaded.lock();
        if let Some(weak) = cache.get(&key)
            && let Some(existing) = weak.upgrade()
        {
            return Ok(existing);
        }
        cache.insert(key, Arc::downgrade(&arc));
        Ok(arc)
    }

    /// Sweeps unreferenced runtime directories under `<root>/runtimes/`, preserving
    /// any runtime currently pinned by a live [`PreloadedRuntime`] handle.
    pub fn gc(&self, referenced_hashes: &HashSet<String>) -> Result<GcReport, RuntimeStoreError> {
        let _gc = self.gc_lock.write();
        let mut effective = referenced_hashes.clone();
        {
            let mut cache = self.preloaded.lock();
            cache.retain(|_, weak| {
                if let Some(rt) = weak.upgrade() {
                    effective.insert(format!("{}/{}", rt.abi_hash, rt.bundle_sha256.as_hex()));
                    true
                } else {
                    false
                }
            });
        }
        Ok(self.inner.gc(&effective)?)
    }
}

fn preload_from_dir(
    deps: &RuntimeDeps,
    store_dir: PathBuf,
) -> Result<PreloadedRuntime, RuntimeStoreError> {
    #[cfg(target_os = "linux")]
    let _loaded_handles = {
        let mut handles = Vec::new();
        let std_path = store_dir.join(deps.filename.as_str());
        verify_elf_soname_on_disk(&std_path, &deps.soname)?;
        handles.push(dlopen_rtld_local(&std_path)?);

        if let Some(ref sdk_file) = deps.sdk_filename {
            let sdk_path = store_dir.join(sdk_file.as_str());
            if let Some(ref expected_sdk_soname) = deps.sdk_soname {
                verify_elf_soname_on_disk(&sdk_path, expected_sdk_soname)?;
            }
            handles.push(dlopen_rtld_local(&sdk_path)?);
        }
        handles
    };

    #[cfg(target_os = "windows")]
    let dll_dir_cookie = {
        // SAFETY: `store_dir` is a valid existing directory path.
        let cookie = unsafe { windows_dll_dir::add_dll_directory(&store_dir) }.map_err(|detail| {
            RuntimeStoreError::PreloadFailed {
                path: store_dir.clone(),
                detail,
            }
        })?;
        Some(cookie)
    };

    Ok(PreloadedRuntime {
        abi_hash: deps.abi_hash.clone(),
        bundle_sha256: deps.bundle_sha256.clone(),
        store_dir,
        std_filename: deps.filename.clone(),
        sdk_filename: deps.sdk_filename.clone(),
        #[cfg(target_os = "linux")]
        _loaded_handles,
        #[cfg(target_os = "windows")]
        dll_dir_cookie,
    })
}

/// Opens a shared library on Linux with `RTLD_NOW | RTLD_LOCAL` so `DT_NEEDED`
/// dependencies match by `DT_SONAME` without global symbol interposition.
#[cfg(target_os = "linux")]
pub(crate) fn dlopen_rtld_local(path: &Path) -> Result<libloading::Library, RuntimeStoreError> {
    let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
    // SAFETY: Loading a verified shared library from the hash-addressed store
    // with `RTLD_NOW | RTLD_LOCAL` isolates unmangled symbols per runtime hash.
    let unix_lib = unsafe { libloading::os::unix::Library::open(Some(path), flags) }.map_err(
        |err| RuntimeStoreError::PreloadFailed {
            path: path.to_path_buf(),
            detail: err.to_string(),
        },
    )?;
    Ok(unix_lib.into())
}

#[cfg(target_os = "linux")]
fn verify_elf_soname_on_disk(path: &Path, expected: &str) -> Result<(), RuntimeStoreError> {
    let bytes = fs::read(path)?;
    verify_elf_soname(&bytes, expected, path)?;
    Ok(())
}

#[cfg(target_os = "windows")]
mod windows_dll_dir {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    unsafe extern "system" {
        fn AddDllDirectory(NewDirectory: *const u16) -> *mut core::ffi::c_void;
        fn RemoveDllDirectory(Cookie: *mut core::ffi::c_void) -> i32;
    }

    pub unsafe fn add_dll_directory(dir: &Path) -> Result<usize, String> {
        let wide: Vec<u16> = OsStr::new(dir)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let cookie = unsafe { AddDllDirectory(wide.as_ptr()) };
        if cookie.is_null() {
            Err(format!(
                "AddDllDirectory failed for `{}`: {}",
                dir.display(),
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(cookie as usize)
        }
    }

    pub unsafe fn remove_dll_directory(cookie: usize) {
        let _ = unsafe { RemoveDllDirectory(cookie as *mut core::ffi::c_void) };
    }
}
