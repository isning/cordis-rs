//! Pure Level 0 catalog identity, phase, fingerprint, and error types.
//!
//! Loader's synchronous `PluginResolver` adapter (`PreparedTargetCatalog` /
//! `PreparedTargetCatalogBuilder`) lives in `cordis-loader::package_catalog`
//! so `cordis-package` remains a dependency-free Level 0 crate.

use std::error::Error;
use std::fmt;

use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::Sha256Digest;

/// Exact preparation or occurrence phase retained through Loader diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TargetPhase {
    /// Package bytes could not be acquired.
    Acquisition,
    /// Content identity verification failed.
    Integrity,
    /// Artifact or publisher trust policy rejected otherwise intact bytes.
    Trust,
    /// A package dependency graph was invalid or incomplete.
    PackageGraph,
    /// The executor or its exact binding ABI was unavailable.
    ExecutorAbi,
    /// Executor-specific compilation or image preparation failed.
    Compile,
    /// One occurrence configuration failed before lifecycle admission.
    OccurrenceConfig,
    /// One occurrence dependency overlay failed before lifecycle admission.
    OccurrenceInject,
    /// One occurrence could not be sealed as a prepared Plugin.
    OccurrencePrepare,
}

impl TargetPhase {
    /// Stable diagnostic spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acquisition => "acquisition",
            Self::Integrity => "integrity",
            Self::Trust => "trust",
            Self::PackageGraph => "package-graph",
            Self::ExecutorAbi => "executor-abi",
            Self::Compile => "compile",
            Self::OccurrenceConfig => "occurrence-config",
            Self::OccurrenceInject => "occurrence-inject",
            Self::OccurrencePrepare => "occurrence-prepare",
        }
    }
}

/// Terminal result of a failed package or occurrence preparation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetTerminalState {
    /// No Plugin Fiber was admitted for this target occurrence.
    Failed,
}

impl TargetTerminalState {
    /// Stable diagnostic spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failed => "failed",
        }
    }
}

/// Owned language-neutral failure retained by one catalog key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFailure {
    phase: TargetPhase,
    diagnostic: String,
}

impl TargetFailure {
    /// Create a failure with a non-empty stable diagnostic.
    pub fn new(
        phase: TargetPhase,
        diagnostic: impl Into<String>,
    ) -> Result<Self, CatalogBuildError> {
        let diagnostic = diagnostic.into();
        if diagnostic.is_empty() {
            return Err(CatalogBuildError::EmptyField("failure diagnostic"));
        }
        Ok(Self { phase, diagnostic })
    }

    /// Exact failure phase.
    pub fn phase(&self) -> TargetPhase {
        self.phase
    }

    /// Terminal state at this pre-lifecycle seam.
    pub fn terminal_state(&self) -> TargetTerminalState {
        TargetTerminalState::Failed
    }

    /// Stable owned diagnostic.
    pub fn diagnostic(&self) -> &str {
        &self.diagnostic
    }
}

/// Borrowed coordinates for constructing one [`PreparedTargetIdentity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedTargetSpec<'a> {
    /// Unique lookup key consumed by one Loader occurrence.
    pub resolve_key: &'a str,
    /// Ecosystem package name retained only as provenance.
    pub package_name: &'a str,
    /// Optional ecosystem display version retained only as provenance.
    pub package_version: Option<&'a str>,
    /// Exact acquired package content identity.
    pub artifact_sha256: Sha256Digest,
    /// Immutable package-relative entrypoint.
    pub entrypoint: &'a str,
    /// Exact unchanged module-graph identity when entry source was available.
    pub module_graph_sha256: Option<Sha256Digest>,
    /// Explicit executor selection; never inferred from package syntax.
    pub executor_id: &'a str,
    /// Exact executor binding ABI.
    pub executor_abi: &'a str,
    /// Exact Cordis semantic profile.
    pub semantic_profile: &'a str,
    /// Host environment profile, independent from Cordis semantics.
    pub environment_profile: &'a str,
}

/// Reproducible identity for one exact prepared target binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTargetIdentity {
    resolve_key: String,
    package_name: String,
    package_version: Option<String>,
    artifact_sha256: Sha256Digest,
    entrypoint: String,
    module_graph_sha256: Option<Sha256Digest>,
    executor_id: String,
    executor_abi: String,
    semantic_profile: String,
    environment_profile: String,
}

impl PreparedTargetIdentity {
    /// Validate and freeze the package, artifact, executor, and compatibility coordinates.
    pub fn new(spec: PreparedTargetSpec<'_>) -> Result<Self, CatalogBuildError> {
        for (field, value) in [
            ("resolve key", spec.resolve_key),
            ("package name", spec.package_name),
            ("entrypoint", spec.entrypoint),
            ("executor id", spec.executor_id),
            ("executor ABI", spec.executor_abi),
            ("semantic profile", spec.semantic_profile),
            ("environment profile", spec.environment_profile),
        ] {
            if value.is_empty() {
                return Err(CatalogBuildError::EmptyField(field));
            }
        }
        if spec.package_version == Some("") {
            return Err(CatalogBuildError::EmptyField("package version"));
        }
        Ok(Self {
            resolve_key: spec.resolve_key.to_owned(),
            package_name: spec.package_name.to_owned(),
            package_version: spec.package_version.map(str::to_owned),
            artifact_sha256: spec.artifact_sha256,
            entrypoint: spec.entrypoint.to_owned(),
            module_graph_sha256: spec.module_graph_sha256,
            executor_id: spec.executor_id.to_owned(),
            executor_abi: spec.executor_abi.to_owned(),
            semantic_profile: spec.semantic_profile.to_owned(),
            environment_profile: spec.environment_profile.to_owned(),
        })
    }

    /// Unique lookup key consumed by one Loader occurrence.
    pub fn resolve_key(&self) -> &str {
        &self.resolve_key
    }

    /// Ecosystem package name retained only as provenance.
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Ecosystem display version retained only as provenance.
    pub fn package_version(&self) -> Option<&str> {
        self.package_version.as_deref()
    }

    /// Exact acquired package content identity.
    pub fn artifact_sha256(&self) -> Sha256Digest {
        self.artifact_sha256
    }

    /// Immutable package-relative entrypoint.
    pub fn entrypoint(&self) -> &str {
        &self.entrypoint
    }

    /// Exact unchanged module-graph identity when source was available.
    ///
    /// Returns `None` when the target was created without entry source.
    pub fn module_graph_sha256(&self) -> Option<Sha256Digest> {
        self.module_graph_sha256
    }

    /// Explicit executor selection; never inferred from package syntax.
    pub fn executor_id(&self) -> &str {
        &self.executor_id
    }

    /// Exact executor binding ABI.
    pub fn executor_abi(&self) -> &str {
        &self.executor_abi
    }

    /// Exact Cordis semantic profile.
    pub fn semantic_profile(&self) -> &str {
        &self.semantic_profile
    }

    /// Host environment profile, independent from Cordis semantics.
    pub fn environment_profile(&self) -> &str {
        &self.environment_profile
    }
}

/// Failure while constructing an immutable catalog.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum CatalogBuildError {
    /// A required identity field or diagnostic was empty.
    #[error("catalog field `{0}` must not be empty")]
    EmptyField(&'static str),
    /// Two declarations attempted to own one exact resolve key.
    #[error("catalog resolve key `{0}` is declared more than once")]
    DuplicateResolveKey(String),
}

/// Stable digest of the complete ordered catalog receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CatalogFingerprint(Sha256Digest);

impl CatalogFingerprint {
    /// Wrap a computed catalog SHA-256 digest as a [`CatalogFingerprint`].
    pub const fn from_digest(digest: Sha256Digest) -> Self {
        Self(digest)
    }

    /// Underlying raw [`Sha256Digest`].
    pub const fn as_digest(self) -> Sha256Digest {
        self.0
    }

    /// Stack-allocated 64-byte lower-case hexadecimal receipt.
    pub const fn to_hex_bytes(self) -> [u8; 64] {
        self.0.to_hex_bytes()
    }

    /// Lower-case SHA-256 receipt.
    pub fn to_hex(self) -> String {
        self.0.to_hex()
    }

    /// Compute a collision-free deterministic receipt over an ordered sequence of
    /// `(identity, optional_failure)` target bindings using explicit `0u8`/`1u8`
    /// discriminant bytes and raw 32-byte SHA-256 digests.
    pub fn compute<'a>(
        entries: impl IntoIterator<Item = (&'a PreparedTargetIdentity, Option<&'a TargetFailure>)>,
    ) -> Self {
        let mut digest = Sha256::new();
        hash_catalog_field(&mut digest, b"cordis-prepared-target-catalog-v2");
        for (identity, failure) in entries {
            hash_catalog_field(&mut digest, identity.resolve_key().as_bytes());
            hash_catalog_field(&mut digest, identity.package_name().as_bytes());
            match identity.package_version() {
                None => digest.update([0u8]),
                Some(version) => {
                    digest.update([1u8]);
                    hash_catalog_field(&mut digest, version.as_bytes());
                }
            }
            digest.update(identity.artifact_sha256().as_bytes());
            hash_catalog_field(&mut digest, identity.entrypoint().as_bytes());
            match identity.module_graph_sha256() {
                None => digest.update([0u8]),
                Some(graph) => {
                    digest.update([1u8]);
                    digest.update(graph.as_bytes());
                }
            }
            hash_catalog_field(&mut digest, identity.executor_id().as_bytes());
            hash_catalog_field(&mut digest, identity.executor_abi().as_bytes());
            hash_catalog_field(&mut digest, identity.semantic_profile().as_bytes());
            hash_catalog_field(&mut digest, identity.environment_profile().as_bytes());
            match failure {
                None => digest.update([0u8]),
                Some(failure) => {
                    digest.update([1u8]);
                    hash_catalog_field(&mut digest, failure.phase().as_str().as_bytes());
                    hash_catalog_field(&mut digest, failure.diagnostic().as_bytes());
                }
            }
        }
        Self(Sha256Digest::from_bytes(digest.finalize().into()))
    }
}

fn hash_catalog_field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value);
}

/// Catalog error returned at Loader's existing resolver seam.
#[derive(Debug, Clone)]
pub struct CatalogResolveError {
    resolve_key: String,
    failure: TargetFailure,
}

impl CatalogResolveError {
    /// Construct a catalog resolution error for a given lookup key and target failure.
    pub fn new(resolve_key: impl Into<String>, failure: TargetFailure) -> Self {
        Self {
            resolve_key: resolve_key.into(),
            failure,
        }
    }

    /// Exact catalog key whose target failed.
    pub fn resolve_key(&self) -> &str {
        &self.resolve_key
    }

    /// Preserved preparation phase.
    pub fn phase(&self) -> TargetPhase {
        self.failure.phase()
    }

    /// Preserved pre-lifecycle terminal state.
    pub fn terminal_state(&self) -> TargetTerminalState {
        self.failure.terminal_state()
    }

    /// Stable target diagnostic.
    pub fn diagnostic(&self) -> &str {
        self.failure.diagnostic()
    }
}

impl fmt::Display for CatalogResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "target `{}` phase={} terminal={}: {}",
            self.resolve_key,
            self.phase().as_str(),
            self.terminal_state().as_str(),
            self.diagnostic(),
        )
    }
}

impl Error for CatalogResolveError {}
