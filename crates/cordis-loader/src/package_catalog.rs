//! Immutable prepared-target catalog and synchronous Loader resolver adapter.
//!
//! Extracted from `cordis-package` so `cordis-package` remains a pure Level 0
//! crate with zero `cordis-core` or `cordis-loader` dependencies.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use cordis_core::PreparedPlugin;
pub use cordis_package::{
    CatalogBuildError, CatalogFingerprint, CatalogResolveError, PreparedTargetIdentity,
    Sha256Digest, TargetFailure, TargetPhase, TargetTerminalState,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::plan::InjectEntry;
use crate::resolver::{PluginRequest, PluginResolver};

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
        result
            .map(Some)
            .map_err(|failure| CatalogResolveError::new(binding.identity.resolve_key(), failure))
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
        let mut hex_buf = [0u8; 64];
        field(
            &mut digest,
            identity
                .artifact_sha256()
                .encode_hex_stack(&mut hex_buf)
                .as_bytes(),
        );
        match identity.module_graph_sha256() {
            Some(graph) => field(&mut digest, graph.encode_hex_stack(&mut hex_buf).as_bytes()),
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
    CatalogFingerprint::from_digest(Sha256Digest::from_raw(digest.finalize().into()))
}

fn field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value);
}
