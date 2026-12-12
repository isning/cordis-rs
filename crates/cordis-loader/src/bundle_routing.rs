//! Multi-target `cordis.bundle.json` host routing, SHA-256 verification, and N-1 compatibility (#283).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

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
    pub fn from_file(path: &Path) -> Result<Self, BundleRoutingError> {
        let raw = fs::read_to_string(path).map_err(|source| BundleRoutingError::Io {
            path: path.to_path_buf(),
            source,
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
        let candidate_path = canonical_root.join(entry_path);
        let resolved_path =
            fs::canonicalize(&candidate_path).map_err(|source| BundleRoutingError::Io {
                path: candidate_path.clone(),
                source,
            })?;
        if !resolved_path.starts_with(&canonical_root) {
            return Err(BundleRoutingError::Invalid(format!(
                "bundle artifact entry '{}' escapes bundle directory via symlink or traversal",
                chosen.entry
            )));
        }

        let (bytes, actual_digest) = read_and_sha256_file(&resolved_path)?;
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

pub(crate) const MAX_BUNDLE_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(unix)]
fn unix_open_nofollow_nonblock_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    {
        const O_NONBLOCK: i32 = 0x0004;
        const O_NOFOLLOW: i32 = 0x0100;
        O_NOFOLLOW | O_NONBLOCK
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
        const O_NONBLOCK: i32 = 0o4000;
        const O_NOFOLLOW: i32 = 0o100000;
        O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64",
        ))
    ))]
    {
        const O_NONBLOCK: i32 = 0o4000;
        const O_NOFOLLOW: i32 = 0o400000;
        O_NOFOLLOW | O_NONBLOCK
    }
}

/// Opens `path` read-only with `O_NOFOLLOW | O_NONBLOCK` on Unix so symlink swaps and FIFO
/// blocks are rejected before inspecting `file.metadata()?.is_file()`.
pub(crate) fn open_regular_file_nofollow(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(unix_open_nofollow_nonblock_flags());
    }
    opts.open(path)
}

fn read_and_sha256_file(path: &Path) -> Result<(Vec<u8>, String), BundleRoutingError> {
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
