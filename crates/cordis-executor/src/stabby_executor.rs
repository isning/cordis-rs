//! Dynamic `cdylib` plugin executor backed by `stabby` v3 runtime ABI layout
//! verification, host-driven [`AbiFuture`] polling, atomic multi-lane service
//! publication, direct per-`EventName` wire-bucket routing, Root-Context-scoped
//! 64-shard generational `around` continuation slab, and FFI panic containment.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use cordis_core::event::{
    DispatchError, Next as CoreNext, OpaqueWirePayload, QueryOutcome, Routing, WireBytes,
    WireEvent, around, mapper, observer, responder,
};
use cordis_core::logger::Level as CoreLogLevel;
use cordis_core::service::{
    MultiLanePayload, PortableServiceFailure, Service as CoreService, ServiceName,
    ServicePublication, ServicePublishError,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::PluginAuthority;
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::core_bridge::{
    NativeBridgeOps, NativeBridgeService, ProvideServiceRequest, ROLE_AROUND, ROLE_MAPPER,
    ROLE_OBSERVER, ROLE_RESPONDER, UnpublishFn, WireStreamRxOps,
};
use cordis_plugin_abi::stabby_v1::{
    ABI_FLAG_SAFE_UNLOAD, ABI_VERSION, AbiAroundNext, AbiBytes, AbiEnvelope, AbiError, AbiFuture,
    AbiHostContext, AbiHostVtable, AbiNativeServiceLease, AbiOutcome, AbiOwnedPtr,
    AbiPluginDescriptor, AbiRealmMapping, AbiStatusCode, AbiStr, AbiStreamPair, AbiTypeReport,
    CodecMask, ContractFingerprint, ENTRY_SYMBOL, EventCallbackFn, PortableDispatchFn, WireCodec,
    WirePrefixCallbackFn, stabby::libloading::StabbyLibrary,
    stabby::option::Option as StabbyOption, stabby::vec::Vec as StabbyVec,
};
use cordis_plugin_abi::v1::{ContainerDirKind, ContainerDirs};
use parking_lot::Mutex;
use thiserror::Error;

use crate::async_boundary::{
    BoundaryError, BoundaryPhase, HostAsyncScope, PanicSafeFuture, catch_boundary_panic,
};
use crate::dual_lane::{
    AbiTypeReportCache, CodecId, CodecRequest, CodecResponse, CodecServiceError, CodecSet, ExecutorCleanupError,
    MAX_HOST_HANDLES_PER_PLUGIN, MAX_PORTABLE_PAYLOAD_BYTES, MultiLanePublicationGuard,
    NativeAbiContract, NativeAbiTable, PortableCodecCache, bind_codec_service_sync,
    default_portable_contract, listener_options_from_flags, make_codec_portable_endpoint_with_fingerprint,
};
use crate::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, ForeignWireDispatchError,
    PluginExecutor,
};
use crate::library_staging::{
    NativeUnloadPolicy, StagePolicy, StagedFileLease, stage_dynamic_library_lease,
    stage_dynamic_library_lease_with_policy,
};
use crate::runtime_store::PreloadedRuntime;
use crate::stream::{CordisStreamLimits, CoreStreamAnchor, HostStreamRegistry};
use crate::wasi_permissions::{
    check_domain_authority_capability, check_scoped_authority_capability,
    current_host_caller_authority, default_restricted_authority, enter_host_caller_authority,
    with_host_caller_authority,
};

pub use cordis_plugin_abi::stabby_v1::StabbyPluginEntry;

/// Exported `cordis_stabby_plugin_entry_v1` function signature.
pub type PluginEntryFn = extern "C" fn(u32) -> AbiOutcome<StabbyPluginEntry>;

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

impl StabbyUnloadPolicy {
    /// Resolves the effective unload policy by gating [`Self::UnloadOnDrop`]
    /// strictly on [`ABI_FLAG_SAFE_UNLOAD`].
    #[inline]
    pub const fn effective_for_flags(self, descriptor_flags: u32) -> Self {
        match self {
            Self::UnloadOnDrop if (descriptor_flags & ABI_FLAG_SAFE_UNLOAD) != 0 => {
                Self::UnloadOnDrop
            }
            Self::UnloadOnDrop | Self::RetainMapping => Self::RetainMapping,
        }
    }
}

impl From<StabbyUnloadPolicy> for NativeUnloadPolicy {
    fn from(policy: StabbyUnloadPolicy) -> Self {
        match policy {
            StabbyUnloadPolicy::UnloadOnDrop => NativeUnloadPolicy::UnloadOnDrop,
            StabbyUnloadPolicy::RetainMapping => NativeUnloadPolicy::RetainMapping,
        }
    }
}

impl From<NativeUnloadPolicy> for StabbyUnloadPolicy {
    fn from(policy: NativeUnloadPolicy) -> Self {
        match policy {
            NativeUnloadPolicy::UnloadOnDrop => StabbyUnloadPolicy::UnloadOnDrop,
            NativeUnloadPolicy::RetainMapping => StabbyUnloadPolicy::RetainMapping,
        }
    }
}

/// Configuration options for loading a `stabby` dynamic library plugin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StabbyLoadOptions {
    /// Unload policy (`dlclose` vs retain mapping). Defaults to
    /// [`StabbyUnloadPolicy::RetainMapping`].
    pub unload_policy: StabbyUnloadPolicy,
    /// Library staging policy (`StageCopy` vs `DirectImmutable`). Defaults to
    /// [`StagePolicy::StageCopy`].
    pub stage_policy: StagePolicy,
}

impl StabbyLoadOptions {
    /// Creates default load options (`RetainMapping`, `StageCopy`).
    pub const fn new() -> Self {
        Self {
            unload_policy: StabbyUnloadPolicy::RetainMapping,
            stage_policy: StagePolicy::StageCopy,
        }
    }

    /// Sets the unload policy.
    #[must_use]
    pub const fn with_unload_policy(mut self, unload_policy: StabbyUnloadPolicy) -> Self {
        self.unload_policy = unload_policy;
        self
    }

    /// Sets the staging policy.
    #[must_use]
    pub const fn with_stage_policy(mut self, stage_policy: StagePolicy) -> Self {
        self.stage_policy = stage_policy;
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
    /// The plugin panicked while returning its descriptor or activating.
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
    /// Cleanup during instance teardown failed (`AP-63`).
    #[error(transparent)]
    Cleanup(#[from] ExecutorCleanupError),
    /// Underlying async boundary error.
    #[error(transparent)]
    Boundary(#[from] BoundaryError),
}

struct StabbyLoadedLibrary {
    // Drop order matters:
    // 1. `type_report_cache` drops first.
    // 2. `descriptor` drops before `library` so any `cdylib`-allocated buffers
    //    are freed while the library is still mapped.
    // 3. `library` drops before `preloaded_runtime` and `staged`.
    _type_report_cache: AbiTypeReportCache,
    entry: StabbyPluginEntry,
    descriptor: AbiPluginDescriptor,
    library: Option<libloading::Library>,
    preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    staged: Option<Arc<StagedFileLease>>,
    policy: StabbyUnloadPolicy,
    path: PathBuf,
}

// SAFETY: `StabbyPluginEntry` and `AbiPluginDescriptor` contain function
// pointers into `library`, which remains mapped for the lifetime of
// `StabbyLoadedLibrary`.
unsafe impl Send for StabbyLoadedLibrary {}
unsafe impl Sync for StabbyLoadedLibrary {}

impl Drop for StabbyLoadedLibrary {
    fn drop(&mut self) {
        if self.policy == StabbyUnloadPolicy::RetainMapping {
            if let Some(lib) = self.library.take() {
                std::mem::forget(lib);
            }
            if let Some(runtime) = self.preloaded_runtime.take() {
                std::mem::forget(runtime);
            }
            if let Some(staged) = self.staged.as_ref() {
                staged.retain_on_drop();
            }
        }
    }
}

fn open_platform_plugin_library(
    staged_path: &Path,
    use_shared_runtime_flags: bool,
) -> Result<libloading::Library, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = use_shared_runtime_flags;
        crate::runtime_store::dlopen_rtld_local(staged_path).map_err(|err| err.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        if use_shared_runtime_flags {
            const FLAGS: u32 = 0x0000_0400 | 0x0000_1000;
            // SAFETY: Caller validates exported ABI entry symbols immediately after load.
            let win_lib = unsafe {
                libloading::os::windows::Library::load_with_flags(staged_path, FLAGS)
            }
            .map_err(|err| err.to_string())?;
            return Ok(win_lib.into());
        }
        unsafe { libloading::Library::new(staged_path) }.map_err(|err| err.to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = use_shared_runtime_flags;
        // SAFETY: Caller validates exported ABI entry symbols immediately after load.
        unsafe { libloading::Library::new(staged_path) }.map_err(|err| err.to_string())
    }
}

/// Lease-guarded wrapper keeping a guest `StabbyLoadedLibrary` mapped until
/// `AbiBytes::drop` has finished executing any guest-owned buffer destructor.
pub struct HostOwnedAbiBytes {
    // `bytes` drops FIRST, then `_library_lease` drops SECOND.
    bytes: AbiBytes,
    _library_lease: Option<Arc<StabbyLoadedLibrary>>,
}

impl HostOwnedAbiBytes {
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
    authority: Arc<PluginAuthority>,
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
        Self::load_with_options(
            path,
            StabbyLoadOptions::new().with_unload_policy(policy),
        )
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin with explicit
    /// [`StabbyLoadOptions`] (unload policy and [`StagePolicy`]).
    pub fn load_with_options(
        path: impl AsRef<Path>,
        options: StabbyLoadOptions,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let staged = stage_dynamic_library_lease_with_policy(&path_buf, options.stage_policy)?;
        Self::load_from_staged_lease(path_buf, staged, options.unload_policy, None)
    }

    /// Asynchronous variant of [`Self::load_with_options`].
    pub async fn load_with_options_async(
        path: impl AsRef<Path>,
        options: StabbyLoadOptions,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let path_for_err = path_buf.clone();
        tokio::task::spawn_blocking(move || Self::load_with_options(&path_buf, options))
            .await
            .map_err(|err| StabbyLoadError::LibraryLoad {
                path: path_for_err,
                detail: format!("blocking load task failed: {err}"),
            })?
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin with explicit
    /// [`StabbyLoadOptions`] while holding an active shared native runtime lease.
    pub fn load_with_options_and_runtime(
        path: impl AsRef<Path>,
        options: StabbyLoadOptions,
        preloaded_runtime: Arc<PreloadedRuntime>,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let staged = stage_dynamic_library_lease_with_policy(&path_buf, options.stage_policy)?;
        Self::load_from_staged_lease(
            path_buf,
            staged,
            options.unload_policy,
            Some(preloaded_runtime),
        )
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin directly from an
    /// already-staged [`Arc<StagedFileLease>`].
    pub fn load_with_staged_lease(
        lease: Arc<StagedFileLease>,
        policy: StabbyUnloadPolicy,
    ) -> Result<Self, StabbyLoadError> {
        let display_path = lease.path().to_path_buf();
        Self::load_from_staged_lease(display_path, lease, policy, None)
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin while holding an
    /// active shared native runtime lease (`Arc<PreloadedRuntime>`).
    pub fn load_with_runtime(
        path: impl AsRef<Path>,
        policy: StabbyUnloadPolicy,
        preloaded_runtime: Arc<PreloadedRuntime>,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let staged = stage_dynamic_library_lease(&path_buf)?;
        Self::load_from_staged_lease(path_buf, staged, policy, Some(preloaded_runtime))
    }

    /// Loads a `stabby` `cdylib` from an already-staged [`Arc<StagedFileLease>`]
    /// bound to an active [`Arc<PreloadedRuntime>`] lease.
    pub fn load_with_staged_lease_and_runtime(
        lease: Arc<StagedFileLease>,
        policy: StabbyUnloadPolicy,
        preloaded_runtime: Arc<PreloadedRuntime>,
    ) -> Result<Self, StabbyLoadError> {
        let display_path = lease.path().to_path_buf();
        Self::load_from_staged_lease(display_path, lease, policy, Some(preloaded_runtime))
    }

    /// Asynchronous variant of [`Self::load_with_runtime`].
    pub async fn load_with_runtime_async(
        path: impl AsRef<Path>,
        policy: StabbyUnloadPolicy,
        preloaded_runtime: Arc<PreloadedRuntime>,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let path_for_err = path_buf.clone();
        tokio::task::spawn_blocking(move || {
            Self::load_with_runtime(&path_buf, policy, preloaded_runtime)
        })
        .await
        .map_err(|err| StabbyLoadError::LibraryLoad {
            path: path_for_err,
            detail: format!("blocking load task failed: {err}"),
        })?
    }

    /// Asynchronous variant of [`Self::load`].
    pub async fn load_async(path: impl AsRef<Path>) -> Result<Self, StabbyLoadError> {
        Self::load_with_policy_async(path, StabbyUnloadPolicy::default()).await
    }

    /// Asynchronous variant of [`Self::load_with_policy`].
    pub async fn load_with_policy_async(
        path: impl AsRef<Path>,
        policy: StabbyUnloadPolicy,
    ) -> Result<Self, StabbyLoadError> {
        let path_buf = path.as_ref().to_path_buf();
        let path_for_err = path_buf.clone();
        tokio::task::spawn_blocking(move || Self::load_with_policy(&path_buf, policy))
            .await
            .map_err(|err| StabbyLoadError::LibraryLoad {
                path: path_for_err,
                detail: format!("blocking load task failed: {err}"),
            })?
    }

    /// Asynchronous variant of [`Self::load_with_staged_lease`].
    pub async fn load_with_staged_lease_async(
        lease: Arc<StagedFileLease>,
        policy: StabbyUnloadPolicy,
    ) -> Result<Self, StabbyLoadError> {
        let path_for_err = lease.path().to_path_buf();
        tokio::task::spawn_blocking(move || Self::load_with_staged_lease(lease, policy))
            .await
            .map_err(|err| StabbyLoadError::LibraryLoad {
                path: path_for_err,
                detail: format!("blocking load task failed: {err}"),
            })?
    }

    fn load_from_staged_lease(
        path_buf: PathBuf,
        staged: Arc<StagedFileLease>,
        requested_policy: StabbyUnloadPolicy,
        preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    ) -> Result<Self, StabbyLoadError> {
        struct RetainOnErrorGuard {
            library: Option<libloading::Library>,
            preloaded_runtime: Option<Arc<PreloadedRuntime>>,
            staged: Option<Arc<StagedFileLease>>,
            policy: StabbyUnloadPolicy,
        }
        impl Drop for RetainOnErrorGuard {
            fn drop(&mut self) {
                if self.policy == StabbyUnloadPolicy::RetainMapping {
                    if let Some(lib) = self.library.take() {
                        std::mem::forget(lib);
                    }
                    if let Some(rt) = self.preloaded_runtime.take() {
                        std::mem::forget(rt);
                    }
                    if let Some(staged) = self.staged.as_ref() {
                        staged.retain_on_drop();
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if let Some(ref rt) = preloaded_runtime
            && let Some(stage_dir) = staged.dir_to_remove().or_else(|| staged.path().parent())
        {
            rt.stage_macos_symlinks(stage_dir)
                .map_err(|err| StabbyLoadError::LibraryLoad {
                    path: path_buf.clone(),
                    detail: err.to_string(),
                })?;
        }

        let library = open_platform_plugin_library(staged.path(), preloaded_runtime.is_some())
            .map_err(|detail| StabbyLoadError::LibraryLoad {
                path: path_buf.clone(),
                detail,
            })?;
        let mut lib_guard = RetainOnErrorGuard {
            library: Some(library),
            preloaded_runtime,
            staged: Some(staged),
            policy: StabbyUnloadPolicy::RetainMapping,
        };

        let entry_name = String::from_utf8_lossy(ENTRY_SYMBOL).into_owned();
        // SAFETY: We immediately verify the exported symbol via `stabby`'s layout canary.
        let entry_fn = unsafe {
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
                let err = err.ensure_host_owned();
                return Err(StabbyLoadError::PluginFailed {
                    code: err.code.as_str().to_owned(),
                    message: err.message.as_str().to_owned(),
                });
            }
            AbiOutcome::Panicked(diag) => {
                let diag = diag.ensure_host_owned();
                return Err(StabbyLoadError::PluginPanicked {
                    phase: BoundaryPhase::Apply,
                    diagnostic: diag.as_str().to_owned(),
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

        let descriptor = catch_boundary_panic(BoundaryPhase::Apply, || (entry.descriptor)())
            .map_err(|err| match err {
                BoundaryError::Panicked { phase, diagnostic } => {
                    StabbyLoadError::PluginPanicked { phase, diagnostic }
                }
                other => StabbyLoadError::Boundary(other),
            })?;

        let effective_policy = requested_policy.effective_for_flags(descriptor.flags);
        lib_guard.policy = effective_policy;

        let default_authority = default_restricted_authority(descriptor.name.as_str());
        Ok(Self {
            library: Arc::new(StabbyLoadedLibrary {
                _type_report_cache: AbiTypeReportCache::new(),
                entry,
                descriptor,
                library: lib_guard.library.take(),
                preloaded_runtime: lib_guard.preloaded_runtime.take(),
                staged: lib_guard.staged.take(),
                policy: effective_policy,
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

    /// Returns the effective unload policy enforced for this loaded library.
    pub fn effective_unload_policy(&self) -> StabbyUnloadPolicy {
        self.library.policy
    }

    /// Returns the shared [`Arc<StagedFileLease>`] backing this loaded library, if any.
    pub fn staged_lease(&self) -> Option<&Arc<StagedFileLease>> {
        self.library.staged.as_ref()
    }

    /// Returns the shared [`Arc<PreloadedRuntime>`] lease bound to this library, if any.
    pub fn preloaded_runtime(&self) -> Option<&Arc<PreloadedRuntime>> {
        self.library.preloaded_runtime.as_ref()
    }

    /// Returns the current strong reference count keeping this loaded library mapped.
    pub fn library_lease_count(&self) -> usize {
        Arc::strong_count(&self.library)
    }

    /// Wraps guest-allocated [`AbiBytes`] inside a [`HostOwnedAbiBytes`]
    /// holding a lease on this loaded library.
    pub fn wrap_owned_bytes(&self, bytes: AbiBytes) -> HostOwnedAbiBytes {
        HostOwnedAbiBytes {
            bytes,
            _library_lease: Some(Arc::clone(&self.library)),
        }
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

/// Active generation instance of a loaded `stabby` `cdylib` plugin.
pub struct StabbyInstance {
    native_abi_table: Arc<NativeAbiTable>,
    authority: Arc<PluginAuthority>,
    config_json: Vec<u8>,
    scope: Option<HostAsyncScope>,
    publications: Arc<Mutex<HashMap<u64, MultiLanePublicationGuard>>>,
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
                publications: Arc::new(Mutex::new(HashMap::new())),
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
        let publications = Arc::clone(&self.publications);

        Box::pin(async move {
            let _ = context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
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
                publications: Arc::clone(&publications),
                event_registrations: Arc::new(Mutex::new(HashMap::new())),
                next_pub_id: Arc::new(AtomicU64::new(1)),
                next_reg_id: Arc::new(AtomicU64::new(1)),
                handles: Arc::new(GenerationHandleTable::new()),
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
                Ok(AbiOutcome::Err(err)) => {
                    let err = err.ensure_host_owned();
                    Err(StabbyLoadError::PluginFailed {
                        code: err.code.as_str().to_owned(),
                        message: err.message.as_str().to_owned(),
                    })
                }
                Ok(AbiOutcome::Panicked(diagnostic)) => {
                    let diagnostic = diagnostic.ensure_host_owned();
                    Err(StabbyLoadError::PluginPanicked {
                        phase: BoundaryPhase::FuturePoll,
                        diagnostic: diagnostic.as_str().to_owned(),
                    })
                }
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
            let drained = std::mem::take(&mut *self.publications.lock());
            let mut failures = Vec::new();
            for (pub_id, guard) in drained {
                if let Err(err) = guard.remove() {
                    // Core's LIFO disposal may already have withdrawn this publication
                    // or closed the generation before `close()` runs — treat that as idempotent.
                    let benign = err.contains("stale publication")
                        || err.contains("mutation closed")
                        || err.contains("StalePublication")
                        || err.contains("MutationClosed");
                    if !benign {
                        failures.push(format!("pub_id={pub_id}: {err}"));
                    }
                }
            }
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
        self.realms.lock().remove(&id);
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

    fn remove_scope(&self, id: u64) {
        self.scopes.lock().remove(&id);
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

struct StabbyHostBridge {
    context: ForeignContext,
    scope: HostAsyncScope,
    native_abi_table: Arc<NativeAbiTable>,
    authority: Arc<PluginAuthority>,
    publications: Arc<Mutex<HashMap<u64, MultiLanePublicationGuard>>>,
    event_registrations: Arc<Mutex<HashMap<u64, cordis_core::event::ListenerRegistration>>>,
    next_pub_id: Arc<AtomicU64>,
    next_reg_id: Arc<AtomicU64>,
    handles: Arc<GenerationHandleTable>,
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
    fn derive_child(&self, context: ForeignContext, new_realm: bool) -> Result<Arc<Self>, AbiError> {
        let prev = self
            .derived_context_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                (c < MAX_HOST_HANDLES_PER_PLUGIN).then_some(c + 1)
            });
        if prev.is_err() {
            return Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/resource-exhausted",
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
            publications: Arc::clone(&self.publications),
            event_registrations: Arc::clone(&self.event_registrations),
            next_pub_id: Arc::clone(&self.next_pub_id),
            next_reg_id: Arc::clone(&self.next_reg_id),
            handles: Arc::clone(&self.handles),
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

    fn ensure_library_keepalive(&self) -> Result<(), ()> {
        let mut registered = self.lib_keepalive_registered.lock();
        if !*registered {
            let lib_keepalive = Mutex::new(Some(Arc::clone(&self._library)));
            if self
                .context
                .effect_sync(move || {
                    let _ = lib_keepalive.lock().take();
                    Ok::<(), std::convert::Infallible>(())
                })
                .is_err()
            {
                return Err(());
            }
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
        let next_gen = (slot.generation + 1) & AROUND_GEN_MASK;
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
    fn for_context(ctx: &ForeignContext) -> Arc<ShardedGenerationalSlab<AroundNextEntry>> {
        ctx.root_service_or_init::<Self>(|| {
            Arc::new(Self(Arc::new(ShardedGenerationalSlab::new())))
        })
        .map(|svc| Arc::clone(&svc.0))
        .unwrap_or_else(|_| Arc::new(ShardedGenerationalSlab::new()))
    }
}

struct AroundNextToken {
    slab: Arc<ShardedGenerationalSlab<AroundNextEntry>>,
    token: usize,
}

/// Host-side RAII guard ensuring an around continuation entry is always reclaimed
/// when the callback finishes, errors, panics, or is cancelled — without evicting
/// the slab entry prematurely when a guest simply drops `AbiAroundNext` and returns
/// `Ok(None)` to let the host forward to the downstream chain.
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
    let codec = WireCodec::try_from(payload.codec).unwrap_or(WireCodec::Json);
    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
    let abi_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
        let _caller_guard = enter_host_caller_authority(None);
        (cb_state.callback)(cb_state.state.as_ptr(), codec, bytes, next)
    })
    .map_err(|e| WireEventCallbackError(e.to_string()))?;

    match with_host_caller_authority(
        None,
        PanicSafeFuture::new(BoundaryPhase::EventCallback, abi_fut),
    )
    .await {
        Ok(AbiOutcome::Ok(opt_env)) => match Option::<AbiEnvelope>::from(opt_env) {
            Some(env) => {
                let env = env.ensure_host_owned();
                let owned = HostOwnedAbiBytes {
                    bytes: env.payload,
                    _library_lease: cb_state._library.clone(),
                };
                Ok(Some(OpaqueWirePayload {
                    codec: cordis_core::WireCodecId::from(env.codec),
                    bytes: WireBytes::Owned(Arc::new(owned)),
                    origin_tag: payload.origin_tag,
                }))
            }
            None => Ok(None),
        },
        Ok(AbiOutcome::Err(err)) => {
            let err = err.ensure_host_owned();
            Err(WireEventCallbackError(err.message.as_str().to_owned()))
        }
        Ok(AbiOutcome::Panicked(diagnostic)) => {
            let diagnostic = diagnostic.ensure_host_owned();
            Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
        }
        Err(e) => Err(WireEventCallbackError(e.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
fn register_wire_event_on_foreign(
    ctx: &ForeignContext,
    event_name: &str,
    role: u8,
    flags: u8,
    codec_mask: CodecMask,
    state: AbiOwnedPtr,
    callback: EventCallbackFn,
    library: Option<Arc<StabbyLoadedLibrary>>,
) -> Result<cordis_core::event::ListenerRegistration, AbiError> {
    if codec_mask.is_empty() {
        return Err(AbiError::invalid_arg("event codec_mask must be non-empty"));
    }
    let cb_state = Arc::new(BridgedCallbackState {
        state,
        callback,
        _library: library,
    });
    let core_mask = cordis_core::WireCodecMask::from(codec_mask);
    let opts = listener_options_from_flags(flags);

    match role {
        ROLE_OBSERVER => {
            let listener = observer(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    invoke_bridged_event_cb(&cb_state, &payload, AbiAroundNext::empty())
                        .await
                        .map(|_| ())
                }
            });
            ctx.on_wire_with(event_name, core_mask, listener, opts)
                .map_err(|e| AbiError::unavailable(e.to_string()))
        }
        ROLE_RESPONDER => {
            let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    invoke_bridged_event_cb(&cb_state, &payload, AbiAroundNext::empty()).await
                }
            });
            ctx.on_wire_with(event_name, core_mask, listener, opts)
                .map_err(|e| AbiError::unavailable(e.to_string()))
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
            ctx.on_wire_with(event_name, core_mask, listener, opts)
                .map_err(|e| AbiError::unavailable(e.to_string()))
        }
        ROLE_AROUND => {
            let slab = RootAroundNextSlab::for_context(ctx);
            let listener = around(
                move |_ctx, payload: OpaqueWirePayload, next: CoreNext<WireEvent>| {
                    let cb_state = Arc::clone(&cb_state);
                    let slab = Arc::clone(&slab);
                    async move {
                        extern "C" fn invoke_next(
                            ctx_ptr: AbiOwnedPtr,
                            codec: WireCodec,
                            payload: AbiBytes,
                        ) -> AbiFuture<AbiEnvelope> {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                                let (raw, _drop_fn) = ctx_ptr.into_raw();
                                if raw.is_null() {
                                    return AbiFuture::err(AbiError::invalid_arg(
                                        "around continuation handle is null",
                                    ));
                                }
                                // SAFETY: `raw` was created by `AbiOwnedPtr::new(AroundNextToken { .. })`.
                                let token_box = unsafe { Box::from_raw(raw as *mut AroundNextToken) };
                                let Some(mut entry) = token_box.slab.take(token_box.token) else {
                                    return AbiFuture::err(AbiError::new(
                                        AbiStatusCode::InvalidArg,
                                        "cordis/around-next-consumed",
                                        "around continuation handle was already consumed or expired",
                                    ));
                                };
                                if payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
                                    return AbiFuture::err(AbiError::new(
                                        AbiStatusCode::QuotaExceeded,
                                        "cordis/payload-too-large",
                                        format!(
                                            "around next_fn payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                                            payload.len()
                                        ),
                                    ));
                                }
                                let Some(next_fn) = entry.next.take() else {
                                    return AbiFuture::err(AbiError::new(
                                        AbiStatusCode::InvalidArg,
                                        "cordis/around-next-consumed",
                                        "around continuation already consumed",
                                    ));
                                };
                                let bytes = payload.ensure_host_owned().as_slice().to_vec();
                                let next_payload = OpaqueWirePayload {
                                    codec: cordis_core::WireCodecId::from(codec),
                                    bytes: WireBytes::Owned(Arc::new(bytes)),
                                    origin_tag: entry.origin_tag,
                                };
                                AbiFuture::new(async move {
                                    match next_fn.call(next_payload).await {
                                        Ok(out) => {
                                            let out_codec = WireCodec::try_from(out.codec)
                                                .unwrap_or(WireCodec::Json);
                                            AbiOutcome::Ok(AbiEnvelope::new(
                                                out_codec,
                                                AbiBytes::from_slice(out.bytes.as_slice()),
                                            ))
                                        }
                                        Err(e) => AbiOutcome::Err(AbiError::new(
                                            AbiStatusCode::Internal,
                                            "cordis/around-next-failed",
                                            e.to_string(),
                                        )),
                                    }
                                })
                            }))
                            .unwrap_or_else(|_| {
                                AbiFuture::new(async {
                                    AbiOutcome::Panicked(AbiStr::from(
                                        "panic in around invoke_next",
                                    ))
                                })
                            })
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
            ctx.on_wire_with(event_name, core_mask, listener, opts)
                .map_err(|e| AbiError::unavailable(e.to_string()))
        }
        _ => Err(AbiError::invalid_arg(format!(
            "unsupported event role `{role}`"
        ))),
    }
}

fn map_wire_dispatch_err(default_code: &str, err: DispatchError) -> AbiError {
    match err {
        DispatchError::WireCodecUnsupported { .. } => AbiError::new(
            AbiStatusCode::CodecChanged,
            c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
            err.to_string(),
        ),
        other => AbiError::new(AbiStatusCode::Internal, default_code, other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Static <-> Stabby runtime bridge (`RuntimeNativeBridge`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SharedNativeAbiTable(Arc<NativeAbiTable>);

impl CoreService for SharedNativeAbiTable {
    const NAME: &'static str = "__cordis/native_abi_table";
}

struct RuntimeNativeBridge {
    native_abi_table: Arc<NativeAbiTable>,
    next_reg_id: AtomicU64,
}

impl RuntimeNativeBridge {
    fn new(native_abi_table: Arc<NativeAbiTable>) -> Self {
        Self {
            native_abi_table,
            next_reg_id: AtomicU64::new(1),
        }
    }
}

fn build_portable_endpoint_for_ffi(
    codec_mask: CodecMask,
    contract_fingerprint: u64,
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
    make_codec_portable_endpoint_with_fingerprint(codecs, contract_fingerprint, move |req: CodecRequest| {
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
            .map_err(|err| PortableServiceFailure {
                code: "cordis/stabby-panic".to_owned(),
                message: err.to_string(),
                receipt: None,
            })?;

                match with_host_caller_authority(
                    caller,
                    PanicSafeFuture::new(BoundaryPhase::ServiceCall, abi_fut),
                )
                .await
                {
                    Ok(AbiOutcome::Ok(env)) => {
                        let env = env.ensure_host_owned();
                        Ok(CodecResponse {
                            codec: CodecId::from(env.codec),
                            payload: env.payload.as_slice().to_vec(),
                        })
                    }
                    Ok(AbiOutcome::Err(err)) => {
                        let err = err.ensure_host_owned();
                        Err(PortableServiceFailure {
                            code: err.code.as_str().to_owned(),
                            message: err.message.as_str().to_owned(),
                            receipt: None,
                        })
                    }
                    Ok(AbiOutcome::Panicked(diagnostic)) => {
                        let diagnostic = diagnostic.ensure_host_owned();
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
    )
}

fn map_codec_service_error(err: CodecServiceError) -> AbiError {
    match err {
        CodecServiceError::Service(cordis_core::service::PortableServiceError::Provider(failure)) => {
            let status = match failure.code.as_str() {
                "cordis/abi-mismatch" => AbiStatusCode::AbiMismatch,
                "cordis/permission-denied" | "cordis/capability-denied" => AbiStatusCode::PermissionDenied,
                "cordis/not-found" => AbiStatusCode::NotFound,
                "cordis/codec-unsupported" => AbiStatusCode::CodecUnsupported,
                "cordis/invalid-arg" => AbiStatusCode::InvalidArg,
                "cordis/draining" | "cordis/stale-generation" => AbiStatusCode::Draining,
                "cordis/unavailable" => AbiStatusCode::Unavailable,
                "cordis/timeout" => AbiStatusCode::Timeout,
                "cordis/cancelled" => AbiStatusCode::Cancelled,
                "cordis/quota-exceeded" | "cordis/payload-too-large" => AbiStatusCode::QuotaExceeded,
                _ => AbiStatusCode::Internal,
            };
            AbiError::new(status, failure.code, failure.message)
        }
        CodecServiceError::Service(cordis_core::service::PortableServiceError::Unavailable { .. }) => {
            AbiError::not_found(err.to_string())
        }
        CodecServiceError::Service(cordis_core::service::PortableServiceError::ContractMismatch { .. }) => {
            AbiError::new(AbiStatusCode::AbiMismatch, "cordis/contract-mismatch", err.to_string())
        }
        CodecServiceError::Service(
            cordis_core::service::PortableServiceError::StaleGeneration
            | cordis_core::service::PortableServiceError::StaleOccurrence { .. },
        ) => AbiError::new(
            AbiStatusCode::Draining,
            "cordis/stale-generation",
            err.to_string(),
        ),
        CodecServiceError::Negotiation(_) | CodecServiceError::ResponseCodecMismatch { .. } => {
            AbiError::new(
                AbiStatusCode::CodecUnsupported,
                "cordis/codec-unsupported",
                err.to_string(),
            )
        }
        CodecServiceError::MalformedEnvelope { .. } | CodecServiceError::EncodeFailed { .. } => {
            AbiError::new(
                AbiStatusCode::InvalidArg,
                "cordis/invalid-arg",
                err.to_string(),
            )
        }
        other => AbiError::new(
            AbiStatusCode::Internal,
            "cordis/service-call",
            other.to_string(),
        ),
    }
}

impl NativeBridgeOps for RuntimeNativeBridge {
    fn provide_service(
        &self,
        ctx: &cordis_core::Context,
        request: ProvideServiceRequest,
    ) -> Result<UnpublishFn, AbiError> {
        let fctx = ForeignContext::try_new(ctx.clone())
            .map_err(|e| AbiError::unavailable(e.to_string()))?;
        fctx.validate()
            .map_err(|e| AbiError::unavailable(e.to_string()))?;

        let mut payload = MultiLanePayload::new();
        let mut staged_native = None;

        if let Some(static_spec) = request.static_native {
            payload = payload.with_native_erased(static_spec.type_id, static_spec.value);
        }

        if let Some(native_spec) = request.native_abi {
            let contract = NativeAbiContract::try_new(
                "stabby",
                "3",
                &request.name,
                &native_spec.abi_report,
            )
            .map_err(|e| AbiError::invalid_arg(e.to_string()))?;

            let endpoint = Arc::new(RawNativeEndpoint {
                state: native_spec.state,
                _library: native_spec.library_keepalive,
            });
            let staged = self
                .native_abi_table
                .stage_entry(&fctx, &contract, endpoint)
                .map_err(|e| AbiError::internal(e.to_string()))?;
            let (local_contract, local_value) = staged.lane_parts();
            payload = payload.with_executor_local(local_contract, local_value);
            staged_native = Some(staged);
        }

        if let Some(portable_spec) = request.portable {
            if portable_spec.codec_mask.is_empty() {
                return Err(AbiError::invalid_arg(
                    "portable codec_mask must be non-empty",
                ));
            }
            let _ = fctx.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
            let p_contract = default_portable_contract(&request.name)
                .map_err(|e| AbiError::invalid_arg(e.to_string()))?;
            let p_endpoint = build_portable_endpoint_for_ffi(
                portable_spec.codec_mask,
                request.contract_fingerprint.0,
                portable_spec.state,
                portable_spec.dispatch,
                None,
            );
            payload = payload.with_portable(
                p_contract,
                cordis_core::WireCodecMask::from(portable_spec.codec_mask),
                p_endpoint,
            );
        }

        let publication = fctx
            .provide_multi_lane(ServiceName::from(request.name), payload)
            .map_err(|e| AbiError::internal(e.to_string()))?;
        let committed_native = staged_native.map(|s| s.commit());
        let guard = MultiLanePublicationGuard::new(publication, committed_native);
        Ok(Box::new(move || {
            guard
                .remove()
                .map_err(|e| AbiError::internal(e.to_string()))
        }))
    }

    fn lookup_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, AbiError> {
        let fctx = ForeignContext::try_new(ctx.clone())
            .map_err(|e| AbiError::unavailable(e.to_string()))?;
        let contract = NativeAbiContract::try_new("stabby", "3", name, abi_report)
            .map_err(|e| AbiError::invalid_arg(e.to_string()))?;
        let svc_ref = self
            .native_abi_table
            .try_get::<RawNativeEndpoint>(&fctx, &ServiceName::from(name.to_owned()), &contract)
            .map_err(|e| AbiError::not_found(e.to_string()))?;
        make_native_lease(svc_ref)
    }

    fn portable_service_codec_mask(&self, ctx: &cordis_core::Context, name: &str) -> CodecMask {
        let Ok(fctx) = ForeignContext::try_new(ctx.clone()) else {
            return CodecMask::EMPTY;
        };
        let _ = fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        let Ok(contract) = default_portable_contract(name) else {
            return CodecMask::EMPTY;
        };
        fctx.try_portable(&ServiceName::from(name.to_owned()), &contract)
            .ok().and_then(|r| CodecMask::from_bits(r.codec_mask().bits() & CodecMask::ALL.bits()))
            .unwrap_or(CodecMask::EMPTY)
    }

    fn call_portable(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        contract_fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        let ctx = ctx.clone();
        let name = name.to_owned();
        let method = method.to_owned();
        let payload_vec = payload.ensure_host_owned().as_slice().to_vec();
        AbiFuture::new(async move {
            let Ok(fctx) = ForeignContext::try_new(ctx) else {
                return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
            };
            let _ = fctx.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
            let Ok(contract) = default_portable_contract(name.as_str()) else {
                return AbiOutcome::Err(AbiError::invalid_arg("invalid portable contract"));
            };
            let codecs = CodecSet::single(CodecId::from(codec));
            let bound = match bind_codec_service_sync(
                &fctx,
                &ServiceName::from(name),
                &contract,
                &codecs,
            ) {
                Ok(bound) => bound,
                Err(err) => {
                    return AbiOutcome::Err(AbiError::new(
                        AbiStatusCode::Unavailable,
                        "cordis/service-call",
                        err.to_string(),
                    ));
                }
            };
            let negotiated = bound.codec();
            match bound.call_with_fingerprint(&method, payload_vec, contract_fingerprint.0).await {
                Ok(resp_bytes) => AbiOutcome::Ok(AbiEnvelope::new(
                    WireCodec::from(negotiated),
                    AbiBytes::from_vec(resp_bytes),
                )),
                Err(err) => AbiOutcome::Err(map_codec_service_error(err)),
            }
        })
    }

    fn register_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        role: u8,
        flags: u8,
        codec_mask: CodecMask,
        state: AbiOwnedPtr,
        callback: EventCallbackFn,
    ) -> Result<u64, AbiError> {
        let fctx = ForeignContext::try_new(ctx.clone())
            .map_err(|e| AbiError::unavailable(e.to_string()))?;
        fctx.validate()
            .map_err(|e| AbiError::unavailable(e.to_string()))?;
        register_wire_event_on_foreign(
            &fctx, event_name, role, flags, codec_mask, state, callback, None,
        )?;
        Ok(self.next_reg_id.fetch_add(1, Ordering::Relaxed))
    }

    fn event_codec_mask(&self, ctx: &cordis_core::Context, event_name: &str) -> CodecMask {
        CodecMask::from_bits(ctx.event_wire_codec_mask(event_name).bits() & CodecMask::ALL.bits()).unwrap_or(CodecMask::EMPTY)
    }

    fn emit_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<()> {
        let ctx = ctx.clone();
        let event_name = event_name.to_owned();
        let bytes = payload.ensure_host_owned().as_slice().to_vec();
        AbiFuture::new(async move {
            let routing = if scoped {
                Routing::Scoped(ctx.scope())
            } else {
                Routing::Unscoped
            };
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::WireCodecId::from(codec),
                bytes: WireBytes::Owned(Arc::new(bytes)),
                origin_tag,
            };
            match ctx.emit_wire(event_name, routing, wire_payload).await {
                Ok(()) => AbiOutcome::Ok(()),
                Err(e) => AbiOutcome::Err(map_wire_dispatch_err("cordis/event-emit", e)),
            }
        })
    }

    fn query_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let ctx = ctx.clone();
        let event_name = event_name.to_owned();
        let bytes = payload.ensure_host_owned().as_slice().to_vec();
        AbiFuture::new(async move {
            let routing = if scoped {
                Routing::Scoped(ctx.scope())
            } else {
                Routing::Unscoped
            };
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::WireCodecId::from(codec),
                bytes: WireBytes::Owned(Arc::new(bytes)),
                origin_tag,
            };
            match ctx.query_wire(event_name, routing, wire_payload).await {
                Ok(QueryOutcome::Answer(out)) => AbiOutcome::Ok(StabbyOption::Some(
                    AbiEnvelope::new(
                        WireCodec::try_from(out.codec).unwrap_or(WireCodec::Json),
                        AbiBytes::from_slice(out.bytes.as_slice()),
                    ),
                )),
                Ok(QueryOutcome::Miss) => AbiOutcome::Ok(StabbyOption::None()),
                Err(e) => AbiOutcome::Err(map_wire_dispatch_err("cordis/event-query", e)),
            }
        })
    }

    fn waterfall_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<AbiEnvelope> {
        let ctx = ctx.clone();
        let event_name = event_name.to_owned();
        let bytes = payload.ensure_host_owned().as_slice().to_vec();
        AbiFuture::new(async move {
            let routing = if scoped {
                Routing::Scoped(ctx.scope())
            } else {
                Routing::Unscoped
            };
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::WireCodecId::from(codec),
                bytes: WireBytes::Owned(Arc::new(bytes)),
                origin_tag,
            };
            match ctx
                .waterfall_wire(event_name, routing, wire_payload, |p| async move {
                    Ok::<OpaqueWirePayload, std::convert::Infallible>(p)
                })
                .await
            {
                Ok(out) => AbiOutcome::Ok(AbiEnvelope::new(
                    WireCodec::try_from(out.codec).unwrap_or(WireCodec::Json),
                    AbiBytes::from_slice(out.bytes.as_slice()),
                )),
                Err(e) => AbiOutcome::Err(map_wire_dispatch_err("cordis/event-waterfall", e)),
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
            .map_err(|e| AbiError::internal(e.to_string()))?;
        Ok(Box::new(anchor))
    }

    fn register_native_stream_rx(
        &self,
        ctx: &cordis_core::Context,
        rx: Arc<dyn WireStreamRxOps>,
        preferred_codec: WireCodec,
    ) -> Result<u64, AbiError> {
        let registry = HostStreamRegistry::for_core_context(ctx).map_err(|e| AbiError::unavailable(e.to_string()))?;
        registry
            .register_native_rx(ctx, rx, preferred_codec, CordisStreamLimits::default())
            .map_err(|e| AbiError::internal(e.to_string()))
    }

    fn stream_recv(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let registry = match HostStreamRegistry::for_core_context(ctx) {
            Ok(r) => r,
            Err(e) => return AbiFuture::err(AbiError::unavailable(e.to_string())),
        };
        let fctx = match ForeignContext::try_new(ctx.clone()) {
            Ok(f) => f,
            Err(_) => {
                return AbiFuture::err(AbiError::unavailable("plugin generation is closed"));
            }
        };
        AbiFuture::new(async move {
            if fctx.validate().is_err() {
                return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
            }
            match registry.recv(rx_handle).await {
                Ok(Some((codec, payload))) => {
                    AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
                }
                Ok(None) => AbiOutcome::Ok(StabbyOption::None()),
                Err(e) => AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::Internal,
                    "cordis/stream-recv-failed",
                    e.to_string(),
                )),
            }
        })
    }

    fn stream_grant(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
        credit: u32,
    ) -> Result<(), AbiError> {
        let fctx = ForeignContext::try_new(ctx.clone())
            .map_err(|e| AbiError::unavailable(e.to_string()))?;
        fctx.validate()
            .map_err(|e| AbiError::unavailable(e.to_string()))?;
        let registry = HostStreamRegistry::for_core_context(ctx).map_err(|e| AbiError::unavailable(e.to_string()))?;
        registry
            .grant(rx_handle, credit)
            .map_err(|e| AbiError::internal(e.to_string()))
    }

    fn stream_close(&self, ctx: &cordis_core::Context, handle: u64) -> Result<(), AbiError> {
        let registry = HostStreamRegistry::for_core_context(ctx).map_err(|e| AbiError::unavailable(e.to_string()))?;
        registry
            .close(handle)
            .map_err(|e| AbiError::internal(e.to_string()))
    }
}

/// Handle keeping the runtime's [`NativeBridgeService`] publication alive.
pub struct StabbyBridgeHandle {
    _publication: ServicePublication<NativeBridgeService>,
    _table_publication: ServicePublication<SharedNativeAbiTable>,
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
    let table_publication = root.provide(Arc::new(SharedNativeAbiTable(Arc::clone(
        &native_abi_table,
    ))))?;
    Ok(StabbyBridgeHandle {
        _publication: publication,
        _table_publication: table_publication,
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
    _svc_ref: crate::dual_lane::NativeAbiRef<RawNativeEndpoint>,
}

fn make_native_lease(
    svc_ref: crate::dual_lane::NativeAbiRef<RawNativeEndpoint>,
) -> Result<AbiNativeServiceLease, AbiError> {
    let ptr = svc_ref
        .get()
        .map_err(|e| AbiError::unavailable(e.to_string()))?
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

// ---------------------------------------------------------------------------
// `AbiHostVtable` entrypoints (Stabby v3)
// ---------------------------------------------------------------------------

extern "C" fn host_register_effect(
    host_data: *mut c_void,
    cleanup: extern "C" fn(*mut c_void),
    state: AbiOwnedPtr,
) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge
            .effect_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                (c < MAX_HOST_HANDLES_PER_PLUGIN).then_some(c + 1)
            })
            .is_err()
        {
            return AbiOutcome::Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/resource-exhausted",
                format!("cleanup effect limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let send_cleanup = SendCleanup {
            cleanup,
            state,
            _library: Arc::clone(&bridge._library),
        };
        match bridge.context.effect_sync(move || {
            let send_cleanup = send_cleanup;
            let res = catch_boundary_panic(BoundaryPhase::Dispose, || {
                let _caller_guard = enter_host_caller_authority(None);
                (send_cleanup.cleanup)(send_cleanup.state.as_ptr())
            });
            drop(send_cleanup);
            res.map_err(|e| ExecutorCleanupError::new("stabby-sync-effect", e.to_string()))
        }) {
            Ok(_) => AbiOutcome::Ok(()),
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_register_effect")))
}

extern "C" fn host_register_async_effect(
    host_data: *mut c_void,
    cleanup: extern "C" fn(*mut c_void) -> AbiFuture<()>,
    state: AbiOwnedPtr,
) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge
            .effect_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                (c < MAX_HOST_HANDLES_PER_PLUGIN).then_some(c + 1)
            })
            .is_err()
        {
            return AbiOutcome::Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/resource-exhausted",
                format!("cleanup effect limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        let async_state = AsyncCleanupState {
            cleanup,
            state,
            _library: Arc::clone(&bridge._library),
        };
        match bridge.context.effect(move || async move {
            let async_state = async_state;
            let outcome = match catch_boundary_panic(BoundaryPhase::Dispose, || {
                let _caller_guard = enter_host_caller_authority(None);
                (async_state.cleanup)(async_state.state.as_ptr())
            }) {
                Ok(abi_fut) => match with_host_caller_authority(
                    None,
                    PanicSafeFuture::new(BoundaryPhase::Dispose, abi_fut),
                )
                .await {
                    Ok(AbiOutcome::Ok(())) => Ok(()),
                    Ok(AbiOutcome::Err(err)) => {
                        let err = err.ensure_host_owned();
                        Err(ExecutorCleanupError::new(
                            "stabby-async-effect",
                            err.to_string(),
                        ))
                    }
                    Ok(AbiOutcome::Panicked(diag)) => {
                        let diag = diag.ensure_host_owned();
                        Err(ExecutorCleanupError::new(
                            "stabby-async-effect",
                            diag.as_str().to_owned(),
                        ))
                    }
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
        }) {
            Ok(_) => AbiOutcome::Ok(()),
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_register_async_effect")))
}

extern "C" fn host_spawn_task(host_data: *mut c_void, future: AbiFuture<()>) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge
            .spawned_task_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                (c < MAX_HOST_HANDLES_PER_PLUGIN).then_some(c + 1)
            })
            .is_err()
        {
            return AbiOutcome::Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/resource-exhausted",
                format!("spawned task limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            ));
        }
        struct TaskSlotGuard(Arc<AtomicUsize>);
        impl Drop for TaskSlotGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        struct LibraryPinnedTask {
            future: std::pin::Pin<Box<PanicSafeFuture<AbiFuture<()>>>>,
            _slot: TaskSlotGuard,
            _library: Arc<StabbyLoadedLibrary>,
        }
        impl std::future::Future for LibraryPinnedTask {
            type Output = Result<(), BoundaryError>;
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
            _slot: TaskSlotGuard(Arc::clone(&bridge.spawned_task_count)),
            _library: Arc::clone(&bridge._library),
        };
        match bridge.scope.spawn_task(task_future) {
            Ok(_handle) => AbiOutcome::Ok(()),
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_spawn_task")))
}

fn require_stabby_capability(
    bridge: &StabbyHostBridge,
    name: &str,
    scope: &str,
) -> Result<(), AbiError> {
    if check_scoped_authority_capability(&bridge.authority, name, scope) {
        Ok(())
    } else {
        Err(AbiError::new(
            AbiStatusCode::PermissionDenied,
            "cordis/capability-denied",
            format!("capability `{name}` for scope `{scope}` was not granted"),
        ))
    }
}

#[allow(clippy::too_many_arguments)]
extern "C" fn host_provide_service(
    host_data: *mut c_void,
    name: AbiStr,
    contract_fingerprint: ContractFingerprint,
    native_type_report: StabbyOption<AbiTypeReport>,
    native_state: AbiOwnedPtr,
    portable_codec_mask: CodecMask,
    portable_state: AbiOwnedPtr,
    portable_dispatch: Option<PortableDispatchFn>,
) -> AbiOutcome<u64> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        let name_str = name.as_str().to_owned();
        if name_str.is_empty() {
            return AbiOutcome::Err(AbiError::invalid_arg("service name must be non-empty"));
        }
        if let Err(err) = require_stabby_capability(bridge, "service:provide", &name_str) {
            return AbiOutcome::Err(err);
        }

        let native_report: Option<AbiTypeReport> = native_type_report.into();
        let has_native = native_report.is_some() && !native_state.is_null();
        let has_portable = portable_dispatch.is_some();
        if !has_native && !has_portable {
            return AbiOutcome::Err(AbiError::invalid_arg(
                "provide_service requires at least a native or portable lane",
            ));
        }

        if bridge.ensure_library_keepalive().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        if bridge.publications.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return AbiOutcome::Err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/resource-exhausted",
                format!("service publication table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            ));
        }

        let mut payload = MultiLanePayload::new();
        let mut staged_native = None;

        if has_native {
            let report = native_report.expect("checked above");
            let contract = match NativeAbiContract::try_new("stabby", "3", &name_str, &report) {
                Ok(c) => c,
                Err(e) => return AbiOutcome::Err(AbiError::invalid_arg(e.to_string())),
            };
            let endpoint = Arc::new(RawNativeEndpoint {
                state: native_state,
                _library: Some(Arc::clone(&bridge._library) as Arc<dyn Any + Send + Sync>),
            });
            let staged = match bridge
                .native_abi_table
                .stage_entry(&bridge.context, &contract, endpoint)
            {
                Ok(s) => s,
                Err(e) => {
                    return AbiOutcome::Err(AbiError::new(
                        AbiStatusCode::Internal,
                        "cordis/service-provide",
                        e.to_string(),
                    ));
                }
            };
            let (local_contract, local_value) = staged.lane_parts();
            payload = payload.with_executor_local(local_contract, local_value);
            staged_native = Some(staged);
        }

        if let Some(dispatch) = portable_dispatch {
            if portable_codec_mask.is_empty() {
                return AbiOutcome::Err(AbiError::invalid_arg(
                    "portable codec_mask must be non-empty",
                ));
            }
            let Ok(p_contract) = default_portable_contract(&name_str) else {
                return AbiOutcome::Err(AbiError::invalid_arg("invalid portable contract"));
            };
            let p_endpoint = build_portable_endpoint_for_ffi(
                portable_codec_mask,
                contract_fingerprint.0,
                portable_state,
                dispatch,
                Some(Arc::clone(&bridge._library)),
            );
            payload = payload.with_portable(
                p_contract,
                cordis_core::WireCodecMask::from(portable_codec_mask),
                p_endpoint,
            );
        }

        match bridge
            .context
            .provide_multi_lane(ServiceName::from(name_str), payload)
        {
            Ok(publication) => {
                let committed = staged_native.map(|s| s.commit());
                let guard = MultiLanePublicationGuard::new(publication, committed);
                let mut pubs = bridge.publications.lock();
                if pubs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                    drop(pubs);
                    let _ = guard.remove();
                    return AbiOutcome::Err(AbiError::new(
                        AbiStatusCode::QuotaExceeded,
                        "cordis/resource-exhausted",
                        format!(
                            "service publication table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                        ),
                    ));
                }
                let pub_id = bridge.next_pub_id.fetch_add(1, Ordering::Relaxed);
                pubs.insert(pub_id, guard);
                AbiOutcome::Ok(pub_id)
            }
            Err(err) => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::Internal,
                "cordis/service-provide",
                err.to_string(),
            )),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_provide_service")))
}

extern "C" fn host_unpublish_service(host_data: *mut c_void, pub_id: u64) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        let Some(guard) = bridge.publications.lock().remove(&pub_id) else {
            return AbiOutcome::Ok(());
        };
        match guard.remove() {
            Ok(()) => AbiOutcome::Ok(()),
            Err(err) => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::Internal,
                "cordis/service-unpublish",
                err,
            )),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_unpublish_service")))
}

extern "C" fn host_lookup_native_service(
    host_data: *mut c_void,
    name: AbiStr,
    abi_report: AbiTypeReport,
) -> AbiOutcome<AbiNativeServiceLease> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        let name_str = name.as_str();
        if let Err(err) = require_stabby_capability(bridge, "service:call", name_str) {
            return AbiOutcome::Err(err);
        }
        let contract = match NativeAbiContract::try_new("stabby", "3", name_str, &abi_report) {
            Ok(c) => c,
            Err(e) => return AbiOutcome::Err(AbiError::invalid_arg(e.to_string())),
        };
        match bridge.native_abi_table.try_get::<RawNativeEndpoint>(
            &bridge.context,
            &ServiceName::from(name_str.to_owned()),
            &contract,
        ) {
            Ok(svc_ref) => match make_native_lease(svc_ref) {
                Ok(lease) => AbiOutcome::Ok(lease),
                Err(e) => AbiOutcome::Err(e),
            },
            Err(e) => AbiOutcome::Err(AbiError::not_found(e.to_string())),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_lookup_native_service")))
}

extern "C" fn host_portable_service_codec_mask(host_data: *mut c_void, name: AbiStr) -> CodecMask {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return CodecMask::EMPTY;
        };
        if bridge.context.validate().is_err() {
            return CodecMask::EMPTY;
        }
        let name_str = name.as_str();
        if !check_scoped_authority_capability(&bridge.authority, "service:call", name_str) {
            return CodecMask::EMPTY;
        }
        let Ok(contract) = default_portable_contract(name_str) else {
            return CodecMask::EMPTY;
        };
        bridge
            .context
            .try_portable(&ServiceName::from(name_str.to_owned()), &contract)
            .ok().and_then(|r| CodecMask::from_bits(r.codec_mask().bits() & CodecMask::ALL.bits()))
            .unwrap_or(CodecMask::EMPTY)
    }))
    .unwrap_or(CodecMask::EMPTY)
}

extern "C" fn host_call_portable_service(
    host_data: *mut c_void,
    name: AbiStr,
    contract_fingerprint: ContractFingerprint,
    codec: WireCodec,
    method: AbiStr,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiFuture::err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiFuture::err(AbiError::unavailable("plugin generation is closed"));
        }
        let name_str = name.as_str().to_owned();
        if let Err(err) = require_stabby_capability(bridge, "service:call", &name_str) {
            return AbiFuture::err(err);
        }
        let method_str = method.as_str().to_owned();
        if payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
            return AbiFuture::err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/payload-too-large",
                format!(
                    "portable payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            ));
        }
        let payload_vec = payload.ensure_host_owned().as_slice().to_vec();
        let context = bridge.context.clone();
        let cache = Arc::clone(&bridge.codec_cache);
        let realm_id = bridge.realm_id;
        let caller_authority = Arc::clone(&bridge.authority);

        AbiFuture::new(async move {
            if context.validate().is_err() {
                return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
            }
            let Ok(contract) = default_portable_contract(name_str.as_str()) else {
                return AbiOutcome::Err(AbiError::invalid_arg("invalid portable contract"));
            };
            let service_name = ServiceName::from(name_str);
            match with_host_caller_authority(
                Some(caller_authority),
                cache.call_with_fixed_codec_invalidation_and_fingerprint(
                    realm_id,
                    &context,
                    &service_name,
                    &contract,
                    CodecId::from(codec),
                    &method_str,
                    payload_vec,
                    contract_fingerprint.0,
                ),
            )
            .await
            {
                Ok(resp_bytes) => AbiOutcome::Ok(AbiEnvelope::new(
                    codec,
                    AbiBytes::from_vec(resp_bytes),
                )),
                Err(err) => AbiOutcome::Err(map_codec_service_error(err)),
            }
        })
    }))
    .unwrap_or_else(|_| {
        AbiFuture::new(async {
            AbiOutcome::Panicked(AbiStr::from("panic in host_call_portable_service"))
        })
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
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        if let Err(err) = require_stabby_capability(bridge, "event:subscribe", event_name.as_str()) {
            return AbiOutcome::Err(err);
        }
        {
            let regs = bridge.event_registrations.lock();
            if regs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                return AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    "cordis/resource-limit-exceeded",
                    format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                ));
            }
        }
        match register_wire_event_on_foreign(
            &bridge.context,
            event_name.as_str(),
            role,
            flags,
            codec_mask,
            state,
            callback,
            Some(Arc::clone(&bridge._library)),
        ) {
            Ok(registration) => {
                let mut regs = bridge.event_registrations.lock();
                if regs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                    drop(regs);
                    registration.remove();
                    return AbiOutcome::Err(AbiError::new(
                        AbiStatusCode::QuotaExceeded,
                        "cordis/resource-limit-exceeded",
                        format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                    ));
                }
                let reg_id = bridge.next_reg_id.fetch_add(1, Ordering::Relaxed);
                regs.insert(reg_id, registration);
                AbiOutcome::Ok(reg_id)
            }
            Err(e) => AbiOutcome::Err(e),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_register_event_listener")))
}

extern "C" fn host_unregister_event(host_data: *mut c_void, registration_id: u64) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        let removed = bridge.event_registrations.lock().remove(&registration_id);
        match removed {
            Some(registration) => {
                registration.remove();
                AbiOutcome::Ok(())
            }
            None => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::NotFound,
                "cordis/event-registration-not-found",
                format!("unknown event registration handle {registration_id}"),
            )),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_unregister_event")))
}

extern "C" fn host_event_codec_mask(host_data: *mut c_void, event_name: AbiStr) -> CodecMask {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return CodecMask::ALL;
        };
        let ev = event_name.as_str();
        let allowed = check_scoped_authority_capability(&bridge.authority, "event:emit", ev)
            || check_scoped_authority_capability(&bridge.authority, "event:query", ev)
            || check_scoped_authority_capability(&bridge.authority, "event:waterfall", ev)
            || check_scoped_authority_capability(&bridge.authority, "event:subscribe", ev);
        if !allowed {
            return CodecMask::EMPTY;
        }
        CodecMask::from_bits(
            bridge.context.event_wire_codec_mask(ev).bits() & CodecMask::ALL.bits(),
        )
        .unwrap_or(CodecMask::EMPTY)
    }))
    .unwrap_or(CodecMask::ALL)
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
        // Last field: dropped AFTER `state` finishes its guest destructor.
        _library: Arc<StabbyLoadedLibrary>,
    }
    unsafe impl Send for OwnedWirePrefixState {}
    unsafe impl Sync for OwnedWirePrefixState {}

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        if prefix.as_str().is_empty() {
            if !check_domain_authority_capability(&bridge.authority, "event:subscribe") {
                return AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::PermissionDenied,
                    "cordis/capability-denied",
                    "capability `event:subscribe` was not granted",
                ));
            }
        } else if let Err(err) =
            require_stabby_capability(bridge, "event:subscribe", prefix.as_str())
        {
            return AbiOutcome::Err(err);
        }
        if codec_mask.is_empty() {
            return AbiOutcome::Err(AbiError::invalid_arg("prefix codec_mask must be non-empty"));
        }
        if bridge.ensure_library_keepalive().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        let owned = Arc::new(OwnedWirePrefixState {
            state,
            _library: Arc::clone(&bridge._library),
        });
        let opts = listener_options_from_flags(flags);
        let core_mask = cordis_core::WireCodecMask::from(codec_mask);
        let reg = bridge.context.on_wire_prefix_with(
            prefix.as_str().to_owned(),
            core_mask,
            move |_ctx, event_name, payload: OpaqueWirePayload| {
                let owned = Arc::clone(&owned);
                let event_name_str = event_name.to_owned();
                async move {
                    let wire_codec = WireCodec::try_from(payload.codec).unwrap_or(WireCodec::Json);
                    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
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
                    .await {
                        Ok(AbiOutcome::Ok(opt_env)) => {
                            let resp = Option::<AbiEnvelope>::from(opt_env).map(|env| {
                                let bytes = env.payload.ensure_host_owned();
                                OpaqueWirePayload {
                                    codec: cordis_core::WireCodecId::from(env.codec),
                                    bytes: cordis_core::event::WireBytes::Shared(Arc::from(
                                        bytes.as_slice(),
                                    )),
                                    origin_tag: payload.origin_tag,
                                }
                            });
                            Ok::<Option<OpaqueWirePayload>, WireEventCallbackError>(resp)
                        }
                        Ok(AbiOutcome::Err(err)) => {
                            let err = err.ensure_host_owned();
                            Err(WireEventCallbackError(err.to_string()))
                        }
                        Ok(AbiOutcome::Panicked(diagnostic)) => {
                            let diagnostic = diagnostic.ensure_host_owned();
                            Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
                        }
                        Err(e) => Err(WireEventCallbackError(e.to_string())),
                    }
                }
            },
            opts,
        );
        match reg {
            Ok(registration) => {
                let mut regs = bridge.event_registrations.lock();
                if regs.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                    drop(regs);
                    registration.remove();
                    return AbiOutcome::Err(AbiError::new(
                        AbiStatusCode::QuotaExceeded,
                        "cordis/resource-limit-exceeded",
                        format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                    ));
                }
                let reg_id = bridge.next_reg_id.fetch_add(1, Ordering::Relaxed);
                regs.insert(reg_id, registration);
                AbiOutcome::Ok(reg_id)
            }
            Err(e) => AbiOutcome::Err(AbiError::internal(e.to_string())),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_on_wire_prefix")))
}

struct ParsedFfiWireEventArgs {
    context: ForeignContext,
    event_name: String,
    routing: Routing,
    wire_payload: OpaqueWirePayload,
}

fn parse_ffi_wire_event_args(
    host_data: *mut c_void,
    capability: &str,
    event_name: AbiStr,
    scoped: bool,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> Result<ParsedFfiWireEventArgs, AbiError> {
    let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
        return Err(AbiError::invalid_arg("null host context"));
    };
    if bridge.context.validate().is_err() {
        return Err(AbiError::unavailable("plugin generation is closed"));
    }
    require_stabby_capability(bridge, capability, event_name.as_str())?;
    if payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
        return Err(AbiError::new(
            AbiStatusCode::QuotaExceeded,
            "cordis/payload-too-large",
            format!(
                "event payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                payload.len()
            ),
        ));
    }
    let payload_vec = payload.ensure_host_owned().as_slice().to_vec();
    let context = bridge.context.clone();
    let routing = if scoped {
        match context.event_scope() {
            Ok(scope) => Routing::Scoped(scope),
            Err(_) => return Err(AbiError::unavailable("plugin generation is closed")),
        }
    } else {
        Routing::Unscoped
    };
    Ok(ParsedFfiWireEventArgs {
        context,
        event_name: event_name.as_str().to_owned(),
        routing,
        wire_payload: OpaqueWirePayload {
            codec: cordis_core::WireCodecId::from(codec),
            bytes: WireBytes::Owned(Arc::new(payload_vec)),
            origin_tag: origin_tag.into(),
        },
    })
}

extern "C" fn host_emit_event(
    host_data: *mut c_void,
    event_name: AbiStr,
    scoped: bool,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let parsed = match parse_ffi_wire_event_args(
            host_data, "event:emit", event_name, scoped, codec, payload, origin_tag,
        ) {
            Ok(args) => args,
            Err(err) => return AbiFuture::err(err),
        };
        AbiFuture::new(async move {
            match parsed
                .context
                .emit_wire(parsed.event_name, parsed.routing, parsed.wire_payload)
                .await
            {
                Ok(()) => AbiOutcome::Ok(()),
                Err(ForeignWireDispatchError::StaleGeneration) => {
                    AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"))
                }
                Err(ForeignWireDispatchError::Dispatch(e)) => {
                    AbiOutcome::Err(map_wire_dispatch_err("cordis/event-emit", e))
                }
            }
        })
    }))
    .unwrap_or_else(|_| {
        AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("panic in host_emit_event")) })
    })
}

extern "C" fn host_query_event(
    host_data: *mut c_void,
    event_name: AbiStr,
    scoped: bool,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let parsed = match parse_ffi_wire_event_args(
            host_data, "event:query", event_name, scoped, codec, payload, origin_tag,
        ) {
            Ok(args) => args,
            Err(err) => return AbiFuture::err(err),
        };
        AbiFuture::new(async move {
            match parsed
                .context
                .query_wire(parsed.event_name, parsed.routing, parsed.wire_payload)
                .await
            {
                Ok(QueryOutcome::Answer(out)) => AbiOutcome::Ok(StabbyOption::Some(
                    AbiEnvelope::new(
                        WireCodec::try_from(out.codec).unwrap_or(WireCodec::Json),
                        AbiBytes::from_slice(out.bytes.as_slice()),
                    ),
                )),
                Ok(QueryOutcome::Miss) => AbiOutcome::Ok(StabbyOption::None()),
                Err(ForeignWireDispatchError::StaleGeneration) => {
                    AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"))
                }
                Err(ForeignWireDispatchError::Dispatch(e)) => {
                    AbiOutcome::Err(map_wire_dispatch_err("cordis/event-query", e))
                }
            }
        })
    }))
    .unwrap_or_else(|_| {
        AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("panic in host_query_event")) })
    })
}

extern "C" fn host_waterfall_event(
    host_data: *mut c_void,
    event_name: AbiStr,
    scoped: bool,
    codec: WireCodec,
    payload: AbiBytes,
    origin_tag: StabbyOption<u64>,
) -> AbiFuture<AbiEnvelope> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let parsed = match parse_ffi_wire_event_args(
            host_data, "event:waterfall", event_name, scoped, codec, payload, origin_tag,
        ) {
            Ok(args) => args,
            Err(err) => return AbiFuture::err(err),
        };
        AbiFuture::new(async move {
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
                Ok(out) => AbiOutcome::Ok(AbiEnvelope::new(
                    WireCodec::try_from(out.codec).unwrap_or(WireCodec::Json),
                    AbiBytes::from_slice(out.bytes.as_slice()),
                )),
                Err(ForeignWireDispatchError::StaleGeneration) => {
                    AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"))
                }
                Err(ForeignWireDispatchError::Dispatch(e)) => {
                    AbiOutcome::Err(map_wire_dispatch_err("cordis/event-waterfall", e))
                }
            }
        })
    }))
    .unwrap_or_else(|_| {
        AbiFuture::new(async {
            AbiOutcome::Panicked(AbiStr::from("panic in host_waterfall_event"))
        })
    })
}

extern "C" fn host_new_service_realm(host_data: *mut c_void) -> AbiOutcome<u64> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        match bridge.context.new_service_realm_checked() {
            Ok(realm) => match bridge.handles.insert_realm(realm) {
                Some(id) => AbiOutcome::Ok(id),
                None => AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    "cordis/resource-exhausted",
                    format!(
                        "service realm handle table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                    ),
                )),
            },
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_new_service_realm")))
}

extern "C" fn host_with_isolated_service(
    host_data: *mut c_void,
    name: AbiStr,
) -> AbiOutcome<*mut c_void> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        match bridge
            .context
            .with_isolated_service(ServiceName::from(name.as_str().to_owned()))
        {
            Ok(child_ctx) => match bridge.derive_child(child_ctx, true) {
                Ok(child_bridge) => AbiOutcome::Ok(Arc::into_raw(child_bridge) as *mut c_void),
                Err(err) => AbiOutcome::Err(err),
            },
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_with_isolated_service")))
}

extern "C" fn host_with_service_realms(
    host_data: *mut c_void,
    mappings: StabbyVec<AbiRealmMapping>,
) -> AbiOutcome<*mut c_void> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        let mut resolved = Vec::with_capacity(mappings.as_slice().len());
        for mapping in mappings.as_slice() {
            let Some(realm) = bridge.handles.get_realm(mapping.realm_handle) else {
                return AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    format!("unknown service realm handle {}", mapping.realm_handle),
                ));
            };
            resolved.push((
                ServiceName::from(mapping.service_name.as_str().to_owned()),
                realm,
            ));
        }

        match bridge.context.with_service_realms(resolved) {
            Ok(Ok(child_ctx)) => match bridge.derive_child(child_ctx, true) {
                Ok(child_bridge) => AbiOutcome::Ok(Arc::into_raw(child_bridge) as *mut c_void),
                Err(err) => AbiOutcome::Err(err),
            },
            Ok(Err(err)) => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::InvalidArg,
                "cordis/realm-mapping-error",
                err.to_string(),
            )),
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_with_service_realms")))
}

extern "C" fn host_scope(host_data: *mut c_void) -> AbiOutcome<u64> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        match bridge.context.scope() {
            Ok(scope) => match bridge.handles.insert_scope(scope) {
                Some(id) => AbiOutcome::Ok(id),
                None => AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::QuotaExceeded,
                    "cordis/resource-exhausted",
                    format!("scope handle table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                )),
            },
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_scope")))
}

extern "C" fn host_with_child_scope(host_data: *mut c_void) -> AbiOutcome<*mut c_void> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        match bridge.context.with_child_scope() {
            Ok(child_ctx) => match bridge.derive_child(child_ctx, false) {
                Ok(child_bridge) => AbiOutcome::Ok(Arc::into_raw(child_bridge) as *mut c_void),
                Err(err) => AbiOutcome::Err(err),
            },
            Err(_) => AbiOutcome::Err(AbiError::unavailable("plugin generation is closed")),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_with_child_scope")))
}

extern "C" fn host_drop_handle(host_data: *mut c_void, handle_kind: u8, handle_id: u64) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return;
        };
        match handle_kind {
            c_abi_v1::HANDLE_KIND_SERVICE_REALM => bridge.handles.remove_realm(handle_id),
            c_abi_v1::HANDLE_KIND_SCOPE => bridge.handles.remove_scope(handle_id),
            _ => {}
        }
    }));
}

extern "C" fn host_log(host_data: *mut c_void, level: u8, target: AbiStr, message: AbiStr) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return;
        };
        let target_str = target.as_str();
        let msg = message.as_str();
        let core_level = match level {
            0 => CoreLogLevel::Error,
            1 => CoreLogLevel::Warn,
            2 => CoreLogLevel::Info,
            _ => CoreLogLevel::Debug,
        };
        let logger = bridge.context.logger();
        if target_str.is_empty() {
            logger.log(core_level, msg);
        } else {
            logger.with_name(target_str).log(core_level, msg);
        }
    }));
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

extern "C" fn host_caller_plugin_id(host_data: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        match current_host_caller_authority() {
            Some(caller) => AbiOutcome::Ok(StabbyOption::Some(AbiStr::from(caller.plugin_id()))),
            None => AbiOutcome::Ok(StabbyOption::None()),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_caller_plugin_id")))
}

extern "C" fn host_caller_has_permission(host_data: *mut c_void, permission_id: AbiStr) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return false;
        };
        let perm = permission_id.as_str();
        current_host_caller_authority()
            .is_some_and(|caller| caller.checker().check_scoped_permission(perm))
    }))
    .unwrap_or(false)
}

extern "C" fn host_container_dir(host_data: *mut c_void, kind: u8) -> AbiOutcome<AbiStr> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        let dir_kind = match kind {
            0 => ContainerDirKind::Data,
            1 => ContainerDirKind::Cache,
            2 => ContainerDirKind::Tmp,
            _ => {
                return AbiOutcome::Err(AbiError::invalid_arg(format!(
                    "unknown container_dir kind `{kind}`"
                )));
            }
        };
        let Some(dirs) = bridge.authority.container_dirs() else {
            return AbiOutcome::Err(AbiError::not_found(
                "container_dirs not configured for this plugin instance",
            ));
        };
        let path = dirs.get(dir_kind);
        AbiOutcome::Ok(AbiStr::from(path.to_string_lossy().as_ref()))
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_container_dir")))
}

extern "C" fn host_stream_open(
    host_data: *mut c_void,
    initial_credit: u32,
) -> AbiOutcome<AbiStreamPair> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        let Ok(registry) = HostStreamRegistry::for_context(&bridge.context) else {
            return AbiOutcome::Err(AbiError::unavailable("stream registry unavailable"));
        };
        let limits = CordisStreamLimits::default();
        match registry.open_wire_stream(&bridge.context, initial_credit, limits) {
            Ok((tx_handle, rx_handle)) => AbiOutcome::Ok(AbiStreamPair {
                tx_handle,
                rx_handle,
            }),
            Err(err) => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::Internal,
                "cordis/stream-open-failed",
                err.to_string(),
            )),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_stream_open")))
}

extern "C" fn host_stream_send(
    host_data: *mut c_void,
    tx_handle: u64,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiFuture::err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiFuture::err(AbiError::unavailable("plugin generation is closed"));
        }
        let registry = match HostStreamRegistry::for_context(&bridge.context) {
            Ok(r) => r,
            Err(e) => return AbiFuture::err(AbiError::unavailable(e.to_string())),
        };
        let max_frame_bytes = match registry.tx_max_frame_bytes(tx_handle) {
            Ok(limit) => limit,
            Err(err) => {
                return AbiFuture::err(AbiError::new(
                    AbiStatusCode::Internal,
                    "cordis/stream-send-failed",
                    err.to_string(),
                ));
            }
        };
        if payload.len() > max_frame_bytes {
            return AbiFuture::err(AbiError::new(
                AbiStatusCode::QuotaExceeded,
                "cordis/stream-send-failed",
                format!(
                    "stream frame size {} bytes exceeds max_frame_bytes limit ({max_frame_bytes})",
                    payload.len()
                ),
            ));
        }
        let host_payload = payload.ensure_host_owned();
        let context = bridge.context.clone();
        AbiFuture::new(async move {
            if context.validate().is_err() {
                return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
            }
            match registry.send(tx_handle, codec, host_payload).await {
                Ok(()) => AbiOutcome::Ok(()),
                Err(err) => AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::Internal,
                    "cordis/stream-send-failed",
                    err.to_string(),
                )),
            }
        })
    }))
    .unwrap_or_else(|_| {
        AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("panic in host_stream_send")) })
    })
}

extern "C" fn host_stream_recv(
    host_data: *mut c_void,
    rx_handle: u64,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiFuture::err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiFuture::err(AbiError::unavailable("plugin generation is closed"));
        }
        let registry = match HostStreamRegistry::for_context(&bridge.context) {
            Ok(r) => r,
            Err(e) => return AbiFuture::err(AbiError::unavailable(e.to_string())),
        };
        let context = bridge.context.clone();
        AbiFuture::new(async move {
            if context.validate().is_err() {
                return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
            }
            match registry.recv(rx_handle).await {
                Ok(Some((codec, payload))) => {
                    AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
                }
                Ok(None) => AbiOutcome::Ok(StabbyOption::None()),
                Err(err) => AbiOutcome::Err(AbiError::new(
                    AbiStatusCode::Internal,
                    "cordis/stream-recv-failed",
                    err.to_string(),
                )),
            }
        })
    }))
    .unwrap_or_else(|_| {
        AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("panic in host_stream_recv")) })
    })
}

extern "C" fn host_stream_grant(
    host_data: *mut c_void,
    rx_handle: u64,
    credit: u32,
) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        let Ok(registry) = HostStreamRegistry::for_context(&bridge.context) else {
            return AbiOutcome::Err(AbiError::unavailable("stream registry unavailable"));
        };
        match registry.grant(rx_handle, credit) {
            Ok(()) => AbiOutcome::Ok(()),
            Err(err) => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::Internal,
                "cordis/stream-grant-failed",
                err.to_string(),
            )),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_stream_grant")))
}

extern "C" fn host_stream_close(host_data: *mut c_void, handle: u64) -> AbiOutcome<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiOutcome::Err(AbiError::invalid_arg("null host context"));
        };
        if bridge.context.validate().is_err() {
            return AbiOutcome::Err(AbiError::unavailable("plugin generation is closed"));
        }
        let Ok(registry) = HostStreamRegistry::for_context(&bridge.context) else {
            return AbiOutcome::Err(AbiError::unavailable("stream registry unavailable"));
        };
        match registry.close(handle) {
            Ok(()) => AbiOutcome::Ok(()),
            Err(err) => AbiOutcome::Err(AbiError::new(
                AbiStatusCode::Internal,
                "cordis/stream-close-failed",
                err.to_string(),
            )),
        }
    }))
    .unwrap_or_else(|_| AbiOutcome::Panicked(AbiStr::from("panic in host_stream_close")))
}

static STABBY_HOST_VTABLE: AbiHostVtable = AbiHostVtable {
    register_effect: host_register_effect,
    register_async_effect: host_register_async_effect,
    spawn_task: host_spawn_task,
    provide_service: host_provide_service,
    unpublish_service: host_unpublish_service,
    lookup_native_service: host_lookup_native_service,
    portable_service_codec_mask: host_portable_service_codec_mask,
    call_portable_service: host_call_portable_service,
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
};

#[cfg(test)]
mod tests {
    use super::*;

    fn standard_test_authority(plugin_id: &str) -> Arc<PluginAuthority> {
        let policy = cordis_permissions::PermissionPolicyConfig {
            preset: cordis_permissions::PermissionPreset::Standard,
            ..Default::default()
        };
        let grant = cordis_permissions::PermissionGrant::compile(
            plugin_id,
            &cordis_permissions::PermissionEntitlements::default(),
            None,
            &policy,
            None,
        )
        .expect("compile standard test authority");
        Arc::new(PluginAuthority::from_grant(grant))
    }
    use cordis_core::Context as CoreContext;
    use std::convert::Infallible;

    extern "C" fn noop_descriptor() -> AbiPluginDescriptor {
        AbiPluginDescriptor {
            name: AbiStr::from("test.dummy"),
            version: AbiStr::from("0.1.0"),
            inject: StabbyVec::new(),
            permissions: AbiStr::from(""),
            locales: AbiStr::from(""),
            flags: 0,
        }
    }

    extern "C" fn noop_apply(_host: AbiHostContext, _cfg: AbiBytes) -> AbiFuture<()> {
        AbiFuture::ready(AbiOutcome::Ok(()))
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

    fn make_dummy_bridge(context: ForeignContext, name: &str) -> Arc<StabbyHostBridge> {
        let dummy_library = Arc::new(StabbyLoadedLibrary {
            _type_report_cache: AbiTypeReportCache::new(),
            entry: StabbyPluginEntry {
                abi_version: ABI_VERSION,
                descriptor: noop_descriptor,
                apply: noop_apply,
            },
            descriptor: AbiPluginDescriptor {
                name: AbiStr::from(name),
                version: AbiStr::from("0.1.0"),
                inject: StabbyVec::new(),
                permissions: AbiStr::from(""),
                locales: AbiStr::from(""),
                flags: 0,
            },
            library: None,
            preloaded_runtime: None,
            staged: None,
            policy: StabbyUnloadPolicy::RetainMapping,
            path: PathBuf::new(),
        });
        let scope = HostAsyncScope::bind(&context).expect("bind host async scope");
        Arc::new(StabbyHostBridge {
            context,
            scope,
            native_abi_table: Arc::new(NativeAbiTable::new()),
            authority: default_restricted_authority("test.stabby.bridge"),
            publications: Arc::new(Mutex::new(HashMap::new())),
            event_registrations: Arc::new(Mutex::new(HashMap::new())),
            next_pub_id: Arc::new(AtomicU64::new(1)),
            next_reg_id: Arc::new(AtomicU64::new(1)),
            handles: Arc::new(GenerationHandleTable::new()),
            codec_cache: Arc::new(PortableCodecCache::new()),
            next_realm_id: Arc::new(AtomicU64::new(1)),
            realm_id: 0,
            _realm_cache_guard: None,
            lib_keepalive_registered: Arc::new(Mutex::new(false)),
            effect_count: Arc::new(AtomicUsize::new(0)),
            spawned_task_count: Arc::new(AtomicUsize::new(0)),
            derived_context_count: Arc::new(AtomicUsize::new(0)),
            is_derived: false,
            _library: dummy_library,
        })
    }

    extern "C" fn echo_portable_dispatch(
        _state: *mut c_void,
        method: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        let mut out = format!("{}:", method.as_str()).into_bytes();
        out.extend_from_slice(payload.as_slice());
        AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(codec, AbiBytes::from_vec(out))))
    }

    extern "C" fn portable_roundtrip_apply(
        host: AbiHostContext,
        _cfg: AbiBytes,
    ) -> AbiFuture<()> {
        let svc_name = "test.stabby.echo";
        let method = "ping";
        let payload = br#"{"msg":"hello"}"#;
        let json_mask = CodecMask::from_codec(WireCodec::Json);

        let vtable = unsafe { &*host.vtable() };
        let pub_res = (vtable.provide_service)(
            host.host_data(),
            AbiStr::from(svc_name),
            ContractFingerprint::from_schema("test"),
            StabbyOption::None(),
            AbiOwnedPtr::null(),
            json_mask,
            AbiOwnedPtr::null(),
            Some(echo_portable_dispatch),
        );
        let pub_id = match pub_res {
            AbiOutcome::Ok(id) => id,
            other => {
                return AbiFuture::err(AbiError::internal(format!(
                    "provide_service failed: {other:?}"
                )));
            }
        };
        let queried_mask =
            (vtable.portable_service_codec_mask)(host.host_data(), AbiStr::from(svc_name));
        if queried_mask != json_mask {
            return AbiFuture::err(AbiError::internal(format!(
                "expected mask {json_mask:?}, got {queried_mask:?}"
            )));
        }

        let call_fut = (vtable.call_portable_service)(
            host.host_data(),
            AbiStr::from(svc_name),
            ContractFingerprint::from_schema("test"),
            WireCodec::Json,
            AbiStr::from(method),
            AbiBytes::from_slice(payload),
        );

        AbiFuture::new(async move {
            let host = host;
            match call_fut.await {
                AbiOutcome::Ok(env) => {
                    let host_data = host.host_data();
                    let vtable = unsafe { &*host.vtable() };
                    if env.codec != WireCodec::Json {
                        return AbiOutcome::Err(AbiError::internal(format!(
                            "expected JSON codec, got {:?}",
                            env.codec
                        )));
                    }
                    let expected = br#"ping:{"msg":"hello"}"#;
                    if env.payload.as_slice() != expected {
                        return AbiOutcome::Err(AbiError::internal(format!(
                            "unexpected payload: {}",
                            String::from_utf8_lossy(env.payload.as_slice())
                        )));
                    }
                    if !matches!((vtable.unpublish_service)(host_data, pub_id), AbiOutcome::Ok(()))
                    {
                        return AbiOutcome::Err(AbiError::internal("unpublish_service failed"));
                    }
                    // Idempotent second unpublish must also return Ok.
                    if !matches!((vtable.unpublish_service)(host_data, pub_id), AbiOutcome::Ok(()))
                    {
                        return AbiOutcome::Err(AbiError::internal(
                            "idempotent unpublish_service failed",
                        ));
                    }
                    let after_mask =
                        (vtable.portable_service_codec_mask)(host_data, AbiStr::from(svc_name));
                    if !after_mask.is_empty() {
                        return AbiOutcome::Err(AbiError::internal(format!(
                            "expected empty codec mask after unpublish, got {after_mask:?}"
                        )));
                    }
                    AbiOutcome::Ok(())
                }
                other => AbiOutcome::Err(AbiError::internal(format!(
                    "expected AbiOutcome::Ok, got {other:?}"
                ))),
            }
        })
    }

    #[tokio::test]
    async fn stabby_instance_portable_service_provide_call_and_unpublish_roundtrip() {
        let executor = Arc::new(StabbyExecutor {
            library: Arc::new(StabbyLoadedLibrary {
                _type_report_cache: AbiTypeReportCache::new(),
                entry: StabbyPluginEntry {
                    abi_version: ABI_VERSION,
                    descriptor: noop_descriptor,
                    apply: portable_roundtrip_apply,
                },
                descriptor: AbiPluginDescriptor {
                    name: AbiStr::from("test.stabby.portable_roundtrip"),
                    version: AbiStr::from("0.1.0"),
                    inject: StabbyVec::new(),
                    permissions: AbiStr::from(""),
                    locales: AbiStr::from(""),
                    flags: 0,
                },
                library: None,
                preloaded_runtime: None,
                staged: None,
                policy: StabbyUnloadPolicy::RetainMapping,
                path: PathBuf::new(),
            }),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            authority: standard_test_authority("test.stabby.portable"),
        });

        let root = CoreContext::new();
        let prepared = executor
            .prepare_plugin(serde_json::json!({}))
            .expect("prepare stabby portable roundtrip plugin");
        let handle = root
            .spawn(prepared)
            .await
            .expect("stabby portable service provide + call + unpublish roundtrip must succeed");
        handle.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn host_provide_service_rejects_empty_codec_mask() {
        let root = CoreContext::new();
        let captured = Arc::new(Mutex::new(None));
        let plugin = ForeignPlugin::new(
            "test.stabby.provide_empty_codec_mask",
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

        let bridge = make_dummy_bridge(context, "test.dummy.provide");
        let host_data = Arc::as_ptr(&bridge) as *mut c_void;

        let res = host_provide_service(
            host_data,
            AbiStr::from("test.service.invalid_mask"),
            ContractFingerprint::from_schema("test"),
            StabbyOption::None(),
            AbiOwnedPtr::null(),
            CodecMask::EMPTY,
            AbiOwnedPtr::null(),
            Some(echo_portable_dispatch),
        );
        assert!(
            matches!(res, AbiOutcome::Err(_)),
            "empty codec mask should return AbiOutcome::Err, got {res:?}"
        );

        drop(bridge);
        handle.dispose().await.unwrap();
    }

    #[test]
    fn sharded_generational_slab_rejects_stale_tokens_and_handles_concurrent_access() {
        let slab: Arc<ShardedGenerationalSlab<u64>> = Arc::new(ShardedGenerationalSlab::new());

        let tok1 = slab.insert(101).expect("insert 1");
        assert_ne!(tok1, 0);
        let (shard1, slot1, gen1) = ShardedGenerationalSlab::<u64>::unpack_token(tok1);
        assert_eq!(gen1, 1);
        assert_eq!(slab.take(tok1), Some(101));
        assert_eq!(slab.take(tok1), None, "double-take must return None");

        let mut tokens = Vec::new();
        let mut reused_token = None;
        for i in 0..(AROUND_NUM_SHARDS * 2) {
            let t = slab.insert(1000 + i as u64).expect("insert");
            let (s, sl, g) = ShardedGenerationalSlab::<u64>::unpack_token(t);
            if s == shard1 && sl == slot1 {
                assert_eq!(g, 2, "reused slot must bump generation");
                reused_token = Some(t);
            }
            tokens.push(t);
        }
        assert!(reused_token.is_some(), "slot must be reused from free_list");
        assert_eq!(
            slab.take(tok1),
            None,
            "stale gen1 token must not alias live gen2 slot"
        );
        for t in tokens {
            assert!(slab.take(t).is_some());
        }

        let handles: Vec<_> = (0..8)
            .map(|tid| {
                let slab = Arc::clone(&slab);
                std::thread::spawn(move || {
                    for i in 0..256u64 {
                        let val = (tid as u64) * 10_000 + i;
                        let tok = slab.insert(val).expect("concurrent insert");
                        assert_eq!(slab.take(tok), Some(val));
                        assert_eq!(slab.take(tok), None);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("thread join");
        }
    }

    #[tokio::test]
    async fn stabby_vtable_scope_realm_handles_and_toctou_event_codec_changed_error() {
        extern "C" fn scope_realm_and_event_apply(
            host: AbiHostContext,
            _cfg: AbiBytes,
        ) -> AbiFuture<()> {
            let vtable = unsafe { &*host.vtable() };
            let event = "inv.stabby.toctou";

            let mask = (vtable.event_codec_mask)(host.host_data(), AbiStr::from(event));
            let expected_mask = CodecMask::from_codec(WireCodec::Cbor).union(CodecMask::from_codec(WireCodec::Json));
            if mask != expected_mask {
                return AbiFuture::err(AbiError::internal(format!(
                    "expected {expected_mask:?}, got {mask:?}"
                )));
            }

            let realm_handle = match (vtable.new_service_realm)(host.host_data()) {
                AbiOutcome::Ok(id) if id != 0 => id,
                other => {
                    return AbiFuture::err(AbiError::internal(format!(
                        "new_service_realm failed: {other:?}"
                    )));
                }
            };

            let svc_name = "inv.isolated.svc";
            let isolated_ctx = match host.with_isolated_service(AbiStr::from(svc_name)) {
                AbiOutcome::Ok(c) if !c.is_null() => c,
                _ => {
                    return AbiFuture::err(AbiError::internal("with_isolated_service failed"));
                }
            };
            drop(isolated_ctx);

            let mut mappings = StabbyVec::new();
            mappings.push(AbiRealmMapping {
                service_name: AbiStr::from(svc_name),
                realm_handle,
            });
            let multi_realm_ctx = match host.with_service_realms(mappings) {
                AbiOutcome::Ok(c) if !c.is_null() => c,
                _ => {
                    return AbiFuture::err(AbiError::internal("with_service_realms failed"));
                }
            };
            drop(multi_realm_ctx);

            let scope_handle = match (vtable.scope)(host.host_data()) {
                AbiOutcome::Ok(id) if id != 0 => id,
                other => {
                    return AbiFuture::err(AbiError::internal(format!("scope failed: {other:?}")));
                }
            };
            let child_ctx = match host.with_child_scope() {
                AbiOutcome::Ok(c) if !c.is_null() => c,
                _ => {
                    return AbiFuture::err(AbiError::internal("with_child_scope failed"));
                }
            };
            let child_scope_handle = match (vtable.scope)(child_ctx.host_data()) {
                AbiOutcome::Ok(id) if id != 0 && id != scope_handle => id,
                other => {
                    return AbiFuture::err(AbiError::internal(format!(
                        "child scope handle invalid: {other:?}"
                    )));
                }
            };
            (vtable.drop_handle)(
                child_ctx.host_data(),
                c_abi_v1::HANDLE_KIND_SCOPE,
                child_scope_handle,
            );
            drop(child_ctx);

            (vtable.drop_handle)(host.host_data(), c_abi_v1::HANDLE_KIND_SCOPE, scope_handle);
            (vtable.drop_handle)(
                host.host_data(),
                c_abi_v1::HANDLE_KIND_SERVICE_REALM,
                realm_handle,
            );
            let mut stale_mappings = StabbyVec::new();
            stale_mappings.push(AbiRealmMapping {
                service_name: AbiStr::from(svc_name),
                realm_handle,
            });
            if matches!(host.with_service_realms(stale_mappings), AbiOutcome::Ok(_)) {
                return AbiFuture::err(AbiError::internal(
                    "dropped realm handle must be rejected",
                ));
            }

            let rkyv_fut = (vtable.emit_event)(
                host.host_data(),
                AbiStr::from(event),
                false,
                WireCodec::Rkyv,
                AbiBytes::from_slice(b"bad"),
                StabbyOption::None(),
            );
            let json_payload = br#"{"retried":true}"#;
            let json_fut = (vtable.emit_event)(
                host.host_data(),
                AbiStr::from(event),
                false,
                WireCodec::Json,
                AbiBytes::from_slice(json_payload),
                StabbyOption::None(),
            );

            AbiFuture::new(async move {
                let _keep_host = host;
                match rkyv_fut.await {
                    AbiOutcome::Err(err)
                        if err.code.as_str() == c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED => {}
                    other => {
                        return AbiOutcome::Err(AbiError::internal(format!(
                            "expected cordis/event-codec-changed, got {other:?}"
                        )));
                    }
                }
                json_fut.await
            })
        }

        let root = CoreContext::new();
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_cb = Arc::clone(&seen);
        let _reg = root
            .on_wire_with(
                "inv.stabby.toctou",
                cordis_core::WireCodecMask::from(CodecMask::from_codec(WireCodec::Cbor).union(CodecMask::from_codec(WireCodec::Json))),
                cordis_core::event::observer(
                    move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                        let seen = Arc::clone(&seen_cb);
                        async move {
                            if payload.codec == cordis_core::WireCodecId::from(WireCodec::Json)
                                && payload.bytes.as_slice() == br#"{"retried":true}"#
                            {
                                seen.fetch_add(1, Ordering::SeqCst);
                            }
                            Ok::<(), std::convert::Infallible>(())
                        }
                    },
                ),
                cordis_core::event::ListenerOptions::default(),
            )
            .expect("register polyglot listener");

        let executor = Arc::new(StabbyExecutor {
            library: Arc::new(StabbyLoadedLibrary {
                _type_report_cache: AbiTypeReportCache::new(),
                entry: StabbyPluginEntry {
                    abi_version: ABI_VERSION,
                    descriptor: noop_descriptor,
                    apply: scope_realm_and_event_apply,
                },
                descriptor: AbiPluginDescriptor {
                    name: AbiStr::from("inv.stabby.scope_realm"),
                    version: AbiStr::from("0.1.0"),
                    inject: StabbyVec::new(),
                    permissions: AbiStr::from(""),
                    locales: AbiStr::from(""),
                    flags: 0,
                },
                library: None,
                preloaded_runtime: None,
                staged: None,
                policy: StabbyUnloadPolicy::RetainMapping,
                path: PathBuf::new(),
            }),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            authority: standard_test_authority("inv.stabby.scope_realm"),
        });
        let prepared = executor
            .prepare_plugin(serde_json::json!({}))
            .expect("prepare stabby plugin");
        let handle = root
            .spawn(prepared)
            .await
            .expect("stabby scope/realm/toctou plugin must succeed");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        handle.dispose().await.unwrap();
    }

    extern "C" fn noop_wire_prefix_cb(
        _state: *mut c_void,
        _event_name: AbiStr,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
    }

    #[test]
    fn stabby_host_permission_bridge_contracts_hold() {
        struct ThreadWaker(std::thread::Thread);
        impl std::task::Wake for ThreadWaker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut cx = std::task::Context::from_waker(&waker);

        let mut fut = std::pin::pin!(async {
            let root = CoreContext::new();
            let _wire_reg = root
                .on_wire_with(
                    "demo.ev",
                    cordis_core::WireCodecMask::from(CodecMask::from_codec(WireCodec::Json)),
                    cordis_core::event::observer(
                        |_ctx, _payload: cordis_core::event::OpaqueWirePayload| async {
                            Ok::<(), std::convert::Infallible>(())
                        },
                    ),
                    cordis_core::event::ListenerOptions::default(),
                )
                .expect("register demo.ev wire listener");

            let captured = Arc::new(Mutex::new(None));
            let plugin = ForeignPlugin::new(
                "test.stabby.perm_contracts",
                Arc::new(CaptureExecutor(Arc::clone(&captured))),
            );
            let input = Plugin::prepare(&plugin, ()).unwrap();
            let handle = root
                .spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .expect("spawn capture");
            let fctx = captured.lock().take().expect("captured ForeignContext");

            let make_auth = |allow: &[&str], dirs: Option<ContainerDirs>| -> Arc<PluginAuthority> {
                let grant = cordis_permissions::PermissionGrant::compile(
                    "test.stabby.perm",
                    &cordis_permissions::PermissionEntitlements::default(),
                    None,
                    &cordis_permissions::PermissionPolicyConfig {
                        preset: cordis_permissions::PermissionPreset::Restricted,
                        allow: allow.iter().copied().map(str::to_owned).collect(),
                        ..Default::default()
                    },
                    dirs,
                )
                .expect("compile auth");
                Arc::new(PluginAuthority::from_grant(grant))
            };

            let bridge_with = |auth: Arc<PluginAuthority>| -> Arc<StabbyHostBridge> {
                let mut b = make_dummy_bridge(fctx.clone(), "test.stabby.perm");
                Arc::get_mut(&mut b).expect("sole Arc").authority = auth;
                b
            };

            let bridge_base = bridge_with(make_auth(&[], None));
            let base_ptr = Arc::as_ptr(&bridge_base) as *mut c_void;

            // 1. `require_stabby_capability` fail-closed vs granted.
            assert!(require_stabby_capability(&bridge_base, "service:call", "svc.x").is_err());

            // 2. `host_event_codec_mask` 4-domain disjunction: each single grant independently unlocks mask.
            let json_mask = CodecMask::from_codec(WireCodec::Json);
            assert_eq!(
                host_event_codec_mask(base_ptr, AbiStr::from("demo.ev")),
                CodecMask::EMPTY
            );
            for single_perm in [
                "event:emit:demo.ev",
                "event:query:demo.ev",
                "event:waterfall:demo.ev",
                "event:subscribe:demo.ev",
            ] {
                let b = bridge_with(make_auth(&[single_perm], None));
                let ptr = Arc::as_ptr(&b) as *mut c_void;
                assert_eq!(
                    host_event_codec_mask(ptr, AbiStr::from("demo.ev")),
                    json_mask,
                    "single permission `{single_perm}` must authorize event_codec_mask"
                );
            }

            // 3. `host_on_wire_prefix` empty-prefix domain check vs granted.
            assert!(matches!(
                host_on_wire_prefix(
                    base_ptr,
                    AbiStr::from(""),
                    0,
                    json_mask,
                    AbiOwnedPtr::null(),
                    noop_wire_prefix_cb,
                ),
                AbiOutcome::Err(ref e) if e.status == AbiStatusCode::PermissionDenied
            ));
            let sub_bridge = bridge_with(make_auth(&["event:subscribe"], None));
            let sub_ptr = Arc::as_ptr(&sub_bridge) as *mut c_void;
            assert!(matches!(
                host_on_wire_prefix(
                    sub_ptr,
                    AbiStr::from(""),
                    0,
                    json_mask,
                    AbiOwnedPtr::null(),
                    noop_wire_prefix_cb,
                ),
                AbiOutcome::Ok(id) if id >= 1
            ));

            // 4. `host_caller_has_permission` true, false, and no-caller cases.
            assert!(!host_caller_has_permission(
                base_ptr,
                AbiStr::from("demo:allowed")
            ));
            let caller_auth = make_auth(&["demo:allowed"], None);
            {
                let _guard = enter_host_caller_authority(Some(&caller_auth));
                assert!(host_caller_has_permission(
                    base_ptr,
                    AbiStr::from("demo:allowed")
                ));
                assert!(!host_caller_has_permission(
                    base_ptr,
                    AbiStr::from("demo:missing")
                ));
            }

            // 5. `host_container_dir` unconfigured vs configured.
            assert!(matches!(
                host_container_dir(base_ptr, 0),
                AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
            ));
            let tmp = tempfile::tempdir().expect("tempdir");
            let dirs = ContainerDirs::try_new(
                tmp.path().join("d"),
                tmp.path().join("c"),
                tmp.path().join("t"),
            )
            .expect("dirs");
            let dir_bridge = bridge_with(make_auth(&[], Some(dirs.clone())));
            assert!(matches!(
                host_container_dir(Arc::as_ptr(&dir_bridge) as *mut c_void, 0),
                AbiOutcome::Ok(ref s) if s.as_str() == dirs.data_dir.to_string_lossy()
            ));

            handle.dispose().await.unwrap();
        });
        loop {
            if let std::task::Poll::Ready(()) = fut.as_mut().poll(&mut cx) {
                break;
            }
            std::thread::park();
        }
    }
}
