//! Dynamic `cdylib` plugin executor backed by `stabby` runtime ABI layout
//! verification, host-driven `DynFuture` polling, and FFI panic containment.

use std::any::Any;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_core::event::{
    Event as CoreEvent, ListenerOptions, Next as CoreNext, QueryOutcome, Routing, around, mapper,
    observer, responder,
};
use cordis_core::service::{
    PortableContract, PortableServiceFailure, ServiceName, ServicePublication, ServicePublishError,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::core_bridge::{
    NativeBridgeOps, NativeBridgeService, ROLE_AROUND, ROLE_MAPPER, ROLE_OBSERVER, ROLE_RESPONDER,
};
use cordis_plugin_abi::stabby_v1::{
    AbiNativeServiceLease,
    ABI_VERSION, AbiBytesResult, AbiHostContext, AbiHostVtable, AbiPluginDescriptor, AbiStatus,
    AbiTypeReport, ENTRY_SYMBOL, EventCallbackFn, PluginEntryFn, PortableDispatchFn,
    into_bytes_future, into_status_future, stabby::future::DynFuture,
    stabby::libloading::StabbyLibrary,
    stabby::string::String as StabbyString,
    stabby::vec::Vec as StabbyVec,
};
use parking_lot::Mutex;
use thiserror::Error;

use crate::async_boundary::{
    BoundaryError, BoundaryPhase, HostAsyncScope, PanicSafeFuture, catch_boundary_panic,
};
use crate::dual_lane::{
    CodecId, CodecRequest, CodecResponse, CodecSet, NativeAbiContract, NativeAbiTable,
    bind_codec_service, provide_codec_service,
};
use crate::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use crate::library_staging::{StagedLibrary, stage_dynamic_library};

/// Policy controlling whether a loaded dynamic library is `dlclose`d when all
/// handles drop or retained in process memory to avoid TLS / destructor
/// hazards during hot reload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StabbyUnloadPolicy {
    /// Close the underlying OS library handle when the last reference drops.
    ///
    /// Use only when the guest library is known not to register process/thread
    /// destructors (`thread_local!`) that outlive `dlclose`.
    UnloadOnDrop,
    /// Retain the OS mapping in memory on drop (default: prevents `dlclose`
    /// TLS destructor hazards across Rust `cdylib`s and repeated hot reloads).
    #[default]
    RetainMapping,
}

/// Structured error returned when loading, validating, or running a `stabby`
/// dynamic library plugin.
#[derive(Debug, Error)]
pub enum StabbyLoadError {
    /// Reading or staging the dynamic library file failed.
    #[error("failed to access dynamic library: {0}")]
    Io(#[from] std::io::Error),
    /// The OS dynamic loader rejected the library file.
    #[error("failed to load dynamic library `{path}`: {detail}")]
    LibraryLoad {
        /// Path that failed to load.
        path: PathBuf,
        /// Underlying loader error detail.
        detail: String,
    },
    /// `StabbyLibrary` runtime layout canary check failed (incompatible ABI,
    /// missing symbol, or corrupted library).
    #[error("stabby ABI canary check failed for `{symbol}` in `{path}`: {detail}")]
    AbiCanaryMismatch {
        /// Path of the rejected library.
        path: PathBuf,
        /// Exported symbol name that failed verification.
        symbol: String,
        /// Detailed layout or symbol diagnostic.
        detail: String,
    },
    /// The loaded plugin's `abi_version` does not match this host's ABI.
    #[error("stabby ABI version mismatch in `{path}`: expected v{expected}, found v{found}")]
    AbiVersionMismatch {
        /// Path of the rejected library.
        path: PathBuf,
        /// Expected host ABI version.
        expected: u32,
        /// Found plugin ABI version.
        found: u32,
    },
    /// The plugin panicked while returning its descriptor or validating config.
    #[error("cdylib panicked during {phase}: {diagnostic}")]
    PluginPanicked {
        /// Lifecycle phase where the panic was caught.
        phase: BoundaryPhase,
        /// Normalized panic payload message.
        diagnostic: String,
    },
    /// Configuration serialization or pre-admission validation failed.
    #[error("invalid plugin config: {0}")]
    InvalidConfig(String),
    /// The plugin returned a structured error from `prepare` or `apply`.
    #[error("plugin failed ({code}): {message}")]
    PluginFailed {
        /// Machine-readable error code.
        code: String,
        /// Human-readable error message.
        message: String,
    },
    /// Underlying async boundary error.
    #[error(transparent)]
    Boundary(#[from] BoundaryError),
}

struct StabbyLoadedLibrary {
    // Drop order matters:
    // 1. `descriptor` before `library` so any `cdylib`-allocated buffers
    //    are freed while the library is still mapped.
    // 2. `library` before `staged` so `dlclose` completes before the staged
    //    file is removed under `UnloadOnDrop`.
    descriptor: AbiPluginDescriptor,
    library: Option<libloading::Library>,
    staged: Option<StagedLibrary>,
    policy: StabbyUnloadPolicy,
    path: PathBuf,
}

// SAFETY: `AbiPluginDescriptor` contains function pointers into the loaded
// `libloading::Library` which remains mapped for the lifetime of
// `StabbyLoadedLibrary`.
unsafe impl Send for StabbyLoadedLibrary {}
unsafe impl Sync for StabbyLoadedLibrary {}

impl Drop for StabbyLoadedLibrary {
    fn drop(&mut self) {
        if self.policy == StabbyUnloadPolicy::RetainMapping {
            if let Some(lib) = self.library.take() {
                std::mem::forget(lib);
            }
            if let Some(staged) = self.staged.as_mut() {
                staged.retain_on_drop();
            }
        }
    }
}

/// Prepared definition retained by Cordis for one `StabbyExecutor` Fiber.
#[derive(Clone, Debug)]
pub struct StabbyDefinition {
    config_json: Vec<u8>,
}

/// Executor that loads a native Rust `cdylib` verified by `stabby` layout
/// canaries and mounts it as a real `cordis-core` `Fiber`.
pub struct StabbyExecutor {
    library: Arc<StabbyLoadedLibrary>,
    native_abi_table: Arc<NativeAbiTable>,
}

impl StabbyExecutor {
    /// Loads and ABI-verifies a `stabby` `cdylib` plugin with the default
    /// [`StabbyUnloadPolicy::RetainMapping`] policy.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, StabbyLoadError> {
        Self::load_with_policy(path, StabbyUnloadPolicy::default())
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin with an explicit
    /// unload policy.
    pub fn load_with_policy(
        path: impl AsRef<Path>,
        policy: StabbyUnloadPolicy,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let staged = stage_dynamic_library(&path_buf)?;

        // SAFETY: Loading a dynamic library is inherently unsafe; we validate
        // the exported entrypoint via `StabbyLibrary::get_canaried` before
        // invoking it.
        struct RetainOnErrorGuard {
            // Drop `library` before `staged` so `dlclose` completes before the
            // staged copy is removed under `UnloadOnDrop`.
            library: Option<libloading::Library>,
            staged: Option<StagedLibrary>,
            policy: StabbyUnloadPolicy,
        }
        impl Drop for RetainOnErrorGuard {
            fn drop(&mut self) {
                if self.policy == StabbyUnloadPolicy::RetainMapping {
                    if let Some(lib) = self.library.take() {
                        std::mem::forget(lib);
                    }
                    if let Some(staged) = self.staged.as_mut() {
                        staged.retain_on_drop();
                    }
                }
            }
        }

        let library = unsafe { libloading::Library::new(staged.path()) }.map_err(|err| {
            StabbyLoadError::LibraryLoad {
                path: path_buf.clone(),
                detail: err.to_string(),
            }
        })?;
        let mut lib_guard = RetainOnErrorGuard {
            library: Some(library),
            staged: Some(staged),
            policy,
        };

        let entry_name = String::from_utf8_lossy(ENTRY_SYMBOL).into_owned();
        // SAFETY: `get_stabbied` verifies both the symbol existence and
        // `stabby`'s runtime layout report before returning a callable symbol.
        let entry = unsafe {
            lib_guard
                .library
                .as_ref()
                .expect("library guard populated")
                .get_stabbied::<PluginEntryFn>(ENTRY_SYMBOL)
        }
        .map_err(|err| StabbyLoadError::AbiCanaryMismatch {
            path: path_buf.clone(),
            symbol: entry_name,
            detail: format!("{err:?}"),
        })?;

        let descriptor = catch_boundary_panic(BoundaryPhase::Apply, || entry()).map_err(|err| {
            match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            }
        })?;

        if descriptor.abi_version != ABI_VERSION {
            return Err(StabbyLoadError::AbiVersionMismatch {
                path: path_buf,
                expected: ABI_VERSION,
                found: descriptor.abi_version,
            });
        }

        Ok(Self {
            library: Arc::new(StabbyLoadedLibrary {
                descriptor,
                library: lib_guard.library.take(),
                staged: lib_guard.staged.take(),
                policy,
                path: path_buf,
            }),
            native_abi_table: Arc::new(NativeAbiTable::new()),
        })
    }

    /// Attaches a shared [`NativeAbiTable`] so static Rust plugins and multiple
    /// `cdylib` plugins share zero-serialization `NativeAbi` service lookup.
    #[must_use]
    pub fn with_native_abi_table(mut self, table: Arc<NativeAbiTable>) -> Self {
        self.native_abi_table = table;
        self
    }

    /// Returns the shared [`NativeAbiTable`] bound to this executor.
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }

    /// Returns the plugin's diagnostic name from its verified descriptor.
    pub fn plugin_name(&self) -> &str {
        self.library.descriptor.name.as_str()
    }

    /// Returns the filesystem path from which this library was loaded.
    pub fn library_path(&self) -> &Path {
        &self.library.path
    }

    /// Returns the required service slot names declared by the plugin.
    pub fn inject(&self) -> Vec<String> {
        self.library
            .descriptor
            .inject
            .as_slice()
            .iter()
            .map(|s| s.as_str().to_owned())
            .collect()
    }

    /// Wraps this executor into a standard `cordis_core::Plugin` adapter with
    /// its declared `inject` dependencies.
    pub fn as_plugin(self: &Arc<Self>) -> ForeignPlugin<Self> {
        let mut spec = InjectSpec::none();
        for name in self.inject() {
            spec = spec.require(name);
        }
        ForeignPlugin::new(self.plugin_name().to_owned(), Arc::clone(self)).with_inject(spec)
    }

    /// Validates `config` synchronously inside the `cdylib` and seals a
    /// [`PreparedPlugin`] ready for `root.spawn(...)`.
    pub fn prepare_plugin(
        self: &Arc<Self>,
        config: serde_json::Value,
    ) -> Result<PreparedPlugin, StabbyLoadError> {
        let plugin = self.as_plugin();
        let input = plugin.prepare(config)?;
        Ok(PreparedPlugin::from_input(plugin, input))
    }

    /// Validates `config` synchronously inside the `cdylib` and seals a
    /// [`PreparedChange`] ready for `FiberHandle::update` / `era_swap`.
    pub fn prepare_change(
        self: &Arc<Self>,
        config: serde_json::Value,
    ) -> Result<PreparedChange, StabbyLoadError> {
        let plugin = self.as_plugin();
        let input = plugin.prepare(config)?;
        Ok(PreparedChange::from_input::<ForeignPlugin<Self>>(input))
    }
}

/// Active generation instance of a loaded `stabby` `cdylib` plugin.
pub struct StabbyInstance {
    native_abi_table: Arc<NativeAbiTable>,
    config_json: Vec<u8>,
    scope: Option<HostAsyncScope>,
    retained_publications: Arc<Mutex<Vec<Box<dyn Any + Send + Sync>>>>,
    // Keep the loaded cdylib mapped until after all retained publications
    // and async scopes have dropped.
    library: Arc<StabbyLoadedLibrary>,
}

impl PluginExecutor for StabbyExecutor {
    type Config = serde_json::Value;
    type Definition = StabbyDefinition;
    type Instance = StabbyInstance;
    type Error = StabbyLoadError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        let config_json = serde_json::to_vec(&config)
            .map_err(|err| StabbyLoadError::InvalidConfig(err.to_string()))?;

        let status = catch_boundary_panic(BoundaryPhase::Apply, || {
            (self.library.descriptor.prepare)(ffi_bytes_ptr(&config_json), config_json.len())
        })
        .map_err(|err| match err {
            BoundaryError::Panicked { phase, diagnostic } => {
                StabbyLoadError::PluginPanicked { phase, diagnostic }
            }
            other => StabbyLoadError::Boundary(other),
        })?;

        match status {
            AbiStatus::Ok => Ok(StabbyDefinition { config_json }),
            AbiStatus::Err { code, message } => Err(StabbyLoadError::PluginFailed {
                code: code.as_str().to_owned(),
                message: message.as_str().to_owned(),
            }),
            AbiStatus::Panicked { diagnostic } => Err(StabbyLoadError::PluginPanicked {
                phase: BoundaryPhase::Apply,
                diagnostic: diagnostic.as_str().to_owned(),
            }),
        }
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let library = Arc::clone(&self.library);
        let native_abi_table = Arc::clone(&self.native_abi_table);
        Box::pin(async move {
            Ok(StabbyInstance {
                library,
                native_abi_table,
                config_json: definition.config_json,
                scope: None,
                retained_publications: Arc::new(Mutex::new(Vec::new())),
            })
        })
    }
}

impl ForeignInstance for StabbyInstance {
    type Error = StabbyLoadError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        let library = Arc::clone(&self.library);
        let native_abi_table = Arc::clone(&self.native_abi_table);
        let config_json = self.config_json.clone();
        let retained_publications = Arc::clone(&self.retained_publications);

        Box::pin(async move {
            let _ = context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
            let scope = HostAsyncScope::bind(&context)?;
            let shared_bridge = context.try_service::<NativeBridgeService>().ok();
            let bridge = Arc::new(StabbyHostBridge {
                context: context.clone(),
                scope: scope.clone(),
                native_abi_table,
                shared_bridge,
                lib_keepalive_registered: Mutex::new(false),
                _library: Arc::clone(&library),
                retained_publications: Arc::clone(&retained_publications),
            });

            self.scope = Some(scope);

            let host_ctx = AbiHostContext {
                host_data: Arc::into_raw(bridge) as *mut c_void,
                vtable: &STABBY_HOST_VTABLE,
            };

            let dyn_future = catch_boundary_panic(BoundaryPhase::Apply, || {
                (library.descriptor.apply)(
                    host_ctx,
                    ffi_bytes_ptr(&config_json),
                    config_json.len(),
                )
            })
            .map_err(|err| match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            })?;

            let polled = PanicSafeFuture::new(BoundaryPhase::FuturePoll, dyn_future).await;
            match polled {
                Ok(AbiStatus::Ok) => Ok(()),
                Ok(AbiStatus::Err { code, message }) => Err(StabbyLoadError::PluginFailed {
                    code: code.as_str().to_owned(),
                    message: message.as_str().to_owned(),
                }),
                Ok(AbiStatus::Panicked { diagnostic }) => Err(StabbyLoadError::PluginPanicked {
                    phase: BoundaryPhase::FuturePoll,
                    diagnostic: diagnostic.as_str().to_owned(),
                }),
                Err(BoundaryError::Panicked { phase, diagnostic }) => {
                    Err(StabbyLoadError::PluginPanicked { phase, diagnostic })
                }
                Err(other) => Err(StabbyLoadError::Boundary(other)),
            }
        })
    }

    fn close(mut self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.scope.take();
            let drained = std::mem::take(&mut *self.retained_publications.lock());
            drop(drained);
            drop(self.library);
            Ok(())
        })
    }
}

struct StabbyHostBridge {
    context: ForeignContext,
    scope: HostAsyncScope,
    native_abi_table: Arc<NativeAbiTable>,
    shared_bridge: Option<Arc<NativeBridgeService>>,
    retained_publications: Arc<Mutex<Vec<Box<dyn Any + Send + Sync>>>>,
    lib_keepalive_registered: Mutex<bool>,
    // Keep the loaded cdylib alive until after all retained publications drop.
    _library: Arc<StabbyLoadedLibrary>,
}

#[inline]
fn ffi_bytes_ptr(bytes: &[u8]) -> *const u8 {
    if bytes.is_empty() {
        std::ptr::null()
    } else {
        bytes.as_ptr()
    }
}

/// Safely constructs a byte slice from an FFI `(ptr, len)` pair, rejecting
/// null pointers for non-zero lengths and lengths exceeding `isize::MAX`.
unsafe fn slice_from_ffi<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], ()> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() || len > isize::MAX as usize {
        return Err(());
    }
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

pub(crate) struct BridgedEmitEvent;
impl CoreEvent for BridgedEmitEvent {
    const NAME: &'static str = "__cordis/bridged_emit_event";
    type Args = (String, Vec<u8>);
    type Output = ();
}

pub(crate) struct BridgedQueryEvent;
impl CoreEvent for BridgedQueryEvent {
    const NAME: &'static str = "__cordis/bridged_query_event";
    type Args = (String, Vec<u8>);
    type Output = Vec<u8>;
}

pub(crate) struct BridgedWaterfallOutput(pub(crate) Vec<u8>);

impl From<(String, Vec<u8>)> for BridgedWaterfallOutput {
    fn from((_name, bytes): (String, Vec<u8>)) -> Self {
        Self(bytes)
    }
}

pub(crate) struct BridgedWaterfallEvent;
impl CoreEvent for BridgedWaterfallEvent {
    const NAME: &'static str = "__cordis/bridged_waterfall_event";
    type Args = (String, Vec<u8>);
    type Output = BridgedWaterfallOutput;
}

#[derive(Debug, Error)]
#[error("{0}")]
pub(crate) struct BridgedEventError(pub(crate) String);

struct BridgedCallbackState {
    state: *mut c_void,
    callback: EventCallbackFn,
    drop_fn: extern "C" fn(*mut c_void),
    // Kept as the last field so the guest library remains mapped until after
    // `drop_fn(state)` runs in `Drop::drop`.
    _library: Option<Arc<StabbyLoadedLibrary>>,
}

// SAFETY: `cordis-plugin-sdk` event listener closures are `Send + Sync + 'static`.
unsafe impl Send for BridgedCallbackState {}
unsafe impl Sync for BridgedCallbackState {}

impl Drop for BridgedCallbackState {
    fn drop(&mut self) {
        if !self.state.is_null() {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_fn)(self.state));
        }
    }
}

struct RuntimeNativeBridge {
    native_abi_table: Arc<NativeAbiTable>,
}

impl RuntimeNativeBridge {
    fn new(native_abi_table: Arc<NativeAbiTable>) -> Self {
        Self { native_abi_table }
    }
}

#[allow(clippy::too_many_arguments)]
fn register_wire_event_on_foreign(
    ctx: &ForeignContext,
    event_name: &str,
    role: u8,
    flags: u8,
    state: *mut c_void,
    callback: EventCallbackFn,
    drop_fn: extern "C" fn(*mut c_void),
    library: Option<Arc<StabbyLoadedLibrary>>,
) -> Result<(), String> {
    let cb_state = Arc::new(BridgedCallbackState {
        state,
        callback,
        drop_fn,
        _library: library,
    });
    let target_name = event_name.to_owned();
    let is_global = (flags & cordis_plugin_abi::core_bridge::LISTENER_FLAG_GLOBAL) != 0;
    let is_prepend = (flags & cordis_plugin_abi::core_bridge::LISTENER_FLAG_PREPEND) != 0;
    let mut opts = ListenerOptions::default();
    if is_global {
        opts = opts.global();
    }
    if is_prepend {
        opts = opts.prepend();
    }
    let use_default_opts = !is_global && !is_prepend;

    match role {
        ROLE_OBSERVER => {
            let listener = observer(move |_ctx, (name, payload): (String, Vec<u8>)| {
                let cb_state = Arc::clone(&cb_state);
                let target_name = target_name.clone();
                async move {
                    if name != target_name {
                        return Ok::<(), BridgedEventError>(());
                    }
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        (cb_state.callback)(
                            cb_state.state,
                            ffi_bytes_ptr(&payload),
                            payload.len(),
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    })
                        .map_err(|e| BridgedEventError(e.to_string()))?;
                        match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                            Ok(AbiBytesResult::Ok { .. } | AbiBytesResult::Miss) => Ok(()),
                            Ok(AbiBytesResult::Err { message, .. }) => {
                                Err(BridgedEventError(message.as_str().to_owned()))
                            }
                            Ok(AbiBytesResult::Panicked { diagnostic }) => {
                                Err(BridgedEventError(diagnostic.as_str().to_owned()))
                            }
                            Err(e) => Err(BridgedEventError(e.to_string())),
                        }
                }
            });
            let reg = if use_default_opts {
                ctx.on::<BridgedEmitEvent, _>(listener)
            } else {
                ctx.on_with::<BridgedEmitEvent, _>(listener, opts)
            };
            reg.map(|_| ()).map_err(|e| e.to_string())
        }
        ROLE_RESPONDER => {
            let listener = responder(move |_ctx, (name, payload): (String, Vec<u8>)| {
                let cb_state = Arc::clone(&cb_state);
                let target_name = target_name.clone();
                async move {
                    if name != target_name {
                        return Ok::<Option<Vec<u8>>, BridgedEventError>(None);
                    }
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        (cb_state.callback)(
                            cb_state.state,
                            ffi_bytes_ptr(&payload),
                            payload.len(),
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    })
                        .map_err(|e| BridgedEventError(e.to_string()))?;
                        match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                            Ok(AbiBytesResult::Ok { payload, .. }) => {
                                Ok(Some(payload.as_slice().to_vec()))
                            }
                            Ok(AbiBytesResult::Miss) => Ok(None),
                            Ok(AbiBytesResult::Err { message, .. }) => {
                                Err(BridgedEventError(message.as_str().to_owned()))
                            }
                            Ok(AbiBytesResult::Panicked { diagnostic }) => {
                                Err(BridgedEventError(diagnostic.as_str().to_owned()))
                            }
                            Err(e) => Err(BridgedEventError(e.to_string())),
                        }
                }
            });
            let reg = if use_default_opts {
                ctx.on::<BridgedQueryEvent, _>(listener)
            } else {
                ctx.on_with::<BridgedQueryEvent, _>(listener, opts)
            };
            reg.map(|_| ()).map_err(|e| e.to_string())
        }
        ROLE_MAPPER => {
            let listener = mapper(move |_ctx, (name, payload): (String, Vec<u8>)| {
                let cb_state = Arc::clone(&cb_state);
                let target_name = target_name.clone();
                async move {
                    if name != target_name {
                        return Ok::<(String, Vec<u8>), BridgedEventError>((name, payload));
                    }
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        (cb_state.callback)(
                            cb_state.state,
                            ffi_bytes_ptr(&payload),
                            payload.len(),
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    })
                        .map_err(|e| BridgedEventError(e.to_string()))?;
                        match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                            Ok(AbiBytesResult::Ok { payload, .. }) => {
                                Ok((name, payload.as_slice().to_vec()))
                            }
                            Ok(AbiBytesResult::Miss) => Ok((name, payload)),
                            Ok(AbiBytesResult::Err { message, .. }) => {
                                Err(BridgedEventError(message.as_str().to_owned()))
                            }
                            Ok(AbiBytesResult::Panicked { diagnostic }) => {
                                Err(BridgedEventError(diagnostic.as_str().to_owned()))
                            }
                            Err(e) => Err(BridgedEventError(e.to_string())),
                        }
                }
            });
            let reg = if use_default_opts {
                ctx.on::<BridgedWaterfallEvent, _>(listener)
            } else {
                ctx.on_with::<BridgedWaterfallEvent, _>(listener, opts)
            };
            reg.map(|_| ()).map_err(|e| e.to_string())
        }
        ROLE_AROUND => {
            let listener = around(
                    move |_ctx, (name, payload): (String, Vec<u8>), next: CoreNext<BridgedWaterfallEvent>| {
                        let cb_state = Arc::clone(&cb_state);
                        let target_name = target_name.clone();
                        async move {
                            if name != target_name {
                                return next
                                    .call((name, payload))
                                    .await
                                    .map_err(|e| BridgedEventError(e.to_string()));
                            }
                            struct NextBox {
                                event_name: String,
                                next: Option<CoreNext<BridgedWaterfallEvent>>,
                            }
                            static NEXT_TOKEN_COUNTER: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(1);
                            static AROUND_NEXT_TABLE: std::sync::LazyLock<
                                Mutex<std::collections::HashMap<usize, Arc<Mutex<NextBox>>>>,
                            > = std::sync::LazyLock::new(|| {
                                Mutex::new(std::collections::HashMap::new())
                            });

                            struct RemoveNextTokenGuard(usize);
                            impl Drop for RemoveNextTokenGuard {
                                fn drop(&mut self) {
                                    let removed = AROUND_NEXT_TABLE.lock().remove(&self.0);
                                    if let Some(entry) = removed {
                                        let next = entry.lock().next.take();
                                        drop(next);
                                    }
                                }
                            }

                            extern "C" fn invoke_next(
                                next_ctx: *mut c_void,
                                ptr: *const u8,
                                len: usize,
                            ) -> DynFuture<'static, AbiBytesResult> {
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    let token = next_ctx as usize;
                                    if token == 0 {
                                        return into_bytes_future(async {
                                            AbiBytesResult::Err {
                                                code: StabbyString::from(
                                                    "cordis/next-null".to_owned(),
                                                ),
                                                message: StabbyString::from(
                                                    "null next continuation".to_owned(),
                                                ),
                                            }
                                        });
                                    }
                                    let bytes = match unsafe { slice_from_ffi(ptr, len) } {
                                        Ok(s) => s.to_vec(),
                                        Err(()) => {
                                            return into_bytes_future(async {
                                                AbiBytesResult::Err {
                                                    code: StabbyString::from(
                                                        "cordis/invalid-slice".to_owned(),
                                                    ),
                                                    message: StabbyString::from(
                                                        "invalid next payload slice".to_owned(),
                                                    ),
                                                }
                                            });
                                        }
                                    };
                                    let Some(entry) = AROUND_NEXT_TABLE.lock().remove(&token) else {
                                        return into_bytes_future(async {
                                            AbiBytesResult::Err {
                                                code: StabbyString::from(
                                                    "cordis/next-consumed".to_owned(),
                                                ),
                                                message: StabbyString::from(
                                                    "around Next continuation expired or already consumed"
                                                        .to_owned(),
                                                ),
                                            }
                                        });
                                    };
                                    let mut guard = entry.lock();
                                    let Some(next) = guard.next.take() else {
                                        return into_bytes_future(async {
                                            AbiBytesResult::Err {
                                                code: StabbyString::from(
                                                    "cordis/next-consumed".to_owned(),
                                                ),
                                                message: StabbyString::from(
                                                    "around Next continuation may only be called once"
                                                        .to_owned(),
                                                ),
                                            }
                                        });
                                    };
                                    let event_name = guard.event_name.clone();
                                    drop(guard);
                                    into_bytes_future(async move {
                                        match next.call((event_name, bytes)).await {
                                            Ok(out) => AbiBytesResult::Ok {
                                                codec: c_abi_v1::CODEC_JSON,
                                                payload: StabbyVec::from(out.0.as_slice()),
                                            },
                                            Err(e) => AbiBytesResult::Err {
                                                code: StabbyString::from(
                                                    "cordis/around-next".to_owned(),
                                                ),
                                                message: StabbyString::from(e.to_string()),
                                            },
                                        }
                                    })
                                }))
                                .unwrap_or_else(|_| {
                                    into_bytes_future(async {
                                        AbiBytesResult::Panicked {
                                            diagnostic: StabbyString::from(
                                                "panic inside host invoke_next".to_owned(),
                                            ),
                                        }
                                    })
                                })
                            }

                            let token = {
                                let mut table = AROUND_NEXT_TABLE.lock();
                                let token = loop {
                                    let candidate = NEXT_TOKEN_COUNTER
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    if candidate != 0 && !table.contains_key(&candidate) {
                                        break candidate;
                                    }
                                };
                                table.insert(
                                    token,
                                    Arc::new(Mutex::new(NextBox {
                                        event_name: name,
                                        next: Some(next),
                                    })),
                                );
                                token
                            };
                            let _remove_guard = RemoveNextTokenGuard(token);
                            extern "C" fn drop_around_next_ctx(next_ctx: *mut c_void) {
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    let token = next_ctx as usize;
                                    if token != 0
                                        && let Some(entry) = AROUND_NEXT_TABLE.lock().remove(&token)
                                    {
                                        let next = entry.lock().next.take();
                                        drop(next);
                                    }
                                }));
                            }

                            let dyn_fut = {
                                let next_ptr = token as *mut c_void;
                                catch_boundary_panic(BoundaryPhase::EventCallback, || {
                                    (cb_state.callback)(
                                        cb_state.state,
                                        ffi_bytes_ptr(&payload),
                                        payload.len(),
                                        next_ptr,
                                        Some(invoke_next),
                                        Some(drop_around_next_ctx),
                                    )
                                })
                                .map_err(|e| BridgedEventError(e.to_string()))?
                            };

                            let result =
                                PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await;
                            drop(_remove_guard);
                            match result {
                                Ok(AbiBytesResult::Ok { payload, .. }) => {
                                    Ok(BridgedWaterfallOutput(payload.as_slice().to_vec()))
                                }
                                Ok(AbiBytesResult::Miss) => Err(BridgedEventError(
                                    "around callback returned miss".to_owned(),
                                )),
                                Ok(AbiBytesResult::Err { message, .. }) => {
                                    Err(BridgedEventError(message.as_str().to_owned()))
                                }
                                Ok(AbiBytesResult::Panicked { diagnostic }) => {
                                    Err(BridgedEventError(diagnostic.as_str().to_owned()))
                                }
                                Err(e) => Err(BridgedEventError(e.to_string())),
                            }
                        }
                    },
                );
            let reg = if use_default_opts {
                ctx.on::<BridgedWaterfallEvent, _>(listener)
            } else {
                ctx.on_with::<BridgedWaterfallEvent, _>(listener, opts)
            };
            reg.map(|_| ()).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown event listener role: {other}")),
    }
}

fn emit_wire_event_on_core(
    ctx: cordis_core::Context,
    event_name: String,
    scoped: bool,
    payload: Vec<u8>,
) -> DynFuture<'static, AbiStatus> {
    into_status_future(async move {
        let routing = if scoped {
            Routing::Scoped(ctx.scope())
        } else {
            Routing::Unscoped
        };
        match ctx.emit::<BridgedEmitEvent>(routing, (event_name, payload)).await {
            Ok(()) => AbiStatus::Ok,
            Err(e) => AbiStatus::err("cordis/event-emit", e.to_string()),
        }
    })
}

fn query_wire_event_on_core(
    ctx: cordis_core::Context,
    event_name: String,
    scoped: bool,
    payload: Vec<u8>,
) -> DynFuture<'static, AbiBytesResult> {
    into_bytes_future(async move {
        let routing = if scoped {
            Routing::Scoped(ctx.scope())
        } else {
            Routing::Unscoped
        };
        match ctx.query::<BridgedQueryEvent>(routing, (event_name, payload)).await {
            Ok(QueryOutcome::Answer(bytes)) => AbiBytesResult::Ok {
                codec: c_abi_v1::CODEC_JSON,
                payload: StabbyVec::from(bytes.as_slice()),
            },
            Ok(QueryOutcome::Miss) => AbiBytesResult::Miss,
            Err(e) => AbiBytesResult::Err {
                code: StabbyString::from("cordis/event-query".to_owned()),
                message: StabbyString::from(e.to_string()),
            },
        }
    })
}

fn waterfall_wire_event_on_core(
    ctx: cordis_core::Context,
    event_name: String,
    scoped: bool,
    payload: Vec<u8>,
) -> DynFuture<'static, AbiBytesResult> {
    into_bytes_future(async move {
        let routing = if scoped {
            Routing::Scoped(ctx.scope())
        } else {
            Routing::Unscoped
        };
        match ctx
            .waterfall::<BridgedWaterfallEvent, _, _, std::convert::Infallible>(
                routing,
                (event_name, payload),
                |(_name, final_payload)| async move { Ok(BridgedWaterfallOutput(final_payload)) },
            )
            .await
        {
            Ok(out) => AbiBytesResult::Ok {
                codec: c_abi_v1::CODEC_JSON,
                payload: StabbyVec::from(out.0.as_slice()),
            },
            Err(e) => AbiBytesResult::Err {
                code: StabbyString::from("cordis/event-waterfall".to_owned()),
                message: StabbyString::from(e.to_string()),
            },
        }
    })
}

impl NativeBridgeOps for RuntimeNativeBridge {
    fn provide_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
        endpoint_ptr: *mut c_void,
        drop_fn: extern "C" fn(*mut c_void),
        library_keepalive: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(), String> {
        let is_dynamic_cdylib = library_keepalive.is_some();
        let endpoint = Arc::new(RawNativeEndpoint {
            ptr: endpoint_ptr,
            drop_fn,
            _library: library_keepalive,
        });
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        let contract =
            NativeAbiContract::try_new("stabby", "1", name, abi_report).map_err(|e| e.to_string())?;
        let publication = if is_dynamic_cdylib {
            // Dynamic `cdylib` publications must always occupy the primary
            // service slot and never bypass contract-mismatch enforcement via
            // the static-service companion bridge slot.
            self.native_abi_table
                .provide(
                    &fctx,
                    ServiceName::from(name.to_owned()),
                    &contract,
                    endpoint,
                )
                .map_err(|e| e.to_string())?
        } else {
            // Static Rust `Service` bridge (`Context::provide`): publish into
            // the primary slot if unoccupied, or into the companion bridge slot
            // when the primary slot is already occupied by the static Rust
            // `Service` (`ContractMismatch`).
            match self.native_abi_table.provide(
                &fctx,
                ServiceName::from(name.to_owned()),
                &contract,
                Arc::clone(&endpoint),
            ) {
                Ok(pub_handle) => pub_handle,
                Err(crate::dual_lane::NativeAbiError::Publish(
                    cordis_core::service::ExecutorLocalPublishError::ContractMismatch { .. },
                )) => {
                    let companion = format!("__cordis_native_bridge::{name}");
                    self.native_abi_table
                        .provide(&fctx, ServiceName::from(companion), &contract, endpoint)
                        .map_err(|e| e.to_string())?
                }
                Err(err) => return Err(err.to_string()),
            }
        };
        // Tie publication lifetime to the caller Fiber generation via `effect_sync`;
        // fail cleanly if the Fiber is already closing instead of leaking into
        // process-lifetime storage.
        let holder = Arc::new(parking_lot::Mutex::new(Some(publication)));
        let holder_for_drop = Arc::clone(&holder);
        if let Err(err) = ctx.effect_sync(move || {
            let taken = holder_for_drop.lock().take();
            drop(taken);
            Ok::<(), std::convert::Infallible>(())
        }) {
            if let Some(pub_handle) = holder.lock().take() {
                let _ = pub_handle.remove();
            }
            return Err(format!("failed to bind native publication lifecycle: {err}"));
        }
        Ok(())
    }

    fn lookup_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, String> {
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        let contract =
            NativeAbiContract::try_new("stabby", "1", name, abi_report).map_err(|e| e.to_string())?;
        let svc_ref = match self.native_abi_table.try_get::<RawNativeEndpoint>(
            &fctx,
            &ServiceName::from(name.to_owned()),
            &contract,
        ) {
            Ok(r) => r,
            Err(crate::dual_lane::NativeAbiError::Lookup(
                cordis_core::service::ExecutorLocalLookupError::Unavailable { .. }
                | cordis_core::service::ExecutorLocalLookupError::ContractMismatch { .. },
            )) => {
                let companion = format!("__cordis_native_bridge::{name}");
                self.native_abi_table
                    .try_get::<RawNativeEndpoint>(&fctx, &ServiceName::from(companion), &contract)
                    .map_err(|e| e.to_string())?
            }
            Err(err) => return Err(err.to_string()),
        };
        make_native_lease(svc_ref)
    }

    fn register_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        role: u8,
        flags: u8,
        state: *mut c_void,
        callback: EventCallbackFn,
        drop_fn: extern "C" fn(*mut c_void),
    ) -> Result<(), String> {
        let mut state_guard = DropGuestOnErr::new(state, drop_fn);
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        let owned_state = state_guard.disarm();
        register_wire_event_on_foreign(
            &fctx,
            event_name,
            role,
            flags,
            owned_state,
            callback,
            drop_fn,
            None,
        )
    }

    fn emit_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiStatus> {
        emit_wire_event_on_core(ctx.clone(), event_name.to_owned(), scoped, payload)
    }

    fn query_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiBytesResult> {
        query_wire_event_on_core(ctx.clone(), event_name.to_owned(), scoped, payload)
    }

    fn waterfall_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiBytesResult> {
        waterfall_wire_event_on_core(ctx.clone(), event_name.to_owned(), scoped, payload)
    }
}

/// Handle keeping the runtime's [`NativeBridgeService`] publication alive.
pub struct StabbyBridgeHandle {
    _publication: ServicePublication<NativeBridgeService>,
    native_abi_table: Arc<NativeAbiTable>,
}

impl StabbyBridgeHandle {
    /// Returns the shared [`NativeAbiTable`] registered on this runtime.
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }
}

/// Installs the zero-serialization `NativeAbi` and Scoped Event bridge onto a
/// root [`cordis_core::Context`] so static Rust plugins and `stabby` `cdylib`
/// plugins interoperate seamlessly inside the same `Runtime`.
pub fn install_native_bridge(
    root: &cordis_core::Context,
) -> Result<StabbyBridgeHandle, ServicePublishError> {
    let native_abi_table = Arc::new(NativeAbiTable::new());
    let ops = Arc::new(RuntimeNativeBridge::new(Arc::clone(&native_abi_table)));
    let publication = root.provide(Arc::new(NativeBridgeService::new(ops)))?;
    Ok(StabbyBridgeHandle {
        _publication: publication,
        native_abi_table,
    })
}

struct RawNativeEndpoint {
    ptr: *mut c_void,
    drop_fn: extern "C" fn(*mut c_void),
    // Keep the owning cdylib loaded until after `Drop` invokes `drop_fn`.
    _library: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

// SAFETY: The `cdylib` guarantees its native service endpoint is `Send + Sync`
// and owns its own cleanup via `drop_fn`.
unsafe impl Send for RawNativeEndpoint {}
unsafe impl Sync for RawNativeEndpoint {}

impl Drop for RawNativeEndpoint {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_fn)(self.ptr));
        }
    }
}

struct OwnedNativeLease {
    _svc_ref: crate::dual_lane::NativeAbiRef<RawNativeEndpoint>,
}

extern "C" fn release_native_lease(lease_data: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !lease_data.is_null() {
            unsafe { drop(Box::from_raw(lease_data as *mut OwnedNativeLease)) };
        }
    }));
}

fn make_native_lease(
    svc_ref: crate::dual_lane::NativeAbiRef<RawNativeEndpoint>,
) -> Result<AbiNativeServiceLease, String> {
    let ptr = svc_ref.get().map_err(|e| e.to_string())?.ptr;
    let lease_data = Box::into_raw(Box::new(OwnedNativeLease { _svc_ref: svc_ref })) as *mut c_void;
    Ok(AbiNativeServiceLease {
        endpoint_ptr: ptr,
        lease_data,
        drop_lease: Some(release_native_lease),
    })
}

struct SendCleanup {
    cleanup: extern "C" fn(*mut c_void),
    data: *mut c_void,
    drop_data: extern "C" fn(*mut c_void),
    // Keep the loaded cdylib alive until after `drop_data(data)` runs.
    _library: Arc<StabbyLoadedLibrary>,
}

// SAFETY: Cleanup closures registered by `cordis-plugin-sdk` are `Send + 'static`.
unsafe impl Send for SendCleanup {}

impl Drop for SendCleanup {
    fn drop(&mut self) {
        if !self.data.is_null() {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_data)(self.data));
        }
    }
}

struct PortableState {
    state: *mut c_void,
    dispatch: PortableDispatchFn,
    drop_fn: extern "C" fn(*mut c_void),
    // Keep the owning cdylib loaded until after `Drop` invokes `drop_fn`.
    _library: Arc<StabbyLoadedLibrary>,
}

// SAFETY: Portable service state registered by `cordis-plugin-sdk` is `Send + Sync`.
unsafe impl Send for PortableState {}
unsafe impl Sync for PortableState {}

impl Drop for PortableState {
    fn drop(&mut self) {
        if !self.state.is_null() {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_fn)(self.state));
        }
    }
}

fn codec_mask_to_set(mask: u8) -> CodecSet {
    let mut codecs = Vec::new();
    if (mask & (1 << 0)) != 0 {
        codecs.push(CodecId::Rkyv);
    }
    if (mask & (1 << 1)) != 0 {
        codecs.push(CodecId::Cbor);
    }
    if (mask & (1 << 2)) != 0 {
        codecs.push(CodecId::Json);
    }
    if (mask & (1 << 3)) != 0 {
        codecs.push(CodecId::Postcard);
    }
    if codecs.is_empty() {
        codecs.push(CodecId::Json);
    }
    CodecSet::new(codecs)
}

fn codec_id_to_byte(codec: CodecId) -> u8 {
    match codec {
        CodecId::Rkyv => c_abi_v1::CODEC_RKYV,
        CodecId::Cbor => c_abi_v1::CODEC_CBOR,
        CodecId::Json => c_abi_v1::CODEC_JSON,
        CodecId::Postcard => c_abi_v1::CODEC_POSTCARD,
    }
}

unsafe fn bridge_ref<'a>(host_data: *mut c_void) -> Option<&'a StabbyHostBridge> {
    let ptr = host_data as *const StabbyHostBridge;
    if ptr.is_null() || !ptr.is_aligned() {
        return None;
    }
    // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`
    // and remains valid while the `AbiHostContext` is alive.
    Some(unsafe { &*ptr })
}

extern "C" fn host_register_effect(
    host_data: *mut c_void,
    cleanup: extern "C" fn(*mut c_void),
    cleanup_data: *mut c_void,
    drop_data: extern "C" fn(*mut c_void),
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = DropGuestOnErr::new(cleanup_data, drop_data);
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let send_cleanup = SendCleanup {
            cleanup,
            data: guard.disarm(),
            drop_data,
            _library: Arc::clone(&bridge._library),
        };
        match bridge.context.effect_sync(move || {
            let send_cleanup = send_cleanup;
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || {
                (send_cleanup.cleanup)(send_cleanup.data)
            });
            drop(send_cleanup);
            Ok::<(), std::convert::Infallible>(())
        }) {
            Ok(_) => c_abi_v1::STATUS_OK,
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

struct AsyncCleanupState {
    cleanup: extern "C" fn(*mut c_void) -> DynFuture<'static, AbiStatus>,
    data: *mut c_void,
    drop_data: extern "C" fn(*mut c_void),
    // Keep the loaded cdylib alive until after `drop_data(data)` runs.
    _library: Arc<StabbyLoadedLibrary>,
}

// SAFETY: Async cleanup closures registered by `cordis-plugin-sdk` are `Send + 'static`.
unsafe impl Send for AsyncCleanupState {}

impl Drop for AsyncCleanupState {
    fn drop(&mut self) {
        if !self.data.is_null() {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_data)(self.data));
        }
    }
}

extern "C" fn host_register_async_effect(
    host_data: *mut c_void,
    cleanup: extern "C" fn(*mut c_void) -> DynFuture<'static, AbiStatus>,
    cleanup_data: *mut c_void,
    drop_data: extern "C" fn(*mut c_void),
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = DropGuestOnErr::new(cleanup_data, drop_data);
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let state = AsyncCleanupState {
            cleanup,
            data: guard.disarm(),
            drop_data,
            _library: Arc::clone(&bridge._library),
        };
        match bridge.context.effect(move || async move {
            let state = state;
            if let Ok(dyn_fut) =
                catch_boundary_panic(BoundaryPhase::Dispose, || (state.cleanup)(state.data))
            {
                let _ = PanicSafeFuture::new(BoundaryPhase::Dispose, dyn_fut).await;
            }
            drop(state);
            Ok::<(), std::convert::Infallible>(())
        }) {
            Ok(_) => c_abi_v1::STATUS_OK,
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

extern "C" fn host_spawn_task(
    host_data: *mut c_void,
    future: DynFuture<'static, AbiStatus>,
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        struct LibraryPinnedTask {
            future: std::pin::Pin<Box<PanicSafeFuture<DynFuture<'static, AbiStatus>>>>,
            _library: Arc<StabbyLoadedLibrary>,
        }
        impl std::future::Future for LibraryPinnedTask {
            type Output = Result<(), crate::async_boundary::BoundaryError>;
            fn poll(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Self::Output> {
                match self.future.as_mut().poll(cx) {
                    std::task::Poll::Pending => std::task::Poll::Pending,
                    std::task::Poll::Ready(res) => std::task::Poll::Ready(res.map(|_| ())),
                }
            }
        }
        let task_future = LibraryPinnedTask {
            future: Box::pin(PanicSafeFuture::new(BoundaryPhase::FuturePoll, future)),
            _library: Arc::clone(&bridge._library),
        };
        match bridge.scope.spawn_task(task_future) {
            Ok(_handle) => c_abi_v1::STATUS_OK,
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

struct DropGuestOnErr {
    ptr: *mut c_void,
    drop_fn: extern "C" fn(*mut c_void),
}

impl DropGuestOnErr {
    fn new(ptr: *mut c_void, drop_fn: extern "C" fn(*mut c_void)) -> Self {
        Self { ptr, drop_fn }
    }

    fn disarm(&mut self) -> *mut c_void {
        let p = self.ptr;
        self.ptr = std::ptr::null_mut();
        p
    }
}

impl Drop for DropGuestOnErr {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_fn)(self.ptr));
        }
    }
}

extern "C" fn host_provide_native_service(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    abi_report: *const AbiTypeReport,
    endpoint_ptr: *mut c_void,
    drop_fn: extern "C" fn(*mut c_void),
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut endpoint_guard = DropGuestOnErr::new(endpoint_ptr, drop_fn);
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        if bridge.context.validate().is_err() {
            return c_abi_v1::STATUS_UNAVAILABLE;
        }
        if abi_report.is_null() || !abi_report.is_aligned() || endpoint_ptr.is_null() {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        }
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let report = unsafe { &*abi_report };

        if let Some(shared) = &bridge.shared_bridge {
            // Register a single library keep-alive effect per bridge BEFORE
            // `provide_native` so LIFO Fiber teardown drops publications
            // (`drop_fn(ptr)`) first and drops `Arc<StabbyLoadedLibrary>` last.
            {
                let mut registered = bridge.lib_keepalive_registered.lock();
                if !*registered {
                    let lib_keepalive =
                        parking_lot::Mutex::new(Some(Arc::clone(&bridge._library)));
                    if bridge
                        .context
                        .effect_sync(move || {
                            let _ = lib_keepalive.lock().take();
                            Ok::<(), std::convert::Infallible>(())
                        })
                        .is_err()
                    {
                        return c_abi_v1::STATUS_UNAVAILABLE;
                    }
                    *registered = true;
                }
            }
            let owned_ptr = endpoint_guard.disarm();
            return match shared.ops().provide_native(
                bridge.context.core_context(),
                name,
                report,
                owned_ptr,
                drop_fn,
                Some(Arc::clone(&bridge._library) as Arc<dyn std::any::Any + Send + Sync>),
            ) {
                Ok(()) => c_abi_v1::STATUS_OK,
                Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
            };
        }

        let Ok(contract) = NativeAbiContract::try_new("stabby", "1", name, report) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let endpoint = Arc::new(RawNativeEndpoint {
            ptr: endpoint_guard.disarm(),
            drop_fn,
            _library: Some(Arc::clone(&bridge._library) as Arc<dyn std::any::Any + Send + Sync>),
        });

        match bridge
            .native_abi_table
            .provide(&bridge.context, ServiceName::from(name), &contract, endpoint)
        {
            Ok(publication) => {
                bridge.retained_publications.lock().push(Box::new(publication));
                c_abi_v1::STATUS_OK
            }
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

extern "C" fn host_lookup_native_service(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    abi_report: *const AbiTypeReport,
    out_lease: *mut AbiNativeServiceLease,
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        if bridge.context.validate().is_err() {
            return c_abi_v1::STATUS_UNAVAILABLE;
        }
        if abi_report.is_null()
            || !abi_report.is_aligned()
            || out_lease.is_null()
            || !out_lease.is_aligned()
        {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        }
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let report = unsafe { &*abi_report };

        if let Some(shared) = &bridge.shared_bridge {
            return match shared
                .ops()
                .lookup_native(bridge.context.core_context(), name, report)
            {
                Ok(lease) => {
                    // SAFETY: `out_lease` is a non-null, aligned output buffer
                    // that may point to uninitialized `MaybeUninit` storage across FFI.
                    unsafe { std::ptr::write(out_lease, lease) };
                    c_abi_v1::STATUS_OK
                }
                Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
            };
        }

        let Ok(contract) = NativeAbiContract::try_new("stabby", "1", name, report) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        match bridge.native_abi_table.try_get::<RawNativeEndpoint>(
            &bridge.context,
            &ServiceName::from(name),
            &contract,
        ) {
            Ok(svc_ref) => match make_native_lease(svc_ref) {
                Ok(lease) => {
                    // SAFETY: `out_lease` is a non-null, aligned output buffer
                    // that may point to uninitialized `MaybeUninit` storage across FFI.
                    unsafe { std::ptr::write(out_lease, lease) };
                    c_abi_v1::STATUS_OK
                }
                Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
            },
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

extern "C" fn host_provide_portable_service(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    codec_mask: u8,
    state: *mut c_void,
    dispatch: PortableDispatchFn,
    drop_fn: extern "C" fn(*mut c_void),
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut state_guard = DropGuestOnErr::new(state, drop_fn);
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        if bridge.context.validate().is_err() {
            return c_abi_v1::STATUS_UNAVAILABLE;
        }
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        if codec_mask == 0 || (codec_mask & !0x0F) != 0 {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        }
        let codecs = codec_mask_to_set(codec_mask);
        let portable_state = Arc::new(PortableState {
            state: state_guard.disarm(),
            dispatch,
            drop_fn,
            _library: Arc::clone(&bridge._library),
        });
        let Ok(contract) =
            PortableContract::new("cordis.portable", "codec-v1", name, "1.0.0", [0u8; 32])
        else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };

        let pub_result = provide_codec_service(
            &bridge.context,
            ServiceName::from(name),
            contract,
            codecs,
            move |req: CodecRequest| {
                let portable_state = Arc::clone(&portable_state);
                Box::pin(async move {
                    let codec_byte = codec_id_to_byte(req.codec);
                    let method_bytes = req.method.as_bytes();
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::ServiceCall, || {
                        (portable_state.dispatch)(
                            portable_state.state,
                            codec_byte,
                            ffi_bytes_ptr(method_bytes),
                            method_bytes.len(),
                            ffi_bytes_ptr(&req.payload),
                            req.payload.len(),
                        )
                    })
                    .map_err(|err| PortableServiceFailure {
                        code: "cordis/stabby-panic".to_owned(),
                        message: err.to_string(),
                        receipt: None,
                    })?;

                    match PanicSafeFuture::new(BoundaryPhase::ServiceCall, dyn_fut).await {
                        Ok(AbiBytesResult::Ok { codec, payload }) => {
                            let resp_codec = match codec {
                                c_abi_v1::CODEC_RKYV => CodecId::Rkyv,
                                c_abi_v1::CODEC_CBOR => CodecId::Cbor,
                                c_abi_v1::CODEC_JSON => CodecId::Json,
                                c_abi_v1::CODEC_POSTCARD => CodecId::Postcard,
                                other => {
                                    return Err(PortableServiceFailure {
                                        code: "cordis/codec-unsupported".to_owned(),
                                        message: format!(
                                            "portable service returned unsupported codec id `{other}`"
                                        ),
                                        receipt: None,
                                    });
                                }
                            };
                            Ok(CodecResponse {
                                codec: resp_codec,
                                payload: payload.as_slice().to_vec(),
                            })
                        }
                        Ok(AbiBytesResult::Miss) => Err(PortableServiceFailure {
                            code: "cordis/miss".to_owned(),
                            message: "portable service returned miss".to_owned(),
                            receipt: None,
                        }),
                        Ok(AbiBytesResult::Err { code, message }) => Err(PortableServiceFailure {
                            code: code.as_str().to_owned(),
                            message: message.as_str().to_owned(),
                            receipt: None,
                        }),
                        Ok(AbiBytesResult::Panicked { diagnostic }) => {
                            Err(PortableServiceFailure {
                                code: "cordis/stabby-panic".to_owned(),
                                message: diagnostic.as_str().to_owned(),
                                receipt: None,
                            })
                        }
                        Err(err) => Err(PortableServiceFailure {
                            code: "cordis/stabby-panic".to_owned(),
                            message: err.to_string(),
                            receipt: None,
                        }),
                    }
                })
            },
        );

        match pub_result {
            Ok(publication) => {
                bridge.retained_publications.lock().push(Box::new(publication));
                c_abi_v1::STATUS_OK
            }
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

extern "C" fn host_call_portable_service(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    codec_mask: u8,
    method_ptr: *const u8,
    method_len: usize,
    payload_ptr: *const u8,
    payload_len: usize,
) -> DynFuture<'static, AbiBytesResult> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-host".to_owned()),
                    message: StabbyString::from("null host context".to_owned()),
                }
            });
        };
        if bridge.context.validate().is_err() {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                }
            });
        }
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-slice".to_owned()),
                    message: StabbyString::from("invalid service name slice".to_owned()),
                }
            });
        };
        let name = match std::str::from_utf8(name_bytes) {
            Ok(s) => s.to_owned(),
            Err(_) => {
                return into_bytes_future(async {
                    AbiBytesResult::Err {
                        code: StabbyString::from("cordis/invalid-utf8".to_owned()),
                        message: StabbyString::from("invalid service name UTF-8".to_owned()),
                    }
                });
            }
        };
        let Ok(method_bytes) = (unsafe { slice_from_ffi(method_ptr, method_len) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-slice".to_owned()),
                    message: StabbyString::from("invalid method name slice".to_owned()),
                }
            });
        };
        let method = match std::str::from_utf8(method_bytes) {
            Ok(s) => s.to_owned(),
            Err(_) => {
                return into_bytes_future(async {
                    AbiBytesResult::Err {
                        code: StabbyString::from("cordis/invalid-utf8".to_owned()),
                        message: StabbyString::from("invalid method name UTF-8".to_owned()),
                    }
                });
            }
        };
        let payload = match unsafe { slice_from_ffi(payload_ptr, payload_len) } {
            Ok(bytes) => bytes.to_vec(),
            Err(()) => {
                return into_bytes_future(async {
                    AbiBytesResult::Err {
                        code: StabbyString::from("cordis/invalid-slice".to_owned()),
                        message: StabbyString::from("invalid payload slice".to_owned()),
                    }
                });
            }
        };
        if codec_mask & !0x0F != 0 || codec_mask.count_ones() != 1 {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-codec".to_owned()),
                    message: StabbyString::from(
                        "codec_mask must select exactly one known codec bit".to_owned(),
                    ),
                }
            });
        }
        let codecs = codec_mask_to_set(codec_mask);
        let context = bridge.context.clone();

        into_bytes_future(async move {
            if context.validate().is_err() {
                return AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                };
            }
            let Ok(contract) = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                name.as_str(),
                "1.0.0",
                [0u8; 32],
            ) else {
                return AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-contract".to_owned()),
                    message: StabbyString::from("invalid portable contract".to_owned()),
                };
            };
            let service_name = ServiceName::from(name.clone());
            let bound = match bind_codec_service(&context, &service_name, &contract, &codecs).await
            {
                Ok(b) => b,
                Err(err) => {
                    return AbiBytesResult::Err {
                        code: StabbyString::from("cordis/service-bind".to_owned()),
                        message: StabbyString::from(err.to_string()),
                    };
                }
            };
            let negotiated = bound.codec();
            match bound.call(&method, payload).await {
                Ok(resp_bytes) => AbiBytesResult::Ok {
                    codec: codec_id_to_byte(negotiated),
                    payload: StabbyVec::from(resp_bytes.as_slice()),
                },
                Err(err) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/service-call".to_owned()),
                    message: StabbyString::from(err.to_string()),
                },
            }
        })
    }))
    .unwrap_or_else(|_| {
        into_bytes_future(async {
            AbiBytesResult::Panicked {
                diagnostic: StabbyString::from("panic in host_call_portable_service".to_owned()),
            }
        })
    })
}

extern "C" fn host_register_event_listener(
    host_data: *mut c_void,
    event_ptr: *const u8,
    event_len: usize,
    role: u8,
    flags: u8,
    state: *mut c_void,
    callback: EventCallbackFn,
    drop_fn: extern "C" fn(*mut c_void),
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut state_guard = DropGuestOnErr::new(state, drop_fn);
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        if bridge.context.validate().is_err() {
            return c_abi_v1::STATUS_UNAVAILABLE;
        }
        let Ok(event_bytes) = (unsafe { slice_from_ffi(event_ptr, event_len) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let Ok(event_name) = std::str::from_utf8(event_bytes) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let owned_state = state_guard.disarm();
        match register_wire_event_on_foreign(
            &bridge.context,
            event_name,
            role,
            flags,
            owned_state,
            callback,
            drop_fn,
            Some(Arc::clone(&bridge._library)),
        ) {
            Ok(()) => c_abi_v1::STATUS_OK,
            Err(_) => c_abi_v1::STATUS_UNAVAILABLE,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

extern "C" fn host_emit_event(
    host_data: *mut c_void,
    event_ptr: *const u8,
    event_len: usize,
    scoped: u8,
    payload_ptr: *const u8,
    payload_len: usize,
) -> DynFuture<'static, AbiStatus> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return into_status_future(async {
                AbiStatus::err("cordis/invalid-host", "null host context")
            });
        };
        if bridge.context.validate().is_err() {
            return into_status_future(async {
                AbiStatus::err("cordis/stale-generation", "plugin generation is closed")
            });
        }
        let Ok(event_bytes) = (unsafe { slice_from_ffi(event_ptr, event_len) }) else {
            return into_status_future(async {
                AbiStatus::err("cordis/invalid-slice", "invalid event name slice")
            });
        };
        let Ok(event_name) = std::str::from_utf8(event_bytes) else {
            return into_status_future(async {
                AbiStatus::err("cordis/invalid-utf8", "invalid event name UTF-8")
            });
        };
        let payload = match unsafe { slice_from_ffi(payload_ptr, payload_len) } {
            Ok(bytes) => bytes.to_vec(),
            Err(()) => {
                return into_status_future(async {
                    AbiStatus::err("cordis/invalid-slice", "invalid event payload slice")
                });
            }
        };
        let context = bridge.context.clone();
        let event_name = event_name.to_owned();
        let is_scoped = scoped != 0;
        into_status_future(async move {
            let routing = if is_scoped {
                match context.event_scope() {
                    Ok(scope) => Routing::Scoped(scope),
                    Err(_) => {
                        return AbiStatus::err(
                            "cordis/stale-generation",
                            "plugin generation is closed",
                        );
                    }
                }
            } else {
                Routing::Unscoped
            };
            match context
                .emit_routed::<BridgedEmitEvent>(routing, (event_name, payload))
                .await
            {
                Ok(()) => AbiStatus::Ok,
                Err(crate::ForeignHandleError::StaleGeneration) => {
                    AbiStatus::err("cordis/stale-generation", "plugin generation is closed")
                }
                Err(e) => AbiStatus::err("cordis/event-emit", e.to_string()),
            }
        })
    }))
    .unwrap_or_else(|_| {
        into_status_future(async { AbiStatus::panicked("panic in host_emit_event") })
    })
}

extern "C" fn host_query_event(
    host_data: *mut c_void,
    event_ptr: *const u8,
    event_len: usize,
    scoped: u8,
    payload_ptr: *const u8,
    payload_len: usize,
) -> DynFuture<'static, AbiBytesResult> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-host".to_owned()),
                    message: StabbyString::from("null host_data in host_query_event".to_owned()),
                }
            });
        };
        if bridge.context.validate().is_err() {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                }
            });
        }
        let Ok(event_bytes) = (unsafe { slice_from_ffi(event_ptr, event_len) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-argument".to_owned()),
                    message: StabbyString::from("invalid event name slice in host_query_event".to_owned()),
                }
            });
        };
        let Ok(event_name) = std::str::from_utf8(event_bytes) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-utf8".to_owned()),
                    message: StabbyString::from("event name is not valid UTF-8".to_owned()),
                }
            });
        };
        let payload = match unsafe { slice_from_ffi(payload_ptr, payload_len) } {
            Ok(bytes) => bytes.to_vec(),
            Err(()) => {
                return into_bytes_future(async {
                    AbiBytesResult::Err {
                        code: StabbyString::from("cordis/invalid-argument".to_owned()),
                        message: StabbyString::from("invalid payload slice in host_query_event".to_owned()),
                    }
                });
            }
        };
        let context = bridge.context.clone();
        let event_name = event_name.to_owned();
        let is_scoped = scoped != 0;
        into_bytes_future(async move {
            let routing = if is_scoped {
                match context.event_scope() {
                    Ok(scope) => Routing::Scoped(scope),
                    Err(_) => {
                        return AbiBytesResult::Err {
                            code: StabbyString::from("cordis/stale-generation".to_owned()),
                            message: StabbyString::from("plugin generation is closed".to_owned()),
                        };
                    }
                }
            } else {
                Routing::Unscoped
            };
            match context
                .query_routed::<BridgedQueryEvent>(routing, (event_name, payload))
                .await
            {
                Ok(QueryOutcome::Answer(bytes)) => AbiBytesResult::Ok {
                    codec: c_abi_v1::CODEC_JSON,
                    payload: StabbyVec::from(bytes.as_slice()),
                },
                Ok(QueryOutcome::Miss) => AbiBytesResult::Miss,
                Err(crate::ForeignHandleError::StaleGeneration) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                },
                Err(e) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/event-query".to_owned()),
                    message: StabbyString::from(e.to_string()),
                },
            }
        })
    }))
    .unwrap_or_else(|_| {
        into_bytes_future(async {
            AbiBytesResult::Panicked {
                diagnostic: StabbyString::from("panic in host_query_event".to_owned()),
            }
        })
    })
}

extern "C" fn host_waterfall_event(
    host_data: *mut c_void,
    event_ptr: *const u8,
    event_len: usize,
    scoped: u8,
    payload_ptr: *const u8,
    payload_len: usize,
) -> DynFuture<'static, AbiBytesResult> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-host".to_owned()),
                    message: StabbyString::from("null host context".to_owned()),
                }
            });
        };
        if bridge.context.validate().is_err() {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                }
            });
        }
        let Ok(event_bytes) = (unsafe { slice_from_ffi(event_ptr, event_len) }) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-slice".to_owned()),
                    message: StabbyString::from("invalid event name slice".to_owned()),
                }
            });
        };
        let Ok(event_name) = std::str::from_utf8(event_bytes) else {
            return into_bytes_future(async {
                AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-utf8".to_owned()),
                    message: StabbyString::from("invalid event name UTF-8".to_owned()),
                }
            });
        };
        let payload = match unsafe { slice_from_ffi(payload_ptr, payload_len) } {
            Ok(bytes) => bytes.to_vec(),
            Err(()) => {
                return into_bytes_future(async {
                    AbiBytesResult::Err {
                        code: StabbyString::from("cordis/invalid-slice".to_owned()),
                        message: StabbyString::from("invalid event payload slice".to_owned()),
                    }
                });
            }
        };
        let context = bridge.context.clone();
        let event_name = event_name.to_owned();
        let is_scoped = scoped != 0;
        into_bytes_future(async move {
            let routing = if is_scoped {
                match context.event_scope() {
                    Ok(scope) => Routing::Scoped(scope),
                    Err(_) => {
                        return AbiBytesResult::Err {
                            code: StabbyString::from("cordis/stale-generation".to_owned()),
                            message: StabbyString::from("plugin generation is closed".to_owned()),
                        };
                    }
                }
            } else {
                Routing::Unscoped
            };
            match context
                .waterfall_identity_routed::<BridgedWaterfallEvent>(routing, (event_name, payload))
                .await
            {
                Ok(out) => AbiBytesResult::Ok {
                    codec: c_abi_v1::CODEC_JSON,
                    payload: StabbyVec::from(out.0.as_slice()),
                },
                Err(crate::ForeignHandleError::StaleGeneration) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                },
                Err(e) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/event-waterfall".to_owned()),
                    message: StabbyString::from(e.to_string()),
                },
            }
        })
    }))
    .unwrap_or_else(|_| {
        into_bytes_future(async {
            AbiBytesResult::Panicked {
                diagnostic: StabbyString::from("panic in host_waterfall_event".to_owned()),
            }
        })
    })
}

extern "C" fn host_clone_host(host_data: *mut c_void) -> *mut c_void {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ptr = host_data as *const StabbyHostBridge;
        if ptr.is_null() || !ptr.is_aligned() {
            return std::ptr::null_mut();
        }
        // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`.
        unsafe {
            Arc::increment_strong_count(ptr);
        }
        host_data
    }))
    .unwrap_or(std::ptr::null_mut())
}

extern "C" fn host_drop_host(host_data: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ptr = host_data as *const StabbyHostBridge;
        if ptr.is_null() || !ptr.is_aligned() {
            return;
        }
        // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`.
        unsafe {
            drop(Arc::from_raw(ptr));
        }
    }));
}

extern "C" fn host_caller_plugin_id(host_data: *mut c_void) -> AbiBytesResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiBytesResult::Miss;
        };
        // Fail-closed until an active caller-attributed service frame is mounted.
        AbiBytesResult::Miss
    }))
    .unwrap_or(AbiBytesResult::Miss)
}

extern "C" fn host_caller_has_permission(
    host_data: *mut c_void,
    perm_ptr: *const u8,
    perm_len: usize,
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return 0;
        };
        let Ok(perm_bytes) = (unsafe { slice_from_ffi(perm_ptr, perm_len) }) else {
            return 0;
        };
        let Ok(perm) = std::str::from_utf8(perm_bytes) else {
            return 0;
        };
        if perm.is_empty() {
            return 0;
        }
        // Fail-closed outside an authenticated caller-attributed frame.
        0
    }))
    .unwrap_or(0)
}

extern "C" fn host_container_dir(host_data: *mut c_void, _kind: u8) -> AbiBytesResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiBytesResult::Miss;
        };
        // Fail-closed unless a scoped container directory is explicitly mounted.
        AbiBytesResult::Miss
    }))
    .unwrap_or(AbiBytesResult::Miss)
}

static STABBY_HOST_VTABLE: AbiHostVtable = AbiHostVtable {
    register_effect: host_register_effect,
    register_async_effect: host_register_async_effect,
    spawn_task: host_spawn_task,
    provide_native_service: host_provide_native_service,
    lookup_native_service: host_lookup_native_service,
    provide_portable_service: host_provide_portable_service,
    call_portable_service: host_call_portable_service,
    register_event_listener: host_register_event_listener,
    emit_event: host_emit_event,
    query_event: host_query_event,
    waterfall_event: host_waterfall_event,
    clone_host: host_clone_host,
    drop_host: host_drop_host,
    caller_plugin_id: host_caller_plugin_id,
    caller_has_permission: host_caller_has_permission,
    container_dir: host_container_dir,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use cordis_core::Context as CoreContext;

    extern "C" fn noop_prepare(_cfg_ptr: *const u8, _cfg_len: usize) -> AbiStatus {
        AbiStatus::Ok
    }

    extern "C" fn noop_apply(
        _host: AbiHostContext,
        _cfg_ptr: *const u8,
        _cfg_len: usize,
    ) -> DynFuture<'static, AbiStatus> {
        into_status_future(async { AbiStatus::Ok })
    }

    struct CaptureExecutor(Arc<Mutex<Option<ForeignContext>>>);

    impl PluginExecutor for CaptureExecutor {
        type Config = ();
        type Definition = ();
        type Instance = CaptureInstance;
        type Error = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<CaptureInstance, Infallible>> {
            let slot = Arc::clone(&self.0);
            Box::pin(async move { Ok(CaptureInstance(slot)) })
        }
    }

    struct CaptureInstance(Arc<Mutex<Option<ForeignContext>>>);

    impl ForeignInstance for CaptureInstance {
        type Error = Infallible;

        fn activate(
            &mut self,
            context: ForeignContext,
        ) -> ExecutorFuture<'_, Result<(), Infallible>> {
            *self.0.lock() = Some(context);
            Box::pin(async { Ok(()) })
        }

        fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn host_call_portable_service_rejects_invalid_codec_masks() {
        let root = CoreContext::new();
        let captured = Arc::new(Mutex::new(None));
        let plugin = ForeignPlugin::new(
            "test.stabby.invalid_codec_mask",
            Arc::new(CaptureExecutor(Arc::clone(&captured))),
        );
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let handle = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = captured.lock().take().expect("captured ForeignContext");

        let dummy_library = Arc::new(StabbyLoadedLibrary {
            descriptor: AbiPluginDescriptor {
                abi_version: ABI_VERSION,
                name: StabbyString::from("test.dummy".to_owned()),
                inject: StabbyVec::new(),
                prepare: noop_prepare,
                apply: noop_apply,
            },
            library: None,
            staged: None,
            policy: StabbyUnloadPolicy::RetainMapping,
            path: PathBuf::new(),
        });
        let scope = HostAsyncScope::bind(&context).expect("bind host async scope");
        let bridge = Arc::new(StabbyHostBridge {
            context,
            scope,
            native_abi_table: Arc::new(NativeAbiTable::new()),
            shared_bridge: None,
            retained_publications: Arc::new(Mutex::new(Vec::new())),
            lib_keepalive_registered: Mutex::new(false),
            _library: dummy_library,
        });

        let host_data = Arc::as_ptr(&bridge) as *mut c_void;
        let service_name = b"test.service";
        let method = b"echo";
        let payload = b"{}";

        for invalid_mask in [0u8, 0b0000_0011, 0b0000_0110, 0b0000_1111, 0b0001_0000, 0b0001_0001] {
            let fut = host_call_portable_service(
                host_data,
                service_name.as_ptr(),
                service_name.len(),
                invalid_mask,
                method.as_ptr(),
                method.len(),
                payload.as_ptr(),
                payload.len(),
            );
            let result = fut.await;
            match result {
                AbiBytesResult::Err { code, .. } => {
                    assert_eq!(
                        code.as_str(),
                        "cordis/invalid-codec",
                        "mask {invalid_mask:#04x} should return cordis/invalid-codec"
                    );
                }
                other => panic!(
                    "expected AbiBytesResult::Err for mask {invalid_mask:#04x}, got {other:?}"
                ),
            }
        }

        drop(bridge);
        handle.dispose().await.unwrap();
    }

    extern "C" fn noop_drop_state(_state: *mut c_void) {}

    extern "C" fn echo_portable_dispatch(
        _state: *mut c_void,
        codec: u8,
        method_ptr: *const u8,
        method_len: usize,
        payload_ptr: *const u8,
        payload_len: usize,
    ) -> DynFuture<'static, AbiBytesResult> {
        let method = unsafe { slice_from_ffi(method_ptr, method_len) }
            .ok()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
            .to_owned();
        let payload = unsafe { slice_from_ffi(payload_ptr, payload_len) }
            .map(|b| b.to_vec())
            .unwrap_or_default();
        into_bytes_future(async move {
            let mut out = format!("{method}:").into_bytes();
            out.extend_from_slice(&payload);
            AbiBytesResult::Ok {
                codec,
                payload: StabbyVec::from(out.as_slice()),
            }
        })
    }

    extern "C" fn portable_roundtrip_apply(
        host: AbiHostContext,
        _cfg_ptr: *const u8,
        _cfg_len: usize,
    ) -> DynFuture<'static, AbiStatus> {
        let svc_name = b"test.stabby.echo";
        let method = b"ping";
        let payload = br#"{"msg":"hello"}"#;
        let json_mask: u8 = 1 << 2;

        let vtable = unsafe { &*host.vtable };
        let provide_status = (vtable.provide_portable_service)(
            host.host_data,
            svc_name.as_ptr(),
            svc_name.len(),
            json_mask,
            std::ptr::null_mut(),
            echo_portable_dispatch,
            noop_drop_state,
        );
        if provide_status != c_abi_v1::STATUS_OK {
            return into_status_future(async move {
                AbiStatus::err(
                    "test/provide-failed",
                    format!("provide_portable_service returned status {provide_status}"),
                )
            });
        }

        let call_fut = (vtable.call_portable_service)(
            host.host_data,
            svc_name.as_ptr(),
            svc_name.len(),
            json_mask,
            method.as_ptr(),
            method.len(),
            payload.as_ptr(),
            payload.len(),
        );

        into_status_future(async move {
            match call_fut.await {
                AbiBytesResult::Ok { codec, payload } => {
                    if codec != c_abi_v1::CODEC_JSON {
                        return AbiStatus::err(
                            "test/bad-codec",
                            format!("expected JSON codec, got {codec}"),
                        );
                    }
                    let expected = br#"ping:{"msg":"hello"}"#;
                    if payload.as_slice() != expected {
                        return AbiStatus::err(
                            "test/bad-payload",
                            format!(
                                "unexpected payload: {}",
                                String::from_utf8_lossy(payload.as_slice())
                            ),
                        );
                    }
                    AbiStatus::Ok
                }
                other => AbiStatus::err(
                    "test/call-failed",
                    format!("expected AbiBytesResult::Ok, got {other:?}"),
                ),
            }
        })
    }

    #[tokio::test]
    async fn stabby_instance_portable_service_provide_and_call_roundtrip() {
        let executor = Arc::new(StabbyExecutor {
            library: Arc::new(StabbyLoadedLibrary {
                descriptor: AbiPluginDescriptor {
                    abi_version: ABI_VERSION,
                    name: StabbyString::from("test.stabby.portable_roundtrip".to_owned()),
                    inject: StabbyVec::new(),
                    prepare: noop_prepare,
                    apply: portable_roundtrip_apply,
                },
                library: None,
                staged: None,
                policy: StabbyUnloadPolicy::RetainMapping,
                path: PathBuf::new(),
            }),
            native_abi_table: Arc::new(NativeAbiTable::new()),
        });

        let root = CoreContext::new();
        let prepared = executor
            .prepare_plugin(serde_json::json!({}))
            .expect("prepare stabby portable roundtrip plugin");
        let handle = root
            .spawn(prepared)
            .await
            .expect("stabby portable service provide + call roundtrip must succeed");
        handle.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn host_provide_portable_service_rejects_invalid_codec_masks() {
        let root = CoreContext::new();
        let captured = Arc::new(Mutex::new(None));
        let plugin = ForeignPlugin::new(
            "test.stabby.provide_invalid_codec_mask",
            Arc::new(CaptureExecutor(Arc::clone(&captured))),
        );
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let handle = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = captured.lock().take().expect("captured ForeignContext");
        let _ = context.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );

        let dummy_library = Arc::new(StabbyLoadedLibrary {
            descriptor: AbiPluginDescriptor {
                abi_version: ABI_VERSION,
                name: StabbyString::from("test.dummy.provide".to_owned()),
                inject: StabbyVec::new(),
                prepare: noop_prepare,
                apply: noop_apply,
            },
            library: None,
            staged: None,
            policy: StabbyUnloadPolicy::RetainMapping,
            path: PathBuf::new(),
        });
        let scope = HostAsyncScope::bind(&context).expect("bind host async scope");
        let bridge = Arc::new(StabbyHostBridge {
            context,
            scope,
            native_abi_table: Arc::new(NativeAbiTable::new()),
            shared_bridge: None,
            retained_publications: Arc::new(Mutex::new(Vec::new())),
            lib_keepalive_registered: Mutex::new(false),
            _library: dummy_library,
        });

        let host_data = Arc::as_ptr(&bridge) as *mut c_void;
        let service_name = b"test.service.invalid_mask";

        for invalid_mask in [0u8, 0x10, 0x11, 0x80, 0xFF] {
            let status = host_provide_portable_service(
                host_data,
                service_name.as_ptr(),
                service_name.len(),
                invalid_mask,
                std::ptr::null_mut(),
                echo_portable_dispatch,
                noop_drop_state,
            );
            assert_eq!(
                status,
                c_abi_v1::STATUS_INVALID_ARGUMENT,
                "mask {invalid_mask:#04x} should return STATUS_INVALID_ARGUMENT"
            );
        }

        drop(bridge);
        handle.dispose().await.unwrap();
    }
}
