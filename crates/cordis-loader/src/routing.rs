//! Unified polyglot artifact detection and executor routing for [`crate::LoadPlan`].
//!
//! [`UnifiedArtifactResolver`] implements [`crate::PluginResolver`] to route
//! declarative Loader entries automatically across:
//! - static Rust plugin factories (`StaticFactory`),
//! - native `stabby` `cdylib` shared libraries (`StabbyCdylib`),
//! - minimal `extern "C"` native shared libraries (`CAbiCdylib`),
//! - Wasm Components targeting `cordis:plugin@0.2.0` (`WasmComponent`),
//! - C-symbol Core Wasm modules targeting `c_abi_v1` (`CoreWasmModule`), and
//! - JS/V8 packages via an injectable handler (`JsPackage`).

use std::collections::HashMap;
use std::error::Error;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_core::{InjectSpec, Plugin, PreparedPlugin};
use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CAbiUnloadPolicy, CodecId, NativeAbiTable, StabbyExecutor,
    StabbyUnloadPolicy, WasmArtifactKind, WasmComponentDefinition, WasmtimeExecutor,
    detect_wasm_artifact_kind,
};
use cordis_permissions::PermissionChecker;
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::stabby_v1;
use cordis_plugin_sdk::permissions::ContainerDirs;
use object::{Object, ObjectSymbol};
use parking_lot::RwLock;
use thiserror::Error;

use crate::bundle_routing::{
    BundleRoutingError, BundleSelectionPolicy, HostBundleManifest, open_regular_file_nofollow,
};
use crate::permissions_host::{
    HostPermissionStore, PermissionHostError, ensure_native_load_allowed,
};
use crate::plan::InjectEntry;
use crate::resolver::{PluginRequest, PluginResolver};

/// Detected execution lane for a plugin artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArtifactKind {
    /// In-process statically compiled Rust plugin factory.
    StaticFactory,
    /// Native Rust `cdylib` verified by `stabby` runtime ABI canaries.
    StabbyCdylib,
    /// Native non-Rust `cdylib` implementing the minimal `extern "C"` ABI.
    CAbiCdylib,
    /// Wasm Component (`\0asm\x0d\x00\x01\x00`) targeting `cordis:plugin@0.2.0`.
    WasmComponent,
    /// Core Wasm module (`\0asm\x01\x00\x00\x00`) implementing `c_abi_v1`.
    CoreWasmModule,
    /// JavaScript / V8 package (`.js`, `.mjs`, `.cjs`, or `package.json` dir).
    JsPackage,
}

/// Structured error returned by [`detect_artifact_kind`] or
/// [`UnifiedArtifactResolver`].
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
    /// Native shared library did not export a recognized Cordis ABI symbol.
    #[error("native library `{path}` exports neither stabby nor extern \"C\" Cordis entry symbols")]
    UnknownNativeAbi {
        /// Shared library path.
        path: PathBuf,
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
    /// Creating or loading through `StabbyExecutor` failed.
    #[error("stabby plugin load failed for `{path}`: {message}")]
    StabbyLoad {
        /// Shared library path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Loading through `CAbiExecutor` failed.
    #[error("C ABI plugin load failed for `{path}`: {message}")]
    CAbiLoad {
        /// Shared library path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Loading through `WasmtimeExecutor` failed.
    #[error("Wasm plugin load failed for `{path}`: {message}")]
    WasmLoad {
        /// Wasm file path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Initializing the shared Wasmtime engine failed.
    #[error("failed to initialize Wasmtime executor: {message}")]
    WasmEngineInit {
        /// Diagnostic message.
        message: String,
    },
    /// Encountered a JS package without a registered JS/V8 artifact handler.
    #[error("no JS/V8 handler registered for JS artifact `{path}`")]
    JsHandlerMissing {
        /// JS artifact path.
        path: PathBuf,
    },
    /// The registered JS/V8 artifact handler returned an error.
    #[error("JS plugin load failed for `{path}`: {message}")]
    JsLoad {
        /// JS artifact path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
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

/// Inspect a filesystem artifact (file or directory) and classify its
/// [`ArtifactKind`] using file structure, magic bytes, and exported native
/// symbols.
pub fn detect_artifact_kind(path: &Path) -> Result<ArtifactKind, ArtifactRoutingError> {
    if !path.exists() {
        return Err(ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("artifact not found: {}", path.display()),
            ),
        });
    }

    if path.is_dir() {
        if path.join("package.json").is_file() {
            return Ok(ArtifactKind::JsPackage);
        }
        return Err(ArtifactRoutingError::UnsupportedArtifact {
            path: path.to_path_buf(),
        });
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    let mut header = [0u8; 8];
    let mut file = open_regular_file_nofollow(path).map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(ArtifactRoutingError::UnsupportedArtifact {
            path: path.to_path_buf(),
        });
    }
    let mut read_len = 0usize;
    while read_len < header.len() {
        let n = file.read(&mut header[read_len..]).map_err(|source| ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        read_len += n;
    }

    // 1. Check Wasm magic (`\0asm`) before any extension-based fallback.
    if read_len >= 4 && &header[..4] == b"\0asm" {
        let kind = detect_wasm_artifact_kind(&header[..read_len]).map_err(|err| {
            ArtifactRoutingError::WasmDetection {
                path: path.to_path_buf(),
                message: err.to_string(),
            }
        })?;
        return Ok(match kind {
            WasmArtifactKind::Component => ArtifactKind::WasmComponent,
            WasmArtifactKind::CoreModule => ArtifactKind::CoreWasmModule,
        });
    }

    // 2. Check native binary magic or native library extension (verifying 0xCAFEBABE via `object`).
    let is_native_ext = matches!(ext.as_deref(), Some("so" | "dylib" | "dll"));
    if is_native_ext || is_native_binary_magic(&header[..read_len]) {
        return probe_native_library_kind(path);
    }

    // 3. Fall back to JS extension matching only after binary magic checks.
    if matches!(ext.as_deref(), Some("js" | "mjs" | "cjs")) {
        return Ok(ArtifactKind::JsPackage);
    }

    Err(ArtifactRoutingError::UnsupportedArtifact {
        path: path.to_path_buf(),
    })
}

fn is_native_binary_magic(bytes: &[u8]) -> bool {
    if bytes.len() >= 4 {
        let m = &bytes[..4];
        if m == b"\x7fELF"
            || m == [0xfe, 0xed, 0xfa, 0xce]
            || m == [0xfe, 0xed, 0xfa, 0xcf]
            || m == [0xce, 0xfa, 0xed, 0xfe]
            || m == [0xcf, 0xfa, 0xed, 0xfe]
            || m == [0xca, 0xfe, 0xba, 0xbe]
            || m == [0xca, 0xfe, 0xba, 0xbf]
            || m == [0xbe, 0xba, 0xfe, 0xca]
            || m == [0xbf, 0xba, 0xfe, 0xca]
        {
            return true;
        }
    }
    bytes.len() >= 2 && &bytes[..2] == b"MZ"
}

/// Classify an artifact directly from already-verified in-memory bytes (avoiding TOCTOU re-reads).
pub fn detect_artifact_kind_from_bytes(
    path_hint: &Path,
    bytes: &[u8],
) -> Result<ArtifactKind, ArtifactRoutingError> {
    let ext = path_hint
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    // 1. Check Wasm magic (`\0asm`) before any extension-based fallback.
    if bytes.len() >= 4 && &bytes[..4] == b"\0asm" {
        let kind = detect_wasm_artifact_kind(bytes).map_err(|err| {
            ArtifactRoutingError::WasmDetection {
                path: path_hint.to_path_buf(),
                message: err.to_string(),
            }
        })?;
        return Ok(match kind {
            WasmArtifactKind::Component => ArtifactKind::WasmComponent,
            WasmArtifactKind::CoreModule => ArtifactKind::CoreWasmModule,
        });
    }

    // 2. Check native binary magic or native library extension (verifying 0xCAFEBABE via `object`).
    let is_native_ext = matches!(ext.as_deref(), Some("so" | "dylib" | "dll"));
    if is_native_ext || is_native_binary_magic(bytes) {
        return probe_native_library_kind_bytes(path_hint, bytes);
    }

    // 3. Fall back to JS extension matching only after binary magic checks.
    if matches!(ext.as_deref(), Some("js" | "mjs" | "cjs")) {
        return Ok(ArtifactKind::JsPackage);
    }

    Err(ArtifactRoutingError::UnsupportedArtifact {
        path: path_hint.to_path_buf(),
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
        ("native", "stabby-v1") => matches!(kind, ArtifactKind::StabbyCdylib),
        ("native", "c-abi-v1") => matches!(kind, ArtifactKind::CAbiCdylib),
        (t, _) if t.starts_with("js") || t.starts_with("node") || t.starts_with("v8") => {
            matches!(kind, ArtifactKind::JsPackage)
        }
        _ => false,
    };
    if !expected_ok {
        return Err(ArtifactRoutingError::Bundle(
            BundleRoutingError::Invalid(format!(
                "bundle target `{target}` / abi `{abi}` does not match detected artifact kind `{kind:?}` for `{}`",
                path.display()
            )),
        ));
    }
    Ok(())
}

/// RAII guard for a SHA-256-verified native shared library staged in an
/// exclusive `0o700` temporary directory via `tempfile::TempDir`.
/// Automatically deletes both the file and directory on drop if loading fails.
pub(crate) struct StagedNativeArtifact {
    dir: tempfile::TempDir,
    path: PathBuf,
}

impl StagedNativeArtifact {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn into_temp_dir(self) -> tempfile::TempDir {
        self.dir
    }
}

pub(crate) fn stage_verified_native_bytes(
    bytes: &[u8],
    original_path: &Path,
) -> Result<StagedNativeArtifact, ArtifactRoutingError> {
    use std::io::Write as _;

    let dir = tempfile::Builder::new()
        .prefix("cordis-verified-native-")
        .tempdir()
        .map_err(|source| ArtifactRoutingError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
    let ext = original_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("so");
    let staged_path = dir.path().join(format!("verified.{ext}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&staged_path)
        .map_err(|source| ArtifactRoutingError::Io {
            path: staged_path.clone(),
            source,
        })?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|source| ArtifactRoutingError::Io {
            path: staged_path.clone(),
            source,
        })?;
    Ok(StagedNativeArtifact {
        dir,
        path: staged_path,
    })
}

const MAX_NATIVE_PROBE_BYTES: u64 = 256 * 1024 * 1024;

fn probe_native_library_kind(path: &Path) -> Result<ArtifactKind, ArtifactRoutingError> {
    // Parse exported symbols statically via `object` without calling `dlopen` / `dlclose`,
    // so untrusted guest `.init_array` constructors never execute during classification and
    // OS dynamic-loader mappings are never prematurely unloaded.
    let file = open_regular_file_nofollow(path).map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() || meta.len() > MAX_NATIVE_PROBE_BYTES {
        return Err(ArtifactRoutingError::CAbiLoad {
            path: path.to_path_buf(),
            message: format!(
                "native artifact is not a regular file or exceeds {MAX_NATIVE_PROBE_BYTES} bytes"
            ),
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_NATIVE_PROBE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_NATIVE_PROBE_BYTES {
        return Err(ArtifactRoutingError::CAbiLoad {
            path: path.to_path_buf(),
            message: format!("native artifact exceeds {MAX_NATIVE_PROBE_BYTES} bytes"),
        });
    }
    probe_native_library_kind_bytes(path, &bytes)
}

fn probe_native_library_kind_bytes(
    path: &Path,
    bytes: &[u8],
) -> Result<ArtifactKind, ArtifactRoutingError> {
    // `object::File::parse` validates ELF/Mach-O/PE headers and rejects non-Mach-O files that
    // happen to share the `0xCAFEBABE` prefix (e.g. Java `.class` bytecode).
    let file = object::File::parse(bytes).map_err(|err| ArtifactRoutingError::CAbiLoad {
        path: path.to_path_buf(),
        message: format!("failed to parse native binary headers: {err}"),
    })?;

    let stabby_sym = std::str::from_utf8(stabby_v1::ENTRY_SYMBOL).unwrap_or("");
    let c_abi_sym = c_abi_v1::SYMBOL_ENTRY;
    let matches_symbol = |raw: &str, target: &str| {
        raw == target || raw.strip_prefix('_') == Some(target)
    };

    let mut has_stabby = false;
    let mut has_c_abi = false;

    if let Ok(exports) = file.exports() {
        for export in exports {
            if let Ok(name) = std::str::from_utf8(export.name()) {
                if matches_symbol(name, stabby_sym) {
                    has_stabby = true;
                } else if matches_symbol(name, c_abi_sym) {
                    has_c_abi = true;
                }
            }
        }
    }
    if !has_stabby && !has_c_abi {
        for sym in file.dynamic_symbols().chain(file.symbols()) {
            if !sym.is_definition() || !sym.is_global() {
                continue;
            }
            if let Ok(name) = sym.name() {
                if matches_symbol(name, stabby_sym) {
                    has_stabby = true;
                } else if matches_symbol(name, c_abi_sym) {
                    has_c_abi = true;
                }
            }
        }
    }

    if has_stabby {
        return Ok(ArtifactKind::StabbyCdylib);
    }
    if has_c_abi {
        return Ok(ArtifactKind::CAbiCdylib);
    }

    Err(ArtifactRoutingError::UnknownNativeAbi {
        path: path.to_path_buf(),
    })
}

type StaticFactoryFn =
    dyn Fn(PluginRequest<'_>) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>> + Send + Sync;
type JsArtifactHandlerFn = dyn Fn(&Path, PluginRequest<'_>) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>>
    + Send
    + Sync;

/// Unified [`PluginResolver`] that routes declarative Loader plan entries to
/// static Rust factories, `StabbyExecutor`, `CAbiExecutor`, `WasmtimeExecutor`
/// (both Wasm Components and Core Wasm modules), and an optional JS/V8 handler.
pub struct UnifiedArtifactResolver {
    static_factories: RwLock<HashMap<String, Arc<StaticFactoryFn>>>,
    artifact_paths: RwLock<HashMap<String, PathBuf>>,
    artifact_checkers: RwLock<HashMap<String, Arc<PermissionChecker>>>,
    native_abi_table: Arc<NativeAbiTable>,
    c_abi_executor: Arc<CAbiExecutor>,
    wasm_executor: Arc<WasmtimeExecutor>,
    js_handler: RwLock<Option<Arc<JsArtifactHandlerFn>>>,
    stabby_unload_policy: StabbyUnloadPolicy,
    c_abi_unload_policy: CAbiUnloadPolicy,
    bundle_policy: RwLock<BundleSelectionPolicy>,
    permission_store: RwLock<Option<Arc<RwLock<HostPermissionStore>>>>,
    container_root: RwLock<Option<PathBuf>>,
    staged_native_dirs: parking_lot::Mutex<HashMap<String, (PathBuf, tempfile::TempDir)>>,
}

impl UnifiedArtifactResolver {
    /// Construct a new unified resolver with shared `NativeAbiTable`,
    /// `CAbiExecutor`, and `WasmtimeExecutor` instances.
    pub fn new() -> Result<Self, ArtifactRoutingError> {
        let wasm_executor = WasmtimeExecutor::new().map_err(|err| {
            ArtifactRoutingError::WasmEngineInit {
                message: err.to_string(),
            }
        })?;
        Ok(Self {
            static_factories: RwLock::new(HashMap::new()),
            artifact_paths: RwLock::new(HashMap::new()),
            artifact_checkers: RwLock::new(HashMap::new()),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            c_abi_executor: Arc::new(CAbiExecutor::new()),
            wasm_executor: Arc::new(wasm_executor),
            js_handler: RwLock::new(None),
            stabby_unload_policy: StabbyUnloadPolicy::RetainMapping,
            c_abi_unload_policy: CAbiUnloadPolicy::RetainMapping,
            bundle_policy: RwLock::new(BundleSelectionPolicy::PreferWasm),
            permission_store: RwLock::new(None),
            container_root: RwLock::new(None),
            staged_native_dirs: parking_lot::Mutex::new(HashMap::new()),
        })
    }

    /// Override the multi-target `cordis.bundle.json` selection preference (`PreferWasm` vs `PreferNative`).
    #[must_use]
    pub fn with_bundle_policy(self, policy: BundleSelectionPolicy) -> Self {
        self.set_bundle_policy(policy);
        self
    }

    /// Updates the multi-target `cordis.bundle.json` selection preference in place.
    pub fn set_bundle_policy(&self, policy: BundleSelectionPolicy) {
        *self.bundle_policy.write() = policy;
    }

    /// Attach a [`HostPermissionStore`] and container root so resolved plugins receive
    /// compiled sandbox [`cordis_permissions::PermissionChecker`] grants and native-load policy
    /// enforcement automatically.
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
        *self.permission_store.write() = Some(store);
        *self.container_root.write() = Some(container_root.into());
    }

    /// Override the unload policy applied to loaded `stabby` shared libraries.
    #[must_use]
    pub fn with_stabby_unload_policy(mut self, policy: StabbyUnloadPolicy) -> Self {
        self.stabby_unload_policy = policy;
        self
    }

    /// Override the unload policy applied to loaded `extern "C"` shared
    /// libraries.
    #[must_use]
    pub fn with_c_abi_unload_policy(mut self, policy: CAbiUnloadPolicy) -> Self {
        self.c_abi_unload_policy = policy;
        self
    }

    /// Register a statically compiled Rust plugin factory under `key`.
    pub fn register_static<F, E>(&self, key: impl Into<String>, factory: F)
    where
        F: Fn(PluginRequest<'_>) -> Result<PreparedPlugin, E> + Send + Sync + 'static,
        E: Error + Send + Sync + 'static,
    {
        self.static_factories.write().insert(
            key.into(),
            Arc::new(move |req| factory(req).map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)),
        );
    }

    /// Map a logical Loader resolve `key` to an artifact path (`.so`, `.wasm`,
    /// `.js`, or package directory).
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

    /// Register a JS/V8 artifact handler invoked whenever a `.js`/`.mjs`/`.cjs`
    /// file or `package.json` directory is resolved.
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
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }

    /// Return the shared [`CAbiExecutor`].
    pub fn c_abi_executor(&self) -> &Arc<CAbiExecutor> {
        &self.c_abi_executor
    }

    /// Return the shared [`WasmtimeExecutor`].
    pub fn wasm_executor(&self) -> &Arc<WasmtimeExecutor> {
        &self.wasm_executor
    }

    /// Total live foreign instances/stores currently held across dynamic
    /// executors (`WasmtimeExecutor` + `CAbiExecutor`).
    pub fn live_foreign_count(&self) -> usize {
        self.wasm_executor.live_store_count() + self.c_abi_executor.live_instance_count()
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

    fn build_inject_spec(entries: &[InjectEntry]) -> InjectSpec {
        let mut spec = InjectSpec::none();
        for entry in entries {
            match entry {
                InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                    spec = spec.require(name.clone());
                }
            }
        }
        spec
    }

    /// Reuses an existing staged native path for `digest` when already cached, or stages a new
    /// temporary copy to be committed once loading succeeds.
    fn resolve_or_stage_native(
        &self,
        verified_bytes: Option<&[u8]>,
        verified_digest: Option<&str>,
        original_path: &Path,
    ) -> Result<(PathBuf, Option<(String, StagedNativeArtifact)>), ArtifactRoutingError> {
        let Some(bytes) = verified_bytes else {
            return Ok((original_path.to_path_buf(), None));
        };
        let digest = verified_digest.map(str::to_owned).unwrap_or_else(|| {
            use sha2::{Digest as _, Sha256};
            use std::fmt::Write as _;
            let mut h = Sha256::new();
            h.update(bytes);
            let mut hex = String::with_capacity(64);
            for b in h.finalize() {
                let _ = write!(&mut hex, "{b:02x}");
            }
            format!("sha256:{hex}")
        });
        if let Some((cached_path, _)) = self.staged_native_dirs.lock().get(&digest)
            && cached_path.is_file()
        {
            return Ok((cached_path.clone(), None));
        }
        let staged = stage_verified_native_bytes(bytes, original_path)?;
        let load_path = staged.path().to_path_buf();
        Ok((load_path, Some((digest, staged))))
    }

    fn commit_staged_native(&self, staged: Option<(String, StagedNativeArtifact)>) {
        if let Some((digest, artifact)) = staged {
            let path = artifact.path().to_path_buf();
            self.staged_native_dirs
                .lock()
                .entry(digest)
                .or_insert_with(|| (path, artifact.into_temp_dir()));
        }
    }
}

impl PluginResolver for UnifiedArtifactResolver {
    type Error = ArtifactRoutingError;

    fn resolve(
        &self,
        request: PluginRequest<'_>,
    ) -> Result<Option<PreparedPlugin>, Self::Error> {
        let key = request.resolve_key().to_owned();

        // 1. Static Rust factory takes precedence when explicitly registered.
        if let Some(factory) = self.static_factories.read().get(&key).cloned() {
            let prepared =
                factory(request).map_err(|err| ArtifactRoutingError::StaticFactory {
                    key,
                    message: err.to_string(),
                })?;
            return Ok(Some(prepared));
        }

        // 2. Locate dynamic artifact path (registered alias, config.artifact, or direct path).
        let Some(raw_path) = self.resolve_artifact_path(&request) else {
            return Ok(None);
        };

        // 2b. Transparently unwrap `cordis.bundle.json` (or bundle directory), verifying SHA-256
        //     and compiling host permission grants when a permission store is configured.
        let mut compiled_checker = self.artifact_checkers.read().get(&key).cloned();
        let mut verified_bytes: Option<Vec<u8>> = None;
        let mut verified_digest: Option<String> = None;
        let mut selected_target_abi: Option<(String, String)> = None;
        let mut bundle_plugin_id: Option<String> = None;

        let bundle_policy = *self.bundle_policy.read();
        let permission_store = self.permission_store.read().clone();
        let container_root = self.container_root.read().clone();

        let path = if let Some(bundle_file) = locate_bundle_file(&raw_path) {
            let bundle_dir = bundle_file.parent().unwrap_or_else(|| Path::new("."));
            let bundle = HostBundleManifest::from_file(&bundle_file)?;
            let selected = bundle.select_artifact(bundle_dir, bundle_policy)?;
            if let (Some(store), Some(container_root)) = (&permission_store, &container_root) {
                let base = container_root.join(&bundle.plugin_id);
                let dirs = ContainerDirs {
                    data_dir: base.join("data"),
                    cache_dir: base.join("cache"),
                    tmp_dir: base.join("tmp"),
                };
                for dir in [&dirs.data_dir, &dirs.cache_dir, &dirs.tmp_dir] {
                    std::fs::create_dir_all(dir).map_err(|source| ArtifactRoutingError::Io {
                        path: dir.clone(),
                        source,
                    })?;
                }
                let checker =
                    store
                        .read()
                        .compile_checker(&bundle.plugin_id, &bundle.permissions, dirs)?;
                compiled_checker = Some(Arc::new(checker));
            }
            bundle_plugin_id = Some(bundle.plugin_id);
            selected_target_abi = Some((selected.artifact.target, selected.artifact.abi));
            verified_digest = Some(selected.artifact.artifact_digest);
            verified_bytes = Some(selected.bytes);
            selected.resolved_path
        } else {
            raw_path
        };

        // 3. Classify (from verified in-memory bytes when available) and route to the matching executor.
        let kind = match verified_bytes.as_deref() {
            Some(bytes) => detect_artifact_kind_from_bytes(&path, bytes)?,
            None => detect_artifact_kind(&path)?,
        };
        if let Some((ref target, ref abi)) = selected_target_abi {
            validate_bundle_target_matches_kind(target, abi, kind, &path)?;
        }
        let config_bytes = serde_json::to_vec(request.config()).unwrap_or_else(|_| b"{}".to_vec());

        // 4. Enforce native dynamic library permission gate for BOTH bundle and raw paths.
        if matches!(kind, ArtifactKind::StabbyCdylib | ArtifactKind::CAbiCdylib) {
            if let Some(ref store) = permission_store {
                let effective_id = bundle_plugin_id.as_deref().unwrap_or(&key);
                let policy = store.read().effective_policy_for(effective_id);
                ensure_native_load_allowed(&policy, effective_id, &path)?;
            } else if let Some(ref checker) = compiled_checker {
                let grant = checker.grant();
                let denied_native = grant
                    .denied_permissions
                    .iter()
                    .any(|d| d == "sys:native-load" || d == "sys.native-load");
                if grant.preset == cordis_permissions::PermissionPreset::Restricted
                    || denied_native
                {
                    return Err(ArtifactRoutingError::Permission(
                        PermissionHostError::Compile(cordis_permissions::PermissionError::Denied {
                            plugin_id: grant.plugin_id.clone(),
                            permission: "sys:native-load".to_owned(),
                            resource: path.display().to_string(),
                            reason: "unsandboxed native dynamic libraries require Standard or Trusted permission preset"
                                .to_owned(),
                        }),
                    ));
                }
            }
        }

        match kind {
            ArtifactKind::StaticFactory => Ok(None),
            ArtifactKind::StabbyCdylib => {
                let (load_path, staged) = self.resolve_or_stage_native(
                    verified_bytes.as_deref(),
                    verified_digest.as_deref(),
                    &path,
                )?;
                let exec = Arc::new(
                    StabbyExecutor::load_with_policy(&load_path, self.stabby_unload_policy)
                        .map_err(|err| ArtifactRoutingError::StabbyLoad {
                            path: load_path.clone(),
                            message: err.to_string(),
                        })?
                        .with_native_abi_table(Arc::clone(&self.native_abi_table)),
                );
                let mut plugin = exec.as_plugin();
                if !request.inject().is_empty() {
                    let mut spec = InjectSpec::none();
                    for name in exec.inject() {
                        spec = spec.require(name);
                    }
                    for entry in request.inject() {
                        match entry {
                            InjectEntry::Required(name)
                            | InjectEntry::Configured { service: name, .. } => {
                                spec = spec.require(name.clone());
                            }
                        }
                    }
                    plugin = plugin.with_inject(spec);
                }
                let input = plugin.prepare(request.config().clone()).map_err(|err| {
                    ArtifactRoutingError::StabbyLoad {
                        path: load_path.clone(),
                        message: err.to_string(),
                    }
                })?;
                self.commit_staged_native(staged);
                Ok(Some(PreparedPlugin::from_input(plugin, input)))
            }
            ArtifactKind::CAbiCdylib => {
                let (load_path, staged) = self.resolve_or_stage_native(
                    verified_bytes.as_deref(),
                    verified_digest.as_deref(),
                    &path,
                )?;
                let mut def = CAbiDefinition::from_path(&key, &load_path)
                    .with_config_bytes(config_bytes)
                    .with_unload_policy(self.c_abi_unload_policy);
                if !request.inject().is_empty() {
                    def = def.with_inject(Self::build_inject_spec(request.inject()));
                }
                let prepared = self.c_abi_executor.prepare_plugin(def).map_err(|err| {
                    ArtifactRoutingError::CAbiLoad {
                        path: load_path.clone(),
                        message: err.to_string(),
                    }
                })?;
                self.commit_staged_native(staged);
                Ok(Some(prepared))
            }
            ArtifactKind::WasmComponent | ArtifactKind::CoreWasmModule => {
                let mut def = match verified_bytes {
                    Some(bytes) => WasmComponentDefinition::from_bytes(&key, &key, bytes),
                    None => WasmComponentDefinition::from_file(&key, &key, &path),
                }
                .map_err(|err| ArtifactRoutingError::WasmLoad {
                    path: path.clone(),
                    message: err.to_string(),
                })?
                .with_config(CodecId::Json, config_bytes);
                if let Some(checker) = compiled_checker {
                    def = def.with_permission_checker(checker);
                }
                if !request.inject().is_empty() {
                    def = def.with_inject(vec![Self::build_inject_spec(request.inject())]);
                }
                let prepared = self.wasm_executor.prepare_plugin(def).map_err(|err| {
                    ArtifactRoutingError::WasmLoad {
                        path: path.clone(),
                        message: err.to_string(),
                    }
                })?;
                Ok(Some(prepared))
            }
            ArtifactKind::JsPackage => {
                let handler = self.js_handler.read().clone().ok_or_else(|| {
                    ArtifactRoutingError::JsHandlerMissing { path: path.clone() }
                })?;
                let prepared =
                    handler(&path, request).map_err(|err| ArtifactRoutingError::JsLoad {
                        path: path.clone(),
                        message: err.to_string(),
                    })?;
                Ok(Some(prepared))
            }
        }
    }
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
