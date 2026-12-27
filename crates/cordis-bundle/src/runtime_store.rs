//! Content- and ABI-hash-addressed shared native runtime store (`S2`).
//!
//! Owns pure archive verification (including 5-state 64-bit checked ELF `DT_SONAME`
//! inspection), extraction, advisory-locked atomic installation, and orphan-reclaiming
//! garbage collection. OS `dlopen` preloading (`PreloadedRuntime`) remains in `cordis-executor`.

#[cfg(verus)]
use vstd::prelude::*;

#[cfg(not(verus))]
use std::collections::{BTreeMap, HashSet};
#[cfg(not(verus))]
use std::fs;
#[cfg(not(verus))]
use std::io;
#[cfg(not(verus))]
use std::path::{Path, PathBuf};
#[cfg(not(verus))]
use std::sync::Arc;

#[cfg(not(verus))]
use cordis_permissions_contract::is_symlink_or_reparse;
#[cfg(not(verus))]
use serde::{Deserialize, Serialize};
#[cfg(not(verus))]
use sha2::{Digest, Sha256};
#[cfg(not(verus))]
use thiserror::Error;

#[cfg(not(verus))]
use crate::fetcher::{DEFAULT_MAX_FETCH_BYTES, FetchError, RuntimeFetcher};
#[cfg(not(verus))]
use crate::safe_fs::{self, ConfinedDir, SafeFsError};
#[cfg(not(verus))]
use crate::types::{SafeRelPath, Sha256Digest, TargetTriple, encode_lower_hex, validate_abi_hash};

/// Magic header for deterministic Cordis native runtime archives.
pub const RUNTIME_ARCHIVE_MAGIC: &[u8; 8] = b"CORDISRT";

/// Current wire format version for [`RuntimeArchive`].
pub const RUNTIME_ARCHIVE_VERSION: u8 = 1;

/// Maximum serialized JSON header size in a [`RuntimeArchive`] (`1 MiB`).
pub const MAX_ARCHIVE_HEADER_BYTES: usize = 1_048_576;

/// Maximum number of file entries permitted in a single [`RuntimeArchive`].
pub const MAX_ARCHIVE_ENTRIES: usize = 1024;

// ============================================================================
// Layer 0 [L0-VERUS:P3] Formally Verified Archive Frame & ELF Strtab Cores
// ============================================================================

#[cfg(verus)]
verus! {

/// Mathematical little-endian 32-bit unsigned integer decoded from four bytes.
pub open spec fn spec_le_u32(b0: u8, b1: u8, b2: u8, b3: u8) -> int {
    (b0 as int) + (b1 as int) * 256 + (b2 as int) * 65536 + (b3 as int) * 16777216
}

/// Mathematical predicate asserting that `bytes` carries a valid `CORDISRT` v1 frame prefix
/// within `(max_archive_bytes, max_header_bytes)` bounds.
pub open spec fn spec_has_valid_archive_frame_header(
    bytes: Seq<u8>,
    max_archive_bytes: usize,
    max_header_bytes: usize,
) -> bool {
    13 <= bytes.len()
        && bytes.len() <= max_archive_bytes as int
        && bytes[0] == b'C'
        && bytes[1] == b'O'
        && bytes[2] == b'R'
        && bytes[3] == b'D'
        && bytes[4] == b'I'
        && bytes[5] == b'S'
        && bytes[6] == b'R'
        && bytes[7] == b'T'
        && bytes[8] == 1u8
        && {
            let hlen = spec_le_u32(bytes[9], bytes[10], bytes[11], bytes[12]);
            hlen <= max_header_bytes as int && 13 + hlen <= bytes.len()
        }
}

/// Mathematical predicate relating a valid `CORDISRT` v1 frame prefix to its `header_end` cursor.
pub open spec fn spec_valid_archive_frame_header(
    bytes: Seq<u8>,
    max_archive_bytes: usize,
    max_header_bytes: usize,
    header_end: usize,
) -> bool {
    spec_has_valid_archive_frame_header(bytes, max_archive_bytes, max_header_bytes)
        && header_end as int == 13 + spec_le_u32(bytes[9], bytes[10], bytes[11], bytes[12])
}

/// Verified `CORDISRT` v1 archive frame header validator returning `Some(header_end)` iff
/// magic, version, archive byte cap, header byte cap, and frame slice bounds all hold.
pub fn validate_archive_frame_header(
    bytes: &[u8],
    max_archive_bytes: usize,
    max_header_bytes: usize,
) -> (res: Option<usize>)
    ensures
        (res.is_some()
            <==> spec_has_valid_archive_frame_header(bytes@, max_archive_bytes, max_header_bytes))
            && (match res {
                Some(he) => spec_valid_archive_frame_header(
                    bytes@,
                    max_archive_bytes,
                    max_header_bytes,
                    he,
                ),
                None => true,
            }),
{
    let n = bytes.len();
    if n < 13 || n > max_archive_bytes {
        return None;
    }
    if bytes[0] != b'C'
        || bytes[1] != b'O'
        || bytes[2] != b'R'
        || bytes[3] != b'D'
        || bytes[4] != b'I'
        || bytes[5] != b'S'
        || bytes[6] != b'R'
        || bytes[7] != b'T'
    {
        return None;
    }
    if bytes[8] != 1u8 {
        return None;
    }
    let hlen: u64 = (bytes[9] as u64)
        + (bytes[10] as u64) * 256
        + (bytes[11] as u64) * 65536
        + (bytes[12] as u64) * 16777216;
    if hlen > (max_header_bytes as u64) || hlen > ((n - 13) as u64) {
        return None;
    }
    let hend: usize = 13 + (hlen as usize);
    Some(hend)
}

/// Mathematical predicate asserting that `bytes` contains at least one NUL terminator at or after `start`.
pub open spec fn spec_has_nul_from(bytes: Seq<u8>, start: int) -> bool {
    exists|i: int| start <= i < bytes.len() && bytes[i] == 0u8
}

/// Mathematical specification of the exact NUL-terminated ELF `DT_STRTAB` byte span `[start, end)` at 64-bit offset `d_val`.
pub open spec fn spec_valid_elf_strtab_span(
    bytes: Seq<u8>,
    d_val: u64,
    start: usize,
    end: usize,
) -> bool {
    (d_val as int) == (start as int)
        && (start as int) <= (end as int)
        && (end as int) < bytes.len()
        && bytes[end as int] == 0u8
        && (forall|k: int| (start as int) <= k < (end as int) ==> bytes[k] != 0u8)
}

/// Verified 64-bit checked ELF `DT_STRTAB` string span resolver (eliminating `d_val as u32` truncation).
pub fn validate_elf_strtab_lookup(strtab: &[u8], d_val: u64) -> (res: Option<(usize, usize)>)
    ensures
        (res.is_some()
            <==> ((d_val as int) < strtab@.len() && spec_has_nul_from(strtab@, d_val as int)))
            && (match res {
                Some((s, e)) => spec_valid_elf_strtab_span(strtab@, d_val, s, e),
                None => true,
            }),
{
    let n = strtab.len();
    if d_val >= (n as u64) {
        return None;
    }
    let start: usize = d_val as usize;
    let mut end: usize = start;
    while end < n
        invariant
            0 <= start <= end <= n,
            n == strtab@.len(),
            (start as int) == (d_val as int),
            forall|k: int| (start as int) <= k < (end as int) ==> strtab@[k] != 0u8,
        decreases n - end,
    {
        if strtab[end] == 0u8 {
            assert(strtab@[end as int] == 0u8);
            return Some((start, end));
        }
        end += 1;
    }
    None
}

} // verus!

/// Verified `CORDISRT` v1 archive frame header validator returning `Some(header_end)` iff
/// magic, version, archive byte cap, header byte cap, and frame slice bounds all hold.
#[cfg(not(verus))]
#[must_use]
pub fn validate_archive_frame_header(
    bytes: &[u8],
    max_archive_bytes: usize,
    max_header_bytes: usize,
) -> Option<usize> {
    let n = bytes.len();
    if n < 13 || n > max_archive_bytes {
        return None;
    }
    if &bytes[..8] != RUNTIME_ARCHIVE_MAGIC || bytes[8] != RUNTIME_ARCHIVE_VERSION {
        return None;
    }
    let hlen = u64::from(u32::from_le_bytes([
        bytes[9], bytes[10], bytes[11], bytes[12],
    ]));
    if hlen > (max_header_bytes as u64) || hlen > ((n - 13) as u64) {
        return None;
    }
    Some(13 + (hlen as usize))
}

/// Verified 64-bit checked ELF `DT_STRTAB` string span resolver (eliminating `d_val as u32` truncation).
#[cfg(not(verus))]
#[must_use]
pub fn validate_elf_strtab_lookup(strtab: &[u8], d_val: u64) -> Option<(usize, usize)> {
    let n = strtab.len();
    if d_val >= (n as u64) {
        return None;
    }
    let start = d_val as usize;
    let mut end = start;
    while end < n {
        if strtab[end] == 0 {
            return Some((start, end));
        }
        end += 1;
    }
    None
}

#[cfg(not(verus))]
mod imp {
    use super::*;
    use crate::types::lower_hex_string;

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
        /// Archive format or binary dynamic table was malformed or contained unsafe paths.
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
            hasher.update(self.target_triple.as_str().as_bytes());
            hasher.update(b"\0");
            hasher.update(self.panic_mode.as_bytes());
            hasher.update(b"\0");
            hasher.update(self.sdk_lockfile_sha256.as_bytes());
            let digest = hasher.finalize();
            let _ = encode_lower_hex;
            lower_hex_string::<16>(&digest[..8])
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

    fn is_non_empty_no_nul(value: &str) -> bool {
        !value.trim().is_empty() && !value.contains('\0')
    }

    impl SdkMetaManifest {
        /// Returns the relative directory key `sdk-meta/<host_triple>__<target_triple>`.
        #[must_use]
        pub fn dev_archive_rel_dir(&self) -> PathBuf {
            PathBuf::from("sdk-meta").join(format!("{}__{}", self.host_triple, self.target_triple))
        }

        /// Validates internal hashes, non-empty SONAMEs/rustc_version, and verifies that `current_host`
        /// matches `self.host_triple`.
        pub fn validate_for_host(
            &self,
            current_host: &TargetTriple,
        ) -> Result<(), RuntimeStoreError> {
            validate_abi_hash(&self.abi_hash)
                .map_err(|e| RuntimeStoreError::InvalidDescriptor(e.to_string()))?;
            if !is_non_empty_no_nul(&self.rustc_version) {
                return Err(RuntimeStoreError::InvalidDescriptor(
                    "sdk-meta rustc_version must be non-empty without NUL bytes".to_owned(),
                ));
            }
            if !is_non_empty_no_nul(&self.std_soname) {
                return Err(RuntimeStoreError::InvalidDescriptor(
                    "sdk-meta std_soname must be non-empty without NUL bytes".to_owned(),
                ));
            }
            if let Some(ref sdk_so) = self.sdk_soname
                && !is_non_empty_no_nul(sdk_so)
            {
                return Err(RuntimeStoreError::InvalidDescriptor(
                    "sdk-meta sdk_soname must be non-empty without NUL bytes".to_owned(),
                ));
            }
            for entry in &self.crates {
                if entry.crate_name.trim().is_empty()
                    || entry.version.trim().is_empty()
                    || !matches!(entry.kind.as_str(), "rlib" | "dylib" | "proc-macro")
                {
                    return Err(RuntimeStoreError::InvalidDescriptor(format!(
                        "invalid sdk-meta crate entry `{}` (kind `{}`)",
                        entry.crate_name, entry.kind
                    )));
                }
            }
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
            if !is_non_empty_no_nul(&self.soname) {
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
                if !is_non_empty_no_nul(sdk_so) {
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
                bundle_sha256: self.bundle_sha256.clone(),
                filename: self.filename.clone(),
                sdk_filename: self.sdk_filename.clone(),
                sdk_soname: self.sdk_soname.clone(),
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RuntimeArchiveHeader {
        abi_hash: String,
        files: Vec<RuntimeArchiveFileEntry>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RuntimeArchiveFileEntry {
        name: SafeRelPath,
        len: u64,
    }

    #[derive(Debug, Clone, Default)]
    struct PathCollisionSet {
        files: HashSet<String>,
        dirs: HashSet<String>,
    }

    impl PathCollisionSet {
        fn insert(&mut self, path: &SafeRelPath) -> Result<(), RuntimeStoreError> {
            let lower = path.as_str().to_ascii_lowercase();
            if self.files.contains(&lower) || self.dirs.contains(&lower) {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "duplicate or case/prefix-colliding archive entry `{path}`"
                )));
            }
            for (idx, _) in lower.match_indices('/') {
                let prefix = &lower[..idx];
                if self.files.contains(prefix) {
                    return Err(RuntimeStoreError::InvalidArchive(format!(
                        "archive entry `{path}` collides with file prefix `{prefix}`"
                    )));
                }
            }
            for (idx, _) in lower.match_indices('/') {
                self.dirs.insert(lower[..idx].to_owned());
            }
            self.files.insert(lower);
            Ok(())
        }
    }

    /// Builder/encoder for deterministic Cordis native runtime archives (`CORDISRT` v1).
    #[derive(Debug, Clone)]
    pub struct RuntimeArchive {
        abi_hash: String,
        files: BTreeMap<SafeRelPath, Vec<u8>>,
        collisions: PathCollisionSet,
    }

    impl RuntimeArchive {
        /// Creates a new archive targeting `abi_hash`.
        pub fn new(abi_hash: impl Into<String>) -> Result<Self, RuntimeStoreError> {
            let abi_hash = abi_hash.into();
            validate_abi_hash(&abi_hash)
                .map_err(|e| RuntimeStoreError::InvalidDescriptor(e.to_string()))?;
            Ok(Self {
                abi_hash,
                files: BTreeMap::new(),
                collisions: PathCollisionSet::default(),
            })
        }

        /// Adds a file entry (validated [`SafeRelPath`]). Rejects exact duplicates,
        /// ASCII case-insensitive duplicates, file/directory prefix collisions, and
        /// entry counts exceeding [`MAX_ARCHIVE_ENTRIES`].
        pub fn add_file(
            &mut self,
            name: SafeRelPath,
            bytes: Vec<u8>,
        ) -> Result<&mut Self, RuntimeStoreError> {
            if self.files.len() >= MAX_ARCHIVE_ENTRIES {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "archive exceeds maximum of {MAX_ARCHIVE_ENTRIES} entries"
                )));
            }
            self.collisions.insert(&name)?;
            self.files.insert(name, bytes);
            Ok(self)
        }

        /// Encodes the archive deterministically and returns `(archive_bytes, bundle_sha256)`.
        pub fn encode(&self) -> Result<(Vec<u8>, Sha256Digest), RuntimeStoreError> {
            let mut header_entries = Vec::with_capacity(self.files.len());
            let mut total_payload_u64 = 0u64;
            for (name, bytes) in &self.files {
                let len_u64 = u64::try_from(bytes.len()).map_err(|_| {
                    RuntimeStoreError::InvalidArchive("entry payload length overflow".to_owned())
                })?;
                total_payload_u64 = total_payload_u64.checked_add(len_u64).ok_or_else(|| {
                    RuntimeStoreError::InvalidArchive("total archive payload overflow".to_owned())
                })?;
                header_entries.push(RuntimeArchiveFileEntry {
                    name: name.clone(),
                    len: len_u64,
                });
            }

            let header = RuntimeArchiveHeader {
                abi_hash: self.abi_hash.clone(),
                files: header_entries,
            };
            let header_json = serde_json::to_vec(&header)
                .map_err(|e| RuntimeStoreError::InvalidArchive(e.to_string()))?;
            if header_json.len() > MAX_ARCHIVE_HEADER_BYTES {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "archive header of {} bytes exceeds {MAX_ARCHIVE_HEADER_BYTES}-byte limit",
                    header_json.len()
                )));
            }
            let header_len = u32::try_from(header_json.len()).map_err(|_| {
                RuntimeStoreError::InvalidArchive("archive header too large".to_owned())
            })?;

            let total_wire_u64 = 13u64
                .checked_add(u64::from(header_len))
                .and_then(|v| v.checked_add(total_payload_u64))
                .ok_or_else(|| {
                    RuntimeStoreError::InvalidArchive("archive wire size overflow".to_owned())
                })?;
            if total_wire_u64 > DEFAULT_MAX_FETCH_BYTES {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "archive wire size {total_wire_u64} exceeds {DEFAULT_MAX_FETCH_BYTES}-byte maximum"
                )));
            }
            let total_wire_usize = usize::try_from(total_wire_u64).map_err(|_| {
                RuntimeStoreError::InvalidArchive(
                    "archive wire size exceeds platform address space".to_owned(),
                )
            })?;

            let mut out = Vec::new();
            out.try_reserve_exact(total_wire_usize).map_err(|e| {
                RuntimeStoreError::InvalidArchive(format!("archive buffer allocation failed: {e}"))
            })?;
            out.extend_from_slice(RUNTIME_ARCHIVE_MAGIC);
            out.push(RUNTIME_ARCHIVE_VERSION);
            out.extend_from_slice(&header_len.to_le_bytes());
            out.extend_from_slice(&header_json);
            for bytes in self.files.values() {
                out.extend_from_slice(bytes);
            }
            let sha = Sha256Digest::from_bytes(&out);
            Ok((out, sha))
        }

        /// Decodes a [`RuntimeArchive`] byte stream after validating headers, paths,
        /// case/prefix collisions, entry count, and payload bounds.
        pub fn decode(bytes: &[u8]) -> Result<Self, RuntimeStoreError> {
            let max_archive_bytes = usize::try_from(DEFAULT_MAX_FETCH_BYTES).unwrap_or(usize::MAX);
            let Some(header_end) =
                validate_archive_frame_header(bytes, max_archive_bytes, MAX_ARCHIVE_HEADER_BYTES)
            else {
                return Err(RuntimeStoreError::InvalidArchive(
                    "invalid, truncated, or oversized CORDISRT v1 frame header".to_owned(),
                ));
            };

            let header: RuntimeArchiveHeader = serde_json::from_slice(&bytes[13..header_end])
                .map_err(|e| {
                    RuntimeStoreError::InvalidArchive(format!("malformed header JSON: {e}"))
                })?;
            validate_abi_hash(&header.abi_hash)
                .map_err(|e| RuntimeStoreError::InvalidArchive(e.to_string()))?;
            if header.files.len() > MAX_ARCHIVE_ENTRIES {
                return Err(RuntimeStoreError::InvalidArchive(format!(
                    "archive declares {} entries (maximum {MAX_ARCHIVE_ENTRIES})",
                    header.files.len()
                )));
            }

            let mut collisions = PathCollisionSet::default();
            let mut cursor = header_end;
            let mut files = BTreeMap::new();
            for entry in header.files {
                collisions.insert(&entry.name)?;
                let entry_len = usize::try_from(entry.len).map_err(|_| {
                    RuntimeStoreError::InvalidArchive(
                        "file payload length exceeds platform address space".to_owned(),
                    )
                })?;
                let end = cursor.checked_add(entry_len).ok_or_else(|| {
                    RuntimeStoreError::InvalidArchive("file offset + length overflow".to_owned())
                })?;
                if end > bytes.len() {
                    return Err(RuntimeStoreError::InvalidArchive(format!(
                        "truncated file payload for `{}`",
                        entry.name
                    )));
                }
                files.insert(entry.name, bytes[cursor..end].to_vec());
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
                collisions,
            })
        }

        /// Returns the archive's `abi_hash`.
        #[must_use]
        pub fn abi_hash(&self) -> &str {
            &self.abi_hash
        }

        /// Returns the deterministically ordered `(relative_path -> bytes)` map.
        #[must_use]
        pub fn files(&self) -> &BTreeMap<SafeRelPath, Vec<u8>> {
            &self.files
        }
    }

    /// 5-state classification produced by 64-bit checked ELF `DT_SONAME` inspection.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ElfSoname {
        /// Input does not begin with `\x7fELF` (e.g. Mach-O `.dylib` or PE `.dll`).
        NotElf,
        /// Valid ELF image that declares no `DT_SONAME` dynamic tag.
        Missing,
        /// Input begins with `\x7fELF` but has a corrupted header, segment/section table,
        /// dynamic table, or out-of-bounds / un-NUL-terminated `DT_STRTAB` entry.
        Malformed,
        /// `DT_SONAME` byte span was located in `DT_STRTAB` but is not valid UTF-8.
        InvalidUtf8,
        /// Valid UTF-8 `DT_SONAME` extracted from `PT_DYNAMIC` (preferred) or `SHT_DYNAMIC`.
        Found(String),
    }

    /// Inspects an ELF binary's `DT_SONAME` dynamic entry (`PT_DYNAMIC` program header first,
    /// falling back to `SHT_DYNAMIC` section header) using 64-bit checked offsets.
    #[must_use]
    pub fn inspect_elf_soname(bytes: &[u8]) -> ElfSoname {
        use object::Endianness;
        use object::elf::{self, FileHeader32, FileHeader64};

        if !bytes.starts_with(b"\x7fELF") {
            return ElfSoname::NotElf;
        }
        let endian = match bytes.get(5).copied() {
            Some(elf::ELFDATA2LSB) => Endianness::Little,
            Some(elf::ELFDATA2MSB) => Endianness::Big,
            _ => return ElfSoname::Malformed,
        };
        match bytes.get(4).copied() {
            Some(elf::ELFCLASS64) => {
                inspect_elf_with_header::<FileHeader64<Endianness>>(bytes, endian)
            }
            Some(elf::ELFCLASS32) => {
                inspect_elf_with_header::<FileHeader32<Endianness>>(bytes, endian)
            }
            _ => ElfSoname::Malformed,
        }
    }

    fn inspect_elf_with_header<H>(bytes: &[u8], endian: object::Endianness) -> ElfSoname
    where
        H: object::read::elf::FileHeader<Endian = object::Endianness>,
    {
        use object::elf;
        use object::read::elf::{Dyn as _, ProgramHeader as _, SectionHeader as _};

        let Ok(header) = H::parse(bytes) else {
            return ElfSoname::Malformed;
        };
        let Ok(phdrs) = header.program_headers(endian, bytes) else {
            return ElfSoname::Malformed;
        };

        let file_len_u64 = bytes.len() as u64;
        let mut dyn_phdr = None;
        for ph in phdrs {
            let p_off: u64 = ph.p_offset(endian).into();
            let p_filesz: u64 = ph.p_filesz(endian).into();
            let Some(p_end) = p_off.checked_add(p_filesz) else {
                return ElfSoname::Malformed;
            };
            if p_end > file_len_u64 {
                return ElfSoname::Malformed;
            }
            if ph.p_type(endian) == elf::PT_DYNAMIC {
                dyn_phdr.get_or_insert(ph);
            }
        }

        if let Some(dyn_ph) = dyn_phdr {
            let Ok(Some(dyn_entries)) = dyn_ph.dynamic(endian, bytes) else {
                return ElfSoname::Malformed;
            };
            let mut soname_val: Option<u64> = None;
            let mut strtab_vaddr: Option<u64> = None;
            let mut strsz: Option<u64> = None;
            for entry in dyn_entries {
                let tag: u64 = entry.d_tag(endian).into();
                if tag == u64::from(elf::DT_NULL) {
                    break;
                }
                let val: u64 = entry.d_val(endian).into();
                if tag == u64::from(elf::DT_SONAME) {
                    soname_val.get_or_insert(val);
                } else if tag == u64::from(elf::DT_STRTAB) {
                    strtab_vaddr = Some(val);
                } else if tag == u64::from(elf::DT_STRSZ) {
                    strsz = Some(val);
                }
            }

            let Some(d_val) = soname_val else {
                return ElfSoname::Missing;
            };
            let (Some(vaddr), Some(sz)) = (strtab_vaddr, strsz) else {
                return ElfSoname::Malformed;
            };
            let mut strtab_slice: Option<&[u8]> = None;
            for ph in phdrs {
                if ph.p_type(endian) != elf::PT_LOAD {
                    continue;
                }
                let p_vaddr: u64 = ph.p_vaddr(endian).into();
                let p_filesz: u64 = ph.p_filesz(endian).into();
                let p_off: u64 = ph.p_offset(endian).into();
                if vaddr >= p_vaddr {
                    let rel = vaddr - p_vaddr;
                    if let Some(rel_end) = rel.checked_add(sz)
                        && rel_end <= p_filesz
                    {
                        let file_start = (p_off + rel) as usize;
                        let file_end = (p_off + rel_end) as usize;
                        strtab_slice = Some(&bytes[file_start..file_end]);
                        break;
                    }
                }
            }
            let Some(strtab_bytes) = strtab_slice else {
                return ElfSoname::Malformed;
            };
            return decode_soname_from_strtab(strtab_bytes, d_val);
        }

        let Ok(section_headers) = header.section_headers(endian, bytes) else {
            return ElfSoname::Malformed;
        };
        for section in section_headers {
            if section.sh_type(endian) != elf::SHT_DYNAMIC {
                continue;
            }
            let Ok(Some((entries, strtab_idx))) = section.dynamic(endian, bytes) else {
                return ElfSoname::Malformed;
            };
            if strtab_idx.0 == 0 {
                return ElfSoname::Malformed;
            }
            let Some(strtab_sec) = section_headers.get(strtab_idx.0) else {
                return ElfSoname::Malformed;
            };
            if strtab_sec.sh_type(endian) != elf::SHT_STRTAB {
                return ElfSoname::Malformed;
            }
            let Ok(strtab_bytes) = strtab_sec.data(endian, bytes) else {
                return ElfSoname::Malformed;
            };
            for entry in entries {
                let tag: u64 = entry.d_tag(endian).into();
                if tag == u64::from(elf::DT_NULL) {
                    break;
                }
                if tag == u64::from(elf::DT_SONAME) {
                    let d_val: u64 = entry.d_val(endian).into();
                    return decode_soname_from_strtab(strtab_bytes, d_val);
                }
            }
        }

        ElfSoname::Missing
    }

    fn decode_soname_from_strtab(strtab_bytes: &[u8], d_val: u64) -> ElfSoname {
        let Some((start, end)) = validate_elf_strtab_lookup(strtab_bytes, d_val) else {
            return ElfSoname::Malformed;
        };
        match std::str::from_utf8(&strtab_bytes[start..end]) {
            Ok(s) if !s.is_empty() => ElfSoname::Found(s.to_owned()),
            Ok(_) => ElfSoname::Malformed,
            Err(_) => ElfSoname::InvalidUtf8,
        }
    }

    /// Reads an ELF binary's valid UTF-8 `DT_SONAME` dynamic entry, if present.
    #[must_use]
    pub fn read_elf_soname(bytes: &[u8]) -> Option<String> {
        match inspect_elf_soname(bytes) {
            ElfSoname::Found(name) => Some(name),
            ElfSoname::NotElf
            | ElfSoname::Missing
            | ElfSoname::Malformed
            | ElfSoname::InvalidUtf8 => None,
        }
    }

    /// Verifies that `bytes` is either non-ELF / `DT_SONAME`-less, or a well-formed ELF binary
    /// whose valid UTF-8 `DT_SONAME` equals `expected` (failing closed on malformed ELF or invalid UTF-8).
    pub fn verify_elf_soname(
        bytes: &[u8],
        expected: &str,
        path: &Path,
    ) -> Result<(), RuntimeStoreError> {
        match inspect_elf_soname(bytes) {
            ElfSoname::NotElf | ElfSoname::Missing => Ok(()),
            ElfSoname::Found(found) if found == expected => Ok(()),
            ElfSoname::Found(found) => Err(RuntimeStoreError::SonameMismatch {
                path: path.to_path_buf(),
                expected: expected.to_owned(),
                found,
            }),
            ElfSoname::Malformed => Err(RuntimeStoreError::InvalidArchive(format!(
                "malformed ELF dynamic section or string table in `{}`",
                path.display()
            ))),
            ElfSoname::InvalidUtf8 => Err(RuntimeStoreError::InvalidArchive(format!(
                "ELF DT_SONAME in `{}` is not valid UTF-8",
                path.display()
            ))),
        }
    }

    /// Summary returned by [`RuntimeStore::gc`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GcReport {
        /// `<abi_hash>/<bundle_sha256>` entries preserved because they were referenced.
        pub preserved: Vec<String>,
        /// `<abi_hash>/<bundle_sha256>` entries reclaimed during GC.
        pub removed: Vec<String>,
        /// Approximate bytes reclaimed from disk (including dead-process orphan staging dirs).
        pub reclaimed_bytes: u64,
    }

    /// Content- and ABI-hash-addressed shared native runtime store (`S2`).
    ///
    /// Layout: `<store_root>/runtimes/<abi_hash>/<bundle_sha256>/...`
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

        /// Unified directory completeness and ELF `DT_SONAME` integrity predicate for `deps`.
        ///
        /// Fails closed on any symlink, non-directory, corrupted ELF, or non-`NotFound` I/O error.
        pub fn is_installed_complete(&self, deps: &RuntimeDeps) -> Result<bool, RuntimeStoreError> {
            deps.validate()?;
            verify_installed_dir(&self.root, deps, self.max_fetch_bytes)
        }

        /// Installs a runtime archive or single-library payload into the store
        /// after strictly verifying `SHA-256(bytes) == deps.bundle_sha256`, acquiring
        /// `.locks/<abi_hash>-<bundle_sha256>.lock` *before* creating OS-CSPRNG `.tmp-*`
        /// staging directories, verifying declared `filename` / `sdk_filename` presence
        /// and ELF `DT_SONAME`s, and committing atomically.
        pub fn install_verified_bytes(
            &self,
            deps: &RuntimeDeps,
            bytes: &[u8],
        ) -> Result<PathBuf, RuntimeStoreError> {
            deps.validate()?;
            let actual = Sha256Digest::from_bytes(bytes);
            if actual != deps.bundle_sha256 {
                return Err(RuntimeStoreError::Sha256Mismatch {
                    expected: deps.bundle_sha256.as_hex().to_owned(),
                    actual: actual.as_hex().to_owned(),
                });
            }

            let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
            if self.is_installed_complete(deps)? {
                return Ok(target_dir);
            }

            // Acquire shared store-topology lock (preventing `gc` directory sweeps while
            // staging/renaming) followed by exclusive per-(abi_hash, bundle_sha256) lock.
            let locks_dir = self.root.join(".locks");
            safe_fs::ensure_private_dir(&locks_dir)?;
            let topology_lock =
                safe_fs::open_advisory_lock_file_nofollow(&locks_dir.join("gc-topology.lock"))?;
            topology_lock.lock_shared()?;
            let _topology_guard = topology_lock;

            let lock_path = locks_dir.join(format!(
                "{}-{}.lock",
                deps.abi_hash,
                deps.bundle_sha256.as_hex()
            ));
            let lock_file = safe_fs::open_advisory_lock_file_nofollow(&lock_path)?;
            lock_file.lock()?;
            let _lock_guard = lock_file;

            if self.is_installed_complete(deps)? {
                return Ok(target_dir);
            }

            let abi_parent = self.root.join("runtimes").join(&deps.abi_hash);
            safe_fs::ensure_private_dir(&abi_parent)?;

            let tmp_prefix = format!(".tmp-{}-", deps.bundle_sha256.as_hex());
            let staging = safe_fs::create_private_temp_dir_in(&abi_parent, &tmp_prefix)?;
            let confined_staging = ConfinedDir::open_root(staging.path())?;

            if bytes.starts_with(RUNTIME_ARCHIVE_MAGIC) {
                let archive = RuntimeArchive::decode(bytes)?;
                if archive.abi_hash() != deps.abi_hash {
                    return Err(RuntimeStoreError::InvalidArchive(format!(
                        "archive abi_hash `{}` does not match expected `{}`",
                        archive.abi_hash(),
                        deps.abi_hash
                    )));
                }
                for (rel_name, content) in archive.files() {
                    confined_staging.write_file(rel_name, content, 0o644)?;
                }
            } else {
                confined_staging.write_file(&deps.filename, bytes, 0o644)?;
            }

            verify_staged_dir(staging.path(), deps, self.max_fetch_bytes)?;

            match fs::rename(staging.path(), &target_dir) {
                Ok(()) => {
                    let _ = staging.keep();
                    Ok(target_dir)
                }
                Err(_rename_err) => {
                    ensure_existing_dir_nofollow(
                        &target_dir,
                        "refusing to overwrite symlinked runtime directory",
                    )?;
                    let stale_prefix = format!(".stale-{}-", deps.bundle_sha256.as_hex());
                    let stale_holder =
                        safe_fs::create_private_temp_dir_in(&abi_parent, &stale_prefix)?;
                    let retired_target = stale_holder.path().join("retired");
                    fs::rename(&target_dir, &retired_target)?;
                    fs::rename(staging.path(), &target_dir)?;
                    let _ = staging.keep();
                    stale_holder.close()?;
                    Ok(target_dir)
                }
            }
        }

        /// Ensures the runtime described by `deps` is present and verified in the local store,
        /// fetching from `deps.url` via the configured [`RuntimeFetcher`] on a cache miss.
        pub fn ensure_runtime(&self, deps: &RuntimeDeps) -> Result<PathBuf, RuntimeStoreError> {
            deps.validate()?;
            let target_dir = self.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
            if self.is_installed_complete(deps)? {
                return Ok(target_dir);
            }

            let Some(ref url) = deps.url else {
                return Err(RuntimeStoreError::NotFound {
                    abi_hash: deps.abi_hash.clone(),
                    bundle_sha256: deps.bundle_sha256.as_hex().to_owned(),
                });
            };
            let Some(ref fetcher) = self.fetcher else {
                return Err(RuntimeStoreError::NotFound {
                    abi_hash: deps.abi_hash.clone(),
                    bundle_sha256: deps.bundle_sha256.as_hex().to_owned(),
                });
            };
            let fetched = fetcher.fetch(url, self.max_fetch_bytes)?;
            self.install_verified_bytes(deps, &fetched)
        }

        /// Sweeps unreferenced runtime directories and dead-process `.tmp-*`/`.stale-*` orphans
        /// under `<root>/runtimes/`, preserving referenced entries and live-locked in-flight installs,
        /// and failing closed on any symbolic link, reparse point, non-directory, or non-`NotFound` I/O error.
        pub fn gc(
            &self,
            referenced_hashes: &HashSet<String>,
        ) -> Result<GcReport, RuntimeStoreError> {
            let mut report = GcReport {
                preserved: Vec::new(),
                removed: Vec::new(),
                reclaimed_bytes: 0,
            };

            if !probe_existing_dir_nofollow(
                &self.root,
                "store root is a symbolic link or reparse point",
            )? {
                return Ok(report);
            }
            let runtimes_root = self.root.join("runtimes");
            if !probe_existing_dir_nofollow(
                &runtimes_root,
                "runtimes root is a symbolic link or reparse point",
            )? {
                return Ok(report);
            }

            let locks_dir = self.root.join(".locks");
            safe_fs::ensure_private_dir(&locks_dir)?;
            let topology_lock =
                safe_fs::open_advisory_lock_file_nofollow(&locks_dir.join("gc-topology.lock"))?;
            topology_lock.lock()?;
            let _topology_guard = topology_lock;

            let abi_dirs = list_sorted_subdirs_nofollow(
                &runtimes_root,
                "symlinked entry inside runtimes root",
                "non-UTF-8 ABI directory name in runtimes store",
            )?;

            for (abi_name, abi_dir) in abi_dirs {
                let child_dirs = list_sorted_subdirs_nofollow(
                    &abi_dir,
                    "symlinked entry inside ABI runtime directory",
                    "non-UTF-8 bundle directory name in runtimes store",
                )?;

                for (child_name, child_dir) in child_dirs {
                    if let Some(orphan_key) = extract_orphan_lock_key(&child_name) {
                        let lock_name = format!("{abi_name}-{orphan_key}.lock");
                        if let Some(bytes) =
                            try_reclaim_under_lock(&locks_dir, &lock_name, &child_dir)?
                        {
                            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                        }
                        continue;
                    }

                    let composite = format!("{abi_name}/{child_name}");
                    if referenced_hashes.contains(&child_name)
                        || referenced_hashes.contains(&composite)
                    {
                        report.preserved.push(composite);
                        continue;
                    }

                    let lock_name = if validate_abi_hash(&abi_name).is_ok()
                        && Sha256Digest::parse_hex(&child_name).is_ok()
                    {
                        format!("{abi_name}-{child_name}.lock")
                    } else {
                        "unmanaged-gc.lock".to_owned()
                    };
                    if let Some(bytes) = try_reclaim_under_lock(&locks_dir, &lock_name, &child_dir)?
                    {
                        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                        report.removed.push(composite);
                    }
                }

                let _ = std::fs::remove_dir(&abi_dir);
            }

            Ok(report)
        }
    }

    fn ensure_dir_meta_nofollow(
        meta: &fs::Metadata,
        path: &Path,
        symlink_detail: &'static str,
    ) -> Result<(), RuntimeStoreError> {
        if is_symlink_or_reparse(meta) {
            return Err(RuntimeStoreError::SafeFs(SafeFsError::SymlinkOrEscape {
                path: path.to_path_buf(),
                detail: symlink_detail.to_owned(),
            }));
        }
        if !meta.is_dir() {
            return Err(RuntimeStoreError::SafeFs(SafeFsError::NotDirectory {
                path: path.to_path_buf(),
            }));
        }
        Ok(())
    }

    fn ensure_existing_dir_nofollow(
        path: &Path,
        symlink_detail: &'static str,
    ) -> Result<(), RuntimeStoreError> {
        let meta = std::fs::symlink_metadata(path)?;
        ensure_dir_meta_nofollow(&meta, path, symlink_detail)
    }

    fn probe_existing_dir_nofollow(
        path: &Path,
        symlink_detail: &'static str,
    ) -> Result<bool, RuntimeStoreError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure_dir_meta_nofollow(&meta, path, symlink_detail)?;
                Ok(true)
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::NotFound {
                    Ok(false)
                } else {
                    Err(RuntimeStoreError::Io(err))
                }
            }
        }
    }

    fn list_sorted_subdirs_nofollow(
        dir: &Path,
        symlink_detail: &'static str,
        utf8_err: &'static str,
    ) -> Result<Vec<(String, PathBuf)>, RuntimeStoreError> {
        let mut out = Vec::new();
        for entry_res in std::fs::read_dir(dir)? {
            let entry = entry_res?;
            let path = entry.path();
            ensure_existing_dir_nofollow(&path, symlink_detail)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| RuntimeStoreError::InvalidDescriptor(utf8_err.to_owned()))?;
            out.push((name, path));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn try_reclaim_under_lock(
        locks_dir: &Path,
        lock_filename: &str,
        target_dir: &Path,
    ) -> Result<Option<u64>, RuntimeStoreError> {
        let lock_path = locks_dir.join(lock_filename);
        let lock_file = safe_fs::open_advisory_lock_file_nofollow(&lock_path)?;
        match lock_file.try_lock() {
            Ok(()) => {
                let bytes = dir_size_bytes(target_dir)?;
                std::fs::remove_dir_all(target_dir)?;
                Ok(Some(bytes))
            }
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(err)) => Err(RuntimeStoreError::Io(err)),
        }
    }

    fn extract_orphan_lock_key(dir_name: &str) -> Option<&str> {
        let rest = dir_name
            .strip_prefix(".tmp-")
            .or_else(|| dir_name.strip_prefix(".stale-"))?;
        if let Some((hex, _suffix)) = rest.split_once('-')
            && Sha256Digest::parse_hex(hex).is_ok()
        {
            return Some(hex);
        }
        Some("orphan")
    }

    fn verify_installed_dir(
        store_root: &Path,
        deps: &RuntimeDeps,
        max_bytes: u64,
    ) -> Result<bool, RuntimeStoreError> {
        let root_confined = match ConfinedDir::open_root(store_root) {
            Ok(d) => d,
            Err(SafeFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) => return Err(RuntimeStoreError::SafeFs(err)),
        };
        let rel = SafeRelPath::parse(&format!(
            "runtimes/{}/{}",
            deps.abi_hash,
            deps.bundle_sha256.as_hex()
        ))
        .map_err(|e| RuntimeStoreError::InvalidDescriptor(e.to_string()))?;
        let target_confined = match root_confined.open_subdir(&rel) {
            Ok(d) => d,
            Err(SafeFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) => return Err(RuntimeStoreError::SafeFs(err)),
        };
        Ok(verify_confined_runtime_files(&target_confined, deps, max_bytes)?.is_ok())
    }

    fn verify_staged_dir(
        dir: &Path,
        deps: &RuntimeDeps,
        max_bytes: u64,
    ) -> Result<(), RuntimeStoreError> {
        let confined = ConfinedDir::open_root(dir)?;
        verify_confined_runtime_files(&confined, deps, max_bytes)?
            .map_err(RuntimeStoreError::InvalidArchive)
    }

    fn verify_confined_runtime_files(
        confined: &ConfinedDir,
        deps: &RuntimeDeps,
        max_bytes: u64,
    ) -> Result<Result<(), String>, RuntimeStoreError> {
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
        verify_elf_soname(
            &std_bytes,
            &deps.soname,
            &confined.root().join(deps.filename.as_path()),
        )?;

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
                    &confined.root().join(sdk_file.as_path()),
                )?;
            }
        }
        Ok(Ok(()))
    }

    fn dir_size_bytes(path: &Path) -> Result<u64, RuntimeStoreError> {
        let mut total = 0u64;
        for entry_res in std::fs::read_dir(path)? {
            let entry = entry_res?;
            let entry_path = entry.path();
            let meta = std::fs::symlink_metadata(&entry_path)?;
            if is_symlink_or_reparse(&meta) {
                return Err(RuntimeStoreError::SafeFs(SafeFsError::SymlinkOrEscape {
                    path: entry_path,
                    detail: "symlink inside runtime store directory".to_owned(),
                }));
            }
            if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&entry_path)?);
            } else {
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }
}

#[cfg(not(verus))]
pub use imp::*;
