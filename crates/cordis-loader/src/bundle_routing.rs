//! Multi-target `cordis.bundle.json` host routing, SHA-256 verification, and N-1 compatibility (#283).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use cordis_executor::RuntimeDeps;
use cordis_plugin_abi::v1::{
    PERMISSIONS_SCHEMA_VERSION, PermissionEntitlements, validate_plugin_id,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum `bundle_schema` version supported by this host.
pub const MAX_BUNDLE_SCHEMA_VERSION: u32 = 1;

/// Standard Cordis v1 host capability identifiers supported by default during bundle artifact
/// selection.
pub const HOST_SUPPORTED_CAPS: &[&str] = &[
    "cordis.abi.v1",
    "cordis:plugin/host@0.1.0",
    "cordis:plugin/host@0.2.0",
    "cordis:plugin@0.2.0",
];

/// Host preference when selecting among multiple targets in a `cordis.bundle.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BundleSelectionPolicy {
    /// Prefer sandboxed Wasm Component artifacts first; fall back to matching native target.
    #[default]
    PreferWasm,
    /// Prefer native dynamic library matching the host triple first; fall back to Wasm.
    PreferNative,
}

/// Structured error returned when parsing, validating, or routing a multi-target bundle.
#[derive(Debug, Error)]
pub enum BundleRoutingError {
    /// Filesystem read error.
    #[error("bundle I/O failed for `{path}`: {source}")]
    Io {
        /// File path involved.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// JSON parsing error.
    #[error("failed to parse cordis.bundle.json: {0}")]
    Json(#[from] serde_json::Error),
    /// Fail-closed schema or security validation error.
    #[error("bundle validation failed: {0}")]
    Invalid(String),
    /// No artifact in `artifacts[]` matches the host's supported targets/triples or capabilities.
    #[error("no compatible artifact found in bundle `{plugin_id}` for host `{host_triple}`")]
    NoCompatibleArtifact {
        /// Plugin identifier.
        plugin_id: String,
        /// Current host triple.
        host_triple: String,
    },
    /// Artifact on disk failed SHA-256 integrity verification.
    #[error(
        "artifact digest mismatch for `{entry}`: expected `{expected}`, computed `{actual}`"
    )]
    DigestMismatch {
        /// Relative artifact path.
        entry: String,
        /// Expected digest from `cordis.bundle.json`.
        expected: String,
        /// Actual SHA-256 digest of file on disk.
        actual: String,
    },
}

/// Single target artifact descriptor inside `cordis.bundle.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostBundleArtifact {
    /// Target class (`"wasm"` or `"native"`).
    pub target: String,
    /// ABI contract (`"wasm-component-v1"`, `"core-wasm-v1"`, `"stabby-v1"`, `"c-abi-v1"`).
    pub abi: String,
    /// Target triple (e.g. `"wasm32-wasip2"`, `"wasm32-wasip1"`, `"wasm32-unknown-unknown"`,
    /// or `"{arch}-{os}"`).
    pub triple: String,
    /// Relative path to the artifact file within the bundle directory.
    pub entry: String,
    /// Content hash (`"sha256:<64-hex>"`).
    pub artifact_digest: String,
    /// Required host capabilities for this artifact.
    #[serde(default)]
    pub required_caps: Vec<String>,
    /// Optional shared native runtime dependency metadata (`S2`, read before `dlopen`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_deps: Option<RuntimeDeps>,
}

/// Parsed multi-target `cordis.bundle.json` with Must-Ignore extension tolerance and Fail-Closed
/// security validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostBundleManifest {
    /// Bundle schema version (`1`).
    pub bundle_schema: u32,
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Plugin semantic version.
    #[serde(default)]
    pub version: String,
    /// Semver host compatibility expression (e.g. `">=0.6.0 <1.0.0"`).
    #[serde(default)]
    pub host_compat: String,
    /// Optional relative locales directory.
    #[serde(default)]
    pub locales: Option<String>,
    /// Declarative sandbox permissions (Fail-Closed on unknown domains / higher schema_version).
    #[serde(default)]
    pub permissions: PermissionEntitlements,
    /// Candidate target artifacts.
    #[serde(default)]
    pub artifacts: Vec<HostBundleArtifact>,
    /// Non-security forward-compatible extensions (Must-Ignore by older hosts).
    #[serde(default)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

/// Resolved and SHA-256-verified artifact selected by the host router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedBundleArtifact {
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Selected artifact descriptor.
    pub artifact: HostBundleArtifact,
    /// Canonical path to the verified binary on disk inside the bundle root.
    pub resolved_path: PathBuf,
    /// Exact artifact bytes verified against `artifact.artifact_digest` (eliminates TOCTOU).
    pub bytes: Vec<u8>,
}

impl HostBundleManifest {
    /// Loads and validates a `cordis.bundle.json` file from disk.
    ///
    /// Opens with `O_NOFOLLOW | O_NONBLOCK` on Unix, verifies a regular file, and enforces
    /// [`MAX_BUNDLE_MANIFEST_BYTES`].
    pub fn from_file(path: &Path) -> Result<Self, BundleRoutingError> {
        use std::io::Read as _;

        let file = open_regular_file_nofollow(path).map_err(|source| BundleRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let meta = file.metadata().map_err(|source| BundleRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle manifest '{}' is not a regular file",
                path.display()
            )));
        }
        if meta.len() > MAX_BUNDLE_MANIFEST_BYTES {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle manifest '{}' exceeds maximum size of {MAX_BUNDLE_MANIFEST_BYTES} bytes",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        file.take(MAX_BUNDLE_MANIFEST_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| BundleRoutingError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if bytes.len() as u64 > MAX_BUNDLE_MANIFEST_BYTES {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle manifest '{}' exceeds maximum size of {MAX_BUNDLE_MANIFEST_BYTES} bytes",
                path.display()
            )));
        }
        let raw = String::from_utf8(bytes).map_err(|err| BundleRoutingError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
        })?;
        Self::from_json_str(&raw)
    }

    /// Parses and validates a `cordis.bundle.json` JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, BundleRoutingError> {
        let bundle: Self = serde_json::from_str(raw)?;
        bundle.validate()?;
        Ok(bundle)
    }

    /// Validates security and schema invariants fail-closed.
    pub fn validate(&self) -> Result<(), BundleRoutingError> {
        if self.bundle_schema == 0 || self.bundle_schema > MAX_BUNDLE_SCHEMA_VERSION {
            return Err(BundleRoutingError::Invalid(format!(
                "unsupported bundle_schema {} (max supported: {MAX_BUNDLE_SCHEMA_VERSION})",
                self.bundle_schema
            )));
        }
        if self.permissions.schema_version == 0
            || self.permissions.schema_version > PERMISSIONS_SCHEMA_VERSION
        {
            return Err(BundleRoutingError::Invalid(format!(
                "unsupported permissions.schema_version {} (max supported: {PERMISSIONS_SCHEMA_VERSION})",
                self.permissions.schema_version
            )));
        }
        validate_plugin_id(&self.plugin_id)
            .map_err(|e| BundleRoutingError::Invalid(format!("invalid plugin_id: {e}")))?;
        if !self.host_compat.trim().is_empty() {
            validate_host_compat(&self.host_compat, env!("CARGO_PKG_VERSION"))?;
        }
        self.permissions
            .validate(&self.plugin_id)
            .map_err(|e| BundleRoutingError::Invalid(format!("invalid permissions: {e}")))?;
        if let Some(ref locales) = self.locales {
            let locales_path = Path::new(locales);
            if locales.is_empty()
                || locales.contains('\0')
                || locales.contains('\\')
                || locales_path.is_absolute()
                || !locales_path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return Err(BundleRoutingError::Invalid(format!(
                    "bundle locales path '{locales}' must be a safe relative path"
                )));
            }
        }
        for art in &self.artifacts {
            if !matches!(art.target.as_str(), "wasm" | "native") {
                return Err(BundleRoutingError::Invalid(format!(
                    "unsupported artifact target '{}'",
                    art.target
                )));
            }
            if art.abi.trim().is_empty() || art.triple.trim().is_empty() {
                return Err(BundleRoutingError::Invalid(format!(
                    "artifact '{}' must specify non-empty abi and triple",
                    art.entry
                )));
            }
            for cap in &art.required_caps {
                if cap.trim().is_empty() || cap.contains('\0') {
                    return Err(BundleRoutingError::Invalid(format!(
                        "artifact '{}' contains empty or invalid capability identifier",
                        art.entry
                    )));
                }
            }
            let entry_path = Path::new(&art.entry);
            if art.entry.is_empty()
                || art.entry.contains('\0')
                || art.entry.contains('\\')
                || entry_path.is_absolute()
                || !entry_path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return Err(BundleRoutingError::Invalid(format!(
                    "bundle artifact entry '{}' must be a safe relative path",
                    art.entry
                )));
            }
            let digest_ok = art
                .artifact_digest
                .strip_prefix("sha256:")
                .is_some_and(|hex| {
                    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                });
            if !digest_ok {
                return Err(BundleRoutingError::Invalid(format!(
                    "invalid artifact_digest '{}' (expected sha256:<64-lowercase-hex>)",
                    art.artifact_digest
                )));
            }
        }
        Ok(())
    }

    /// Selects the optimal compatible artifact according to `policy` and [`HOST_SUPPORTED_CAPS`],
    /// and verifies its SHA-256 digest against the file on disk inside `bundle_dir`.
    pub fn select_artifact(
        &self,
        bundle_dir: &Path,
        policy: BundleSelectionPolicy,
    ) -> Result<SelectedBundleArtifact, BundleRoutingError> {
        self.select_artifact_with_caps(bundle_dir, policy, HOST_SUPPORTED_CAPS)
    }

    /// Selects the optimal compatible artifact according to `policy` and an explicit
    /// `supported_caps` allowlist, skipping any artifact whose `required_caps` are not fully
    /// satisfied, and verifies its SHA-256 digest against the file on disk inside `bundle_dir`.
    pub fn select_artifact_with_caps(
        &self,
        bundle_dir: &Path,
        policy: BundleSelectionPolicy,
        supported_caps: &[&str],
    ) -> Result<SelectedBundleArtifact, BundleRoutingError> {
        let host_triple = current_host_triple();
        let caps_satisfied = |a: &HostBundleArtifact| {
            a.required_caps
                .iter()
                .all(|cap| supported_caps.contains(&cap.as_str()))
        };
        let wasm_candidate = self.artifacts.iter().find(|a| {
            a.target == "wasm"
                && caps_satisfied(a)
                && match a.abi.as_str() {
                    "wasm-component-v1" => a.triple == "wasm32-wasip2",
                    "core-wasm-v1" => matches!(
                        a.triple.as_str(),
                        "wasm32-wasip2" | "wasm32-wasip1" | "wasm32-unknown-unknown"
                    ),
                    _ => false,
                }
        });
        let native_candidate = self.artifacts.iter().find(|a| {
            a.target == "native"
                && caps_satisfied(a)
                && a.triple == host_triple
                && matches!(a.abi.as_str(), "stabby-v1" | "c-abi-v1")
        });

        let chosen = match policy {
            BundleSelectionPolicy::PreferWasm => wasm_candidate.or(native_candidate),
            BundleSelectionPolicy::PreferNative => native_candidate.or(wasm_candidate),
        }
        .ok_or_else(|| BundleRoutingError::NoCompatibleArtifact {
            plugin_id: self.plugin_id.clone(),
            host_triple,
        })?;

        // Guard against path traversal and symlink escape in `entry`.
        let entry_path = Path::new(&chosen.entry);
        if chosen.entry.is_empty()
            || chosen.entry.contains('\0')
            || chosen.entry.contains('\\')
            || entry_path.is_absolute()
            || !entry_path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{}' must be a safe relative path",
                chosen.entry
            )));
        }

        let canonical_root = fs::canonicalize(bundle_dir).map_err(|source| {
            BundleRoutingError::Io {
                path: bundle_dir.to_path_buf(),
                source,
            }
        })?;
        let (resolved_path, file) =
            open_bundle_entry_nofollow(&canonical_root, entry_path, &chosen.entry)?;
        let (bytes, actual_digest) = read_and_sha256_open_file(file, &resolved_path)?;
        if actual_digest != chosen.artifact_digest {
            return Err(BundleRoutingError::DigestMismatch {
                entry: chosen.entry.clone(),
                expected: chosen.artifact_digest.clone(),
                actual: actual_digest,
            });
        }

        Ok(SelectedBundleArtifact {
            plugin_id: self.plugin_id.clone(),
            artifact: chosen.clone(),
            resolved_path,
            bytes,
        })
    }
}

/// Returns the current host `{arch}-{os}` triple used to match native bundle artifacts.
pub fn current_host_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

pub(crate) const MAX_BUNDLE_MANIFEST_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_BUNDLE_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(unix)]
#[derive(Clone, Copy)]
struct UnixOpenFlags {
    nonblock: i32,
    nofollow: i32,
    directory: Option<i32>,
    cloexec: Option<i32>,
}

#[cfg(unix)]
fn unix_open_flags() -> Option<UnixOpenFlags> {
    #[allow(unused_assignments)]
    let mut flags = None;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos",
    ))]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0x0004,
            nofollow: 0x0100,
            directory: Some(0x0010_0000),
            cloexec: Some(0x0100_0000),
        });
    }
    #[cfg(target_os = "freebsd")]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0x0004,
            nofollow: 0x0100,
            directory: Some(0x0002_0000),
            cloexec: Some(0x0010_0000),
        });
    }
    #[cfg(target_os = "openbsd")]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0x0004,
            nofollow: 0x0100,
            directory: Some(0x0002_0000),
            cloexec: Some(0x0001_0000),
        });
    }
    #[cfg(target_os = "netbsd")]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0x0004,
            nofollow: 0x0100,
            directory: Some(0x0020_0000),
            cloexec: Some(0x0040_0000),
        });
    }
    #[cfg(target_os = "dragonfly")]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0x0004,
            nofollow: 0x0100,
            directory: Some(0x0800_0000),
            cloexec: Some(0x0002_0000),
        });
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64",
        )
    ))]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0o4000,
            nofollow: 0o100000,
            directory: Some(0o40000),
            cloexec: Some(0o2000000),
        });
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
        flags = Some(UnixOpenFlags {
            nonblock: 0x0080,
            nofollow: 0x20000,
            directory: Some(0x10000),
            cloexec: Some(0x80000),
        });
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        flags = Some(UnixOpenFlags {
            nonblock: 0x4000,
            nofollow: 0x20000,
            directory: Some(0x10000),
            cloexec: Some(0x400000),
        });
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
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
        flags = Some(UnixOpenFlags {
            nonblock: 0o4000,
            nofollow: 0o400000,
            directory: Some(0o200000),
            cloexec: Some(0o2000000),
        });
    }
    flags
}

#[cfg(unix)]
fn is_eloop_or_symlink_err(err: &std::io::Error, path: &Path) -> bool {
    let raw = err.raw_os_error();
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6",
        )
    ))]
    if raw == Some(90) {
        return true;
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    if raw == Some(62) {
        return true;
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6",
            target_arch = "sparc",
            target_arch = "sparc64",
        ))
    ))]
    if raw == Some(40) {
        return true;
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos",
    ))]
    if raw == Some(62) {
        return true;
    }
    #[cfg(target_os = "freebsd")]
    if matches!(raw, Some(31 | 62)) {
        return true;
    }
    #[cfg(target_os = "netbsd")]
    if matches!(raw, Some(62 | 79)) {
        return true;
    }
    #[cfg(any(target_os = "openbsd", target_os = "dragonfly"))]
    if raw == Some(62) {
        return true;
    }
    let _ = raw;
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

#[cfg(unix)]
fn open_bundle_entry_unix_openat(
    canonical_root: &Path,
    entry_path: &Path,
    entry_display: &str,
    flags: UnixOpenFlags,
    dir_flag: i32,
    cloexec_flag: i32,
) -> Result<(PathBuf, fs::File), BundleRoutingError> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    unsafe extern "C" {
        fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, ...) -> c_int;
    }

    let components: Vec<&std::ffi::OsStr> = entry_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if components.is_empty() {
        return Err(BundleRoutingError::Invalid(format!(
            "bundle artifact entry '{entry_display}' must be a safe relative path"
        )));
    }

    let root_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(dir_flag | cloexec_flag)
        .open(canonical_root)
        .map_err(|source| BundleRoutingError::Io {
            path: canonical_root.to_path_buf(),
            source,
        })?;
    let mut dir_fd: OwnedFd = OwnedFd::from(root_file);
    let mut walked = canonical_root.to_path_buf();

    for &comp in &components[..components.len() - 1] {
        walked.push(comp);
        let c_name = CString::new(comp.as_bytes()).map_err(|_| {
            BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{entry_display}' contains interior NUL byte"
            ))
        })?;
        // SAFETY: `dir_fd` is a valid open directory fd and `c_name` is a NUL-terminated path
        // component. `O_RDONLY` is 0 on all supported Unix platforms.
        let next_fd = unsafe {
            openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                dir_flag | flags.nofollow | cloexec_flag,
            )
        };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            if is_eloop_or_symlink_err(&err, &walked) {
                return Err(BundleRoutingError::Invalid(format!(
                    "bundle artifact entry '{entry_display}' escapes bundle directory via symlink or traversal"
                )));
            }
            return Err(BundleRoutingError::Io {
                path: walked,
                source: err,
            });
        }
        // SAFETY: `next_fd >= 0` is a newly opened owned file descriptor from `openat`.
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let leaf = components[components.len() - 1];
    walked.push(leaf);
    let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| {
        BundleRoutingError::Invalid(format!(
            "bundle artifact entry '{entry_display}' contains interior NUL byte"
        ))
    })?;
    // SAFETY: `dir_fd` is a valid open directory fd and `c_leaf` is a NUL-terminated filename.
    let file_fd = unsafe {
        openat(
            dir_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            flags.nofollow | flags.nonblock | cloexec_flag,
        )
    };
    if file_fd < 0 {
        let err = std::io::Error::last_os_error();
        if is_eloop_or_symlink_err(&err, &walked) {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{entry_display}' escapes bundle directory via symlink or traversal"
            )));
        }
        return Err(BundleRoutingError::Io {
            path: walked,
            source: err,
        });
    }
    // SAFETY: `file_fd >= 0` is a newly opened owned file descriptor from `openat`.
    let file = unsafe { fs::File::from_raw_fd(file_fd) };
    Ok((walked, file))
}

fn open_bundle_entry_nofollow(
    canonical_root: &Path,
    entry_path: &Path,
    entry_display: &str,
) -> Result<(PathBuf, fs::File), BundleRoutingError> {
    #[cfg(unix)]
    if let Some(flags) = unix_open_flags()
        && let (Some(dir_flag), Some(cloexec_flag)) = (flags.directory, flags.cloexec)
    {
        return open_bundle_entry_unix_openat(
            canonical_root,
            entry_path,
            entry_display,
            flags,
            dir_flag,
            cloexec_flag,
        );
    }

    let mut candidate_path = canonical_root.to_path_buf();
    for comp in entry_path.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                candidate_path.push(seg);
                let lmeta =
                    fs::symlink_metadata(&candidate_path).map_err(|source| BundleRoutingError::Io {
                        path: candidate_path.clone(),
                        source,
                    })?;
                #[cfg(windows)]
                let is_reparse = {
                    use std::os::windows::fs::MetadataExt as _;
                    (lmeta.file_attributes() & 0x0400) != 0
                };
                #[cfg(not(windows))]
                let is_reparse = false;
                if lmeta.file_type().is_symlink() || is_reparse {
                    return Err(BundleRoutingError::Invalid(format!(
                        "bundle artifact entry '{entry_display}' traverses a symbolic link or reparse point"
                    )));
                }
            }
            _ => {
                return Err(BundleRoutingError::Invalid(format!(
                    "bundle artifact entry '{entry_display}' contains non-normal path component"
                )));
            }
        }
    }
    let file = open_regular_file_nofollow(&candidate_path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::InvalidInput {
            BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{entry_display}' is not a regular file or is a symbolic link/reparse point: {source}"
            ))
        } else {
            BundleRoutingError::Io {
                path: candidate_path.clone(),
                source,
            }
        }
    })?;
    #[cfg(windows)]
    {
        let final_path = windows_final_path_for_file(&file).map_err(|source| {
            BundleRoutingError::Io {
                path: candidate_path.clone(),
                source,
            }
        })?;
        if !final_path.starts_with(canonical_root) {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{entry_display}' escapes bundle directory via symlink or junction"
            )));
        }
        Ok((final_path, file))
    }
    #[cfg(not(windows))]
    {
        let resolved_path =
            fs::canonicalize(&candidate_path).map_err(|source| BundleRoutingError::Io {
                path: candidate_path.clone(),
                source,
            })?;
        if !resolved_path.starts_with(canonical_root) {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{entry_display}' escapes bundle directory via symlink or traversal"
            )));
        }
        Ok((resolved_path, file))
    }
}

#[cfg(windows)]
fn windows_final_path_for_file(file: &fs::File) -> std::io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const FILE_NAME_NORMALIZED: u32 = 0x0;
    const VOLUME_NAME_DOS: u32 = 0x0;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }

    let handle = file.as_raw_handle();
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;
    // SAFETY: Calling Win32 GetFinalPathNameByHandleW with an open file handle and null/0 buffer
    // queries the required UTF-16 buffer length including the trailing NUL.
    let mut required =
        unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, flags) };
    if required == 0 {
        return Err(std::io::Error::last_os_error());
    }
    for _ in 0..4 {
        let mut buf = vec![0u16; required as usize];
        // SAFETY: `buf` holds `required` UTF-16 code units and `handle` stays open for the call.
        let written =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), required, flags) };
        if written == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if written < required {
            buf.truncate(written as usize);
            return Ok(PathBuf::from(OsString::from_wide(&buf)));
        }
        required = if written == required {
            required.checked_add(1).ok_or_else(|| {
                std::io::Error::other(
                    "final path length overflow during GetFinalPathNameByHandleW query",
                )
            })?
        } else {
            written
        };
    }
    Err(std::io::Error::other(
        "final path kept growing during GetFinalPathNameByHandleW query",
    ))
}

/// Opens `path` read-only with `O_NOFOLLOW | O_NONBLOCK` on supported Unix targets and
/// `FILE_FLAG_OPEN_REPARSE_POINT` + reparse-point attribute verification on Windows (falling back
/// to a `symlink_metadata` check on other targets) so symlink/junction swaps and FIFO blocks
/// are rejected before inspecting `file.metadata()?.is_file()`.
pub(crate) fn open_regular_file_nofollow(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        if let Some(flags) = unix_open_flags() {
            opts.custom_flags(flags.nofollow | flags.nonblock);
        } else if fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link or reparse point",
            ));
        }
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to open non-regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        #[cfg(not(unix))]
        if fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link",
            ));
        }
        opts.open(path)
    }
}

fn read_and_sha256_open_file(
    file: fs::File,
    path: &Path,
) -> Result<(Vec<u8>, String), BundleRoutingError> {
    use std::io::Read as _;
    let meta = file.metadata().map_err(|source| BundleRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(BundleRoutingError::Invalid(format!(
            "bundle artifact '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_BUNDLE_ARTIFACT_BYTES {
        return Err(BundleRoutingError::Invalid(format!(
            "bundle artifact '{}' exceeds maximum size of {MAX_BUNDLE_ARTIFACT_BYTES} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BUNDLE_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| BundleRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_BUNDLE_ARTIFACT_BYTES {
        return Err(BundleRoutingError::Invalid(format!(
            "bundle artifact '{}' exceeds maximum size of {MAX_BUNDLE_ARTIFACT_BYTES} bytes",
            path.display()
        )));
    }
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok((bytes, format!("sha256:{hex}")))
}

fn parse_host_compat_req(expr: &str) -> Result<semver::VersionReq, BundleRoutingError> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(BundleRoutingError::Invalid(
            "empty host_compat expression".to_owned(),
        ));
    }
    if let Ok(req) = semver::VersionReq::parse(trimmed) {
        return Ok(req);
    }
    if !trimmed.contains(',') {
        let mut normalized = String::with_capacity(trimmed.len() + 4);
        let mut prev_was_op = false;
        for token in trimmed.split_ascii_whitespace() {
            if !normalized.is_empty() {
                if prev_was_op {
                    normalized.push(' ');
                } else {
                    normalized.push_str(", ");
                }
            }
            normalized.push_str(token);
            prev_was_op = matches!(token, ">=" | "<=" | ">" | "<" | "^" | "~" | "=");
        }
        if let Ok(req) = semver::VersionReq::parse(&normalized) {
            return Ok(req);
        }
    }
    semver::VersionReq::parse(trimmed).map_err(|e| {
        BundleRoutingError::Invalid(format!("invalid semver host_compat '{expr}': {e}"))
    })
}

fn validate_host_compat(expr: &str, host_version: &str) -> Result<(), BundleRoutingError> {
    let host = semver::Version::parse(host_version).map_err(|e| {
        BundleRoutingError::Invalid(format!("invalid host version '{host_version}': {e}"))
    })?;
    let req = parse_host_compat_req(expr)?;
    if !req.matches(&host) {
        return Err(BundleRoutingError::Invalid(format!(
            "host version '{host_version}' does not satisfy bundle host_compat '{expr}'"
        )));
    }
    Ok(())
}
