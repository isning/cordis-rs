//! Hash-addressed shared native runtime store (`S2`) and cross-platform
//! dynamic library preloading (`RTLD_NOW | RTLD_LOCAL`, macOS `@loader_path`
//! staging symlinks, Windows `AddDllDirectory`).
//!
//! Pure archive verification, extraction, atomic installation, and GC are
//! delegated to [`cordis_bundle::runtime_store`] (zero `Command::new("curl")`
//! subprocesses per `AP-40`).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use cordis_bundle::fetcher::DEFAULT_MAX_FETCH_BYTES;
use parking_lot::Mutex;
use thiserror::Error;

pub use cordis_bundle::Sha256Digest;
pub use cordis_bundle::fetcher::RuntimeFetcher;
pub use cordis_bundle::runtime_store::{
    AbiHashInputs, GcReport, RUNTIME_ARCHIVE_MAGIC, RUNTIME_ARCHIVE_VERSION, RuntimeArchive,
    RuntimeCacheKey, RuntimeDeps, SdkMetaCrateEntry, SdkMetaManifest, read_elf_soname,
    verify_elf_soname,
};
pub use cordis_bundle::types::{SafeRelPath, TargetTriple};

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

/// Inner native runtime handle list executing reverse-topological (LIFO: `sdk`
/// before `std`) `dlclose` on drop.
struct PreloadedNativeRuntimeInner {
    #[cfg(target_os = "linux")]
    loaded_handles: Vec<libloading::Library>,
    #[cfg(target_os = "windows")]
    dll_dir_cookie: Option<usize>,
    #[cfg(test)]
    drop_labels: Vec<&'static str>,
    #[cfg(test)]
    drop_sink: Option<Arc<Mutex<Vec<&'static str>>>>,
}

impl Drop for PreloadedNativeRuntimeInner {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(ref sink) = self.drop_sink {
            while let Some(label) = self.drop_labels.pop() {
                sink.lock().push(label);
            }
        }
        #[cfg(target_os = "linux")]
        while let Some(handle) = self.loaded_handles.pop() {
            drop(handle);
        }
        #[cfg(target_os = "windows")]
        if let Some(cookie) = self.dll_dir_cookie.take() {
            // SAFETY: `cookie` was returned by `AddDllDirectory` for `self.store_dir`.
            unsafe {
                windows_dll_dir::remove_dll_directory(cookie);
            }
        }
    }
}

/// Active lease over a preloaded shared native runtime (`libstd` + optional
/// `cordis-plugin-sdk` dylib) tied to `LoadedNativeLibraryHandle`.
pub struct PreloadedRuntime {
    abi_hash: String,
    bundle_sha256: Sha256Digest,
    store_dir: PathBuf,
    std_filename: SafeRelPath,
    sdk_filename: Option<SafeRelPath>,
    _native: PreloadedNativeRuntimeInner,
}

// SAFETY: `PreloadedRuntime` only holds immutable metadata, OS library handles
// that remain mapped for its lifetime (dropped LIFO on final `Drop`), or a
// Windows `DLL_DIRECTORY_COOKIE` released on final `Drop`.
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

impl PreloadedRuntime {
    /// Returns the 16-hex `abi_hash` for this runtime lease.
    #[must_use]
    pub fn abi_hash(&self) -> &str {
        &self.abi_hash
    }

    /// Returns the 64-hex `bundle_sha256` for this runtime lease.
    #[must_use]
    pub fn bundle_sha256(&self) -> cordis_bundle::HexStr64 {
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

    #[cfg(any(target_os = "macos", all(test, unix)))]
    pub(crate) fn stage_unix_symlinks_into(
        &self,
        stage_dir: &Path,
    ) -> Result<(), RuntimeStoreError> {
        fn link_or_replace(src: &Path, dst: &Path) -> io::Result<()> {
            use std::os::unix::fs::symlink;
            match symlink(src, dst) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = std::fs::symlink_metadata(dst)?;
                    if meta.file_type().is_symlink()
                        && std::fs::read_link(dst).ok().as_deref() == Some(src)
                    {
                        return Ok(());
                    }
                    let tmp = dst.with_extension(format!("cordis-link-tmp-{}", std::process::id()));
                    let _ = std::fs::remove_file(&tmp);
                    symlink(src, &tmp)?;
                    std::fs::rename(&tmp, dst)
                }
                Err(err) => Err(err),
            }
        }

        let std_src = self.store_dir.join(self.std_filename.as_str());
        let std_dst = stage_dir.join(self.std_filename.as_str());
        link_or_replace(&std_src, &std_dst)?;
        if let Some(ref sdk_file) = self.sdk_filename {
            let sdk_src = self.store_dir.join(sdk_file.as_str());
            let sdk_dst = stage_dir.join(sdk_file.as_str());
            link_or_replace(&sdk_src, &sdk_dst)?;
        }
        Ok(())
    }

    /// On macOS, atomically creates `@loader_path` symlinks inside `stage_dir`
    /// pointing to this runtime's shared libraries in the hash-addressed store.
    #[cfg(target_os = "macos")]
    pub(crate) fn stage_macos_symlinks(&self, stage_dir: &Path) -> Result<(), RuntimeStoreError> {
        self.stage_unix_symlinks_into(stage_dir)
    }
}

#[derive(Debug)]
struct PreloadedCache {
    entries: HashMap<RuntimeCacheKey, Weak<PreloadedRuntime>>,
    next_sweep_len: usize,
}

impl PreloadedCache {
    const INITIAL_SWEEP_LEN: usize = 8;

    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_sweep_len: Self::INITIAL_SWEEP_LEN,
        }
    }

    fn insert(&mut self, key: RuntimeCacheKey, weak: Weak<PreloadedRuntime>) {
        if self.entries.len() >= self.next_sweep_len {
            self.entries.retain(|_, v| v.strong_count() > 0);
            self.next_sweep_len = self
                .entries
                .len()
                .saturating_mul(2)
                .max(Self::INITIAL_SWEEP_LEN);
        }
        self.entries.insert(key, weak);
    }
}

/// Content- and ABI-hash-addressed shared native runtime store (`S2`) with
/// in-process `PreloadedRuntime` deduplication keyed by [`RuntimeCacheKey`].
#[derive(Debug)]
pub struct RuntimeStore {
    inner: cordis_bundle::runtime_store::RuntimeStore,
    max_fetch_bytes: u64,
    preloaded: Mutex<PreloadedCache>,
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
            max_fetch_bytes: DEFAULT_MAX_FETCH_BYTES,
            preloaded: Mutex::new(PreloadedCache::new()),
            gc_lock: parking_lot::RwLock::new(()),
        }
    }

    /// Attaches a [`RuntimeFetcher`] used by [`Self::ensure_runtime`] on cache misses.
    #[must_use]
    pub fn with_fetcher(mut self, fetcher: Arc<dyn RuntimeFetcher>) -> Self {
        self.inner = self.inner.with_fetcher(fetcher);
        self
    }

    /// Sets the maximum allowed archive download and on-disk runtime library
    /// verification size in bytes.
    #[must_use]
    pub fn with_max_fetch_bytes(mut self, max_bytes: u64) -> Self {
        self.max_fetch_bytes = max_bytes;
        self.inner = self.inner.with_max_fetch_bytes(max_bytes);
        self
    }

    /// Returns the configured maximum fetch / verification byte limit.
    #[must_use]
    pub const fn max_fetch_bytes(&self) -> u64 {
        self.max_fetch_bytes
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
    /// lease keyed by [`RuntimeCacheKey`].
    pub fn preload(&self, deps: &RuntimeDeps) -> Result<Arc<PreloadedRuntime>, RuntimeStoreError> {
        let _gc = self.gc_lock.read();
        let store_dir = self.inner.ensure_runtime(deps)?;
        let key = deps.cache_key();
        {
            let cache = self.preloaded.lock();
            if let Some(weak) = cache.entries.get(&key)
                && let Some(existing) = weak.upgrade()
            {
                return Ok(existing);
            }
        }

        let preloaded = preload_from_dir(deps, store_dir, self.max_fetch_bytes)?;
        let arc = Arc::new(preloaded);
        let mut cache = self.preloaded.lock();
        if let Some(weak) = cache.entries.get(&key)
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
            cache.entries.retain(|_, weak| {
                if let Some(rt) = weak.upgrade() {
                    effective.insert(format!("{}/{}", rt.abi_hash, rt.bundle_sha256.as_hex()));
                    true
                } else {
                    false
                }
            });
            cache.next_sweep_len = cache
                .entries
                .len()
                .max(PreloadedCache::INITIAL_SWEEP_LEN)
                .saturating_mul(2);
        }
        Ok(self.inner.gc(&effective)?)
    }
}

fn preload_from_dir(
    deps: &RuntimeDeps,
    store_dir: PathBuf,
    max_fetch_bytes: u64,
) -> Result<PreloadedRuntime, RuntimeStoreError> {
    #[cfg(not(target_os = "linux"))]
    let _ = max_fetch_bytes;

    #[cfg(target_os = "linux")]
    let loaded_handles = {
        let mut handles = Vec::new();
        let std_path =
            verify_elf_soname_on_disk(&store_dir, &deps.filename, &deps.soname, max_fetch_bytes)?;
        handles.push(dlopen_rtld_local(&std_path)?);

        if let Some(ref sdk_file) = deps.sdk_filename {
            let sdk_path = match deps.sdk_soname {
                Some(ref expected_sdk_soname) => verify_elf_soname_on_disk(
                    &store_dir,
                    sdk_file,
                    expected_sdk_soname,
                    max_fetch_bytes,
                )?,
                None => {
                    let (confined_path, _file) =
                        cordis_bundle::safe_fs::open_confined_file(&store_dir, sdk_file)
                            .map_err(cordis_bundle::runtime_store::RuntimeStoreError::from)?;
                    confined_path
                }
            };
            handles.push(dlopen_rtld_local(&sdk_path)?);
        }
        handles
    };

    #[cfg(target_os = "windows")]
    let dll_dir_cookie = {
        // SAFETY: `store_dir` is a valid existing directory path.
        let cookie =
            unsafe { windows_dll_dir::add_dll_directory(&store_dir) }.map_err(|detail| {
                RuntimeStoreError::PreloadFailed {
                    path: store_dir.clone(),
                    detail,
                }
            })?;
        Some(cookie)
    };

    Ok(PreloadedRuntime {
        abi_hash: deps.abi_hash.clone(),
        bundle_sha256: deps.bundle_sha256,
        store_dir,
        std_filename: deps.filename.clone(),
        sdk_filename: deps.sdk_filename.clone(),
        _native: PreloadedNativeRuntimeInner {
            #[cfg(target_os = "linux")]
            loaded_handles,
            #[cfg(target_os = "windows")]
            dll_dir_cookie,
            #[cfg(test)]
            drop_labels: Vec::new(),
            #[cfg(test)]
            drop_sink: None,
        },
    })
}

/// Opens a shared library on Linux with `RTLD_NOW | RTLD_LOCAL` so `DT_NEEDED`
/// dependencies match by `DT_SONAME` without global symbol interposition.
#[cfg(target_os = "linux")]
pub(crate) fn dlopen_rtld_local(path: &Path) -> Result<libloading::Library, RuntimeStoreError> {
    let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
    // SAFETY: Loading a verified shared library from the hash-addressed store
    // with `RTLD_NOW | RTLD_LOCAL` isolates unmangled symbols per runtime hash.
    let unix_lib =
        unsafe { libloading::os::unix::Library::open(Some(path), flags) }.map_err(|err| {
            RuntimeStoreError::PreloadFailed {
                path: path.to_path_buf(),
                detail: err.to_string(),
            }
        })?;
    Ok(unix_lib.into())
}

#[cfg(target_os = "linux")]
fn verify_elf_soname_on_disk(
    store_dir: &Path,
    rel_path: &SafeRelPath,
    expected: &str,
    max_bytes: u64,
) -> Result<PathBuf, RuntimeStoreError> {
    let (confined_path, mut file) = cordis_bundle::safe_fs::open_confined_file(store_dir, rel_path)
        .map_err(cordis_bundle::runtime_store::RuntimeStoreError::from)?;
    let bytes =
        cordis_bundle::safe_fs::read_open_file_bounded(&mut file, &confined_path, max_bytes)
            .map_err(cordis_bundle::runtime_store::RuntimeStoreError::from)?;
    let is_valid_elf = object::read::elf::ElfFile64::<object::Endianness>::parse(&bytes).is_ok()
        || object::read::elf::ElfFile32::<object::Endianness>::parse(&bytes).is_ok();
    if !is_valid_elf {
        return Err(RuntimeStoreError::PreloadFailed {
            path: confined_path,
            detail: "runtime store artifact is not a valid ELF shared object".to_owned(),
        });
    }
    verify_elf_soname(&bytes, expected, &confined_path)?;
    Ok(confined_path)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_runtime(
        store_dir: PathBuf,
        sink: Option<Arc<Mutex<Vec<&'static str>>>>,
    ) -> PreloadedRuntime {
        PreloadedRuntime {
            abi_hash: "0123456789abcdef".to_owned(),
            bundle_sha256: cordis_bundle::sha256_of(b"runtime-bundle"),
            store_dir,
            std_filename: SafeRelPath::parse("libstd.so").unwrap(),
            sdk_filename: Some(SafeRelPath::parse("libcordis_plugin_sdk.so").unwrap()),
            _native: PreloadedNativeRuntimeInner {
                #[cfg(target_os = "linux")]
                loaded_handles: Vec::new(),
                #[cfg(target_os = "windows")]
                dll_dir_cookie: None,
                drop_labels: vec!["std", "sdk"],
                drop_sink: sink,
            },
        }
    }

    #[test]
    fn preloaded_native_runtime_drops_handles_in_lifo_reverse_topological_order() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "preloaded_native_runtime_drops_handles_in_lifo_reverse_topological_order",
        );
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let rt = dummy_runtime(dir.path().to_path_buf(), Some(Arc::clone(&sink)));
        drop(rt);
        assert_eq!(
            *sink.lock(),
            vec!["sdk", "std"],
            "dependent SDK dylib must unload strictly before libstd"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stage_unix_symlinks_atomically_creates_and_replaces_stale_targets() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "stage_unix_symlinks_atomically_creates_and_replaces_stale_targets",
        );
        let store_a = tempfile::tempdir().unwrap();
        let store_b = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();

        let rt_a = dummy_runtime(store_a.path().to_path_buf(), None);
        let rt_b = dummy_runtime(store_b.path().to_path_buf(), None);

        rt_a.stage_unix_symlinks_into(stage.path())
            .expect("initial link");
        assert_eq!(
            std::fs::read_link(stage.path().join("libstd.so")).unwrap(),
            store_a.path().join("libstd.so")
        );

        // Idempotent when target matches.
        rt_a.stage_unix_symlinks_into(stage.path())
            .expect("idempotent link");

        // Atomically replaces existing symlink pointing to older store_a.
        rt_b.stage_unix_symlinks_into(stage.path())
            .expect("atomic replace link");
        assert_eq!(
            std::fs::read_link(stage.path().join("libstd.so")).unwrap(),
            store_b.path().join("libstd.so")
        );
        assert_eq!(
            std::fs::read_link(stage.path().join("libcordis_plugin_sdk.so")).unwrap(),
            store_b.path().join("libcordis_plugin_sdk.so")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verify_elf_soname_on_disk_rejects_symlinks_oversize_and_tampered_soname() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "verify_elf_soname_on_disk_rejects_symlinks_oversize_and_tampered_soname",
        );
        let store = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.so");
        std::fs::write(&outside_file, b"\x7fELF-fake").unwrap();

        let link_rel = SafeRelPath::parse("liblink.so").unwrap();
        std::os::unix::fs::symlink(&outside_file, store.path().join("liblink.so")).unwrap();
        assert!(
            verify_elf_soname_on_disk(store.path(), &link_rel, "libstd.so", 1024).is_err(),
            "symlink inside runtime store must fail closed"
        );

        let regular_rel = SafeRelPath::parse("libbad.so").unwrap();
        std::fs::write(store.path().join("libbad.so"), vec![0x7fu8; 64]).unwrap();
        assert!(
            verify_elf_soname_on_disk(store.path(), &regular_rel, "libstd.so", 16).is_err(),
            "file exceeding max_fetch_bytes must fail closed"
        );
        assert!(
            verify_elf_soname_on_disk(store.path(), &regular_rel, "libstd.so", 1024).is_err(),
            "invalid/tampered ELF without expected DT_SONAME must fail closed"
        );
    }

    #[test]
    fn runtime_store_max_fetch_bytes_and_preloaded_geometric_sweep() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "runtime_store_max_fetch_bytes_and_preloaded_geometric_sweep",
        );
        let dir = tempfile::tempdir().unwrap();
        let store = RuntimeStore::new(dir.path()).with_max_fetch_bytes(4096);
        assert_eq!(store.max_fetch_bytes(), 4096);

        let mut cache = PreloadedCache::new();
        let live_key = RuntimeDeps {
            abi_hash: "0123456789abcdef".to_owned(),
            bundle_sha256: cordis_bundle::sha256_of(&[250]),
            soname: "libstd.so".to_owned(),
            filename: SafeRelPath::parse("libstd.so").unwrap(),
            url: None,
            sdk_soname: None,
            sdk_filename: None,
        }
        .cache_key();
        let live_arc = Arc::new(dummy_runtime(dir.path().to_path_buf(), None));
        cache.insert(live_key.clone(), Arc::downgrade(&live_arc));

        for i in 0..15u8 {
            let key = RuntimeDeps {
                abi_hash: "0123456789abcdef".to_owned(),
                bundle_sha256: cordis_bundle::sha256_of(&[i]),
                soname: "libstd.so".to_owned(),
                filename: SafeRelPath::parse("libstd.so").unwrap(),
                url: None,
                sdk_soname: None,
                sdk_filename: None,
            }
            .cache_key();
            let temp = Arc::new(dummy_runtime(dir.path().to_path_buf(), None));
            cache.insert(key, Arc::downgrade(&temp));
            drop(temp);
        }
        assert!(
            cache
                .entries
                .get(&live_key)
                .and_then(Weak::upgrade)
                .is_some(),
            "live Weak entry with strong_count > 0 must be retained across sweep"
        );
        assert!(
            cache.entries.len() <= 5,
            "geometric high-water sweep must reap dead Weak entries automatically"
        );
        drop(live_arc);
    }
}
