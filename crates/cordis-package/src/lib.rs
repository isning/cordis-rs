//! Existing JavaScript package metadata preparation for Cordis executors.
//!
//! This leaf crate reads ordinary `package.json` bytes and freezes the package
//! identity, entry declarations, dependency declarations, ordered `exports`
//! targets, and caller-selected application metadata. It can then prepare the
//! exact package-internal ESM graph and pure target-identity metadata. Loader's
//! synchronous resolver adapter lives in `cordis-loader::package_catalog` so
//! this crate remains a pure Level 0 package parser with zero runtime or loader
//! dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

mod catalog;
mod graph;

pub use catalog::{
    CatalogBuildError, CatalogFingerprint, CatalogResolveError, PreparedTargetIdentity,
    TargetFailure, TargetPhase, TargetTerminalState,
};

pub use graph::{
    ModuleEdge, ModuleEdgeKind, ModuleGraphBuilder, ModuleGraphError, ModuleGraphPhase,
    ModuleGraphTerminalState, ModuleId, ModuleTarget, PreparedModule, PreparedModuleGraph,
};

/// A validated SHA-256 content identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Construct a [`Sha256Digest`] from a raw 32-byte SHA-256 digest.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Hash the exact bytes supplied by the package source.
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    /// Return the lower-case hexadecimal representation.
    pub fn to_hex(self) -> String {
        let mut output = String::with_capacity(64);
        for byte in self.0 {
            use fmt::Write as _;
            write!(output, "{byte:02x}").expect("writing into a String cannot fail");
        }
        output
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Sha256Digest").field(&self.to_hex()).finish()
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Sha256Digest {
    type Err = PackageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(PackageError::InvalidContentIdentity);
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            let offset = index * 2;
            let chunk = &value.as_bytes()[offset..offset + 2];
            let text = std::str::from_utf8(chunk).expect("ASCII hex is valid UTF-8");
            *byte =
                u8::from_str_radix(text, 16).map_err(|_| PackageError::InvalidContentIdentity)?;
        }
        Ok(Self(bytes))
    }
}

/// Exact source identities for one prepared package declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageIdentity {
    manifest_sha256: Sha256Digest,
    content_sha256: Option<Sha256Digest>,
}

impl PackageIdentity {
    /// SHA-256 of the exact `package.json` bytes.
    pub fn manifest_sha256(&self) -> Sha256Digest {
        self.manifest_sha256
    }

    /// Optional SHA-256 supplied by the package acquisition layer for all
    /// package content.
    pub fn content_sha256(&self) -> Option<Sha256Digest> {
        self.content_sha256
    }
}

/// JavaScript module interpretation selected by the package `type` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PackageKind {
    /// No `type` field was declared.
    Unspecified,
    /// ECMAScript module interpretation.
    Module,
    /// CommonJS interpretation.
    CommonJs,
}

/// One validated package-relative path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackagePath(String);

impl PackagePath {
    /// Return the normalized `./`-prefixed package-relative path.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn export(value: &str, field: &str) -> Result<Self, PackageError> {
        if !value.starts_with("./") {
            return Err(PackageError::InvalidPackagePath {
                field: field.to_owned(),
                value: value.to_owned(),
            });
        }
        Self::normalized(value.to_owned(), field)
    }

    fn legacy(value: &str, field: &str) -> Result<Self, PackageError> {
        let normalized = if value.starts_with("./") {
            value.to_owned()
        } else {
            format!("./{value}")
        };
        Self::normalized(normalized, field)
    }

    fn normalized(value: String, field: &str) -> Result<Self, PackageError> {
        let lowered = value.to_ascii_lowercase();
        let invalid_encoded = ["%2e", "%2f", "%5c"]
            .iter()
            .any(|needle| lowered.contains(needle));
        let path = value.strip_prefix("./").unwrap_or(&value);
        let invalid_segment = path.is_empty()
            || path.split('/').any(|segment| {
                segment.is_empty() || segment == "." || segment == ".." || segment == "node_modules"
            });
        let windows_drive = path.as_bytes().get(1) == Some(&b':');
        if value.contains(['\\', '\0'])
            || value.starts_with('/')
            || invalid_encoded
            || invalid_segment
            || windows_drive
        {
            return Err(PackageError::InvalidPackagePath {
                field: field.to_owned(),
                value,
            });
        }
        Ok(Self(value))
    }
}

impl fmt::Display for PackagePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One package export subpath such as `.` or `./client`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackageSubpath(String);

impl PackageSubpath {
    /// Return the original normalized subpath.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(value: &str) -> Result<Self, PackageError> {
        if value == "." {
            return Ok(Self(value.to_owned()));
        }
        PackagePath::export(value, "exports subpath")?;
        Ok(Self(value.to_owned()))
    }
}

/// One ordered condition branch in an export target.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportCondition {
    name: String,
    target: ExportTarget,
}

impl ExportCondition {
    /// Condition name exactly as declared.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Target selected when this condition is chosen by a later resolver.
    pub fn target(&self) -> &ExportTarget {
        &self.target
    }
}

/// A normalized package export target without condition selection.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ExportTarget {
    /// A validated package-relative module path.
    Path(PackagePath),
    /// Ordered runtime conditions.
    Conditions(Vec<ExportCondition>),
    /// Ordered fallback targets.
    Alternatives(Vec<ExportTarget>),
    /// Explicitly blocked export represented by JSON `null`.
    Blocked,
}

/// Ordered package subpath exports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PackageExports {
    entries: Option<Vec<(PackageSubpath, ExportTarget)>>,
}

impl PackageExports {
    /// Whether the manifest declares an `exports` field.
    ///
    /// An explicitly empty object is declared and closes legacy entry fallback,
    /// while an absent field permits a later resolver to inspect `module` and
    /// `main`.
    pub fn is_declared(&self) -> bool {
        self.entries.is_some()
    }

    /// Iterate in package declaration order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&PackageSubpath, &ExportTarget)> {
        self.entries
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|(subpath, target)| (subpath, target))
    }

    /// Return the root `.` target, when declared.
    pub fn root(&self) -> Option<&ExportTarget> {
        self.get(".")
    }

    /// Return the exact declared target for one subpath.
    pub fn get(&self, requested: &str) -> Option<&ExportTarget> {
        self.entries
            .as_deref()?
            .iter()
            .find_map(|(subpath, target)| (subpath.as_str() == requested).then_some(target))
    }
}

/// One package dependency declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageDependency {
    requirement: String,
    optional: bool,
}

impl PackageDependency {
    /// Original version or workspace requirement.
    pub fn requirement(&self) -> &str {
        &self.requirement
    }

    /// Whether peer metadata marks this dependency optional.
    pub fn optional(&self) -> bool {
        self.optional
    }
}

/// Prepared source information for an existing JavaScript package.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedPackage {
    identity: PackageIdentity,
    name: String,
    version: Option<String>,
    kind: PackageKind,
    exports: PackageExports,
    module: Option<PackagePath>,
    main: Option<PackagePath>,
    dependencies: BTreeMap<String, PackageDependency>,
    peer_dependencies: BTreeMap<String, PackageDependency>,
    extensions: BTreeMap<String, Value>,
}

impl PreparedPackage {
    /// Exact package and source identity.
    pub fn identity(&self) -> &PackageIdentity {
        &self.identity
    }

    /// Package name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Optional package version.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Declared module interpretation.
    pub fn kind(&self) -> PackageKind {
        self.kind
    }

    /// Ordered `exports` declarations.
    pub fn exports(&self) -> &PackageExports {
        &self.exports
    }

    /// Non-standard ESM `module` entry candidate, when declared.
    pub fn module_entry(&self) -> Option<&PackagePath> {
        self.module.as_ref()
    }

    /// Legacy `main` entry candidate, when declared.
    pub fn main_entry(&self) -> Option<&PackagePath> {
        self.main.as_ref()
    }

    /// Runtime dependencies keyed by package name.
    pub fn dependencies(&self) -> &BTreeMap<String, PackageDependency> {
        &self.dependencies
    }

    /// Peer dependencies keyed by package name.
    pub fn peer_dependencies(&self) -> &BTreeMap<String, PackageDependency> {
        &self.peer_dependencies
    }

    /// Caller-selected existing package metadata such as `cordis` or `dsh`.
    pub fn extension(&self, name: &str) -> Option<&Value> {
        self.extensions.get(name)
    }
}

/// Input source for [`PackageReader::read`].
#[derive(Debug, Clone, Copy)]
pub struct PackageSource<'a> {
    input: PackageInput<'a>,
    content_sha256: Option<Sha256Digest>,
}

#[derive(Debug, Clone, Copy)]
enum PackageInput<'a> {
    Bytes(&'a [u8]),
    Path(&'a Path),
}

impl<'a> PackageSource<'a> {
    /// Read a manifest directly from raw bytes.
    pub fn bytes(bytes: &'a [u8]) -> Self {
        Self {
            input: PackageInput::Bytes(bytes),
            content_sha256: None,
        }
    }

    /// Read a `package.json` manifest from a filesystem path.
    pub fn path(path: &'a Path) -> Self {
        Self {
            input: PackageInput::Path(path),
            content_sha256: None,
        }
    }

    /// Attach an optional package-content SHA-256 identity from acquisition.
    pub fn with_content_identity(mut self, content_sha256: Option<Sha256Digest>) -> Self {
        self.content_sha256 = content_sha256;
        self
    }
}

/// Configurable reader for existing JavaScript package manifests.
#[derive(Debug, Clone, Default)]
pub struct PackageReader {
    extension_keys: BTreeSet<String>,
}

impl PackageReader {
    /// Create a reader that captures no application-specific extensions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Preserve one existing top-level package declaration without interpreting
    /// it in this crate.
    pub fn capture_extension(mut self, name: impl Into<String>) -> Self {
        self.extension_keys.insert(name.into());
        self
    }

    /// Read and validate a manifest from raw bytes or a filesystem path.
    pub fn read(&self, source: PackageSource<'_>) -> Result<PreparedPackage, PackageError> {
        let owned;
        let bytes: &[u8] = match source.input {
            PackageInput::Bytes(bytes) => bytes,
            PackageInput::Path(path) => {
                owned = fs::read(path).map_err(|source| PackageError::ReadManifest {
                    path: path.to_owned(),
                    source,
                })?;
                &owned
            }
        };
        let content_sha256 = source.content_sha256;
        let source: Value = serde_json::from_slice(bytes).map_err(PackageError::Json)?;
        let object = source.as_object().ok_or(PackageError::ManifestNotObject)?;
        let name = required_string(object, "name")?.to_owned();
        let version = optional_string(object, "version")?.map(str::to_owned);
        let kind = match optional_string(object, "type")? {
            None => PackageKind::Unspecified,
            Some("module") => PackageKind::Module,
            Some("commonjs") => PackageKind::CommonJs,
            Some(value) => return Err(PackageError::InvalidPackageType(value.to_owned())),
        };
        let exports = parse_exports(object.get("exports"))?;
        let module = optional_path(object, "module")?;
        let main = optional_path(object, "main")?;
        let dependencies = dependency_map(object.get("dependencies"), None, "dependencies")?;
        let peer_meta = peer_optional(object.get("peerDependenciesMeta"))?;
        let peer_dependencies = dependency_map(
            object.get("peerDependencies"),
            Some(&peer_meta),
            "peerDependencies",
        )?;
        let extensions = self
            .extension_keys
            .iter()
            .filter_map(|key| object.get(key).cloned().map(|value| (key.clone(), value)))
            .collect();
        Ok(PreparedPackage {
            identity: PackageIdentity {
                manifest_sha256: Sha256Digest::of(bytes),
                content_sha256,
            },
            name,
            version,
            kind,
            exports,
            module,
            main,
            dependencies,
            peer_dependencies,
            extensions,
        })
    }
}

/// Failure while validating and freezing package metadata.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PackageError {
    /// The requested package manifest could not be read.
    #[error("cannot read package manifest `{}`: {source}", path.display())]
    ReadManifest {
        /// Requested manifest path.
        path: PathBuf,
        /// Filesystem failure.
        #[source]
        source: std::io::Error,
    },
    /// The source is not valid JSON.
    #[error("package manifest is invalid JSON: {0}")]
    Json(serde_json::Error),
    /// The package manifest root is not an object.
    #[error("package manifest must be a JSON object")]
    ManifestNotObject,
    /// A required string field is absent.
    #[error("package manifest requires string field `{0}`")]
    MissingString(&'static str),
    /// A present field has the wrong shape.
    #[error("package field `{field}` has an invalid shape")]
    InvalidField {
        /// Field name.
        field: &'static str,
    },
    /// The package `type` field is unsupported.
    #[error("package type must be `module` or `commonjs`, found `{0}`")]
    InvalidPackageType(String),
    /// A dependency requirement is absent or not a string.
    #[error("dependency `{name}` in `{field}` must have a non-empty string requirement")]
    InvalidDependency {
        /// Dependency map field.
        field: &'static str,
        /// Dependency package name.
        name: String,
    },
    /// A package-relative path is unsafe or malformed.
    #[error("package path `{value}` in `{field}` is unsafe or malformed")]
    InvalidPackagePath {
        /// Source field or export location.
        field: String,
        /// Rejected path.
        value: String,
    },
    /// `exports` mixes subpath and condition keys at one object level.
    #[error("package exports cannot mix subpath keys and condition keys")]
    MixedExportKeys,
    /// An export target has an unsupported JSON shape.
    #[error("export target at `{0}` must be a string, object, array, or null")]
    InvalidExportTarget(String),
    /// A caller-supplied package content identity is not valid SHA-256 hex.
    #[error("package content identity must be 64 hexadecimal characters")]
    InvalidContentIdentity,
}

fn required_string<'a>(
    object: &'a Map<String, Value>,
    field: &'static str,
) -> Result<&'a str, PackageError> {
    match object.get(field) {
        None => Err(PackageError::MissingString(field)),
        Some(Value::String(value)) if !value.is_empty() => Ok(value),
        Some(_) => Err(PackageError::InvalidField { field }),
    }
}

fn optional_string<'a>(
    object: &'a Map<String, Value>,
    field: &'static str,
) -> Result<Option<&'a str>, PackageError> {
    match object.get(field) {
        None => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value)),
        Some(_) => Err(PackageError::InvalidField { field }),
    }
}

fn optional_path(
    object: &Map<String, Value>,
    field: &'static str,
) -> Result<Option<PackagePath>, PackageError> {
    optional_string(object, field)?
        .map(|value| PackagePath::legacy(value, field))
        .transpose()
}

fn dependency_map(
    source: Option<&Value>,
    optional: Option<&BTreeMap<String, bool>>,
    field: &'static str,
) -> Result<BTreeMap<String, PackageDependency>, PackageError> {
    let Some(source) = source else {
        return Ok(BTreeMap::new());
    };
    let object = source
        .as_object()
        .ok_or(PackageError::InvalidField { field })?;
    object
        .iter()
        .map(|(name, value)| {
            let requirement = value
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| PackageError::InvalidDependency {
                    field,
                    name: name.clone(),
                })?;
            Ok((
                name.clone(),
                PackageDependency {
                    requirement: requirement.to_owned(),
                    optional: optional
                        .and_then(|map| map.get(name))
                        .copied()
                        .unwrap_or(false),
                },
            ))
        })
        .collect()
}

fn peer_optional(source: Option<&Value>) -> Result<BTreeMap<String, bool>, PackageError> {
    let Some(source) = source else {
        return Ok(BTreeMap::new());
    };
    let object = source.as_object().ok_or(PackageError::InvalidField {
        field: "peerDependenciesMeta",
    })?;
    let mut result = BTreeMap::new();
    for (name, metadata) in object {
        let metadata = metadata.as_object().ok_or(PackageError::InvalidField {
            field: "peerDependenciesMeta",
        })?;
        let optional = match metadata.get("optional") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(PackageError::InvalidField {
                    field: "peerDependenciesMeta",
                });
            }
        };
        result.insert(name.clone(), optional);
    }
    Ok(result)
}

fn parse_exports(source: Option<&Value>) -> Result<PackageExports, PackageError> {
    let Some(source) = source else {
        return Ok(PackageExports::default());
    };
    match source {
        Value::Object(object) if object.is_empty() => Ok(PackageExports {
            entries: Some(Vec::new()),
        }),
        Value::Object(object) if object.keys().any(|key| key.starts_with('.')) => {
            if object.keys().any(|key| !key.starts_with('.')) {
                return Err(PackageError::MixedExportKeys);
            }
            let mut exports = Vec::with_capacity(object.len());
            for (subpath, target) in object {
                let subpath = PackageSubpath::parse(subpath)?;
                let target = parse_target(target, subpath.as_str())?;
                exports.push((subpath, target));
            }
            Ok(PackageExports {
                entries: Some(exports),
            })
        }
        _ => Ok(PackageExports {
            entries: Some(vec![(
                PackageSubpath(".".to_owned()),
                parse_target(source, ".")?,
            )]),
        }),
    }
}

fn parse_target(source: &Value, location: &str) -> Result<ExportTarget, PackageError> {
    match source {
        Value::String(value) => Ok(ExportTarget::Path(PackagePath::export(value, location)?)),
        Value::Null => Ok(ExportTarget::Blocked),
        Value::Array(values) => values
            .iter()
            .map(|value| parse_target(value, location))
            .collect::<Result<Vec<_>, _>>()
            .map(ExportTarget::Alternatives),
        Value::Object(object) => {
            if object.keys().any(|key| key.starts_with('.')) {
                return Err(PackageError::MixedExportKeys);
            }
            object
                .iter()
                .map(|(name, value)| {
                    Ok(ExportCondition {
                        name: name.clone(),
                        target: parse_target(value, location)?,
                    })
                })
                .collect::<Result<Vec<_>, PackageError>>()
                .map(ExportTarget::Conditions)
        }
        _ => Err(PackageError::InvalidExportTarget(location.to_owned())),
    }
}
