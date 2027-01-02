//! Content- and ABI-hash-addressed shared native runtime store (`S2`).
//!
//! Owns pure archive verification (including `object`-based ELF `DT_SONAME`
//! inspection), extraction, atomic installation, and garbage collection.
//! OS `dlopen` preloading (`PreloadedRuntime`) remains in `cordis-executor`.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cordis_permissions_contract::is_symlink_or_reparse;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::fetcher::{DEFAULT_MAX_FETCH_BYTES, FetchError, RuntimeFetcher};
use crate::safe_fs::{self, ConfinedDir, SafeFsError};
use crate::types::{SafeRelPath, Sha256Digest, TargetTriple, validate_abi_hash};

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
    /// Runtime not present in store and no fetch URL or fetcher was configured.
    #[error("runtime `{abi_hash}/{bundle_sha256}` is not installed and cannot be fetched")]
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
    #[error("failed to fetch runtime: {0}")]
    Fetch(#[from] FetchError),
    /// Confined filesystem security violation or error.
    #[error("runtime store safe_fs error: {0}")]
    SafeFs(#[from] SafeFsError),
    /// Underlying filesystem I/O error.
    #[error("runtime store I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Non-circular build-input metadata used to compute the 16-hex `abi_hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiHashInputs {
    /// Full `rustc --version --verbose` release/commit identifier.
    pub rustc_version: String,
    /// Strict Version Hash (SVH) suffix of `libstd-<svh>`.
    pub std_svh: String,
    /// Target triple (e.g. `x86_64-unknown-linux-gnu`).
    pub target_triple: TargetTriple,
    /// Panic strategy (`unwind` or `abort`).
    pub panic_mode: String,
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
        hasher.update(self.target_triple.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.panic_mode.as_bytes());
        let digest = hasher.finalize();
        crate::types::lower_hex_string::<16>(&digest[..8])
    }
}

/// Single crate entry inside `sdk-meta/manifest.json` (dev-only archive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    pub artifact_filename: SafeRelPath,
}

/// Build-time-only `(host_triple, target_triple)`-keyed dev archive manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdkMetaManifest {
    /// Developer host triple (must match when compiling with `--shared-runtime`).
    pub host_triple: TargetTriple,
    /// Plugin target triple.
    pub target_triple: TargetTriple,
    /// 16-hex build-input ABI hash.
    pub abi_hash: String,
    /// 64-hex content hash of the corresponding runtime archive.
    #[serde(with = "crate::types::serde_bare_hex")]
    pub bundle_sha256: Sha256Digest,
    /// Exact `rustc` version string used to produce the archive.
    pub rustc_version: String,
    /// `DT_SONAME` / install name / DLL name of shared `libstd`.
    pub std_soname: String,
    /// Optional `DT_SONAME` / install name / DLL name of shared `cordis-plugin-sdk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_soname: Option<String>,
    /// Optional Windows MSVC COFF import library filename (`cordis_plugin_sdk_<abi_hash>.dll.lib`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_import_lib: Option<SafeRelPath>,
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

    /// Validates internal hashes and verifies that `current_host` matches `self.host_triple`.
    pub fn validate_for_host(&self, current_host: &TargetTriple) -> Result<(), RuntimeStoreError> {
        validate_abi_hash(&self.abi_hash)
            .map_err(|e| RuntimeStoreError::InvalidDescriptor(e.to_string()))?;
        if self.host_triple != *current_host {
            return Err(RuntimeStoreError::InvalidDescriptor(format!(
                "sdk-meta host_triple mismatch: manifest requires `{}`, current host is `{}`",
                self.host_triple, current_host
            )));
        }
        Ok(())
    }
}

/// Complete cache key covering every file and SONAME component of a [`RuntimeDeps`] entry.
///
/// Prevents cache collisions between `--shared-std` (`sdk_filename: None`) and
/// `--shared-runtime` (`sdk_filename: Some(...)`) plugins sharing the same archive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RuntimeCacheKey {
    /// 16-lowercase-hex ABI hash.
    pub abi_hash: String,
    /// 64-lowercase-hex archive SHA-256.
    pub bundle_sha256: Sha256Digest,
    /// Shared `libstd` filename.
    pub filename: SafeRelPath,
    /// Optional shared `cordis-plugin-sdk` dylib filename.
    pub sdk_filename: Option<SafeRelPath>,
    /// Optional expected `cordis-plugin-sdk` `DT_SONAME`.
    pub sdk_soname: Option<String>,
}

/// Plugin-declared shared native runtime dependency metadata (`runtime_deps`).
///
/// Read from `cordis.bundle.json` **before** calling `dlopen` on a native plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDeps {
    /// 16-lowercase-hex deterministic ABI input hash.
    pub abi_hash: String,
    /// 64-lowercase-hex SHA-256 content hash of the runtime archive or payload.
    #[serde(with = "crate::types::serde_bare_hex")]
    pub bundle_sha256: Sha256Digest,
    /// Expected `DT_SONAME` (Linux), `@rpath` basename (macOS), or DLL name (Windows) of `libstd`.
    pub soname: String,
    /// Single filename of `libstd` inside `<store_root>/runtimes/<abi_hash>/<bundle_sha256>/`.
    pub filename: SafeRelPath,
    /// Optional `DT_SONAME` / install name / DLL name of `cordis-plugin-sdk` dylib.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_soname: Option<String>,
    /// Optional single filename of `cordis-plugin-sdk` dylib inside the store directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_filename: Option<SafeRelPath>,
    /// Optional auto-fetch URL (`file://...` local mirror or `https://...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl RuntimeDeps {
    /// Validates hashes, single-segment filenames, and SONAME invariants fail-closed.
    pub fn validate(&self) -> Result<(), RuntimeStoreError> {
        validate_abi_hash(&self.abi_hash)
            .map_err(|e| RuntimeStoreError::InvalidDescriptor(e.to_string()))?;
        if !self.filename.is_single_filename() {
            return Err(RuntimeStoreError::InvalidDescriptor(format!(
                "filename `{}` must be a single safe filename",
                self.filename
            )));
        }
        if self.soname.trim().is_empty() || self.soname.contains('\0') {
            return Err(RuntimeStoreError::InvalidDescriptor(
                "soname must be non-empty and contain no NUL bytes".to_owned(),
            ));
        }
        if let Some(ref sdk_file) = self.sdk_filename
            && !sdk_file.is_single_filename()
        {
            return Err(RuntimeStoreError::InvalidDescriptor(format!(
                "sdk_filename `{sdk_file}` must be a single safe filename"
            )));
        }
        if let Some(ref sdk_so) = self.sdk_soname {
            if sdk_so.trim().is_empty() || sdk_so.contains('\0') {
                return Err(RuntimeStoreError::InvalidDescriptor(
                    "sdk_soname must be non-empty and contain no NUL bytes".to_owned(),
                ));
            }
            if self.sdk_filename.is_none() {
                return Err(RuntimeStoreError::InvalidDescriptor(
                    "sdk_soname requires sdk_filename to be specified".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Returns the full [`RuntimeCacheKey`] covering `(abi_hash, bundle_sha256, filename, sdk_filename, sdk_soname)`.
    #[must_use]
    pub fn cache_key(&self) -> RuntimeCacheKey {
        RuntimeCacheKey {
            abi_hash: self.abi_hash.clone(),
            bundle_sha256: self.bundle_sha256,
            filename: self.filename.clone(),
            sdk_filename: self.sdk_filename.clone(),
            sdk_soname: self.sdk_soname.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeArchiveHeader {
    abi_hash: String,
    files: Vec<RuntimeArchiveFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeArchiveFileEntry {
    name: SafeRelPath,
    len: usize,
}

/// Builder/encoder for deterministic Cordis native runtime archives (`CORDISRT` v1).
#[derive(Debug, Clone)]
pub struct RuntimeArchive {
    abi_hash: String,
    files: Vec<(SafeRelPath, Vec<u8>)>,
}

impl RuntimeArchive {
    /// Creates a new archive targeting `abi_hash`.
    pub fn new(abi_hash: impl Into<String>) -> Result<Self, RuntimeStoreError> {
        let abi_hash = abi_hash.into();
        validate_abi_hash(&abi_hash)
            .map_err(|e| RuntimeStoreError::InvalidDescriptor(e.to_string()))?;
        Ok(Self {
            abi_hash,
            files: Vec::new(),
        })
    }

    /// Adds a file entry (validated [`SafeRelPath`]). Rejects duplicate entry names.
    pub fn add_file(
        &mut self,
        name: SafeRelPath,
        bytes: Vec<u8>,
    ) -> Result<&mut Self, RuntimeStoreError> {
        if self.files.iter().any(|(existing, _)| existing == &name) {
            return Err(RuntimeStoreError::InvalidArchive(format!(
                "duplicate archive entry `{name}`"
            )));
        }
        self.files.push((name, bytes));
        Ok(self)
    }

    /// Encodes the archive deterministically and returns `(archive_bytes, bundle_sha256)`.
    pub fn encode(&self) -> Result<(Vec<u8>, Sha256Digest), RuntimeStoreError> {
        let mut sorted: Vec<(&SafeRelPath, &[u8])> =
            self.files.iter().map(|(n, b)| (n, b.as_slice())).collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));

        let header = RuntimeArchiveHeader {
            abi_hash: self.abi_hash.clone(),
            files: sorted
                .iter()
                .map(|(name, bytes)| RuntimeArchiveFileEntry {
                    name: (*name).clone(),
                    len: bytes.len(),
                })
                .collect(),
        };
        let header_json = serde_json::to_vec(&header)
            .map_err(|e| RuntimeStoreError::InvalidArchive(e.to_string()))?;
        let header_len = u32::try_from(header_json.len()).map_err(|_| {
            RuntimeStoreError::InvalidArchive("archive header too large".to_owned())
        })?;

        let total_payload: usize = sorted.iter().map(|(_, b)| b.len()).sum();
        let mut out = Vec::with_capacity(8 + 1 + 4 + header_json.len() + total_payload);
        out.extend_from_slice(RUNTIME_ARCHIVE_MAGIC);
        out.push(RUNTIME_ARCHIVE_VERSION);
        out.extend_from_slice(&header_len.to_le_bytes());
        out.extend_from_slice(&header_json);
        for (_, bytes) in sorted {
            out.extend_from_slice(bytes);
        }
        let sha = crate::types::sha256_of(&out);
        Ok((out, sha))
    }

    /// Decodes a [`RuntimeArchive`] byte stream after validating headers, paths, and bounds.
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
        let header_end = 13usize.checked_add(header_len).ok_or_else(|| {
            RuntimeStoreError::InvalidArchive("header length overflow".to_owned())
        })?;
        if header_end > bytes.len() {
            return Err(RuntimeStoreError::InvalidArchive(
                "truncated archive header".to_owned(),
            ));
        }
        let header: RuntimeArchiveHeader =
            serde_json::from_slice(&bytes[13..header_end]).map_err(|e| {
                RuntimeStoreError::InvalidArchive(format!("malformed header JSON: {e}"))
            })?;
        validate_abi_hash(&header.abi_hash)
            .map_err(|e| RuntimeStoreError::InvalidArchive(e.to_string()))?;

        let mut seen = HashSet::with_capacity(header.files.len());
        let mut cursor = header_end;
        let mut files = Vec::with_capacity(header.files.len());
        for entry in header.files {
            if !seen.insert(entry.name.clone()) {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "duplicate archive entry `{}`",
                    entry.name
                )));
            }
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
    pub fn files(&self) -> &[(SafeRelPath, Vec<u8>)] {
        &self.files
    }
}

/// Reads an ELF binary's `DT_SONAME` dynamic entry via `object`, if present.
///
/// Works cross-platform (pure Rust ELF parser) and returns `None` for non-ELF files
/// or ELF binaries without a `DT_SONAME` entry.
#[must_use]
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

/// Verifies that if `bytes` is an ELF binary declaring `DT_SONAME`, it matches `expected`.
pub fn verify_elf_soname(
    bytes: &[u8],
    expected: &str,
    path: &Path,
) -> Result<(), RuntimeStoreError> {
    if let Some(found) = read_elf_soname(bytes)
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

/// Content- and ABI-hash-addressed shared native runtime store (`S2`).
///
/// Layout: `<store_root>/runtimes/<abi_hash>/<bundle_sha256>/...`
///
/// Pure archive verification, extraction, installation, and GC; OS `dlopen`
/// preloading lives in `cordis-executor`.
pub struct RuntimeStore {
    root: PathBuf,
    fetcher: Option<Arc<dyn RuntimeFetcher>>,
    max_fetch_bytes: u64,
}

impl std::fmt::Debug for RuntimeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeStore")
            .field("root", &self.root)
            .field("has_fetcher", &self.fetcher.is_some())
            .field("max_fetch_bytes", &self.max_fetch_bytes)
            .finish()
    }
}

impl RuntimeStore {
    /// Creates a [`RuntimeStore`] rooted at `root` with no auto-fetch backend (fail-closed).
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            fetcher: None,
            max_fetch_bytes: DEFAULT_MAX_FETCH_BYTES,
        }
    }

    /// Attaches a [`RuntimeFetcher`] used by [`Self::ensure_runtime`] on cache misses.
    #[must_use]
    pub fn with_fetcher(mut self, fetcher: Arc<dyn RuntimeFetcher>) -> Self {
        self.fetcher = Some(fetcher);
        self
    }

    /// Sets the maximum allowed archive download size in bytes.
    #[must_use]
    pub fn with_max_fetch_bytes(mut self, max_bytes: u64) -> Self {
        self.max_fetch_bytes = max_bytes;
        self
    }

    /// Returns the root directory of this store.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the hash-addressed directory `<root>/runtimes/<abi_hash>/<bundle_sha256>`.
    #[must_use]
    pub fn runtime_dir(&self, abi_hash: &str, bundle_sha256: &Sha256Digest) -> PathBuf {
        self.root
            .join("runtimes")
            .join(abi_hash)
            .join(bundle_sha256.as_hex())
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
        self.runtime_dir(abi_hash, bundle_sha256)
            .join("sdk-meta")
            .join(format!("{host_triple}__{target_triple}"))
    }

    /// Scans installed runtimes under `<root>/runtimes/<abi_hash>/<bundle_sha256>/sdk-meta/<host>__<target>`
    /// and selects the unique valid `sdk-meta` manifest matching `(host_triple, target_triple)`.
    ///
    /// Fails closed when 0 or more than 1 valid manifests match.
    pub fn discover_unique_sdk_meta(
        &self,
        host_triple: &TargetTriple,
        target_triple: &TargetTriple,
    ) -> Result<(String, Sha256Digest, SdkMetaManifest, PathBuf), RuntimeStoreError> {
        let runtimes_root = self.root.join("runtimes");
        let abi_entries = match fs::read_dir(&runtimes_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(RuntimeStoreError::InvalidDescriptor(format!(
                    "no valid sdk-meta manifest found under '{}' for {host_triple}__{target_triple} (refusing to silently fall back)",
                    runtimes_root.display()
                )));
            }
            Err(err) => return Err(RuntimeStoreError::Io(err)),
        };

        let mut matches: Vec<(String, Sha256Digest, SdkMetaManifest, PathBuf)> = Vec::new();
        for abi_entry in abi_entries {
            let Ok(abi_entry) = abi_entry else {
                continue;
            };
            let abi_name = abi_entry.file_name();
            let Some(abi_hash) = abi_name.to_str() else {
                continue;
            };
            if validate_abi_hash(abi_hash).is_err()
                || !abi_entry.file_type().is_ok_and(|ft| ft.is_dir())
            {
                continue;
            }
            let Ok(sha_entries) = fs::read_dir(abi_entry.path()) else {
                continue;
            };
            for sha_entry in sha_entries {
                let Ok(sha_entry) = sha_entry else {
                    continue;
                };
                let sha_name = sha_entry.file_name();
                let Some(sha_str) = sha_name.to_str() else {
                    continue;
                };
                let Ok(bundle_sha256) = Sha256Digest::parse_hex(sha_str) else {
                    continue;
                };
                if !sha_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let sdk_meta_dir =
                    self.sdk_meta_dir(abi_hash, &bundle_sha256, host_triple, target_triple);
                let manifest_path = sdk_meta_dir.join("manifest.json");
                let Ok(bytes) = safe_fs::read_regular_file_bounded(
                    &manifest_path,
                    crate::schema::MAX_BUNDLE_MANIFEST_BYTES,
                    safe_fs::SymlinkPolicy::NoFollow,
                ) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_slice::<SdkMetaManifest>(&bytes) else {
                    continue;
                };
                if meta.validate_for_host(host_triple).is_err()
                    || meta.target_triple != *target_triple
                    || meta.abi_hash != abi_hash
                    || meta.bundle_sha256 != bundle_sha256
                {
                    continue;
                }
                matches.push((abi_hash.to_owned(), bundle_sha256, meta, sdk_meta_dir));
            }
        }

        match matches.len() {
            1 => Ok(matches.pop().expect("len == 1")),
            0 => Err(RuntimeStoreError::InvalidDescriptor(format!(
                "no valid sdk-meta manifest found under '{}' for {host_triple}__{target_triple} (refusing to silently fall back)",
                runtimes_root.display()
            ))),
            n => Err(RuntimeStoreError::InvalidDescriptor(format!(
                "multiple ({n}) valid sdk-meta manifests found under '{}' for {host_triple}__{target_triple}; pass --abi-hash and --bundle-sha256 explicitly (refusing to silently fall back)",
                runtimes_root.display()
            ))),
        }
    }

    /// Unified directory completeness and ELF `DT_SONAME` integrity predicate for `deps`.
    ///
    /// Verifies that `<store_dir>` exists and contains confined regular files for both
    /// `deps.filename` (matching `deps.soname` if ELF) and, when declared, `deps.sdk_filename`
    /// (matching `deps.sdk_soname` if ELF).
    pub fn is_installed_complete(&self, deps: &RuntimeDeps) -> Result<bool, RuntimeStoreError> {
        deps.validate()?;
        let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
        verify_installed_dir(&target_dir, deps, self.max_fetch_bytes)
    }

    /// Installs a runtime archive or single-library payload into the store
    /// after strictly verifying `SHA-256(bytes) == deps.bundle_sha256`, verifying
    /// declared `filename` / `sdk_filename` presence and ELF `DT_SONAME`s, and
    /// committing atomically via a temporary sibling directory.
    pub fn install_verified_bytes(
        &self,
        deps: &RuntimeDeps,
        bytes: &[u8],
    ) -> Result<PathBuf, RuntimeStoreError> {
        deps.validate()?;
        let actual = crate::types::sha256_of(bytes);
        if actual != deps.bundle_sha256 {
            return Err(RuntimeStoreError::Sha256Mismatch {
                expected: deps.bundle_sha256.to_hex(),
                actual: actual.to_hex(),
            });
        }

        let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
        if matches!(self.is_installed_complete(deps), Ok(true)) {
            return Ok(target_dir);
        }

        let abi_parent = self.root.join("runtimes").join(&deps.abi_hash);
        safe_fs::ensure_private_dir(&abi_parent)?;

        struct TempDirGuard {
            path: Option<PathBuf>,
        }
        impl TempDirGuard {
            fn path(&self) -> &Path {
                self.path.as_deref().expect("TempDirGuard still armed")
            }
            fn disarm(&mut self) {
                self.path = None;
            }
        }
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                if let Some(path) = self.path.take() {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }

        let nonce = TEMP_DIR_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp_dir = abi_parent.join(format!(
            ".tmp-{}-{}-{nonce:08x}",
            deps.bundle_sha256.as_hex(),
            std::process::id()
        ));
        safe_fs::create_private_dir(&tmp_dir)?;
        let mut guard = TempDirGuard {
            path: Some(tmp_dir),
        };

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
                if let Some(parent_str) = rel_name.as_str().rsplit_once('/').map(|(p, _)| p) {
                    let parent_rel = SafeRelPath::parse(parent_str)
                        .map_err(|e| RuntimeStoreError::InvalidArchive(e.to_string()))?;
                    safe_fs::mkdir_confined(guard.path(), &parent_rel)?;
                }
                fs::write(guard.path().join(rel_name.as_path()), content)?;
            }
        } else {
            fs::write(guard.path().join(deps.filename.as_path()), bytes)?;
        }

        verify_staged_dir(guard.path(), deps, self.max_fetch_bytes)?;

        // Serialize commit and stale-directory recovery per (abi_hash, bundle_sha256)
        // across threads and processes via an exclusive advisory lock file outside `runtimes/`.
        let locks_dir = self.root.join(".locks");
        safe_fs::ensure_private_dir(&locks_dir)?;
        let lock_path = locks_dir.join(format!(
            "{}-{}.lock",
            deps.abi_hash,
            deps.bundle_sha256.as_hex()
        ));
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock()?;
        let _lock_guard = lock_file;

        if matches!(self.is_installed_complete(deps), Ok(true)) {
            return Ok(target_dir);
        }

        match fs::rename(guard.path(), &target_dir) {
            Ok(()) => {
                guard.disarm();
                Ok(target_dir)
            }
            Err(err) => {
                if matches!(self.is_installed_complete(deps), Ok(true)) {
                    return Ok(target_dir);
                }
                // Recover from an incomplete/corrupted pre-existing target directory
                // (or dangling symlink) under the per-bundle lock and retry once.
                if let Ok(meta) = fs::symlink_metadata(&target_dir) {
                    if is_symlink_or_reparse(&meta) {
                        if fs::remove_file(&target_dir).is_err() {
                            let _ = fs::remove_dir(&target_dir);
                        }
                    } else if meta.is_file() {
                        let _ = fs::remove_file(&target_dir);
                    } else {
                        static STALE_SEQ: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(1);
                        let stale_dir = target_dir.with_file_name(format!(
                            ".stale-{}-{}",
                            std::process::id(),
                            STALE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        ));
                        if fs::rename(&target_dir, &stale_dir).is_ok() {
                            let _ = fs::remove_dir_all(&stale_dir);
                        } else {
                            let _ = fs::remove_dir_all(&target_dir);
                        }
                    }
                    match fs::rename(guard.path(), &target_dir) {
                        Ok(()) => {
                            guard.disarm();
                            return Ok(target_dir);
                        }
                        Err(_) if matches!(self.is_installed_complete(deps), Ok(true)) => {
                            return Ok(target_dir);
                        }
                        Err(retry_err) => return Err(RuntimeStoreError::Io(retry_err)),
                    }
                }
                Err(RuntimeStoreError::Io(err))
            }
        }
    }

    /// Ensures the runtime described by `deps` is present and verified in the local store,
    /// fetching from `deps.url` via the configured [`RuntimeFetcher`] on a cache miss.
    pub fn ensure_runtime(&self, deps: &RuntimeDeps) -> Result<PathBuf, RuntimeStoreError> {
        deps.validate()?;
        let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
        if matches!(self.is_installed_complete(deps), Ok(true)) {
            return Ok(target_dir);
        }

        let Some(ref url) = deps.url else {
            return Err(RuntimeStoreError::NotFound {
                abi_hash: deps.abi_hash.clone(),
                bundle_sha256: deps.bundle_sha256.to_hex(),
            });
        };
        let Some(ref fetcher) = self.fetcher else {
            return Err(RuntimeStoreError::NotFound {
                abi_hash: deps.abi_hash.clone(),
                bundle_sha256: deps.bundle_sha256.to_hex(),
            });
        };
        let fetched = fetcher.fetch(url, self.max_fetch_bytes)?;
        self.install_verified_bytes(deps, &fetched)
    }

    /// Sweeps unreferenced runtime directories under `<root>/runtimes/`, preserving any
    /// entry whose `bundle_sha256` or `<abi_hash>/<bundle_sha256>` is in `referenced_hashes`.
    pub fn gc(&self, referenced_hashes: &HashSet<String>) -> Result<GcReport, RuntimeStoreError> {
        let runtimes_root = self.root.join("runtimes");
        let mut report = GcReport {
            preserved: Vec::new(),
            removed: Vec::new(),
            reclaimed_bytes: 0,
        };
        let Ok(root_meta) = fs::symlink_metadata(&runtimes_root) else {
            return Ok(report);
        };
        if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
            return Ok(report);
        }

        let mut abi_dirs: Vec<PathBuf> = fs::read_dir(&runtimes_root)?
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_type()
                    .is_ok_and(|ft| ft.is_dir() && !ft.is_symlink())
            })
            .map(|e| e.path())
            .collect();
        abi_dirs.sort();

        for abi_dir in abi_dirs {
            let Some(abi_name) = abi_dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let mut bundle_dirs: Vec<PathBuf> = fs::read_dir(&abi_dir)?
                .filter_map(Result::ok)
                .filter(|e| {
                    e.file_type()
                        .is_ok_and(|ft| ft.is_dir() && !ft.is_symlink())
                })
                .map(|e| e.path())
                .collect();
            bundle_dirs.sort();

            for bundle_dir in bundle_dirs {
                let Some(bundle_name) = bundle_dir.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if bundle_name.starts_with(".tmp-") || bundle_name.starts_with(".stale-") {
                    continue;
                }
                let composite = format!("{abi_name}/{bundle_name}");
                if referenced_hashes.contains(bundle_name) || referenced_hashes.contains(&composite)
                {
                    report.preserved.push(composite);
                } else {
                    let bytes = dir_size_bytes(&bundle_dir);
                    match fs::remove_dir_all(&bundle_dir) {
                        Ok(()) => {
                            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                            report.removed.push(composite);
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }

            if fs::read_dir(&abi_dir)?.next().is_none() {
                let _ = fs::remove_dir(&abi_dir);
            }
        }

        Ok(report)
    }
}

fn verify_runtime_dir_files(
    dir: &Path,
    deps: &RuntimeDeps,
    max_bytes: u64,
) -> Result<Result<(), String>, RuntimeStoreError> {
    let confined = match ConfinedDir::open_root(dir) {
        Ok(d) => d,
        Err(SafeFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(Err(format!(
                "installed runtime directory `{}` is missing",
                dir.display()
            )));
        }
        Err(err) => return Err(RuntimeStoreError::SafeFs(err)),
    };

    let std_bytes = match confined.read_file_bounded(&deps.filename, max_bytes) {
        Ok(b) => b,
        Err(SafeFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(Err(format!(
                "installed runtime missing declared file `{}`",
                deps.filename
            )));
        }
        Err(err) => return Err(RuntimeStoreError::SafeFs(err)),
    };
    verify_elf_soname(&std_bytes, &deps.soname, &dir.join(deps.filename.as_path()))?;

    if let Some(ref sdk_file) = deps.sdk_filename {
        let sdk_bytes = match confined.read_file_bounded(sdk_file, max_bytes) {
            Ok(b) => b,
            Err(SafeFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(Err(format!(
                    "installed runtime missing declared sdk_filename `{sdk_file}`"
                )));
            }
            Err(err) => return Err(RuntimeStoreError::SafeFs(err)),
        };
        if let Some(ref expected_sdk_soname) = deps.sdk_soname {
            verify_elf_soname(
                &sdk_bytes,
                expected_sdk_soname,
                &dir.join(sdk_file.as_path()),
            )?;
        }
    }
    Ok(Ok(()))
}

fn verify_installed_dir(
    dir: &Path,
    deps: &RuntimeDeps,
    max_bytes: u64,
) -> Result<bool, RuntimeStoreError> {
    Ok(verify_runtime_dir_files(dir, deps, max_bytes)?.is_ok())
}

fn verify_staged_dir(
    dir: &Path,
    deps: &RuntimeDeps,
    max_bytes: u64,
) -> Result<(), RuntimeStoreError> {
    verify_runtime_dir_files(dir, deps, max_bytes)?.map_err(RuntimeStoreError::InvalidArchive)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                total = total.saturating_add(dir_size_bytes(&entry.path()));
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}
