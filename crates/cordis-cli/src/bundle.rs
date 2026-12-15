//! Versioned multi-target `cordis.bundle.json` schema, SHA-256 hashing, and dual-track validation.
//!
//! Compatibility rules:
//! - **Must-Ignore (non-security extensions)**: unknown top-level fields and `extensions.*`
//!   entries are tolerated so older hosts/CLIs can inspect newer bundles.
//! - **Fail-Closed (security & schema invariants)**: `bundle_schema > BUNDLE_SCHEMA_VERSION`,
//!   `permissions.schema_version > PERMISSIONS_SCHEMA_VERSION`, invalid `plugin_id`, or unknown
//!   built-in permission domains are rejected immediately.

use std::collections::BTreeMap;
use std::path::Path;

use cordis_plugin_abi::v1::{
    PERMISSIONS_SCHEMA_VERSION, PermissionEntitlements, validate_plugin_id,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Current supported `cordis.bundle.json` schema version.
pub const BUNDLE_SCHEMA_VERSION: u32 = 1;

/// Default host compatibility range written into freshly built bundles.
pub const DEFAULT_HOST_COMPAT: &str = ">=0.6.0 <1.0.0";

/// Single target artifact entry inside `cordis.bundle.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleArtifact {
    /// Logical target kind: `"wasm"` or `"native"`.
    pub target: String,
    /// ABI / runtime contract identifier (e.g. `"wasm-component-v1"`, `"stabby-v1"`, `"c-abi-v1"`).
    pub abi: String,
    /// Target triple (e.g. `"wasm32-wasip2"` or host OS/arch triple).
    pub triple: String,
    /// Relative path to the built artifact binary inside the bundle directory.
    pub entry: String,
    /// Content hash in `"sha256:<lowercase-hex>"` format.
    pub artifact_digest: String,
    /// Required host ABI capabilities for this artifact.
    #[serde(default)]
    pub required_caps: Vec<String>,
    /// Optional shared native runtime dependency metadata (`S2`, read before `dlopen`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_deps: Option<crate::runtime::RuntimeDeps>,
}

/// Versioned multi-target plugin bundle descriptor (`cordis.bundle.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    pub bundle_schema: u32,
    pub plugin_id: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_host_compat")]
    pub host_compat: String,
    #[serde(default)]
    pub locales: Option<String>,
    #[serde(default)]
    pub permissions: PermissionEntitlements,
    #[serde(default)]
    pub artifacts: Vec<BundleArtifact>,
    /// Forward-compatible non-security extension metadata (Must-Ignore by older hosts).
    #[serde(default)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

fn default_host_compat() -> String {
    DEFAULT_HOST_COMPAT.to_owned()
}

/// Validates that `version` is a strict SemVer string without leading or trailing whitespace.
pub fn validate_semver_version(version: &str) -> Result<(), String> {
    if version.is_empty() || version.trim() != version {
        return Err(format!(
            "invalid semver version '{version}': must be non-empty without leading/trailing whitespace"
        ));
    }
    semver::Version::parse(version)
        .map(|_| ())
        .map_err(|e| format!("invalid semver version '{version}': {e}"))
}

/// Validates that an artifact `abi` identifier is compatible with its logical `target`.
pub fn validate_abi_for_target(target: &str, abi: &str) -> Result<(), String> {
    let valid = match target {
        "wasm" => matches!(abi, "wasm-component-v1" | "core-wasm-v1"),
        "native" => matches!(abi, "stabby-v1" | "c-abi-v1"),
        _ => false,
    };
    if !valid {
        return Err(format!("unsupported abi '{abi}' for target '{target}'"));
    }
    Ok(())
}

/// Validates a `host_compat` semver range using the same whitespace/comma normalization as `cordis-loader`.
pub fn validate_host_compat_expr(expr: &str) -> Result<(), String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("bundle host_compat must not be empty".to_owned());
    }
    if semver::VersionReq::parse(trimmed).is_ok() {
        return Ok(());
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
        if semver::VersionReq::parse(&normalized).is_ok() {
            return Ok(());
        }
    }
    semver::VersionReq::parse(trimmed)
        .map(|_| ())
        .map_err(|e| format!("invalid semver host_compat '{expr}': {e}"))
}

impl BundleManifest {
    /// Validates security and schema invariants fail-closed while ignoring unknown extensions.
    pub fn validate(&self) -> Result<(), String> {
        if self.bundle_schema == 0 || self.bundle_schema > BUNDLE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported bundle_schema {} (max supported: {BUNDLE_SCHEMA_VERSION})",
                self.bundle_schema
            ));
        }
        if self.permissions.schema_version == 0
            || self.permissions.schema_version > PERMISSIONS_SCHEMA_VERSION
        {
            return Err(format!(
                "unsupported permissions.schema_version {} (max supported: {PERMISSIONS_SCHEMA_VERSION})",
                self.permissions.schema_version
            ));
        }
        validate_semver_version(&self.version)?;
        validate_host_compat_expr(&self.host_compat)?;
        validate_plugin_id(&self.plugin_id)
            .map_err(|e| format!("invalid plugin_id '{}': {e}", self.plugin_id))?;
        self.permissions
            .validate(&self.plugin_id)
            .map_err(|e| format!("invalid permissions manifest: {e}"))?;
        if let Some(ref locales) = self.locales {
            validate_safe_relative_entry(locales)
                .map_err(|e| format!("invalid locales path: {e}"))?;
        }
        for art in &self.artifacts {
            if !matches!(art.target.as_str(), "wasm" | "native") {
                return Err(format!("unsupported artifact target '{}'", art.target));
            }
            if art.abi.trim().is_empty() || art.triple.trim().is_empty() {
                return Err(format!(
                    "artifact '{}' must specify non-empty abi and triple",
                    art.entry
                ));
            }
            validate_abi_for_target(&art.target, &art.abi)?;
            validate_safe_relative_entry(&art.entry)?;
            for cap in &art.required_caps {
                if cap.trim().is_empty() || cap.contains('\0') {
                    return Err(format!(
                        "artifact '{}' contains invalid required_caps entry '{cap}': must not be empty, whitespace-only, or contain NUL",
                        art.entry
                    ));
                }
            }
            let digest_ok = art
                .artifact_digest
                .strip_prefix("sha256:")
                .is_some_and(|hex| {
                    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                });
            if !digest_ok {
                return Err(format!(
                    "invalid artifact_digest '{}' (expected sha256:<64-lowercase-hex>)",
                    art.artifact_digest
                ));
            }
            if let Some(ref rd) = art.runtime_deps {
                rd.validate()?;
            }
        }
        Ok(())
    }

    /// Inserts or replaces an artifact matching `(target, triple)` so multi-target builds accumulate,
    /// keeping `artifacts` deterministically sorted.
    pub fn upsert_artifact(&mut self, artifact: BundleArtifact) {
        if let Some(existing) = self
            .artifacts
            .iter_mut()
            .find(|a| a.target == artifact.target && a.triple == artifact.triple)
        {
            *existing = artifact;
        } else {
            self.artifacts.push(artifact);
        }
        self.artifacts.sort_by(|a, b| {
            (&a.target, &a.triple, &a.abi, &a.entry).cmp(&(&b.target, &b.triple, &b.abi, &b.entry))
        });
    }

    /// Computes a deterministic combined digest string for lockfile recording.
    pub fn primary_digest(&self) -> String {
        if self.artifacts.is_empty() {
            return self.version.clone();
        }
        if self.artifacts.len() == 1 {
            return self.artifacts[0].artifact_digest.clone();
        }
        let mut sorted: Vec<&BundleArtifact> = self.artifacts.iter().collect();
        sorted.sort_by(|a, b| {
            (&a.target, &a.triple, &a.abi, &a.entry, &a.artifact_digest)
                .cmp(&(&b.target, &b.triple, &b.abi, &b.entry, &b.artifact_digest))
        });
        let mut hasher = Sha256::new();
        for art in sorted {
            hasher.update(art.target.as_bytes());
            hasher.update(b"\0");
            hasher.update(art.triple.as_bytes());
            hasher.update(b"\0");
            hasher.update(art.abi.as_bytes());
            hasher.update(b"\0");
            hasher.update(art.entry.as_bytes());
            hasher.update(b"\0");
            hasher.update(art.artifact_digest.as_bytes());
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

/// Validates that a relative bundle path contains only normal path components without traversal.
pub fn validate_safe_relative_entry(entry: &str) -> Result<(), String> {
    use std::path::Component;
    if entry.is_empty() || entry.contains('\0') || entry.contains('\\') {
        return Err(format!(
            "invalid relative path '{entry}': empty, NUL, or backslash forbidden"
        ));
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        return Err(format!(
            "invalid relative path '{entry}': must be relative to bundle directory"
        ));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                if seg.to_string_lossy().contains(':') {
                    return Err(format!(
                        "invalid relative path '{entry}': drive prefix or colon forbidden"
                    ));
                }
                has_normal = true;
            }
            _ => {
                return Err(format!(
                    "invalid relative path '{entry}': traversal or root component forbidden"
                ));
            }
        }
    }
    if !has_normal {
        return Err(format!("invalid relative path '{entry}': empty path"));
    }
    Ok(())
}

/// Computes `"sha256:<64-hex>"` over the provided raw bytes.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("sha256:{hex}")
}

/// Runs the post-link TLS destructor symbol audit on a native `SAFE_UNLOAD`
/// (`--shared-std` / `--shared-runtime`) artifact before bundling.
pub fn audit_native_safe_unload_artifact(
    bytes: &[u8],
) -> Result<crate::tls_audit::TlsAuditReport, String> {
    crate::tls_audit::audit_binary_bytes(bytes).map_err(|e| e.to_string())
}
