//! Dynamic `cdylib` plugin executor backed by `stabby` runtime ABI layout
//! verification, host-driven `DynFuture` polling, atomic multi-lane service
//! publication, direct per-`EventName` wire-bucket routing, 64-shard
//! generational `around` continuation slab, and FFI panic containment.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use cordis_core::event::{
    DispatchError, ListenerOptions, Next as CoreNext, OpaqueWirePayload, QueryOutcome, Routing,
    WireBytes, WireEvent, around, mapper, observer, responder,
};
use cordis_core::logger::Level as CoreLogLevel;
use cordis_core::service::{
    MultiLanePayload, PortableContract, PortableServiceFailure, Service as CoreService,
    ServiceName, ServicePublication, ServicePublishError,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::core_bridge::{
    NativeBridgeOps, NativeBridgeService, ROLE_AROUND, ROLE_MAPPER, ROLE_OBSERVER, ROLE_RESPONDER,
    WireStreamRxOps,
};
use cordis_plugin_abi::stabby_v1::{
    ABI_FLAG_SAFE_UNLOAD, ABI_VERSION, AbiBytesResult, AbiDerivedContextResult, AbiHandleResult,
    AbiHostContext, AbiHostVtable, AbiNativeServiceLease, AbiOwnedBytes, AbiPluginDescriptor,
    AbiPubResult, AbiRealmMapping, AbiStatus, AbiStreamPairResult, AbiTypeReport, ENTRY_SYMBOL,
    EventCallbackFn, PluginEntryFn, PortableDispatchFn, WirePrefixCallbackFn, into_bytes_future,
    into_status_future, stabby::future::DynFuture, stabby::libloading::StabbyLibrary,
    stabby::string::String as StabbyString,
};
use crate::stream::{CordisStreamLimits, CoreStreamAnchor, host_stream_registry};
use parking_lot::Mutex;
use thiserror::Error;

use crate::async_boundary::{
    BoundaryError, BoundaryPhase, HostAsyncScope, PanicSafeFuture, catch_boundary_panic,
};
use crate::dual_lane::{
    AbiTypeReportCache, CodecId, CodecRequest, CodecResponse, CodecSet, MultiLanePublicationGuard,
    NativeAbiContract, NativeAbiTable, PortableCodecCache, make_codec_portable_endpoint,
};
use crate::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, ForeignWireDispatchError,
    PluginExecutor,
};
use crate::library_staging::{
    StagePolicy, StagedFileLease, stage_dynamic_library_lease,
    stage_dynamic_library_lease_with_policy,
};
use crate::runtime_store::PreloadedRuntime;

/// Single `'static` fingerprint cache for static host `AbiTypeReport`s.
static STATIC_TYPE_REPORT_CACHE: LazyLock<AbiTypeReportCache> =
    LazyLock::new(AbiTypeReportCache::new);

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
    ///
    /// Standalone `cdylib`s (statically linking `std`) and legacy plugins omit
    /// `ABI_FLAG_SAFE_UNLOAD` and therefore always fall back to
    /// [`Self::RetainMapping`] so `dlclose` never triggers UAF on Rust TLS
    /// destructors.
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
    // 1. `type_report_cache` drops first (clearing all `*const AbiTypeReport` keys
    //    into this library before unload, preventing `dlclose`/`dlopen` address reuse).
    // 2. `descriptor` drops before `library` so any `cdylib`-allocated buffers
    //    are freed while the library is still mapped.
    // 3. `library` drops before `staged` so `dlclose` completes before the staged
    //    file is removed under `UnloadOnDrop`.
    type_report_cache: AbiTypeReportCache,
    descriptor: AbiPluginDescriptor,
    library: Option<libloading::Library>,
    // Dropped AFTER `library` so plugin `dlclose` completes before shared runtime
    // handles (`RTLD_LOCAL` libs / Windows `DLL_DIRECTORY_COOKIE`) are released.
    preloaded_runtime: Option<Arc<PreloadedRuntime>>,
    staged: Option<Arc<StagedFileLease>>,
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
        if use_shared_runtime_flags {
            return crate::runtime_store::dlopen_rtld_local(staged_path)
                .map_err(|err| err.to_string());
        }
        // SAFETY: Caller validates exported ABI entry symbols immediately after load.
        unsafe { libloading::Library::new(staged_path) }.map_err(|err| err.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        if use_shared_runtime_flags {
            // LOAD_LIBRARY_SEARCH_USER_DIRS (0x400) | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS (0x1000)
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
/// `AbiOwnedBytes::drop` has finished executing the guest's `drop_fn`.
///
/// Wraps directly into `cordis_core::event::WireBytes::Owned(Arc::new(...))`
/// for zero-copy cross-ABI event payloads.
pub struct HostOwnedAbiBytes {
    // Field drop order is guaranteed by Rust: `bytes` drops FIRST, then
    // `_library_lease` drops SECOND so the guest `.so` stays mapped until
    // `bytes.drop_fn` returns.
    bytes: AbiOwnedBytes,
    _library_lease: Option<Arc<StabbyLoadedLibrary>>,
}

impl HostOwnedAbiBytes {
    /// Borrows the underlying guest-owned bytes without copying.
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
        self.bytes.is_aligned_16()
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
}

impl StabbyExecutor {
    /// Loads and ABI-verifies a `stabby` `cdylib` plugin with the default
    /// [`StabbyUnloadPolicy::RetainMapping`] policy.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, StabbyLoadError> {
        Self::load_with_policy(path, StabbyUnloadPolicy::default())
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin with an explicit
    /// unload policy.
    ///
    /// [`StabbyUnloadPolicy::UnloadOnDrop`] is strictly gated on the plugin
    /// advertising [`ABI_FLAG_SAFE_UNLOAD`] in its descriptor; plugins without
    /// that flag automatically fall back to [`StabbyUnloadPolicy::RetainMapping`].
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

    /// Asynchronous variant of [`Self::load_with_options`] that offloads
    /// staging I/O and `dlopen` onto `tokio::task::spawn_blocking`.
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
    /// already-staged [`Arc<StagedFileLease>`] without performing a redundant
    /// copy (single-stage loading).
    ///
    /// Sharing the [`Arc<StagedFileLease>`] between the caller (e.g.
    /// `HotReloadController`) and `StabbyLoadedLibrary` ensures rollback safety
    /// and coordinates file cleanup with `UnloadOnDrop` vs `RetainMapping`.
    pub fn load_with_staged_lease(
        lease: Arc<StagedFileLease>,
        policy: StabbyUnloadPolicy,
    ) -> Result<Self, StabbyLoadError> {
        let display_path = lease.path().to_path_buf();
        Self::load_from_staged_lease(display_path, lease, policy, None)
    }

    /// Loads and ABI-verifies a `stabby` `cdylib` plugin while holding an
    /// active shared native runtime lease (`Arc<PreloadedRuntime>`).
    ///
    /// - On Linux: opens the plugin with `RTLD_NOW | RTLD_LOCAL` after the
    ///   runtime store has preloaded `libstd` (and optional `cordis-plugin-sdk`)
    ///   with `RTLD_NOW | RTLD_LOCAL`.
    /// - On macOS: creates per-load `@loader_path` symlinks inside the private
    ///   staging directory before opening.
    /// - On Windows: opens with `LOAD_LIBRARY_SEARCH_USER_DIRS | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`
    ///   against the store directory registered via `AddDllDirectory`.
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

    /// Asynchronous variant of [`Self::load`] that offloads staging I/O and
    /// `dlopen` onto `tokio::task::spawn_blocking`.
    pub async fn load_async(path: impl AsRef<Path>) -> Result<Self, StabbyLoadError> {
        Self::load_with_policy_async(path, StabbyUnloadPolicy::default()).await
    }

    /// Asynchronous variant of [`Self::load_with_policy`] that offloads
    /// staging I/O and `dlopen` onto `tokio::task::spawn_blocking`.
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

    /// Asynchronous variant of [`Self::load_with_staged_lease`] that offloads
    /// `dlopen` and ABI canary verification onto `tokio::task::spawn_blocking`.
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
            && let Some(stage_dir) = staged.dir_to_remove()
        {
            rt.stage_macos_symlinks(stage_dir).map_err(|err| {
                StabbyLoadError::LibraryLoad {
                    path: path_buf.clone(),
                    detail: err.to_string(),
                }
            })?;
        }

        // SAFETY: Loading a dynamic library is inherently unsafe; we validate
        // the exported entrypoint via `StabbyLibrary::get_stabbied` before
        // invoking it.
        let library = open_platform_plugin_library(staged.path(), preloaded_runtime.is_some())
            .map_err(|detail| StabbyLoadError::LibraryLoad {
                path: path_buf.clone(),
                detail,
            })?;
        // Before verifying `ABI_FLAG_SAFE_UNLOAD`, conservatively retain on
        // post-`dlopen` validation failure so static initializers / TLS
        // destructors never fault on `dlclose`.
        let mut lib_guard = RetainOnErrorGuard {
            library: Some(library),
            preloaded_runtime,
            staged: Some(staged),
            policy: StabbyUnloadPolicy::RetainMapping,
        };

        let entry_name = String::from_utf8_lossy(ENTRY_SYMBOL).into_owned();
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

        let effective_policy = requested_policy.effective_for_flags(descriptor.flags);
        lib_guard.policy = effective_policy;

        Ok(Self {
            library: Arc::new(StabbyLoadedLibrary {
                type_report_cache: AbiTypeReportCache::new(),
                descriptor,
                library: lib_guard.library.take(),
                preloaded_runtime: lib_guard.preloaded_runtime.take(),
                staged: lib_guard.staged.take(),
                policy: effective_policy,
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

    /// Returns the plugin's capability/lifecycle flags (`AbiPluginDescriptor::flags`).
    pub fn descriptor_flags(&self) -> u32 {
        self.library.descriptor.flags
    }

    /// Returns `true` if the loaded plugin advertises [`ABI_FLAG_SAFE_UNLOAD`].
    pub fn is_safe_unload(&self) -> bool {
        (self.library.descriptor.flags & ABI_FLAG_SAFE_UNLOAD) != 0
    }

    /// Returns the effective unload policy enforced for this loaded library
    /// after applying [`ABI_FLAG_SAFE_UNLOAD`] gating.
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

    /// Wraps a guest-allocated [`AbiOwnedBytes`] inside a [`HostOwnedAbiBytes`]
    /// holding a lease on this loaded library so the `.so`/`.dylib`/`.dll` stays
    /// mapped until `AbiOwnedBytes::drop` completes.
    pub fn wrap_owned_bytes(&self, bytes: AbiOwnedBytes) -> HostOwnedAbiBytes {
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
                publications: Arc::clone(&publications),
                next_pub_id: Arc::new(AtomicU64::new(1)),
                handles: Arc::new(GenerationHandleTable::new()),
                codec_cache: Arc::new(PortableCodecCache::new()),
                next_realm_id: Arc::new(AtomicU64::new(1)),
                realm_id: 0,
                lib_keepalive_registered: Arc::new(Mutex::new(false)),
                _library: Arc::clone(&library),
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
            let drained = std::mem::take(&mut *self.publications.lock());
            for (_, guard) in drained {
                let _ = guard.remove();
            }
            drop(self.library);
            Ok(())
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

    fn insert_realm(&self, realm: cordis_core::ServiceRealm) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.realms.lock().insert(id, realm);
        id
    }

    fn get_realm(&self, id: u64) -> Option<cordis_core::ServiceRealm> {
        self.realms.lock().get(&id).cloned()
    }

    fn remove_realm(&self, id: u64) {
        self.realms.lock().remove(&id);
    }

    fn insert_scope(&self, scope: cordis_core::event::Scope) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.scopes.lock().insert(id, scope);
        id
    }

    fn remove_scope(&self, id: u64) {
        self.scopes.lock().remove(&id);
    }
}

struct StabbyHostBridge {
    context: ForeignContext,
    scope: HostAsyncScope,
    native_abi_table: Arc<NativeAbiTable>,
    publications: Arc<Mutex<HashMap<u64, MultiLanePublicationGuard>>>,
    next_pub_id: Arc<AtomicU64>,
    handles: Arc<GenerationHandleTable>,
    codec_cache: Arc<PortableCodecCache>,
    next_realm_id: Arc<AtomicU64>,
    realm_id: u64,
    lib_keepalive_registered: Arc<Mutex<bool>>,
    // Keep the loaded cdylib alive until after all retained publications drop.
    _library: Arc<StabbyLoadedLibrary>,
}

impl StabbyHostBridge {
    fn derive_child(&self, context: ForeignContext, new_realm: bool) -> Arc<Self> {
        let realm_id = if new_realm {
            self.next_realm_id.fetch_add(1, Ordering::Relaxed)
        } else {
            self.realm_id
        };
        Arc::new(Self {
            context,
            scope: self.scope.clone(),
            native_abi_table: Arc::clone(&self.native_abi_table),
            publications: Arc::clone(&self.publications),
            next_pub_id: Arc::clone(&self.next_pub_id),
            handles: Arc::clone(&self.handles),
            codec_cache: Arc::clone(&self.codec_cache),
            next_realm_id: Arc::clone(&self.next_realm_id),
            realm_id,
            lib_keepalive_registered: Arc::clone(&self.lib_keepalive_registered),
            _library: Arc::clone(&self._library),
        })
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

#[inline]
fn abi_codec_to_bit(codec: u8) -> Option<u8> {
    let bit = c_abi_v1::codec_to_bit(codec);
    if bit == 0 { None } else { Some(bit) }
}

#[inline]
fn wire_bit_to_abi_codec(bit: u8) -> u8 {
    if bit & c_abi_v1::CODEC_BIT_RKYV != 0 {
        c_abi_v1::CODEC_RKYV
    } else if bit & c_abi_v1::CODEC_BIT_POSTCARD != 0 {
        c_abi_v1::CODEC_POSTCARD
    } else if bit & c_abi_v1::CODEC_BIT_CBOR != 0 {
        c_abi_v1::CODEC_CBOR
    } else {
        c_abi_v1::CODEC_JSON
    }
}

#[derive(Debug, Error)]
#[error("{0}")]
struct WireEventCallbackError(String);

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

// ---------------------------------------------------------------------------
// 64-shard generational slab for `around` continuation tokens (`E2`)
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
    // Always non-zero (`1..=AROUND_GEN_MASK`), so every packed token is non-zero.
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
/// `(shard, slot_idx, generation)` into a non-zero `usize` token
/// (`6 | 26 | 32` on 64-bit; `4 | 12 | 16` on 32-bit).
///
/// Eliminates global mutex contention on `around` middleware continuations
/// while remaining UAF- and double-take-proof against buggy guests stashing
/// `next_ctx`.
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

static AROUND_NEXT_SLAB: LazyLock<ShardedGenerationalSlab<AroundNextEntry>> =
    LazyLock::new(ShardedGenerationalSlab::new);

// ---------------------------------------------------------------------------
// Direct per-`EventName` wire-bucket event registration & dispatch (`E2`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn register_wire_event_on_foreign(
    ctx: &ForeignContext,
    event_name: &str,
    role: u8,
    flags: u8,
    codec_mask: u8,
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
    if codec_mask == 0 {
        return Err("event listener codec_mask must be non-zero".to_owned());
    }
    let is_global = (flags & cordis_plugin_abi::core_bridge::LISTENER_FLAG_GLOBAL) != 0;
    let is_prepend = (flags & cordis_plugin_abi::core_bridge::LISTENER_FLAG_PREPEND) != 0;
    let is_once = (flags & cordis_plugin_abi::core_bridge::LISTENER_FLAG_ONCE) != 0;
    let mut opts = ListenerOptions::default();
    if is_global {
        opts = opts.global();
    }
    if is_prepend {
        opts = opts.prepend();
    }
    if is_once {
        opts = opts.once();
    }

    match role {
        ROLE_OBSERVER => {
            let listener = observer(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    let codec = wire_bit_to_abi_codec(payload.codec);
                    let bytes = payload.bytes.as_slice();
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        (cb_state.callback)(
                            cb_state.state,
                            codec,
                            ffi_bytes_ptr(bytes),
                            bytes.len(),
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    })
                    .map_err(|e| WireEventCallbackError(e.to_string()))?;
                    match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                        Ok(AbiBytesResult::Ok { .. } | AbiBytesResult::Miss) => Ok(()),
                        Ok(AbiBytesResult::Err { message, .. }) => {
                            Err(WireEventCallbackError(message.as_str().to_owned()))
                        }
                        Ok(AbiBytesResult::Panicked { diagnostic }) => {
                            Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
                        }
                        Err(e) => Err(WireEventCallbackError(e.to_string())),
                    }
                }
            });
            ctx.on_wire_with(event_name, codec_mask, listener, opts)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        ROLE_RESPONDER => {
            let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    let codec = wire_bit_to_abi_codec(payload.codec);
                    let bytes = payload.bytes.as_slice();
                    let origin_tag = payload.origin_tag;
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        (cb_state.callback)(
                            cb_state.state,
                            codec,
                            ffi_bytes_ptr(bytes),
                            bytes.len(),
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    })
                    .map_err(|e| WireEventCallbackError(e.to_string()))?;
                    match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                        Ok(AbiBytesResult::Ok {
                            codec: resp_codec,
                            payload: resp_bytes,
                        }) => {
                            let resp_bit = abi_codec_to_bit(resp_codec).unwrap_or(payload.codec);
                            let owned = HostOwnedAbiBytes {
                                bytes: resp_bytes,
                                _library_lease: cb_state._library.clone(),
                            };
                            Ok(Some(OpaqueWirePayload {
                                codec: resp_bit,
                                bytes: WireBytes::Owned(Arc::new(owned)),
                                origin_tag,
                            }))
                        }
                        Ok(AbiBytesResult::Miss) => Ok(None),
                        Ok(AbiBytesResult::Err { message, .. }) => {
                            Err(WireEventCallbackError(message.as_str().to_owned()))
                        }
                        Ok(AbiBytesResult::Panicked { diagnostic }) => {
                            Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
                        }
                        Err(e) => Err(WireEventCallbackError(e.to_string())),
                    }
                }
            });
            ctx.on_wire_with(event_name, codec_mask, listener, opts)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        ROLE_MAPPER => {
            let listener = mapper(move |_ctx, payload: OpaqueWirePayload| {
                let cb_state = Arc::clone(&cb_state);
                async move {
                    let codec = wire_bit_to_abi_codec(payload.codec);
                    let bytes = payload.bytes.as_slice();
                    let origin_tag = payload.origin_tag;
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        (cb_state.callback)(
                            cb_state.state,
                            codec,
                            ffi_bytes_ptr(bytes),
                            bytes.len(),
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    })
                    .map_err(|e| WireEventCallbackError(e.to_string()))?;
                    match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                        Ok(AbiBytesResult::Ok {
                            codec: resp_codec,
                            payload: resp_bytes,
                        }) => {
                            let resp_bit = abi_codec_to_bit(resp_codec).unwrap_or(payload.codec);
                            let owned = HostOwnedAbiBytes {
                                bytes: resp_bytes,
                                _library_lease: cb_state._library.clone(),
                            };
                            Ok(OpaqueWirePayload {
                                codec: resp_bit,
                                bytes: WireBytes::Owned(Arc::new(owned)),
                                origin_tag,
                            })
                        }
                        Ok(AbiBytesResult::Miss) => Ok(payload),
                        Ok(AbiBytesResult::Err { message, .. }) => {
                            Err(WireEventCallbackError(message.as_str().to_owned()))
                        }
                        Ok(AbiBytesResult::Panicked { diagnostic }) => {
                            Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
                        }
                        Err(e) => Err(WireEventCallbackError(e.to_string())),
                    }
                }
            });
            ctx.on_wire_with(event_name, codec_mask, listener, opts)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        ROLE_AROUND => {
            let listener = around(
                move |_ctx, payload: OpaqueWirePayload, next: CoreNext<WireEvent>| {
                    let cb_state = Arc::clone(&cb_state);
                    async move {
                        struct NextTokenGuard(usize);
                        impl Drop for NextTokenGuard {
                            fn drop(&mut self) {
                                if let Some(entry) = AROUND_NEXT_SLAB.take(self.0) {
                                    drop(entry);
                                }
                            }
                        }

                        extern "C" fn drop_next(next_ctx: *mut c_void) {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let token = next_ctx as usize;
                                if let Some(entry) = AROUND_NEXT_SLAB.take(token) {
                                    drop(entry);
                                }
                            }));
                        }

                        extern "C" fn invoke_next(
                            next_ctx: *mut c_void,
                            codec: u8,
                            payload_ptr: *const u8,
                            payload_len: usize,
                        ) -> DynFuture<'static, AbiBytesResult> {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let token = next_ctx as usize;
                                let Some(mut entry) = AROUND_NEXT_SLAB.take(token) else {
                                    return into_bytes_future(async {
                                        AbiBytesResult::Err {
                                            code: StabbyString::from(
                                                "cordis/around-next-consumed".to_owned(),
                                            ),
                                            message: StabbyString::from(
                                                "around continuation handle was already consumed or expired"
                                                    .to_owned(),
                                            ),
                                        }
                                    });
                                };
                                let bytes = match unsafe { slice_from_ffi(payload_ptr, payload_len) }
                                {
                                    Ok(b) => b.to_vec(),
                                    Err(()) => {
                                        return into_bytes_future(async {
                                            AbiBytesResult::Err {
                                                code: StabbyString::from(
                                                    "cordis/invalid-slice".to_owned(),
                                                ),
                                                message: StabbyString::from(
                                                    "invalid payload slice in around next_fn"
                                                        .to_owned(),
                                                ),
                                            }
                                        });
                                    }
                                };
                                let Some(codec_bit) = abi_codec_to_bit(codec) else {
                                    return into_bytes_future(async move {
                                        AbiBytesResult::Err {
                                            code: StabbyString::from(
                                                c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED.to_owned(),
                                            ),
                                            message: StabbyString::from(format!(
                                                "unsupported event codec `{codec}` in around next_fn"
                                            )),
                                        }
                                    });
                                };
                                let Some(next_fn) = entry.next.take() else {
                                    return into_bytes_future(async {
                                        AbiBytesResult::Err {
                                            code: StabbyString::from(
                                                "cordis/around-next-consumed".to_owned(),
                                            ),
                                            message: StabbyString::from(
                                                "around continuation already consumed".to_owned(),
                                            ),
                                        }
                                    });
                                };
                                let next_payload = OpaqueWirePayload {
                                    codec: codec_bit,
                                    bytes: WireBytes::Shared(Arc::from(bytes)),
                                    origin_tag: entry.origin_tag,
                                };
                                into_bytes_future(async move {
                                    match next_fn.call(next_payload).await {
                                        Ok(out) => AbiBytesResult::Ok {
                                            codec: wire_bit_to_abi_codec(out.codec),
                                            payload: AbiOwnedBytes::from_slice(
                                                out.bytes.as_slice(),
                                            ),
                                        },
                                        Err(e) => AbiBytesResult::Err {
                                            code: StabbyString::from(
                                                "cordis/around-next-failed".to_owned(),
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
                                            "panic in around invoke_next".to_owned(),
                                        ),
                                    }
                                })
                            })
                        }

                        let codec = wire_bit_to_abi_codec(payload.codec);
                        let bytes = payload.bytes.as_slice();
                        let origin_tag = payload.origin_tag;
                        let Some(token) = AROUND_NEXT_SLAB.insert(AroundNextEntry {
                            next: Some(next),
                            origin_tag,
                        }) else {
                            return Err(WireEventCallbackError(
                                "around continuation slab exhausted".to_owned(),
                            ));
                        };
                        let _token_guard = NextTokenGuard(token);

                        let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                            (cb_state.callback)(
                                cb_state.state,
                                codec,
                                ffi_bytes_ptr(bytes),
                                bytes.len(),
                                token as *mut c_void,
                                Some(invoke_next),
                                Some(drop_next),
                            )
                        })
                        .map_err(|e| WireEventCallbackError(e.to_string()))?;

                        match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                            Ok(AbiBytesResult::Ok {
                                codec: resp_codec,
                                payload: resp_bytes,
                            }) => {
                                let resp_bit =
                                    abi_codec_to_bit(resp_codec).unwrap_or(payload.codec);
                                let owned = HostOwnedAbiBytes {
                                    bytes: resp_bytes,
                                    _library_lease: cb_state._library.clone(),
                                };
                                Ok(OpaqueWirePayload {
                                    codec: resp_bit,
                                    bytes: WireBytes::Owned(Arc::new(owned)),
                                    origin_tag,
                                })
                            }
                            Ok(AbiBytesResult::Miss) => {
                                if let Some(mut entry) = AROUND_NEXT_SLAB.take(token)
                                    && let Some(next_fn) = entry.next.take()
                                {
                                    return next_fn
                                        .call(payload)
                                        .await
                                        .map_err(|e| WireEventCallbackError(e.to_string()));
                                }
                                Ok(payload)
                            }
                            Ok(AbiBytesResult::Err { message, .. }) => {
                                Err(WireEventCallbackError(message.as_str().to_owned()))
                            }
                            Ok(AbiBytesResult::Panicked { diagnostic }) => {
                                Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
                            }
                            Err(e) => Err(WireEventCallbackError(e.to_string())),
                        }
                    }
                },
            );
            ctx.on_wire_with(event_name, codec_mask, listener, opts)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        _ => Err(format!("unsupported event role `{role}`")),
    }
}

fn map_wire_dispatch_err_status(err: DispatchError) -> AbiStatus {
    match err {
        DispatchError::WireCodecUnsupported { .. } => {
            AbiStatus::err(c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED, err.to_string())
        }
        other => AbiStatus::err("cordis/event-emit", other.to_string()),
    }
}

fn map_wire_dispatch_err_bytes(default_code: &str, err: DispatchError) -> AbiBytesResult {
    match err {
        DispatchError::WireCodecUnsupported { .. } => AbiBytesResult::Err {
            code: StabbyString::from(c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED.to_owned()),
            message: StabbyString::from(err.to_string()),
        },
        other => AbiBytesResult::Err {
            code: StabbyString::from(default_code.to_owned()),
            message: StabbyString::from(other.to_string()),
        },
    }
}

fn emit_wire_event_on_core(
    ctx: cordis_core::Context,
    event_name: String,
    scoped: bool,
    codec: u8,
    payload: Vec<u8>,
) -> DynFuture<'static, AbiStatus> {
    into_status_future(async move {
        let Some(codec_bit) = abi_codec_to_bit(codec) else {
            return AbiStatus::err(
                c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                format!("unsupported wire codec `{codec}`"),
            );
        };
        let routing = if scoped {
            Routing::Scoped(ctx.scope())
        } else {
            Routing::Unscoped
        };
        let wire_payload = OpaqueWirePayload {
            codec: codec_bit,
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag: None,
        };
        match ctx.emit_wire(event_name, routing, wire_payload).await {
            Ok(()) => AbiStatus::Ok,
            Err(e) => map_wire_dispatch_err_status(e),
        }
    })
}

fn query_wire_event_on_core(
    ctx: cordis_core::Context,
    event_name: String,
    scoped: bool,
    codec: u8,
    payload: Vec<u8>,
) -> DynFuture<'static, AbiBytesResult> {
    into_bytes_future(async move {
        let Some(codec_bit) = abi_codec_to_bit(codec) else {
            return AbiBytesResult::Err {
                code: StabbyString::from(c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED.to_owned()),
                message: StabbyString::from(format!("unsupported wire codec `{codec}`")),
            };
        };
        let routing = if scoped {
            Routing::Scoped(ctx.scope())
        } else {
            Routing::Unscoped
        };
        let wire_payload = OpaqueWirePayload {
            codec: codec_bit,
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag: None,
        };
        match ctx.query_wire(event_name, routing, wire_payload).await {
            Ok(QueryOutcome::Answer(out)) => AbiBytesResult::Ok {
                codec: wire_bit_to_abi_codec(out.codec),
                payload: AbiOwnedBytes::from_slice(out.bytes.as_slice()),
            },
            Ok(QueryOutcome::Miss) => AbiBytesResult::Miss,
            Err(e) => map_wire_dispatch_err_bytes("cordis/event-query", e),
        }
    })
}

fn waterfall_wire_event_on_core(
    ctx: cordis_core::Context,
    event_name: String,
    scoped: bool,
    codec: u8,
    payload: Vec<u8>,
) -> DynFuture<'static, AbiBytesResult> {
    into_bytes_future(async move {
        let Some(codec_bit) = abi_codec_to_bit(codec) else {
            return AbiBytesResult::Err {
                code: StabbyString::from(c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED.to_owned()),
                message: StabbyString::from(format!("unsupported wire codec `{codec}`")),
            };
        };
        let routing = if scoped {
            Routing::Scoped(ctx.scope())
        } else {
            Routing::Unscoped
        };
        let wire_payload = OpaqueWirePayload {
            codec: codec_bit,
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag: None,
        };
        match ctx
            .waterfall_wire(event_name, routing, wire_payload, |p| async move {
                Ok::<OpaqueWirePayload, std::convert::Infallible>(p)
            })
            .await
        {
            Ok(out) => AbiBytesResult::Ok {
                codec: wire_bit_to_abi_codec(out.codec),
                payload: AbiOwnedBytes::from_slice(out.bytes.as_slice()),
            },
            Err(e) => map_wire_dispatch_err_bytes("cordis/event-waterfall", e),
        }
    })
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
    codec_cache: Arc<PortableCodecCache>,
}

impl RuntimeNativeBridge {
    fn new(native_abi_table: Arc<NativeAbiTable>) -> Self {
        Self {
            native_abi_table,
            codec_cache: Arc::new(PortableCodecCache::new()),
        }
    }
}

fn build_portable_endpoint_for_ffi(
    codec_mask: u8,
    state: *mut c_void,
    dispatch: PortableDispatchFn,
    drop_fn: extern "C" fn(*mut c_void),
    library: Option<Arc<StabbyLoadedLibrary>>,
) -> Arc<dyn cordis_core::service::PortableServiceEndpoint> {
    let codecs = CodecSet::from_mask(codec_mask);
    let portable_state = Arc::new(PortableState {
        state,
        dispatch,
        drop_fn,
        _library: library,
    });
    make_codec_portable_endpoint(codecs, move |req: CodecRequest| {
        let portable_state = Arc::clone(&portable_state);
        Box::pin(async move {
            let codec_byte = req.codec.to_abi_byte();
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
                    let Some(resp_codec) = CodecId::from_abi_byte(codec) else {
                        return Err(PortableServiceFailure {
                            code: "cordis/codec-unsupported".to_owned(),
                            message: format!(
                                "portable service returned unsupported codec id `{codec}`"
                            ),
                            receipt: None,
                        });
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
                Ok(AbiBytesResult::Panicked { diagnostic }) => Err(PortableServiceFailure {
                    code: "cordis/stabby-panic".to_owned(),
                    message: diagnostic.as_str().to_owned(),
                    receipt: None,
                }),
                Err(err) => Err(PortableServiceFailure {
                    code: "cordis/stabby-panic".to_owned(),
                    message: err.to_string(),
                    receipt: None,
                }),
            }
        })
    })
}

impl NativeBridgeOps for RuntimeNativeBridge {
    fn provide_service_multi_lane(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        native_type_id: TypeId,
        native_value: Arc<dyn Any + Send + Sync>,
        abi_report: &AbiTypeReport,
        endpoint_ptr: *mut c_void,
        drop_fn: extern "C" fn(*mut c_void),
        portable: Option<(
            u8,
            *mut c_void,
            PortableDispatchFn,
            extern "C" fn(*mut c_void),
        )>,
    ) -> Result<Box<dyn FnOnce() -> Result<(), String> + Send + Sync>, String> {
        let mut native_guard = DropGuestOnErr::new(endpoint_ptr, drop_fn);
        let mut portable_guard = portable.map(|(mask, state, dispatch, p_drop)| {
            (mask, dispatch, p_drop, DropGuestOnErr::new(state, p_drop))
        });

        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        let fingerprint = STATIC_TYPE_REPORT_CACHE
            .get_or_compute(abi_report)
            .map_err(|e| e.to_string())?;
        let contract = NativeAbiContract::from_fingerprint("stabby", "1", name, &fingerprint);

        let endpoint = Arc::new(RawNativeEndpoint {
            ptr: native_guard.disarm(),
            drop_fn,
            _library: None,
        });
        let staged_native = self
            .native_abi_table
            .stage_entry(&fctx, &contract, endpoint)
            .map_err(|e| e.to_string())?;
        let (local_contract, local_value) = staged_native.lane_parts();

        let mut payload = MultiLanePayload::new()
            .with_native_erased(native_type_id, native_value)
            .with_executor_local(local_contract, local_value);

        if let Some((codec_mask, dispatch, p_drop, mut p_guard)) = portable_guard.take() {
            if codec_mask == 0 || (codec_mask & !0x0F) != 0 {
                return Err(format!("invalid portable codec mask `{codec_mask:#04x}`"));
            }
            let _ = fctx.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
            let p_contract =
                PortableContract::new("cordis.portable", "codec-v1", name, "1.0.0", [0u8; 32])
                    .map_err(|e| e.to_string())?;
            let p_endpoint = build_portable_endpoint_for_ffi(
                codec_mask,
                p_guard.disarm(),
                dispatch,
                p_drop,
                None,
            );
            payload = payload.with_portable(p_contract, codec_mask, p_endpoint);
        }

        let publication = fctx
            .provide_multi_lane(ServiceName::from(name.to_owned()), payload)
            .map_err(|e| e.to_string())?;
        let committed_native = staged_native.commit();
        let guard = MultiLanePublicationGuard::new(publication, Some(committed_native));
        Ok(Box::new(move || guard.remove()))
    }

    fn provide_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
        endpoint_ptr: *mut c_void,
        drop_fn: extern "C" fn(*mut c_void),
        library_keepalive: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(), String> {
        let mut native_guard = DropGuestOnErr::new(endpoint_ptr, drop_fn);
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        let fingerprint = STATIC_TYPE_REPORT_CACHE
            .get_or_compute(abi_report)
            .map_err(|e| e.to_string())?;
        let contract = NativeAbiContract::from_fingerprint("stabby", "1", name, &fingerprint);
        let endpoint = Arc::new(RawNativeEndpoint {
            ptr: native_guard.disarm(),
            drop_fn,
            _library: library_keepalive,
        });
        let staged = self
            .native_abi_table
            .stage_entry(&fctx, &contract, endpoint)
            .map_err(|e| e.to_string())?;
        let (local_contract, local_value) = staged.lane_parts();
        let payload = MultiLanePayload::new().with_executor_local(local_contract, local_value);
        let _publication = fctx
            .provide_multi_lane(ServiceName::from(name.to_owned()), payload)
            .map_err(|e| e.to_string())?;
        let _committed = staged.commit();
        Ok(())
    }

    fn provide_portable(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        codec_mask: u8,
        state: *mut c_void,
        dispatch: PortableDispatchFn,
        drop_fn: extern "C" fn(*mut c_void),
    ) -> Result<(), String> {
        let mut state_guard = DropGuestOnErr::new(state, drop_fn);
        if codec_mask == 0 || (codec_mask & !0x0F) != 0 {
            return Err(format!("invalid portable codec mask `{codec_mask:#04x}`"));
        }
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        let _ = fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        let contract =
            PortableContract::new("cordis.portable", "codec-v1", name, "1.0.0", [0u8; 32])
                .map_err(|e| e.to_string())?;
        let endpoint =
            build_portable_endpoint_for_ffi(codec_mask, state_guard.disarm(), dispatch, drop_fn, None);
        let payload = MultiLanePayload::new().with_portable(contract, codec_mask, endpoint);
        let _publication = fctx
            .provide_multi_lane(ServiceName::from(name.to_owned()), payload)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn lookup_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, String> {
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        let fingerprint = STATIC_TYPE_REPORT_CACHE
            .get_or_compute(abi_report)
            .map_err(|e| e.to_string())?;
        let contract = NativeAbiContract::from_fingerprint("stabby", "1", name, &fingerprint);
        let svc_ref = self
            .native_abi_table
            .try_get::<RawNativeEndpoint>(&fctx, &ServiceName::from(name.to_owned()), &contract)
            .map_err(|e| e.to_string())?;
        make_native_lease(svc_ref)
    }

    fn portable_service_codec_mask(&self, ctx: &cordis_core::Context, name: &str) -> u8 {
        let Ok(fctx) = ForeignContext::try_new(ctx.clone()) else {
            return 0;
        };
        let _ = fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        let Ok(contract) =
            PortableContract::new("cordis.portable", "codec-v1", name, "1.0.0", [0u8; 32])
        else {
            return 0;
        };
        fctx.try_portable(&ServiceName::from(name.to_owned()), &contract)
            .map(|r| r.codec_mask())
            .unwrap_or(0)
    }

    fn call_portable(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        codec_mask: u8,
        method: &str,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiBytesResult> {
        let ctx = ctx.clone();
        let name = name.to_owned();
        let method = method.to_owned();
        let cache = Arc::clone(&self.codec_cache);
        into_bytes_future(async move {
            if codec_mask & !0x0F != 0 || codec_mask.count_ones() != 1 {
                return AbiBytesResult::Err {
                    code: StabbyString::from("cordis/invalid-codec".to_owned()),
                    message: StabbyString::from(
                        "codec_mask must select exactly one known codec bit".to_owned(),
                    ),
                };
            }
            let Ok(fctx) = ForeignContext::try_new(ctx) else {
                return AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                };
            };
            let _ = fctx.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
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
            let codecs = CodecSet::from_mask(codec_mask);
            match cache
                .call_with_invalidation(
                    0,
                    &fctx,
                    &ServiceName::from(name),
                    &contract,
                    &codecs,
                    &method,
                    payload,
                )
                .await
            {
                Ok((negotiated, resp_bytes)) => AbiBytesResult::Ok {
                    codec: negotiated.to_abi_byte(),
                    payload: AbiOwnedBytes::from_vec(resp_bytes),
                },
                Err(err) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/service-call".to_owned()),
                    message: StabbyString::from(err.to_string()),
                },
            }
        })
    }

    fn register_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        role: u8,
        flags: u8,
        codec_mask: u8,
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
            codec_mask,
            owned_state,
            callback,
            drop_fn,
            None,
        )
    }

    fn event_codec_mask(&self, ctx: &cordis_core::Context, event_name: &str) -> u8 {
        ctx.event_wire_codec_mask(event_name)
    }

    fn emit_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: u8,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiStatus> {
        emit_wire_event_on_core(ctx.clone(), event_name.to_owned(), scoped, codec, payload)
    }

    fn query_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: u8,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiBytesResult> {
        query_wire_event_on_core(ctx.clone(), event_name.to_owned(), scoped, codec, payload)
    }

    fn waterfall_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: u8,
        payload: Vec<u8>,
    ) -> DynFuture<'static, AbiBytesResult> {
        waterfall_wire_event_on_core(ctx.clone(), event_name.to_owned(), scoped, codec, payload)
    }

    fn provide_dynamic_portable(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        contract_id: &str,
        codec_mask: u8,
        state: *mut c_void,
        dispatch: PortableDispatchFn,
        drop_fn: extern "C" fn(*mut c_void),
    ) -> Result<Box<dyn FnOnce() -> Result<(), String> + Send + Sync>, String> {
        struct OwnedDynPortableState {
            ptr: *mut c_void,
            drop_fn: extern "C" fn(*mut c_void),
        }
        unsafe impl Send for OwnedDynPortableState {}
        unsafe impl Sync for OwnedDynPortableState {}
        impl Drop for OwnedDynPortableState {
            fn drop(&mut self) {
                let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_fn)(self.ptr));
            }
        }
        let owned_state = Arc::new(OwnedDynPortableState { ptr: state, drop_fn });
        if codec_mask == 0 || (codec_mask & !0x0F) != 0 {
            return Err(format!(
                "invalid portable service codec_mask 0x{codec_mask:02x}: must be non-zero with only known codec bits (0x01..=0x08)"
            ));
        }
        let codecs = CodecSet::from_mask(codec_mask);
        let validated_mask = codecs.to_mask();
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        let _ = fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            contract_id,
            "1.0.0",
            [0u8; 32],
        )
        .map_err(|e| e.to_string())?;
        let endpoint = make_codec_portable_endpoint(codecs, move |req: CodecRequest| {
            let owned_state = Arc::clone(&owned_state);
            Box::pin(async move {
                let codec_tag = wire_bit_to_abi_codec(req.codec.to_bit());
                let method_bytes = req.method.as_bytes();
                let dyn_fut = catch_boundary_panic(BoundaryPhase::ServiceCall, || {
                    dispatch(
                        owned_state.ptr,
                        codec_tag,
                        method_bytes.as_ptr(),
                        method_bytes.len(),
                        req.payload.as_ptr(),
                        req.payload.len(),
                    )
                })
                .map_err(|err| PortableServiceFailure {
                    code: "cordis/portable-panic".into(),
                    message: err.to_string(),
                    receipt: None,
                })?;
                match PanicSafeFuture::new(BoundaryPhase::ServiceCall, dyn_fut).await {
                    Ok(AbiBytesResult::Ok { codec, payload }) => {
                        let Some(resp_codec) = CodecId::from_abi_byte(codec) else {
                            return Err(PortableServiceFailure {
                                code: "cordis/codec-unsupported".into(),
                                message: format!(
                                    "dynamic portable service returned unsupported codec id `{codec}`"
                                ),
                                receipt: None,
                            });
                        };
                        Ok(CodecResponse {
                            codec: resp_codec,
                            payload: payload.as_slice().to_vec(),
                        })
                    }
                    Ok(AbiBytesResult::Miss) => Err(PortableServiceFailure {
                        code: "cordis/portable-miss".into(),
                        message: "dynamic portable service returned miss".into(),
                        receipt: None,
                    }),
                    Ok(AbiBytesResult::Err { code, message }) => Err(PortableServiceFailure {
                        code: code.as_str().to_owned(),
                        message: message.as_str().to_owned(),
                        receipt: None,
                    }),
                    Ok(AbiBytesResult::Panicked { diagnostic }) => Err(PortableServiceFailure {
                        code: "cordis/portable-panic".into(),
                        message: diagnostic.as_str().to_owned(),
                        receipt: None,
                    }),
                    Err(err) => Err(PortableServiceFailure {
                        code: "cordis/portable-panic".into(),
                        message: err.to_string(),
                        receipt: None,
                    }),
                }
            })
        });
        let payload = MultiLanePayload::new().with_portable(contract, validated_mask, endpoint);
        let pub_guard = fctx
            .provide_multi_lane(ServiceName::new(name.to_owned()), payload)
            .map_err(|e| e.to_string())?;
        Ok(Box::new(move || {
            pub_guard.remove().map_err(|e| e.to_string())
        }))
    }

    fn anchor_native_stream(
        &self,
        ctx: &cordis_core::Context,
        initial_credit: u32,
        on_close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Box<dyn std::any::Any + Send + Sync>, String> {
        let anchor = CoreStreamAnchor::open_on_core_context(ctx, initial_credit as usize, on_close)
            .map_err(|e| e.to_string())?;
        Ok(Box::new(anchor))
    }

    fn register_native_stream_rx(
        &self,
        ctx: &cordis_core::Context,
        rx: Arc<dyn WireStreamRxOps>,
        preferred_codec: u8,
    ) -> Result<u64, String> {
        host_stream_registry()
            .register_native_rx(ctx, rx, preferred_codec, CordisStreamLimits::default())
            .map_err(|e| e.to_string())
    }

    fn stream_recv(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
    ) -> DynFuture<'static, AbiBytesResult> {
        let fctx = match ForeignContext::try_new(ctx.clone()) {
            Ok(f) => f,
            Err(_) => {
                return into_bytes_future(async {
                    AbiBytesResult::Err {
                        code: StabbyString::from("cordis/stale-generation".to_owned()),
                        message: StabbyString::from("plugin generation is closed".to_owned()),
                    }
                });
            }
        };
        into_bytes_future(async move {
            if fctx.validate().is_err() {
                return AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                };
            }
            match host_stream_registry().recv(rx_handle).await {
                Ok(Some((codec, payload))) => AbiBytesResult::Ok { codec, payload },
                Ok(None) => AbiBytesResult::Miss,
                Err(e) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stream-recv-failed".to_owned()),
                    message: StabbyString::from(e.to_string()),
                },
            }
        })
    }

    fn stream_grant(
        &self,
        ctx: &cordis_core::Context,
        rx_handle: u64,
        credit: u32,
    ) -> Result<(), String> {
        let fctx = ForeignContext::try_new(ctx.clone()).map_err(|e| e.to_string())?;
        fctx.validate().map_err(|e| e.to_string())?;
        host_stream_registry()
            .grant(rx_handle, credit)
            .map_err(|e| e.to_string())
    }

    fn stream_close(&self, _ctx: &cordis_core::Context, handle: u64) -> Result<(), String> {
        host_stream_registry()
            .close(handle)
            .map_err(|e| e.to_string())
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
    _library: Option<Arc<StabbyLoadedLibrary>>,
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

unsafe fn bridge_ref<'a>(host_data: *mut c_void) -> Option<&'a StabbyHostBridge> {
    let ptr = host_data as *const StabbyHostBridge;
    if ptr.is_null() || !ptr.is_aligned() {
        return None;
    }
    // SAFETY: `host_data` was created by `Arc::into_raw` on `StabbyHostBridge`
    // and remains valid while the `AbiHostContext` is alive.
    Some(unsafe { &*ptr })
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

// ---------------------------------------------------------------------------
// `AbiHostVtable` entrypoints
// ---------------------------------------------------------------------------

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
    _library: Arc<StabbyLoadedLibrary>,
}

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

extern "C" fn host_provide_service(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
    native_type_report: *const AbiTypeReport,
    native_state: *mut c_void,
    native_drop_fn: Option<extern "C" fn(*mut c_void)>,
    portable_codec_mask: u8,
    portable_state: *mut c_void,
    portable_dispatch: Option<PortableDispatchFn>,
    portable_drop_fn: Option<extern "C" fn(*mut c_void)>,
) -> AbiPubResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Uniform ownership-on-error: unconditionally take ownership of guest pointers
        // so they are dropped on any early error return.
        let mut native_guard = native_drop_fn.map(|df| DropGuestOnErr::new(native_state, df));
        let mut portable_guard = portable_drop_fn.map(|df| DropGuestOnErr::new(portable_state, df));

        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiPubResult::err("cordis/invalid-host", "null host context");
        };
        if bridge.context.validate().is_err() {
            return AbiPubResult::err("cordis/stale-generation", "plugin generation is closed");
        }
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return AbiPubResult::err("cordis/invalid-argument", "invalid service name slice");
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return AbiPubResult::err("cordis/invalid-utf8", "invalid service name UTF-8");
        };

        let has_native = !native_state.is_null() && native_drop_fn.is_some();
        let has_portable = portable_dispatch.is_some();
        if !has_native && !has_portable {
            return AbiPubResult::err(
                "cordis/invalid-argument",
                "provide_service requires at least a native or portable lane",
            );
        }

        if bridge.ensure_library_keepalive().is_err() {
            return AbiPubResult::err("cordis/stale-generation", "plugin generation is closed");
        }

        let mut payload = MultiLanePayload::new();
        let mut staged_native = None;

        if has_native {
            if native_type_report.is_null() || !native_type_report.is_aligned() {
                return AbiPubResult::err(
                    "cordis/invalid-argument",
                    "native_type_report must be non-null and aligned when native_state is set",
                );
            }
            let report = unsafe { &*native_type_report };
            let Ok(fingerprint) = bridge._library.type_report_cache.get_or_compute(report) else {
                return AbiPubResult::err(
                    "cordis/invalid-argument",
                    "invalid or cyclic AbiTypeReport",
                );
            };
            let contract = NativeAbiContract::from_fingerprint("stabby", "1", name, &fingerprint);
            let ptr = native_guard
                .as_mut()
                .expect("native_drop_fn checked")
                .disarm();
            let drop_fn = native_drop_fn.expect("native_drop_fn checked");
            let endpoint = Arc::new(RawNativeEndpoint {
                ptr,
                drop_fn,
                _library: Some(Arc::clone(&bridge._library) as Arc<dyn Any + Send + Sync>),
            });
            let staged = match bridge
                .native_abi_table
                .stage_entry(&bridge.context, &contract, endpoint)
            {
                Ok(s) => s,
                Err(e) => return AbiPubResult::err("cordis/service-provide", e.to_string()),
            };
            let (local_contract, local_value) = staged.lane_parts();
            payload = payload.with_executor_local(local_contract, local_value);
            staged_native = Some(staged);
        }

        if let Some(dispatch) = portable_dispatch {
            if portable_codec_mask == 0 || (portable_codec_mask & !0x0F) != 0 {
                return AbiPubResult::err(
                    "cordis/invalid-argument",
                    format!("invalid portable codec mask `{portable_codec_mask:#04x}`"),
                );
            }
            let Some(p_drop) = portable_drop_fn else {
                return AbiPubResult::err(
                    "cordis/invalid-argument",
                    "portable_drop_fn is required when portable_dispatch is set",
                );
            };
            let Ok(p_contract) =
                PortableContract::new("cordis.portable", "codec-v1", name, "1.0.0", [0u8; 32])
            else {
                return AbiPubResult::err("cordis/invalid-contract", "invalid portable contract");
            };
            let p_ptr = portable_guard
                .as_mut()
                .expect("portable_drop_fn checked")
                .disarm();
            let p_endpoint = build_portable_endpoint_for_ffi(
                portable_codec_mask,
                p_ptr,
                dispatch,
                p_drop,
                Some(Arc::clone(&bridge._library)),
            );
            payload = payload.with_portable(p_contract, portable_codec_mask, p_endpoint);
        }

        match bridge
            .context
            .provide_multi_lane(ServiceName::from(name.to_owned()), payload)
        {
            Ok(publication) => {
                let committed = staged_native.map(|s| s.commit());
                let pub_id = bridge.next_pub_id.fetch_add(1, Ordering::Relaxed);
                bridge
                    .publications
                    .lock()
                    .insert(pub_id, MultiLanePublicationGuard::new(publication, committed));
                AbiPubResult::ok(pub_id)
            }
            Err(err) => AbiPubResult::err("cordis/service-provide", err.to_string()),
        }
    }))
    .unwrap_or_else(|_| AbiPubResult {
        pub_id: 0,
        status: AbiStatus::panicked("panic in host_provide_service"),
    })
}

extern "C" fn host_unpublish_service(host_data: *mut c_void, pub_id: u64) -> AbiStatus {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiStatus::err("cordis/invalid-host", "null host context");
        };
        let Some(guard) = bridge.publications.lock().remove(&pub_id) else {
            // Idempotent unpublish: already removed or never existed.
            return AbiStatus::Ok;
        };
        match guard.remove() {
            Ok(()) => AbiStatus::Ok,
            Err(err) => AbiStatus::err("cordis/service-unpublish", err),
        }
    }))
    .unwrap_or_else(|_| AbiStatus::panicked("panic in host_unpublish_service"))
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
        let Ok(fingerprint) = bridge._library.type_report_cache.get_or_compute(report) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let contract = NativeAbiContract::from_fingerprint("stabby", "1", name, &fingerprint);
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

extern "C" fn host_portable_service_codec_mask(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
) -> u8 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return 0;
        };
        if bridge.context.validate().is_err() {
            return 0;
        }
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return 0;
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return 0;
        };
        let Ok(contract) =
            PortableContract::new("cordis.portable", "codec-v1", name, "1.0.0", [0u8; 32])
        else {
            return 0;
        };
        bridge
            .context
            .try_portable(&ServiceName::from(name), &contract)
            .map(|r| r.codec_mask())
            .unwrap_or(0)
    }))
    .unwrap_or(0)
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
        let codecs = CodecSet::from_mask(codec_mask);
        let context = bridge.context.clone();
        let cache = Arc::clone(&bridge.codec_cache);
        let realm_id = bridge.realm_id;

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
            let service_name = ServiceName::from(name);
            match cache
                .call_with_invalidation(
                    realm_id,
                    &context,
                    &service_name,
                    &contract,
                    &codecs,
                    &method,
                    payload,
                )
                .await
            {
                Ok((negotiated, resp_bytes)) => AbiBytesResult::Ok {
                    codec: negotiated.to_abi_byte(),
                    payload: AbiOwnedBytes::from_vec(resp_bytes),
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
    codec_mask: u8,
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
        if codec_mask == 0 {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        }
        let owned_state = state_guard.disarm();
        match register_wire_event_on_foreign(
            &bridge.context,
            event_name,
            role,
            flags,
            codec_mask,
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

extern "C" fn host_event_codec_mask(
    host_data: *mut c_void,
    event_ptr: *const u8,
    event_len: usize,
) -> u8 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return 0xFF;
        };
        let Ok(event_bytes) = (unsafe { slice_from_ffi(event_ptr, event_len) }) else {
            return 0xFF;
        };
        let Ok(event_name) = std::str::from_utf8(event_bytes) else {
            return 0xFF;
        };
        bridge.context.event_wire_codec_mask(event_name)
    }))
    .unwrap_or(0xFF)
}

extern "C" fn host_on_wire_prefix(
    host_data: *mut c_void,
    prefix_ptr: *const u8,
    prefix_len: usize,
    flags: u8,
    codec_mask: u8,
    state: *mut c_void,
    callback: WirePrefixCallbackFn,
    drop_fn: extern "C" fn(*mut c_void),
) -> i32 {
    struct OwnedWirePrefixState {
        ptr: *mut c_void,
        drop_fn: extern "C" fn(*mut c_void),
        // Last field: dropped AFTER `Drop::drop` finishes invoking `drop_fn`.
        _library: Option<Arc<StabbyLoadedLibrary>>,
    }
    unsafe impl Send for OwnedWirePrefixState {}
    unsafe impl Sync for OwnedWirePrefixState {}
    impl Drop for OwnedWirePrefixState {
        fn drop(&mut self) {
            let _ = catch_boundary_panic(BoundaryPhase::Dispose, || (self.drop_fn)(self.ptr));
        }
    }
    let mut owned = OwnedWirePrefixState {
        ptr: state,
        drop_fn,
        _library: None,
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        owned._library = Some(Arc::clone(&bridge._library));
        if bridge.context.validate().is_err() {
            return c_abi_v1::STATUS_UNAVAILABLE;
        }
        if codec_mask == 0 || (codec_mask & !0x0F) != 0 {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        }
        if bridge.ensure_library_keepalive().is_err() {
            return c_abi_v1::STATUS_UNAVAILABLE;
        }
        let Ok(prefix_bytes) = (unsafe { slice_from_ffi(prefix_ptr, prefix_len) }) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let Ok(prefix) = std::str::from_utf8(prefix_bytes) else {
            return c_abi_v1::STATUS_INVALID_ARGUMENT;
        };
        let mut opts = ListenerOptions::default();
        if (flags & c_abi_v1::LISTENER_FLAG_GLOBAL) != 0 {
            opts = opts.global();
        }
        if (flags & c_abi_v1::LISTENER_FLAG_PREPEND) != 0 {
            opts = opts.prepend();
        }
        if (flags & c_abi_v1::LISTENER_FLAG_ONCE) != 0 {
            opts = opts.once();
        }
        let owned = Arc::new(owned);
        let reg = bridge.context.on_wire_prefix_with(
            prefix.to_owned(),
            codec_mask,
            move |_ctx, event_name, payload: OpaqueWirePayload| {
                let owned = Arc::clone(&owned);
                let event_name = event_name.to_owned();
                async move {
                    let codec_tag = wire_bit_to_abi_codec(payload.codec);
                    let bytes = payload.bytes.as_slice();
                    let (has_tag, tag_val) = match payload.origin_tag {
                        Some(t) => (1u8, t),
                        None => (0u8, 0u64),
                    };
                    let dyn_fut = catch_boundary_panic(BoundaryPhase::EventCallback, || {
                        callback(
                            owned.ptr,
                            event_name.as_ptr(),
                            event_name.len(),
                            codec_tag,
                            bytes.as_ptr(),
                            bytes.len(),
                            has_tag,
                            tag_val,
                        )
                    })
                    .map_err(|e| WireEventCallbackError(e.to_string()))?;
                    match PanicSafeFuture::new(BoundaryPhase::EventCallback, dyn_fut).await {
                        Ok(AbiStatus::Ok) => {
                            Ok::<Option<OpaqueWirePayload>, WireEventCallbackError>(None)
                        }
                        Ok(AbiStatus::Err { code, message }) => Err(WireEventCallbackError(format!(
                            "{}: {}",
                            code.as_str(),
                            message.as_str()
                        ))),
                        Ok(AbiStatus::Panicked { diagnostic }) => {
                            Err(WireEventCallbackError(diagnostic.as_str().to_owned()))
                        }
                        Err(e) => Err(WireEventCallbackError(e.to_string())),
                    }
                }
            },
            opts,
        );
        match reg {
            Ok(_registration) => c_abi_v1::STATUS_OK,
            Err(_) => c_abi_v1::STATUS_INTERNAL_ERROR,
        }
    }))
    .unwrap_or(c_abi_v1::STATUS_INTERNAL_ERROR)
}

extern "C" fn host_emit_event(
    host_data: *mut c_void,
    event_ptr: *const u8,
    event_len: usize,
    scoped: u8,
    codec: u8,
    payload_ptr: *const u8,
    payload_len: usize,
    has_origin_tag: u8,
    origin_tag: u64,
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
        let Some(codec_bit) = abi_codec_to_bit(codec) else {
            return into_status_future(async move {
                AbiStatus::err(
                    c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED,
                    format!("unsupported wire codec `{codec}`"),
                )
            });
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
            let wire_payload = OpaqueWirePayload {
                codec: codec_bit,
                bytes: WireBytes::Shared(Arc::from(payload)),
                origin_tag: (has_origin_tag != 0).then_some(origin_tag),
            };
            match context.emit_wire(event_name, routing, wire_payload).await {
                Ok(()) => AbiStatus::Ok,
                Err(ForeignWireDispatchError::StaleGeneration) => {
                    AbiStatus::err("cordis/stale-generation", "plugin generation is closed")
                }
                Err(ForeignWireDispatchError::Dispatch(e)) => map_wire_dispatch_err_status(e),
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
    codec: u8,
    payload_ptr: *const u8,
    payload_len: usize,
    has_origin_tag: u8,
    origin_tag: u64,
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
                    message: StabbyString::from(
                        "invalid event name slice in host_query_event".to_owned(),
                    ),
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
                        message: StabbyString::from(
                            "invalid payload slice in host_query_event".to_owned(),
                        ),
                    }
                });
            }
        };
        let Some(codec_bit) = abi_codec_to_bit(codec) else {
            return into_bytes_future(async move {
                AbiBytesResult::Err {
                    code: StabbyString::from(c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED.to_owned()),
                    message: StabbyString::from(format!("unsupported wire codec `{codec}`")),
                }
            });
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
            let wire_payload = OpaqueWirePayload {
                codec: codec_bit,
                bytes: WireBytes::Shared(Arc::from(payload)),
                origin_tag: (has_origin_tag != 0).then_some(origin_tag),
            };
            match context.query_wire(event_name, routing, wire_payload).await {
                Ok(QueryOutcome::Answer(out)) => AbiBytesResult::Ok {
                    codec: wire_bit_to_abi_codec(out.codec),
                    payload: AbiOwnedBytes::from_slice(out.bytes.as_slice()),
                },
                Ok(QueryOutcome::Miss) => AbiBytesResult::Miss,
                Err(ForeignWireDispatchError::StaleGeneration) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                },
                Err(ForeignWireDispatchError::Dispatch(e)) => {
                    map_wire_dispatch_err_bytes("cordis/event-query", e)
                }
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
    codec: u8,
    payload_ptr: *const u8,
    payload_len: usize,
    has_origin_tag: u8,
    origin_tag: u64,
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
        let Some(codec_bit) = abi_codec_to_bit(codec) else {
            return into_bytes_future(async move {
                AbiBytesResult::Err {
                    code: StabbyString::from(c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED.to_owned()),
                    message: StabbyString::from(format!("unsupported wire codec `{codec}`")),
                }
            });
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
            let wire_payload = OpaqueWirePayload {
                codec: codec_bit,
                bytes: WireBytes::Shared(Arc::from(payload)),
                origin_tag: (has_origin_tag != 0).then_some(origin_tag),
            };
            match context
                .waterfall_wire(event_name, routing, wire_payload, |p| async move {
                    Ok::<OpaqueWirePayload, std::convert::Infallible>(p)
                })
                .await
            {
                Ok(out) => AbiBytesResult::Ok {
                    codec: wire_bit_to_abi_codec(out.codec),
                    payload: AbiOwnedBytes::from_slice(out.bytes.as_slice()),
                },
                Err(ForeignWireDispatchError::StaleGeneration) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                },
                Err(ForeignWireDispatchError::Dispatch(e)) => {
                    map_wire_dispatch_err_bytes("cordis/event-waterfall", e)
                }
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

extern "C" fn host_new_service_realm(host_data: *mut c_void) -> AbiHandleResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiHandleResult::err("cordis/invalid-host", "null host context");
        };
        match bridge.context.new_service_realm_checked() {
            Ok(realm) => AbiHandleResult::ok(bridge.handles.insert_realm(realm)),
            Err(_) => AbiHandleResult::err("cordis/stale-generation", "plugin generation is closed"),
        }
    }))
    .unwrap_or_else(|_| AbiHandleResult {
        handle_id: 0,
        status: AbiStatus::panicked("panic in host_new_service_realm"),
    })
}

extern "C" fn host_with_isolated_service(
    host_data: *mut c_void,
    name_ptr: *const u8,
    name_len: usize,
) -> AbiDerivedContextResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiDerivedContextResult::err("cordis/invalid-host", "null host context");
        };
        let Ok(name_bytes) = (unsafe { slice_from_ffi(name_ptr, name_len) }) else {
            return AbiDerivedContextResult::err(
                "cordis/invalid-argument",
                "invalid service name slice",
            );
        };
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return AbiDerivedContextResult::err(
                "cordis/invalid-utf8",
                "invalid service name UTF-8",
            );
        };
        match bridge
            .context
            .with_isolated_service(ServiceName::from(name.to_owned()))
        {
            Ok(child_ctx) => {
                let child_bridge = bridge.derive_child(child_ctx, true);
                AbiDerivedContextResult::ok(Arc::into_raw(child_bridge) as *mut c_void)
            }
            Err(_) => AbiDerivedContextResult::err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ),
        }
    }))
    .unwrap_or_else(|_| AbiDerivedContextResult {
        host_data: std::ptr::null_mut(),
        status: AbiStatus::panicked("panic in host_with_isolated_service"),
    })
}

extern "C" fn host_with_service_realms(
    host_data: *mut c_void,
    mappings_ptr: *const AbiRealmMapping,
    mappings_len: usize,
) -> AbiDerivedContextResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiDerivedContextResult::err("cordis/invalid-host", "null host context");
        };
        let mappings = if mappings_len == 0 {
            &[]
        } else if mappings_ptr.is_null()
            || !mappings_ptr.is_aligned()
            || mappings_len > (isize::MAX as usize) / std::mem::size_of::<AbiRealmMapping>().max(1)
        {
            return AbiDerivedContextResult::err(
                "cordis/invalid-argument",
                "invalid realm mappings slice",
            );
        } else {
            unsafe { std::slice::from_raw_parts(mappings_ptr, mappings_len) }
        };

        let mut resolved = Vec::with_capacity(mappings.len());
        for mapping in mappings {
            let Ok(name_bytes) =
                (unsafe { slice_from_ffi(mapping.name_ptr, mapping.name_len) })
            else {
                return AbiDerivedContextResult::err(
                    "cordis/invalid-argument",
                    "invalid service name slice in realm mapping",
                );
            };
            let Ok(name) = std::str::from_utf8(name_bytes) else {
                return AbiDerivedContextResult::err(
                    "cordis/invalid-utf8",
                    "invalid service name UTF-8 in realm mapping",
                );
            };
            let Some(realm) = bridge.handles.get_realm(mapping.realm_handle) else {
                return AbiDerivedContextResult::err(
                    "cordis/invalid-handle",
                    format!("unknown service realm handle {}", mapping.realm_handle),
                );
            };
            resolved.push((ServiceName::from(name.to_owned()), realm));
        }

        match bridge.context.with_service_realms(resolved) {
            Ok(Ok(child_ctx)) => {
                let child_bridge = bridge.derive_child(child_ctx, true);
                AbiDerivedContextResult::ok(Arc::into_raw(child_bridge) as *mut c_void)
            }
            Ok(Err(err)) => {
                AbiDerivedContextResult::err("cordis/realm-mapping-error", err.to_string())
            }
            Err(_) => AbiDerivedContextResult::err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ),
        }
    }))
    .unwrap_or_else(|_| AbiDerivedContextResult {
        host_data: std::ptr::null_mut(),
        status: AbiStatus::panicked("panic in host_with_service_realms"),
    })
}

extern "C" fn host_scope(host_data: *mut c_void) -> AbiHandleResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiHandleResult::err("cordis/invalid-host", "null host context");
        };
        match bridge.context.scope() {
            Ok(scope) => AbiHandleResult::ok(bridge.handles.insert_scope(scope)),
            Err(_) => AbiHandleResult::err("cordis/stale-generation", "plugin generation is closed"),
        }
    }))
    .unwrap_or_else(|_| AbiHandleResult {
        handle_id: 0,
        status: AbiStatus::panicked("panic in host_scope"),
    })
}

extern "C" fn host_with_child_scope(host_data: *mut c_void) -> AbiDerivedContextResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiDerivedContextResult::err("cordis/invalid-host", "null host context");
        };
        match bridge.context.with_child_scope() {
            Ok(child_ctx) => {
                let child_bridge = bridge.derive_child(child_ctx, false);
                AbiDerivedContextResult::ok(Arc::into_raw(child_bridge) as *mut c_void)
            }
            Err(_) => AbiDerivedContextResult::err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ),
        }
    }))
    .unwrap_or_else(|_| AbiDerivedContextResult {
        host_data: std::ptr::null_mut(),
        status: AbiStatus::panicked("panic in host_with_child_scope"),
    })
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

extern "C" fn host_log(
    host_data: *mut c_void,
    level: u8,
    target_ptr: *const u8,
    target_len: usize,
    msg_ptr: *const u8,
    msg_len: usize,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return;
        };
        let Ok(target_bytes) = (unsafe { slice_from_ffi(target_ptr, target_len) }) else {
            return;
        };
        let Ok(msg_bytes) = (unsafe { slice_from_ffi(msg_ptr, msg_len) }) else {
            return;
        };
        let target = std::str::from_utf8(target_bytes).unwrap_or("plugin");
        let msg = std::str::from_utf8(msg_bytes).unwrap_or("");
        let core_level = match level {
            0 => CoreLogLevel::Error,
            1 => CoreLogLevel::Warn,
            2 => CoreLogLevel::Info,
            _ => CoreLogLevel::Debug,
        };
        let logger = bridge.context.core_context().logger();
        if target.is_empty() {
            logger.log(core_level, msg);
        } else {
            logger.with_name(target).log(core_level, msg);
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

extern "C" fn host_caller_plugin_id(host_data: *mut c_void) -> AbiBytesResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiBytesResult::Miss;
        };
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
        0
    }))
    .unwrap_or(0)
}

extern "C" fn host_container_dir(host_data: *mut c_void, _kind: u8) -> AbiBytesResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiBytesResult::Miss;
        };
        AbiBytesResult::Miss
    }))
    .unwrap_or(AbiBytesResult::Miss)
}

extern "C" fn host_stream_open(
    host_data: *mut c_void,
    initial_credit: u32,
) -> AbiStreamPairResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiStreamPairResult::err("cordis/invalid-host", "null host context");
        };
        if bridge.context.validate().is_err() {
            return AbiStreamPairResult::err(
                "cordis/stale-generation",
                "plugin generation is closed",
            );
        }
        let limits = CordisStreamLimits::default();
        match host_stream_registry().open_wire_stream(&bridge.context, initial_credit, limits) {
            Ok((tx_handle, rx_handle)) => AbiStreamPairResult::ok(tx_handle, rx_handle),
            Err(err) => AbiStreamPairResult::err("cordis/stream-open-failed", err.to_string()),
        }
    }))
    .unwrap_or_else(|_| AbiStreamPairResult::err("cordis/panic", "panic in host_stream_open"))
}

extern "C" fn host_stream_send(
    host_data: *mut c_void,
    tx_handle: u64,
    codec: u8,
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
        if CodecId::from_abi_byte(codec).is_none() {
            return into_status_future(async move {
                AbiStatus::err(
                    "cordis/codec-unsupported",
                    format!("unsupported stream codec tag `{codec}`"),
                )
            });
        }
        let payload = match unsafe { slice_from_ffi(payload_ptr, payload_len) } {
            Ok(bytes) => AbiOwnedBytes::from_slice_aligned_16(bytes),
            Err(()) => {
                return into_status_future(async {
                    AbiStatus::err("cordis/invalid-slice", "invalid stream payload slice")
                });
            }
        };
        let context = bridge.context.clone();
        into_status_future(async move {
            if context.validate().is_err() {
                return AbiStatus::err("cordis/stale-generation", "plugin generation is closed");
            }
            match host_stream_registry().send(tx_handle, codec, payload).await {
                Ok(()) => AbiStatus::Ok,
                Err(err) => AbiStatus::err("cordis/stream-send-failed", err.to_string()),
            }
        })
    }))
    .unwrap_or_else(|_| {
        into_status_future(async { AbiStatus::panicked("panic in host_stream_send") })
    })
}

extern "C" fn host_stream_recv(
    host_data: *mut c_void,
    rx_handle: u64,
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
        let context = bridge.context.clone();
        into_bytes_future(async move {
            if context.validate().is_err() {
                return AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stale-generation".to_owned()),
                    message: StabbyString::from("plugin generation is closed".to_owned()),
                };
            }
            match host_stream_registry().recv(rx_handle).await {
                Ok(Some((codec, payload))) => AbiBytesResult::Ok { codec, payload },
                Ok(None) => AbiBytesResult::Miss,
                Err(err) => AbiBytesResult::Err {
                    code: StabbyString::from("cordis/stream-recv-failed".to_owned()),
                    message: StabbyString::from(err.to_string()),
                },
            }
        })
    }))
    .unwrap_or_else(|_| {
        into_bytes_future(async {
            AbiBytesResult::Panicked {
                diagnostic: StabbyString::from("panic in host_stream_recv".to_owned()),
            }
        })
    })
}

extern "C" fn host_stream_grant(
    host_data: *mut c_void,
    rx_handle: u64,
    credit: u32,
) -> AbiStatus {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiStatus::err("cordis/invalid-host", "null host context");
        };
        if bridge.context.validate().is_err() {
            return AbiStatus::err("cordis/stale-generation", "plugin generation is closed");
        }
        match host_stream_registry().grant(rx_handle, credit) {
            Ok(()) => AbiStatus::Ok,
            Err(err) => AbiStatus::err("cordis/stream-grant-failed", err.to_string()),
        }
    }))
    .unwrap_or_else(|_| AbiStatus::panicked("panic in host_stream_grant"))
}

extern "C" fn host_stream_close(host_data: *mut c_void, handle: u64) -> AbiStatus {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_bridge) = (unsafe { bridge_ref(host_data) }) else {
            return AbiStatus::err("cordis/invalid-host", "null host context");
        };
        match host_stream_registry().close(handle) {
            Ok(()) => AbiStatus::Ok,
            Err(err) => AbiStatus::err("cordis/stream-close-failed", err.to_string()),
        }
    }))
    .unwrap_or_else(|_| AbiStatus::panicked("panic in host_stream_close"))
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
    use std::convert::Infallible;
    use cordis_core::Context as CoreContext;
    use cordis_plugin_abi::stabby_v1::stabby::vec::Vec as StabbyVec;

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

    fn make_dummy_bridge(context: ForeignContext, name: &str) -> Arc<StabbyHostBridge> {
        let dummy_library = Arc::new(StabbyLoadedLibrary {
            type_report_cache: AbiTypeReportCache::new(),
            descriptor: AbiPluginDescriptor {
                abi_version: ABI_VERSION,
                flags: 0,
                name: StabbyString::from(name.to_owned()),
                inject: StabbyVec::new(),
                prepare: noop_prepare,
                apply: noop_apply,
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
            publications: Arc::new(Mutex::new(HashMap::new())),
            next_pub_id: Arc::new(AtomicU64::new(1)),
            handles: Arc::new(GenerationHandleTable::new()),
            codec_cache: Arc::new(PortableCodecCache::new()),
            next_realm_id: Arc::new(AtomicU64::new(1)),
            realm_id: 0,
            lib_keepalive_registered: Arc::new(Mutex::new(false)),
            _library: dummy_library,
        })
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
        let bridge = make_dummy_bridge(context, "test.dummy");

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
                payload: AbiOwnedBytes::from_vec(out),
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
        let json_mask: u8 = c_abi_v1::CODEC_BIT_JSON;

        let vtable = unsafe { &*host.vtable };
        let pub_res = (vtable.provide_service)(
            host.host_data,
            svc_name.as_ptr(),
            svc_name.len(),
            std::ptr::null(),
            std::ptr::null_mut(),
            None,
            json_mask,
            std::ptr::null_mut(),
            Some(echo_portable_dispatch),
            Some(noop_drop_state),
        );
        if !matches!(pub_res.status, AbiStatus::Ok) {
            return into_status_future(async move {
                AbiStatus::err(
                    "test/provide-failed",
                    format!("provide_service failed: {:?}", pub_res.status),
                )
            });
        }
        let queried_mask =
            (vtable.portable_service_codec_mask)(host.host_data, svc_name.as_ptr(), svc_name.len());
        if queried_mask != json_mask {
            return into_status_future(async move {
                AbiStatus::err(
                    "test/bad-mask",
                    format!("expected mask {json_mask:#04x}, got {queried_mask:#04x}"),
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
        let pub_id = pub_res.pub_id;
        struct SendHost(AbiHostContext);
        unsafe impl Send for SendHost {}
        let host = SendHost(host);

        into_status_future(async move {
            let host = host;
            match call_fut.await {
                AbiBytesResult::Ok { codec, payload } => {
                    let host_data = host.0.host_data;
                    let vtable = unsafe { &*host.0.vtable };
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
                    let unpub = (vtable.unpublish_service)(host_data, pub_id);
                    if !matches!(unpub, AbiStatus::Ok) {
                        return AbiStatus::err(
                            "test/unpub-failed",
                            format!("unpublish_service failed: {unpub:?}"),
                        );
                    }
                    // Idempotent second unpublish must also return Ok.
                    let unpub2 = (vtable.unpublish_service)(host_data, pub_id);
                    if !matches!(unpub2, AbiStatus::Ok) {
                        return AbiStatus::err(
                            "test/unpub2-failed",
                            format!("idempotent unpublish_service failed: {unpub2:?}"),
                        );
                    }
                    let after_mask = (vtable.portable_service_codec_mask)(
                        host_data,
                        svc_name.as_ptr(),
                        svc_name.len(),
                    );
                    if after_mask != 0 {
                        return AbiStatus::err(
                            "test/still-published",
                            format!("expected codec mask 0 after unpublish, got {after_mask:#04x}"),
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
    async fn stabby_instance_portable_service_provide_call_and_unpublish_roundtrip() {
        let executor = Arc::new(StabbyExecutor {
            library: Arc::new(StabbyLoadedLibrary {
                type_report_cache: AbiTypeReportCache::new(),
                descriptor: AbiPluginDescriptor {
                    abi_version: ABI_VERSION,
                    flags: 0,
                    name: StabbyString::from("test.stabby.portable_roundtrip".to_owned()),
                    inject: StabbyVec::new(),
                    prepare: noop_prepare,
                    apply: portable_roundtrip_apply,
                },
                library: None,
                preloaded_runtime: None,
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
            .expect("stabby portable service provide + call + unpublish roundtrip must succeed");
        handle.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn host_provide_service_rejects_invalid_codec_masks() {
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

        let bridge = make_dummy_bridge(context, "test.dummy.provide");
        let host_data = Arc::as_ptr(&bridge) as *mut c_void;
        let service_name = b"test.service.invalid_mask";

        for invalid_mask in [0u8, 0x10, 0x11, 0x80, 0xFF] {
            let res = host_provide_service(
                host_data,
                service_name.as_ptr(),
                service_name.len(),
                std::ptr::null(),
                std::ptr::null_mut(),
                None,
                invalid_mask,
                std::ptr::null_mut(),
                Some(echo_portable_dispatch),
                Some(noop_drop_state),
            );
            assert!(
                matches!(res.status, AbiStatus::Err { .. }),
                "mask {invalid_mask:#04x} should return AbiStatus::Err, got {:?}",
                res.status
            );
        }

        drop(bridge);
        handle.dispose().await.unwrap();
    }

    #[test]
    fn sharded_generational_slab_rejects_stale_tokens_and_handles_concurrent_access() {
        let slab: Arc<ShardedGenerationalSlab<u64>> = Arc::new(ShardedGenerationalSlab::new());

        // 1. Single-slot UAF / stale-token / double-take rejection across generation bump.
        let tok1 = slab.insert(101).expect("insert 1");
        assert_ne!(tok1, 0);
        let (shard1, slot1, gen1) = ShardedGenerationalSlab::<u64>::unpack_token(tok1);
        assert_eq!(gen1, 1);
        assert_eq!(slab.take(tok1), Some(101));
        assert_eq!(slab.take(tok1), None, "double-take must return None");

        // Force reuse of the same shard & slot by inserting across all shards.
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
        // Stale token from gen1 MUST NOT touch the live gen2 entry!
        assert_eq!(
            slab.take(tok1),
            None,
            "stale gen1 token must not alias live gen2 slot"
        );
        for t in tokens {
            assert!(slab.take(t).is_some());
        }

        // 2. Concurrent multi-threaded insert/take across all 64 shards.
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
    extern "C" fn noop_prepare(_cfg_ptr: *const u8, _cfg_len: usize) -> AbiStatus {
        AbiStatus::Ok
    }

    extern "C" fn scope_realm_and_event_apply(
        host: AbiHostContext,
        _cfg_ptr: *const u8,
        _cfg_len: usize,
    ) -> DynFuture<'static, AbiStatus> {
        let vtable = unsafe { &*host.vtable };
        let event = b"inv.stabby.toctou";

        // 1. Check live event_codec_mask via vtable -> must be CBOR | JSON (no RKYV).
        let mask = (vtable.event_codec_mask)(host.host_data, event.as_ptr(), event.len());
        let expected_mask = c_abi_v1::CODEC_BIT_CBOR | c_abi_v1::CODEC_BIT_JSON;
        if mask != expected_mask {
            return into_status_future(async move {
                AbiStatus::err(
                    "test/bad-event-mask",
                    format!("expected {expected_mask:#04x}, got {mask:#04x}"),
                )
            });
        }

        // 2. Exercise cross-ABI Scope + ServiceRealm handle derivation & drop_handle.
        let realm_res = (vtable.new_service_realm)(host.host_data);
        let realm_handle = match realm_res.status {
            AbiStatus::Ok if realm_res.handle_id != 0 => realm_res.handle_id,
            other => {
                return into_status_future(async move {
                    AbiStatus::err("test/realm-failed", format!("new_service_realm failed: {other:?}"))
                });
            }
        };

        let svc_name = b"inv.isolated.svc";
        let isolated_ctx =
            (vtable.with_isolated_service)(host.host_data, svc_name.as_ptr(), svc_name.len());
        if isolated_ctx.host_data.is_null() {
            return into_status_future(async {
                AbiStatus::err(
                    "test/isolated-failed",
                    "with_isolated_service returned null".to_owned(),
                )
            });
        }
        drop(isolated_ctx);

        let mapping = AbiRealmMapping {
            name_ptr: svc_name.as_ptr(),
            name_len: svc_name.len(),
            realm_handle,
        };
        let multi_realm_ctx = (vtable.with_service_realms)(host.host_data, &mapping, 1);
        if multi_realm_ctx.host_data.is_null() {
            return into_status_future(async {
                AbiStatus::err(
                    "test/multi-realm-failed",
                    "with_service_realms returned null".to_owned(),
                )
            });
        }
        drop(multi_realm_ctx);

        let scope_res = (vtable.scope)(host.host_data);
        let scope_handle = match scope_res.status {
            AbiStatus::Ok if scope_res.handle_id != 0 => scope_res.handle_id,
            other => {
                return into_status_future(async move {
                    AbiStatus::err("test/scope-failed", format!("scope failed: {other:?}"))
                });
            }
        };
        let child_ctx = (vtable.with_child_scope)(host.host_data);
        if child_ctx.host_data.is_null() {
            return into_status_future(async {
                AbiStatus::err(
                    "test/child-scope-failed",
                    "with_child_scope returned null".to_owned(),
                )
            });
        }
        let child_scope_res = (vtable.scope)(child_ctx.host_data);
        let child_scope_handle = match child_scope_res.status {
            AbiStatus::Ok if child_scope_res.handle_id != 0 && child_scope_res.handle_id != scope_handle => {
                child_scope_res.handle_id
            }
            other => {
                return into_status_future(async move {
                    AbiStatus::err(
                        "test/child-scope-handle",
                        format!("child scope handle invalid: {other:?}"),
                    )
                });
            }
        };
        let _ = (vtable.drop_handle)(
            child_ctx.host_data,
            c_abi_v1::HANDLE_KIND_SCOPE,
            child_scope_handle,
        );
        drop(child_ctx);

        // Drop handles and verify stale realm handle is rejected by with_service_realms.
        let _ = (vtable.drop_handle)(
            host.host_data,
            c_abi_v1::HANDLE_KIND_SCOPE,
            scope_handle,
        );
        let _ = (vtable.drop_handle)(
            host.host_data,
            c_abi_v1::HANDLE_KIND_SERVICE_REALM,
            realm_handle,
        );
        let stale_ctx = (vtable.with_service_realms)(host.host_data, &mapping, 1);
        if !stale_ctx.host_data.is_null() {
            drop(stale_ctx);
            return into_status_future(async {
                AbiStatus::err(
                    "test/stale-realm-accepted",
                    "dropped realm handle must be rejected".to_owned(),
                )
            });
        }

        // 3. Emit RKYV -> must return ERR_CODE_EVENT_CODEC_CHANGED; retry JSON -> Ok.
        let rkyv_fut = (vtable.emit_event)(
            host.host_data,
            event.as_ptr(),
            event.len(),
            0,
            c_abi_v1::CODEC_RKYV,
            b"bad".as_ptr(),
            3,
            0u8,
            0u64,
        );
        let json_payload = br#"{"retried":true}"#;
        let json_fut = (vtable.emit_event)(
            host.host_data,
            event.as_ptr(),
            event.len(),
            0,
            c_abi_v1::CODEC_JSON,
            json_payload.as_ptr(),
            json_payload.len(),
            0u8,
            0u64,
        );
        struct SendHost(#[allow(dead_code)] AbiHostContext);
        unsafe impl Send for SendHost {}
        let _keep_host = SendHost(host);

        into_status_future(async move {
            let _keep_host = _keep_host;
            match rkyv_fut.await {
                AbiStatus::Err { code, .. }
                    if code.as_str() == c_abi_v1::ERR_CODE_EVENT_CODEC_CHANGED => {}
                other => {
                    return AbiStatus::err(
                        "test/expected-codec-changed",
                        format!("expected cordis/event-codec-changed, got {other:?}"),
                    );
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
            c_abi_v1::CODEC_BIT_CBOR | c_abi_v1::CODEC_BIT_JSON,
            cordis_core::event::observer(move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                let seen = Arc::clone(&seen_cb);
                async move {
                    if payload.codec == c_abi_v1::CODEC_BIT_JSON
                        && payload.bytes.as_slice() == br#"{"retried":true}"#
                    {
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok::<(), std::convert::Infallible>(())
                }
            }),
            cordis_core::event::ListenerOptions::default(),
        )
        .expect("register polyglot listener");

    let descriptor = AbiPluginDescriptor {
        abi_version: ABI_VERSION,
        flags: 0,
        name: StabbyString::from("inv.stabby.scope_realm".to_owned()),
        inject: StabbyVec::new(),
        prepare: noop_prepare,
        apply: scope_realm_and_event_apply,
    };
    let executor = Arc::new(StabbyExecutor {
        library: Arc::new(StabbyLoadedLibrary {
            type_report_cache: AbiTypeReportCache::new(),
            descriptor,
            library: None,
            preloaded_runtime: None,
            staged: None,
            policy: StabbyUnloadPolicy::RetainMapping,
            path: PathBuf::new(),
        }),
        native_abi_table: Arc::new(NativeAbiTable::new()),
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

}
