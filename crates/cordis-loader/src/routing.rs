//! Zero-VM polyglot artifact detection and async [`RuntimeBackend`] routing for [`crate::LoadPlan`].
//!
//! `UnifiedArtifactResolver` routes declarative Loader entries across:
//! - static Rust plugin factories (`StaticFactory`),
//! - native shared libraries (`NativeCdylib`, `StabbyCdylib`, `CAbiCdylib`) via a registered native backend,
//! - Wasm Components (`WasmComponent`) and Core Wasm modules (`CoreWasmModule`) via a registered Wasm backend, and
//! - JS/TS packages (`JsPackage`) via a registered JS backend or custom handler.

use std::collections::HashMap;
use std::error::Error;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_bundle::{SafeRelPath, WasmBundleExtension, safe_fs};
use cordis_core::{InjectSpec, PreparedPlugin};
use cordis_foreign::{ExecutorMetrics, NativeAbiTable, StagedFileLease, stage_bytes_to_temp_file};
use cordis_permissions::{
    ContainerDirs, PermissionChecker, PermissionGrant, PermissionPolicyInterner, PermissionPreset,
    PluginAuthority, SharedPermissionRules,
};
use cordis_permissions_contract::validate_plugin_id;
use parking_lot::RwLock;
use thiserror::Error;

use crate::backend::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BackendRegistry,
    RuntimeBackend, SandboxLevel,
};
use crate::bundle_routing::{
    BundleRoutingError, BundleSelectionPolicy, HostBundleManifest, MAX_BUNDLE_ARTIFACT_BYTES,
    open_regular_file_nofollow,
};
use crate::permissions_host::{
    HostPermissionStore, PermissionHostError, ensure_native_load_allowed_for,
};
use crate::plan::InjectEntry;
use crate::resolver::{PluginRequest, PluginResolver};

const WASM_COMPONENT_MAGIC: [u8; 8] = [0x00, b'a', b's', b'm', 0x0d, 0x00, 0x01, 0x00];
const CORE_WASM_MAGIC: [u8; 8] = [0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];
const MAX_PROBE_HEADER_BYTES: usize = 64;

/// Detected execution lane for a plugin artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArtifactKind {
    /// In-process statically compiled Rust plugin factory.
    StaticFactory,
    /// Native shared library (detected by extension or binary header without `object` parsing).
    NativeCdylib,
    /// Native Rust `cdylib` targeting the `stabby-v1` ABI contract.
    StabbyCdylib,
    /// Native non-Rust `cdylib` targeting the `c-abi-v1` ABI contract.
    CAbiCdylib,
    /// Wasm Component (`\0asm\x0d\x00\x01\x00`) targeting `cordis:plugin@0.4.0`.
    WasmComponent,
    /// Core Wasm module (`\0asm\x01\x00\x00\x00`) implementing `c_abi_v1`.
    CoreWasmModule,
    /// JavaScript / TypeScript package (`.js`, `.mjs`, `.cjs`, `.ts`, `.mts`, `.cts`, or `package.json` dir).
    JsPackage,
}

/// Structured error returned by [`detect_artifact_kind`] or `UnifiedArtifactResolver`.
#[derive(Debug, Error)]
pub enum ArtifactRoutingError {
    /// Filesystem read or metadata inspection failed.
    #[error("failed to inspect artifact `{path}`: {source}")]
    Io {
        /// Artifact path.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Artifact path did not match any supported plugin format.
    #[error("unsupported plugin artifact format: `{path}`")]
    UnsupportedArtifact {
        /// Artifact path.
        path: PathBuf,
    },
    /// Wasm binary magic or structure validation failed.
    #[error("invalid Wasm artifact `{path}`: {message}")]
    WasmDetection {
        /// Wasm file path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// No registered [`RuntimeBackend`] matched the artifact or bundle target.
    #[error("no runtime backend available for `{path}` ({reason})")]
    BackendUnavailable {
        /// Artifact path.
        path: PathBuf,
        /// Reason no backend matched.
        reason: String,
    },
    /// A registered [`RuntimeBackend`] failed to prepare the artifact.
    #[error("backend `{backend_id}` failed to load `{path}`: {source}")]
    BackendLoad {
        /// Backend identifier.
        backend_id: &'static str,
        /// Artifact path.
        path: PathBuf,
        /// Underlying backend load error.
        #[source]
        source: BackendLoadError,
    },
    /// Synchronous [`PluginResolver::resolve`] was called for an async backend artifact.
    #[error("artifact `{path}` requires async backend resolution via `resolve_with_backends`")]
    AsyncBackendRequired {
        /// Artifact path.
        path: PathBuf,
    },
    /// The registered JS/TS artifact handler returned an error.
    #[error("JS plugin load failed for `{path}`: {message}")]
    JsLoad {
        /// JS artifact path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Failed to serialize plugin configuration JSON into wire bytes.
    #[error("failed to serialize config for plugin `{key}`: {source}")]
    ConfigSerialize {
        /// Resolve key.
        key: String,
        /// Underlying JSON serialization error.
        #[source]
        source: serde_json::Error,
    },
    /// Invalid service dependency entry in `inject`.
    #[error("invalid inject specification: {reason}")]
    InvalidInject {
        /// Diagnostic reason.
        reason: String,
    },
    /// A registered static Rust plugin factory returned an error.
    #[error("static plugin `{key}` preparation failed: {message}")]
    StaticFactory {
        /// Resolve key.
        key: String,
        /// Diagnostic message.
        message: String,
    },
    /// Parsing, validating, or SHA-256 verifying a `cordis.bundle.json` failed.
    #[error("bundle routing failed: {0}")]
    Bundle(#[from] BundleRoutingError),
    /// Compiling host permission policy for the resolved plugin failed.
    #[error("host permission policy failed: {0}")]
    Permission(#[from] PermissionHostError),
}

fn is_js_extension(ext: &str) -> bool {
    matches!(ext, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts")
}

fn is_native_extension(ext: &str) -> bool {
    matches!(ext, "so" | "dylib" | "dll")
}

fn has_native_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\x7fELF") {
        return true;
    }
    if bytes.len() >= 4 {
        let m = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if matches!(
            m,
            0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe | 0xcafe_babe | 0xcafe_babf
        ) {
            return true;
        }
    }
    bytes.starts_with(b"MZ")
}

/// Inspect a filesystem artifact (file or directory) and classify its [`ArtifactKind`]
/// using file structure and magic bytes (zero VM, zero `object` crate).
pub fn detect_artifact_kind(path: &Path) -> Result<ArtifactKind, ArtifactRoutingError> {
    let link_meta = std::fs::symlink_metadata(path).map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if link_meta.file_type().is_symlink() {
        return Err(ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symlink artifact",
            ),
        });
    }
    if link_meta.is_dir() {
        let pkg_json = path.join("package.json");
        match std::fs::symlink_metadata(&pkg_json) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ArtifactRoutingError::Io {
                    path: pkg_json,
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to follow symlink package.json",
                    ),
                });
            }
            Ok(meta) if meta.is_file() => return Ok(ArtifactKind::JsPackage),
            Ok(_) => {
                return Err(ArtifactRoutingError::Io {
                    path: pkg_json,
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "package.json is not a regular file",
                    ),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ArtifactRoutingError::Io {
                    path: pkg_json,
                    source,
                });
            }
        }
        return Err(ArtifactRoutingError::UnsupportedArtifact {
            path: path.to_path_buf(),
        });
    }
    if !link_meta.is_file() {
        return Err(ArtifactRoutingError::UnsupportedArtifact {
            path: path.to_path_buf(),
        });
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    if let Some(ref e) = ext
        && is_js_extension(e)
    {
        return Ok(ArtifactKind::JsPackage);
    }

    let mut file = open_regular_file_nofollow(path).map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut header = [0u8; MAX_PROBE_HEADER_BYTES];
    let n = file
        .read(&mut header)
        .map_err(|source| ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let _ = file.seek(SeekFrom::Start(0));

    detect_artifact_kind_from_bytes(path, &header[..n])
}

/// Classify an artifact directly from its magic/header bytes and path extension.
pub fn detect_artifact_kind_from_bytes(
    path: &Path,
    bytes: &[u8],
) -> Result<ArtifactKind, ArtifactRoutingError> {
    if bytes.starts_with(&WASM_COMPONENT_MAGIC) {
        return Ok(ArtifactKind::WasmComponent);
    }
    if bytes.starts_with(&CORE_WASM_MAGIC) {
        return Ok(ArtifactKind::CoreWasmModule);
    }
    if bytes.starts_with(b"\0asm") {
        return Err(ArtifactRoutingError::WasmDetection {
            path: path.to_path_buf(),
            message: "unrecognized Wasm binary version header".to_owned(),
        });
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    if let Some(ref e) = ext {
        if is_js_extension(e) {
            return Ok(ArtifactKind::JsPackage);
        }
        if is_native_extension(e) {
            return Ok(ArtifactKind::NativeCdylib);
        }
        if e == "wasm" {
            return Err(ArtifactRoutingError::WasmDetection {
                path: path.to_path_buf(),
                message: "file has .wasm extension but invalid Wasm magic bytes".to_owned(),
            });
        }
    }
    if has_native_magic(bytes) {
        return Ok(ArtifactKind::NativeCdylib);
    }
    Err(ArtifactRoutingError::UnsupportedArtifact {
        path: path.to_path_buf(),
    })
}

/// Verifies that a bundle manifest's declared `target` and `abi` match the detected binary
/// [`ArtifactKind`] (preventing target-spoofing attacks).
pub fn validate_bundle_target_matches_kind(
    target: &str,
    abi: &str,
    kind: ArtifactKind,
    path: &Path,
) -> Result<(), ArtifactRoutingError> {
    let target_lower = target.to_ascii_lowercase();
    let abi_lower = abi.to_ascii_lowercase();
    let expected_ok = match (target_lower.as_str(), abi_lower.as_str()) {
        ("wasm", "wasm-component-v1") => matches!(kind, ArtifactKind::WasmComponent),
        ("wasm", "core-wasm-v1") => matches!(kind, ArtifactKind::CoreWasmModule),
        ("native", "stabby-v1") => {
            matches!(
                kind,
                ArtifactKind::NativeCdylib | ArtifactKind::StabbyCdylib
            )
        }
        ("native", "c-abi-v1") => {
            matches!(kind, ArtifactKind::NativeCdylib | ArtifactKind::CAbiCdylib)
        }
        (t, _) if t.starts_with("js") || t.starts_with("node") || t.starts_with("v8") => {
            matches!(kind, ArtifactKind::JsPackage)
        }
        _ => false,
    };
    if !expected_ok {
        return Err(ArtifactRoutingError::Bundle(BundleRoutingError::Invalid(
            format!(
                "bundle target `{target}` / abi `{abi}` does not match detected artifact kind `{kind:?}` for `{}`",
                path.display()
            ),
        )));
    }
    Ok(())
}

/// Stages verified artifact bytes once into an exclusive `0o700` temp dir with a `0o500` file.
pub(crate) fn stage_verified_bytes_lease(
    bytes: &[u8],
    original_path: &Path,
) -> Result<Arc<StagedFileLease>, ArtifactRoutingError> {
    let ext = original_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or(std::env::consts::DLL_EXTENSION);
    let suffix = format!(".{ext}");
    stage_bytes_to_temp_file(bytes, "verified", "cordis-staged-", &suffix).map_err(|source| {
        ArtifactRoutingError::Io {
            path: std::env::temp_dir(),
            source,
        }
    })
}

/// Host-owned shared runtime environment injected into `UnifiedArtifactResolver`.
pub struct HostRuntimeEnv {
    permission_interner: Arc<PermissionPolicyInterner>,
    metrics: Arc<ExecutorMetrics>,
    default_preset: PermissionPreset,
    permission_config: RwLock<Option<PermissionStoreConfig>>,
}

type PermissionStoreConfig = (Arc<RwLock<HostPermissionStore>>, PathBuf);

impl HostRuntimeEnv {
    /// Creates a fail-closed default [`HostRuntimeEnv`] with `PermissionPreset::Restricted`.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            permission_interner: PermissionPolicyInterner::new(),
            metrics: Arc::new(ExecutorMetrics::new()),
            default_preset: PermissionPreset::Restricted,
            permission_config: RwLock::new(None),
        })
    }

    /// Returns the host-owned [`PermissionPolicyInterner`].
    #[must_use]
    pub fn permission_interner(&self) -> &Arc<PermissionPolicyInterner> {
        &self.permission_interner
    }

    /// Returns the host-owned [`ExecutorMetrics`].
    #[must_use]
    pub fn metrics(&self) -> &Arc<ExecutorMetrics> {
        &self.metrics
    }

    /// Returns the default fail-closed [`PermissionPreset`].
    #[must_use]
    pub const fn default_preset(&self) -> PermissionPreset {
        self.default_preset
    }

    /// Configures or replaces the host [`HostPermissionStore`] and container root.
    pub fn set_permission_store(
        &self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) {
        *self.permission_config.write() = Some((store, container_root.into()));
    }

    /// Returns the configured [`HostPermissionStore`] and container root, if any.
    #[must_use]
    pub fn permission_config(&self) -> Option<PermissionStoreConfig> {
        self.permission_config.read().clone()
    }

    /// Compiles a default fail-closed [`PluginAuthority`] interned in this host environment.
    #[must_use]
    pub fn default_restricted_authority(&self, plugin_id: &str) -> Arc<PluginAuthority> {
        let slot = self
            .permission_interner
            .intern(SharedPermissionRules::default());
        Arc::new(PluginAuthority::from_grant(PermissionGrant::from_slot(
            plugin_id, None, slot,
        )))
    }
}

type StaticFactoryFn =
    dyn Fn(PluginRequest<'_>) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>> + Send + Sync;

type JsArtifactHandlerFn = dyn Fn(&Path, PluginRequest<'_>) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>>
    + Send
    + Sync;

/// Zero-VM unified resolver routing declarative Loader entries to static Rust factories
/// or registered async [`RuntimeBackend`] implementations.
pub struct UnifiedArtifactResolver {
    static_factories: RwLock<HashMap<String, Arc<StaticFactoryFn>>>,
    artifact_paths: RwLock<HashMap<String, PathBuf>>,
    artifact_checkers: RwLock<HashMap<String, Arc<PermissionChecker>>>,
    artifact_plugin_ids: RwLock<HashMap<String, String>>,
    artifact_target_abis: RwLock<HashMap<String, (String, String)>>,
    artifact_wasm_extensions: RwLock<HashMap<String, WasmBundleExtension>>,
    artifact_staged_leases: RwLock<HashMap<String, Arc<StagedFileLease>>>,
    artifact_runtime_deps: RwLock<HashMap<String, cordis_bundle::runtime_store::RuntimeDeps>>,
    native_abi_table: Arc<NativeAbiTable>,
    backends: RwLock<BackendRegistry>,
    js_handler: RwLock<Option<Arc<JsArtifactHandlerFn>>>,
    bundle_policy: RwLock<BundleSelectionPolicy>,
    host_env: Arc<HostRuntimeEnv>,
}

impl UnifiedArtifactResolver {
    /// Returns the total live foreign plugin instances across all registered backends.
    #[must_use]
    pub fn live_foreign_count(&self) -> usize {
        self.backends.read().live_instance_count_all()
    }

    /// Returns the live foreign plugin instance count for `backend_id`.
    #[must_use]
    pub fn backend_live_instance_count(&self, backend_id: &str) -> usize {
        self.backends.read().live_instance_count_for(backend_id)
    }

    /// Construct a new zero-VM resolver with a default fail-closed [`HostRuntimeEnv`].
    pub fn new() -> Result<Self, ArtifactRoutingError> {
        Ok(Self::with_host_env(HostRuntimeEnv::new()))
    }

    /// Construct a new zero-VM resolver backed by an explicit host-owned [`HostRuntimeEnv`].
    #[must_use]
    pub fn with_host_env(host_env: Arc<HostRuntimeEnv>) -> Self {
        Self {
            static_factories: RwLock::new(HashMap::new()),
            artifact_paths: RwLock::new(HashMap::new()),
            artifact_checkers: RwLock::new(HashMap::new()),
            artifact_plugin_ids: RwLock::new(HashMap::new()),
            artifact_target_abis: RwLock::new(HashMap::new()),
            artifact_wasm_extensions: RwLock::new(HashMap::new()),
            artifact_staged_leases: RwLock::new(HashMap::new()),
            artifact_runtime_deps: RwLock::new(HashMap::new()),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            backends: RwLock::new(BackendRegistry::new()),
            js_handler: RwLock::new(None),
            bundle_policy: RwLock::new(BundleSelectionPolicy::PreferWasm),
            host_env,
        }
    }

    /// Register an async [`RuntimeBackend`] on this resolver.
    pub fn register_backend<B: RuntimeBackend>(&self, backend: B) {
        self.backends.write().register(backend);
    }

    /// Register a shared async [`RuntimeBackend`] handle on this resolver.
    pub fn register_backend_arc(&self, backend: Arc<dyn RuntimeBackend>) {
        self.backends.write().register_arc(backend);
    }

    /// Returns a snapshot clone of the registered [`BackendRegistry`].
    #[must_use]
    pub fn backend_registry(&self) -> BackendRegistry {
        self.backends.read().clone()
    }

    /// Return the shared host-owned [`HostRuntimeEnv`].
    #[must_use]
    pub fn host_env(&self) -> &Arc<HostRuntimeEnv> {
        &self.host_env
    }

    /// Return the host-owned [`PermissionPolicyInterner`].
    #[must_use]
    pub fn permission_interner(&self) -> &Arc<PermissionPolicyInterner> {
        self.host_env.permission_interner()
    }

    /// Return the host-owned [`ExecutorMetrics`].
    #[must_use]
    pub fn executor_metrics(&self) -> &Arc<ExecutorMetrics> {
        self.host_env.metrics()
    }

    /// Override the multi-target `cordis.bundle.json` selection preference.
    #[must_use]
    pub fn with_bundle_policy(self, policy: BundleSelectionPolicy) -> Self {
        self.set_bundle_policy(policy);
        self
    }

    /// Updates the multi-target `cordis.bundle.json` selection preference in place.
    pub fn set_bundle_policy(&self, policy: BundleSelectionPolicy) {
        *self.bundle_policy.write() = policy;
    }

    /// Returns the active bundle selection policy.
    #[must_use]
    pub fn bundle_policy(&self) -> BundleSelectionPolicy {
        *self.bundle_policy.read()
    }

    /// Attach a [`HostPermissionStore`] and container root.
    #[must_use]
    pub fn with_permission_store(
        self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) -> Self {
        self.set_permission_store(store, container_root);
        self
    }

    /// Updates the attached [`HostPermissionStore`] and container root in place.
    pub fn set_permission_store(
        &self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) {
        self.host_env.set_permission_store(store, container_root);
    }

    /// Register a statically compiled Rust plugin factory under `key`.
    pub fn register_static<F, E>(&self, key: impl Into<String>, factory: F)
    where
        F: Fn(PluginRequest<'_>) -> Result<PreparedPlugin, E> + Send + Sync + 'static,
        E: Error + Send + Sync + 'static,
    {
        self.static_factories.write().insert(
            key.into(),
            Arc::new(move |req| {
                factory(req).map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)
            }),
        );
    }

    /// Map a logical Loader resolve `key` to an artifact path.
    pub fn register_artifact_path(&self, key: impl Into<String>, path: impl AsRef<Path>) {
        self.artifact_paths
            .write()
            .insert(key.into(), path.as_ref().to_path_buf());
    }

    /// Removes a previously registered artifact path mapping for `key`.
    pub(crate) fn unregister_artifact_path(&self, key: &str) {
        self.artifact_paths.write().remove(key);
    }

    pub(crate) fn register_permission_checker(
        &self,
        key: impl Into<String>,
        checker: Option<Arc<PermissionChecker>>,
    ) {
        let key = key.into();
        let mut map = self.artifact_checkers.write();
        match checker {
            Some(c) => {
                map.insert(key, c);
            }
            None => {
                map.remove(&key);
            }
        }
    }

    pub(crate) fn register_plugin_id(&self, key: impl Into<String>, plugin_id: Option<String>) {
        let key = key.into();
        let mut map = self.artifact_plugin_ids.write();
        match plugin_id {
            Some(id) => {
                map.insert(key, id);
            }
            None => {
                map.remove(&key);
            }
        }
    }

    pub(crate) fn register_target_abi(&self, key: impl Into<String>, target_abi: (String, String)) {
        self.artifact_target_abis
            .write()
            .insert(key.into(), target_abi);
    }

    pub(crate) fn unregister_target_abi(&self, key: &str) {
        self.artifact_target_abis.write().remove(key);
    }

    /// Register or clear a parsed [`WasmBundleExtension`] for `key`.
    pub fn register_wasm_extension(&self, key: &str, ext: Option<WasmBundleExtension>) {
        let mut map = self.artifact_wasm_extensions.write();
        match ext {
            Some(ext) => {
                map.insert(key.to_owned(), ext);
            }
            None => {
                map.remove(key);
            }
        }
    }

    pub(crate) fn register_staged_lease(&self, key: &str, lease: Option<Arc<StagedFileLease>>) {
        let mut map = self.artifact_staged_leases.write();
        match lease {
            Some(lease) => {
                map.insert(key.to_owned(), lease);
            }
            None => {
                map.remove(key);
            }
        }
    }

    pub(crate) fn register_runtime_deps(
        &self,
        key: &str,
        deps: Option<cordis_bundle::runtime_store::RuntimeDeps>,
    ) {
        let mut map = self.artifact_runtime_deps.write();
        match deps {
            Some(deps) => {
                map.insert(key.to_owned(), deps);
            }
            None => {
                map.remove(key);
            }
        }
    }

    /// Register a synchronous custom JS/TS artifact handler.
    pub fn register_js_handler<F, E>(&self, handler: F)
    where
        F: Fn(&Path, PluginRequest<'_>) -> Result<PreparedPlugin, E> + Send + Sync + 'static,
        E: Error + Send + Sync + 'static,
    {
        *self.js_handler.write() = Some(Arc::new(move |path, req| {
            handler(path, req).map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)
        }));
    }

    /// Return the shared zero-serialization [`NativeAbiTable`].
    #[must_use]
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }

    fn resolve_artifact_path(&self, request: &PluginRequest<'_>) -> Option<PathBuf> {
        let key = request.resolve_key();
        if let Some(mapped) = self.artifact_paths.read().get(key) {
            return Some(mapped.clone());
        }
        if let Some(path_str) = request
            .config()
            .get("artifact")
            .or_else(|| request.config().get("path"))
            .and_then(|v| v.as_str())
        {
            return Some(PathBuf::from(path_str));
        }
        let direct = Path::new(key);
        if direct.exists() {
            return Some(direct.to_path_buf());
        }
        None
    }

    /// Validates and builds a [`cordis_core::InjectSpec`] from declarative [`InjectEntry`] items.
    pub fn try_build_inject_spec(
        entries: &[InjectEntry],
    ) -> Result<InjectSpec, ArtifactRoutingError> {
        let mut spec = InjectSpec::none();
        for entry in entries {
            let name = match entry {
                InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                    name.as_str()
                }
            };
            if name.trim().is_empty() || name.contains('\0') {
                return Err(ArtifactRoutingError::InvalidInject {
                    reason: format!(
                        "inject service name `{name}` must be non-empty and contain no NUL bytes"
                    ),
                });
            }
            spec = spec.require(name.to_owned());
        }
        Ok(spec)
    }

    /// Matches a backend for `(display_path, target_abi, header_bytes)` from `self.backends`.
    pub(crate) fn match_backend_for_probe(
        &self,
        display_path: &Path,
        target_abi: Option<(&str, &str)>,
        header_bytes: &[u8],
    ) -> Option<(Arc<dyn RuntimeBackend>, BackendCapabilities)> {
        let ext = display_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        let probe = ArtifactProbe {
            display_path: Some(display_path),
            extension: ext.as_deref(),
            target_abi,
            header_bytes,
        };
        let registry = self.backends.read();
        let backend = if let Some((target, abi)) = target_abi {
            registry
                .match_bundle_target(target, abi)
                .or_else(|| registry.match_probe(&probe))
        } else {
            registry.match_probe(&probe)
        }?;
        let caps = backend.capabilities();
        Some((Arc::clone(backend), caps))
    }

    /// Asynchronously resolves a plugin request via static factory, registered [`RuntimeBackend`],
    /// or fallback JS handler (single disk staging via [`StagedFileLease`] when requested).
    pub async fn resolve_with_backends(
        &self,
        request: PluginRequest<'_>,
    ) -> Result<Option<PreparedPlugin>, ArtifactRoutingError> {
        let key = request.resolve_key().to_owned();

        // 1. Static factory takes precedence.
        let factory = self.static_factories.read().get(&key).cloned();
        if let Some(factory) = factory {
            let prepared = factory(request).map_err(|err| ArtifactRoutingError::StaticFactory {
                key,
                message: err.to_string(),
            })?;
            return Ok(Some(prepared));
        }

        // 2. Locate artifact path.
        let Some(raw_path) = self.resolve_artifact_path(&request) else {
            return Ok(None);
        };

        // Validate declarative inject specification early.
        let _ = Self::try_build_inject_spec(request.inject())?;

        // 3. Unwrap `cordis.bundle.json` (or bundle directory), compiling host permission grants
        //    when a permission store is configured.
        let mut compiled_checker = self.artifact_checkers.read().get(&key).cloned();
        let mut verified_bytes: Option<Vec<u8>> = None;
        let mut file_stamp: Option<cordis_bundle::FileStamp> = None;
        let selected_target_abi: Option<(String, String)>;
        let mut bundle_plugin_id: Option<String> = None;
        let selected_runtime_deps: Option<cordis_bundle::runtime_store::RuntimeDeps>;
        let selected_wasm_ext: Option<WasmBundleExtension>;

        let bundle_policy = *self.bundle_policy.read();
        let (permission_store, container_root) = match self.host_env.permission_config() {
            Some((store, root)) => (Some(store), Some(root)),
            None => (None, None),
        };

        let artifact_path = if let Some(bundle_file) = locate_bundle_file(&raw_path) {
            let bundle_dir = bundle_file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let bundle = HostBundleManifest::from_file(&bundle_file)?;
            let selected = bundle.select_artifact(bundle_dir, bundle_policy)?;
            if let (Some(store), Some(c_root)) = (&permission_store, &container_root) {
                compiled_checker = Some(prepare_container_and_checker_with_interner(
                    store,
                    self.host_env.permission_interner(),
                    c_root,
                    &bundle.plugin_id,
                    &bundle.permissions,
                )?);
            }
            bundle_plugin_id = Some(bundle.plugin_id);
            selected_runtime_deps = selected.artifact.runtime_deps.clone();
            selected_target_abi = Some((selected.artifact.target, selected.artifact.abi));
            selected_wasm_ext = selected.wasm_extension;
            verified_bytes = Some(selected.bytes);
            selected.resolved_path
        } else {
            selected_target_abi = self.artifact_target_abis.read().get(&key).cloned();
            selected_wasm_ext = self.artifact_wasm_extensions.read().get(&key).cloned();
            selected_runtime_deps = self.artifact_runtime_deps.read().get(&key).cloned();
            raw_path
        };

        // Validate config JSON serializability consistently across all backends.
        let _ = serde_json::to_vec(request.config()).map_err(|source| {
            ArtifactRoutingError::ConfigSerialize {
                key: key.clone(),
                source,
            }
        })?;

        let registered_plugin_id = self.artifact_plugin_ids.read().get(&key).cloned();
        let effective_id = bundle_plugin_id
            .as_deref()
            .or(registered_plugin_id.as_deref())
            .unwrap_or(&key);

        // 4. Read regular file bytes + `O_NOFOLLOW` `FileStamp` when not already read by bundle selection.
        let is_dir = verified_bytes.is_none() && artifact_path.is_dir();
        if verified_bytes.is_none() && !is_dir {
            let (bytes, stamp) = safe_fs::read_regular_file_bounded_with_stamp(
                &artifact_path,
                MAX_BUNDLE_ARTIFACT_BYTES,
                safe_fs::SymlinkPolicy::NoFollow,
            )
            .map_err(|err| match err {
                safe_fs::SafeFsError::Io { path, source } => {
                    ArtifactRoutingError::Io { path, source }
                }
                other => ArtifactRoutingError::Io {
                    path: artifact_path.clone(),
                    source: std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
                },
            })?;
            verified_bytes = Some(bytes);
            file_stamp = stamp;
        }

        let header: &[u8] = verified_bytes
            .as_deref()
            .map_or(&[], |b| &b[..b.len().min(MAX_PROBE_HEADER_BYTES)]);

        let target_abi_ref = selected_target_abi
            .as_ref()
            .map(|(t, a)| (t.as_str(), a.as_str()));

        if let Some((target, abi)) = target_abi_ref {
            let kind = if is_dir {
                detect_artifact_kind(&artifact_path)?
            } else {
                detect_artifact_kind_from_bytes(&artifact_path, header)?
            };
            validate_bundle_target_matches_kind(target, abi, kind, &artifact_path)?;
        }

        // 5. Route to matching registered `RuntimeBackend`.
        if let Some((backend, caps)) =
            self.match_backend_for_probe(&artifact_path, target_abi_ref, header)
        {
            if let Some((target, abi)) = target_abi_ref
                && !backend.supports_bundle_target(target, abi)
            {
                return Err(ArtifactRoutingError::BackendLoad {
                    backend_id: backend.backend_id(),
                    path: artifact_path,
                    source: BackendLoadError::AbiMismatch {
                        backend: backend.backend_id(),
                        detail: format!("unsupported bundle target `{target}` / abi `{abi}`"),
                    },
                });
            }

            if caps.sandboxing == SandboxLevel::UnsandboxedNative {
                ensure_native_load_allowed_for(
                    permission_store.as_ref(),
                    compiled_checker.as_deref(),
                    effective_id,
                    &artifact_path,
                )?;
            }

            let compiled_checker = ensure_default_checker(
                compiled_checker,
                permission_store.as_ref(),
                self.host_env.permission_interner(),
                container_root.as_deref(),
                effective_id,
            )?;
            let authority = compiled_checker
                .map(|checker| Arc::new(PluginAuthority::new(checker)))
                .unwrap_or_else(|| self.host_env.default_restricted_authority(effective_id));

            let pre_staged_lease = self.artifact_staged_leases.read().get(&key).cloned();
            let staged_lease = if let Some(existing) = pre_staged_lease {
                Some(existing)
            } else if caps.requires_staged_lease {
                let bytes =
                    verified_bytes
                        .as_deref()
                        .ok_or_else(|| ArtifactRoutingError::BackendLoad {
                            backend_id: backend.backend_id(),
                            path: artifact_path.clone(),
                            source: BackendLoadError::InvalidArtifact {
                                backend: backend.backend_id(),
                                detail:
                                    "directory artifact cannot be staged as a single file lease"
                                        .to_owned(),
                            },
                        })?;
                Some(stage_verified_bytes_lease(bytes, &artifact_path)?)
            } else {
                None
            };

            let load_req = BackendLoadRequest {
                logical_key: &key,
                plugin_id: Some(effective_id),
                display_path: Some(&artifact_path),
                staged_lease,
                file_stamp,
                verified_bytes: verified_bytes.as_deref(),
                target_abi: target_abi_ref,
                wasm_extension: selected_wasm_ext.as_ref(),
                config: request.config().clone(),
                inject: request.inject(),
                authority,
                runtime_deps: selected_runtime_deps.as_ref(),
                native_abi_table: &self.native_abi_table,
                container_root: container_root.as_deref(),
            };
            let prepared = backend.prepare(load_req).await.map_err(|source| {
                ArtifactRoutingError::BackendLoad {
                    backend_id: backend.backend_id(),
                    path: artifact_path.clone(),
                    source,
                }
            })?;
            return Ok(Some(prepared));
        }

        // Fallback to sync JS handler when registered.
        let kind = if is_dir {
            detect_artifact_kind(&artifact_path)?
        } else {
            detect_artifact_kind_from_bytes(&artifact_path, header)?
        };
        if matches!(kind, ArtifactKind::JsPackage) {
            let js_handler = self.js_handler.read().clone();
            if let Some(handler) = js_handler {
                let prepared = handler(&artifact_path, request).map_err(|err| {
                    ArtifactRoutingError::JsLoad {
                        path: artifact_path,
                        message: err.to_string(),
                    }
                })?;
                return Ok(Some(prepared));
            }
        }

        Err(ArtifactRoutingError::BackendUnavailable {
            path: artifact_path,
            reason: format!("no registered backend supports artifact kind `{kind:?}`"),
        })
    }
}

impl PluginResolver for UnifiedArtifactResolver {
    type Error = ArtifactRoutingError;

    fn resolve(&self, request: PluginRequest<'_>) -> Result<Option<PreparedPlugin>, Self::Error> {
        let key = request.resolve_key().to_owned();

        // 1. Static Rust factory takes precedence.
        let factory = self.static_factories.read().get(&key).cloned();
        if let Some(factory) = factory {
            let prepared = factory(request).map_err(|err| ArtifactRoutingError::StaticFactory {
                key,
                message: err.to_string(),
            })?;
            return Ok(Some(prepared));
        }

        // 2. Locate dynamic artifact path.
        let Some(raw_path) = self.resolve_artifact_path(&request) else {
            return Ok(None);
        };

        let kind = detect_artifact_kind(&raw_path)?;
        if matches!(kind, ArtifactKind::JsPackage) {
            let js_handler = self.js_handler.read().clone();
            if let Some(handler) = js_handler {
                let prepared =
                    handler(&raw_path, request).map_err(|err| ArtifactRoutingError::JsLoad {
                        path: raw_path,
                        message: err.to_string(),
                    })?;
                return Ok(Some(prepared));
            }
        }

        Err(ArtifactRoutingError::AsyncBackendRequired { path: raw_path })
    }
}

/// Validates `plugin_id` internally and creates confined (`O_NOFOLLOW`, `0o700`) per-plugin
/// container directories (`data`, `cache`, `tmp`) under `container_root/<plugin_id>`.
pub(crate) fn prepare_container_dirs(
    container_root: &Path,
    plugin_id: &str,
) -> Result<ContainerDirs, (PathBuf, std::io::Error)> {
    validate_plugin_id(plugin_id).map_err(|reason| {
        (
            container_root.to_path_buf(),
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid plugin_id `{plugin_id}`: {reason}"),
            ),
        )
    })?;
    let plugin_seg = SafeRelPath::parse(plugin_id).map_err(|err| {
        (
            container_root.to_path_buf(),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()),
        )
    })?;
    if plugin_seg.as_path().components().count() != 1 {
        return Err((
            container_root.to_path_buf(),
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("plugin_id `{plugin_id}` must be a single path segment"),
            ),
        ));
    }
    safe_fs::ensure_private_dir(container_root)
        .map_err(|source| (container_root.to_path_buf(), source))?;
    let mk_sub = |sub: &str| -> Result<PathBuf, (PathBuf, std::io::Error)> {
        let rel = SafeRelPath::parse(&format!("{plugin_id}/{sub}")).map_err(|err| {
            (
                container_root.to_path_buf(),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()),
            )
        })?;
        safe_fs::mkdir_confined(container_root, &rel).map_err(|err| match err {
            safe_fs::SafeFsError::Io { path, source } => (path, source),
            other => (
                container_root.join(plugin_id).join(sub),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, other.to_string()),
            ),
        })
    };
    Ok(ContainerDirs {
        data_dir: mk_sub("data")?,
        cache_dir: mk_sub("cache")?,
        tmp_dir: mk_sub("tmp")?,
    })
}

/// Validates `plugin_id`, creates its confined container directories, and compiles a
/// [`PermissionChecker`] from `store` and `entitlements`.
pub(crate) fn prepare_container_and_checker(
    store: &RwLock<HostPermissionStore>,
    container_root: &Path,
    plugin_id: &str,
    entitlements: &cordis_permissions_contract::PermissionEntitlements,
) -> Result<Arc<PermissionChecker>, ArtifactRoutingError> {
    validate_plugin_id(plugin_id).map_err(|reason| {
        ArtifactRoutingError::Permission(PermissionHostError::Compile(
            cordis_permissions::PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            },
        ))
    })?;
    let dirs = prepare_container_dirs(container_root, plugin_id)
        .map_err(|(path, source)| ArtifactRoutingError::Io { path, source })?;
    let checker = store
        .read()
        .compile_checker(plugin_id, entitlements, Some(dirs))?;
    Ok(Arc::new(checker))
}

pub(crate) fn locate_bundle_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() && path.file_name().and_then(|n| n.to_str()) == Some("cordis.bundle.json") {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        let candidate = path.join("cordis.bundle.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn prepare_container_and_checker_with_interner(
    store: &RwLock<HostPermissionStore>,
    interner: &Arc<PermissionPolicyInterner>,
    container_root: &Path,
    plugin_id: &str,
    entitlements: &cordis_permissions_contract::PermissionEntitlements,
) -> Result<Arc<PermissionChecker>, ArtifactRoutingError> {
    validate_plugin_id(plugin_id).map_err(|reason| {
        ArtifactRoutingError::Permission(PermissionHostError::Compile(
            cordis_permissions::PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            },
        ))
    })?;
    let dirs = prepare_container_dirs(container_root, plugin_id)
        .map_err(|(path, source)| ArtifactRoutingError::Io { path, source })?;
    let authority =
        store
            .read()
            .compile_authority(interner, plugin_id, entitlements, Some(dirs))?;
    Ok(Arc::clone(authority.checker_arc()))
}

pub(crate) fn ensure_default_checker(
    compiled_checker: Option<Arc<PermissionChecker>>,
    permission_store: Option<&Arc<RwLock<HostPermissionStore>>>,
    interner: &Arc<PermissionPolicyInterner>,
    container_root: Option<&Path>,
    effective_id: &str,
) -> Result<Option<Arc<PermissionChecker>>, ArtifactRoutingError> {
    if compiled_checker.is_some() {
        return Ok(compiled_checker);
    }
    if let (Some(store), Some(container_root)) = (permission_store, container_root) {
        let default_entitlements = cordis_permissions_contract::PermissionEntitlements::default();
        return Ok(Some(prepare_container_and_checker_with_interner(
            store,
            interner,
            container_root,
            effective_id,
            &default_entitlements,
        )?));
    }
    Ok(None)
}
