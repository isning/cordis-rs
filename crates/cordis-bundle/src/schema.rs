//! Single canonical `cordis.bundle.json` schema and fail-closed validator.
//!
//! Compatibility rules:
//! - **Must-Ignore (non-security extensions)**: unknown top-level fields and unknown
//!   `extensions.*` entries are tolerated so older hosts/CLIs can inspect newer bundles.
//! - **Fail-Closed (security & schema invariants)**: `bundle_schema > BUNDLE_SCHEMA_VERSION`,
//!   `permissions.schema_version > PERMISSIONS_SCHEMA_VERSION`, invalid `plugin_id`,
//!   malformed SemVer `version` or `host_compat`, invalid `abi`/`triple` pairs, unsafe paths,
//!   or malformed `runtime_deps` are rejected immediately.

use std::collections::BTreeMap;
use std::path::Path;

use cordis_permissions_contract::{
    PERMISSIONS_SCHEMA_VERSION, PermissionEntitlements, validate_plugin_id,
    validate_relative_locales_path,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::runtime_store::{RuntimeDeps, RuntimeStoreError};
use crate::safe_fs::{self, SafeFsError};
use crate::types::{HostCompatReq, SafeRelPath, Sha256Digest, TargetTriple, TypeValidationError};

/// Current supported `cordis.bundle.json` schema version.
pub const BUNDLE_SCHEMA_VERSION: u32 = 1;

/// Maximum allowed size of a `cordis.bundle.json` manifest file (1 MiB).
pub const MAX_BUNDLE_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Maximum allowed size of a single plugin artifact binary (256 MiB).
pub const MAX_BUNDLE_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

/// Default Wasm guest stack size (32 KiB) enforced via `-C link-arg=-zstack-size=32768`.
pub const WASM_GUEST_STACK_SIZE_BYTES: u32 = 32_768;

/// Default Cargo `opt-level` for Wasm guest artifacts (`"z"` for minimal size/RSS).
pub const WASM_GUEST_OPT_LEVEL: &str = "z";

/// Default per-plugin linear memory ceiling in the low-footprint profile (2 MiB).
pub const DEFAULT_WASM_MEMORY_CAP_BYTES: usize = 2 * 1024 * 1024;

/// Errors returned when parsing or validating a [`BundleManifest`].
#[derive(Debug, Error)]
pub enum BundleError {
    /// Fail-closed schema or security validation error.
    #[error("bundle validation failed: {0}")]
    Invalid(String),
    /// Strongly-typed primitive validation error.
    #[error(transparent)]
    Type(#[from] TypeValidationError),
    /// Runtime dependency descriptor validation error.
    #[error(transparent)]
    RuntimeDeps(#[from] RuntimeStoreError),
    /// Confined filesystem read error.
    #[error(transparent)]
    SafeFs(#[from] SafeFsError),
    /// JSON parsing or serialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Logical artifact target class inside `cordis.bundle.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactKind {
    /// WebAssembly component or core module (`wasm32-*`).
    Wasm,
    /// Native shared library (`stabby-v1` or `c-abi-v1`).
    Native,
}

impl ArtifactKind {
    /// Returns the canonical lowercase string (`"wasm"` or `"native"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wasm => "wasm",
            Self::Native => "native",
        }
    }
}

impl std::fmt::Display for ArtifactKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single target artifact entry inside `cordis.bundle.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactEntry {
    /// Logical target kind (`"wasm"` or `"native"`).
    #[serde(rename = "target")]
    pub kind: ArtifactKind,
    /// ABI / runtime contract identifier (`"wasm-component-v1"`, `"core-wasm-v1"`,
    /// `"stabby-v1"`, `"c-abi-v1"`).
    pub abi: String,
    /// Target triple (e.g. `"wasm32-wasip2"` or `"x86_64-unknown-linux-gnu"`).
    pub triple: TargetTriple,
    /// Relative path to the built artifact binary inside the bundle directory.
    pub entry: SafeRelPath,
    /// Content hash in `"sha256:<64-lowercase-hex>"` format.
    pub artifact_digest: Sha256Digest,
    /// Required host ABI capabilities for this artifact.
    #[serde(default)]
    pub required_caps: Vec<String>,
    /// Optional shared native runtime dependency metadata (`S2`, read before `dlopen`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_deps: Option<RuntimeDeps>,
}

impl ArtifactEntry {
    /// Validates ABI, target triple compatibility, required capabilities, and `runtime_deps`.
    pub fn validate(&self) -> Result<(), BundleError> {
        validate_abi_for_target(self.kind, &self.abi, &self.triple)?;
        for cap in &self.required_caps {
            if cap.trim().is_empty() || cap.contains('\0') {
                return Err(BundleError::Invalid(format!(
                    "artifact `{}` contains invalid required_caps entry `{cap}`: must be non-empty without NUL",
                    self.entry
                )));
            }
        }
        if let Some(ref rd) = self.runtime_deps {
            if self.kind != ArtifactKind::Native {
                return Err(BundleError::Invalid(format!(
                    "artifact `{}` declares runtime_deps but target is `{}` (only native artifacts may declare runtime_deps)",
                    self.entry, self.kind
                )));
            }
            rd.validate()?;
        }
        Ok(())
    }
}

/// Typed `extensions.wasm` metadata for Wasm guest builds and load-time `.cwasm` caching.
///
/// Intentionally omits the dead build-time `--precompile` flag; `.cwasm` caching is a
/// load-time host concern governed by `cache_compiled_module` and `cwasm_cache_subdir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmBundleExtension {
    /// Guest stack size enforced at link time (default: 32 KiB).
    #[serde(default = "default_wasm_stack_size")]
    pub stack_size_bytes: u32,
    /// Cargo optimization level used to compile the guest (`"0"`, `"1"`, `"2"`, `"3"`, `"s"`, `"z"`).
    #[serde(default = "default_wasm_opt_level")]
    pub opt_level: String,
    /// Per-plugin linear memory ceiling in bytes (default: 2 MiB).
    #[serde(default = "default_wasm_max_memory")]
    pub max_memory_bytes: usize,
    /// Whether the plugin explicitly opts into idle `Store` hibernation.
    #[serde(default)]
    pub hibernatable: bool,
    /// Load-time hint requesting the host to cache the compiled `.cwasm` artifact on disk.
    #[serde(default)]
    pub cache_compiled_module: bool,
    /// Optional confined relative subdirectory hint under the host's `.cwasm` cache root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwasm_cache_subdir: Option<SafeRelPath>,
}

impl Default for WasmBundleExtension {
    fn default() -> Self {
        Self {
            stack_size_bytes: WASM_GUEST_STACK_SIZE_BYTES,
            opt_level: WASM_GUEST_OPT_LEVEL.to_owned(),
            max_memory_bytes: DEFAULT_WASM_MEMORY_CAP_BYTES,
            hibernatable: false,
            cache_compiled_module: false,
            cwasm_cache_subdir: None,
        }
    }
}

impl WasmBundleExtension {
    /// Validates Wasm extension invariants (non-zero stack, valid opt-level, >= 1 Wasm page memory).
    pub fn validate(&self) -> Result<(), BundleError> {
        if self.stack_size_bytes == 0 {
            return Err(BundleError::Invalid(
                "extensions.wasm.stack_size_bytes must be greater than 0".to_owned(),
            ));
        }
        if !matches!(self.opt_level.as_str(), "0" | "1" | "2" | "3" | "s" | "z") {
            return Err(BundleError::Invalid(format!(
                "invalid extensions.wasm.opt_level `{}` (expected 0, 1, 2, 3, s, or z)",
                self.opt_level
            )));
        }
        if self.max_memory_bytes < 64 * 1024 {
            return Err(BundleError::Invalid(
                "extensions.wasm.max_memory_bytes must be at least 65536 bytes (1 Wasm page)"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

fn default_wasm_stack_size() -> u32 {
    WASM_GUEST_STACK_SIZE_BYTES
}

fn default_wasm_opt_level() -> String {
    WASM_GUEST_OPT_LEVEL.to_owned()
}

fn default_wasm_max_memory() -> usize {
    DEFAULT_WASM_MEMORY_CAP_BYTES
}

/// Canonical versioned multi-target plugin bundle descriptor (`cordis.bundle.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    /// Bundle schema version (`1`).
    pub bundle_schema: u32,
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Plugin strict SemVer version.
    #[serde(default = "default_version")]
    pub version: String,
    /// SemVer host compatibility range (e.g. `">=0.6.0 <1.0.0"`).
    #[serde(default)]
    pub host_compat: HostCompatReq,
    /// Optional confined relative locales directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locales: Option<SafeRelPath>,
    /// Declarative sandbox permissions (Fail-Closed on unknown domains or higher `schema_version`).
    #[serde(default)]
    pub permissions: PermissionEntitlements,
    /// Candidate target artifacts.
    #[serde(default)]
    pub artifacts: Vec<ArtifactEntry>,
    /// Forward-compatible non-security extension metadata (Must-Ignore for unknown keys).
    #[serde(default)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

impl BundleManifest {
    /// Parses and validates a `cordis.bundle.json` JSON string fail-closed.
    pub fn from_json_str(raw: &str) -> Result<Self, BundleError> {
        let bundle: Self = serde_json::from_str(raw)?;
        bundle.validate()?;
        Ok(bundle)
    }

    /// Reads, parses, and validates a `cordis.bundle.json` confined under `root` via `safe_fs`.
    pub fn from_confined_file(root: &Path, rel: &SafeRelPath) -> Result<Self, BundleError> {
        let bytes = safe_fs::read_confined_file_bounded(root, rel, MAX_BUNDLE_MANIFEST_BYTES)?;
        let raw = String::from_utf8(bytes).map_err(|err| {
            BundleError::Invalid(format!("bundle manifest is not valid UTF-8: {err}"))
        })?;
        Self::from_json_str(&raw)
    }

    /// Reads, parses, and validates a `cordis.bundle.json` file with `O_NOFOLLOW` and size bounds.
    pub fn from_file(path: &Path) -> Result<Self, BundleError> {
        let bytes = safe_fs::read_regular_file_bounded_nofollow(path, MAX_BUNDLE_MANIFEST_BYTES)?;
        let raw = String::from_utf8(bytes).map_err(|err| {
            BundleError::Invalid(format!("bundle manifest is not valid UTF-8: {err}"))
        })?;
        Self::from_json_str(&raw)
    }

    /// Single canonical fail-closed validator for `cordis.bundle.json`.
    pub fn validate(&self) -> Result<(), BundleError> {
        if self.bundle_schema == 0 || self.bundle_schema > BUNDLE_SCHEMA_VERSION {
            return Err(BundleError::Invalid(format!(
                "unsupported bundle_schema {} (max supported: {BUNDLE_SCHEMA_VERSION})",
                self.bundle_schema
            )));
        }
        if self.permissions.schema_version == 0
            || self.permissions.schema_version > PERMISSIONS_SCHEMA_VERSION
        {
            return Err(BundleError::Invalid(format!(
                "unsupported permissions.schema_version {} (max supported: {PERMISSIONS_SCHEMA_VERSION})",
                self.permissions.schema_version
            )));
        }
        validate_semver_version(&self.version)?;
        validate_plugin_id(&self.plugin_id)
            .map_err(|e| BundleError::Invalid(format!("invalid plugin_id `{}`: {e}", self.plugin_id)))?;
        self.permissions
            .validate(&self.plugin_id)
            .map_err(|e| BundleError::Invalid(format!("invalid permissions manifest: {e}")))?;
        if let Some(ref locales) = self.locales {
            validate_relative_locales_path(locales.as_str())
                .map_err(|e| BundleError::Invalid(format!("invalid locales path `{locales}`: {e}")))?;
        }
        for art in &self.artifacts {
            art.validate()?;
        }
        if self.extensions.contains_key("wasm") {
            let _ = self.wasm_extension()?;
        }
        Ok(())
    }

    /// Verifies that `host_version` satisfies `self.host_compat`.
    pub fn check_host_compat(&self, host_version: &str) -> Result<(), BundleError> {
        if !self.host_compat.matches_str(host_version)? {
            return Err(BundleError::Invalid(format!(
                "host version `{host_version}` does not satisfy bundle host_compat `{}`",
                self.host_compat
            )));
        }
        Ok(())
    }

    /// Extracts and validates the typed `extensions.wasm` block, if present.
    pub fn wasm_extension(&self) -> Result<Option<WasmBundleExtension>, BundleError> {
        let Some(val) = self.extensions.get("wasm") else {
            return Ok(None);
        };
        let ext: WasmBundleExtension = serde_json::from_value(val.clone())?;
        ext.validate()?;
        Ok(Some(ext))
    }

    /// Validates and stores a typed [`WasmBundleExtension`] under `extensions["wasm"]`.
    pub fn set_wasm_extension(&mut self, ext: &WasmBundleExtension) -> Result<(), BundleError> {
        ext.validate()?;
        self.extensions
            .insert("wasm".to_owned(), serde_json::to_value(ext)?);
        Ok(())
    }

    /// Inserts or replaces an artifact matching `(kind, triple)` so multi-target builds
    /// accumulate while keeping `artifacts` deterministically sorted.
    pub fn upsert_artifact(&mut self, artifact: ArtifactEntry) {
        if let Some(existing) = self
            .artifacts
            .iter_mut()
            .find(|a| a.kind == artifact.kind && a.triple == artifact.triple)
        {
            *existing = artifact;
        } else {
            self.artifacts.push(artifact);
        }
        self.artifacts.sort_by(|a, b| {
            (&a.kind, &a.triple, &a.abi, &a.entry).cmp(&(&b.kind, &b.triple, &b.abi, &b.entry))
        });
    }

    /// Computes a deterministic combined digest string for lockfile recording.
    #[must_use]
    pub fn primary_digest(&self) -> String {
        if self.artifacts.is_empty() {
            return self.version.clone();
        }
        if self.artifacts.len() == 1 {
            return self.artifacts[0].artifact_digest.to_prefixed_string();
        }
        let mut sorted: Vec<&ArtifactEntry> = self.artifacts.iter().collect();
        sorted.sort_by(|a, b| {
            (&a.kind, &a.triple, &a.abi, &a.entry, &a.artifact_digest)
                .cmp(&(&b.kind, &b.triple, &b.abi, &b.entry, &b.artifact_digest))
        });
        let mut hasher = Sha256::new();
        for art in sorted {
            hasher.update(art.kind.as_str().as_bytes());
            hasher.update(b"\0");
            hasher.update(art.triple.as_str().as_bytes());
            hasher.update(b"\0");
            hasher.update(art.abi.as_bytes());
            hasher.update(b"\0");
            hasher.update(art.entry.as_str().as_bytes());
            hasher.update(b"\0");
            hasher.update(art.artifact_digest.to_prefixed_string().as_bytes());
            hasher.update(b"\n");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        format!("sha256:{hex}")
    }
}

/// Validates that `version` is a strict SemVer string without leading or trailing whitespace.
pub fn validate_semver_version(version: &str) -> Result<(), BundleError> {
    if version.is_empty() || version.trim() != version {
        return Err(BundleError::Invalid(format!(
            "invalid semver version `{version}`: must be non-empty without leading/trailing whitespace"
        )));
    }
    semver::Version::parse(version)
        .map(|_| ())
        .map_err(|e| BundleError::Invalid(format!("invalid semver version `{version}`: {e}")))
}

/// Validates that `(kind, abi, triple)` form a supported Cordis artifact target contract.
pub fn validate_abi_for_target(
    kind: ArtifactKind,
    abi: &str,
    triple: &TargetTriple,
) -> Result<(), BundleError> {
    match kind {
        ArtifactKind::Wasm => {
            let valid = match abi {
                "wasm-component-v1" => triple.as_str() == "wasm32-wasip2",
                "core-wasm-v1" => matches!(
                    triple.as_str(),
                    "wasm32-wasip2" | "wasm32-wasip1" | "wasm32-unknown-unknown"
                ),
                _ => false,
            };
            if !valid {
                return Err(BundleError::Invalid(format!(
                    "unsupported abi `{abi}` for wasm target triple `{triple}`"
                )));
            }
        }
        ArtifactKind::Native => {
            if !matches!(abi, "stabby-v1" | "c-abi-v1") {
                return Err(BundleError::Invalid(format!(
                    "unsupported abi `{abi}` for native target"
                )));
            }
            if triple.is_wasm() {
                return Err(BundleError::Invalid(format!(
                    "native artifact cannot use wasm target triple `{triple}`"
                )));
            }
        }
    }
    Ok(())
}
