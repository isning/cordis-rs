//! Hash-addressed shared native runtime store (`S2`), non-circular ABI/content
//! hashing, `runtime_deps` auto-fetch + SHA-256 verification, GC, and
//! cross-platform preloading (`RTLD_NOW | RTLD_LOCAL`, macOS `@loader_path`
//! staging symlinks, Windows `AddDllDirectory`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Magic header for deterministic Cordis native runtime archives.
pub const RUNTIME_ARCHIVE_MAGIC: &[u8; 8] = b"CORDISRT";
/// Current wire format version for [`RuntimeArchive`].
pub const RUNTIME_ARCHIVE_VERSION: u8 = 1;

static TEMP_DIR_NONCE: AtomicU64 = AtomicU64::new(0);

/// Errors returned by [`RuntimeStore`] operations.
#[derive(Debug, Error)]
pub enum RuntimeStoreError {
    /// Invalid hash, filename, or manifest schema.
    #[error("invalid runtime descriptor: {0}")]
    InvalidDescriptor(String),
    /// Runtime not present in store and no fetch URL/mirror was configured.
    #[error("runtime `{abi_hash}/{bundle_sha256}` is not installed and has no fetch url")]
    NotFound {
        /// 16-hex ABI input hash.
        abi_hash: String,
        /// 64-hex content hash.
        bundle_sha256: String,
    },
    /// Downloaded or local bytes failed strict SHA-256 verification.
    #[error("runtime SHA-256 mismatch: expected `{expected}`, computed `{actual}`")]
    Sha256Mismatch {
        /// Expected 64-hex digest from `runtime_deps.bundle_sha256`.
        expected: String,
        /// Actual computed SHA-256 digest of fetched bytes.
        actual: String,
    },
    /// Archive format was malformed or contained unsafe paths.
    #[error("invalid runtime archive: {0}")]
    InvalidArchive(String),
    /// ELF `DT_SONAME` did not match the declared `runtime_deps` soname.
    #[error("ELF DT_SONAME mismatch for `{path}`: expected `{expected}`, found `{found}`")]
    SonameMismatch {
        /// Path to the shared library on disk.
        path: PathBuf,
        /// Expected `DT_SONAME` from `runtime_deps`.
        expected: String,
        /// Actual `DT_SONAME` in the ELF dynamic section.
        found: String,
    },
    /// Fetching a runtime archive from a mirror or URL failed.
    #[error("failed to fetch runtime from `{url}`: {detail}")]
    FetchFailed {
        /// Fetch URL.
        url: String,
        /// Failure detail.
        detail: String,
    },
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

/// Non-circular build-input metadata used to compute the 16-hex `abi_hash`.
///
/// `abi_hash` is derived strictly from toolchain and SDK lockfile inputs
/// *before* building the shared `cordis-plugin-sdk` dylib, so the dylib's
/// `DT_SONAME` / `install_name` / PE import name can embed `abi_hash` without
/// circularity. The archive's `bundle_sha256` is then computed over the final
/// archive bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiHashInputs {
    /// Full `rustc --version --verbose` release/commit identifier.
    pub rustc_version: String,
    /// Strict Version Hash (SVH) suffix of `libstd-<svh>`.
    pub std_svh: String,
    /// Target triple (e.g. `x86_64-unknown-linux-gnu`).
    pub target_triple: String,
    /// Panic strategy (`unwind` or `abort`).
    pub panic_mode: String,
    /// SHA-256 hex digest of the `cordis-plugin-sdk` lockfile inputs.
    pub sdk_lockfile_sha256: String,
}

impl AbiHashInputs {
    /// Computes the deterministic 16-lowercase-hex `abi_hash`.
    #[must_use]
    pub fn compute_abi_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"cordis-runtime-abi-v1\0");
        hasher.update(self.rustc_version.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.std_svh.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.target_triple.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.panic_mode.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.sdk_lockfile_sha256.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(16);
        for byte in &digest[..8] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}

/// Computes lowercase 64-hex SHA-256 over arbitrary bytes.
#[must_use]
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Single crate entry inside `sdk-meta/manifest.json` (dev-only archive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkMetaCrateEntry {
    /// Rust crate name (underscores, e.g. `cordis_plugin_sdk`, `serde_derive`).
    pub crate_name: String,
    /// Artifact kind: `"rlib"`, `"dylib"`, or `"proc-macro"`.
    pub kind: String,
    /// Exact crate semver version.
    pub version: String,
    /// Enabled Cargo feature set for this pre-baked artifact.
    #[serde(default)]
    pub features: Vec<String>,
    /// Filename inside `<store_dir>` (for `dylib`) or `<store_dir>/sdk-meta/` (for `rlib`/`proc-macro`).
    pub artifact_filename: String,
}

/// Build-time-only `(host_triple, target_triple)`-keyed dev archive manifest.
///
/// Enumerates the transitive dependency closure of thin `cdylib`
/// `cordis-plugin-sdk` (both target `.rlib`/`.rmeta`/`dylib` and host
/// `proc-macro` dylibs) plus optional Windows MSVC `.dll.lib` import library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkMetaManifest {
    /// Developer host triple (must match when compiling with `--shared-runtime`).
    pub host_triple: String,
    /// Plugin target triple.
    pub target_triple: String,
    /// 16-hex build-input ABI hash.
    pub abi_hash: String,
    /// 64-hex content hash of the corresponding runtime archive.
    pub bundle_sha256: String,
    /// Exact `rustc` version string used to produce the archive.
    pub rustc_version: String,
    /// `DT_SONAME` / install name / DLL name of shared `libstd`.
    pub std_soname: String,
    /// Optional `DT_SONAME` / install name / DLL name of shared `cordis-plugin-sdk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_soname: Option<String>,
    /// Optional Windows MSVC COFF import library filename (`cordis_plugin_sdk_<abi_hash>.dll.lib`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_import_lib: Option<String>,
    /// Transitive target crates and host proc-macro dylibs pre-baked into `sdk-meta/`.
    #[serde(default)]
    pub crates: Vec<SdkMetaCrateEntry>,
}

impl SdkMetaManifest {
    /// Returns the relative directory key `sdk-meta/<host_triple>__<target_triple>`.
    #[must_use]
    pub fn dev_archive_rel_dir(&self) -> PathBuf {
        PathBuf::from("sdk-meta").join(format!("{}__{}", self.host_triple, self.target_triple))
    }
}

/// Plugin-declared shared native runtime dependency metadata (`runtime_deps`).
///
/// Read from `cordis.bundle.json` **before** calling `dlopen` on a native plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDeps {
    /// 16-lowercase-hex deterministic ABI input hash.
    pub abi_hash: String,
    /// 64-lowercase-hex SHA-256 content hash of the runtime archive or payload.
    pub bundle_sha256: String,
    /// Expected `DT_SONAME` (Linux), `@rpath` basename (macOS), or DLL name (Windows) of `libstd`.
    pub soname: String,
    /// Filename of `libstd` inside `<store_root>/runtimes/<abi_hash>/<bundle_sha256>/`.
    pub filename: String,
    /// Optional `DT_SONAME` / install name / DLL name of `cordis-plugin-sdk` dylib.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_soname: Option<String>,
    /// Optional filename of `cordis-plugin-sdk` dylib inside the store directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_filename: Option<String>,
    /// Optional auto-fetch URL (`file://...` local mirror or `http(s)://...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl RuntimeDeps {
    /// Validates hashes and filenames fail-closed against traversal or malformed input.
    pub fn validate(&self) -> Result<(), RuntimeStoreError> {
        validate_hex_hash(&self.abi_hash, 16, "abi_hash")?;
        validate_hex_hash(&self.bundle_sha256, 64, "bundle_sha256")?;
        validate_single_filename(&self.filename, "filename")?;
        if self.soname.trim().is_empty() || self.soname.contains('\0') {
            return Err(RuntimeStoreError::InvalidDescriptor(
                "soname must be non-empty and contain no NUL bytes".to_owned(),
            ));
        }
        if let Some(ref sdk_file) = self.sdk_filename {
            validate_single_filename(sdk_file, "sdk_filename")?;
        }
        if let Some(ref sdk_so) = self.sdk_soname
            && (sdk_so.trim().is_empty() || sdk_so.contains('\0'))
        {
            return Err(RuntimeStoreError::InvalidDescriptor(
                "sdk_soname must be non-empty and contain no NUL bytes".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Deterministic self-contained archive header for [`RuntimeArchive`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeArchiveHeader {
    abi_hash: String,
    files: Vec<RuntimeArchiveFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeArchiveFileEntry {
    name: String,
    len: usize,
}

/// Builder/encoder for deterministic Cordis native runtime archives.
///
/// Produces a canonical byte stream whose SHA-256 is the non-circular
/// `bundle_sha256`.
#[derive(Debug, Clone)]
pub struct RuntimeArchive {
    abi_hash: String,
    files: Vec<(String, Vec<u8>)>,
}

impl RuntimeArchive {
    /// Creates a new archive targeting `abi_hash`.
    pub fn new(abi_hash: impl Into<String>) -> Result<Self, RuntimeStoreError> {
        let abi_hash = abi_hash.into();
        validate_hex_hash(&abi_hash, 16, "abi_hash")?;
        Ok(Self {
            abi_hash,
            files: Vec::new(),
        })
    }

    /// Adds a file entry (safe relative path, e.g. `libstd-abc.so` or `metadata.json`).
    pub fn add_file(
        &mut self,
        name: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Result<&mut Self, RuntimeStoreError> {
        let name = name.into();
        validate_safe_rel_path(&name)?;
        self.files.push((name, bytes));
        Ok(self)
    }

    /// Encodes the archive deterministically and returns `(archive_bytes, bundle_sha256)`.
    pub fn encode(&self) -> Result<(Vec<u8>, String), RuntimeStoreError> {
        let mut sorted: Vec<(&str, &[u8])> = self
            .files
            .iter()
            .map(|(n, b)| (n.as_str(), b.as_slice()))
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));

        let header = RuntimeArchiveHeader {
            abi_hash: self.abi_hash.clone(),
            files: sorted
                .iter()
                .map(|(name, bytes)| RuntimeArchiveFileEntry {
                    name: (*name).to_owned(),
                    len: bytes.len(),
                })
                .collect(),
        };
        let header_json = serde_json::to_vec(&header)
            .map_err(|e| RuntimeStoreError::InvalidArchive(e.to_string()))?;
        let header_len = u32::try_from(header_json.len())
            .map_err(|_| RuntimeStoreError::InvalidArchive("archive header too large".to_owned()))?;

        let total_payload: usize = sorted.iter().map(|(_, b)| b.len()).sum();
        let mut out = Vec::with_capacity(8 + 1 + 4 + header_json.len() + total_payload);
        out.extend_from_slice(RUNTIME_ARCHIVE_MAGIC);
        out.push(RUNTIME_ARCHIVE_VERSION);
        out.extend_from_slice(&header_len.to_le_bytes());
        out.extend_from_slice(&header_json);
        for (_, bytes) in sorted {
            out.extend_from_slice(bytes);
        }
        let sha = compute_sha256_hex(&out);
        Ok((out, sha))
    }

    /// Decodes a [`RuntimeArchive`] byte stream after validating headers and paths.
    pub fn decode(bytes: &[u8]) -> Result<Self, RuntimeStoreError> {
        if bytes.len() < 13 || &bytes[..8] != RUNTIME_ARCHIVE_MAGIC {
            return Err(RuntimeStoreError::InvalidArchive(
                "missing CORDISRT magic header".to_owned(),
            ));
        }
        if bytes[8] != RUNTIME_ARCHIVE_VERSION {
            return Err(RuntimeStoreError::InvalidArchive(format!(
                "unsupported archive version {}",
                bytes[8]
            )));
        }
        let header_len = u32::from_le_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]) as usize;
        let header_end = 13usize
            .checked_add(header_len)
            .ok_or_else(|| RuntimeStoreError::InvalidArchive("header length overflow".to_owned()))?;
        if header_end > bytes.len() {
            return Err(RuntimeStoreError::InvalidArchive(
                "truncated archive header".to_owned(),
            ));
        }
        let header: RuntimeArchiveHeader = serde_json::from_slice(&bytes[13..header_end])
            .map_err(|e| RuntimeStoreError::InvalidArchive(format!("malformed header JSON: {e}")))?;
        validate_hex_hash(&header.abi_hash, 16, "abi_hash")?;

        let mut cursor = header_end;
        let mut files = Vec::with_capacity(header.files.len());
        for entry in header.files {
            validate_safe_rel_path(&entry.name)?;
            let end = cursor.checked_add(entry.len).ok_or_else(|| {
                RuntimeStoreError::InvalidArchive("file length overflow".to_owned())
            })?;
            if end > bytes.len() {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "truncated file payload for `{}`",
                    entry.name
                )));
            }
            files.push((entry.name, bytes[cursor..end].to_vec()));
            cursor = end;
        }
        if cursor != bytes.len() {
            return Err(RuntimeStoreError::InvalidArchive(
                "trailing bytes after archive payload".to_owned(),
            ));
        }
        Ok(Self {
            abi_hash: header.abi_hash,
            files,
        })
    }

    /// Returns the archive's `abi_hash`.
    #[must_use]
    pub fn abi_hash(&self) -> &str {
        &self.abi_hash
    }

    /// Returns the decoded `(relative_path, bytes)` entries.
    #[must_use]
    pub fn files(&self) -> &[(String, Vec<u8>)] {
        &self.files
    }
}

/// Summary returned by [`RuntimeStore::gc`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    /// `<abi_hash>/<bundle_sha256>` entries preserved because they were referenced.
    pub preserved: Vec<String>,
    /// `<abi_hash>/<bundle_sha256>` entries reclaimed during GC.
    pub removed: Vec<String>,
    /// Approximate bytes reclaimed from disk.
    pub reclaimed_bytes: u64,
}

/// Active lease over a preloaded shared native runtime (`libstd` + optional
/// `cordis-plugin-sdk` dylib) tied to [`StabbyLoadedLibrary`].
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
    bundle_sha256: String,
    store_dir: PathBuf,
    std_filename: String,
    sdk_filename: Option<String>,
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
        &self.bundle_sha256
    }

    /// Returns the hash-addressed directory containing the runtime libraries.
    #[must_use]
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// Returns the `libstd` filename inside [`Self::store_dir`].
    #[must_use]
    pub fn std_filename(&self) -> &str {
        &self.std_filename
    }

    /// Returns the optional `cordis-plugin-sdk` dylib filename inside [`Self::store_dir`].
    #[must_use]
    pub fn sdk_filename(&self) -> Option<&str> {
        self.sdk_filename.as_deref()
    }

    /// On macOS, creates `@loader_path` symlinks inside `stage_dir` pointing to
    /// this runtime's shared libraries in the hash-addressed store.
    #[cfg(target_os = "macos")]
    pub(crate) fn stage_macos_symlinks(&self, stage_dir: &Path) -> Result<(), RuntimeStoreError> {
        use std::os::unix::fs::symlink;
        let std_src = self.store_dir.join(&self.std_filename);
        let std_dst = stage_dir.join(&self.std_filename);
        if !std_dst.exists() {
            symlink(&std_src, &std_dst)?;
        }
        if let Some(ref sdk_file) = self.sdk_filename {
            let sdk_src = self.store_dir.join(sdk_file);
            let sdk_dst = stage_dir.join(sdk_file);
            if !sdk_dst.exists() {
                symlink(&sdk_src, &sdk_dst)?;
            }
        }
        Ok(())
    }
}

/// Content- and ABI-hash-addressed shared native runtime store (`S2`).
///
/// Layout: `<store_root>/runtimes/<abi_hash>/<bundle_sha256>/...`
#[derive(Debug)]
pub struct RuntimeStore {
    root: PathBuf,
    preloaded: Mutex<HashMap<(String, String), Weak<PreloadedRuntime>>>,
}

impl RuntimeStore {
    /// Creates a [`RuntimeStore`] rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            preloaded: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the root directory of this store.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the hash-addressed directory `<root>/runtimes/<abi_hash>/<bundle_sha256>`.
    #[must_use]
    pub fn runtime_dir(&self, abi_hash: &str, bundle_sha256: &str) -> PathBuf {
        self.root
            .join("runtimes")
            .join(abi_hash)
            .join(bundle_sha256)
    }

    /// Returns the `(host_triple, target_triple)`-keyed dev archive directory
    /// inside a runtime store entry.
    #[must_use]
    pub fn sdk_meta_dir(
        &self,
        abi_hash: &str,
        bundle_sha256: &str,
        host_triple: &str,
        target_triple: &str,
    ) -> PathBuf {
        self.runtime_dir(abi_hash, bundle_sha256)
            .join("sdk-meta")
            .join(format!("{host_triple}__{target_triple}"))
    }

    /// Installs a runtime archive or single-library payload into the store
    /// after strictly verifying `SHA-256(bytes) == deps.bundle_sha256` and
    /// committing atomically via a temporary sibling directory.
    pub fn install_verified_bytes(
        &self,
        deps: &RuntimeDeps,
        bytes: &[u8],
    ) -> Result<PathBuf, RuntimeStoreError> {
        deps.validate()?;
        let actual = compute_sha256_hex(bytes);
        if actual != deps.bundle_sha256 {
            return Err(RuntimeStoreError::Sha256Mismatch {
                expected: deps.bundle_sha256.clone(),
                actual,
            });
        }

        let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
        if target_dir.is_dir() && target_dir.join(&deps.filename).is_file() {
            return Ok(target_dir);
        }

        let abi_parent = self.root.join("runtimes").join(&deps.abi_hash);
        create_private_dir_all(&abi_parent)?;

        let nonce = TEMP_DIR_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp_dir = abi_parent.join(format!(
            ".tmp-{}-{}-{nonce:08x}",
            deps.bundle_sha256,
            std::process::id()
        ));
        create_private_dir(&tmp_dir)?;

        let unpack_result: Result<(), RuntimeStoreError> = (|| {
            if bytes.len() >= RUNTIME_ARCHIVE_MAGIC.len()
                && &bytes[..RUNTIME_ARCHIVE_MAGIC.len()] == RUNTIME_ARCHIVE_MAGIC
            {
                let archive = RuntimeArchive::decode(bytes)?;
                if archive.abi_hash() != deps.abi_hash {
                    return Err(RuntimeStoreError::InvalidArchive(format!(
                        "archive abi_hash `{}` does not match expected `{}`",
                        archive.abi_hash(),
                        deps.abi_hash
                    )));
                }
                for (rel_name, content) in archive.files() {
                    let dest = tmp_dir.join(rel_name);
                    if let Some(parent) = dest.parent() {
                        create_private_dir_all(parent)?;
                    }
                    fs::write(&dest, content)?;
                }
            } else {
                // Single-file library payload (e.g. direct `file://` mirror of a `.so`/`.dylib`/`.dll`).
                fs::write(tmp_dir.join(&deps.filename), bytes)?;
            }

            if !tmp_dir.join(&deps.filename).is_file() {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "installed runtime missing declared file `{}`",
                    deps.filename
                )));
            }
            if let Some(ref sdk_file) = deps.sdk_filename
                && !tmp_dir.join(sdk_file).is_file()
            {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "installed runtime missing declared sdk_filename `{sdk_file}`"
                )));
            }
            Ok(())
        })();

        if let Err(err) = unpack_result {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(err);
        }

        match fs::rename(&tmp_dir, &target_dir) {
            Ok(()) => Ok(target_dir),
            Err(_) if target_dir.is_dir() && target_dir.join(&deps.filename).is_file() => {
                // Another thread/process won the atomic commit race.
                let _ = fs::remove_dir_all(&tmp_dir);
                Ok(target_dir)
            }
            Err(err) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                Err(RuntimeStoreError::Io(err))
            }
        }
    }

    /// Ensures the runtime described by `deps` is present and SHA-256 verified
    /// in the local store, auto-fetching from `deps.url` (`file://` or `http(s)://`)
    /// if missing.
    pub fn ensure_runtime(&self, deps: &RuntimeDeps) -> Result<PathBuf, RuntimeStoreError> {
        deps.validate()?;
        let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
        let std_present = target_dir.join(&deps.filename).is_file();
        let sdk_present = deps
            .sdk_filename
            .as_ref()
            .is_none_or(|f| target_dir.join(f).is_file());
        if std_present && sdk_present {
            return Ok(target_dir);
        }

        let Some(ref url) = deps.url else {
            return Err(RuntimeStoreError::NotFound {
                abi_hash: deps.abi_hash.clone(),
                bundle_sha256: deps.bundle_sha256.clone(),
            });
        };
        let fetched = fetch_url_bytes(url)?;
        self.install_verified_bytes(deps, &fetched)
    }

    /// Ensures the runtime is installed and returns a shared [`Arc<PreloadedRuntime>`]
    /// lease ready for [`crate::StabbyExecutor::load_with_runtime`].
    pub fn preload(&self, deps: &RuntimeDeps) -> Result<Arc<PreloadedRuntime>, RuntimeStoreError> {
        let store_dir = self.ensure_runtime(deps)?;
        let key = (deps.abi_hash.clone(), deps.bundle_sha256.clone());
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

    /// Sweeps unreferenced runtime directories under `<root>/runtimes/`,
    /// preserving any entry whose `bundle_sha256` or `<abi_hash>/<bundle_sha256>`
    /// is listed in `referenced_hashes`.
    pub fn gc(&self, referenced_hashes: &HashSet<String>) -> Result<GcReport, RuntimeStoreError> {
        let runtimes_root = self.root.join("runtimes");
        let mut report = GcReport {
            preserved: Vec::new(),
            removed: Vec::new(),
            reclaimed_bytes: 0,
        };
        if !runtimes_root.is_dir() {
            return Ok(report);
        }

        let mut abi_dirs: Vec<PathBuf> = fs::read_dir(&runtimes_root)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        abi_dirs.sort();

        for abi_dir in abi_dirs {
            let Some(abi_name) = abi_dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let mut bundle_dirs: Vec<PathBuf> = fs::read_dir(&abi_dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            bundle_dirs.sort();

            for bundle_dir in bundle_dirs {
                let Some(bundle_name) = bundle_dir.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if bundle_name.starts_with(".tmp-") {
                    continue;
                }
                let composite = format!("{abi_name}/{bundle_name}");
                if referenced_hashes.contains(bundle_name) || referenced_hashes.contains(&composite) {
                    report.preserved.push(composite);
                } else {
                    let bytes = dir_size_bytes(&bundle_dir);
                    fs::remove_dir_all(&bundle_dir)?;
                    report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                    report.removed.push(composite);
                }
            }

            // Clean up empty `<abi_hash>` parent directory.
            if fs::read_dir(&abi_dir)?.next().is_none() {
                let _ = fs::remove_dir(&abi_dir);
            }
        }

        Ok(report)
    }
}

fn preload_from_dir(
    deps: &RuntimeDeps,
    store_dir: PathBuf,
) -> Result<PreloadedRuntime, RuntimeStoreError> {
    #[cfg(target_os = "linux")]
    let _loaded_handles = {
        let mut handles = Vec::new();
        let std_path = store_dir.join(&deps.filename);
        verify_elf_soname_if_present(&std_path, &deps.soname)?;
        handles.push(dlopen_rtld_local(&std_path)?);

        if let Some(ref sdk_file) = deps.sdk_filename {
            let sdk_path = store_dir.join(sdk_file);
            if let Some(ref expected_sdk_soname) = deps.sdk_soname {
                verify_elf_soname_if_present(&sdk_path, expected_sdk_soname)?;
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

/// Reads an ELF file's `DT_SONAME` dynamic entry, if present.
#[cfg(target_os = "linux")]
pub fn read_elf_soname(bytes: &[u8]) -> Option<String> {
    use object::Endianness;
    use object::elf;
    use object::read::elf::{Dyn, ElfFile32, ElfFile64, SectionHeader};
    if let Ok(file) = ElfFile64::<Endianness>::parse(bytes) {
        let endian = file.endian();
        let sections = file.elf_section_table();
        for section in sections.iter() {
            if let Ok(Some((entries, strtab_idx))) = section.dynamic(endian, bytes)
                && let Ok(strtab) = sections.strings(endian, bytes, strtab_idx)
            {
                for entry in entries {
                    if entry.d_tag(endian) == u64::from(elf::DT_SONAME)
                        && let Ok(name) = strtab.get(entry.d_val(endian) as u32)
                    {
                        return Some(String::from_utf8_lossy(name).into_owned());
                    }
                }
            }
        }
        return None;
    }
    if let Ok(file) = ElfFile32::<Endianness>::parse(bytes) {
        let endian = file.endian();
        let sections = file.elf_section_table();
        for section in sections.iter() {
            if let Ok(Some((entries, strtab_idx))) = section.dynamic(endian, bytes)
                && let Ok(strtab) = sections.strings(endian, bytes, strtab_idx)
            {
                for entry in entries {
                    if entry.d_tag(endian) == elf::DT_SONAME
                        && let Ok(name) = strtab.get(entry.d_val(endian))
                    {
                        return Some(String::from_utf8_lossy(name).into_owned());
                    }
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn verify_elf_soname_if_present(path: &Path, expected: &str) -> Result<(), RuntimeStoreError> {
    let bytes = fs::read(path)?;
    if let Some(found) = read_elf_soname(&bytes)
        && found != expected
    {
        return Err(RuntimeStoreError::SonameMismatch {
            path: path.to_path_buf(),
            expected: expected.to_owned(),
            found,
        });
    }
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

fn fetch_url_bytes(url: &str) -> Result<Vec<u8>, RuntimeStoreError> {
    if let Some(file_path) = url.strip_prefix("file://") {
        let path = Path::new(file_path);
        return fs::read(path).map_err(|err| RuntimeStoreError::FetchFailed {
            url: url.to_owned(),
            detail: err.to_string(),
        });
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let output = std::process::Command::new("curl")
            .args(["-fsSL", url])
            .output()
            .map_err(|err| RuntimeStoreError::FetchFailed {
                url: url.to_owned(),
                detail: format!("failed to invoke curl: {err}"),
            })?;
        if !output.status.success() {
            return Err(RuntimeStoreError::FetchFailed {
                url: url.to_owned(),
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        return Ok(output.stdout);
    }
    Err(RuntimeStoreError::FetchFailed {
        url: url.to_owned(),
        detail: "unsupported URL scheme (expected file://, http://, or https://)".to_owned(),
    })
}

fn validate_hex_hash(value: &str, expected_len: usize, field: &str) -> Result<(), RuntimeStoreError> {
    if value.len() != expected_len
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(RuntimeStoreError::InvalidDescriptor(format!(
            "{field} `{value}` must be {expected_len} lowercase hex characters"
        )));
    }
    Ok(())
}

fn validate_single_filename(name: &str, field: &str) -> Result<(), RuntimeStoreError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        return Err(RuntimeStoreError::InvalidDescriptor(format!(
            "{field} `{name}` must be a single safe filename"
        )));
    }
    Ok(())
}

fn validate_safe_rel_path(rel: &str) -> Result<(), RuntimeStoreError> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(RuntimeStoreError::InvalidArchive(format!(
            "unsafe archive path `{rel}`"
        )));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(RuntimeStoreError::InvalidArchive(format!(
            "absolute archive path `{rel}` forbidden"
        )));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "path traversal component in `{rel}` forbidden"
                )));
            }
        }
    }
    if !has_normal {
        return Err(RuntimeStoreError::InvalidArchive(
            "empty archive path".to_owned(),
        ));
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}
