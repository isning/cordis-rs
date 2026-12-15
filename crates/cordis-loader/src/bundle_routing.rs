//! Multi-target `cordis.bundle.json` host routing, SHA-256 verification, and N-1 compatibility.
//!
//! Delegates manifest schema parsing, SemVer host compatibility, `TargetTriple` validation,
//! `SafeRelPath` / `Sha256Digest` verification, and confined `safe_fs` I/O to `cordis-bundle`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use cordis_bundle::safe_fs::{self, SafeFsError};
use cordis_bundle::{
    ArtifactEntry, ArtifactKind as BundleArtifactKind, BUNDLE_SCHEMA_VERSION, BundleError,
    BundleManifest, HOST_TARGET_TRIPLE, HostCompatReq, RuntimeDeps, SafeRelPath, Sha256Digest,
    TargetTriple, WasmBundleExtension,
};
use cordis_permissions_contract::PermissionEntitlements;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum `bundle_schema` version supported by this host.
pub const MAX_BUNDLE_SCHEMA_VERSION: u32 = BUNDLE_SCHEMA_VERSION;

/// Standard Cordis v1 host capability identifiers supported by default during bundle artifact
/// selection.
pub const HOST_SUPPORTED_CAPS: &[&str] = &[
    "cordis.abi.v1",
    "cordis:plugin/host@0.1.0",
    "cordis:plugin/host@0.2.0",
    "cordis:plugin@0.2.0",
    "cordis:plugin/host@0.3.0",
    "cordis:plugin@0.3.0",
];

pub(crate) const MAX_BUNDLE_MANIFEST_BYTES: u64 = cordis_bundle::MAX_BUNDLE_MANIFEST_BYTES;
pub(crate) const MAX_BUNDLE_ARTIFACT_BYTES: u64 = cordis_bundle::MAX_BUNDLE_ARTIFACT_BYTES;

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

fn map_safe_fs_err(err: SafeFsError) -> BundleRoutingError {
    match err {
        SafeFsError::Io { path, source } => BundleRoutingError::Io { path, source },
        other => BundleRoutingError::Invalid(other.to_string()),
    }
}

fn map_bundle_err(err: BundleError) -> BundleRoutingError {
    match err {
        BundleError::SafeFs(sf) => map_safe_fs_err(sf),
        BundleError::Json(j) => BundleRoutingError::Json(j),
        other => BundleRoutingError::Invalid(other.to_string()),
    }
}

/// Single target artifact descriptor inside `cordis.bundle.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostBundleArtifact {
    /// Target class (`"wasm"` or `"native"`).
    pub target: String,
    /// ABI contract (`"wasm-component-v1"`, `"core-wasm-v1"`, `"stabby-v1"`, `"c-abi-v1"`).
    pub abi: String,
    /// Target triple (e.g. `"wasm32-wasip2"`, `"wasm32-wasip1"`, `"wasm32-unknown-unknown"`,
    /// or full native Rust target triple such as `"x86_64-unknown-linux-gnu"`).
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

impl From<&ArtifactEntry> for HostBundleArtifact {
    fn from(entry: &ArtifactEntry) -> Self {
        Self {
            target: entry.kind.as_str().to_owned(),
            abi: entry.abi.clone(),
            triple: entry.triple.as_str().to_owned(),
            entry: entry.entry.as_str().to_owned(),
            artifact_digest: entry.artifact_digest.to_prefixed_string(),
            required_caps: entry.required_caps.clone(),
            runtime_deps: entry.runtime_deps.clone(),
        }
    }
}

/// Parsed multi-target `cordis.bundle.json` with Must-Ignore extension tolerance and Fail-Closed
/// security validation backed by [`cordis_bundle::BundleManifest`].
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
    /// Optional typed `extensions.wasm` hints parsed from the bundle manifest.
    pub wasm_extension: Option<WasmBundleExtension>,
}

impl HostBundleManifest {
    /// Loads and validates a `cordis.bundle.json` file from disk.
    ///
    /// Opens with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` on Unix via `cordis-bundle::safe_fs`,
    /// verifies a regular file, and enforces [`MAX_BUNDLE_MANIFEST_BYTES`].
    pub fn from_file(path: &Path) -> Result<Self, BundleRoutingError> {
        let bytes = safe_fs::read_regular_file_bounded_nofollow(path, MAX_BUNDLE_MANIFEST_BYTES)
            .map_err(map_safe_fs_err)?;
        let raw = String::from_utf8(bytes).map_err(|err| BundleRoutingError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
        })?;
        Self::from_json_str(&raw)
    }

    /// Parses and validates a `cordis.bundle.json` JSON string via [`BundleManifest`].
    pub fn from_json_str(raw: &str) -> Result<Self, BundleRoutingError> {
        // Parse through `cordis_bundle::BundleManifest` first so `SafeRelPath`, `Sha256Digest`,
        // `TargetTriple`, `HostCompatReq`, `RuntimeDeps`, and `WasmBundleExtension` invariants are
        // enforced in one canonical place.
        let canonical = BundleManifest::from_json_str(raw).map_err(|err| match err {
            BundleError::Json(j) => {
                // Distinguish type-validation serde failures from raw JSON syntax errors so callers
                // inspecting `BundleRoutingError::Invalid` vs `Json` get structured diagnostics.
                if j.is_data() {
                    BundleRoutingError::Invalid(j.to_string())
                } else {
                    BundleRoutingError::Json(j)
                }
            }
            other => map_bundle_err(other),
        })?;
        canonical
            .check_host_compat(env!("CARGO_PKG_VERSION"))
            .map_err(map_bundle_err)?;
        Ok(Self::from_canonical(&canonical))
    }

    /// Converts a validated [`BundleManifest`] into a [`HostBundleManifest`].
    #[must_use]
    pub fn from_canonical(canonical: &BundleManifest) -> Self {
        Self {
            bundle_schema: canonical.bundle_schema,
            plugin_id: canonical.plugin_id.clone(),
            version: canonical.version.clone(),
            host_compat: canonical.host_compat.as_str().to_owned(),
            locales: canonical.locales.as_ref().map(|p| p.as_str().to_owned()),
            permissions: canonical.permissions.clone(),
            artifacts: canonical
                .artifacts
                .iter()
                .map(HostBundleArtifact::from)
                .collect(),
            extensions: canonical.extensions.clone(),
        }
    }

    /// Converts into a validated [`BundleManifest`].
    pub fn to_canonical(&self) -> Result<BundleManifest, BundleRoutingError> {
        let host_compat = if self.host_compat.trim().is_empty() {
            HostCompatReq::default()
        } else {
            HostCompatReq::parse(&self.host_compat)
                .map_err(|e| BundleRoutingError::Invalid(e.to_string()))?
        };
        let locales = self
            .locales
            .as_deref()
            .map(SafeRelPath::parse)
            .transpose()
            .map_err(|e| BundleRoutingError::Invalid(e.to_string()))?;
        let mut artifacts = Vec::with_capacity(self.artifacts.len());
        for art in &self.artifacts {
            let kind = match art.target.as_str() {
                "wasm" => BundleArtifactKind::Wasm,
                "native" => BundleArtifactKind::Native,
                other => {
                    return Err(BundleRoutingError::Invalid(format!(
                        "unsupported artifact target '{other}'"
                    )));
                }
            };
            let triple = TargetTriple::parse(&art.triple)
                .map_err(|e| BundleRoutingError::Invalid(e.to_string()))?;
            let entry = SafeRelPath::parse(&art.entry)
                .map_err(|e| BundleRoutingError::Invalid(e.to_string()))?;
            let artifact_digest = Sha256Digest::parse_prefixed(&art.artifact_digest)
                .map_err(|e| BundleRoutingError::Invalid(e.to_string()))?;
            artifacts.push(ArtifactEntry {
                kind,
                abi: art.abi.clone(),
                triple,
                entry,
                artifact_digest,
                required_caps: art.required_caps.clone(),
                runtime_deps: art.runtime_deps.clone(),
            });
        }
        let manifest = BundleManifest {
            bundle_schema: self.bundle_schema,
            plugin_id: self.plugin_id.clone(),
            version: if self.version.is_empty() {
                "0.1.0".to_owned()
            } else {
                self.version.clone()
            },
            host_compat,
            locales,
            permissions: self.permissions.clone(),
            artifacts,
            extensions: self.extensions.clone(),
        };
        manifest.validate().map_err(map_bundle_err)?;
        manifest
            .check_host_compat(env!("CARGO_PKG_VERSION"))
            .map_err(map_bundle_err)?;
        Ok(manifest)
    }

    /// Validates security and schema invariants fail-closed via [`BundleManifest`].
    pub fn validate(&self) -> Result<(), BundleRoutingError> {
        let _ = self.to_canonical()?;
        Ok(())
    }

    /// Extracts and validates the typed `extensions.wasm` block, if present.
    pub fn wasm_extension(&self) -> Result<Option<WasmBundleExtension>, BundleRoutingError> {
        let canonical = self.to_canonical()?;
        canonical.wasm_extension().map_err(map_bundle_err)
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
        let canonical = self.to_canonical()?;
        let wasm_extension = canonical.wasm_extension().map_err(map_bundle_err)?;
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

        let rel_entry = SafeRelPath::parse(&chosen.entry)
            .map_err(|e| BundleRoutingError::Invalid(e.to_string()))?;
        let canonical_root = fs::canonicalize(bundle_dir).map_err(|source| {
            BundleRoutingError::Io {
                path: bundle_dir.to_path_buf(),
                source,
            }
        })?;
        let (resolved_path, mut file) =
            safe_fs::open_confined_file(&canonical_root, &rel_entry).map_err(map_safe_fs_err)?;
        let bytes =
            safe_fs::read_open_file_bounded(&mut file, &resolved_path, MAX_BUNDLE_ARTIFACT_BYTES)
                .map_err(map_safe_fs_err)?;
        let actual_digest = Sha256Digest::from_bytes(&bytes).to_prefixed_string();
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
            wasm_extension,
        })
    }
}

/// Returns the exact Rust target triple of the current host binary (e.g. `x86_64-unknown-linux-gnu`).
#[must_use]
pub fn current_host_triple() -> String {
    HOST_TARGET_TRIPLE.to_owned()
}

/// Opens `path` read-only with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` via `cordis-bundle::safe_fs`.
pub(crate) fn open_regular_file_nofollow(path: &Path) -> std::io::Result<fs::File> {
    safe_fs::open_regular_file_nofollow(path).map_err(safe_fs_err_to_io)
}

/// Opens `path` with [`open_regular_file_nofollow`], verifies it is a regular file, and reads at
/// most `max_bytes` into memory.
pub(crate) fn read_regular_file_bounded_nofollow(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    safe_fs::read_regular_file_bounded_nofollow(path, max_bytes).map_err(safe_fs_err_to_io)
}

fn safe_fs_err_to_io(err: SafeFsError) -> std::io::Error {
    match err {
        SafeFsError::Io { source, .. } => source,
        SafeFsError::TooLarge { .. } => {
            std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
        }
        other => std::io::Error::new(std::io::ErrorKind::InvalidInput, other.to_string()),
    }
}
