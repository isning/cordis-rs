//! Dynamic `cdylib` plugin executor backed by `stabby` v4 runtime ABI layout
//! verification, host-driven [`AbiFuture`] polling, atomic multi-lane service
//! publication (including in-place `BridgedPublicationOps::set`), direct
//! per-`EventName` wire-bucket routing, Root-Context-scoped 64-shard
//! generational `around` continuation slab, and FFI panic containment.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::c_void;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};

use cordis_core::event::{
    ListenerRegistration, Next as CoreNext, OpaqueWirePayload, QueryOutcome, Routing, WireBytes,
    WireEvent, around, mapper, observer, responder,
};
use cordis_core::logger::Level as CoreLogLevel;
use cordis_core::observation::RuntimeObservation;
use cordis_core::service::{
    MultiLaneControlError, MultiLanePayload, Service as CoreService, ServiceName,
    ServicePublication, ServicePublishError,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::{FsAccessMode, PluginAuthority};
use cordis_permissions::{validate_identifier_256, validate_semver_version};

const KNOWN_LISTENER_FLAGS: u8 = 0x07;

#[inline]
fn abi_future_with_optional_lease<T, F>(
    waker_lease: Option<Arc<dyn Any + Send + Sync>>,
    future: F,
) -> AbiFuture<T>
where
    T: Send + 'static + cordis_plugin_abi::stabby_v1::stabby::IStable,
    F: Future<Output = AbiOutcome<T>> + Send + 'static,
{
    match waker_lease {
        Some(lease) => AbiFuture::new_with_waker_lease(future, lease),
        None => AbiFuture::new(future),
    }
}
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::core_bridge::{
    BridgedPublicationHandle, BridgedPublicationOps, CallPortableRequest, NativeBridgeOps,
    NativeBridgeService, ProvideServiceRequest, ROLE_AROUND, ROLE_MAPPER, ROLE_OBSERVER,
    ROLE_RESPONDER, RegisterEventRequest, RegisterWirePrefixRequest, WireStreamRxOps,
};
use cordis_plugin_abi::ffi_util::{ffi_guard, ffi_guard_with};
use cordis_plugin_abi::stabby_v1::{
    ABI_FLAG_SAFE_UNLOAD, ABI_VERSION, AbiAroundNext, AbiBytes, AbiContainerDirKind, AbiEnvelope,
    AbiError, AbiFuture, AbiHandleKind, AbiHostContext, AbiHostVtable, AbiNativeServiceLane,
    AbiNativeServiceLease, AbiOutcome, AbiOwnedPtr, AbiPluginDescriptor, AbiPortableServiceEntry,
    AbiPortableServiceLane, AbiProvideServiceRequest, AbiRealmMapping, AbiStatusCode, AbiStr,
    AbiStreamPair, AbiTypeReport, CodecMask, ContractFingerprint, ENTRY_REPORT_SYMBOL,
    ENTRY_SYMBOL, EventCallbackFn, PluginEntryFn, PluginEntryReportFn, PortableDispatchFn,
    PortableServiceObserverFn, STABBY_ABI_VERSION_STR, WireCodec, WirePrefixCallbackFn,
    is_type_report_compatible, stabby::IStable, stabby::option::Option as StabbyOption,
    stabby::vec::Vec as StabbyVec,
};
use cordis_plugin_abi::v1::{
    BoundaryLimits, ContainerDirKind, ContainerDirs, IntoBoundedString, LogLevel,
};
use parking_lot::Mutex;
use thiserror::Error;

use crate::library_staging::{
    LoadedNativeLibraryHandle, NativeUnloadPolicy, StagePolicy, StagedFileLease,
};
use crate::runtime_store::PreloadedRuntime;
use cordis_foreign::async_boundary::{
    BoundaryError, BoundaryPhase, HostAsyncScope, PanicSafeFuture, catch_boundary_panic,
};
use cordis_foreign::authority::{
    DescriptorPermissionError, check_domain_authority_capability,
    check_scoped_authority_capability, current_host_caller_authority, default_restricted_authority,
    enter_host_caller_authority, validate_descriptor_permissions_json, with_host_caller_authority,
};
use cordis_foreign::dual_lane::{
    CodecCacheTarget, CodecId, CodecRequest, CodecResponse, CodecSet, ExecutorCleanupError,
    MAX_EVENT_PAYLOAD_BYTES, MAX_HOST_HANDLES_PER_PLUGIN, MAX_PORTABLE_PAYLOAD_BYTES,
    MultiLanePublicationGuard, NativeAbiContract, NativeAbiTable, PortableCodecCache,
    bind_codec_service, default_portable_contract, listener_options_from_flags,
    make_codec_portable_endpoint,
};
use cordis_foreign::error_map::{
    core_psf, map_boundary_error, map_codec_service_error, map_foreign_event_registration_error,
    map_foreign_handle_error, map_foreign_wire_dispatch_error, map_multi_lane_control_error,
    map_multi_lane_publish_error, map_multi_lane_set_error, map_native_abi_error,
    map_portable_capability_error, map_portable_service_error, map_root_service_init_error,
    map_stream_error, try_wire_codec,
};
use cordis_foreign::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use cordis_foreign::stream::{CordisStreamLimits, CoreStreamAnchor, HostStreamRegistry};

pub use cordis_plugin_abi::stabby_v1::StabbyPluginEntry;

/// Configuration options for loading a `stabby` v4 dynamic library plugin.
#[derive(Clone, Debug, Default)]
pub struct StabbyLoadOptions {
    /// Unload policy (`dlclose` vs retain mapping). Defaults to
    /// [`NativeUnloadPolicy::RetainMapping`].
    pub unload_policy: NativeUnloadPolicy,
    /// Library staging policy (`StageCopy` vs `DirectImmutable`). Defaults to
    /// [`StagePolicy::StageCopy`].
    pub stage_policy: StagePolicy,
    /// Optional shared [`Arc<PreloadedRuntime>`] lease kept mapped for the
    /// lifetime of the loaded dynamic library.
    pub preloaded_runtime: Option<Arc<PreloadedRuntime>>,
}

impl StabbyLoadOptions {
    /// Creates default load options (`RetainMapping`, `StageCopy`, `None`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            unload_policy: NativeUnloadPolicy::RetainMapping,
            stage_policy: StagePolicy::StageCopy,
            preloaded_runtime: None,
        }
    }

    /// Sets the unload policy.
    #[must_use]
    pub const fn with_unload_policy(mut self, unload_policy: NativeUnloadPolicy) -> Self {
        self.unload_policy = unload_policy;
        self
    }

    /// Sets the staging policy.
    #[must_use]
    pub const fn with_stage_policy(mut self, stage_policy: StagePolicy) -> Self {
        self.stage_policy = stage_policy;
        self
    }

    /// Attaches an optional preloaded shared runtime lease.
    #[must_use]
    pub fn with_preloaded_runtime(
        mut self,
        preloaded_runtime: impl Into<Option<Arc<PreloadedRuntime>>>,
    ) -> Self {
        self.preloaded_runtime = preloaded_runtime.into();
        self
    }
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
    /// Layout report verification failed (incompatible ABI, missing symbol, or
    /// corrupted library).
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
    /// The plugin panicked while returning its descriptor or activating.
    #[error("cdylib panicked during {phase}: {diagnostic}")]
    PluginPanicked {
        /// Lifecycle phase where the panic was caught.
        phase: BoundaryPhase,
        /// Normalized panic payload message.
        diagnostic: String,
    },
    /// Configuration serialization or descriptor metadata validation failed.
    #[error("invalid plugin config: {0}")]
    InvalidConfig(String),
    /// The plugin returned a structured error from `prepare`, `descriptor`, or `apply`.
    #[error("plugin failed ({code}): {message}")]
    PluginFailed {
        /// Machine-readable error code.
        code: String,
        /// Human-readable error message.
        message: String,
    },
    /// Cleanup during instance teardown failed (`AP-63`).
    #[error(transparent)]
    Cleanup(#[from] ExecutorCleanupError),
    /// Underlying async boundary error.
    #[error(transparent)]
    Boundary(#[from] BoundaryError),
}

enum StabbyLibraryBacking {
    Native(LoadedNativeLibraryHandle),
    #[cfg(test)]
    InProcess {
        policy: NativeUnloadPolicy,
    },
}

impl StabbyLibraryBacking {
    fn unload_policy(&self) -> NativeUnloadPolicy {
        match self {
            Self::Native(handle) => handle.unload_policy(),
            #[cfg(test)]
            Self::InProcess { policy } => *policy,
        }
    }

    fn staged_lease(&self) -> Option<&Arc<StagedFileLease>> {
        match self {
            Self::Native(handle) => Some(handle.lease()),
            #[cfg(test)]
            Self::InProcess { .. } => None,
        }
    }

    fn preloaded_runtime(&self) -> Option<&Arc<PreloadedRuntime>> {
        match self {
            Self::Native(handle) => handle.preloaded_runtime(),
            #[cfg(test)]
            Self::InProcess { .. } => None,
        }
    }
}

struct StabbyLoadedLibrary {
    // Drop order matters:
    // 1. `entry` and `descriptor` drop BEFORE `backing` so any `cdylib`-owned
    //    `AbiStr` / `StabbyVec` buffers free while the library remains mapped.
    // 2. `backing` (`LoadedNativeLibraryHandle`) drops last.
    entry: StabbyPluginEntry,
    descriptor: AbiPluginDescriptor,
    backing: StabbyLibraryBacking,
    path: PathBuf,
}

// SAFETY: `StabbyPluginEntry` and `AbiPluginDescriptor` contain function
// pointers into `backing`, which remains mapped for the lifetime of
// `StabbyLoadedLibrary`.
unsafe impl Send for StabbyLoadedLibrary {}
unsafe impl Sync for StabbyLoadedLibrary {}

/// Lease-guarded wrapper keeping a guest `StabbyLoadedLibrary` mapped until
/// `AbiBytes::drop` has finished executing any guest-owned buffer destructor.
pub struct HostOwnedAbiBytes {
    // `bytes` drops FIRST, then `_library_lease` drops SECOND.
    bytes: AbiBytes,
    _library_lease: Option<Arc<StabbyLoadedLibrary>>,
}

impl HostOwnedAbiBytes {
    #[inline]
    fn from_guest(bytes: AbiBytes, library_lease: Option<Arc<StabbyLoadedLibrary>>) -> Self {
        let bytes = if library_lease.is_some() {
            bytes
        } else {
            bytes.ensure_host_owned()
        };
        Self {
            bytes,
            _library_lease: library_lease,
        }
    }

    /// Borrows the underlying bytes without copying.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// Length of the byte payload.
    #[inline]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns `true` if the byte payload is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Returns `true` if the backing buffer pointer is 16-byte aligned.
    #[inline]
    pub fn is_aligned_16(&self) -> bool {
        (self.bytes.as_slice().as_ptr() as usize).is_multiple_of(16)
    }

    /// Wraps this lease-guarded buffer into [`WireBytes::Owned`] without copying.
    #[inline]
    pub fn into_wire_bytes(self) -> WireBytes {
        WireBytes::Owned(Arc::new(self))
    }
}

impl AsRef<[u8]> for HostOwnedAbiBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

impl std::ops::Deref for HostOwnedAbiBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.bytes.as_slice()
    }
}

fn validate_descriptor_structure(descriptor: &AbiPluginDescriptor) -> Result<(), StabbyLoadError> {
    validate_identifier_256(descriptor.name.as_str()).map_err(|reason| {
        StabbyLoadError::InvalidConfig(format!("invalid plugin name in descriptor: {reason}"))
    })?;
    validate_semver_version(descriptor.version.as_str()).map_err(|reason| {
        StabbyLoadError::InvalidConfig(format!("invalid plugin version in descriptor: {reason}"))
    })?;
    for dep in descriptor.inject.as_slice() {
        validate_identifier_256(dep.as_str()).map_err(|reason| {
            StabbyLoadError::InvalidConfig(format!("invalid inject entry in descriptor: {reason}"))
        })?;
    }
    if let Some(perms) = Option::<AbiStr>::from(descriptor.permissions.clone()) {
        if perms.as_str().trim().is_empty() {
            return Err(StabbyLoadError::InvalidConfig(
                "descriptor permissions Some(\"\") sentinel is invalid; use StabbyOption::None()"
                    .into(),
            ));
        }
        if perms.len() > BoundaryLimits::DEFAULT.max_error_message_bytes {
            return Err(StabbyLoadError::InvalidConfig(format!(
                "descriptor permissions JSON ({} bytes) exceeds 64 KiB limit",
                perms.len()
            )));
        }
    }
    if let Some(locales) = Option::<AbiStr>::from(descriptor.locales.clone())
        && locales.as_str().trim().is_empty()
    {
        return Err(StabbyLoadError::InvalidConfig(
            "descriptor locales Some(\"\") sentinel is invalid; use StabbyOption::None()".into(),
        ));
    }
    Ok(())
}

/// Prepared definition retained by Cordis for one `StabbyExecutor` Fiber.
#[derive(Clone, Debug)]
pub struct StabbyDefinition {
    config_json: Vec<u8>,
}

/// Executor that loads a native Rust `cdylib` verified by `stabby` v4 layout
/// reports and mounts it as a real `cordis-core` `Fiber`.
pub struct StabbyExecutor {
    library: Arc<StabbyLoadedLibrary>,
    native_abi_table: Arc<NativeAbiTable>,
    authority: Arc<PluginAuthority>,
}

impl StabbyExecutor {
    /// Synchronously stages, `dlopen`s, and ABI-verifies a `stabby` v4 `cdylib`
    /// from `path` using [`StabbyLoadOptions`].
    pub fn load(
        path: impl AsRef<Path>,
        options: StabbyLoadOptions,
    ) -> Result<Self, StabbyLoadError> {
        let display_path = path.as_ref().to_path_buf();
        let lease = crate::library_staging::stage_dynamic_library_lease(
            &display_path,
            options.stage_policy,
        )?;
        // Hold conservative `RetainMapping` during load until descriptor flags
        // have been inspected and `effective_for_flags` is resolved.
        let handle = LoadedNativeLibraryHandle::load_from_lease(
            lease,
            NativeUnloadPolicy::RetainMapping,
            options.preloaded_runtime,
        )
        .map_err(|err| StabbyLoadError::LibraryLoad {
            path: display_path.clone(),
            detail: err.to_string(),
        })?;
        Self::load_from_handle(display_path, handle, options.unload_policy)
    }

    /// Asynchronous variant of [`Self::load`].
    pub async fn load_async(
        path: impl AsRef<Path>,
        options: StabbyLoadOptions,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let path_for_err = path_buf.clone();
        tokio::task::spawn_blocking(move || Self::load(&path_buf, options))
            .await
            .map_err(|err| StabbyLoadError::LibraryLoad {
                path: path_for_err,
                detail: format!("blocking load task failed: {err}"),
            })?
    }

    /// Synchronously `dlopen`s and ABI-verifies a `stabby` v4 `cdylib` from an
    /// already-staged [`Arc<StagedFileLease>`] using [`StabbyLoadOptions`].
    pub fn load_from_lease(
        lease: Arc<StagedFileLease>,
        options: StabbyLoadOptions,
    ) -> Result<Self, StabbyLoadError> {
        let display_path = lease.path().to_path_buf();
        let handle = LoadedNativeLibraryHandle::load_from_lease(
            lease,
            NativeUnloadPolicy::RetainMapping,
            options.preloaded_runtime,
        )
        .map_err(|err| StabbyLoadError::LibraryLoad {
            path: display_path.clone(),
            detail: err.to_string(),
        })?;
        Self::load_from_handle(display_path, handle, options.unload_policy)
    }

    /// Asynchronous variant of [`Self::load_from_lease`].
    pub async fn load_from_lease_async(
        lease: Arc<StagedFileLease>,
        options: StabbyLoadOptions,
    ) -> Result<Self, StabbyLoadError> {
        let path_for_err = lease.path().to_path_buf();
        tokio::task::spawn_blocking(move || Self::load_from_lease(lease, options))
            .await
            .map_err(|err| StabbyLoadError::LibraryLoad {
                path: path_for_err,
                detail: format!("blocking load task failed: {err}"),
            })?
    }

    fn load_from_handle(
        path_buf: PathBuf,
        mut handle: LoadedNativeLibraryHandle,
        requested_policy: NativeUnloadPolicy,
    ) -> Result<Self, StabbyLoadError> {
        let report_symbol_name = String::from_utf8_lossy(ENTRY_REPORT_SYMBOL).into_owned();
        let report_fn: PluginEntryReportFn = unsafe {
            *handle
                .library()
                .get::<PluginEntryReportFn>(ENTRY_REPORT_SYMBOL)
                .map_err(|err| StabbyLoadError::AbiCanaryMismatch {
                    path: path_buf.clone(),
                    symbol: report_symbol_name.clone(),
                    detail: err.to_string(),
                })?
        };
        let actual_report = catch_boundary_panic(BoundaryPhase::Apply, || report_fn()).map_err(
            |err| match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            },
        )?;
        let expected_report = <PluginEntryFn as IStable>::REPORT;
        if !is_type_report_compatible(expected_report, actual_report) {
            return Err(StabbyLoadError::AbiCanaryMismatch {
                path: path_buf,
                symbol: report_symbol_name,
                detail: format!(
                    "incompatible stabby TypeReport for `{}` (expected {}, found {})",
                    expected_report.name, expected_report, actual_report
                ),
            });
        }

        let entry_symbol_name = String::from_utf8_lossy(ENTRY_SYMBOL).into_owned();
        let entry_fn: PluginEntryFn = unsafe {
            *handle
                .library()
                .get::<PluginEntryFn>(ENTRY_SYMBOL)
                .map_err(|err| StabbyLoadError::AbiCanaryMismatch {
                    path: path_buf.clone(),
                    symbol: entry_symbol_name,
                    detail: err.to_string(),
                })?
        };

        let entry_outcome = catch_boundary_panic(BoundaryPhase::Apply, || entry_fn(ABI_VERSION))
            .map_err(|err| match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            })?;

        let entry = match entry_outcome {
            AbiOutcome::Ok(e) => e,
            AbiOutcome::Err(err) => {
                let code = err.code.as_str().into_bounded_string();
                let message = err.message.as_str().into_bounded_string();
                return Err(StabbyLoadError::PluginFailed { code, message });
            }
            AbiOutcome::Panicked(diag) => {
                let diagnostic = diag.as_str().into_bounded_string();
                return Err(StabbyLoadError::PluginPanicked {
                    phase: BoundaryPhase::Apply,
                    diagnostic,
                });
            }
        };

        if entry.abi_version != ABI_VERSION {
            return Err(StabbyLoadError::AbiVersionMismatch {
                path: path_buf,
                expected: ABI_VERSION,
                found: entry.abi_version,
            });
        }

        let desc_outcome = catch_boundary_panic(BoundaryPhase::Apply, || (entry.descriptor)())
            .map_err(|err| match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            })?;

        let descriptor = match desc_outcome {
            AbiOutcome::Ok(desc) => desc,
            AbiOutcome::Err(err) => {
                let code = err.code.as_str().into_bounded_string();
                let message = err.message.as_str().into_bounded_string();
                return Err(StabbyLoadError::PluginFailed { code, message });
            }
            AbiOutcome::Panicked(diag) => {
                let diagnostic = diag.as_str().into_bounded_string();
                return Err(StabbyLoadError::PluginPanicked {
                    phase: BoundaryPhase::Apply,
                    diagnostic,
                });
            }
        };

        validate_descriptor_structure(&descriptor)?;
        let effective_policy = requested_policy.effective_for_flags(descriptor.flags);
        handle.set_unload_policy(effective_policy);

        let default_authority = default_restricted_authority(descriptor.name.as_str());
        Ok(Self {
            library: Arc::new(StabbyLoadedLibrary {
                entry,
                descriptor,
                backing: StabbyLibraryBacking::Native(handle),
                path: path_buf,
            }),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            authority: default_authority,
        })
    }

    /// Attaches a shared [`NativeAbiTable`] so static Rust plugins and multiple
    /// `cdylib` plugins share zero-serialization `NativeAbi` service lookup.
    #[must_use]
    pub fn with_native_abi_table(mut self, table: Arc<NativeAbiTable>) -> Self {
        self.native_abi_table = table;
        self
    }

    /// Overrides the fail-closed [`PluginAuthority`] for `caller_plugin_id`,
    /// `caller_has_permission`, and `container_dir` hostcalls (`AP-70`).
    #[must_use]
    pub fn with_authority(mut self, authority: Arc<PluginAuthority>) -> Self {
        self.authority = authority;
        self
    }

    /// Attaches scoped [`ContainerDirs`] for `container_dir` hostcalls (`AP-70`).
    #[must_use]
    pub fn with_container_dirs(mut self, container_dirs: ContainerDirs) -> Self {
        self.authority = Arc::new(self.authority.with_container_dirs(Some(container_dirs)));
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

    /// Returns the plugin's capability/lifecycle flags (`AbiPluginDescriptor::flags`).
    pub fn descriptor_flags(&self) -> u32 {
        self.library.descriptor.flags
    }

    /// Returns `true` if the loaded plugin advertises [`ABI_FLAG_SAFE_UNLOAD`].
    pub fn is_safe_unload(&self) -> bool {
        (self.library.descriptor.flags & ABI_FLAG_SAFE_UNLOAD) != 0
    }

    /// Returns the effective [`NativeUnloadPolicy`] enforced for this loaded library.
    pub fn effective_unload_policy(&self) -> NativeUnloadPolicy {
        self.library.backing.unload_policy()
    }

    /// Returns the shared [`Arc<StagedFileLease>`] backing this loaded library, if any.
    pub fn staged_lease(&self) -> Option<&Arc<StagedFileLease>> {
        self.library.backing.staged_lease()
    }

    /// Returns the shared [`Arc<PreloadedRuntime>`] lease bound to this library, if any.
    pub fn preloaded_runtime(&self) -> Option<&Arc<PreloadedRuntime>> {
        self.library.backing.preloaded_runtime()
    }

    /// Returns the current strong reference count keeping this loaded library mapped.
    pub fn library_lease_count(&self) -> usize {
        Arc::strong_count(&self.library)
    }

    /// Wraps guest-allocated [`AbiBytes`] inside a [`HostOwnedAbiBytes`]
    /// holding a lease on this loaded library.
    pub fn wrap_owned_bytes(&self, bytes: AbiBytes) -> HostOwnedAbiBytes {
        HostOwnedAbiBytes::from_guest(bytes, Some(Arc::clone(&self.library)))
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

    /// Validates `config` and seals a [`PreparedPlugin`] ready for `root.spawn(...)`.
    pub fn prepare_plugin(
        self: &Arc<Self>,
        config: serde_json::Value,
    ) -> Result<PreparedPlugin, StabbyLoadError> {
        let plugin = self.as_plugin();
        let input = plugin.prepare(config)?;
        Ok(PreparedPlugin::from_input(plugin, input))
    }

    /// Validates `config` and seals a [`PreparedChange`] ready for `FiberHandle::update`.
    pub fn prepare_change(
        self: &Arc<Self>,
        config: serde_json::Value,
    ) -> Result<PreparedChange, StabbyLoadError> {
        let plugin = self.as_plugin();
        let input = plugin.prepare(config)?;
        Ok(PreparedChange::from_input::<ForeignPlugin<Self>>(input))
    }
}

/// Shared per-generation mutable state drained deterministically during
/// [`StabbyInstance::close`] (`StabbyGenerationState::drain_all`).
struct StabbyGenerationState {
    publications: Mutex<HashMap<u64, MultiLanePublicationGuard>>,
    event_registrations: Mutex<HashMap<u64, ListenerRegistration>>,
    portable_observers: Mutex<HashMap<u64, Arc<PortableObserverRecord>>>,
    handles: GenerationHandleTable,
    next_pub_id: AtomicU64,
    next_reg_id: AtomicU64,
    next_observer_id: AtomicU64,
}

impl StabbyGenerationState {
    fn new() -> Self {
        Self {
            publications: Mutex::new(HashMap::new()),
            event_registrations: Mutex::new(HashMap::new()),
            portable_observers: Mutex::new(HashMap::new()),
            handles: GenerationHandleTable::new(),
            next_pub_id: AtomicU64::new(1),
            next_reg_id: AtomicU64::new(1),
            next_observer_id: AtomicU64::new(1),
        }
    }

    fn drain_all(&self) -> Vec<String> {
        let observers = std::mem::take(&mut *self.portable_observers.lock());
        for (_id, obs) in observers {
            obs.retire();
        }
        let regs = std::mem::take(&mut *self.event_registrations.lock());
        for (_id, reg) in regs {
            reg.remove();
        }
        self.handles.clear();

        let drained = std::mem::take(&mut *self.publications.lock());
        let mut failures = Vec::new();
        for (pub_id, guard) in drained {
            match guard.remove() {
                Ok(())
                | Err(
                    MultiLaneControlError::StalePublication { .. }
                    | MultiLaneControlError::MutationClosed { .. },
                ) => {}
                Err(other) => failures.push(format!("pub_id={pub_id}: {other}")),
            }
        }
        failures
    }
}

/// Active generation instance of a loaded `stabby` `cdylib` plugin.
pub struct StabbyInstance {
    native_abi_table: Arc<NativeAbiTable>,
    authority: Arc<PluginAuthority>,
    config_json: Vec<u8>,
    scope: Option<HostAsyncScope>,
    generation_state: Arc<StabbyGenerationState>,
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
        Ok(StabbyDefinition { config_json })
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let library = Arc::clone(&self.library);
        let native_abi_table = Arc::clone(&self.native_abi_table);
        let authority = self.authority.clone();
        Box::pin(async move {
            Ok(StabbyInstance {
                library,
                native_abi_table,
                authority,
                config_json: definition.config_json,
                scope: None,
                generation_state: Arc::new(StabbyGenerationState::new()),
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
        let fallback_table = Arc::clone(&self.native_abi_table);
        let authority = self.authority.clone();
        let config_json = self.config_json.clone();
        let generation_state = Arc::clone(&self.generation_state);

        Box::pin(async move {
            if let Some(perms) = Option::<AbiStr>::from(library.descriptor.permissions.clone()) {
                if perms.as_str().trim().is_empty() {
                    return Err(StabbyLoadError::InvalidConfig(
                        "descriptor permissions Some(\"\") sentinel is invalid".into(),
                    ));
                }
                validate_descriptor_permissions_json(&authority, None, perms.as_str()).map_err(
                    |err| match err {
                        DescriptorPermissionError::Invalid(msg) => {
                            StabbyLoadError::InvalidConfig(msg)
                        }
                        DescriptorPermissionError::Denied { name, scope } => {
                            StabbyLoadError::PluginFailed {
                                code: AbiStatusCode::PermissionDenied.default_code().to_owned(),
                                message: format!(
                                    "declared permission `{name}` (scope `{scope}`) denied by host policy"
                                ),
                            }
                        }
                    },
                )?;
            }

            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .map_err(|err| {
                    let abi_err = map_portable_capability_error(&err);
                    StabbyLoadError::PluginFailed {
                        code: abi_err.code.as_str().to_owned(),
                        message: abi_err.message.as_str().to_owned(),
                    }
                })?;

            let scope = HostAsyncScope::bind(&context)?;
            let effective_table = context
                .try_service::<SharedNativeAbiTable>()
                .map(|svc| Arc::clone(&svc.0))
                .unwrap_or(fallback_table);
            let bridge = Arc::new(StabbyHostBridge {
                context: context.clone(),
                scope: scope.clone(),
                native_abi_table: effective_table,
                authority,
                generation_state,
                codec_cache: Arc::new(PortableCodecCache::new()),
                next_realm_id: Arc::new(AtomicU64::new(1)),
                realm_id: 0,
                _realm_cache_guard: None,
                lib_keepalive_registered: Arc::new(Mutex::new(false)),
                effect_count: Arc::new(AtomicUsize::new(0)),
                spawned_task_count: Arc::new(AtomicUsize::new(0)),
                derived_context_count: Arc::new(AtomicUsize::new(0)),
                is_derived: false,
                _library: Arc::clone(&library),
            });

            self.scope = Some(scope);

            // SAFETY: `STABBY_HOST_VTABLE` is `'static` and `bridge` is released via `host_drop_host`.
            let host_ctx = unsafe {
                AbiHostContext::from_raw_parts(
                    Arc::into_raw(bridge) as *mut c_void,
                    &STABBY_HOST_VTABLE,
                )
            };

            let config_bytes = AbiBytes::from_vec(config_json);
            let abi_future = catch_boundary_panic(BoundaryPhase::Apply, || {
                let _caller_guard = enter_host_caller_authority(None);
                (library.entry.apply)(host_ctx, config_bytes)
            })
            .map_err(|err| match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            })?;

            let polled = with_host_caller_authority(
                None,
                PanicSafeFuture::new(BoundaryPhase::FuturePoll, abi_future),
            )
            .await;
            match polled {
                Ok(AbiOutcome::Ok(())) => Ok(()),
                Ok(AbiOutcome::Err(err)) => Err(StabbyLoadError::PluginFailed {
                    code: err.code.as_str().into_bounded_string(),
                    message: err.message.as_str().into_bounded_string(),
                }),
                Ok(AbiOutcome::Panicked(diagnostic)) => Err(StabbyLoadError::PluginPanicked {
                    phase: BoundaryPhase::FuturePoll,
                    diagnostic: diagnostic.as_str().into_bounded_string(),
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
            if let Some(scope) = self.scope.take() {
                scope.close_and_drain().await;
            }
            let failures = self.generation_state.drain_all();
            drop(self.generation_state);
            drop(self.library);
            if failures.is_empty() {
                Ok(())
            } else {
                Err(StabbyLoadError::Cleanup(ExecutorCleanupError::new(
                    "stabby-close",
                    failures.join("; "),
                )))
            }
        })
    }
}

/// Per-generation `u64` handle table backing cross-ABI `ServiceRealm` and `Scope`
/// handles for a Fiber generation and all its derived child contexts.
struct GenerationHandleTable {
    next_id: AtomicU64,
    realms: Mutex<HashMap<u64, cordis_core::ServiceRealm>>,
    scopes: Mutex<HashMap<u64, cordis_core::event::Scope>>,
}

impl GenerationHandleTable {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            realms: Mutex::new(HashMap::new()),
            scopes: Mutex::new(HashMap::new()),
        }
    }

    fn insert_realm(&self, realm: cordis_core::ServiceRealm) -> Option<u64> {
        let mut realms = self.realms.lock();
        if realms.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        realms.insert(id, realm);
        Some(id)
    }

    fn get_realm(&self, id: u64) -> Option<cordis_core::ServiceRealm> {
        self.realms.lock().get(&id).cloned()
    }

    fn remove_realm(&self, id: u64) {
        let removed = self.realms.lock().remove(&id);
        drop(removed);
    }

    fn insert_scope(&self, scope: cordis_core::event::Scope) -> Option<u64> {
        let mut scopes = self.scopes.lock();
        if scopes.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        scopes.insert(id, scope);
        Some(id)
    }

    fn get_scope(&self, id: u64) -> Option<cordis_core::event::Scope> {
        self.scopes.lock().get(&id).cloned()
    }

    fn remove_scope(&self, id: u64) {
        let removed = self.scopes.lock().remove(&id);
        drop(removed);
    }

    fn clear(&self) {
        let realms = std::mem::take(&mut *self.realms.lock());
        let scopes = std::mem::take(&mut *self.scopes.lock());
        drop(realms);
        drop(scopes);
    }
}

struct RealmCacheGuard {
    codec_cache: Arc<PortableCodecCache>,
    realm_id: u64,
}

impl Drop for RealmCacheGuard {
    fn drop(&mut self) {
        self.codec_cache.invalidate_realm(self.realm_id);
    }
}

struct PortableObserverRecord {
    active: AtomicBool,
    // `state` drops FIRST, then `_library` drops SECOND.
    state: Mutex<Option<AbiOwnedPtr>>,
    callback: PortableServiceObserverFn,
    _library: Option<Arc<StabbyLoadedLibrary>>,
}

// SAFETY: Portable service observer state registered by `cordis-plugin-sdk` is `Send + Sync`.
unsafe impl Send for PortableObserverRecord {}
unsafe impl Sync for PortableObserverRecord {}

impl PortableObserverRecord {
    fn retire(&self) {
        self.active.store(false, Ordering::Release);
        let taken = self.state.lock().take();
        drop(taken);
    }
}

struct StabbyHostBridge {
    context: ForeignContext,
    scope: HostAsyncScope,
    native_abi_table: Arc<NativeAbiTable>,
    authority: Arc<PluginAuthority>,
    generation_state: Arc<StabbyGenerationState>,
    codec_cache: Arc<PortableCodecCache>,
    next_realm_id: Arc<AtomicU64>,
    realm_id: u64,
    _realm_cache_guard: Option<Arc<RealmCacheGuard>>,
    lib_keepalive_registered: Arc<Mutex<bool>>,
    effect_count: Arc<AtomicUsize>,
    spawned_task_count: Arc<AtomicUsize>,
    derived_context_count: Arc<AtomicUsize>,
    is_derived: bool,
    // Keep the loaded cdylib alive until after all retained publications drop.
    _library: Arc<StabbyLoadedLibrary>,
}

impl Drop for StabbyHostBridge {
    fn drop(&mut self) {
        if self.is_derived {
            self.derived_context_count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl StabbyHostBridge {
    #[inline]
    fn waker_lease(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        Some(Arc::clone(&self._library) as Arc<dyn Any + Send + Sync>)
    }

    fn derive_child(
        &self,
        context: ForeignContext,
        new_realm: bool,
    ) -> Result<Arc<Self>, AbiError> {
        if cordis_core::__internal::fetch_increment_below_usize(
            &self.derived_context_count,
            MAX_HOST_HANDLES_PER_PLUGIN,
        )
        .is_none()
        {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("derived context limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let (realm_id, realm_cache_guard) = if new_realm {
            let id = self.next_realm_id.fetch_add(1, Ordering::Relaxed);
            (
                id,
                Some(Arc::new(RealmCacheGuard {
                    codec_cache: Arc::clone(&self.codec_cache),
                    realm_id: id,
                })),
            )
        } else {
            (self.realm_id, self._realm_cache_guard.clone())
        };
        Ok(Arc::new(Self {
            context,
            scope: self.scope.clone(),
            native_abi_table: Arc::clone(&self.native_abi_table),
            authority: self.authority.clone(),
            generation_state: Arc::clone(&self.generation_state),
            codec_cache: Arc::clone(&self.codec_cache),
            next_realm_id: Arc::clone(&self.next_realm_id),
            realm_id,
            _realm_cache_guard: realm_cache_guard,
            lib_keepalive_registered: Arc::clone(&self.lib_keepalive_registered),
            effect_count: Arc::clone(&self.effect_count),
            spawned_task_count: Arc::clone(&self.spawned_task_count),
            derived_context_count: Arc::clone(&self.derived_context_count),
            is_derived: true,
            _library: Arc::clone(&self._library),
        }))
    }

    fn ensure_library_keepalive(&self) -> Result<(), AbiError> {
        let mut registered = self.lib_keepalive_registered.lock();
        if !*registered {
            let lib_keepalive = Mutex::new(Some(Arc::clone(&self._library)));
            self.context
                .effect_sync(move || {
                    let taken = lib_keepalive.lock().take();
                    drop(taken);
                    Ok::<(), std::convert::Infallible>(())
                })
                .map_err(|e| map_foreign_handle_error(&e))?;
            *registered = true;
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
#[error("{0}")]
struct WireEventCallbackError(String);

struct BridgedCallbackState {
    // Field drop order: `state` drops FIRST (invoking guest `drop_fn`), then
    // `_library` drops SECOND so guest code stays mapped during drop.
    state: AbiOwnedPtr,
    callback: EventCallbackFn,
    once_evict: Option<Box<dyn Fn() + Send + Sync>>,
    _library: Option<Arc<StabbyLoadedLibrary>>,
}

// SAFETY: `cordis-plugin-sdk` event listener closures are `Send + Sync + 'static`.
unsafe impl Send for BridgedCallbackState {}
unsafe impl Sync for BridgedCallbackState {}

// ---------------------------------------------------------------------------
// 64-shard generational slab for `around` continuation tokens (`AP-39`: Root
// Context-scoped `Service`, zero process-wide global)
// ---------------------------------------------------------------------------

#[cfg(target_pointer_width = "64")]
mod slab_layout {
    pub(super) const SHARD_BITS: u32 = 6;
    pub(super) const SLOT_BITS: u32 = 26;
    pub(super) const GEN_BITS: u32 = 32;
}

#[cfg(target_pointer_width = "32")]
mod slab_layout {
    pub(super) const SHARD_BITS: u32 = 4;
    pub(super) const SLOT_BITS: u32 = 12;
    pub(super) const GEN_BITS: u32 = 16;
}

const AROUND_NUM_SHARDS: usize = 1 << slab_layout::SHARD_BITS;
const AROUND_MAX_SLOTS_PER_SHARD: usize = 1 << slab_layout::SLOT_BITS;
const AROUND_SLOT_MASK: usize = AROUND_MAX_SLOTS_PER_SHARD - 1;
const AROUND_GEN_MASK: usize = (1usize << slab_layout::GEN_BITS) - 1;
const AROUND_SHARD_SHIFT: u32 = slab_layout::SLOT_BITS + slab_layout::GEN_BITS;
const AROUND_SLOT_SHIFT: u32 = slab_layout::GEN_BITS;

struct AroundNextEntry {
    next: Option<CoreNext<WireEvent>>,
    origin_tag: Option<u64>,
}

struct SlabSlot<T> {
    generation: usize,
    entry: Option<T>,
}

struct ShardInner<T> {
    slots: Vec<SlabSlot<T>>,
    free_list: Vec<usize>,
}

#[repr(align(64))]
struct SlabShard<T> {
    inner: Mutex<ShardInner<T>>,
}

/// 64-shard (16-shard on 32-bit) generational slab packing
/// `(shard, slot_idx, generation)` into a non-zero `usize` token.
pub(crate) struct ShardedGenerationalSlab<T> {
    shards: [SlabShard<T>; AROUND_NUM_SHARDS],
    next_shard: AtomicUsize,
}

impl<T> ShardedGenerationalSlab<T> {
    pub(crate) fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| SlabShard {
                inner: Mutex::new(ShardInner {
                    slots: Vec::new(),
                    free_list: Vec::new(),
                }),
            }),
            next_shard: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub(crate) const fn pack_token(shard: usize, slot_idx: usize, generation: usize) -> usize {
        (shard << AROUND_SHARD_SHIFT)
            | ((slot_idx & AROUND_SLOT_MASK) << AROUND_SLOT_SHIFT)
            | (generation & AROUND_GEN_MASK)
    }

    #[inline]
    pub(crate) const fn unpack_token(token: usize) -> (usize, usize, usize) {
        let shard = (token >> AROUND_SHARD_SHIFT) & (AROUND_NUM_SHARDS - 1);
        let slot_idx = (token >> AROUND_SLOT_SHIFT) & AROUND_SLOT_MASK;
        let generation = token & AROUND_GEN_MASK;
        (shard, slot_idx, generation)
    }

    pub(crate) fn insert(&self, value: T) -> Option<usize> {
        let start_shard = self.next_shard.fetch_add(1, Ordering::Relaxed) & (AROUND_NUM_SHARDS - 1);
        for offset in 0..AROUND_NUM_SHARDS {
            let shard_idx = (start_shard + offset) & (AROUND_NUM_SHARDS - 1);
            let mut inner = self.shards[shard_idx].inner.lock();
            let slot_idx = if let Some(idx) = inner.free_list.pop() {
                idx
            } else {
                if inner.slots.len() >= AROUND_MAX_SLOTS_PER_SHARD {
                    continue;
                }
                let idx = inner.slots.len();
                inner.slots.push(SlabSlot {
                    generation: 1,
                    entry: None,
                });
                idx
            };
            let slot = &mut inner.slots[slot_idx];
            slot.entry = Some(value);
            return Some(Self::pack_token(shard_idx, slot_idx, slot.generation));
        }
        None
    }

    pub(crate) fn take(&self, token: usize) -> Option<T> {
        if token == 0 {
            return None;
        }
        let (shard_idx, slot_idx, expected_gen) = Self::unpack_token(token);
        if expected_gen == 0 {
            return None;
        }
        let mut inner = self.shards[shard_idx].inner.lock();
        let slot = inner.slots.get_mut(slot_idx)?;
        if slot.generation != expected_gen {
            return None;
        }
        let value = slot.entry.take()?;
        let next_gen = slot.generation.wrapping_add(1) & AROUND_GEN_MASK;
        slot.generation = if next_gen == 0 { 1 } else { next_gen };
        inner.free_list.push(slot_idx);
        Some(value)
    }
}

/// Root `Context`-scoped `around` continuation slab (`AP-39`).
#[derive(Clone)]
struct RootAroundNextSlab(Arc<ShardedGenerationalSlab<AroundNextEntry>>);

impl CoreService for RootAroundNextSlab {
    const NAME: &'static str = "__cordis/around_next_slab";
}

impl RootAroundNextSlab {
    fn for_context(
        ctx: &ForeignContext,
    ) -> Result<Arc<ShardedGenerationalSlab<AroundNextEntry>>, AbiError> {
        ctx.root_service_or_init::<Self>(|| {
            Arc::new(Self(Arc::new(ShardedGenerationalSlab::new())))
        })
        .map(|svc| Arc::clone(&svc.0))
        .map_err(|err| map_root_service_init_error(&err))
    }
}

struct AroundNextToken {
    slab: Arc<ShardedGenerationalSlab<AroundNextEntry>>,
    token: usize,
    library_lease: Option<Arc<StabbyLoadedLibrary>>,
}

struct AroundNextGuard<'a> {
    slab: &'a ShardedGenerationalSlab<AroundNextEntry>,
    token: Option<usize>,
}

impl<'a> AroundNextGuard<'a> {
    fn new(slab: &'a ShardedGenerationalSlab<AroundNextEntry>, token: usize) -> Self {
        Self {
            slab,
            token: Some(token),
        }
    }

    fn take(&mut self) -> Option<AroundNextEntry> {
        let token = self.token.take()?;
        self.slab.take(token)
    }
}

impl Drop for AroundNextGuard<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self.slab.take(token);
        }
    }
}

// ---------------------------------------------------------------------------
// Direct per-`EventName` wire-bucket event registration & dispatch
// ---------------------------------------------------------------------------

async fn invoke_bridged_event_cb(
    cb_state: &BridgedCallbackState,
    payload: &OpaqueWirePayload,
    next: AbiAroundNext,
) -> Result<Option<OpaqueWirePayload>, WireEventCallbackError> {
    if let Some(ref evict) = cb_state.once_evict {
        evict();
    }
    let raw_slice = payload.bytes.as_slice();
    if raw_slice.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(WireEventCallbackError(format!(
            "inbound event payload ({} bytes) exceeds limit ({MAX_EVENT_PAYLOAD_BYTES})",
            raw_slice.len()
        )));
    }
    let codec = try_wire_codec(payload.codec).map_err(|e| WireEventCallbackError(e.to_string()))?;
    let bytes = AbiBytes::from_slice(raw_slice);
    let abi_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
        let _caller_guard = enter_host_caller_authority(None);
        (cb_state.callback)(cb_state.state.as_ptr(), codec, bytes, next)
    })
    .map_err(|e| WireEventCallbackError(e.to_string()))?;

    match with_host_caller_authority(
        None,
        PanicSafeFuture::new(BoundaryPhase::EventCallback, abi_fut),
    )
    .await
    {
        Ok(AbiOutcome::Ok(opt_env)) => match Option::<AbiEnvelope>::from(opt_env) {
            Some(env) => {
                if env.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                    return Err(WireEventCallbackError(format!(
                        "event callback reply ({} bytes) exceeds limit ({MAX_EVENT_PAYLOAD_BYTES})",
                        env.payload.len()
                    )));
                }
                let owned = HostOwnedAbiBytes::from_guest(env.payload, cb_state._library.clone());
                Ok(Some(OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from(env.codec),
                    bytes: owned.into_wire_bytes(),
                    origin_tag: payload.origin_tag,
                }))
            }
            None => Ok(None),
        },
        Ok(AbiOutcome::Err(err)) => Err(WireEventCallbackError(
            err.message.as_str().into_bounded_string(),
        )),
        Ok(AbiOutcome::Panicked(diagnostic)) => Err(WireEventCallbackError(
            diagnostic.as_str().into_bounded_string(),
        )),
        Err(e) => Err(WireEventCallbackError(e.to_string())),
    }
}

struct WireEventRegSpec<'a> {
    event_name: &'a str,
    role: u8,
    flags: u8,
    codec_mask: CodecMask,
    state: AbiOwnedPtr,
    callback: EventCallbackFn,
    once_evict: Option<Box<dyn Fn() + Send + Sync>>,
    library: Option<Arc<StabbyLoadedLibrary>>,
}

fn register_wire_event_on_foreign(
    ctx: &ForeignContext,
    spec: WireEventRegSpec<'_>,
) -> Result<ListenerRegistration, AbiError> {
    validate_identifier_256(spec.event_name).map_err(AbiError::invalid_arg)?;
    if spec.codec_mask.is_empty() {
        return Err(AbiError::invalid_arg("event codec_mask must be non-empty"));
    }
    if (spec.flags & !KNOWN_LISTENER_FLAGS) != 0 {
        return Err(AbiError::invalid_arg(format!(
            "unknown event listener flags `0x{:02x}`",
            spec.flags
        )));
    }
    let cb_state = Arc::new(BridgedCallbackState {
        state: spec.state,
        callback: spec.callback,
        once_evict: spec.once_evict,
        _library: spec.library.clone(),
    });
    let core_mask = cordis_core::event::WireCodecMask::from(spec.codec_mask);
    let opts = listener_options_from_flags(spec.flags);

    match spec.role {
        ROLE_OBSERVER => {
            let listener = observer(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    invoke_bridged_event_cb(&cb_state, &payload, AbiAroundNext::empty())
                        .await
                        .map(|_| ())
                }
            });
            ctx.on_wire_with(spec.event_name, core_mask, listener, opts)
                .map_err(|e| map_foreign_event_registration_error(&e))
        }
        ROLE_RESPONDER => {
            let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move { invoke_bridged_event_cb(&cb_state, &payload, AbiAroundNext::empty()).await }
            });
            ctx.on_wire_with(spec.event_name, core_mask, listener, opts)
                .map_err(|e| map_foreign_event_registration_error(&e))
        }
        ROLE_MAPPER => {
            let listener = mapper(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    match invoke_bridged_event_cb(&cb_state, &payload, AbiAroundNext::empty())
                        .await?
                    {
                        Some(updated) => Ok::<_, WireEventCallbackError>(updated),
                        None => Ok(payload),
                    }
                }
            });
            ctx.on_wire_with(spec.event_name, core_mask, listener, opts)
                .map_err(|e| map_foreign_event_registration_error(&e))
        }
        ROLE_AROUND => {
            let slab = RootAroundNextSlab::for_context(ctx)?;
            let around_lib = spec.library;
            let listener = around(
                move |_ctx, payload: OpaqueWirePayload, next: CoreNext<WireEvent>| {
                    let cb_state = Arc::clone(&cb_state);
                    let slab = Arc::clone(&slab);
                    let around_lib = around_lib.clone();
                    async move {
                        extern "C" fn invoke_next(
                            ctx_ptr: AbiOwnedPtr,
                            codec: WireCodec,
                            payload: AbiBytes,
                        ) -> AbiFuture<AbiEnvelope> {
                            ffi_guard_with(
                                |diag| {
                                    AbiFuture::ready(AbiOutcome::Panicked(
                                        AbiStr::from_str_truncated(&diag),
                                    ))
                                },
                                move || {
                                    let (raw, _drop_fn) = ctx_ptr.into_raw();
                                    if raw.is_null() {
                                        return AbiFuture::err(AbiError::invalid_arg(
                                            "around continuation handle is null",
                                        ));
                                    }
                                    // SAFETY: `raw` was created by `AbiOwnedPtr::new(AroundNextToken { .. })`.
                                    let token_box =
                                        unsafe { Box::from_raw(raw as *mut AroundNextToken) };
                                    let Some(mut entry) = token_box.slab.take(token_box.token)
                                    else {
                                        return AbiFuture::err(AbiError::invalid_arg(
                                            "around continuation handle was already consumed or expired",
                                        ));
                                    };
                                    if payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                                        return AbiFuture::err(AbiError::new(
                                            AbiStatusCode::QuotaExceeded,
                                            AbiStatusCode::QuotaExceeded.default_code(),
                                            format!(
                                                "around next_fn payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                                                payload.len()
                                            ),
                                        ));
                                    }
                                    let Some(next_fn) = entry.next.take() else {
                                        return AbiFuture::err(AbiError::invalid_arg(
                                            "around continuation already consumed",
                                        ));
                                    };
                                    let waker_lease = token_box
                                        .library_lease
                                        .as_ref()
                                        .map(|l| Arc::clone(l) as Arc<dyn Any + Send + Sync>);
                                    let owned = HostOwnedAbiBytes::from_guest(
                                        payload,
                                        token_box.library_lease.clone(),
                                    );
                                    let next_payload = OpaqueWirePayload {
                                        codec: cordis_core::event::WireCodecId::from(codec),
                                        bytes: owned.into_wire_bytes(),
                                        origin_tag: entry.origin_tag,
                                    };
                                    abi_future_with_optional_lease(waker_lease, async move {
                                        match next_fn.call(next_payload).await {
                                            Ok(out) => match try_wire_codec(out.codec) {
                                                Ok(out_codec) => AbiOutcome::Ok(AbiEnvelope::new(
                                                    out_codec,
                                                    AbiBytes::from_slice(out.bytes.as_slice()),
                                                )),
                                                Err(err) => AbiOutcome::Err(err),
                                            },
                                            Err(e) => AbiOutcome::Err(AbiError::from(&e)),
                                        }
                                    })
                                },
                            )
                        }

                        let Some(token) = slab.insert(AroundNextEntry {
                            next: Some(next),
                            origin_tag: payload.origin_tag,
                        }) else {
                            return Err(WireEventCallbackError(
                                "around continuation slab exhausted".to_owned(),
                            ));
                        };

                        let mut guard = AroundNextGuard::new(&slab, token);

                        let abi_next = AbiAroundNext::new(
                            AbiOwnedPtr::new(AroundNextToken {
                                slab: Arc::clone(&slab),
                                token,
                                library_lease: around_lib,
                            }),
                            invoke_next,
                        );

                        match invoke_bridged_event_cb(&cb_state, &payload, abi_next).await? {
                            Some(updated) => Ok(updated),
                            None => {
                                if let Some(mut entry) = guard.take()
                                    && let Some(next_fn) = entry.next.take()
                                {
                                    return next_fn
                                        .call(payload)
                                        .await
                                        .map_err(|e| WireEventCallbackError(e.to_string()));
                                }
                                Ok(payload)
                            }
                        }
                    }
                },
            );
            ctx.on_wire_with(spec.event_name, core_mask, listener, opts)
                .map_err(|e| map_foreign_event_registration_error(&e))
        }
        _ => Err(AbiError::invalid_arg(format!(
            "unsupported event role `{}`",
            spec.role
        ))),
    }
}

// ---------------------------------------------------------------------------
// Portable service catalog listing & observation helpers
// ---------------------------------------------------------------------------

fn collect_visible_portable_services(
    fctx: &ForeignContext,
    authority: Option<&PluginAuthority>,
) -> Result<Vec<AbiPortableServiceEntry>, AbiError> {
    let gen_ctx = fctx
        .capability()
        .enter()
        .map_err(|_| AbiError::draining("plugin generation is closed"))?;
    let snapshot = gen_ctx.runtime_snapshot();
    let mut entries = Vec::new();
    for svc in snapshot.services() {
        if !svc.visible() {
            continue;
        }
        let name = svc.service();
        if *svc.realm() != gen_ctx.effective_service_realm(name) {
            continue;
        }
        if let Some(auth) = authority
            && !check_scoped_authority_capability(auth, "service:call", name)
        {
            continue;
        }
        let Some((contract, wire_mask)) = svc.portable_descriptor() else {
            continue;
        };
        let Some(codec_mask) = CodecMask::from_bits(wire_mask.bits() & CodecMask::ALL.bits())
            .filter(|m| !m.is_empty())
        else {
            continue;
        };
        let fp = fctx
            .try_portable(&ServiceName::new(name), contract)
            .ok()
            .and_then(|r| r.contract_fingerprint())
            .map(ContractFingerprint);
        entries.push(AbiPortableServiceEntry {
            name: AbiStr::from(name),
            codec_mask,
            contract_fingerprint: fp.into(),
        });
    }
    entries.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    Ok(entries)
}

fn spawn_portable_service_observer(
    fctx: &ForeignContext,
    authority: Option<Arc<PluginAuthority>>,
    state: AbiOwnedPtr,
    callback: PortableServiceObserverFn,
    library: Option<Arc<StabbyLoadedLibrary>>,
) -> Result<Arc<PortableObserverRecord>, AbiError> {
    let gen_ctx = fctx
        .capability()
        .enter()
        .map_err(|_| AbiError::draining("plugin generation is closed"))?;
    let record = Arc::new(PortableObserverRecord {
        active: AtomicBool::new(true),
        state: Mutex::new(Some(state)),
        callback,
        _library: library,
    });
    let obs_record = Arc::clone(&record);
    let obs_fctx = fctx.clone();
    gen_ctx
        .observe_runtime(observer(move |_ctx, observation: RuntimeObservation| {
            let obs_record = Arc::clone(&obs_record);
            let obs_fctx = obs_fctx.clone();
            let authority = authority.clone();
            async move {
                if !obs_record.active.load(Ordering::Acquire) {
                    return Ok::<(), std::convert::Infallible>(());
                }
                let RuntimeObservation::ServiceVisibility {
                    ref service,
                    ref realm,
                    ref current,
                    ..
                } = observation
                else {
                    return Ok(());
                };
                let Ok(entered) = obs_fctx.capability().enter() else {
                    return Ok(());
                };
                if *realm != entered.effective_service_realm(service) {
                    return Ok(());
                }
                if let Some(ref auth) = authority
                    && !check_scoped_authority_capability(auth, "service:call", service)
                {
                    return Ok(());
                }
                let entry_opt = if current.is_some()
                    && let Some((contract, wire_mask)) = observation.portable_descriptor()
                    && let Some(cm) = CodecMask::from_bits(wire_mask.bits() & CodecMask::ALL.bits())
                        .filter(|m| !m.is_empty())
                {
                    let fp = obs_fctx
                        .try_portable(&ServiceName::new(service.as_str()), contract)
                        .ok()
                        .and_then(|r| r.contract_fingerprint())
                        .map(ContractFingerprint);
                    StabbyOption::Some(AbiPortableServiceEntry {
                        name: AbiStr::from(service.as_str()),
                        codec_mask: cm,
                        contract_fingerprint: fp.into(),
                    })
                } else {
                    StabbyOption::None()
                };

                let maybe_fut = {
                    let guard = obs_record.state.lock();
                    if !obs_record.active.load(Ordering::Acquire) {
                        None
                    } else {
                        guard.as_ref().and_then(|ptr| {
                            catch_boundary_panic(BoundaryPhase::EventCallback, || {
                                let _caller_guard = enter_host_caller_authority(None);
                                (obs_record.callback)(
                                    ptr.as_ptr(),
                                    AbiStr::from(service.as_str()),
                                    entry_opt,
                                )
                            })
                            .ok()
                        })
                    }
                };
                if let Some(abi_fut) = maybe_fut {
                    let _ = with_host_caller_authority(
                        None,
                        PanicSafeFuture::new(BoundaryPhase::EventCallback, abi_fut),
                    )
                    .await;
                }
                Ok(())
            }
        }))
        .map_err(|e| AbiError::draining(e.to_string()))?;
    Ok(record)
}

// ---------------------------------------------------------------------------
// Static <-> Stabby runtime bridge (`RuntimeNativeBridge`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SharedNativeAbiTable(Arc<NativeAbiTable>);

impl CoreService for SharedNativeAbiTable {
    const NAME: &'static str = "__cordis/native_abi_table";
}

struct BridgeGenerationBucket {
    event_registrations: HashMap<u64, ListenerRegistration>,
    portable_observers: HashMap<u64, Arc<PortableObserverRecord>>,
}

struct RuntimeNativeBridge {
    native_abi_table: Arc<NativeAbiTable>,
    next_id: AtomicU64,
    generations: Arc<Mutex<HashMap<u64, BridgeGenerationBucket>>>,
}

impl RuntimeNativeBridge {
    fn new(native_abi_table: Arc<NativeAbiTable>) -> Self {
        Self {
            native_abi_table,
            next_id: AtomicU64::new(1),
            generations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn ensure_generation_bucket(&self, fctx: &ForeignContext) -> Result<u64, AbiError> {
        let gen_token = fctx
            .generation_token()
            .ok_or_else(|| AbiError::draining("plugin generation is closed"))?;
        let needs_cleanup = {
            let mut map = self.generations.lock();
            if let std::collections::hash_map::Entry::Vacant(e) = map.entry(gen_token) {
                e.insert(BridgeGenerationBucket {
                    event_registrations: HashMap::new(),
                    portable_observers: HashMap::new(),
                });
                true
            } else {
                false
            }
        };
        if needs_cleanup {
            let weak_gens = Arc::downgrade(&self.generations);
            if let Err(err) = fctx.effect_sync(move || {
                let removed = weak_gens
                    .upgrade()
                    .and_then(|gens| gens.lock().remove(&gen_token));
                if let Some(bucket) = removed {
                    for (_id, obs) in bucket.portable_observers {
                        obs.retire();
                    }
                    for (_id, reg) in bucket.event_registrations {
                        reg.remove();
                    }
                }
                Ok::<(), std::convert::Infallible>(())
            }) {
                let removed = self.generations.lock().remove(&gen_token);
                drop(removed);
                return Err(map_foreign_handle_error(&err));
            }
        }
        Ok(gen_token)
    }

    fn build_bridged_lanes(
        native_abi_table: &Arc<NativeAbiTable>,
        fctx: &ForeignContext,
        request: ProvideServiceRequest,
    ) -> Result<
        (
            String,
            MultiLanePayload,
            Option<cordis_foreign::dual_lane::StagedNativeAbiEntry>,
        ),
        AbiError,
    > {
        validate_identifier_256(&request.name).map_err(AbiError::invalid_arg)?;
        let mut payload = MultiLanePayload::new();
        let mut staged_native = None;

        if let Some(static_spec) = request.static_native {
            payload = payload.with_native_erased(static_spec.type_id, static_spec.value);
        }

        if let Some(native_spec) = request.native_abi {
            if native_spec.state.is_null() {
                return Err(AbiError::invalid_arg(
                    "native_abi lane state must be non-null",
                ));
            }
            let contract = NativeAbiContract::new(
                "stabby",
                STABBY_ABI_VERSION_STR,
                &request.name,
                &native_spec.abi_report,
            );
            let endpoint = Arc::new(RawNativeEndpoint {
                state: native_spec.state,
                _library: native_spec.library_keepalive,
            });
            let staged = native_abi_table
                .stage_entry(fctx, &contract, endpoint)
                .map_err(|e| map_native_abi_error(&e))?;
            let (local_contract, local_value) = staged.lane_parts();
            payload = payload.with_executor_local(local_contract, local_value);
            staged_native = Some(staged);
        }

        if let Some(portable_spec) = request.portable {
            if portable_spec.state.is_null() {
                return Err(AbiError::invalid_arg(
                    "portable lane state must be non-null",
                ));
            }
            if portable_spec.codec_mask.is_empty() {
                return Err(AbiError::invalid_arg(
                    "portable codec_mask must be non-empty",
                ));
            }
            fctx.capability()
                .ensure_reentrant_execution_domain()
                .map_err(|err| map_portable_capability_error(&err))?;
            let p_contract =
                default_portable_contract(&request.name).map_err(AbiError::invalid_arg)?;
            let p_endpoint = build_portable_endpoint_for_ffi(
                portable_spec.codec_mask,
                portable_spec.contract_fingerprint,
                portable_spec.state,
                portable_spec.dispatch,
                None,
            );
            payload = payload.with_portable(
                p_contract,
                cordis_core::event::WireCodecMask::from(portable_spec.codec_mask),
                portable_spec.contract_fingerprint.map(|fp| fp.0),
                p_endpoint,
            );
        }

        Ok((request.name, payload, staged_native))
    }
}

struct BridgedMultiLaneHandle {
    fctx: ForeignContext,
    name: String,
    native_abi_table: Arc<NativeAbiTable>,
    guard: Mutex<Option<MultiLanePublicationGuard>>,
}

impl BridgedPublicationOps for BridgedMultiLaneHandle {
    fn set(&self, request: ProvideServiceRequest) -> Result<(), AbiError> {
        if request.name != self.name {
            return Err(AbiError::invalid_arg(format!(
                "cannot replace service `{}` with mismatched name `{}`",
                self.name, request.name
            )));
        }
        let (_name, payload, staged_native) =
            RuntimeNativeBridge::build_bridged_lanes(&self.native_abi_table, &self.fctx, request)?;
        let slot = self.guard.lock();
        let Some(ref guard) = *slot else {
            return Err(AbiError::not_found(format!(
                "service `{}` publication was already withdrawn",
                self.name
            )));
        };
        guard
            .set(payload, staged_native)
            .map_err(|e| map_multi_lane_set_error(&e))
    }

    fn remove(&self) -> Result<(), AbiError> {
        let taken = self.guard.lock().take();
        let Some(guard) = taken else {
            return Ok(());
        };
        match guard.remove() {
            Ok(())
            | Err(
                MultiLaneControlError::StalePublication { .. }
                | MultiLaneControlError::MutationClosed { .. },
            ) => Ok(()),
            Err(other) => Err(map_multi_lane_control_error(&other)),
        }
    }
}

fn build_portable_endpoint_for_ffi(
    codec_mask: CodecMask,
    contract_fingerprint: Option<ContractFingerprint>,
    state: AbiOwnedPtr,
    dispatch: PortableDispatchFn,
    library: Option<Arc<StabbyLoadedLibrary>>,
) -> Arc<dyn cordis_core::service::PortableServiceEndpoint> {
    let codecs = CodecSet::from_codec_mask(codec_mask);
    let portable_state = Arc::new(PortableState {
        state,
        dispatch,
        _library: library,
    });
    make_codec_portable_endpoint(codecs, contract_fingerprint, move |req: CodecRequest| {
        let portable_state = Arc::clone(&portable_state);
        let caller = current_host_caller_authority();
        Box::pin(async move {
            let wire_codec = WireCodec::from(req.codec);
            let method = AbiStr::from(req.method.as_str());
            let payload = AbiBytes::from_vec(req.payload);
            let abi_fut = catch_boundary_panic(BoundaryPhase::ServiceCall, || {
                let _caller_guard = enter_host_caller_authority(caller.as_ref());
                (portable_state.dispatch)(
                    portable_state.state.as_ptr(),
                    method,
                    wire_codec,
                    payload,
                )
            })
            .map_err(|err| core_psf(AbiStatusCode::Internal, err.to_string()))?;

            match with_host_caller_authority(
                caller,
                PanicSafeFuture::new(BoundaryPhase::ServiceCall, abi_fut),
            )
            .await
            {
                Ok(AbiOutcome::Ok(env)) => {
                    if env.payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
                        return Err(core_psf(
                            AbiStatusCode::QuotaExceeded,
                            format!(
                                "portable service reply ({} bytes) exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                                env.payload.len()
                            ),
                        ));
                    }
                    Ok(CodecResponse {
                        codec: CodecId::from(env.codec),
                        payload: env.payload.as_slice().to_vec(),
                    })
                }
                Ok(AbiOutcome::Err(err)) => Err(cordis_core::service::PortableServiceFailure {
                    code: err.code.as_str().into_bounded_string(),
                    message: err.message.as_str().into_bounded_string(),
                    receipt: None,
                    status: cordis_foreign::error_map::abi_status_to_portable_failure(err.status),
                }),
                Ok(AbiOutcome::Panicked(diagnostic)) => Err(core_psf(
                    AbiStatusCode::Internal,
                    diagnostic.as_str().into_bounded_string(),
                )),
                Err(err) => Err(core_psf(map_boundary_error(&err).status, err.to_string())),
            }
        })
    })
}

impl NativeBridgeOps for RuntimeNativeBridge {
    fn provide_service(
        &self,
        ctx: &cordis_core::Context,
        request: ProvideServiceRequest,
    ) -> Result<BridgedPublicationHandle, AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        fctx.validate().map_err(|e| map_foreign_handle_error(&e))?;

        let (name, payload, staged_native) =
            Self::build_bridged_lanes(&self.native_abi_table, &fctx, request)?;
        let publication = fctx
            .provide_multi_lane(ServiceName::from(name.clone()), payload)
            .map_err(|e| map_multi_lane_publish_error(&e))?;
        let committed_native = staged_native.map(|s| s.commit());
        let guard = MultiLanePublicationGuard::new(publication, committed_native);
        Ok(BridgedPublicationHandle::new(Arc::new(
            BridgedMultiLaneHandle {
                fctx,
                name,
                native_abi_table: Arc::clone(&self.native_abi_table),
                guard: Mutex::new(Some(guard)),
            },
        )))
    }

    fn lookup_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, AbiError> {
        validate_identifier_256(name).map_err(AbiError::invalid_arg)?;
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let contract = NativeAbiContract::new("stabby", STABBY_ABI_VERSION_STR, name, abi_report);
        let svc_ref = self
            .native_abi_table
            .try_get::<RawNativeEndpoint>(&fctx, &ServiceName::from(name.to_owned()), &contract)
            .map_err(|e| map_native_abi_error(&e))?;
        make_native_lease(svc_ref)
    }

    fn portable_service_codec_mask(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
    ) -> Result<CodecMask, AbiError> {
        validate_identifier_256(name).map_err(AbiError::invalid_arg)?;
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        fctx.capability()
            .ensure_reentrant_execution_domain()
            .map_err(|err| map_portable_capability_error(&err))?;
        let contract = default_portable_contract(name).map_err(AbiError::invalid_arg)?;
        let svc_ref = fctx
            .try_portable(&ServiceName::from(name.to_owned()), &contract)
            .map_err(|e| map_portable_service_error(&e))?;
        Ok(
            CodecMask::from_bits(svc_ref.codec_mask().bits() & CodecMask::ALL.bits())
                .unwrap_or(CodecMask::EMPTY),
        )
    }

    fn call_portable(
        &self,
        ctx: &cordis_core::Context,
        request: CallPortableRequest<'_>,
    ) -> AbiFuture<AbiEnvelope> {
        if let Err(reason) = validate_identifier_256(request.name) {
            return AbiFuture::err(AbiError::invalid_arg(reason));
        }
        if let Err(reason) = validate_identifier_256(request.method) {
            return AbiFuture::err(AbiError::invalid_arg(reason));
        }
        if request.payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
            return AbiFuture::err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "portable payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                    request.payload.len()
                ),
            ));
        }
        let ctx = ctx.clone();
        let name = request.name.to_owned();
        let method = request.method.to_owned();
        let codec = request.codec;
        let contract_fingerprint = request.contract_fingerprint;
        let payload_vec = request.payload.as_slice().to_vec();
        AbiFuture::new(async move {
            let fctx = match ForeignContext::try_new(ctx) {
                Ok(f) => f,
                Err(e) => return AbiOutcome::Err(map_foreign_handle_error(&e)),
            };
            if let Err(err) = fctx.capability().ensure_reentrant_execution_domain() {
                return AbiOutcome::Err(map_portable_capability_error(&err));
            }
            let Ok(contract) = default_portable_contract(name.as_str()) else {
                return AbiOutcome::Err(AbiError::invalid_arg("invalid portable contract"));
            };
            let codecs = CodecSet::single(CodecId::from(codec));
            let bound =
                match bind_codec_service(&fctx, &ServiceName::from(name), &contract, &codecs) {
                    Ok(bound) => bound,
                    Err(err) => return AbiOutcome::Err(map_codec_service_error(&err)),
                };
            let negotiated = bound.codec();
            match bound
                .call_with_fingerprint(&method, payload_vec, contract_fingerprint)
                .await
            {
                Ok(resp_bytes) => AbiOutcome::Ok(AbiEnvelope::new(
                    WireCodec::from(negotiated),
                    AbiBytes::from_vec(resp_bytes),
                )),
                Err(err) => AbiOutcome::Err(map_codec_service_error(&err)),
            }
        })
    }

    fn list_portable_services(
        &self,
        ctx: &cordis_core::Context,
    ) -> Result<Vec<AbiPortableServiceEntry>, AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let caller = current_host_caller_authority();
        collect_visible_portable_services(&fctx, caller.as_deref())
    }

    fn observe_portable_services(
        &self,
        ctx: &cordis_core::Context,
        state: AbiOwnedPtr,
        callback: PortableServiceObserverFn,
    ) -> Result<u64, AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let gen_token = self.ensure_generation_bucket(&fctx)?;
        {
            let gens = self.generations.lock();
            if gens
                .get(&gen_token)
                .is_some_and(|b| b.portable_observers.len() >= MAX_HOST_HANDLES_PER_PLUGIN)
            {
                return Err(AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    AbiStatusCode::QuotaExceeded.default_code(),
                    format!("portable observer limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
                ));
            }
        }
        let caller = current_host_caller_authority();
        let record = spawn_portable_service_observer(&fctx, caller, state, callback, None)?;
        let mut gens = self.generations.lock();
        let Some(bucket) = gens.get_mut(&gen_token) else {
            record.retire();
            return Err(AbiError::draining("plugin generation is closed"));
        };
        if bucket.portable_observers.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(gens);
            record.retire();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("portable observer limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        bucket.portable_observers.insert(id, record);
        Ok(id)
    }

    fn unregister_portable_observer(
        &self,
        ctx: &cordis_core::Context,
        observer_id: u64,
    ) -> Result<(), AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let caller_gen = fctx
            .generation_token()
            .ok_or_else(|| AbiError::draining("plugin generation is closed"))?;
        let removed = self
            .generations
            .lock()
            .get_mut(&caller_gen)
            .and_then(|bucket| bucket.portable_observers.remove(&observer_id));
        match removed {
            Some(obs) => {
                obs.retire();
                Ok(())
            }
            None => Err(AbiError::not_found(format!(
                "unknown portable service observer handle {observer_id}"
            ))),
        }
    }

    fn register_event(
        &self,
        ctx: &cordis_core::Context,
        request: RegisterEventRequest<'_>,
    ) -> Result<u64, AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let gen_token = self.ensure_generation_bucket(&fctx)?;
        {
            let gens = self.generations.lock();
            if gens
                .get(&gen_token)
                .is_some_and(|b| b.event_registrations.len() >= MAX_HOST_HANDLES_PER_PLUGIN)
            {
                return Err(AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    AbiStatusCode::QuotaExceeded.default_code(),
                    format!("event listener limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
                ));
            }
        }
        let reg_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let once_evict = if (request.flags & c_abi_v1::LISTENER_FLAG_ONCE) != 0 {
            let weak_gens = Arc::downgrade(&self.generations);
            Some(Box::new(move || {
                let removed = weak_gens.upgrade().and_then(|gens| {
                    gens.lock()
                        .get_mut(&gen_token)
                        .and_then(|b| b.event_registrations.remove(&reg_id))
                });
                drop(removed);
            }) as Box<dyn Fn() + Send + Sync>)
        } else {
            None
        };
        let registration = register_wire_event_on_foreign(
            &fctx,
            WireEventRegSpec {
                event_name: request.event_name,
                role: request.role,
                flags: request.flags,
                codec_mask: request.codec_mask,
                state: request.state,
                callback: request.callback,
                once_evict,
                library: None,
            },
        )?;
        let mut gens = self.generations.lock();
        let Some(bucket) = gens.get_mut(&gen_token) else {
            drop(gens);
            registration.remove();
            return Err(AbiError::draining("plugin generation is closed"));
        };
        if bucket.event_registrations.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(gens);
            registration.remove();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("event listener limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        bucket.event_registrations.insert(reg_id, registration);
        Ok(reg_id)
    }

    fn on_wire_prefix(
        &self,
        ctx: &cordis_core::Context,
        request: RegisterWirePrefixRequest<'_>,
    ) -> Result<u64, AbiError> {
        if !request.prefix.is_empty() {
            validate_identifier_256(request.prefix).map_err(AbiError::invalid_arg)?;
        }
        if request.codec_mask.is_empty() {
            return Err(AbiError::invalid_arg("prefix codec_mask must be non-empty"));
        }
        if (request.flags & !KNOWN_LISTENER_FLAGS) != 0 {
            return Err(AbiError::invalid_arg(format!(
                "unknown event listener flags `0x{:02x}`",
                request.flags
            )));
        }
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let gen_token = self.ensure_generation_bucket(&fctx)?;
        {
            let gens = self.generations.lock();
            if gens
                .get(&gen_token)
                .is_some_and(|b| b.event_registrations.len() >= MAX_HOST_HANDLES_PER_PLUGIN)
            {
                return Err(AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    AbiStatusCode::QuotaExceeded.default_code(),
                    format!("event listener limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
                ));
            }
        }
        let reg_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let once_evict = if (request.flags & c_abi_v1::LISTENER_FLAG_ONCE) != 0 {
            let weak_gens = Arc::downgrade(&self.generations);
            Some(Box::new(move || {
                let removed = weak_gens.upgrade().and_then(|gens| {
                    gens.lock()
                        .get_mut(&gen_token)
                        .and_then(|b| b.event_registrations.remove(&reg_id))
                });
                drop(removed);
            }) as Box<dyn Fn() + Send + Sync>)
        } else {
            None
        };

        struct StaticPrefixState {
            state: AbiOwnedPtr,
            callback: WirePrefixCallbackFn,
            once_evict: Option<Box<dyn Fn() + Send + Sync>>,
        }
        unsafe impl Send for StaticPrefixState {}
        unsafe impl Sync for StaticPrefixState {}

        let owned = Arc::new(StaticPrefixState {
            state: request.state,
            callback: request.callback,
            once_evict,
        });
        let opts = listener_options_from_flags(request.flags);
        let core_mask = cordis_core::event::WireCodecMask::from(request.codec_mask);
        let registration = fctx
            .on_wire_prefix_with(
                request.prefix.to_owned(),
                core_mask,
                move |_ctx, event_name, payload: OpaqueWirePayload| {
                    let owned = Arc::clone(&owned);
                    let event_name_str = event_name.to_owned();
                    async move {
                        if let Some(ref evict) = owned.once_evict {
                            evict();
                        }
                        let raw_slice = payload.bytes.as_slice();
                        if raw_slice.len() > MAX_EVENT_PAYLOAD_BYTES {
                            return Err(WireEventCallbackError(format!(
                                "inbound prefix event payload ({} bytes) exceeds limit ({MAX_EVENT_PAYLOAD_BYTES})",
                                raw_slice.len()
                            )));
                        }
                        let wire_codec = try_wire_codec(payload.codec)
                            .map_err(|e| WireEventCallbackError(e.to_string()))?;
                        let bytes = AbiBytes::from_slice(raw_slice);
                        let abi_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                            let _caller_guard = enter_host_caller_authority(None);
                            (owned.callback)(
                                owned.state.as_ptr(),
                                AbiStr::from(event_name_str.as_str()),
                                wire_codec,
                                bytes,
                                payload.origin_tag.into(),
                            )
                        })
                        .map_err(|e| WireEventCallbackError(e.to_string()))?;
                        match with_host_caller_authority(
                            None,
                            PanicSafeFuture::new(BoundaryPhase::EventCallback, abi_fut),
                        )
                        .await
                        {
                            Ok(AbiOutcome::Ok(opt_env)) => {
                                let resp = match Option::<AbiEnvelope>::from(opt_env) {
                                    Some(env) => {
                                        if env.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                                            return Err(WireEventCallbackError(format!(
                                                "prefix callback reply ({} bytes) exceeds limit ({MAX_EVENT_PAYLOAD_BYTES})",
                                                env.payload.len()
                                            )));
                                        }
                                        let host_owned =
                                            HostOwnedAbiBytes::from_guest(env.payload, None);
                                        Some(OpaqueWirePayload {
                                            codec: cordis_core::event::WireCodecId::from(env.codec),
                                            bytes: host_owned.into_wire_bytes(),
                                            origin_tag: payload.origin_tag,
                                        })
                                    }
                                    None => None,
                                };
                                Ok::<Option<OpaqueWirePayload>, WireEventCallbackError>(resp)
                            }
                            Ok(AbiOutcome::Err(err)) => Err(WireEventCallbackError(
                                err.message.as_str().into_bounded_string(),
                            )),
                            Ok(AbiOutcome::Panicked(diag)) => Err(WireEventCallbackError(
                                diag.as_str().into_bounded_string(),
                            )),
                            Err(e) => Err(WireEventCallbackError(e.to_string())),
                        }
                    }
                },
                opts,
            )
            .map_err(|e| map_foreign_event_registration_error(&e))?;

        let mut gens = self.generations.lock();
        let Some(bucket) = gens.get_mut(&gen_token) else {
            drop(gens);
            registration.remove();
            return Err(AbiError::draining("plugin generation is closed"));
        };
        if bucket.event_registrations.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(gens);
            registration.remove();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("event listener limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        bucket.event_registrations.insert(reg_id, registration);
        Ok(reg_id)
    }

    fn unregister_event(
        &self,
        ctx: &cordis_core::Context,
        registration_id: u64,
    ) -> Result<(), AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let caller_gen = fctx
            .generation_token()
            .ok_or_else(|| AbiError::draining("plugin generation is closed"))?;
        let removed = self
            .generations
            .lock()
            .get_mut(&caller_gen)
            .and_then(|bucket| bucket.event_registrations.remove(&registration_id));
        match removed {
            Some(reg) => {
                reg.remove();
                Ok(())
            }
            None => Err(AbiError::not_found(format!(
                "unknown event registration handle {registration_id}"
            ))),
        }
    }

    fn event_codec_mask(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: &Routing,
    ) -> CodecMask {
        let Ok(fctx) = ForeignContext::try_new(ctx.clone()) else {
            return CodecMask::EMPTY;
        };
        if fctx.validate().is_err() {
            return CodecMask::EMPTY;
        }
        CodecMask::from_bits(
            fctx.event_wire_codec_mask(event_name, routing).bits() & CodecMask::ALL.bits(),
        )
        .unwrap_or(CodecMask::EMPTY)
    }

    fn emit_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<()> {
        if let Err(reason) = validate_identifier_256(event_name) {
            return AbiFuture::err(AbiError::invalid_arg(reason));
        }
        if payload.len() > MAX_EVENT_PAYLOAD_BYTES {
            return AbiFuture::err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "event payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            ));
        }
        let ctx = ctx.clone();
        let event_name = event_name.to_owned();
        let bytes = HostOwnedAbiBytes::from_guest(payload, None).into_wire_bytes();
        AbiFuture::new(async move {
            let fctx = match ForeignContext::try_new(ctx) {
                Ok(f) => f,
                Err(e) => return AbiOutcome::Err(map_foreign_handle_error(&e)),
            };
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(codec),
                bytes,
                origin_tag,
            };
            match fctx.emit_wire(event_name, routing, wire_payload).await {
                Ok(()) => AbiOutcome::Ok(()),
                Err(e) => AbiOutcome::Err(map_foreign_wire_dispatch_error(&e)),
            }
        })
    }

    fn query_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        if let Err(reason) = validate_identifier_256(event_name) {
            return AbiFuture::err(AbiError::invalid_arg(reason));
        }
        if payload.len() > MAX_EVENT_PAYLOAD_BYTES {
            return AbiFuture::err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "event payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            ));
        }
        let ctx = ctx.clone();
        let event_name = event_name.to_owned();
        let bytes = HostOwnedAbiBytes::from_guest(payload, None).into_wire_bytes();
        AbiFuture::new(async move {
            let fctx = match ForeignContext::try_new(ctx) {
                Ok(f) => f,
                Err(e) => return AbiOutcome::Err(map_foreign_handle_error(&e)),
            };
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(codec),
                bytes,
                origin_tag,
            };
            match fctx.query_wire(event_name, routing, wire_payload).await {
                Ok(QueryOutcome::Answer(out)) => match try_wire_codec(out.codec) {
                    Ok(out_codec) => AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
                        out_codec,
                        AbiBytes::from_slice(out.bytes.as_slice()),
                    ))),
                    Err(err) => AbiOutcome::Err(err),
                },
                Ok(QueryOutcome::Miss) => AbiOutcome::Ok(StabbyOption::None()),
                Err(e) => AbiOutcome::Err(map_foreign_wire_dispatch_error(&e)),
            }
        })
    }

    fn waterfall_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<AbiEnvelope> {
        if let Err(reason) = validate_identifier_256(event_name) {
            return AbiFuture::err(AbiError::invalid_arg(reason));
        }
        if payload.len() > MAX_EVENT_PAYLOAD_BYTES {
            return AbiFuture::err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "event payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            ));
        }
        let ctx = ctx.clone();
        let event_name = event_name.to_owned();
        let bytes = HostOwnedAbiBytes::from_guest(payload, None).into_wire_bytes();
        AbiFuture::new(async move {
            let fctx = match ForeignContext::try_new(ctx) {
                Ok(f) => f,
                Err(e) => return AbiOutcome::Err(map_foreign_handle_error(&e)),
            };
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(codec),
                bytes,
                origin_tag,
            };
            match fctx
                .waterfall_wire(event_name, routing, wire_payload, |p| async move {
                    Ok::<OpaqueWirePayload, std::convert::Infallible>(p)
                })
                .await
            {
                Ok(out) => match try_wire_codec(out.codec) {
                    Ok(out_codec) => AbiOutcome::Ok(AbiEnvelope::new(
                        out_codec,
                        AbiBytes::from_slice(out.bytes.as_slice()),
                    )),
                    Err(err) => AbiOutcome::Err(err),
                },
                Err(e) => AbiOutcome::Err(map_foreign_wire_dispatch_error(&e)),
            }
        })
    }

    fn anchor_native_stream(
        &self,
        ctx: &cordis_core::Context,
        initial_credit: u32,
        on_close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Box<dyn Any + Send + Sync>, AbiError> {
        let anchor = CoreStreamAnchor::open_on_core_context(ctx, initial_credit as usize, on_close)
            .map_err(|e| map_stream_error(&e))?;
        Ok(Box::new(anchor))
    }

    fn register_native_stream_rx(
        &self,
        ctx: &cordis_core::Context,
        rx: Arc<dyn WireStreamRxOps>,
        preferred_codec: WireCodec,
    ) -> Result<u64, AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let registry = HostStreamRegistry::for_context(&fctx).map_err(|e| map_stream_error(&e))?;
        registry
            .register_native_rx(ctx, rx, preferred_codec, CordisStreamLimits::default())
            .map_err(|e| map_stream_error(&e))
    }

    fn stream_recv(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let fctx = match ForeignContext::try_new(ctx.clone()) {
            Ok(f) => f,
            Err(e) => return AbiFuture::err(map_foreign_handle_error(&e)),
        };
        let registry = match HostStreamRegistry::for_context(&fctx) {
            Ok(r) => r,
            Err(e) => return AbiFuture::err(map_stream_error(&e)),
        };
        AbiFuture::new(async move {
            if let Err(e) = fctx.validate() {
                return AbiOutcome::Err(map_foreign_handle_error(&e));
            }
            match registry.recv(rx_handle).await {
                Ok(Some((codec, payload))) => {
                    AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
                }
                Ok(None) => AbiOutcome::Ok(StabbyOption::None()),
                Err(e) => AbiOutcome::Err(map_stream_error(&e)),
            }
        })
    }

    fn stream_grant(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
        credit: u32,
    ) -> Result<(), AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        fctx.validate().map_err(|e| map_foreign_handle_error(&e))?;
        let registry = HostStreamRegistry::for_context(&fctx).map_err(|e| map_stream_error(&e))?;
        registry
            .grant(rx_handle, credit)
            .map_err(|e| map_stream_error(&e))
    }

    fn stream_close(&self, ctx: &cordis_core::Context, handle: u64) -> Result<(), AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let registry = HostStreamRegistry::for_context(&fctx).map_err(|e| map_stream_error(&e))?;
        registry.close(handle).map_err(|e| map_stream_error(&e))
    }

    fn stream_prepare_export_rx(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
    ) -> Result<u64, AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let caller_fiber = fctx
            .fiber_projection()
            .map_err(|e| map_foreign_handle_error(&e))?
            .fiber_id()
            .clone();
        let registry = HostStreamRegistry::for_context(&fctx).map_err(|e| map_stream_error(&e))?;
        registry
            .prepare_export_rx(&caller_fiber, rx_handle)
            .map_err(|e| map_stream_error(&e))
    }

    fn stream_claim_rx(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
        transfer_token: u64,
    ) -> Result<(), AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let dest_fiber = fctx
            .fiber_projection()
            .map_err(|e| map_foreign_handle_error(&e))?
            .fiber_id()
            .clone();
        let registry = HostStreamRegistry::for_context(&fctx).map_err(|e| map_stream_error(&e))?;
        registry
            .claim_rx(dest_fiber, rx_handle, transfer_token)
            .map_err(|e| map_stream_error(&e))
    }

    fn stream_close_if_unclaimed(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
        transfer_token: u64,
    ) -> Result<(), AbiError> {
        let fctx =
            ForeignContext::try_new(ctx.clone()).map_err(|e| map_foreign_handle_error(&e))?;
        let registry = HostStreamRegistry::for_context(&fctx).map_err(|e| map_stream_error(&e))?;
        registry
            .close_if_unclaimed(rx_handle, transfer_token)
            .map_err(|e| map_stream_error(&e))
    }
}

/// Handle keeping the runtime's [`NativeBridgeService`] publication alive.
pub struct StabbyBridgeHandle {
    publication: Option<ServicePublication<NativeBridgeService>>,
    table_publication: Option<ServicePublication<SharedNativeAbiTable>>,
    native_abi_table: Arc<NativeAbiTable>,
}

impl StabbyBridgeHandle {
    /// Returns the shared [`NativeAbiTable`] registered on this runtime.
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }
}

impl Drop for StabbyBridgeHandle {
    fn drop(&mut self) {
        if let Some(publication) = self.publication.take() {
            let _ = publication.remove();
        }
        if let Some(table_publication) = self.table_publication.take() {
            let _ = table_publication.remove();
        }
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
    let table_publication = match root.provide(Arc::new(SharedNativeAbiTable(Arc::clone(
        &native_abi_table,
    )))) {
        Ok(pub_guard) => pub_guard,
        Err(err) => {
            let _ = publication.remove();
            return Err(err);
        }
    };
    Ok(StabbyBridgeHandle {
        publication: Some(publication),
        table_publication: Some(table_publication),
        native_abi_table,
    })
}

struct RawNativeEndpoint {
    // `state` drops FIRST (calling guest destructor), then `_library` drops SECOND.
    state: AbiOwnedPtr,
    _library: Option<Arc<dyn Any + Send + Sync>>,
}

// SAFETY: The `cdylib` guarantees its native service endpoint is `Send + Sync`.
unsafe impl Send for RawNativeEndpoint {}
unsafe impl Sync for RawNativeEndpoint {}

struct OwnedNativeLease {
    _svc_ref: cordis_foreign::dual_lane::NativeAbiRef<RawNativeEndpoint>,
}

fn make_native_lease(
    svc_ref: cordis_foreign::dual_lane::NativeAbiRef<RawNativeEndpoint>,
) -> Result<AbiNativeServiceLease, AbiError> {
    let ptr = svc_ref
        .get()
        .map_err(|e| map_native_abi_error(&e))?
        .state
        .as_ptr();
    let lease = AbiOwnedPtr::new(OwnedNativeLease { _svc_ref: svc_ref });
    // SAFETY: `ptr` remains valid for as long as `lease` holds `OwnedNativeLease`.
    Ok(unsafe { AbiNativeServiceLease::new(ptr, lease) })
}

struct SendCleanup {
    cleanup: extern "C" fn(*mut c_void),
    state: AbiOwnedPtr,
    // Keep the loaded cdylib alive until after `state` drops.
    _library: Arc<StabbyLoadedLibrary>,
}

// SAFETY: Cleanup closures registered by `cordis-plugin-sdk` are `Send + 'static`.
unsafe impl Send for SendCleanup {}

struct AsyncCleanupState {
    cleanup: extern "C" fn(*mut c_void) -> AbiFuture<()>,
    state: AbiOwnedPtr,
    _library: Arc<StabbyLoadedLibrary>,
}

unsafe impl Send for AsyncCleanupState {}

struct PortableState {
    state: AbiOwnedPtr,
    dispatch: PortableDispatchFn,
    // Keep the owning cdylib loaded until after `state` drops.
    _library: Option<Arc<StabbyLoadedLibrary>>,
}

// SAFETY: Portable service state registered by `cordis-plugin-sdk` is `Send + Sync`.
unsafe impl Send for PortableState {}
unsafe impl Sync for PortableState {}

unsafe fn bridge_ref<'a>(host_data: *mut c_void) -> Option<&'a StabbyHostBridge> {
    let ptr = host_data as *const StabbyHostBridge;
    if ptr.is_null() || !ptr.is_aligned() {
        return None;
    }
    // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`
    // and remains valid while the `AbiHostContext` is alive.
    Some(unsafe { &*ptr })
}

/// Validates `host_data` and returns a live `&StabbyHostBridge`, failing closed
/// with `InvalidArg` when null/misaligned and `Draining` when the generation is closed.
fn enter_live_bridge<'a>(host_data: *mut c_void) -> Result<&'a StabbyHostBridge, AbiError> {
    let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
        return Err(AbiError::invalid_arg("null host context"));
    };
    bridge
        .context
        .validate()
        .map_err(|e| map_foreign_handle_error(&e))?;
    Ok(bridge)
}

#[inline]
fn stabby_hostcall<T, F>(f: F) -> AbiOutcome<T>
where
    F: FnOnce() -> Result<T, AbiError>,
{
    ffi_guard_with(
        |diag| AbiOutcome::Panicked(AbiStr::from_str_truncated(&diag)),
        || match f() {
            Ok(val) => AbiOutcome::Ok(val),
            Err(err) => AbiOutcome::Err(err),
        },
    )
}

#[inline]
fn stabby_future_hostcall<T, F>(f: F) -> AbiFuture<T>
where
    T: Send + 'static + cordis_plugin_abi::stabby_v1::stabby::IStable,
    F: FnOnce() -> Result<AbiFuture<T>, AbiError>,
{
    ffi_guard_with(
        |diag| AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from_str_truncated(&diag))),
        || match f() {
            Ok(fut) => fut,
            Err(err) => AbiFuture::err(err),
        },
    )
}

fn require_stabby_capability(
    bridge: &StabbyHostBridge,
    name: &str,
    scope: &str,
) -> Result<(), AbiError> {
    if check_scoped_authority_capability(&bridge.authority, name, scope) {
        Ok(())
    } else {
        Err(AbiError::permission_denied(format!(
            "capability `{name}` for scope `{scope}` was not granted"
        )))
    }
}

fn require_stabby_domain_capability(
    bridge: &StabbyHostBridge,
    domain: &str,
) -> Result<(), AbiError> {
    if check_domain_authority_capability(&bridge.authority, domain) {
        Ok(())
    } else {
        Err(AbiError::permission_denied(format!(
            "capability `{domain}` was not granted"
        )))
    }
}

// ---------------------------------------------------------------------------
// `AbiHostVtable` entrypoints (Stabby v4)
// ---------------------------------------------------------------------------

extern "C" fn host_generation(host_data: *mut c_void) -> u64 {
    ffi_guard(0, || {
        let Ok(bridge) = enter_live_bridge(host_data) else {
            return 0;
        };
        bridge.context.generation_token().unwrap_or(0)
    })
}

extern "C" fn host_register_effect(
    host_data: *mut c_void,
    cleanup: extern "C" fn(*mut c_void),
    state: AbiOwnedPtr,
) -> AbiOutcome<()> {
    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        if cordis_core::__internal::fetch_increment_below_usize(
            &bridge.effect_count,
            MAX_HOST_HANDLES_PER_PLUGIN,
        )
        .is_none()
        {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("cleanup effect limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let send_cleanup = SendCleanup {
            cleanup,
            state,
            _library: Arc::clone(&bridge._library),
        };
        bridge
            .context
            .effect_sync(move || {
                let send_cleanup = send_cleanup;
                let res = catch_boundary_panic(BoundaryPhase::Dispose, || {
                    let _caller_guard = enter_host_caller_authority(None);
                    (send_cleanup.cleanup)(send_cleanup.state.as_ptr())
                });
                drop(send_cleanup);
                res.map_err(|e| ExecutorCleanupError::new("stabby-sync-effect", e.to_string()))
            })
            .map(|_| ())
            .map_err(|e| map_foreign_handle_error(&e))
    })
}

extern "C" fn host_register_async_effect(
    host_data: *mut c_void,
    cleanup: extern "C" fn(*mut c_void) -> AbiFuture<()>,
    state: AbiOwnedPtr,
) -> AbiOutcome<()> {
    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        if cordis_core::__internal::fetch_increment_below_usize(
            &bridge.effect_count,
            MAX_HOST_HANDLES_PER_PLUGIN,
        )
        .is_none()
        {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("cleanup effect limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let async_state = AsyncCleanupState {
            cleanup,
            state,
            _library: Arc::clone(&bridge._library),
        };
        bridge
            .context
            .effect(move || async move {
                let async_state = async_state;
                let outcome = match catch_boundary_panic(BoundaryPhase::Dispose, || {
                    let _caller_guard = enter_host_caller_authority(None);
                    (async_state.cleanup)(async_state.state.as_ptr())
                }) {
                    Ok(abi_fut) => match with_host_caller_authority(
                        None,
                        PanicSafeFuture::new(BoundaryPhase::Dispose, abi_fut),
                    )
                    .await
                    {
                        Ok(AbiOutcome::Ok(())) => Ok(()),
                        Ok(AbiOutcome::Err(err)) => Err(ExecutorCleanupError::new(
                            "stabby-async-effect",
                            err.message.as_str().into_bounded_string(),
                        )),
                        Ok(AbiOutcome::Panicked(diag)) => Err(ExecutorCleanupError::new(
                            "stabby-async-effect",
                            diag.as_str().into_bounded_string(),
                        )),
                        Err(e) => Err(ExecutorCleanupError::new(
                            "stabby-async-effect",
                            e.to_string(),
                        )),
                    },
                    Err(e) => Err(ExecutorCleanupError::new(
                        "stabby-async-effect",
                        e.to_string(),
                    )),
                };
                drop(async_state);
                outcome
            })
            .map(|_| ())
            .map_err(|e| map_foreign_handle_error(&e))
    })
}

extern "C" fn host_spawn_task(host_data: *mut c_void, future: AbiFuture<()>) -> AbiOutcome<()> {
    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        if cordis_core::__internal::fetch_increment_below_usize(
            &bridge.spawned_task_count,
            MAX_HOST_HANDLES_PER_PLUGIN,
        )
        .is_none()
        {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("spawned task limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        struct TaskSlotGuard(Arc<AtomicUsize>);
        impl Drop for TaskSlotGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        /// Inline `Unpin` [`AbiFuture<()>`] holder (zero `Box::pin(PanicSafeFuture)`
        /// double allocation) that drops guest futures and `AbiOutcome::Err`
        /// values in-place before `_library` drops (`Spec A2 §4.2`).
        struct LibraryPinnedTask {
            future: Option<AbiFuture<()>>,
            _slot: TaskSlotGuard,
            _library: Arc<StabbyLoadedLibrary>,
        }
        impl Future for LibraryPinnedTask {
            type Output = Result<(), BoundaryError>;

            fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                let Some(mut fut) = self.future.take() else {
                    return Poll::Ready(Ok(()));
                };
                match catch_boundary_panic(BoundaryPhase::FuturePoll, || {
                    let _caller_guard = enter_host_caller_authority(None);
                    Pin::new(&mut fut).poll(cx)
                }) {
                    Ok(Poll::Pending) => {
                        self.future = Some(fut);
                        Poll::Pending
                    }
                    Ok(Poll::Ready(outcome)) => {
                        drop(fut);
                        match outcome {
                            AbiOutcome::Ok(()) => Poll::Ready(Ok(())),
                            AbiOutcome::Err(err) => {
                                drop(err);
                                Poll::Ready(Ok(()))
                            }
                            AbiOutcome::Panicked(diag) => {
                                let diagnostic = diag.as_str().into_bounded_string();
                                drop(diag);
                                Poll::Ready(Err(BoundaryError::Panicked {
                                    phase: BoundaryPhase::FuturePoll,
                                    diagnostic,
                                }))
                            }
                        }
                    }
                    Err(err) => {
                        drop(fut);
                        Poll::Ready(Err(err))
                    }
                }
            }
        }
        let task_future = LibraryPinnedTask {
            future: Some(future),
            _slot: TaskSlotGuard(Arc::clone(&bridge.spawned_task_count)),
            _library: Arc::clone(&bridge._library),
        };
        bridge
            .scope
            .spawn_task(task_future)
            .map(|_| ())
            .map_err(|e| map_boundary_error(&e))
    })
}

extern "C" fn host_provide_service(
    host_data: *mut c_void,
    request: AbiProvideServiceRequest,
) -> AbiOutcome<u64> {
    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        let name_str = request.name.as_str().to_owned();
        validate_identifier_256(&name_str).map_err(AbiError::invalid_arg)?;
        require_stabby_capability(bridge, "service:provide", &name_str)?;

        let native_lane: Option<AbiNativeServiceLane> = request.native_lane.into();
        let portable_lane: Option<AbiPortableServiceLane> = request.portable_lane.into();
        if native_lane.is_none() && portable_lane.is_none() {
            return Err(AbiError::invalid_arg(
                "provide_service requires at least a native_lane or portable_lane",
            ));
        }
        if let Some(ref nl) = native_lane
            && nl.state.is_null()
        {
            return Err(AbiError::invalid_arg("native_lane state must be non-null"));
        }
        if let Some(ref pl) = portable_lane {
            if pl.state.is_null() {
                return Err(AbiError::invalid_arg(
                    "portable_lane state must be non-null",
                ));
            }
            if pl.codec_mask.is_empty() {
                return Err(AbiError::invalid_arg(
                    "portable_lane codec_mask must be non-empty",
                ));
            }
        }

        // Pre-flight quota check BEFORE `ensure_library_keepalive()` (`Spec A2 §4.1`).
        if bridge.generation_state.publications.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("service publication table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }
        bridge.ensure_library_keepalive()?;

        let mut payload = MultiLanePayload::new();
        let mut staged_native = None;

        if let Some(nl) = native_lane {
            let contract = NativeAbiContract::new(
                "stabby",
                STABBY_ABI_VERSION_STR,
                &name_str,
                &nl.type_report,
            );
            let endpoint = Arc::new(RawNativeEndpoint {
                state: nl.state,
                _library: Some(Arc::clone(&bridge._library) as Arc<dyn Any + Send + Sync>),
            });
            let staged = bridge
                .native_abi_table
                .stage_entry(&bridge.context, &contract, endpoint)
                .map_err(|e| map_native_abi_error(&e))?;
            let (local_contract, local_value) = staged.lane_parts();
            payload = payload.with_executor_local(local_contract, local_value);
            staged_native = Some(staged);
        }

        if let Some(pl) = portable_lane {
            let p_contract = default_portable_contract(&name_str).map_err(AbiError::invalid_arg)?;
            let fp: Option<ContractFingerprint> = pl.contract_fingerprint.into();
            let p_endpoint = build_portable_endpoint_for_ffi(
                pl.codec_mask,
                fp,
                pl.state,
                pl.dispatch,
                Some(Arc::clone(&bridge._library)),
            );
            payload = payload.with_portable(
                p_contract,
                cordis_core::event::WireCodecMask::from(pl.codec_mask),
                fp.map(|f| f.0),
                p_endpoint,
            );
        }

        let publication = bridge
            .context
            .provide_multi_lane(ServiceName::from(name_str), payload)
            .map_err(|e| map_multi_lane_publish_error(&e))?;
        let committed = staged_native.map(|s| s.commit());
        let guard = MultiLanePublicationGuard::new(publication, committed);
        let mut pubs = bridge.generation_state.publications.lock();
        if pubs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(pubs);
            let _ = guard.remove();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("service publication table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }
        let pub_id = bridge
            .generation_state
            .next_pub_id
            .fetch_add(1, Ordering::Relaxed);
        pubs.insert(pub_id, guard);
        Ok(pub_id)
    })
}

extern "C" fn host_unpublish_service(host_data: *mut c_void, pub_id: u64) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return Err(AbiError::invalid_arg("null host context"));
        };
        let removed = bridge.generation_state.publications.lock().remove(&pub_id);
        let Some(guard) = removed else {
            return Ok(());
        };
        match guard.remove() {
            Ok(())
            | Err(
                MultiLaneControlError::StalePublication { .. }
                | MultiLaneControlError::MutationClosed { .. },
            ) => Ok(()),
            Err(err) => Err(map_multi_lane_control_error(&err)),
        }
    })
}

extern "C" fn host_lookup_native_service(
    host_data: *mut c_void,
    name: AbiStr,
    abi_report: AbiTypeReport,
) -> AbiOutcome<AbiNativeServiceLease> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let name_str = name.as_str();
        validate_identifier_256(name_str).map_err(AbiError::invalid_arg)?;
        require_stabby_capability(bridge, "service:call", name_str)?;
        let contract =
            NativeAbiContract::new("stabby", STABBY_ABI_VERSION_STR, name_str, &abi_report);
        let svc_ref = bridge
            .native_abi_table
            .try_get::<RawNativeEndpoint>(
                &bridge.context,
                &ServiceName::from(name_str.to_owned()),
                &contract,
            )
            .map_err(|e| map_native_abi_error(&e))?;
        make_native_lease(svc_ref)
    })
}

extern "C" fn host_portable_service_codec_mask(
    host_data: *mut c_void,
    name: AbiStr,
) -> AbiOutcome<CodecMask> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let name_str = name.as_str();
        validate_identifier_256(name_str).map_err(AbiError::invalid_arg)?;
        require_stabby_capability(bridge, "service:call", name_str)?;
        let contract = default_portable_contract(name_str).map_err(AbiError::invalid_arg)?;
        let svc_ref = bridge
            .context
            .try_portable(&ServiceName::from(name_str.to_owned()), &contract)
            .map_err(|e| map_portable_service_error(&e))?;
        Ok(
            CodecMask::from_bits(svc_ref.codec_mask().bits() & CodecMask::ALL.bits())
                .unwrap_or(CodecMask::EMPTY),
        )
    })
}

extern "C" fn host_call_portable_service(
    host_data: *mut c_void,
    name: AbiStr,
    contract_fingerprint: StabbyOption<ContractFingerprint>,
    codec: WireCodec,
    method: AbiStr,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    stabby_future_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let name_str = name.as_str().to_owned();
        validate_identifier_256(&name_str).map_err(AbiError::invalid_arg)?;
        require_stabby_capability(bridge, "service:call", &name_str)?;
        let method_str = method.as_str().to_owned();
        validate_identifier_256(&method_str).map_err(AbiError::invalid_arg)?;
        if payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "portable payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            ));
        }
        let payload_vec = payload.as_slice().to_vec();
        let fp: Option<ContractFingerprint> = contract_fingerprint.into();
        let context = bridge.context.clone();
        let cache = Arc::clone(&bridge.codec_cache);
        let realm_id = bridge.realm_id;
        let caller_authority = Arc::clone(&bridge.authority);
        let waker_lease = bridge.waker_lease();

        Ok(abi_future_with_optional_lease(waker_lease, async move {
            if let Err(e) = context.validate() {
                return AbiOutcome::Err(map_foreign_handle_error(&e));
            }
            let Ok(contract) = default_portable_contract(name_str.as_str()) else {
                return AbiOutcome::Err(AbiError::invalid_arg("invalid portable contract"));
            };
            let service_name = ServiceName::from(name_str);
            let target = CodecCacheTarget {
                realm_key: realm_id,
                context: &context,
                name: &service_name,
                contract: &contract,
                fingerprint: fp,
            };
            match with_host_caller_authority(
                Some(caller_authority),
                cache.call_with_fixed_codec_invalidation(
                    target,
                    CodecId::from(codec),
                    &method_str,
                    payload_vec,
                ),
            )
            .await
            {
                Ok(resp_bytes) => {
                    AbiOutcome::Ok(AbiEnvelope::new(codec, AbiBytes::from_vec(resp_bytes)))
                }
                Err(err) => AbiOutcome::Err(map_codec_service_error(&err)),
            }
        }))
    })
}

extern "C" fn host_list_portable_services(
    host_data: *mut c_void,
) -> AbiOutcome<StabbyVec<AbiPortableServiceEntry>> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let entries = collect_visible_portable_services(&bridge.context, Some(&bridge.authority))?;
        let mut out = StabbyVec::with_capacity(entries.len());
        for entry in entries {
            out.push(entry);
        }
        Ok(out)
    })
}

extern "C" fn host_observe_portable_services(
    host_data: *mut c_void,
    state: AbiOwnedPtr,
    callback: PortableServiceObserverFn,
) -> AbiOutcome<u64> {
    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        if bridge.generation_state.portable_observers.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("portable observer limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        bridge.ensure_library_keepalive()?;
        let record = spawn_portable_service_observer(
            &bridge.context,
            Some(Arc::clone(&bridge.authority)),
            state,
            callback,
            Some(Arc::clone(&bridge._library)),
        )?;
        let mut obs = bridge.generation_state.portable_observers.lock();
        if obs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(obs);
            record.retire();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("portable observer limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let id = bridge
            .generation_state
            .next_observer_id
            .fetch_add(1, Ordering::Relaxed);
        obs.insert(id, record);
        Ok(id)
    })
}

extern "C" fn host_unregister_portable_observer(
    host_data: *mut c_void,
    observer_id: u64,
) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let removed = bridge
            .generation_state
            .portable_observers
            .lock()
            .remove(&observer_id);
        match removed {
            Some(record) => {
                record.retire();
                Ok(())
            }
            None => Err(AbiError::not_found(format!(
                "unknown portable service observer handle {observer_id}"
            ))),
        }
    })
}

extern "C" fn host_register_event_listener(
    host_data: *mut c_void,
    event_name: AbiStr,
    role: u8,
    flags: u8,
    codec_mask: CodecMask,
    state: AbiOwnedPtr,
    callback: EventCallbackFn,
) -> AbiOutcome<u64> {
    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        validate_identifier_256(event_name.as_str()).map_err(AbiError::invalid_arg)?;
        require_stabby_capability(bridge, "event:subscribe", event_name.as_str())?;
        if bridge.generation_state.event_registrations.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }
        let reg_id = bridge
            .generation_state
            .next_reg_id
            .fetch_add(1, Ordering::Relaxed);
        let once_evict = if (flags & c_abi_v1::LISTENER_FLAG_ONCE) != 0 {
            let weak_state = Arc::downgrade(&bridge.generation_state);
            Some(Box::new(move || {
                let removed = weak_state
                    .upgrade()
                    .and_then(|st| st.event_registrations.lock().remove(&reg_id));
                drop(removed);
            }) as Box<dyn Fn() + Send + Sync>)
        } else {
            None
        };
        let registration = register_wire_event_on_foreign(
            &bridge.context,
            WireEventRegSpec {
                event_name: event_name.as_str(),
                role,
                flags,
                codec_mask,
                state,
                callback,
                once_evict,
                library: Some(Arc::clone(&bridge._library)),
            },
        )?;
        let mut regs = bridge.generation_state.event_registrations.lock();
        if regs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(regs);
            registration.remove();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }
        regs.insert(reg_id, registration);
        Ok(reg_id)
    })
}

extern "C" fn host_unregister_event(
    host_data: *mut c_void,
    registration_id: u64,
) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let removed = bridge
            .generation_state
            .event_registrations
            .lock()
            .remove(&registration_id);
        match removed {
            Some(registration) => {
                registration.remove();
                Ok(())
            }
            None => Err(AbiError::not_found(format!(
                "unknown event registration handle {registration_id}"
            ))),
        }
    })
}

extern "C" fn host_event_codec_mask(
    host_data: *mut c_void,
    event_name: AbiStr,
    target_scope: StabbyOption<u64>,
) -> CodecMask {
    ffi_guard(CodecMask::EMPTY, || {
        let Ok(bridge) = enter_live_bridge(host_data) else {
            return CodecMask::EMPTY;
        };
        let ev = event_name.as_str();
        let allowed = check_scoped_authority_capability(&bridge.authority, "event:emit", ev)
            || check_scoped_authority_capability(&bridge.authority, "event:query", ev)
            || check_scoped_authority_capability(&bridge.authority, "event:waterfall", ev)
            || check_scoped_authority_capability(&bridge.authority, "event:subscribe", ev);
        if !allowed {
            return CodecMask::EMPTY;
        }
        let routing = match Option::<u64>::from(target_scope) {
            None => Routing::Unscoped,
            Some(scope_id) => {
                let Some(scope) = bridge.generation_state.handles.get_scope(scope_id) else {
                    return CodecMask::EMPTY;
                };
                Routing::Scoped(scope)
            }
        };
        CodecMask::from_bits(
            bridge.context.event_wire_codec_mask(ev, &routing).bits() & CodecMask::ALL.bits(),
        )
        .unwrap_or(CodecMask::EMPTY)
    })
}

extern "C" fn host_on_wire_prefix(
    host_data: *mut c_void,
    prefix: AbiStr,
    flags: u8,
    codec_mask: CodecMask,
    state: AbiOwnedPtr,
    callback: WirePrefixCallbackFn,
) -> AbiOutcome<u64> {
    struct OwnedWirePrefixState {
        state: AbiOwnedPtr,
        authority: Arc<PluginAuthority>,
        once_evict: Option<Box<dyn Fn() + Send + Sync>>,
        // Last field: dropped AFTER `state` finishes its guest destructor.
        _library: Arc<StabbyLoadedLibrary>,
    }
    unsafe impl Send for OwnedWirePrefixState {}
    unsafe impl Sync for OwnedWirePrefixState {}

    stabby_hostcall(move || {
        let bridge = enter_live_bridge(host_data)?;
        if !prefix.as_str().is_empty() {
            validate_identifier_256(prefix.as_str()).map_err(AbiError::invalid_arg)?;
        }
        if prefix.as_str().is_empty() {
            require_stabby_domain_capability(bridge, "event:subscribe")?;
        } else {
            require_stabby_capability(bridge, "event:subscribe", prefix.as_str())?;
        }
        if codec_mask.is_empty() {
            return Err(AbiError::invalid_arg("prefix codec_mask must be non-empty"));
        }
        if (flags & !KNOWN_LISTENER_FLAGS) != 0 {
            return Err(AbiError::invalid_arg(format!(
                "unknown event listener flags `0x{:02x}`",
                flags
            )));
        }
        // Pre-flight quota check BEFORE `ensure_library_keepalive()` & Core registration (`Spec A2 §4.1`).
        if bridge.generation_state.event_registrations.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }
        bridge.ensure_library_keepalive()?;

        let reg_id = bridge
            .generation_state
            .next_reg_id
            .fetch_add(1, Ordering::Relaxed);
        let once_evict = if (flags & c_abi_v1::LISTENER_FLAG_ONCE) != 0 {
            let weak_state = Arc::downgrade(&bridge.generation_state);
            Some(Box::new(move || {
                let removed = weak_state
                    .upgrade()
                    .and_then(|st| st.event_registrations.lock().remove(&reg_id));
                drop(removed);
            }) as Box<dyn Fn() + Send + Sync>)
        } else {
            None
        };

        let owned = Arc::new(OwnedWirePrefixState {
            state,
            authority: Arc::clone(&bridge.authority),
            once_evict,
            _library: Arc::clone(&bridge._library),
        });
        let opts = listener_options_from_flags(flags);
        let core_mask = cordis_core::event::WireCodecMask::from(codec_mask);
        let registration = bridge
            .context
            .on_wire_prefix_with(
                prefix.as_str().to_owned(),
                core_mask,
                move |_ctx, event_name, payload: OpaqueWirePayload| {
                    let owned = Arc::clone(&owned);
                    let event_name_str = event_name.to_owned();
                    async move {
                        if let Some(ref evict) = owned.once_evict {
                            evict();
                        }
                        if !check_scoped_authority_capability(
                            &owned.authority,
                            "event:subscribe",
                            &event_name_str,
                        ) {
                            return Err(WireEventCallbackError(format!(
                                "capability `event:subscribe` for scope `{event_name_str}` was not granted"
                            )));
                        }
                        let raw_slice = payload.bytes.as_slice();
                        if raw_slice.len() > MAX_EVENT_PAYLOAD_BYTES {
                            return Err(WireEventCallbackError(format!(
                                "inbound prefix event payload ({} bytes) exceeds limit ({MAX_EVENT_PAYLOAD_BYTES})",
                                raw_slice.len()
                            )));
                        }
                        let wire_codec = try_wire_codec(payload.codec)
                            .map_err(|e| WireEventCallbackError(e.to_string()))?;
                        let bytes = AbiBytes::from_slice(raw_slice);
                        let abi_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                            let _caller_guard = enter_host_caller_authority(None);
                            callback(
                                owned.state.as_ptr(),
                                AbiStr::from(event_name_str.as_str()),
                                wire_codec,
                                bytes,
                                payload.origin_tag.into(),
                            )
                        })
                        .map_err(|e| WireEventCallbackError(e.to_string()))?;
                        match with_host_caller_authority(
                            None,
                            PanicSafeFuture::new(BoundaryPhase::EventCallback, abi_fut),
                        )
                        .await
                        {
                            Ok(AbiOutcome::Ok(opt_env)) => {
                                let resp = match Option::<AbiEnvelope>::from(opt_env) {
                                    Some(env) => {
                                        if env.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                                            return Err(WireEventCallbackError(format!(
                                                "prefix callback reply ({} bytes) exceeds limit ({MAX_EVENT_PAYLOAD_BYTES})",
                                                env.payload.len()
                                            )));
                                        }
                                        let host_owned = HostOwnedAbiBytes::from_guest(
                                            env.payload,
                                            Some(Arc::clone(&owned._library)),
                                        );
                                        Some(OpaqueWirePayload {
                                            codec: cordis_core::event::WireCodecId::from(env.codec),
                                            bytes: host_owned.into_wire_bytes(),
                                            origin_tag: payload.origin_tag,
                                        })
                                    }
                                    None => None,
                                };
                                Ok::<Option<OpaqueWirePayload>, WireEventCallbackError>(resp)
                            }
                            Ok(AbiOutcome::Err(err)) => Err(WireEventCallbackError(
                                err.message.as_str().into_bounded_string(),
                            )),
                            Ok(AbiOutcome::Panicked(diagnostic)) => Err(WireEventCallbackError(
                                diagnostic.as_str().into_bounded_string(),
                            )),
                            Err(e) => Err(WireEventCallbackError(e.to_string())),
                        }
                    }
                },
                opts,
            )
            .map_err(|e| map_foreign_event_registration_error(&e))?;

        let mut regs = bridge.generation_state.event_registrations.lock();
        if regs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            drop(regs);
            registration.remove();
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }
        regs.insert(reg_id, registration);
        Ok(reg_id)
    })
}

struct ParsedFfiWireEventArgs {
    context: ForeignContext,
    event_name: String,
    routing: Routing,
    wire_payload: OpaqueWirePayload,
    waker_lease: Option<Arc<dyn Any + Send + Sync>>,
}

fn parse_ffi_wire_event_args(
    host_data: *mut c_void,
    capability: &str,
    event_name: AbiStr,
    target_scope: StabbyOption<u64>,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> Result<ParsedFfiWireEventArgs, AbiError> {
    let bridge = enter_live_bridge(host_data)?;
    validate_identifier_256(event_name.as_str()).map_err(AbiError::invalid_arg)?;
    require_stabby_capability(bridge, capability, event_name.as_str())?;
    if payload.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(AbiError::new(
            AbiStatusCode::QuotaExceeded,
            AbiStatusCode::QuotaExceeded.default_code(),
            format!(
                "event payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                payload.len()
            ),
        ));
    }
    let routing = match Option::<u64>::from(target_scope) {
        None => Routing::Unscoped,
        Some(scope_id) => {
            let Some(scope) = bridge.generation_state.handles.get_scope(scope_id) else {
                return Err(AbiError::invalid_arg(format!(
                    "unknown scope handle {scope_id}"
                )));
            };
            Routing::Scoped(scope)
        }
    };
    let owned = HostOwnedAbiBytes::from_guest(payload, Some(Arc::clone(&bridge._library)));
    Ok(ParsedFfiWireEventArgs {
        context: bridge.context.clone(),
        event_name: event_name.as_str().to_owned(),
        routing,
        wire_payload: OpaqueWirePayload {
            codec: cordis_core::event::WireCodecId::from(codec),
            bytes: owned.into_wire_bytes(),
            origin_tag: origin_tag.into(),
        },
        waker_lease: bridge.waker_lease(),
    })
}

extern "C" fn host_emit_event(
    host_data: *mut c_void,
    event_name: AbiStr,
    target_scope: StabbyOption<u64>,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<()> {
    stabby_future_hostcall(|| {
        let parsed = parse_ffi_wire_event_args(
            host_data,
            "event:emit",
            event_name,
            target_scope,
            codec,
            payload,
            origin_tag,
        )?;
        Ok(abi_future_with_optional_lease(
            parsed.waker_lease,
            async move {
                match parsed
                    .context
                    .emit_wire(parsed.event_name, parsed.routing, parsed.wire_payload)
                    .await
                {
                    Ok(()) => AbiOutcome::Ok(()),
                    Err(e) => AbiOutcome::Err(map_foreign_wire_dispatch_error(&e)),
                }
            },
        ))
    })
}

extern "C" fn host_query_event(
    host_data: *mut c_void,
    event_name: AbiStr,
    target_scope: StabbyOption<u64>,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    stabby_future_hostcall(|| {
        let parsed = parse_ffi_wire_event_args(
            host_data,
            "event:query",
            event_name,
            target_scope,
            codec,
            payload,
            origin_tag,
        )?;
        Ok(abi_future_with_optional_lease(
            parsed.waker_lease,
            async move {
                match parsed
                    .context
                    .query_wire(parsed.event_name, parsed.routing, parsed.wire_payload)
                    .await
                {
                    Ok(QueryOutcome::Answer(out)) => match try_wire_codec(out.codec) {
                        Ok(out_codec) => AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
                            out_codec,
                            AbiBytes::from_slice(out.bytes.as_slice()),
                        ))),
                        Err(err) => AbiOutcome::Err(err),
                    },
                    Ok(QueryOutcome::Miss) => AbiOutcome::Ok(StabbyOption::None()),
                    Err(e) => AbiOutcome::Err(map_foreign_wire_dispatch_error(&e)),
                }
            },
        ))
    })
}

extern "C" fn host_waterfall_event(
    host_data: *mut c_void,
    event_name: AbiStr,
    target_scope: StabbyOption<u64>,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<AbiEnvelope> {
    stabby_future_hostcall(|| {
        let parsed = parse_ffi_wire_event_args(
            host_data,
            "event:waterfall",
            event_name,
            target_scope,
            codec,
            payload,
            origin_tag,
        )?;
        Ok(abi_future_with_optional_lease(
            parsed.waker_lease,
            async move {
                match parsed
                    .context
                    .waterfall_wire(
                        parsed.event_name,
                        parsed.routing,
                        parsed.wire_payload,
                        |p| async move { Ok::<OpaqueWirePayload, std::convert::Infallible>(p) },
                    )
                    .await
                {
                    Ok(out) => match try_wire_codec(out.codec) {
                        Ok(out_codec) => AbiOutcome::Ok(AbiEnvelope::new(
                            out_codec,
                            AbiBytes::from_slice(out.bytes.as_slice()),
                        )),
                        Err(err) => AbiOutcome::Err(err),
                    },
                    Err(e) => AbiOutcome::Err(map_foreign_wire_dispatch_error(&e)),
                }
            },
        ))
    })
}

extern "C" fn host_new_service_realm(host_data: *mut c_void) -> AbiOutcome<u64> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let realm = bridge
            .context
            .new_service_realm()
            .map_err(|e| map_foreign_handle_error(&e))?;
        bridge
            .generation_state
            .handles
            .insert_realm(realm)
            .ok_or_else(|| {
                AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    AbiStatusCode::QuotaExceeded.default_code(),
                    format!(
                        "service realm handle table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                    ),
                )
            })
    })
}

extern "C" fn host_with_isolated_service(
    host_data: *mut c_void,
    name: AbiStr,
) -> AbiOutcome<*mut c_void> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        validate_identifier_256(name.as_str()).map_err(AbiError::invalid_arg)?;
        let child_ctx = bridge
            .context
            .with_isolated_service(ServiceName::from(name.as_str().to_owned()))
            .map_err(|e| map_foreign_handle_error(&e))?;
        let child_bridge = bridge.derive_child(child_ctx, true)?;
        Ok(Arc::into_raw(child_bridge) as *mut c_void)
    })
}

extern "C" fn host_with_service_realms(
    host_data: *mut c_void,
    mappings: StabbyVec<AbiRealmMapping>,
) -> AbiOutcome<*mut c_void> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let slice = mappings.as_slice();
        if slice.len() > MAX_HOST_HANDLES_PER_PLUGIN {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "realm mapping count ({}) exceeds limit of {MAX_HOST_HANDLES_PER_PLUGIN}",
                    slice.len()
                ),
            ));
        }
        let mut resolved = Vec::with_capacity(slice.len());
        for mapping in slice {
            validate_identifier_256(mapping.service_name.as_str())
                .map_err(AbiError::invalid_arg)?;
            let Some(realm) = bridge
                .generation_state
                .handles
                .get_realm(mapping.realm_handle)
            else {
                return Err(AbiError::invalid_arg(format!(
                    "unknown service realm handle {}",
                    mapping.realm_handle
                )));
            };
            resolved.push((
                ServiceName::from(mapping.service_name.as_str().to_owned()),
                realm,
            ));
        }

        match bridge.context.with_service_realms(resolved) {
            Ok(Ok(child_ctx)) => {
                let child_bridge = bridge.derive_child(child_ctx, true)?;
                Ok(Arc::into_raw(child_bridge) as *mut c_void)
            }
            Ok(Err(err)) => Err(AbiError::invalid_arg(err.to_string())),
            Err(e) => Err(map_foreign_handle_error(&e)),
        }
    })
}

extern "C" fn host_scope(host_data: *mut c_void) -> AbiOutcome<u64> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let scope = bridge
            .context
            .scope()
            .map_err(|e| map_foreign_handle_error(&e))?;
        bridge
            .generation_state
            .handles
            .insert_scope(scope)
            .ok_or_else(|| {
                AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    AbiStatusCode::QuotaExceeded.default_code(),
                    format!("scope handle table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                )
            })
    })
}

extern "C" fn host_with_child_scope(host_data: *mut c_void) -> AbiOutcome<*mut c_void> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let child_ctx = bridge
            .context
            .with_child_scope()
            .map_err(|e| map_foreign_handle_error(&e))?;
        let child_bridge = bridge.derive_child(child_ctx, false)?;
        Ok(Arc::into_raw(child_bridge) as *mut c_void)
    })
}

extern "C" fn host_drop_handle(host_data: *mut c_void, handle_kind: AbiHandleKind, handle_id: u64) {
    ffi_guard((), || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return;
        };
        match handle_kind {
            AbiHandleKind::ServiceRealm => bridge.generation_state.handles.remove_realm(handle_id),
            AbiHandleKind::Scope => bridge.generation_state.handles.remove_scope(handle_id),
        }
    });
}

extern "C" fn host_log(host_data: *mut c_void, level: LogLevel, target: AbiStr, message: AbiStr) {
    ffi_guard((), || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return;
        };
        let target_str = target.as_str();
        let msg = message.as_str();
        let core_level = match level {
            LogLevel::Error => CoreLogLevel::Error,
            LogLevel::Warn => CoreLogLevel::Warn,
            LogLevel::Info => CoreLogLevel::Info,
            LogLevel::Debug | LogLevel::Trace => CoreLogLevel::Debug,
        };
        let logger = bridge.context.logger();
        if target_str.is_empty() {
            logger.log(core_level, msg);
        } else {
            logger.with_name(target_str).log(core_level, msg);
        }
    });
}

extern "C" fn host_clone_host(host_data: *mut c_void) -> *mut c_void {
    ffi_guard(std::ptr::null_mut(), || {
        let ptr = host_data as *const StabbyHostBridge;
        if ptr.is_null() || !ptr.is_aligned() {
            return std::ptr::null_mut();
        }
        // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`.
        unsafe {
            Arc::increment_strong_count(ptr);
        }
        host_data
    })
}

extern "C" fn host_drop_host(host_data: *mut c_void) {
    ffi_guard((), || {
        let ptr = host_data as *const StabbyHostBridge;
        if ptr.is_null() || !ptr.is_aligned() {
            return;
        }
        // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`.
        unsafe {
            drop(Arc::from_raw(ptr));
        }
    });
}

extern "C" fn host_caller_plugin_id(host_data: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>> {
    stabby_hostcall(|| {
        let _bridge = enter_live_bridge(host_data)?;
        Ok(match current_host_caller_authority() {
            Some(caller) => StabbyOption::Some(AbiStr::from(caller.plugin_id())),
            None => StabbyOption::None(),
        })
    })
}

extern "C" fn host_caller_has_permission(host_data: *mut c_void, permission_id: AbiStr) -> bool {
    ffi_guard(false, || {
        let Ok(_bridge) = enter_live_bridge(host_data) else {
            return false;
        };
        let perm = permission_id.as_str();
        current_host_caller_authority()
            .is_some_and(|caller| caller.checker().check_scoped_permission(perm))
    })
}

extern "C" fn host_container_dir(
    host_data: *mut c_void,
    kind: AbiContainerDirKind,
) -> AbiOutcome<AbiStr> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        require_stabby_domain_capability(bridge, "fs:read")?;
        let dir_kind = ContainerDirKind::from(kind);
        let Some(dirs) = bridge.authority.container_dirs() else {
            return Err(AbiError::not_found(
                "container_dirs not configured for this plugin instance",
            ));
        };
        let path = dirs.get(dir_kind);
        bridge
            .authority
            .checker()
            .check_fs_path(path, FsAccessMode::Read)
            .map_err(|e| AbiError::permission_denied(e.to_string()))?;
        let Some(utf8) = path.to_str() else {
            return Err(AbiError::invalid_arg(
                "container_dir path is not valid UTF-8",
            ));
        };
        Ok(AbiStr::from(utf8))
    })
}

extern "C" fn host_stream_open(
    host_data: *mut c_void,
    initial_credit: u32,
) -> AbiOutcome<AbiStreamPair> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        let limits = CordisStreamLimits::default();
        let (tx_handle, rx_handle) = registry
            .open_wire_stream(&bridge.context, initial_credit, limits)
            .map_err(|e| map_stream_error(&e))?;
        Ok(AbiStreamPair {
            tx_handle,
            rx_handle,
        })
    })
}

extern "C" fn host_stream_send(
    host_data: *mut c_void,
    tx_handle: u64,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<()> {
    stabby_future_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        let max_frame_bytes = registry
            .tx_max_frame_bytes(tx_handle)
            .map_err(|e| map_stream_error(&e))?;
        if payload.len() > max_frame_bytes {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                AbiStatusCode::QuotaExceeded.default_code(),
                format!(
                    "stream frame size {} bytes exceeds max_frame_bytes limit ({max_frame_bytes})",
                    payload.len()
                ),
            ));
        }
        let host_payload = payload.ensure_host_owned();
        let context = bridge.context.clone();
        let waker_lease = bridge.waker_lease();
        Ok(abi_future_with_optional_lease(waker_lease, async move {
            if let Err(e) = context.validate() {
                return AbiOutcome::Err(map_foreign_handle_error(&e));
            }
            match registry.send(tx_handle, codec, host_payload).await {
                Ok(()) => AbiOutcome::Ok(()),
                Err(err) => AbiOutcome::Err(map_stream_error(&err)),
            }
        }))
    })
}

extern "C" fn host_stream_recv(
    host_data: *mut c_void,
    rx_handle: u64,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    stabby_future_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        let context = bridge.context.clone();
        let waker_lease = bridge.waker_lease();
        Ok(abi_future_with_optional_lease(waker_lease, async move {
            if let Err(e) = context.validate() {
                return AbiOutcome::Err(map_foreign_handle_error(&e));
            }
            match registry.recv(rx_handle).await {
                Ok(Some((codec, payload))) => {
                    AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
                }
                Ok(None) => AbiOutcome::Ok(StabbyOption::None()),
                Err(err) => AbiOutcome::Err(map_stream_error(&err)),
            }
        }))
    })
}

extern "C" fn host_stream_grant(
    host_data: *mut c_void,
    rx_handle: u64,
    credit: u32,
) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        registry
            .grant(rx_handle, credit)
            .map_err(|e| map_stream_error(&e))
    })
}

extern "C" fn host_stream_close(host_data: *mut c_void, handle: u64) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        registry.close(handle).map_err(|e| map_stream_error(&e))
    })
}

extern "C" fn host_stream_prepare_export_rx(
    host_data: *mut c_void,
    rx_handle: u64,
) -> AbiOutcome<u64> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let caller_fiber = bridge
            .context
            .fiber_projection()
            .map_err(|e| map_foreign_handle_error(&e))?
            .fiber_id()
            .clone();
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        registry
            .prepare_export_rx(&caller_fiber, rx_handle)
            .map_err(|e| map_stream_error(&e))
    })
}

extern "C" fn host_stream_claim_rx(
    host_data: *mut c_void,
    rx_handle: u64,
    transfer_token: u64,
) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let dest_fiber = bridge
            .context
            .fiber_projection()
            .map_err(|e| map_foreign_handle_error(&e))?
            .fiber_id()
            .clone();
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        registry
            .claim_rx(dest_fiber, rx_handle, transfer_token)
            .map_err(|e| map_stream_error(&e))
    })
}

extern "C" fn host_stream_close_if_unclaimed(
    host_data: *mut c_void,
    rx_handle: u64,
    transfer_token: u64,
) -> AbiOutcome<()> {
    stabby_hostcall(|| {
        let bridge = enter_live_bridge(host_data)?;
        let registry =
            HostStreamRegistry::for_context(&bridge.context).map_err(|e| map_stream_error(&e))?;
        registry
            .close_if_unclaimed(rx_handle, transfer_token)
            .map_err(|e| map_stream_error(&e))
    })
}

static STABBY_HOST_VTABLE: AbiHostVtable = AbiHostVtable {
    generation: host_generation,
    register_effect: host_register_effect,
    register_async_effect: host_register_async_effect,
    spawn_task: host_spawn_task,
    provide_service: host_provide_service,
    unpublish_service: host_unpublish_service,
    lookup_native_service: host_lookup_native_service,
    portable_service_codec_mask: host_portable_service_codec_mask,
    call_portable_service: host_call_portable_service,
    list_portable_services: host_list_portable_services,
    observe_portable_services: host_observe_portable_services,
    unregister_portable_observer: host_unregister_portable_observer,
    register_event_listener: host_register_event_listener,
    unregister_event: host_unregister_event,
    event_codec_mask: host_event_codec_mask,
    on_wire_prefix: host_on_wire_prefix,
    emit_event: host_emit_event,
    query_event: host_query_event,
    waterfall_event: host_waterfall_event,
    new_service_realm: host_new_service_realm,
    with_isolated_service: host_with_isolated_service,
    with_service_realms: host_with_service_realms,
    scope: host_scope,
    with_child_scope: host_with_child_scope,
    drop_handle: host_drop_handle,
    log: host_log,
    clone_host: host_clone_host,
    drop_host: host_drop_host,
    caller_plugin_id: host_caller_plugin_id,
    caller_has_permission: host_caller_has_permission,
    container_dir: host_container_dir,
    stream_open: host_stream_open,
    stream_send: host_stream_send,
    stream_recv: host_stream_recv,
    stream_grant: host_stream_grant,
    stream_close: host_stream_close,
    stream_prepare_export_rx: host_stream_prepare_export_rx,
    stream_claim_rx: host_stream_claim_rx,
    stream_close_if_unclaimed: host_stream_close_if_unclaimed,
};

#[cfg(test)]
mod tests;
