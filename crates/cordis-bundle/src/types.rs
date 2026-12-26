//! Strongly-typed manifest primitives for `cordis.bundle.json` and runtime descriptors.

use std::fmt::{self, Write as _};
use std::path::{Component, Path};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Exact Rust target triple for which this `cordis-bundle` binary was compiled,
/// injected at build time from Cargo's `TARGET` environment variable.
pub const HOST_TARGET_TRIPLE: &str = env!("CORDIS_HOST_TARGET_TRIPLE");

/// Default host compatibility range written into freshly built bundles.
pub const DEFAULT_HOST_COMPAT: &str = ">=0.6.0 <1.0.0";

/// Errors returned when constructing or validating strongly-typed bundle primitives.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TypeValidationError {
    /// Relative path was empty, absolute, contained traversal, backslashes, colons, or NUL.
    #[error("invalid relative path `{value}`: {reason}")]
    InvalidPath {
        /// Rejected input string.
        value: String,
        /// Reason for rejection.
        reason: String,
    },
    /// SHA-256 digest was not 64 lowercase hex characters (with or without `sha256:` prefix).
    #[error("invalid SHA-256 digest `{value}`: {reason}")]
    InvalidDigest {
        /// Rejected input string.
        value: String,
        /// Reason for rejection.
        reason: String,
    },
    /// SemVer host compatibility range was empty or malformed.
    #[error("invalid host_compat expression `{value}`: {reason}")]
    InvalidHostCompat {
        /// Rejected input string.
        value: String,
        /// Reason for rejection.
        reason: String,
    },
    /// Target triple was malformed.
    #[error("invalid target triple `{value}`: {reason}")]
    InvalidTargetTriple {
        /// Rejected input string.
        value: String,
        /// Reason for rejection.
        reason: String,
    },
}

/// Validated, normalized, traversal-free relative path inside a bundle or store directory.
///
/// Guarantees:
/// - Non-empty
/// - No NUL bytes, backslashes, or colons (Windows drive prefixes)
/// - Not absolute
/// - Every path component is [`Component::Normal`] (no `.` or `..` or empty segments)
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeRelPath(String);

impl SafeRelPath {
    /// Parses and validates a relative path.
    pub fn parse(raw: &str) -> Result<Self, TypeValidationError> {
        if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "must be non-empty without NUL bytes or backslashes".to_owned(),
            });
        }
        if raw.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        }) {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "control characters and Unicode bidirectional overrides are forbidden"
                    .to_owned(),
            });
        }
        if raw.starts_with('/') || raw.ends_with('/') || raw.contains("//") {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "must be a clean relative path without leading, trailing, or duplicate slashes"
                    .to_owned(),
            });
        }
        if raw.split('/').any(|seg| matches!(seg, "." | "..")) {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "`.` and `..` path segments are forbidden".to_owned(),
            });
        }
        let path = Path::new(raw);
        if path.is_absolute() {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "absolute paths are forbidden".to_owned(),
            });
        }
        let mut has_normal = false;
        for comp in path.components() {
            match comp {
                Component::Normal(seg) => {
                    let seg_str = seg.to_string_lossy();
                    if seg_str.contains(':') {
                        return Err(TypeValidationError::InvalidPath {
                            value: raw.to_owned(),
                            reason: "colons and drive prefixes are forbidden".to_owned(),
                        });
                    }
                    has_normal = true;
                }
                _ => {
                    return Err(TypeValidationError::InvalidPath {
                        value: raw.to_owned(),
                        reason: "traversal or root components are forbidden".to_owned(),
                    });
                }
            }
        }
        if !has_normal {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "path must contain at least one segment".to_owned(),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Parses and validates a single-segment filename (no directory separators).
    pub fn parse_single_filename(raw: &str) -> Result<Self, TypeValidationError> {
        let parsed = Self::parse(raw)?;
        if !parsed.is_single_filename() {
            return Err(TypeValidationError::InvalidPath {
                value: raw.to_owned(),
                reason: "must be a single filename without directory separators".to_owned(),
            });
        }
        Ok(parsed)
    }

    /// Returns `true` if this path consists of exactly one path segment.
    #[must_use]
    pub fn is_single_filename(&self) -> bool {
        !self.0.contains('/')
    }

    /// Returns the validated relative path as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the validated relative path as a [`Path`].
    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// Iterates over the normal path segments.
    pub fn segments(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.0.split('/')
    }
}

impl fmt::Display for SafeRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SafeRelPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<Path> for SafeRelPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl FromStr for SafeRelPath {
    type Err = TypeValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for SafeRelPath {
    type Error = TypeValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl Serialize for SafeRelPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SafeRelPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validated lowercase 64-hex SHA-256 content digest.
///
/// Serializes as `"sha256:<64-lowercase-hex>"` by default (matching `cordis.bundle.json`'s
/// `artifact_digest` format). Use [`serde_bare_hex`] for bare 64-hex fields such as
/// `runtime_deps.bundle_sha256`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest(String);

impl Sha256Digest {
    /// Computes the SHA-256 digest of `bytes`.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Self(hex)
    }

    /// Parses a bare 64-lowercase-hex SHA-256 digest.
    pub fn parse_hex(raw: &str) -> Result<Self, TypeValidationError> {
        if raw.len() != 64 || !raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(TypeValidationError::InvalidDigest {
                value: raw.to_owned(),
                reason: "expected 64 lowercase hex characters".to_owned(),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Parses a `"sha256:<64-lowercase-hex>"` digest string.
    pub fn parse_prefixed(raw: &str) -> Result<Self, TypeValidationError> {
        let hex = raw
            .strip_prefix("sha256:")
            .ok_or_else(|| TypeValidationError::InvalidDigest {
                value: raw.to_owned(),
                reason: "expected `sha256:<64-lowercase-hex>` prefix".to_owned(),
            })?;
        Self::parse_hex(hex)
    }

    /// Returns the bare 64-lowercase-hex digest string.
    #[must_use]
    pub fn as_hex(&self) -> &str {
        &self.0
    }

    /// Returns the `"sha256:<64-lowercase-hex>"` representation.
    #[must_use]
    pub fn to_prefixed_string(&self) -> String {
        format!("sha256:{}", self.0)
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", self.0)
    }
}

impl FromStr for Sha256Digest {
    type Err = TypeValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_prefixed(s)
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_prefixed_string())
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse_prefixed(&raw).map_err(serde::de::Error::custom)
    }
}

/// Serde adapter for serializing and deserializing [`Sha256Digest`] as bare 64-lowercase-hex.
pub mod serde_bare_hex {
    use super::Sha256Digest;
    use serde::{Deserialize, Deserializer, Serializer};

    /// Serializes a [`Sha256Digest`] as a bare 64-lowercase-hex string.
    pub fn serialize<S: Serializer>(
        digest: &Sha256Digest,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(digest.as_hex())
    }

    /// Deserializes a bare 64-lowercase-hex string into a [`Sha256Digest`].
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Sha256Digest, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Sha256Digest::parse_hex(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validated SemVer host compatibility requirement (`host_compat`).
///
/// Accepts both comma-separated SemVer ranges (`">=0.6.0, <1.0.0"`) and
/// whitespace-separated comparator pairs (`">=0.6.0 <1.0.0"`), while rejecting
/// empty or malformed expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCompatReq {
    raw: String,
    req: semver::VersionReq,
}

impl HostCompatReq {
    /// Parses and validates a `host_compat` SemVer range expression.
    pub fn parse(expr: &str) -> Result<Self, TypeValidationError> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Err(TypeValidationError::InvalidHostCompat {
                value: expr.to_owned(),
                reason: "host_compat must not be empty".to_owned(),
            });
        }
        if let Ok(req) = semver::VersionReq::parse(trimmed) {
            return Ok(Self {
                raw: trimmed.to_owned(),
                req,
            });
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
                return Ok(Self {
                    raw: trimmed.to_owned(),
                    req,
                });
            }
        }
        Err(TypeValidationError::InvalidHostCompat {
            value: expr.to_owned(),
            reason: semver::VersionReq::parse(trimmed)
                .expect_err("already checked Ok above")
                .to_string(),
        })
    }

    /// Returns the original normalized expression string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Returns the parsed [`semver::VersionReq`].
    #[must_use]
    pub fn version_req(&self) -> &semver::VersionReq {
        &self.req
    }

    /// Returns `true` if `version` satisfies this compatibility requirement.
    #[must_use]
    pub fn matches(&self, version: &semver::Version) -> bool {
        self.req.matches(version)
    }

    /// Parses `host_version` as SemVer and checks whether it satisfies this requirement.
    pub fn matches_str(&self, host_version: &str) -> Result<bool, TypeValidationError> {
        let parsed = semver::Version::parse(host_version).map_err(|e| {
            TypeValidationError::InvalidHostCompat {
                value: host_version.to_owned(),
                reason: format!("invalid host version: {e}"),
            }
        })?;
        Ok(self.req.matches(&parsed))
    }
}

impl Default for HostCompatReq {
    fn default() -> Self {
        Self::parse(DEFAULT_HOST_COMPAT).expect("DEFAULT_HOST_COMPAT is a valid VersionReq")
    }
}

impl fmt::Display for HostCompatReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl FromStr for HostCompatReq {
    type Err = TypeValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for HostCompatReq {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for HostCompatReq {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validated Rust target triple (e.g. `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`,
/// `wasm32-wasip2`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetTriple(String);

impl TargetTriple {
    /// Returns the exact Rust target triple of the current host binary (from `build.rs` `TARGET`).
    #[must_use]
    pub fn host() -> Self {
        Self(HOST_TARGET_TRIPLE.to_owned())
    }

    /// Parses and validates a Rust target triple.
    ///
    /// Accepts 2-part Wasm triples (`wasm32-wasip2`, `wasm32-wasip1`) and 3/4-part
    /// full triples (`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`,
    /// `wasm32-unknown-unknown`, etc.). Rejects empty segments, whitespace, path
    /// separators, and truncated 2-part native `"arch-os"` triples.
    pub fn parse(raw: &str) -> Result<Self, TypeValidationError> {
        if raw.is_empty() || raw.trim() != raw {
            return Err(TypeValidationError::InvalidTargetTriple {
                value: raw.to_owned(),
                reason: "must be non-empty without leading/trailing whitespace".to_owned(),
            });
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(TypeValidationError::InvalidTargetTriple {
                value: raw.to_owned(),
                reason: "contains invalid characters (expected ASCII alphanumeric, `-`, `_`, `.`)"
                    .to_owned(),
            });
        }
        let segments: Vec<&str> = raw.split('-').collect();
        if segments.iter().any(|s| s.is_empty()) {
            return Err(TypeValidationError::InvalidTargetTriple {
                value: raw.to_owned(),
                reason: "contains empty hyphen-separated segment".to_owned(),
            });
        }
        let is_wasm = matches!(segments[0], "wasm32" | "wasm64");
        let valid_len = if is_wasm {
            (2..=4).contains(&segments.len())
        } else {
            (3..=4).contains(&segments.len())
        };
        if !valid_len {
            return Err(TypeValidationError::InvalidTargetTriple {
                value: raw.to_owned(),
                reason: if is_wasm {
                    "wasm target triple must have 2 to 4 hyphen-separated segments".to_owned()
                } else {
                    "native target triple must have 3 or 4 hyphen-separated segments (not truncated `arch-os`)"
                        .to_owned()
                },
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the triple string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `true` if this triple targets WebAssembly (`wasm32-*` or `wasm64-*`).
    #[must_use]
    pub fn is_wasm(&self) -> bool {
        self.0.starts_with("wasm32-") || self.0.starts_with("wasm64-")
    }
}

impl fmt::Display for TargetTriple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TargetTriple {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for TargetTriple {
    type Err = TypeValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for TargetTriple {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for TargetTriple {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Validates a 16-lowercase-hex `abi_hash` string.
pub fn validate_abi_hash(value: &str) -> Result<(), TypeValidationError> {
    if value.len() != 16 || !value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(TypeValidationError::InvalidDigest {
            value: value.to_owned(),
            reason: "abi_hash must be 16 lowercase hex characters".to_owned(),
        });
    }
    Ok(())
}
