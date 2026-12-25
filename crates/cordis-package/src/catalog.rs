//! Pure Level 0 catalog identity, phase, fingerprint, and error types.
//!
//! Loader's synchronous `PluginResolver` adapter (`PreparedTargetCatalog` /
//! `PreparedTargetCatalogBuilder`) lives in `cordis-loader::package_catalog`
//! so `cordis-package` remains a dependency-free Level 0 crate.

use std::error::Error;
use std::fmt;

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
    /// Freeze the package, artifact, executor and compatibility coordinates.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        resolve_key: impl Into<String>,
        package_name: impl Into<String>,
        package_version: Option<&str>,
        artifact_sha256: Sha256Digest,
        entrypoint: impl Into<String>,
        module_graph_sha256: Sha256Digest,
        executor_id: impl Into<String>,
        executor_abi: impl Into<String>,
        semantic_profile: impl Into<String>,
        environment_profile: impl Into<String>,
    ) -> Result<Self, CatalogBuildError> {
        Self::build_inner(
            resolve_key,
            package_name,
            package_version,
            artifact_sha256,
            entrypoint,
            Some(module_graph_sha256),
            executor_id,
            executor_abi,
            semantic_profile,
            environment_profile,
        )
    }

    /// Retain the declared coordinates when the entry source was unavailable.
    #[allow(clippy::too_many_arguments)]
    pub fn without_entry_source(
        resolve_key: impl Into<String>,
        package_name: impl Into<String>,
        package_version: Option<&str>,
        artifact_sha256: Sha256Digest,
        entrypoint: impl Into<String>,
        executor_id: impl Into<String>,
        executor_abi: impl Into<String>,
        semantic_profile: impl Into<String>,
        environment_profile: impl Into<String>,
    ) -> Result<Self, CatalogBuildError> {
        Self::build_inner(
            resolve_key,
            package_name,
            package_version,
            artifact_sha256,
            entrypoint,
            None,
            executor_id,
            executor_abi,
            semantic_profile,
            environment_profile,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_inner(
        resolve_key: impl Into<String>,
        package_name: impl Into<String>,
        package_version: Option<&str>,
        artifact_sha256: Sha256Digest,
        entrypoint: impl Into<String>,
        module_graph_sha256: Option<Sha256Digest>,
        executor_id: impl Into<String>,
        executor_abi: impl Into<String>,
        semantic_profile: impl Into<String>,
        environment_profile: impl Into<String>,
    ) -> Result<Self, CatalogBuildError> {
        let identity = Self {
            resolve_key: resolve_key.into(),
            package_name: package_name.into(),
            package_version: package_version.map(str::to_owned),
            artifact_sha256,
            entrypoint: entrypoint.into(),
            module_graph_sha256,
            executor_id: executor_id.into(),
            executor_abi: executor_abi.into(),
            semantic_profile: semantic_profile.into(),
            environment_profile: environment_profile.into(),
        };
        for (field, value) in [
            ("resolve key", identity.resolve_key.as_str()),
            ("package name", identity.package_name.as_str()),
            ("entrypoint", identity.entrypoint.as_str()),
            ("executor id", identity.executor_id.as_str()),
            ("executor ABI", identity.executor_abi.as_str()),
            ("semantic profile", identity.semantic_profile.as_str()),
            ("environment profile", identity.environment_profile.as_str()),
        ] {
            if value.is_empty() {
                return Err(CatalogBuildError::EmptyField(field));
            }
        }
        if identity.package_version.as_deref() == Some("") {
            return Err(CatalogBuildError::EmptyField("package version"));
        }
        Ok(identity)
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
    pub fn from_digest(digest: Sha256Digest) -> Self {
        Self(digest)
    }

    /// Lower-case SHA-256 receipt.
    pub fn to_hex(self) -> String {
        self.0.to_hex()
    }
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
