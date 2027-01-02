//! [`RuntimeBackend`] implementation and lazy executor adapter for embedded Bun.

#[cfg(target_os = "linux")]
use std::ffi::CStr;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::Arc;

use cordis_core::PreparedPlugin;
#[cfg(target_os = "linux")]
use cordis_core::{InjectSpec, Plugin as _};
#[cfg(target_os = "linux")]
use cordis_foreign::{
    DomainLease, ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, LazyRuntimeDomain,
    PluginExecutor,
};
use cordis_loader::backend::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BoxFuture,
    RuntimeBackend, SandboxLevel,
};
#[cfg(target_os = "linux")]
use cordis_loader::plan::InjectEntry;

#[cfg(target_os = "linux")]
use crate::embedded_bun::{
    Domain, WorkerConfig, WorkerError, WorkerExecutor, WorkerInstance, WorkerProjections,
};

/// Lazy [`PluginExecutor`] adapter wrapping a [`LazyRuntimeDomain<Domain>`] so the
/// embedded Bun runtime is started only when a JS/TS plugin actually activates.
#[cfg(target_os = "linux")]
pub struct LazyEmbeddedBunExecutor {
    lazy_domain: Arc<LazyRuntimeDomain<Domain>>,
    projections: Arc<WorkerProjections>,
    activate: &'static CStr,
    retire: &'static CStr,
}

#[cfg(target_os = "linux")]
impl LazyEmbeddedBunExecutor {
    /// Creates a new [`LazyEmbeddedBunExecutor`].
    #[must_use]
    pub fn new(
        lazy_domain: Arc<LazyRuntimeDomain<Domain>>,
        projections: Arc<WorkerProjections>,
        activate: &'static CStr,
        retire: &'static CStr,
    ) -> Self {
        Self {
            lazy_domain,
            projections,
            activate,
            retire,
        }
    }
}

/// Lazily instantiated embedded Bun worker plugin instance.
#[cfg(target_os = "linux")]
pub struct LazyEmbeddedBunInstance {
    lazy_domain: Arc<LazyRuntimeDomain<Domain>>,
    projections: Arc<WorkerProjections>,
    activate: &'static CStr,
    retire: &'static CStr,
    config: WorkerConfig,
    // Declare `inner` before `lease` so drop order always releases the worker
    // instance before decrementing the runtime domain lease count.
    inner: Option<WorkerInstance>,
    lease: Option<DomainLease<Domain>>,
}

#[cfg(target_os = "linux")]
impl PluginExecutor for LazyEmbeddedBunExecutor {
    type Config = WorkerConfig;
    type Definition = WorkerConfig;
    type Instance = LazyEmbeddedBunInstance;
    type Error = WorkerError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        if !config.module.is_absolute() || config.module.to_str().is_none() {
            return Err(WorkerError::InvalidModule);
        }
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let lazy_domain = Arc::clone(&self.lazy_domain);
        let projections = Arc::clone(&self.projections);
        let activate = self.activate;
        let retire = self.retire;
        Box::pin(async move {
            Ok(LazyEmbeddedBunInstance {
                lazy_domain,
                projections,
                activate,
                retire,
                config: definition,
                inner: None,
                lease: None,
            })
        })
    }
}

#[cfg(target_os = "linux")]
impl ForeignInstance for LazyEmbeddedBunInstance {
    type Error = WorkerError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            let lease = self.lazy_domain.acquire().await?;
            let worker = WorkerExecutor::new(
                Arc::clone(lease.domain()),
                Arc::clone(&self.projections),
                self.activate,
                self.retire,
            );
            let def = worker.prepare(self.config.clone())?;
            let mut inner = worker.instantiate(def).await?;
            inner.activate(context).await?;
            self.inner = Some(inner);
            self.lease = Some(lease);
            Ok(())
        })
    }

    fn close(mut self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            let inner = self.inner.take();
            let lease = self.lease.take();
            let result = match inner {
                Some(instance) => instance.close().await,
                None => Ok(()),
            };
            drop(lease);
            result
        })
    }
}

/// Embedded Bun JavaScript/TypeScript runtime backend.
#[cfg(target_os = "linux")]
pub struct BunBackend {
    lazy_domain: Arc<LazyRuntimeDomain<Domain>>,
    projections: Arc<WorkerProjections>,
    activate: &'static CStr,
    retire: &'static CStr,
}

#[cfg(target_os = "linux")]
impl BunBackend {
    /// Creates a new [`BunBackend`] wrapping a lazy Bun domain and worker projections.
    #[must_use]
    pub fn new(
        lazy_domain: Arc<LazyRuntimeDomain<Domain>>,
        projections: Arc<WorkerProjections>,
        activate: &'static CStr,
        retire: &'static CStr,
    ) -> Self {
        Self {
            lazy_domain,
            projections,
            activate,
            retire,
        }
    }

    /// Returns the underlying [`LazyRuntimeDomain<Domain>`].
    #[must_use]
    pub fn lazy_domain(&self) -> &Arc<LazyRuntimeDomain<Domain>> {
        &self.lazy_domain
    }
}

/// Non-Linux platform stub for the embedded Bun JavaScript/TypeScript runtime backend.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Debug, Default)]
pub struct BunBackend;

fn is_js_extension(ext: &str) -> bool {
    matches!(ext, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts")
}

#[cfg(target_os = "linux")]
fn build_inject_spec(entries: &[InjectEntry]) -> Result<InjectSpec, BackendLoadError> {
    let mut spec = InjectSpec::none();
    for entry in entries {
        match entry {
            InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                if name.trim().is_empty() {
                    return Err(BackendLoadError::InvalidArtifact {
                        backend: "bun",
                        detail: "inject service name must not be empty".to_owned(),
                    });
                }
                spec = spec.require(name.clone());
            }
        }
    }
    Ok(spec)
}

impl RuntimeBackend for BunBackend {
    fn backend_id(&self) -> &'static str {
        "bun"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            sandboxing: SandboxLevel::JsIsolated,
            requires_staged_lease: false,
        }
    }

    fn supports_bundle_target(&self, _target: &str, _abi: &str) -> bool {
        false
    }

    fn matches(&self, probe: &ArtifactProbe<'_>) -> bool {
        if probe.target_abi.is_some() {
            return false;
        }
        probe.extension.is_some_and(is_js_extension)
    }

    fn prepare<'a>(
        &'a self,
        req: BackendLoadRequest<'a>,
    ) -> BoxFuture<'a, Result<PreparedPlugin, BackendLoadError>> {
        #[cfg(target_os = "linux")]
        {
            let logical_key = req.logical_key.to_owned();
            let display_path = req.display_path.map(Path::to_path_buf);
            let config = req.config;
            let inject = req.inject.to_vec();
            let lazy_domain = Arc::clone(&self.lazy_domain);
            let projections = Arc::clone(&self.projections);
            let activate = self.activate;
            let retire = self.retire;

            Box::pin(async move {
                let path = display_path.ok_or_else(|| BackendLoadError::InvalidArtifact {
                    backend: "bun",
                    detail: "bun backend requires an artifact path".to_owned(),
                })?;
                let canonical = tokio::task::spawn_blocking(move || path.canonicalize())
                    .await
                    .map_err(|err| BackendLoadError::Backend {
                        backend: "bun",
                        source: Box::new(err),
                    })?
                    .map_err(|err| BackendLoadError::InvalidArtifact {
                        backend: "bun",
                        detail: format!("failed to canonicalize JS/TS module path: {err}"),
                    })?;

                let inject_spec = if inject.is_empty() {
                    None
                } else {
                    Some(build_inject_spec(&inject)?)
                };

                let exec = Arc::new(LazyEmbeddedBunExecutor::new(
                    lazy_domain,
                    projections,
                    activate,
                    retire,
                ));
                let plugin = ForeignPlugin::new(logical_key, exec);
                let worker_cfg = WorkerConfig {
                    module: canonical,
                    config: Some(config),
                    config_source: None,
                    loader_occurrence: None,
                };
                let input =
                    plugin
                        .prepare(worker_cfg)
                        .map_err(|err| BackendLoadError::Backend {
                            backend: "bun",
                            source: Box::new(err),
                        })?;
                let mut prepared = PreparedPlugin::from_input(plugin, input);
                if let Some(spec) = inject_spec {
                    prepared = prepared.with_inject_overlay(spec);
                }
                Ok(prepared)
            })
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = req;
            Box::pin(async {
                Err(BackendLoadError::InvalidArtifact {
                    backend: "bun",
                    detail: "embedded Bun backend is only supported on Linux".to_owned(),
                })
            })
        }
    }
}
