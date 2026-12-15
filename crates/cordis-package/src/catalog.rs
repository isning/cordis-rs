//! Immutable prepared-target catalog and synchronous Loader resolver adapter.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use cordis_core::PreparedPlugin;
use cordis_loader::plan::InjectEntry;
use cordis_loader::resolver::{PluginRequest, PluginResolver};
use serde_json::Value;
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

/// Target-specific synchronous occurrence preparation.
pub trait TargetOccurrencePreparer: Send + Sync + 'static {
    /// Adapt config and inject input into one sealed Plugin without I/O.
    fn prepare(&self, request: PluginRequest<'_>) -> Result<PreparedPlugin, TargetFailure>;
}

impl<F> TargetOccurrencePreparer for F
where
    F: for<'a> Fn(PluginRequest<'a>) -> Result<PreparedPlugin, TargetFailure>
        + Send
        + Sync
        + 'static,
{
    fn prepare(&self, request: PluginRequest<'_>) -> Result<PreparedPlugin, TargetFailure> {
        self(request)
    }
}

enum BindingState {
    Ready(Arc<dyn TargetOccurrencePreparer>),
    Failed(TargetFailure),
}

/// Immutable provenance and preparation state for one catalog key.
pub struct PreparedTargetBinding {
    identity: PreparedTargetIdentity,
    state: BindingState,
}

impl fmt::Debug for PreparedTargetBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedTargetBinding")
            .field("identity", &self.identity)
            .field("failure", &self.failure())
            .finish_non_exhaustive()
    }
}

impl PreparedTargetBinding {
    /// Exact target coordinates associated with this lookup key.
    pub fn identity(&self) -> &PreparedTargetIdentity {
        &self.identity
    }

    /// Package/executor preparation failure, or `None` for a ready target.
    pub fn failure(&self) -> Option<&TargetFailure> {
        match &self.state {
            BindingState::Ready(_) => None,
            BindingState::Failed(failure) => Some(failure),
        }
    }
}

/// Stable digest of the complete ordered catalog receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CatalogFingerprint(Sha256Digest);

impl CatalogFingerprint {
    /// Lower-case SHA-256 receipt.
    pub fn to_hex(self) -> String {
        self.0.to_hex()
    }
}

/// Builder that rejects duplicate exact lookup keys before publication.
#[derive(Default)]
pub struct PreparedTargetCatalogBuilder {
    bindings: Vec<PreparedTargetBinding>,
    index: BTreeMap<String, usize>,
}

impl PreparedTargetCatalogBuilder {
    /// Start an empty ordered catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one prepared target and its no-I/O occurrence adapter.
    pub fn add_ready<P>(
        &mut self,
        identity: PreparedTargetIdentity,
        preparer: P,
    ) -> Result<(), CatalogBuildError>
    where
        P: TargetOccurrencePreparer,
    {
        self.add(identity, BindingState::Ready(Arc::new(preparer)))
    }

    /// Retain one failed preparation under the same key used by Loader.
    pub fn add_failed(
        &mut self,
        identity: PreparedTargetIdentity,
        failure: TargetFailure,
    ) -> Result<(), CatalogBuildError> {
        self.add(identity, BindingState::Failed(failure))
    }

    fn add(
        &mut self,
        identity: PreparedTargetIdentity,
        state: BindingState,
    ) -> Result<(), CatalogBuildError> {
        if self.index.contains_key(identity.resolve_key()) {
            return Err(CatalogBuildError::DuplicateResolveKey(
                identity.resolve_key().to_owned(),
            ));
        }
        let index = self.bindings.len();
        self.index.insert(identity.resolve_key().to_owned(), index);
        self.bindings
            .push(PreparedTargetBinding { identity, state });
        Ok(())
    }

    /// Freeze the catalog and compute its reproducibility receipt.
    pub fn finish(self) -> PreparedTargetCatalog {
        let fingerprint = fingerprint(&self.bindings);
        PreparedTargetCatalog {
            bindings: Arc::from(self.bindings),
            index: Arc::new(self.index),
            fingerprint,
        }
    }
}

/// Immutable exact-key catalog and ordinary synchronous Loader resolver.
#[derive(Clone)]
pub struct PreparedTargetCatalog {
    bindings: Arc<[PreparedTargetBinding]>,
    index: Arc<BTreeMap<String, usize>>,
    fingerprint: CatalogFingerprint,
}

impl fmt::Debug for PreparedTargetCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedTargetCatalog")
            .field("bindings", &self.bindings)
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

impl PreparedTargetCatalog {
    /// Complete catalog receipt independent from mutable locators or mtimes.
    pub fn fingerprint(&self) -> CatalogFingerprint {
        self.fingerprint
    }

    /// Look up provenance by the same exact key consumed by Loader.
    pub fn binding(&self, resolve_key: &str) -> Option<&PreparedTargetBinding> {
        self.index
            .get(resolve_key)
            .map(|index| &self.bindings[*index])
    }

    /// Ordered bindings in declaration order.
    pub fn bindings(&self) -> &[PreparedTargetBinding] {
        &self.bindings
    }

    /// Prepare one declarative occurrence through the exact catalog resolver.
    ///
    /// The returned value or failure is execution evidence. It never changes
    /// the immutable package-level readiness of the catalog binding.
    pub fn prepare_occurrence(
        &self,
        resolve_key: &str,
        config: &Value,
        inject: &[InjectEntry],
    ) -> Result<Option<PreparedPlugin>, CatalogResolveError> {
        self.resolve(PluginRequest::new(resolve_key, config, inject))
    }

    /// Prepare an inventory occurrence, defaulting omitted config to JSON `null`.
    pub fn prepare_optional_occurrence(
        &self,
        resolve_key: &str,
        config: Option<&Value>,
        inject: &[InjectEntry],
    ) -> Result<Option<PreparedPlugin>, CatalogResolveError> {
        self.prepare_occurrence(resolve_key, config.unwrap_or(&Value::Null), inject)
    }
}

/// Catalog error returned at Loader's existing resolver seam.
#[derive(Debug, Clone)]
pub struct CatalogResolveError {
    resolve_key: String,
    failure: TargetFailure,
}

impl CatalogResolveError {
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

impl PluginResolver for PreparedTargetCatalog {
    type Error = CatalogResolveError;

    fn resolve(&self, request: PluginRequest<'_>) -> Result<Option<PreparedPlugin>, Self::Error> {
        let Some(binding) = self.binding(request.resolve_key()) else {
            return Ok(None);
        };
        let result = match &binding.state {
            BindingState::Ready(preparer) => preparer.prepare(request),
            BindingState::Failed(failure) => Err(failure.clone()),
        };
        result.map(Some).map_err(|failure| CatalogResolveError {
            resolve_key: binding.identity.resolve_key().to_owned(),
            failure,
        })
    }
}

fn fingerprint(bindings: &[PreparedTargetBinding]) -> CatalogFingerprint {
    let mut digest = Sha256::new();
    field(&mut digest, b"cordis-prepared-target-catalog-v1");
    for binding in bindings {
        let identity = &binding.identity;
        for value in [
            identity.resolve_key(),
            identity.package_name(),
            identity.package_version().unwrap_or(""),
            identity.entrypoint(),
            identity.executor_id(),
            identity.executor_abi(),
            identity.semantic_profile(),
            identity.environment_profile(),
        ] {
            field(&mut digest, value.as_bytes());
        }
        field(&mut digest, identity.artifact_sha256().to_hex().as_bytes());
        match identity.module_graph_sha256 {
            Some(graph) => field(&mut digest, graph.to_hex().as_bytes()),
            None => field(&mut digest, b"entry-source-unavailable"),
        }
        match &binding.state {
            BindingState::Ready(_) => field(&mut digest, b"ready"),
            BindingState::Failed(failure) => {
                field(&mut digest, b"failed");
                field(&mut digest, failure.phase().as_str().as_bytes());
                field(&mut digest, failure.diagnostic().as_bytes());
            }
        }
    }
    CatalogFingerprint(Sha256Digest(digest.finalize().into()))
}

fn field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value);
}
