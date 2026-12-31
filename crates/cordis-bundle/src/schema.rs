//! Single canonical `cordis.bundle.json` schema and fail-closed validator.
//!
//! Validation rules:
//! - **Fail-Closed top-level & nested structs**: `#[serde(deny_unknown_fields)]` rejects
//!   unknown keys on `BundleManifest`, `ArtifactEntry`, `WasmBundleExtension`, and
//!   `PermissionEntitlements`; only `extensions.*` (`BTreeMap<String, Value>`) carries
//!   explicit extension keys.
//! - **Exact schema version & strict primitives**: `bundle_schema != BUNDLE_SCHEMA_VERSION`,
//!   `permissions.schema_version != PERMISSIONS_SCHEMA_VERSION`, missing or invalid SemVer
//!   `version`, non-comma-separated `host_compat`, invalid `abi`/`triple` pairs, unsafe paths,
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

/// Minimum per-plugin Wasm linear memory ceiling (1 Wasm page = 64 KiB).
pub const MIN_WASM_MEMORY_CAP_BYTES: u64 = 64 * 1024;

/// Default per-plugin linear memory ceiling in the low-footprint profile (2 MiB).
pub const DEFAULT_WASM_MEMORY_CAP_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum per-plugin 32-bit Wasm linear memory ceiling (4 GiB).
pub const MAX_WASM_LINEAR_MEMORY_BYTES: u64 = 1_u64 << 32;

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
#[serde(deny_unknown_fields)]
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
    /// Content hash in `"sha256:<64-lowercase-hex>"` format, or `None` when unsealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_digest: Option<Sha256Digest>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmBundleExtension {
    /// Guest stack size enforced at link time (default: 32 KiB).
    #[serde(default = "default_wasm_stack_size")]
    pub stack_size_bytes: u32,
    /// Cargo optimization level used to compile the guest (`"0"`, `"1"`, `"2"`, `"3"`, `"s"`, `"z"`).
    #[serde(default = "default_wasm_opt_level")]
    pub opt_level: String,
    /// Per-plugin linear memory ceiling in bytes (`64 KiB ..= 4 GiB`, default: 2 MiB).
    #[serde(default = "default_wasm_max_memory")]
    pub max_memory_bytes: u64,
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
    /// Validates Wasm extension invariants (non-zero stack, valid opt-level,
    /// `64 KiB ..= 4 GiB` linear memory ceiling, and `stack_size_bytes <= max_memory_bytes`).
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
        if !(MIN_WASM_MEMORY_CAP_BYTES..=MAX_WASM_LINEAR_MEMORY_BYTES)
            .contains(&self.max_memory_bytes)
        {
            return Err(BundleError::Invalid(format!(
                "extensions.wasm.max_memory_bytes {} must be within {}..={}",
                self.max_memory_bytes, MIN_WASM_MEMORY_CAP_BYTES, MAX_WASM_LINEAR_MEMORY_BYTES
            )));
        }
        if u64::from(self.stack_size_bytes) > self.max_memory_bytes {
            return Err(BundleError::Invalid(format!(
                "extensions.wasm.stack_size_bytes ({}) must not exceed max_memory_bytes ({})",
                self.stack_size_bytes, self.max_memory_bytes
            )));
        }
        Ok(())
    }
}

const fn default_wasm_stack_size() -> u32 {
    WASM_GUEST_STACK_SIZE_BYTES
}

fn default_wasm_opt_level() -> String {
    WASM_GUEST_OPT_LEVEL.to_owned()
}

const fn default_wasm_max_memory() -> u64 {
    DEFAULT_WASM_MEMORY_CAP_BYTES
}

/// Canonical versioned multi-target plugin bundle descriptor (`cordis.bundle.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    /// Bundle schema version (must equal [`BUNDLE_SCHEMA_VERSION`]).
    pub bundle_schema: u32,
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Plugin strict SemVer version (required).
    pub version: String,
    /// SemVer host compatibility range (e.g. `">=0.6.0, <1.0.0"`).
    #[serde(default)]
    pub host_compat: HostCompatReq,
    /// Optional confined relative locales directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locales: Option<SafeRelPath>,
    /// Declarative sandbox permissions (Fail-Closed on unknown fields/domains or mismatched `schema_version`).
    #[serde(default)]
    pub permissions: PermissionEntitlements,
    /// Candidate target artifacts.
    #[serde(default)]
    pub artifacts: Vec<ArtifactEntry>,
    /// Explicit non-security extension metadata namespace.
    #[serde(default)]
    pub extensions: BTreeMap<String, serde_json::Value>,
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
        let bytes = safe_fs::read_regular_file_bounded(
            path,
            MAX_BUNDLE_MANIFEST_BYTES,
            safe_fs::SymlinkPolicy::NoFollow,
        )?;
        let raw = String::from_utf8(bytes).map_err(|err| {
            BundleError::Invalid(format!("bundle manifest is not valid UTF-8: {err}"))
        })?;
        Self::from_json_str(&raw)
    }

    /// Single canonical fail-closed validator for `cordis.bundle.json`.
    pub fn validate(&self) -> Result<(), BundleError> {
        if self.bundle_schema != BUNDLE_SCHEMA_VERSION {
            return Err(BundleError::Invalid(format!(
                "unsupported bundle_schema {} (expected {BUNDLE_SCHEMA_VERSION})",
                self.bundle_schema
            )));
        }
        if self.permissions.schema_version != PERMISSIONS_SCHEMA_VERSION {
            return Err(BundleError::Invalid(format!(
                "unsupported permissions.schema_version {} (expected {PERMISSIONS_SCHEMA_VERSION})",
                self.permissions.schema_version
            )));
        }
        validate_semver_version(&self.version)?;
        validate_plugin_id(&self.plugin_id).map_err(|e| {
            BundleError::Invalid(format!("invalid plugin_id `{}`: {e}", self.plugin_id))
        })?;
        self.permissions
            .validate(&self.plugin_id)
            .map_err(|e| BundleError::Invalid(format!("invalid permissions manifest: {e}")))?;
        if let Some(ref locales) = self.locales {
            validate_relative_locales_path(locales.as_str()).map_err(|e| {
                BundleError::Invalid(format!("invalid locales path `{locales}`: {e}"))
            })?;
        }
        for art in &self.artifacts {
            art.validate()?;
        }
        let _ = self.wasm_extension()?;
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

    /// Extracts and validates the typed `extensions.wasm` block without cloning the JSON AST.
    pub fn wasm_extension(&self) -> Result<Option<WasmBundleExtension>, BundleError> {
        let Some(val) = self.extensions.get("wasm") else {
            return Ok(None);
        };
        let ext = WasmBundleExtension::deserialize(val)?;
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

    /// Computes a deterministic combined [`Sha256Digest`] across `artifacts` for lockfile recording.
    ///
    /// Returns `None` when `artifacts` is empty or when **any** artifact is unsealed
    /// (`artifact_digest` is `None`).
    #[must_use]
    pub fn primary_digest(&self) -> Option<Sha256Digest> {
        match self.artifacts.as_slice() {
            [] => None,
            [single] => single.artifact_digest,
            many => {
                let mut sealed: Vec<(&ArtifactEntry, Sha256Digest)> =
                    Vec::with_capacity(many.len());
                for art in many {
                    let digest = art.artifact_digest?;
                    sealed.push((art, digest));
                }
                sealed.sort_by(|(a, da), (b, db)| {
                    (&a.kind, &a.triple, &a.abi, &a.entry, da)
                        .cmp(&(&b.kind, &b.triple, &b.abi, &b.entry, db))
                });
                let mut hasher = Sha256::new();
                let mut hex_buf = [0u8; 64];
                for (art, digest) in sealed {
                    hasher.update(art.kind.as_str().as_bytes());
                    hasher.update(b"\0");
                    hasher.update(art.triple.as_str().as_bytes());
                    hasher.update(b"\0");
                    hasher.update(art.abi.as_bytes());
                    hasher.update(b"\0");
                    hasher.update(art.entry.as_str().as_bytes());
                    hasher.update(b"\0sha256:");
                    hasher.update(digest.encode_hex_stack(&mut hex_buf).as_bytes());
                    hasher.update(b"\n");
                }
                let digest = hasher.finalize();
                Some(Sha256Digest::from_raw(digest.into()))
            }
        }
    }
}

/// Validates that `version` is a strict SemVer string without leading or trailing whitespace.
pub fn validate_semver_version(version: &str) -> Result<(), BundleError> {
    cordis_permissions_contract::validate_semver_version(version).map_err(|reason| {
        BundleError::Invalid(format!("invalid semver version `{version}`: {reason}"))
    })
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
