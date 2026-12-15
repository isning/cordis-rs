//! Tier 1 low-footprint QuickJS-ng default JS plugin backend and Tier 2 lazy
//! single [`V8CompatibilityDomain`] manager for Cordis.
//!
//! - **Tier 1 ([`JsExecutionTier::QuickJsDefault`])**: Executes JS plugins with
//!   enforced byte memory limits (`set_memory_limit`) and instruction/wall-time
//!   interrupt handlers (`set_interrupt_handler`), keeping per-plugin memory
//!   overhead at a few KiB so 280+ concurrent JS plugins fit comfortably within
//!   `< 20 MB` RSS.
//! - **Tier 2 ([`JsExecutionTier::V8Compatibility`])**: Spawns **0** V8 workers
//!   under the default profile and lazily mounts **at most 1** shared
//!   [`V8CompatibilityDomain`] on explicit Node/`WebT059`/V8-compat demand.
//! - **Native QuickJS-ng FFI Boundary**: Enable `--features rquickjs` when
//!   building with online crates to wire native QuickJS-ng bindings through
//!   [`rquickjs_adapter`].

pub mod tier;
pub mod vm;

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::{Context, InjectSpec, Plugin, PreparedPlugin};
use cordis_permissions::PermissionChecker;
use parking_lot::{Mutex, RwLock};
use thiserror::Error;

pub use tier::{
    JsExecutionTier, LazyV8DomainManager, V8CompatibilityDomain, V8DomainInitHook,
    detect_js_execution_tier, resolve_package_entry,
};
pub use vm::{HostEventSinkFn, HostServiceCallFn, JsFunction, JsValue, LightweightJsVm};

/// Structured error returned by the QuickJS-ng / lightweight JS plugin backend.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QuickJsError {
    /// Failed to read JS source file from disk.
    #[error("failed to load JS plugin source `{path}`: {message}")]
    Io {
        /// Path that failed to load.
        path: PathBuf,
        /// Underlying error description.
        message: String,
    },
    /// JS syntax or parse failure.
    #[error("JS parse error: {0}")]
    Parse(String),
    /// JS execution error or uncaught exception.
    #[error("JS runtime error: {0}")]
    Runtime(String),
    /// Enforced byte memory ceiling (`set_memory_limit`) was exceeded.
    #[error(
        "JS memory limit exceeded (limit={limit_bytes} bytes, used={current_bytes} bytes, attempted={attempted_bytes} bytes)"
    )]
    MemoryLimitExceeded {
        /// Configured hard byte limit.
        limit_bytes: usize,
        /// Bytes already accounted to this plugin VM.
        current_bytes: usize,
        /// Allocation size that triggered the OOM trap.
        attempted_bytes: usize,
    },
    /// Execution was trapped by the interrupt handler (step limit, timeout, or cancellation).
    #[error("JS execution interrupted after {steps} steps ({elapsed:?})")]
    Interrupted {
        /// Executed VM steps before trap.
        steps: u64,
        /// Elapsed wall time before trap.
        elapsed: Duration,
    },
    /// Sandbox permission check denied an operation.
    #[error("JS permission denied: {0}")]
    PermissionDenied(String),
}

/// Per-plugin resource limits enforced by [`QuickJsPluginRuntime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickJsResourceLimits {
    /// Hard memory ceiling in bytes (`JS_SetMemoryLimit` / `Runtime::set_memory_limit`).
    pub memory_limit_bytes: usize,
    /// Maximum VM execution steps per invocation before the interrupt handler traps.
    pub max_execution_steps: u64,
    /// Maximum wall-clock execution duration per invocation before the interrupt handler traps.
    pub max_execution_time: Duration,
}

impl Default for QuickJsResourceLimits {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 2 * 1024 * 1024, // 2 MiB default ceiling
            max_execution_steps: 250_000,
            max_execution_time: Duration::from_millis(500),
        }
    }
}

/// Snapshot passed to a custom [`InterruptHandler`] callback on each VM tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptContext {
    /// Steps executed in the current invocation.
    pub steps: u64,
    /// Wall-clock duration elapsed in the current invocation.
    pub elapsed: Duration,
    /// Currently tracked memory bytes in this plugin VM.
    pub memory_bytes: usize,
}

/// Interrupt handler callback (`Runtime::set_interrupt_handler` equivalent).
/// Returning `true` immediately traps execution with [`QuickJsError::Interrupted`].
pub type InterruptHandler = Arc<dyn Fn(&InterruptContext) -> bool + Send + Sync>;

/// Optional native QuickJS-ng (`rquickjs`) FFI adapter boundary.
///
/// Activated when building with `--features rquickjs` in online environments
/// where the `rquickjs` crate is available; defines the exact trait contract
/// mirroring [`QuickJsPluginRuntime`].
#[cfg(feature = "rquickjs")]
pub mod rquickjs_adapter {
    use super::{InterruptHandler, QuickJsError, QuickJsResourceLimits};

    /// Adapter trait for wiring native `rquickjs::Runtime` + `rquickjs::Context`
    /// into [`crate::QuickJsExecutor`] without altering higher-level routing.
    pub trait NativeQuickJsBackend: Send {
        /// Enforces `rquickjs::Runtime::set_memory_limit(bytes)`.
        fn set_memory_limit(&mut self, bytes: usize);
        /// Enforces `rquickjs::Runtime::set_interrupt_handler(...)`.
        fn set_interrupt_handler(&mut self, handler: InterruptHandler);
        /// Evaluates a JS script in the plugin's isolated QuickJS-ng context.
        fn eval_json(&mut self, source: &str) -> Result<serde_json::Value, QuickJsError>;
        /// Returns current heap usage reported by QuickJS-ng `memory_usage()`.
        fn memory_usage_bytes(&self) -> usize;
        /// Returns the configured limits.
        fn limits(&self) -> QuickJsResourceLimits;
    }
}

/// Isolated Tier 1 JS runtime instance for a single Cordis plugin.
#[derive(Debug)]
pub struct QuickJsPluginRuntime {
    plugin_id: String,
    vm: Mutex<LightweightJsVm>,
    live_counter: Option<Arc<AtomicUsize>>,
    disposed: AtomicBool,
}

impl QuickJsPluginRuntime {
    /// Creates a standalone isolated Tier 1 JS runtime with the given resource limits.
    pub fn new(plugin_id: impl Into<String>, limits: QuickJsResourceLimits) -> Self {
        let plugin_id = plugin_id.into();
        let vm = LightweightJsVm::new(plugin_id.clone(), limits);
        Self {
            plugin_id,
            vm: Mutex::new(vm),
            live_counter: None,
            disposed: AtomicBool::new(false),
        }
    }

    fn with_live_counter(
        plugin_id: impl Into<String>,
        limits: QuickJsResourceLimits,
        live_counter: Arc<AtomicUsize>,
    ) -> Self {
        live_counter.fetch_add(1, Ordering::AcqRel);
        let plugin_id = plugin_id.into();
        let vm = LightweightJsVm::new(plugin_id.clone(), limits);
        Self {
            plugin_id,
            vm: Mutex::new(vm),
            live_counter: Some(live_counter),
            disposed: AtomicBool::new(false),
        }
    }

    /// Returns the plugin ID bound to this runtime instance.
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Sets the enforced hard memory ceiling in bytes (`Runtime::set_memory_limit`).
    pub fn set_memory_limit(&self, bytes: usize) {
        self.vm.lock().set_memory_limit(bytes);
    }

    /// Returns the configured memory ceiling in bytes.
    pub fn memory_limit_bytes(&self) -> usize {
        self.vm.lock().memory_limit_bytes()
    }

    /// Returns currently tracked heap/object bytes for this instance.
    pub fn memory_usage_bytes(&self) -> usize {
        self.vm.lock().memory_usage_bytes()
    }

    /// Installs an interrupt handler callback (`Runtime::set_interrupt_handler`).
    pub fn set_interrupt_handler<F>(&self, handler: F)
    where
        F: Fn(&InterruptContext) -> bool + Send + Sync + 'static,
    {
        self.vm.lock().set_interrupt_handler(Arc::new(handler));
    }

    /// Updates execution step and wall-time watchdog ceilings.
    pub fn set_execution_limits(&self, max_steps: u64, max_time: Duration) {
        self.vm.lock().set_execution_limits(max_steps, max_time);
    }

    /// Returns a thread-safe cancellation flag that traps execution on the next VM tick.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        self.vm.lock().cancel_handle()
    }

    /// Attaches a compiled [`PermissionChecker`] enforced on `ctx.checkPermission(...)`.
    pub fn set_permission_checker(&self, checker: Arc<PermissionChecker>) {
        self.vm.lock().set_permission_checker(checker);
    }

    /// Attaches plugin JSON configuration exposed as `ctx.config`.
    pub fn set_config(&self, config: serde_json::Value) {
        self.vm.lock().set_config(config);
    }

    /// Attaches a host service call bridge for `ctx.call(name, payload)`.
    pub fn set_host_service_call(&self, callback: Arc<HostServiceCallFn>) {
        self.vm.lock().set_host_service_call(callback);
    }

    /// Attaches a host event sink for `ctx.emit(event, payload)`.
    pub fn set_host_event_sink(&self, sink: Arc<HostEventSinkFn>) {
        self.vm.lock().set_host_event_sink(sink);
    }

    /// Evaluates JS source code in this plugin's isolated VM.
    pub fn eval(&self, source: &str) -> Result<JsValue, QuickJsError> {
        self.vm.lock().eval(source)
    }

    /// Loads and runs a plugin script: evaluates top-level code, then invokes
    /// `setup(ctx, config)` (or `apply(ctx, config)`) if defined.
    pub fn load_and_setup(
        &self,
        source: &str,
        config: serde_json::Value,
    ) -> Result<JsValue, QuickJsError> {
        let mut vm = self.vm.lock();
        vm.set_config(config);
        let top = vm.eval(source)?;
        let entry_fn = if vm.has_function("setup") {
            Some("setup")
        } else if vm.has_function("apply") {
            Some("apply")
        } else {
            None
        };
        if let Some(entry_fn) = entry_fn {
            let cfg_val = vm.cached_config().clone();
            let mut obj = HashMap::new();
            obj.insert("pluginId".to_owned(), JsValue::String(self.plugin_id.clone()));
            obj.insert("config".to_owned(), cfg_val.clone());
            let ctx_val = JsValue::Object(obj);
            return vm.call_function(entry_fn, vec![ctx_val, cfg_val]);
        }
        Ok(top)
    }

    /// Calls a global JS function by name.
    pub fn call_function(
        &self,
        name: &str,
        args: Vec<JsValue>,
    ) -> Result<JsValue, QuickJsError> {
        self.vm.lock().call_function(name, args)
    }

    /// Invokes a JS service handler registered via `ctx.provide(name, fn)`.
    pub fn invoke_service(
        &self,
        service_name: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, QuickJsError> {
        self.vm.lock().invoke_service(service_name, payload)
    }

    /// Dispatches an event to local JS listeners registered via `ctx.on(event, fn)`.
    pub fn dispatch_event(
        &self,
        event_name: &str,
        payload: serde_json::Value,
    ) -> Result<usize, QuickJsError> {
        self.vm.lock().dispatch_event(event_name, payload)
    }

    /// Lists service names registered by this plugin via `ctx.provide`.
    pub fn registered_services(&self) -> Vec<String> {
        self.vm.lock().registered_services()
    }

    /// Returns total executed VM steps.
    pub fn execution_steps(&self) -> u64 {
        self.vm.lock().total_steps()
    }

    /// Runs disposal hooks (`ctx.onDispose` + global `dispose()`) and frees VM state.
    pub fn dispose(&self) -> Result<(), QuickJsError> {
        if self.disposed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let res = self.vm.lock().dispose();
        if let Some(ref counter) = self.live_counter {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
        res
    }
}

impl Drop for QuickJsPluginRuntime {
    fn drop(&mut self) {
        if !self.disposed.swap(true, Ordering::AcqRel) {
            let _ = self.vm.get_mut().dispose();
            if let Some(ref counter) = self.live_counter {
                counter.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

/// Prepared definition for mounting a Tier 1 QuickJS plugin through `cordis-core`.
#[derive(Clone)]
pub struct QuickJsDefinition {
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// JS source code loaded from disk or provided inline.
    pub source: Arc<str>,
    /// JSON configuration passed into `setup(ctx, config)` / `ctx.config`.
    pub config: serde_json::Value,
    /// Resource limits for this plugin instance.
    pub limits: QuickJsResourceLimits,
    /// Optional required-service declarations.
    pub inject: InjectSpec,
    /// Optional compiled sandbox permission checker.
    pub permission_checker: Option<Arc<PermissionChecker>>,
}

impl std::fmt::Debug for QuickJsDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickJsDefinition")
            .field("plugin_id", &self.plugin_id)
            .field("source_bytes", &self.source.len())
            .field("limits", &self.limits)
            .finish()
    }
}

impl QuickJsDefinition {
    /// Creates a definition from inline JS source code.
    pub fn from_source(
        plugin_id: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            source: Arc::from(source.into()),
            config: serde_json::Value::Null,
            limits: QuickJsResourceLimits::default(),
            inject: InjectSpec::none(),
            permission_checker: None,
        }
    }

    /// Loads JS source code from a `.js`/`.mjs`/`.cjs` file or `package.json` directory.
    pub fn from_path(
        plugin_id: impl Into<String>,
        path: &Path,
    ) -> Result<Self, QuickJsError> {
        let entry_path = if path.is_dir() {
            resolve_package_entry(path).ok_or_else(|| QuickJsError::Io {
                path: path.to_path_buf(),
                message: "JS package directory has no entrypoint (main / index.mjs / index.js)"
                    .to_owned(),
            })?
        } else {
            path.to_path_buf()
        };
        let source = std::fs::read_to_string(&entry_path).map_err(|err| QuickJsError::Io {
            path: entry_path,
            message: err.to_string(),
        })?;
        Ok(Self::from_source(plugin_id, source))
    }

    /// Sets the plugin JSON configuration.
    #[must_use]
    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = config;
        self
    }

    /// Sets per-plugin resource limits.
    #[must_use]
    pub fn with_limits(mut self, limits: QuickJsResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets required-service declarations.
    #[must_use]
    pub fn with_inject(mut self, inject: InjectSpec) -> Self {
        self.inject = inject;
        self
    }

    /// Attaches a compiled [`PermissionChecker`].
    #[must_use]
    pub fn with_permission_checker(mut self, checker: Arc<PermissionChecker>) -> Self {
        self.permission_checker = Some(checker);
        self
    }
}

/// Host-level Tier 1 QuickJS-ng executor managing isolated low-footprint JS
/// plugin instances and tracking live count.
pub struct QuickJsExecutor {
    default_limits: RwLock<QuickJsResourceLimits>,
    live_instances: Arc<AtomicUsize>,
    mounted_runtimes: Arc<RwLock<HashMap<String, Arc<QuickJsPluginRuntime>>>>,
}

impl std::fmt::Debug for QuickJsExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickJsExecutor")
            .field("default_limits", &*self.default_limits.read())
            .field("live_instances", &self.live_instance_count())
            .finish()
    }
}

impl Default for QuickJsExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickJsExecutor {
    /// Creates a new [`QuickJsExecutor`] with default low-footprint resource limits.
    pub fn new() -> Self {
        Self::with_default_limits(QuickJsResourceLimits::default())
    }

    /// Creates a new [`QuickJsExecutor`] with custom default resource limits.
    pub fn with_default_limits(limits: QuickJsResourceLimits) -> Self {
        Self {
            default_limits: RwLock::new(limits),
            live_instances: Arc::new(AtomicUsize::new(0)),
            mounted_runtimes: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Returns the default [`QuickJsResourceLimits`] applied to new instances.
    pub fn default_limits(&self) -> QuickJsResourceLimits {
        *self.default_limits.read()
    }

    /// Updates the default [`QuickJsResourceLimits`] for future instances.
    pub fn set_default_limits(&self, limits: QuickJsResourceLimits) {
        *self.default_limits.write() = limits;
    }

    /// Returns the number of currently live (undisposed) QuickJS plugin instances.
    pub fn live_instance_count(&self) -> usize {
        self.live_instances.load(Ordering::Acquire)
    }

    /// Spawns a standalone isolated [`QuickJsPluginRuntime`] tracked by this executor.
    pub fn spawn_runtime(
        &self,
        plugin_id: impl Into<String>,
        limits: Option<QuickJsResourceLimits>,
    ) -> Arc<QuickJsPluginRuntime> {
        let effective_limits = limits.unwrap_or_else(|| self.default_limits());
        Arc::new(QuickJsPluginRuntime::with_live_counter(
            plugin_id,
            effective_limits,
            Arc::clone(&self.live_instances),
        ))
    }

    /// Looks up a currently mounted plugin runtime by `plugin_id`.
    pub fn get_mounted_runtime(&self, plugin_id: &str) -> Option<Arc<QuickJsPluginRuntime>> {
        self.mounted_runtimes.read().get(plugin_id).cloned()
    }

    /// Prepares a [`QuickJsDefinition`] as a `cordis_core::PreparedPlugin` ready
    /// for `Context::spawn` or `UnifiedArtifactResolver::resolve`.
    pub fn prepare_plugin(&self, def: QuickJsDefinition) -> Result<PreparedPlugin, QuickJsError> {
        let plugin = QuickJsPlugin {
            name: def.plugin_id.clone(),
            inject: def.inject.clone(),
            live_instances: Arc::clone(&self.live_instances),
            mounted_runtimes: Arc::clone(&self.mounted_runtimes),
        };
        let input = plugin.prepare(def)?;
        Ok(PreparedPlugin::from_input(plugin, input))
    }
}

/// `cordis_core::Plugin` adapter backed by [`QuickJsPluginRuntime`].
pub struct QuickJsPlugin {
    name: String,
    inject: InjectSpec,
    live_instances: Arc<AtomicUsize>,
    mounted_runtimes: Arc<RwLock<HashMap<String, Arc<QuickJsPluginRuntime>>>>,
}

impl Plugin for QuickJsPlugin {
    type Config = QuickJsDefinition;
    type Input = QuickJsDefinition;
    type PrepareError = QuickJsError;
    type ApplyError = QuickJsError;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.name)
    }

    fn inject(&self) -> InjectSpec {
        self.inject.clone()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let runtime = Arc::new(QuickJsPluginRuntime::with_live_counter(
            input.plugin_id.clone(),
            input.limits,
            Arc::clone(&self.live_instances),
        ));
        if let Some(ref checker) = input.permission_checker {
            runtime.set_permission_checker(Arc::clone(checker));
        }

        // Run JS setup synchronously (fast, bounded by step/time interrupt watchdog).
        if let Err(err) = runtime.load_and_setup(&input.source, input.config.clone()) {
            let _ = runtime.dispose();
            return Err(err);
        }

        let plugin_id = input.plugin_id.clone();
        let plugin_id_for_effect = plugin_id.clone();
        self.mounted_runtimes
            .write()
            .insert(plugin_id.clone(), Arc::clone(&runtime));

        let mounted_ref = Arc::clone(&self.mounted_runtimes);
        let runtime_ref = Arc::clone(&runtime);
        if let Err(err) = ctx.effect_sync(move || {
            {
                let mut mounted = mounted_ref.write();
                if mounted
                    .get(&plugin_id_for_effect)
                    .is_some_and(|current| Arc::ptr_eq(current, &runtime_ref))
                {
                    mounted.remove(&plugin_id_for_effect);
                }
            }
            let _ = runtime_ref.dispose();
        }) {
            {
                let mut mounted = self.mounted_runtimes.write();
                if mounted
                    .get(&plugin_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &runtime))
                {
                    mounted.remove(&plugin_id);
                }
            }
            let _ = runtime.dispose();
            return Err(QuickJsError::Runtime(format!(
                "failed to register QuickJS disposal effect: {err}"
            )));
        }

        Ok(())
    }
}
