use super::{Domain, Error, Projection, ProjectionError, WorkerProjections};
use cordis_foreign::{ExecutorFuture, ForeignContext, ForeignInstance, PluginExecutor};
use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

/// Failure while running a generation on an embedded Bun Worker.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// Worker module definitions require an absolute UTF-8 path.
    #[error("Bun Worker package requires an absolute UTF-8 module path")]
    InvalidModule,

    /// Core or the projection table refused to bind the generation.
    #[error(transparent)]
    Projection(#[from] ProjectionError),
    /// The control actor could not finish the JavaScript command.
    #[error(transparent)]
    Runtime(#[from] Error),
    /// The dispatcher reported an unsuccessful lifecycle operation.
    #[error("Bun Worker {operation:?} returned {status}")]
    Dispatcher {
        /// Registered lifecycle operation.
        operation: &'static CStr,
        /// Worker status.
        status: i32,
    },
}

/// Package data accepted by the Bun Worker executor.
#[derive(Clone)]
pub struct WorkerConfig {
    /// Absolute path to the prepared module.
    pub module: PathBuf,
    /// Optional JSON configuration supplied to the package.
    pub config: Option<serde_json::Value>,
    /// Optional adapter for loader-owned configuration expressions.
    pub config_source: Option<Arc<serde_json::Value>>,
    /// Exact Loader occurrence identity, when the package is catalog-owned.
    pub loader_occurrence: Option<String>,
}

/// A prepared, immutable Worker package definition.
#[derive(Clone)]
pub struct WorkerDefinition(Arc<str>);

/// A Core executor for a preloaded Bun Worker lifecycle dispatcher.
///
/// The dispatcher receives the current Context projection identifier on
/// activation and retirement and resolves to zero on success. Activation
/// also receives the serialized package definition. Individual
/// Fibers share the Worker, while Core owns their generation admission.
pub struct WorkerExecutor {
    domain: Weak<Domain>,
    projections: Arc<WorkerProjections>,
    activate: &'static CStr,
    retire: &'static CStr,
}

impl WorkerExecutor {
    /// Connect an established Worker dispatcher to the Core lifecycle.
    ///
    /// The host keeps the domain alive while its Core graph runs. Retained
    /// plugin definitions do not hold the Worker open after shutdown.
    pub fn new(
        domain: Arc<Domain>,
        projections: Arc<WorkerProjections>,
        activate: &'static CStr,
        retire: &'static CStr,
    ) -> Self {
        Self {
            domain: Arc::downgrade(&domain),
            projections,
            activate,
            retire,
        }
    }
}

impl PluginExecutor for WorkerExecutor {
    type Config = WorkerConfig;
    type Definition = WorkerDefinition;
    type Instance = WorkerInstance;
    type Error = WorkerError;

    fn prepare(&self, config: WorkerConfig) -> Result<WorkerDefinition, WorkerError> {
        if !config.module.is_absolute() {
            return Err(WorkerError::InvalidModule);
        }
        let module = config.module.to_str().ok_or(WorkerError::InvalidModule)?;
        let mut data = serde_json::Map::new();
        data.insert("module".into(), module.into());
        if let Some(config) = config.config {
            data.insert("config".into(), config);
        }
        if let Some(adapter) = config.config_source {
            data.insert("configSource".into(), (*adapter).clone());
        }
        if let Some(occurrence) = config.loader_occurrence {
            data.insert("loaderOccurrence".into(), occurrence.into());
        }
        Ok(WorkerDefinition(
            serde_json::Value::Object(data).to_string().into(),
        ))
    }

    fn instantiate(
        &self,
        definition: WorkerDefinition,
    ) -> ExecutorFuture<'_, Result<WorkerInstance, WorkerError>> {
        Box::pin(async {
            Ok(WorkerInstance {
                domain: self.domain.clone(),
                projections: self.projections.clone(),
                activate: self.activate,
                retire: self.retire,
                definition,
                projection: None,
            })
        })
    }
}

/// An executor allocation to be activated by Core for one Fiber generation.
pub struct WorkerInstance {
    domain: Weak<Domain>,
    projections: Arc<WorkerProjections>,
    activate: &'static CStr,
    retire: &'static CStr,
    definition: WorkerDefinition,
    projection: Option<Projection>,
}

impl ForeignInstance for WorkerInstance {
    type Error = WorkerError;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), WorkerError>> {
        Box::pin(async move {
            let projection = self.projections.project(context)?;
            let id = projection.id();
            self.projection = Some(projection);
            let domain = self.domain.upgrade().ok_or(Error::Unavailable)?;
            let status = domain
                .call_payload(self.activate, id, self.definition.0.clone())
                .await?;
            check(self.activate, status)
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), WorkerError>> {
        Box::pin(async move {
            let Some(projection) = self.projection else {
                return Ok(());
            };
            let domain = self.domain.upgrade().ok_or(Error::Unavailable)?;
            let result = dispatch(&domain, self.retire, projection.id()).await;
            drop(projection);
            result
        })
    }
}

async fn dispatch(domain: &Domain, operation: &'static CStr, id: i32) -> Result<(), WorkerError> {
    let status = domain.call_i32(operation, id).await?;
    check(operation, status)
}

fn check(operation: &'static CStr, status: i32) -> Result<(), WorkerError> {
    if status == 0 {
        Ok(())
    } else {
        Err(WorkerError::Dispatcher { operation, status })
    }
}
