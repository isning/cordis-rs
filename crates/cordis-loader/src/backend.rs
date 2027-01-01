//! Zero-VM asynchronous [`RuntimeBackend`] contract for polyglot plugin loading.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use cordis_bundle::{FileStamp, WasmBundleExtension, runtime_store::RuntimeDeps};
use cordis_core::PreparedPlugin;
use cordis_foreign::{NativeAbiTable, StagedFileLease};
use cordis_permissions::PluginAuthority;
use thiserror::Error;

use crate::plan::InjectEntry;

/// Boxed `Send` future returned by asynchronous [`RuntimeBackend`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Isolation tier advertised by a [`RuntimeBackend`].
///
/// Ordered from strongest isolation (`WasmSandboxed`) to weakest (`UnsandboxedNative`)
/// so hot-reload non-escalation checks enforce `old_caps.sandboxing >= new_caps.sandboxing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SandboxLevel {
    /// WebAssembly linear-memory sandbox with capability-gated imports.
    WasmSandboxed = 0,
    /// Isolated JavaScript runtime domain (no direct host memory access).
    JsIsolated = 1,
    /// In-process native shared library with no memory isolation.
    UnsandboxedNative = 2,
}

/// Static capability descriptor advertised by a [`RuntimeBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendCapabilities {
    /// Isolation tier provided by this backend.
    pub sandboxing: SandboxLevel,
    /// Whether this backend requires a [`StagedFileLease`] holding the artifact bytes on disk.
    pub requires_staged_lease: bool,
}

/// Lightweight, VM-free metadata used to probe whether a [`RuntimeBackend`] handles an artifact.
#[derive(Clone, Copy, Debug)]
pub struct ArtifactProbe<'a> {
    /// Human-readable path for diagnostics and fallback inspection.
    pub display_path: Option<&'a Path>,
    /// Lowercase file extension without leading dot, if present.
    pub extension: Option<&'a str>,
    /// Optional explicit `(target, abi)` pair from a `cordis.bundle.json` entry.
    pub target_abi: Option<(&'a str, &'a str)>,
    /// Leading magic/header bytes read from the artifact.
    pub header_bytes: &'a [u8],
}

/// Borrowed load request handed to [`RuntimeBackend::prepare`].
pub struct BackendLoadRequest<'a> {
    /// Stable logical Loader resolve key.
    pub logical_key: &'a str,
    /// Optional canonical plugin identifier (`org.example.demo`).
    pub plugin_id: Option<&'a str>,
    /// Logical display path of the artifact on disk, when available.
    pub display_path: Option<&'a Path>,
    /// Optional RAII staged-file lease holding verified bytes on disk.
    pub staged_lease: Option<Arc<StagedFileLease>>,
    /// Optional `O_NOFOLLOW` descriptor file stamp for L1 compilation caches.
    pub file_stamp: Option<FileStamp>,
    /// Optional immutable bytes read or staged for this artifact.
    pub verified_bytes: Option<&'a [u8]>,
    /// Optional explicit `(target, abi)` pair from a `cordis.bundle.json` entry.
    pub target_abi: Option<(&'a str, &'a str)>,
    /// Optional parsed `wasm` bundle extension (resource quotas, hibernation).
    pub wasm_extension: Option<&'a WasmBundleExtension>,
    /// Validated JSON configuration object for the plugin.
    pub config: serde_json::Value,
    /// Declarative service injection dependencies from the load plan.
    pub inject: &'a [InjectEntry],
    /// Effective permission authority admitted for this plugin load.
    pub authority: Arc<PluginAuthority>,
    /// Optional preloaded runtime bundle dependencies from `cordis.bundle.json`.
    pub runtime_deps: Option<&'a RuntimeDeps>,
    /// Shared zero-serialization dual-lane native ABI endpoint table.
    pub native_abi_table: &'a NativeAbiTable,
    /// Optional host container root directory for per-plugin sandbox storage.
    pub container_root: Option<&'a Path>,
}

/// Typed failure returned by [`RuntimeBackend::prepare`].
#[derive(Debug, Error)]
pub enum BackendLoadError {
    /// Denied by host permission policy or isolation escalation guard.
    #[error("permission denied loading `{plugin_id}`: {reason}")]
    PermissionDenied {
        /// Plugin identifier.
        plugin_id: String,
        /// Denial reason.
        reason: String,
    },
    /// Malformed, truncated, or unsupported artifact payload.
    #[error("unsupported or malformed artifact for backend `{backend}`: {detail}")]
    InvalidArtifact {
        /// Backend identifier.
        backend: &'static str,
        /// Diagnostic detail.
        detail: String,
    },
    /// Bundle target or ABI contract mismatch.
    #[error("ABI or contract mismatch in `{backend}`: {detail}")]
    AbiMismatch {
        /// Backend identifier.
        backend: &'static str,
        /// Diagnostic detail.
        detail: String,
    },
    /// Backend-specific runtime or initialization failure.
    #[error("backend `{backend}` preparation failed: {source}")]
    Backend {
        /// Backend identifier.
        backend: &'static str,
        /// Underlying backend error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// Pluggable asynchronous runtime backend registered with `cordis-loader`.
pub trait RuntimeBackend: Send + Sync + 'static {
    /// Stable unique identifier for this backend (e.g. `"wasm"`, `"v8"`, `"native"`).
    fn backend_id(&self) -> &'static str;

    /// Static capabilities advertised by this backend.
    fn capabilities(&self) -> BackendCapabilities;

    /// Returns `true` if this backend supports the bundle `(target, abi)` pair.
    fn supports_bundle_target(&self, target: &str, abi: &str) -> bool;

    /// Returns `true` if this backend can prepare the artifact described by `probe`.
    fn matches(&self, probe: &ArtifactProbe<'_>) -> bool;

    /// Asynchronously prepares an executable [`PreparedPlugin`] without blocking a worker thread.
    fn prepare<'a>(
        &'a self,
        req: BackendLoadRequest<'a>,
    ) -> BoxFuture<'a, Result<PreparedPlugin, BackendLoadError>>;

    /// Returns the number of currently active foreign instances owned by this backend.
    fn live_instance_count(&self) -> usize {
        0
    }

    /// Best-effort hook allowing backends to reclaim idle runtime domains or caches.
    fn reclaim_idle(&self, min_idle: Duration) -> BoxFuture<'_, usize> {
        let _ = min_idle;
        Box::pin(async { 0 })
    }
}

/// Ordered registry of [`RuntimeBackend`] implementations.
#[derive(Clone, Default)]
pub struct BackendRegistry {
    backends: Vec<Arc<dyn RuntimeBackend>>,
}

impl std::fmt::Debug for BackendRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<&'static str> = self.backends.iter().map(|b| b.backend_id()).collect();
        f.debug_struct("BackendRegistry")
            .field("backends", &ids)
            .finish()
    }
}

impl BackendRegistry {
    /// Creates an empty backend registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a backend at the end of the probe order.
    pub fn register<B: RuntimeBackend>(&mut self, backend: B) -> &mut Self {
        self.backends.push(Arc::new(backend));
        self
    }

    /// Registers a shared backend handle at the end of the probe order.
    pub fn register_arc(&mut self, backend: Arc<dyn RuntimeBackend>) -> &mut Self {
        self.backends.push(backend);
        self
    }

    /// Returns all registered backends in registration order.
    pub fn backends(&self) -> &[Arc<dyn RuntimeBackend>] {
        &self.backends
    }

    /// Returns the number of registered backends.
    pub fn len(&self) -> usize {
        self.backends.len()
    }

    /// Returns `true` when no backends are registered.
    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }

    /// Looks up a registered backend by its [`RuntimeBackend::backend_id`].
    pub fn get(&self, backend_id: &str) -> Option<&Arc<dyn RuntimeBackend>> {
        self.backends.iter().find(|b| b.backend_id() == backend_id)
    }

    /// Returns the first registered backend whose [`RuntimeBackend::matches`] returns `true`.
    pub fn match_probe(&self, probe: &ArtifactProbe<'_>) -> Option<&Arc<dyn RuntimeBackend>> {
        self.backends.iter().find(|b| b.matches(probe))
    }

    /// Returns the first registered backend supporting the given bundle `(target, abi)` pair.
    pub fn match_bundle_target(
        &self,
        target: &str,
        abi: &str,
    ) -> Option<&Arc<dyn RuntimeBackend>> {
        self.backends
            .iter()
            .find(|b| b.supports_bundle_target(target, abi))
    }

    /// Returns the sum of [`RuntimeBackend::live_instance_count`] across all registered backends.
    #[must_use]
    pub fn live_instance_count_all(&self) -> usize {
        self.backends.iter().map(|b| b.live_instance_count()).sum()
    }

    /// Returns [`RuntimeBackend::live_instance_count`] for `backend_id`, or `0` if unregistered.
    #[must_use]
    pub fn live_instance_count_for(&self, backend_id: &str) -> usize {
        self.get(backend_id).map_or(0, |b| b.live_instance_count())
    }

    /// Invokes [`RuntimeBackend::reclaim_idle`] on all registered backends sequentially.
    pub async fn reclaim_idle_all(&self, min_idle: Duration) -> usize {
        let mut total = 0;
        for backend in &self.backends {
            total += backend.reclaim_idle(min_idle).await;
        }
        total
    }
}
