//! Wasmtime Component Model plugin executor (`cordis:plugin@0.2.0`).
//!
//! Instantiates a fresh Wasmtime [`Store`] per Cordis Fiber generation,
//! enforces explicit host capability grants, negotiates multi-codec
//! `Portable` Services (`rkyv`, `CBOR`, `JSON`), bridges scoped Events, and
//! guarantees zero leaked Stores on trap, cancellation, or disposal.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use sha2::Digest as _;

use cordis_core::event::{
    DispatchError, ListenerOptions, OpaqueWirePayload, QueryOutcome, Routing, WireBytes, mapper,
    observer, responder,
};
use cordis_core::service::{
    MultiLaneServicePublication, PortableContract, PortableServiceFailure, ServiceName,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::PermissionChecker;
use parking_lot::Mutex as SyncMutex;
use thiserror::Error;
// Wasmtime `Store` async invocations require holding exclusive store access across `.await`.
#[allow(clippy::disallowed_types)]
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{Notify, Semaphore};
use cordis_plugin_abi::c_abi_v1::{
    CODEC_CBOR, CODEC_JSON, CODEC_MASK_POLYGLOT, CODEC_POSTCARD, CODEC_RKYV,
    ERR_CODE_EVENT_CODEC_CHANGED, HANDLE_KIND_DERIVED_CONTEXT, HANDLE_KIND_SCOPE,
    HANDLE_KIND_SERVICE_REALM, LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE, LISTENER_FLAG_PREPEND,
    OP_CALL_SERVICE, OP_EMIT_EVENT, OP_PROVIDE_SERVICE, STATUS_INTERNAL_ERROR,
    STATUS_INVALID_ARGUMENT, STATUS_OK, STATUS_UNAVAILABLE, SYMBOL_ALLOC, SYMBOL_ENTRY,
    SYMBOL_FREE, SYMBOL_HOST_CALL, SYMBOL_SERVICE_DISPATCH,
};
use cordis_plugin_abi::stabby_v1::AbiOwnedBytes;
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{
    Caller, Config, Engine, Linker as CoreLinker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc, UpdateDeadline,
};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::c_abi_executor::{codec_id_to_c_tag, dispatch_c_abi_host_op_async};
use crate::sandbox::{ExecutorMetrics, WasmAllocationMode, WasmResourceLimits};
use crate::stream::{CordisStreamLimits, host_stream_registry};

use crate::dual_lane::{
    CodecId, CodecRequest, CodecResponse, CodecSet, PortableCodecCache, provide_codec_service,
};
use crate::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, ForeignWireDispatchError,
    PluginExecutor,
};

mod wit_bindings {
    #![allow(missing_docs)]
    wasmtime::component::bindgen!({
        path: "../cordis-plugin-abi/wit",
        world: "plugin",
        imports: { default: async | trappable },
        exports: { default: async },
    });
}

use wit_bindings::cordis::plugin::host as wit_host;
use wit_bindings::cordis::plugin::types::{
    CloseReason as WitCloseReason, Codec as WitCodec, EventEnvelope as WitEventEnvelope,
    EventRole as WitEventRole, PluginError as WitPluginError, RealmMapping as WitRealmMapping,
    ServiceEnvelope as WitServiceEnvelope, StreamFrame as WitStreamFrame,
    StreamPair as WitStreamPair,
};

#[derive(Debug, Error)]
#[error("{0}")]
struct WasmEventError(String);

/// Canonical WIT package coordinate for the fixed Cordis framework world.
pub const CORDIS_WIT_PACKAGE: &str = "cordis:plugin@0.2.0";

/// Binary classification of a `.wasm` artifact detected from its 8-byte header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmArtifactKind {
    /// Wasm Component Model binary (`\0asm\x0d\x00\x01\x00`).
    Component,
    /// Core Wasm Module binary (`\0asm\x01\x00\x00\x00`).
    CoreModule,
}

/// Detect whether raw `.wasm` bytes represent a Wasm Component or a Core Wasm
/// Module using the standard 8-byte Wasm binary preamble.
pub fn detect_wasm_artifact_kind(bytes: &[u8]) -> Result<WasmArtifactKind, WasmLoadError> {
    if bytes.len() < 8 || &bytes[0..4] != b"\0asm" {
        return Err(WasmLoadError::InvalidBinary(
            "missing \\0asm magic header".into(),
        ));
    }
    match &bytes[4..8] {
        [0x0d, 0x00, 0x01, 0x00] => Ok(WasmArtifactKind::Component),
        [0x01, 0x00, 0x00, 0x00] => Ok(WasmArtifactKind::CoreModule),
        other => Err(WasmLoadError::InvalidBinary(format!(
            "unrecognized Wasm version/layer header: {other:02x?}"
        ))),
    }
}

/// Explicit host capability grant permitted for a Wasm Fiber generation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WasmCapabilityGrant {
    /// Capability domain (e.g. `service:provide`, `service:call`,
    /// `event:subscribe`, `event:emit`, `event:query`, `net:http`).
    pub name: String,
    /// Resource scope or wildcard (`*`).
    pub scope: String,
}

impl WasmCapabilityGrant {
    /// Construct a capability grant for `(name, scope)`.
    pub fn new(name: impl Into<String>, scope: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            scope: scope.into(),
        }
    }

    /// Standard wildcard capability set covering services and events.
    pub fn all_standard() -> Vec<Self> {
        vec![
            Self::new("service:provide", "*"),
            Self::new("service:call", "*"),
            Self::new("event:subscribe", "*"),
            Self::new("event:emit", "*"),
            Self::new("event:query", "*"),
            Self::new("event:waterfall", "*"),
        ]
    }

    /// Return `true` if this grant authorizes `(name, scope)`.
    pub fn permits(&self, name: &str, scope: &str) -> bool {
        self.name == name && (self.scope == "*" || self.scope == scope)
    }
}

/// Structured error returned when compiling, validating, or running a Wasm
/// plugin.
#[derive(Debug, Error)]
pub enum WasmLoadError {
    /// Reading the `.wasm` artifact from disk failed.
    #[error("failed to read wasm artifact: {0}")]
    Io(#[from] std::io::Error),
    /// The input bytes were not a valid Wasm Component or Core Module.
    #[error("invalid wasm binary: {0}")]
    InvalidBinary(String),
    /// Wasmtime failed to compile or instantiate the Wasm binary.
    #[error("wasmtime error: {0}")]
    Engine(String),
    /// The guest plugin required or attempted a capability not granted by host.
    #[error("wasm capability denied: {name} (scope: {scope})")]
    CapabilityDenied {
        /// Denied capability domain.
        name: String,
        /// Denied resource scope.
        scope: String,
    },
    /// The guest plugin returned a structured `plugin-error`.
    #[error("wasm plugin failed ({code}): {message}")]
    PluginFailed {
        /// Machine-readable error code.
        code: String,
        /// Human-readable diagnostic message.
        message: String,
    },
    /// The guest Wasm instance trapped during execution.
    #[error("wasm guest trapped during {phase}: {detail}")]
    Trap {
        /// Lifecycle or callback phase where the trap occurred.
        phase: &'static str,
        /// Wasmtime trap diagnostic.
        detail: String,
    },
}

/// Default per-plugin linear memory cap in the low-footprint profile (2 MiB).
const DEFAULT_LOW_FOOTPRINT_MEMORY_BYTES: usize = 2 * 1024 * 1024;
/// Default host async stack size per concurrent Wasm fiber (256 KiB).
const DEFAULT_ASYNC_STACK_SIZE_BYTES: usize = 256 * 1024;
/// Default guest Wasm stack cap (128 KiB, leaving 128 KiB hostcall headroom).
const DEFAULT_MAX_WASM_STACK_BYTES: usize = 128 * 1024;
/// Default maximum concurrent Wasm guest executions per executor.
const DEFAULT_MAX_CONCURRENT_EXECUTIONS: usize = 32;
/// Default background epoch ticker interval.
const DEFAULT_EPOCH_TICK_INTERVAL: Duration = Duration::from_millis(10);
/// Default cooperative yield interval in epoch ticks.
const DEFAULT_SOFT_YIELD_TICKS: u64 = 1;
/// Default hard timeout deadline in epoch ticks.
const DEFAULT_HARD_DEADLINE_TICKS: u64 = 50;

/// Definition for one Wasm plugin (either a Wasm Component targeting
/// `cordis:plugin@0.2.0` or a C-symbol Core Wasm Module targeting `c_abi_v1`)
/// bound to [`WasmtimeExecutor`].
#[derive(Clone)]
pub struct WasmComponentDefinition {
    id: String,
    name: String,
    wasm_bytes: Arc<[u8]>,
    artifact_kind: WasmArtifactKind,
    config_codec: CodecId,
    config_bytes: Vec<u8>,
    granted_capabilities: Vec<WasmCapabilityGrant>,
    inject: Vec<InjectSpec>,
    permission_checker: Option<Arc<PermissionChecker>>,
    host_env: BTreeMap<String, String>,
    hibernatable: bool,
    max_memory_bytes: Option<usize>,
}

impl WasmComponentDefinition {
    /// Create a new Wasm plugin definition from compiled `.wasm` bytes,
    /// classifying Component vs Core Module automatically from the 8-byte
    /// binary header.
    pub fn from_bytes(
        id: impl Into<String>,
        name: impl Into<String>,
        wasm_bytes: impl Into<Vec<u8>>,
    ) -> Result<Self, WasmLoadError> {
        let bytes = wasm_bytes.into();
        let artifact_kind = detect_wasm_artifact_kind(&bytes)?;
        Ok(Self {
            id: id.into(),
            name: name.into(),
            wasm_bytes: Arc::from(bytes),
            artifact_kind,
            config_codec: CodecId::Json,
            config_bytes: b"{}".to_vec(),
            granted_capabilities: WasmCapabilityGrant::all_standard(),
            inject: Vec::new(),
            permission_checker: None,
            host_env: BTreeMap::new(),
            hibernatable: false,
            max_memory_bytes: None,
        })
    }

    /// Create a new Wasm plugin definition by reading a `.wasm` file from disk.
    pub fn from_file(
        id: impl Into<String>,
        name: impl Into<String>,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, WasmLoadError> {
        let bytes = std::fs::read(path)?;
        Self::from_bytes(id, name, bytes)
    }

    /// Return the detected [`WasmArtifactKind`] (`Component` or `CoreModule`).
    pub fn artifact_kind(&self) -> WasmArtifactKind {
        self.artifact_kind
    }

    /// Override the encoded config payload and codec passed to `guest.activate`.
    pub fn with_config(mut self, codec: CodecId, bytes: Vec<u8>) -> Self {
        self.config_codec = codec;
        self.config_bytes = bytes;
        self
    }

    /// Replace the explicit capability grants permitted for this plugin.
    pub fn with_capabilities(mut self, grants: Vec<WasmCapabilityGrant>) -> Self {
        self.granted_capabilities = grants;
        self
    }

    /// Declare `cordis-core` Service injection dependencies for this Fiber.
    pub fn with_inject(mut self, inject: Vec<InjectSpec>) -> Self {
        self.inject = inject;
        self
    }

    /// Attach a compiled [`PermissionChecker`] to govern WASI preopens, env allowlist,
    /// and outbound socket SSRF filtering on the Wasm Component [`Store`].
    pub fn with_permission_checker(mut self, checker: Arc<PermissionChecker>) -> Self {
        self.permission_checker = Some(checker);
        self
    }

    /// Provide host environment candidates filtered by `env.read` into the WASI context.
    pub fn with_host_env(mut self, host_env: BTreeMap<String, String>) -> Self {
        self.host_env = host_env;
        self
    }

    /// Return the plugin's logical ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Return the plugin's display name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the compiled component bytes.
    pub fn wasm_bytes(&self) -> &[u8] {
        &self.wasm_bytes
    }

    /// Return the declared capability grants.
    pub fn granted_capabilities(&self) -> &[WasmCapabilityGrant] {
        &self.granted_capabilities
    }

    /// Opt this plugin into idle `Store` hibernation.
    ///
    /// Hibernation only takes effect if the plugin ALSO exports a WIT
    /// `rehydrate()` entrypoint; non-hibernatable stateful plugins are never
    /// evicted.
    pub fn with_hibernatable(mut self, hibernatable: bool) -> Self {
        self.hibernatable = hibernatable;
        self
    }

    /// Return whether this plugin declared `hibernatable = true`.
    pub fn is_hibernatable(&self) -> bool {
        self.hibernatable
    }

    /// Override the linear memory ceiling (in bytes) for this plugin's `Store`.
    pub fn with_max_memory_bytes(mut self, max_memory_bytes: usize) -> Self {
        self.max_memory_bytes = Some(max_memory_bytes);
        self
    }

    /// Return the optional per-plugin linear memory ceiling override.
    pub fn max_memory_bytes(&self) -> Option<usize> {
        self.max_memory_bytes
    }
}

static NEXT_WASM_GENERATION: AtomicU64 = AtomicU64::new(1);

fn portable_contract_for_id(contract_id: &str) -> Result<PortableContract, WitPluginError> {
    PortableContract::new(
        "cordis.portable",
        "codec-v1",
        contract_id,
        "1.0.0",
        [0u8; 32],
    )
    .map_err(|e| plugin_err("cordis/invalid-contract", e.to_string()))
}

fn wit_codec_to_dual(codec: WitCodec) -> CodecId {
    match codec {
        WitCodec::Rkyv => CodecId::Rkyv,
        WitCodec::Cbor => CodecId::Cbor,
        WitCodec::Json => CodecId::Json,
        WitCodec::Postcard => CodecId::Postcard,
    }
}

fn dual_codec_to_wit(codec: CodecId) -> WitCodec {
    match codec {
        CodecId::Rkyv => WitCodec::Rkyv,
        CodecId::Cbor => WitCodec::Cbor,
        CodecId::Json => WitCodec::Json,
        CodecId::Postcard => WitCodec::Postcard,
    }
}

tokio::task_local! {
    static ACTIVE_WASM_SLOTS: std::cell::RefCell<Vec<usize>>;
}

fn is_reentrant_wasm_slot(slot_id: usize) -> bool {
    ACTIVE_WASM_SLOTS
        .try_with(|s| s.borrow().contains(&slot_id))
        .unwrap_or(false)
}

async fn with_active_wasm_slot<F, R>(slot_id: usize, fut: F) -> R
where
    F: std::future::Future<Output = R>,
{
    let mut next = ACTIVE_WASM_SLOTS
        .try_with(|s| s.borrow().clone())
        .unwrap_or_default();
    next.push(slot_id);
    ACTIVE_WASM_SLOTS
        .scope(std::cell::RefCell::new(next), fut)
        .await
}

fn plugin_err(code: impl Into<String>, message: impl Into<String>) -> WitPluginError {
    WitPluginError {
        code: code.into(),
        message: message.into(),
    }
}

struct CallDurationGuard {
    metrics: Arc<ExecutorMetrics>,
    start: std::time::Instant,
}

impl CallDurationGuard {
    fn start(metrics: Arc<ExecutorMetrics>) -> Self {
        Self {
            metrics,
            start: std::time::Instant::now(),
        }
    }
}

impl Drop for CallDurationGuard {
    fn drop(&mut self) {
        self.metrics.record_call(self.start.elapsed());
    }
}

fn transcode_event_payload(
    source: CodecId,
    bytes: &[u8],
    preferred: &[CodecId],
) -> Result<(CodecId, Vec<u8>), WitPluginError> {
    let candidates: &[CodecId] = if preferred.is_empty() {
        &[CodecId::Json]
    } else {
        preferred
    };
    if candidates.contains(&source) {
        return Ok((source, bytes.to_vec()));
    }
    let mut last_codec_error: Option<WitPluginError> = None;
    for &target in candidates {
        match (source, target) {
            (CodecId::Cbor, CodecId::Json) => {
                match ciborium::from_reader::<serde_json::Value, _>(bytes) {
                    Ok(val) => match serde_json::to_vec(&val) {
                        Ok(encoded) => return Ok((CodecId::Json, encoded)),
                        Err(err) => {
                            last_codec_error = Some(plugin_err(
                                "cordis/codec-error",
                                format!("failed to encode transcoded JSON event payload: {err}"),
                            ));
                        }
                    },
                    Err(err) => {
                        last_codec_error = Some(plugin_err(
                            "cordis/codec-error",
                            format!("failed to decode CBOR event payload: {err}"),
                        ));
                    }
                }
            }
            (CodecId::Json, CodecId::Cbor) => {
                match serde_json::from_slice::<serde_json::Value>(bytes) {
                    Ok(val) => {
                        let mut out = Vec::new();
                        match ciborium::into_writer(&val, &mut out) {
                            Ok(()) => return Ok((CodecId::Cbor, out)),
                            Err(err) => {
                                last_codec_error = Some(plugin_err(
                                    "cordis/codec-error",
                                    format!("failed to encode transcoded CBOR event payload: {err}"),
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        last_codec_error = Some(plugin_err(
                            "cordis/codec-error",
                            format!("failed to decode JSON event payload: {err}"),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Err(last_codec_error.unwrap_or_else(|| {
        plugin_err(
            "cordis/codec-unsupported",
            format!(
                "cannot transcode event payload from `{}` to any preferred codec",
                source.as_str()
            ),
        )
    }))
}

struct Sha256StdHasher(sha2::Sha256);

impl std::hash::Hasher for Sha256StdHasher {
    fn finish(&self) -> u64 {
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

fn content_hash_bytes(wasm_bytes: &[u8]) -> [u8; 32] {
    sha2::Sha256::digest(wasm_bytes).into()
}

fn cwasm_cache_key(engine: &Engine, kind: WasmArtifactKind, wasm_bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256StdHasher(sha2::Sha256::new());
    match kind {
        WasmArtifactKind::Component => hasher.0.update(b"cordis:cwasm:component:v1\0"),
        WasmArtifactKind::CoreModule => hasher.0.update(b"cordis:cwasm:module:v1\0"),
    }
    engine.precompile_compatibility_hash().hash(&mut hasher);
    hasher.0.update(b"\0");
    hasher.0.update(wasm_bytes);
    hasher.0.finalize().into()
}

fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid(2)` is an infallible POSIX syscall with no preconditions.
    unsafe { geteuid() }
}

fn validate_cwasm_cache_dir_impl(dir: &Path) -> Result<(), WasmLoadError> {
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(WasmLoadError::Engine(format!(
            "cwasm cache directory `{}` must not be a symlink",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(WasmLoadError::Engine(format!(
            "cwasm cache path `{}` is not a directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let euid = current_euid();
        if meta.uid() != euid {
            return Err(WasmLoadError::Engine(format!(
                "cwasm cache directory `{}` is owned by uid {}, expected euid {euid}",
                dir.display(),
                meta.uid()
            )));
        }
        let mode = meta.mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(WasmLoadError::Engine(format!(
                "cwasm cache directory `{}` has insecure permissions {mode:#05o} (must be 0o700 owner-only)",
                dir.display()
            )));
        }
    }
    Ok(())
}

fn validate_cwasm_cache_file_impl(path: &Path) -> Result<(), WasmLoadError> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(WasmLoadError::Engine(format!(
            "cwasm cache file `{}` must not be a symlink",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(WasmLoadError::Engine(format!(
            "cwasm cache entry `{}` is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let euid = current_euid();
        if meta.uid() != euid {
            return Err(WasmLoadError::Engine(format!(
                "cwasm cache file `{}` is owned by uid {}, expected euid {euid}",
                path.display(),
                meta.uid()
            )));
        }
        let mode = meta.mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(WasmLoadError::Engine(format!(
                "cwasm cache file `{}` has insecure permissions {mode:#05o} (must be owner-only)",
                path.display()
            )));
        }
    }
    Ok(())
}

fn ensure_cwasm_cache_dir_impl(dir: &Path) -> Result<(), WasmLoadError> {
    if !dir.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(dir)?;
        }
    }
    validate_cwasm_cache_dir_impl(dir)
}

static NEXT_CWASM_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn write_cwasm_atomic(dir: &Path, final_path: &Path, bytes: &[u8]) -> Result<(), WasmLoadError> {
    ensure_cwasm_cache_dir_impl(dir)?;
    let seq = NEXT_CWASM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tmp-{}-{seq}.cwasm", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        drop(file);
        std::fs::rename(&tmp_path, final_path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(WasmLoadError::Io(err));
    }
    Ok(())
}

#[derive(Default)]
struct CwasmCacheStats {
    hits: AtomicU64,
    misses: AtomicU64,
    rejections: AtomicU64,
}

#[derive(Clone)]
enum CompiledWasmArtifact {
    Component(Arc<Component>),
    CoreModule(Arc<Module>),
}

enum RehydrateExport {
    ResultVoid(wasmtime::component::TypedFunc<(), (Result<(), WitPluginError>,)>),
    Void(wasmtime::component::TypedFunc<(), ()>),
}

fn find_rehydrate_export(
    store: &mut Store<WasmStoreState>,
    instance: &wasmtime::component::Instance,
) -> Option<RehydrateExport> {
    if let Some(iface_idx) = instance.get_export_index(&mut *store, None, "cordis:plugin/guest@0.2.0")
        && let Some(fn_idx) = instance.get_export_index(&mut *store, Some(&iface_idx), "rehydrate")
    {
        if let Ok(f) = instance.get_typed_func::<(), (Result<(), WitPluginError>,)>(&mut *store, &fn_idx) {
            return Some(RehydrateExport::ResultVoid(f));
        }
        if let Ok(f) = instance.get_typed_func::<(), ()>(&mut *store, &fn_idx) {
            return Some(RehydrateExport::Void(f));
        }
    }
    if let Some(fn_idx) = instance.get_export_index(&mut *store, None, "rehydrate") {
        if let Ok(f) = instance.get_typed_func::<(), (Result<(), WitPluginError>,)>(&mut *store, &fn_idx) {
            return Some(RehydrateExport::ResultVoid(f));
        }
        if let Ok(f) = instance.get_typed_func::<(), ()>(&mut *store, &fn_idx) {
            return Some(RehydrateExport::Void(f));
        }
    }
    None
}

struct WasmHibernationBlueprint {
    engine: Arc<Engine>,
    component: Arc<Component>,
    component_linker: Arc<Linker<WasmStoreState>>,
    generation_id: u64,
    context: ForeignContext,
    grants: Vec<WasmCapabilityGrant>,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<WasmSlotState>>,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    live_stores: Arc<AtomicUsize>,
    derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    permission_checker: Option<Arc<PermissionChecker>>,
    host_env: BTreeMap<String, String>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
}

struct WasmLiveStore {
    store: Store<WasmStoreState>,
    bindings: wit_bindings::Plugin,
    hibernation_blueprint: Option<Box<WasmHibernationBlueprint>>,
}

enum WasmSlotState {
    Live(WasmLiveStore),
    Hibernated(Box<WasmHibernationBlueprint>),
    Closed,
}

#[allow(clippy::disallowed_types)]
type SharedLiveSlot = Arc<AsyncMutex<WasmSlotState>>;

/// Cancellation-safe RAII guard around an async Wasm component store lock:
/// if the host future is cancelled/dropped mid-guest-call before `disarm()` is
/// invoked, the slot is immediately closed (`*guard = WasmSlotState::Closed`)
/// so zero Stores remain poisoned or leaked.
struct WasmComponentSlotCancelGuard<'a> {
    guard: tokio::sync::MutexGuard<'a, WasmSlotState>,
    completed: bool,
}

impl<'a> WasmComponentSlotCancelGuard<'a> {
    fn new(guard: tokio::sync::MutexGuard<'a, WasmSlotState>) -> Self {
        Self {
            guard,
            completed: false,
        }
    }

    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl Drop for WasmComponentSlotCancelGuard<'_> {
    fn drop(&mut self) {
        if !self.completed && matches!(*self.guard, WasmSlotState::Live(_)) {
            *self.guard = WasmSlotState::Closed;
        }
    }
}

/// Cancellation-safe RAII guard around an async Core Wasm store lock.
struct WasmSlotCancelGuard<'a, T> {
    guard: tokio::sync::MutexGuard<'a, Option<T>>,
    completed: bool,
}

impl<'a, T> WasmSlotCancelGuard<'a, T> {
    fn new(guard: tokio::sync::MutexGuard<'a, Option<T>>) -> Self {
        Self {
            guard,
            completed: false,
        }
    }

    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl<T> Drop for WasmSlotCancelGuard<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            *self.guard = None;
        }
    }
}

fn build_store_limits(limits: &WasmResourceLimits) -> StoreLimits {
    StoreLimitsBuilder::new()
        .memory_size(limits.max_memory_bytes)
        .table_elements(limits.max_table_elements as usize)
        .instances(limits.max_instances)
        .tables(limits.max_tables)
        .memories(limits.max_memories)
        .build()
}

trait EpochDeadlineState {
    fn hard_deadline_epoch(&self) -> u64;
    fn soft_yield_ticks(&self) -> u64;
    fn set_epoch_deadlines(&mut self, hard_deadline_epoch: u64, soft_yield_ticks: u64);
}

fn install_dual_threshold_epoch_callback<T: EpochDeadlineState + 'static>(
    store: &mut Store<T>,
    mirrored_epoch: Arc<AtomicU64>,
) {
    store.epoch_deadline_callback(move |store_ctx| {
        let current = mirrored_epoch.load(Ordering::Acquire);
        let data = store_ctx.data();
        if current >= data.hard_deadline_epoch() {
            Err(wasmtime::format_err!("wasm execution deadline exceeded"))
        } else {
            let remaining = data.hard_deadline_epoch().saturating_sub(current);
            let next_yield = data.soft_yield_ticks().min(remaining).max(1);
            Ok(UpdateDeadline::Yield(next_yield))
        }
    });
}

fn apply_store_quotas<T: EpochDeadlineState>(
    store: &mut Store<T>,
    limits: &WasmResourceLimits,
    mirrored_epoch: &AtomicU64,
    soft_yield_ticks: u64,
) -> Result<(), WasmLoadError> {
    if let Some(fuel) = limits.fuel_budget {
        store
            .set_fuel(fuel)
            .map_err(|e| WasmLoadError::Engine(format!("failed to set store fuel: {e}")))?;
    } else if limits.fuel_async_yield_interval.is_some() {
        store
            .set_fuel(u64::MAX)
            .map_err(|e| WasmLoadError::Engine(format!("failed to set store fuel: {e}")))?;
    }
    if let Some(interval) = limits.fuel_async_yield_interval {
        store
            .fuel_async_yield_interval(Some(interval))
            .map_err(|e| {
                WasmLoadError::Engine(format!("failed to set fuel_async_yield_interval: {e}"))
            })?;
    }
    arm_epoch_deadline(store, limits, mirrored_epoch, soft_yield_ticks);
    Ok(())
}

fn arm_epoch_deadline<T: EpochDeadlineState>(
    store: &mut Store<T>,
    limits: &WasmResourceLimits,
    mirrored_epoch: &AtomicU64,
    soft_yield_ticks: u64,
) {
    let hard_ticks = limits
        .epoch_deadline_ticks
        .unwrap_or(DEFAULT_HARD_DEADLINE_TICKS)
        .max(1);
    let soft_ticks = soft_yield_ticks.clamp(1, hard_ticks);
    let now = mirrored_epoch.load(Ordering::Acquire);
    store
        .data_mut()
        .set_epoch_deadlines(now.saturating_add(hard_ticks), soft_ticks);
    store.set_epoch_deadline(soft_ticks);
}

fn refill_store_quotas<T: EpochDeadlineState>(
    store: &mut Store<T>,
    limits: &WasmResourceLimits,
    mirrored_epoch: &AtomicU64,
    soft_yield_ticks: u64,
) {
    if let Some(fuel) = limits.fuel_budget {
        let _ = store.set_fuel(fuel);
    } else if limits.fuel_async_yield_interval.is_some() {
        let _ = store.set_fuel(u64::MAX);
    }
    arm_epoch_deadline(store, limits, mirrored_epoch, soft_yield_ticks);
}

struct RehydrateRestoreGuard<'a> {
    slot_state: &'a mut WasmSlotState,
    blueprint: Option<Box<WasmHibernationBlueprint>>,
}

impl<'a> RehydrateRestoreGuard<'a> {
    fn bp(&self) -> &WasmHibernationBlueprint {
        self.blueprint
            .as_deref()
            .expect("blueprint present until committed")
    }

    fn commit_live(mut self, store: Store<WasmStoreState>, bindings: wit_bindings::Plugin) {
        let bp = self
            .blueprint
            .take()
            .expect("blueprint present until committed");
        *self.slot_state = WasmSlotState::Live(WasmLiveStore {
            store,
            bindings,
            hibernation_blueprint: Some(bp),
        });
    }
}

impl Drop for RehydrateRestoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(bp) = self.blueprint.take() {
            *self.slot_state = WasmSlotState::Hibernated(bp);
        }
    }
}

async fn ensure_live_component_store<'a>(
    slot_state: &'a mut WasmSlotState,
    slot_id: usize,
) -> Result<&'a mut WasmLiveStore, Result<WitPluginError, String>> {
    if matches!(slot_state, WasmSlotState::Hibernated(_)) {
        let WasmSlotState::Hibernated(bp) =
            std::mem::replace(slot_state, WasmSlotState::Closed)
        else {
            unreachable!();
        };
        let restore = RehydrateRestoreGuard {
            slot_state,
            blueprint: Some(bp),
        };
        let wasi_ctx = match restore.bp().permission_checker.clone() {
            Some(checker) => {
                crate::wasi_permissions::build_confined_wasi_ctx(checker, &restore.bp().host_env)
                    .map_err(|e| Err(format!("rehydrate wasi ctx failed: {e}")))?
            }
            None => WasiCtxBuilder::new().build(),
        };
        restore.bp().live_stores.fetch_add(1, Ordering::AcqRel);
        let state = WasmStoreState {
            generation_id: restore.bp().generation_id,
            context: restore.bp().context.clone(),
            grants: restore.bp().grants.clone(),
            live_slot: Weak::clone(&restore.bp().live_slot),
            retained: Arc::clone(&restore.bp().retained),
            next_listener_id: AtomicU32::new(0),
            codec_cache: Arc::clone(&restore.bp().codec_cache),
            next_handle_id: Arc::clone(&restore.bp().next_handle_id),
            publications: Arc::clone(&restore.bp().publications),
            open_streams: Arc::clone(&restore.bp().open_streams),
            stream_cancel: Arc::clone(&restore.bp().stream_cancel),
            stream_cancelled: Arc::clone(&restore.bp().stream_cancelled),
            realm_handles: SyncMutex::new(HashMap::new()),
            scope_handles: SyncMutex::new(HashMap::new()),
            derived_contexts: SyncMutex::new(HashMap::new()),
            derived_context_count: Arc::clone(&restore.bp().derived_context_count),
            live_stores: Arc::clone(&restore.bp().live_stores),
            limits: restore.bp().limits.clone(),
            metrics: Arc::clone(&restore.bp().metrics),
            store_limits: build_store_limits(&restore.bp().limits),
            wasi_ctx,
            resource_table: ResourceTable::new(),
            mirrored_epoch: Arc::clone(&restore.bp().mirrored_epoch),
            soft_yield_ticks: restore.bp().soft_yield_ticks,
            hard_deadline_epoch: u64::MAX,
            execution_semaphore: Arc::clone(&restore.bp().execution_semaphore),
        };
        let mut store = Store::new(&restore.bp().engine, state);
        store.limiter(|s| &mut s.store_limits);
        install_dual_threshold_epoch_callback(&mut store, Arc::clone(&restore.bp().mirrored_epoch));
        apply_store_quotas(
            &mut store,
            &restore.bp().limits,
            &restore.bp().mirrored_epoch,
            restore.bp().soft_yield_ticks,
        )
        .map_err(|e| Err(e.to_string()))?;

        let instance = restore
            .bp()
            .component_linker
            .instantiate_async(&mut store, &restore.bp().component)
            .await
            .map_err(|e| {
                restore.bp().metrics.record_trap();
                Err(format!("rehydrate instantiate failed: {e}"))
            })?;
        let bindings = wit_bindings::Plugin::new(&mut store, &instance).map_err(|e| {
            restore.bp().metrics.record_trap();
            Err(format!("rehydrate bind failed: {e}"))
        })?;
        let Some(rehydrate_export) = find_rehydrate_export(&mut store, &instance) else {
            return Err(Err(
                "hibernated component no longer exports `rehydrate`".to_owned(),
            ));
        };
        let rehydrate_res = match rehydrate_export {
            RehydrateExport::ResultVoid(func) => {
                match with_active_wasm_slot(slot_id, func.call_async(&mut store, ())).await {
                    Ok((Ok(()),)) => Ok(()),
                    Ok((Err(plugin_err),)) => Err(Ok(plugin_err)),
                    Err(trap) => {
                        restore.bp().metrics.record_trap();
                        Err(Err(format!("rehydrate trapped: {trap}")))
                    }
                }
            }
            RehydrateExport::Void(func) => {
                match with_active_wasm_slot(slot_id, func.call_async(&mut store, ())).await {
                    Ok(()) => Ok(()),
                    Err(trap) => {
                        restore.bp().metrics.record_trap();
                        Err(Err(format!("rehydrate trapped: {trap}")))
                    }
                }
            }
        };
        if let Err(err) = rehydrate_res {
            return Err(err);
        }
        restore.commit_live(store, bindings);
    }

    match slot_state {
        WasmSlotState::Live(live) => Ok(live),
        WasmSlotState::Hibernated(_) => unreachable!(),
        WasmSlotState::Closed => Err(Err("wasm store is no longer live".to_owned())),
    }
}

struct WasmStoreState {
    generation_id: u64,
    context: ForeignContext,
    grants: Vec<WasmCapabilityGrant>,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<WasmSlotState>>,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    next_listener_id: AtomicU32,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    realm_handles: SyncMutex<HashMap<u64, cordis_core::ServiceRealm>>,
    scope_handles: SyncMutex<HashMap<u64, cordis_core::event::Scope>>,
    derived_contexts: SyncMutex<HashMap<u64, ForeignContext>>,
    live_stores: Arc<AtomicUsize>,
    derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    store_limits: StoreLimits,
    wasi_ctx: WasiCtx,
    resource_table: ResourceTable,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    hard_deadline_epoch: u64,
    execution_semaphore: Arc<Semaphore>,
}

impl EpochDeadlineState for WasmStoreState {
    fn hard_deadline_epoch(&self) -> u64 {
        self.hard_deadline_epoch
    }

    fn soft_yield_ticks(&self) -> u64 {
        self.soft_yield_ticks
    }

    fn set_epoch_deadlines(&mut self, hard_deadline_epoch: u64, soft_yield_ticks: u64) {
        self.hard_deadline_epoch = hard_deadline_epoch;
        self.soft_yield_ticks = soft_yield_ticks;
    }
}

impl WasiView for WasmStoreState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi_ctx,
            table: &mut self.resource_table,
        }
    }
}

impl WasmStoreState {
    fn is_capability_granted(&self, name: &str, scope: &str) -> bool {
        self.grants.iter().any(|g| g.permits(name, scope))
    }

    fn require_capability(&self, name: &str, scope: &str) -> Result<(), WitPluginError> {
        if self.is_capability_granted(name, scope) {
            Ok(())
        } else {
            self.metrics.record_permission_denial();
            Err(plugin_err(
                "cordis/capability-denied",
                format!("capability `{name}` for scope `{scope}` was not granted"),
            ))
        }
    }
}

impl WasmStoreState {
    fn resolve_context(&self, ctx_handle: u64) -> Result<ForeignContext, WitPluginError> {
        if ctx_handle == 0 {
            return Ok(self.context.clone());
        }
        self.derived_contexts
            .lock()
            .get(&ctx_handle)
            .cloned()
            .ok_or_else(|| {
                plugin_err(
                    "cordis/invalid-handle",
                    format!("unknown derived context handle {ctx_handle}"),
                )
            })
    }

    fn insert_derived_context(&self, derived: ForeignContext) -> u64 {
        let id = loop {
            let candidate = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
            if candidate != 0 {
                break candidate;
            }
        };
        self.derived_contexts.lock().insert(id, derived);
        self.derived_context_count.fetch_add(1, Ordering::AcqRel);
        id
    }
}

fn wit_codec_to_abi_tag(codec: WitCodec) -> u8 {
    match codec {
        WitCodec::Rkyv => CODEC_RKYV,
        WitCodec::Cbor => CODEC_CBOR,
        WitCodec::Json => CODEC_JSON,
        WitCodec::Postcard => CODEC_POSTCARD,
    }
}

fn abi_tag_to_wit_codec(tag: u8) -> Option<WitCodec> {
    match tag {
        CODEC_RKYV => Some(WitCodec::Rkyv),
        CODEC_CBOR => Some(WitCodec::Cbor),
        CODEC_JSON => Some(WitCodec::Json),
        CODEC_POSTCARD => Some(WitCodec::Postcard),
        _ => None,
    }
}

impl Drop for WasmStoreState {
    fn drop(&mut self) {
        let drained_ctx_ids: Vec<u64> = self
            .derived_contexts
            .get_mut()
            .drain()
            .map(|(id, _)| id)
            .collect();
        if !drained_ctx_ids.is_empty() {
            self.derived_context_count
                .fetch_sub(drained_ctx_ids.len(), Ordering::AcqRel);
            for ctx_id in drained_ctx_ids {
                self.codec_cache.invalidate_realm(ctx_id);
            }
        }
        self.realm_handles.get_mut().clear();
        self.scope_handles.get_mut().clear();
        self.live_stores.fetch_sub(1, Ordering::AcqRel);
    }
}

impl wit_host::Host for WasmStoreState {
    async fn generation(&mut self) -> wasmtime::Result<u64> {
        Ok(self.generation_id)
    }

    async fn has_capability(&mut self, name: String, scope: String) -> wasmtime::Result<bool> {
        Ok(self.is_capability_granted(&name, &scope))
    }

    async fn provide_service(
        &mut self,
        ctx_handle: u64,
        service_name: String,
        contract_id: String,
        codecs: Vec<WitCodec>,
        callback_id: u32,
    ) -> wasmtime::Result<Result<u64, WitPluginError>> {
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        if let Err(err) = self.require_capability("service:provide", &service_name) {
            return Ok(Err(err));
        }
        let codec_ids: Vec<CodecId> = codecs.into_iter().map(wit_codec_to_dual).collect();
        if codec_ids.is_empty() {
            return Ok(Err(plugin_err(
                "cordis/invalid-codecs",
                "provide-service requires at least one codec",
            )));
        }
        let codec_set = CodecSet::new(codec_ids);
        let contract = match portable_contract_for_id(&contract_id) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        let live_slot = self.live_slot.clone();
        let limits = self.limits.clone();
        let metrics = Arc::clone(&self.metrics);
        let mirrored_epoch = Arc::clone(&self.mirrored_epoch);
        let soft_yield_ticks = self.soft_yield_ticks;
        let execution_semaphore = Arc::clone(&self.execution_semaphore);

        let publication = provide_codec_service(
            &target_ctx,
            ServiceName::new(service_name),
            contract,
            codec_set,
            move |request: CodecRequest| {
                let live_slot = live_slot.clone();
                let limits = limits.clone();
                let metrics = Arc::clone(&metrics);
                let mirrored_epoch = Arc::clone(&mirrored_epoch);
                let execution_semaphore = Arc::clone(&execution_semaphore);
                Box::pin(async move {
                    let _call_guard = CallDurationGuard::start(Arc::clone(&metrics));
                    let Some(slot) = live_slot.upgrade() else {
                        metrics.record_error();
                        return Err(PortableServiceFailure {
                            code: "cordis/stale-generation".into(),
                            message: "wasm fiber generation has been disposed".into(),
                            receipt: None,
                        });
                    };
                    let slot_id = Arc::as_ptr(&slot) as usize;
                    if is_reentrant_wasm_slot(slot_id) {
                        metrics.record_error();
                        return Err(PortableServiceFailure {
                            code: "cordis/wasm-reentrant-call".into(),
                            message: "reentrant call into wasm component store is not supported".into(),
                            receipt: None,
                        });
                    }
                    let Ok(_exec_permit) = execution_semaphore.acquire().await else {
                        metrics.record_error();
                        return Err(PortableServiceFailure {
                            code: "cordis/executor-closed".into(),
                            message: "wasm execution semaphore closed".into(),
                            receipt: None,
                        });
                    };
                    let mut slot_guard = WasmComponentSlotCancelGuard::new(slot.lock().await);
                    let live = match ensure_live_component_store(&mut slot_guard.guard, slot_id).await {
                        Ok(live) => live,
                        Err(Ok(err)) => {
                            slot_guard.disarm();
                            metrics.record_error();
                            return Err(PortableServiceFailure {
                                code: err.code,
                                message: err.message,
                                receipt: None,
                            });
                        }
                        Err(Err(msg)) => {
                            slot_guard.disarm();
                            metrics.record_error();
                            return Err(PortableServiceFailure {
                                code: "cordis/stale-generation".into(),
                                message: msg,
                                receipt: None,
                            });
                        }
                    };
                    refill_store_quotas(&mut live.store, &limits, &mirrored_epoch, soft_yield_ticks);
                    let envelope = WitServiceEnvelope {
                        codec: dual_codec_to_wit(request.codec),
                        method: request.method,
                        payload: request.payload,
                    };
                    match with_active_wasm_slot(
                        slot_id,
                        live.bindings
                            .cordis_plugin_guest()
                            .call_invoke_service(&mut live.store, callback_id, &envelope),
                    )
                    .await
                    {
                        Ok(Ok(reply)) => {
                            slot_guard.disarm();
                            Ok(CodecResponse {
                                codec: wit_codec_to_dual(reply.codec),
                                payload: reply.payload,
                            })
                        }
                        Ok(Err(err)) => {
                            slot_guard.disarm();
                            metrics.record_error();
                            Err(PortableServiceFailure {
                                code: err.code,
                                message: err.message,
                                receipt: None,
                            })
                        }
                        Err(trap) => {
                            // Drop trapped Store immediately so zero Stores leak.
                            metrics.record_trap();
                            metrics.record_error();
                            *slot_guard.guard = WasmSlotState::Closed;
                            slot_guard.disarm();
                            Err(PortableServiceFailure {
                                code: "cordis/wasm-trap".into(),
                                message: trap.to_string(),
                                receipt: None,
                            })
                        }
                    }
                })
            },
        );

        match publication {
            Ok(pub_guard) => {
                let pub_id = loop {
                    let candidate = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
                    if candidate != 0 {
                        break candidate;
                    }
                };
                self.publications.lock().insert(pub_id, pub_guard);
                Ok(Ok(pub_id))
            }
            Err(err) => Ok(Err(plugin_err(
                "cordis/service-provide-failed",
                err.to_string(),
            ))),
        }
    }

    async fn unpublish_service(
        &mut self,
        pub_handle: u64,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let removed = self.publications.lock().remove(&pub_handle);
        if let Some(pub_guard) = removed
            && let Err(err) = pub_guard.remove()
        {
            return Ok(Err(plugin_err(
                "cordis/unpublish-failed",
                err.to_string(),
            )));
        }
        Ok(Ok(()))
    }

    async fn negotiate_service_codec(
        &mut self,
        ctx_handle: u64,
        service_name: String,
        contract_id: String,
        preferred_codecs: Vec<WitCodec>,
    ) -> wasmtime::Result<Result<WitCodec, WitPluginError>> {
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        let codec_ids: Vec<CodecId> = preferred_codecs
            .into_iter()
            .map(wit_codec_to_dual)
            .collect();
        let consumer_codecs = CodecSet::new(codec_ids);
        let contract = match portable_contract_for_id(&contract_id) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        let name = ServiceName::new(service_name);
        match self
            .codec_cache
            .get_or_bind(ctx_handle, &target_ctx, &name, &contract, &consumer_codecs)
        {
            Ok(bound) => Ok(Ok(dual_codec_to_wit(bound.codec()))),
            Err(err) => Ok(Err(plugin_err(
                "cordis/codec-negotiation-failed",
                err.to_string(),
            ))),
        }
    }

    async fn call_service(
        &mut self,
        ctx_handle: u64,
        service_name: String,
        contract_id: String,
        codec: WitCodec,
        method: String,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<WitServiceEnvelope, WitPluginError>> {
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        let dual_codec = wit_codec_to_dual(codec);
        let consumer_codecs = CodecSet::new([dual_codec]);
        let contract = match portable_contract_for_id(&contract_id) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        let name = ServiceName::new(service_name);
        match self
            .codec_cache
            .call_with_invalidation(
                ctx_handle,
                &target_ctx,
                &name,
                &contract,
                &consumer_codecs,
                &method,
                payload,
            )
            .await
        {
            Ok((used_codec, reply_bytes)) => Ok(Ok(WitServiceEnvelope {
                codec: dual_codec_to_wit(used_codec),
                method,
                payload: reply_bytes,
            })),
            Err(err) => Ok(Err(plugin_err(
                "cordis/service-call-failed",
                err.to_string(),
            ))),
        }
    }

    async fn subscribe_event(
        &mut self,
        ctx_handle: u64,
        event_name: String,
        role: WitEventRole,
        codecs: Vec<WitCodec>,
        callback_id: u32,
        flags: u8,
    ) -> wasmtime::Result<Result<u32, WitPluginError>> {
        if let Err(err) = self.require_capability("event:subscribe", &event_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let preferred_codecs: Vec<CodecId> = codecs.into_iter().map(wit_codec_to_dual).collect();
        let codec_mask = if preferred_codecs.is_empty() {
            CODEC_MASK_POLYGLOT
        } else {
            CodecSet::new(preferred_codecs.iter().copied()).to_mask()
        };
        if codec_mask == 0 {
            return Ok(Err(plugin_err(
                "cordis/codec-unsupported",
                "event subscription must advertise at least one codec",
            )));
        }
        let live_slot = self.live_slot.clone();
        let limits = self.limits.clone();
        let metrics = Arc::clone(&self.metrics);
        let mirrored_epoch = Arc::clone(&self.mirrored_epoch);
        let soft_yield_ticks = self.soft_yield_ticks;
        let execution_semaphore = Arc::clone(&self.execution_semaphore);
        let target_name = event_name.clone();
        let mut opts = ListenerOptions::default();
        if (flags & LISTENER_FLAG_GLOBAL) != 0 {
            opts = opts.global();
        }
        if (flags & LISTENER_FLAG_PREPEND) != 0 {
            opts = opts.prepend();
        }
        if (flags & LISTENER_FLAG_ONCE) != 0 {
            opts = opts.once();
        }

        struct RetainedListener(Option<cordis_core::event::ListenerRegistration>);
        impl Drop for RetainedListener {
            fn drop(&mut self) {
                if let Some(reg) = self.0.take() {
                    reg.remove();
                }
            }
        }

        let reg_result: Result<Box<dyn Any + Send + Sync>, String> = match role {
            WitEventRole::Observer => {
                let listener = observer(move |_ctx, payload: OpaqueWirePayload| {
                    let live_slot = live_slot.clone();
                    let limits = limits.clone();
                    let metrics = Arc::clone(&metrics);
                    let mirrored_epoch = Arc::clone(&mirrored_epoch);
                    let execution_semaphore = Arc::clone(&execution_semaphore);
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        let Some(slot) = live_slot.upgrade() else {
                            return Ok::<(), WasmEventError>(());
                        };
                        let slot_id = Arc::as_ptr(&slot) as usize;
                        if is_reentrant_wasm_slot(slot_id) {
                            return Err(WasmEventError(
                                "cordis/wasm-reentrant-call: reentrant event observer call into wasm store"
                                    .into(),
                            ));
                        }
                        let Ok(_exec_permit) = execution_semaphore.acquire().await else {
                            return Ok(());
                        };
                        let mut slot_guard = WasmComponentSlotCancelGuard::new(slot.lock().await);
                        let live = match ensure_live_component_store(&mut slot_guard.guard, slot_id).await {
                            Ok(live) => live,
                            Err(Ok(err)) => {
                                slot_guard.disarm();
                                return Err(WasmEventError(err.message));
                            }
                            Err(Err(_)) => {
                                slot_guard.disarm();
                                return Ok(());
                            }
                        };
                        refill_store_quotas(&mut live.store, &limits, &mirrored_epoch, soft_yield_ticks);
                        let incoming_codec =
                            CodecId::from_bit(payload.codec).unwrap_or(CodecId::Json);
                        let (codec, encoded) = if preferred_codecs.is_empty()
                            || preferred_codecs.contains(&incoming_codec)
                        {
                            (incoming_codec, payload.bytes.as_slice().to_vec())
                        } else {
                            match transcode_event_payload(
                                incoming_codec,
                                payload.bytes.as_slice(),
                                &preferred_codecs,
                            ) {
                                Ok(v) => v,
                                Err(err) => {
                                    slot_guard.disarm();
                                    return Err(WasmEventError(format!(
                                        "{}: {}",
                                        err.code, err.message
                                    )));
                                }
                            }
                        };
                        let env = WitEventEnvelope {
                            codec: dual_codec_to_wit(codec),
                            event_name: target_name,
                            payload: encoded,
                        };
                        match with_active_wasm_slot(
                            slot_id,
                            live.bindings
                                .cordis_plugin_guest()
                                .call_invoke_event(&mut live.store, callback_id, &env),
                        )
                        .await
                        {
                            Ok(Ok(_)) => {
                                slot_guard.disarm();
                                Ok(())
                            }
                            Ok(Err(err)) => {
                                slot_guard.disarm();
                                Err(WasmEventError(err.message))
                            }
                            Err(trap) => {
                                metrics.record_trap();
                                *slot_guard.guard = WasmSlotState::Closed;
                                slot_guard.disarm();
                                Err(WasmEventError(trap.to_string()))
                            }
                        }
                    }
                });
                target_ctx
                    .on_wire_with(event_name, codec_mask, listener, opts)
                    .map(|r| Box::new(RetainedListener(Some(r))) as Box<dyn Any + Send + Sync>)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Responder => {
                let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                    let live_slot = live_slot.clone();
                    let limits = limits.clone();
                    let metrics = Arc::clone(&metrics);
                    let mirrored_epoch = Arc::clone(&mirrored_epoch);
                    let execution_semaphore = Arc::clone(&execution_semaphore);
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        let Some(slot) = live_slot.upgrade() else {
                            return Ok::<Option<OpaqueWirePayload>, WasmEventError>(None);
                        };
                        let slot_id = Arc::as_ptr(&slot) as usize;
                        if is_reentrant_wasm_slot(slot_id) {
                            return Err(WasmEventError(
                                "cordis/wasm-reentrant-call: reentrant event responder call into wasm store"
                                    .into(),
                            ));
                        }
                        let Ok(_exec_permit) = execution_semaphore.acquire().await else {
                            return Ok(None);
                        };
                        let mut slot_guard = WasmComponentSlotCancelGuard::new(slot.lock().await);
                        let live = match ensure_live_component_store(&mut slot_guard.guard, slot_id).await {
                            Ok(live) => live,
                            Err(Ok(err)) => {
                                slot_guard.disarm();
                                return Err(WasmEventError(err.message));
                            }
                            Err(Err(_)) => {
                                slot_guard.disarm();
                                return Ok(None);
                            }
                        };
                        refill_store_quotas(&mut live.store, &limits, &mirrored_epoch, soft_yield_ticks);
                        let incoming_codec =
                            CodecId::from_bit(payload.codec).unwrap_or(CodecId::Json);
                        let (codec, encoded) = if preferred_codecs.is_empty()
                            || preferred_codecs.contains(&incoming_codec)
                        {
                            (incoming_codec, payload.bytes.as_slice().to_vec())
                        } else {
                            match transcode_event_payload(
                                incoming_codec,
                                payload.bytes.as_slice(),
                                &preferred_codecs,
                            ) {
                                Ok(v) => v,
                                Err(err) => {
                                    slot_guard.disarm();
                                    return Err(WasmEventError(format!(
                                        "{}: {}",
                                        err.code, err.message
                                    )));
                                }
                            }
                        };
                        let env = WitEventEnvelope {
                            codec: dual_codec_to_wit(codec),
                            event_name: target_name,
                            payload: encoded,
                        };
                        match with_active_wasm_slot(
                            slot_id,
                            live.bindings
                                .cordis_plugin_guest()
                                .call_invoke_event(&mut live.store, callback_id, &env),
                        )
                        .await
                        {
                            Ok(Ok(Some(reply))) => {
                                slot_guard.disarm();
                                let reply_codec = wit_codec_to_dual(reply.codec);
                                Ok(Some(OpaqueWirePayload {
                                    codec: reply_codec.to_bit(),
                                    bytes: WireBytes::Shared(Arc::from(reply.payload)),
                                    origin_tag: payload.origin_tag,
                                }))
                            }
                            Ok(Ok(None)) => {
                                slot_guard.disarm();
                                Ok(None)
                            }
                            Ok(Err(err)) => {
                                slot_guard.disarm();
                                Err(WasmEventError(err.message))
                            }
                            Err(trap) => {
                                metrics.record_trap();
                                *slot_guard.guard = WasmSlotState::Closed;
                                slot_guard.disarm();
                                Err(WasmEventError(trap.to_string()))
                            }
                        }
                    }
                });
                target_ctx
                    .on_wire_with(event_name, codec_mask, listener, opts)
                    .map(|r| Box::new(RetainedListener(Some(r))) as Box<dyn Any + Send + Sync>)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Mapper => {
                let listener = mapper(move |_ctx, payload: OpaqueWirePayload| {
                    let live_slot = live_slot.clone();
                    let limits = limits.clone();
                    let metrics = Arc::clone(&metrics);
                    let mirrored_epoch = Arc::clone(&mirrored_epoch);
                    let execution_semaphore = Arc::clone(&execution_semaphore);
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        let Some(slot) = live_slot.upgrade() else {
                            return Ok::<OpaqueWirePayload, WasmEventError>(payload);
                        };
                        let slot_id = Arc::as_ptr(&slot) as usize;
                        if is_reentrant_wasm_slot(slot_id) {
                            return Err(WasmEventError(
                                "cordis/wasm-reentrant-call: reentrant event mapper call into wasm store"
                                    .into(),
                            ));
                        }
                        let Ok(_exec_permit) = execution_semaphore.acquire().await else {
                            return Ok(payload);
                        };
                        let mut slot_guard = WasmComponentSlotCancelGuard::new(slot.lock().await);
                        let live = match ensure_live_component_store(&mut slot_guard.guard, slot_id).await {
                            Ok(live) => live,
                            Err(Ok(err)) => {
                                slot_guard.disarm();
                                return Err(WasmEventError(err.message));
                            }
                            Err(Err(_)) => {
                                slot_guard.disarm();
                                return Ok(payload);
                            }
                        };
                        refill_store_quotas(&mut live.store, &limits, &mirrored_epoch, soft_yield_ticks);
                        let incoming_codec =
                            CodecId::from_bit(payload.codec).unwrap_or(CodecId::Json);
                        let (codec, encoded) = if preferred_codecs.is_empty()
                            || preferred_codecs.contains(&incoming_codec)
                        {
                            (incoming_codec, payload.bytes.as_slice().to_vec())
                        } else {
                            match transcode_event_payload(
                                incoming_codec,
                                payload.bytes.as_slice(),
                                &preferred_codecs,
                            ) {
                                Ok(v) => v,
                                Err(err) => {
                                    slot_guard.disarm();
                                    return Err(WasmEventError(format!(
                                        "{}: {}",
                                        err.code, err.message
                                    )));
                                }
                            }
                        };
                        let env = WitEventEnvelope {
                            codec: dual_codec_to_wit(codec),
                            event_name: target_name,
                            payload: encoded,
                        };
                        match with_active_wasm_slot(
                            slot_id,
                            live.bindings
                                .cordis_plugin_guest()
                                .call_invoke_event(&mut live.store, callback_id, &env),
                        )
                        .await
                        {
                            Ok(Ok(Some(reply))) => {
                                slot_guard.disarm();
                                let reply_codec = wit_codec_to_dual(reply.codec);
                                Ok(OpaqueWirePayload {
                                    codec: reply_codec.to_bit(),
                                    bytes: WireBytes::Shared(Arc::from(reply.payload)),
                                    origin_tag: payload.origin_tag,
                                })
                            }
                            Ok(Ok(None)) => {
                                slot_guard.disarm();
                                Ok(payload)
                            }
                            Ok(Err(err)) => {
                                slot_guard.disarm();
                                Err(WasmEventError(err.message))
                            }
                            Err(trap) => {
                                metrics.record_trap();
                                *slot_guard.guard = WasmSlotState::Closed;
                                slot_guard.disarm();
                                Err(WasmEventError(trap.to_string()))
                            }
                        }
                    }
                });
                target_ctx
                    .on_wire_with(event_name, codec_mask, listener, opts)
                    .map(|r| Box::new(RetainedListener(Some(r))) as Box<dyn Any + Send + Sync>)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Around => Err("around role requires continuation support".into()),
        };

        match reg_result {
            Ok(reg) => {
                self.retained.lock().push(reg);
                let id = loop {
                    let candidate = self
                        .next_listener_id
                        .fetch_add(1, Ordering::Relaxed)
                        .wrapping_add(1);
                    if candidate != 0 {
                        break candidate;
                    }
                };
                Ok(Ok(id))
            }
            Err(err) => Ok(Err(plugin_err("cordis/event-subscribe-failed", err))),
        }
    }

    async fn emit_event(
        &mut self,
        ctx_handle: u64,
        event_name: String,
        scoped: bool,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if let Err(err) = self.require_capability("event:emit", &event_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let routing = if scoped {
            let Ok(scope) = target_ctx.event_scope() else {
                return Ok(Err(plugin_err(
                    "cordis/stale-generation",
                    "plugin generation is closed",
                )));
            };
            Routing::Scoped(scope)
        } else {
            Routing::Unscoped
        };
        let dual_codec = wit_codec_to_dual(codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec.to_bit(),
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag,
        };
        match target_ctx
            .emit_wire(event_name, routing, wire_payload)
            .await
        {
            Ok(()) => Ok(Ok(())),
            Err(ForeignWireDispatchError::StaleGeneration) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
            Err(ForeignWireDispatchError::Dispatch(DispatchError::WireCodecUnsupported {
                ..
            })) => Ok(Err(plugin_err(
                ERR_CODE_EVENT_CODEC_CHANGED,
                "event bucket wire codec mask does not support incoming codec",
            ))),
            Err(err) => Ok(Err(plugin_err(
                "cordis/event-emit-failed",
                err.to_string(),
            ))),
        }
    }

    async fn query_event(
        &mut self,
        ctx_handle: u64,
        event_name: String,
        scoped: bool,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<Option<WitEventEnvelope>, WitPluginError>> {
        if let Err(err) = self.require_capability("event:query", &event_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let routing = if scoped {
            let Ok(scope) = target_ctx.event_scope() else {
                return Ok(Err(plugin_err(
                    "cordis/stale-generation",
                    "plugin generation is closed",
                )));
            };
            Routing::Scoped(scope)
        } else {
            Routing::Unscoped
        };
        let dual_codec = wit_codec_to_dual(codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec.to_bit(),
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag,
        };
        match target_ctx
            .query_wire(event_name.clone(), routing, wire_payload)
            .await
        {
            Ok(QueryOutcome::Answer(reply)) => {
                let reply_codec = CodecId::from_bit(reply.codec).unwrap_or(dual_codec);
                let (resp_codec, resp_bytes) = if reply_codec == dual_codec {
                    (reply_codec, reply.bytes.as_slice().to_vec())
                } else {
                    match transcode_event_payload(
                        reply_codec,
                        reply.bytes.as_slice(),
                        &[dual_codec],
                    ) {
                        Ok(v) => v,
                        Err(_) => (reply_codec, reply.bytes.as_slice().to_vec()),
                    }
                };
                Ok(Ok(Some(WitEventEnvelope {
                    codec: dual_codec_to_wit(resp_codec),
                    event_name,
                    payload: resp_bytes,
                })))
            }
            Ok(_) => Ok(Ok(None)),
            Err(ForeignWireDispatchError::StaleGeneration) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
            Err(ForeignWireDispatchError::Dispatch(DispatchError::WireCodecUnsupported {
                ..
            })) => Ok(Err(plugin_err(
                ERR_CODE_EVENT_CODEC_CHANGED,
                "event bucket wire codec mask does not support incoming codec",
            ))),
            Err(err) => Ok(Err(plugin_err(
                "cordis/event-query-failed",
                err.to_string(),
            ))),
        }
    }

    async fn waterfall_event(
        &mut self,
        ctx_handle: u64,
        event_name: String,
        scoped: bool,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<WitEventEnvelope, WitPluginError>> {
        if let Err(err) = self.require_capability("event:waterfall", &event_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let routing = if scoped {
            let Ok(scope) = target_ctx.event_scope() else {
                return Ok(Err(plugin_err(
                    "cordis/stale-generation",
                    "plugin generation is closed",
                )));
            };
            Routing::Scoped(scope)
        } else {
            Routing::Unscoped
        };
        let dual_codec = wit_codec_to_dual(codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec.to_bit(),
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag,
        };
        match target_ctx
            .waterfall_wire(
                event_name.clone(),
                routing,
                wire_payload,
                |p| async move { Ok::<OpaqueWirePayload, std::convert::Infallible>(p) },
            )
            .await
        {
            Ok(reply) => {
                let reply_codec = CodecId::from_bit(reply.codec).unwrap_or(dual_codec);
                let (resp_codec, resp_bytes) = if reply_codec == dual_codec {
                    (reply_codec, reply.bytes.as_slice().to_vec())
                } else {
                    match transcode_event_payload(
                        reply_codec,
                        reply.bytes.as_slice(),
                        &[dual_codec],
                    ) {
                        Ok(v) => v,
                        Err(_) => (reply_codec, reply.bytes.as_slice().to_vec()),
                    }
                };
                Ok(Ok(WitEventEnvelope {
                    codec: dual_codec_to_wit(resp_codec),
                    event_name,
                    payload: resp_bytes,
                }))
            }
            Err(ForeignWireDispatchError::StaleGeneration) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
            Err(ForeignWireDispatchError::Dispatch(DispatchError::WireCodecUnsupported {
                ..
            })) => Ok(Err(plugin_err(
                ERR_CODE_EVENT_CODEC_CHANGED,
                "event bucket wire codec mask does not support incoming codec",
            ))),
            Err(err) => Ok(Err(plugin_err(
                "cordis/event-waterfall-failed",
                err.to_string(),
            ))),
        }
    }

    async fn new_service_realm(&mut self) -> wasmtime::Result<Result<u64, WitPluginError>> {
        match self.context.new_service_realm_checked() {
            Ok(realm) => {
                let id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
                self.realm_handles.lock().insert(id, realm);
                Ok(Ok(id))
            }
            Err(_) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn with_isolated_service(
        &mut self,
        ctx_handle: u64,
        service_name: String,
    ) -> wasmtime::Result<Result<u64, WitPluginError>> {
        let base_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        match base_ctx.with_isolated_service(ServiceName::new(service_name)) {
            Ok(derived) => Ok(Ok(self.insert_derived_context(derived))),
            Err(_) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn with_service_realms(
        &mut self,
        ctx_handle: u64,
        mappings: Vec<WitRealmMapping>,
    ) -> wasmtime::Result<Result<u64, WitPluginError>> {
        let base_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        let mut resolved = Vec::with_capacity(mappings.len());
        {
            let realms = self.realm_handles.lock();
            for m in mappings {
                let Some(realm) = realms.get(&m.realm_handle) else {
                    return Ok(Err(plugin_err(
                        "cordis/invalid-handle",
                        format!("unknown service realm handle {}", m.realm_handle),
                    )));
                };
                resolved.push((ServiceName::new(m.service_name), realm.clone()));
            }
        }
        match base_ctx.with_service_realms(resolved) {
            Ok(Ok(derived)) => Ok(Ok(self.insert_derived_context(derived))),
            Ok(Err(err)) => Ok(Err(plugin_err(
                "cordis/realm-mapping-error",
                err.to_string(),
            ))),
            Err(_) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn scope(&mut self, ctx_handle: u64) -> wasmtime::Result<Result<u64, WitPluginError>> {
        let base_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        match base_ctx.scope() {
            Ok(scope) => {
                let id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
                self.scope_handles.lock().insert(id, scope);
                Ok(Ok(id))
            }
            Err(_) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn with_child_scope(
        &mut self,
        ctx_handle: u64,
    ) -> wasmtime::Result<Result<u64, WitPluginError>> {
        let base_ctx = match self.resolve_context(ctx_handle) {
            Ok(ctx) => ctx,
            Err(err) => return Ok(Err(err)),
        };
        match base_ctx.with_child_scope() {
            Ok(derived) => Ok(Ok(self.insert_derived_context(derived))),
            Err(_) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn drop_handle(&mut self, handle_kind: u8, handle_id: u64) -> wasmtime::Result<()> {
        match handle_kind {
            HANDLE_KIND_SERVICE_REALM => {
                self.realm_handles.lock().remove(&handle_id);
            }
            HANDLE_KIND_SCOPE => {
                self.scope_handles.lock().remove(&handle_id);
            }
            HANDLE_KIND_DERIVED_CONTEXT => {
                if self.derived_contexts.lock().remove(&handle_id).is_some() {
                    self.derived_context_count.fetch_sub(1, Ordering::AcqRel);
                    self.codec_cache.invalidate_realm(handle_id);
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn stream_open(
        &mut self,
        initial_credit: u32,
    ) -> wasmtime::Result<Result<WitStreamPair, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let limits = CordisStreamLimits::default();
        let reg = host_stream_registry();
        match reg.open_wire_stream_for_serialized_domain(&self.context, initial_credit, limits) {
            Ok((tx_handle, rx_handle)) => {
                let mut open = self.open_streams.lock();
                if self.stream_cancelled.load(Ordering::Acquire) {
                    drop(open);
                    let _ = reg.close(rx_handle);
                    let _ = reg.close(tx_handle);
                    return Ok(Err(plugin_err(
                        "cordis/stale-generation",
                        "plugin generation is closed",
                    )));
                }
                open.retain(|&(tx, rx)| reg.is_live(tx) || reg.is_live(rx));
                open.push((tx_handle, rx_handle));
                Ok(Ok(WitStreamPair {
                    tx_handle,
                    rx_handle,
                }))
            }
            Err(err) => Ok(Err(plugin_err(
                "cordis/stream-open-failed",
                err.to_string(),
            ))),
        }
    }

    async fn stream_send(
        &mut self,
        tx_handle: u64,
        codec: WitCodec,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let owned = AbiOwnedBytes::from_slice_aligned_16(&payload);
        let codec_tag = wit_codec_to_abi_tag(codec);
        let mut cancel = std::pin::pin!(self.stream_cancel.notified());
        cancel.as_mut().enable();
        if self.stream_cancelled.load(Ordering::Acquire) {
            return Ok(Err(plugin_err(
                "cordis/stream-cancelled",
                "wasm instance is closing",
            )));
        }
        tokio::select! {
            biased;
            _ = cancel => Ok(Err(plugin_err(
                "cordis/stream-cancelled",
                "wasm instance is closing",
            ))),
            res = host_stream_registry().send(tx_handle, codec_tag, owned) => match res {
                Ok(()) => Ok(Ok(())),
                Err(err) => Ok(Err(plugin_err(
                    "cordis/stream-send-failed",
                    err.to_string(),
                ))),
            },
        }
    }

    async fn stream_recv(
        &mut self,
        rx_handle: u64,
    ) -> wasmtime::Result<Result<Option<WitStreamFrame>, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let mut cancel = std::pin::pin!(self.stream_cancel.notified());
        cancel.as_mut().enable();
        if self.stream_cancelled.load(Ordering::Acquire) {
            return Ok(Err(plugin_err(
                "cordis/stream-cancelled",
                "wasm instance is closing",
            )));
        }
        tokio::select! {
            biased;
            _ = cancel => Ok(Err(plugin_err(
                "cordis/stream-cancelled",
                "wasm instance is closing",
            ))),
            res = host_stream_registry().recv(rx_handle) => match res {
                Ok(Some((codec_tag, owned))) => {
                    let Some(codec) = abi_tag_to_wit_codec(codec_tag) else {
                        return Ok(Err(plugin_err(
                            "cordis/codec-unsupported",
                            format!("stream frame carried unsupported codec tag `{codec_tag}`"),
                        )));
                    };
                    Ok(Ok(Some(WitStreamFrame {
                        codec,
                        payload: owned.as_slice().to_vec(),
                    })))
                }
                Ok(None) => Ok(Ok(None)),
                Err(err) => Ok(Err(plugin_err(
                    "cordis/stream-recv-failed",
                    err.to_string(),
                ))),
            },
        }
    }

    async fn stream_grant(
        &mut self,
        rx_handle: u64,
        credit: u32,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        match host_stream_registry().grant(rx_handle, credit) {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(plugin_err(
                "cordis/stream-grant-failed",
                err.to_string(),
            ))),
        }
    }

    async fn stream_close(
        &mut self,
        handle: u64,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let reg = host_stream_registry();
        let res = reg.close(handle);
        self.open_streams.lock().retain(|&(tx, rx)| {
            if rx == handle {
                false
            } else {
                reg.is_live(tx) || reg.is_live(rx)
            }
        });
        match res {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(plugin_err(
                "cordis/stream-close-failed",
                err.to_string(),
            ))),
        }
    }
}

struct CoreWasmStoreState {
    context: ForeignContext,
    grants: Vec<WasmCapabilityGrant>,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<Option<CoreWasmLiveStore>>>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    store_limits: StoreLimits,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    hard_deadline_epoch: u64,
    execution_semaphore: Arc<Semaphore>,
}

impl EpochDeadlineState for CoreWasmStoreState {
    fn hard_deadline_epoch(&self) -> u64 {
        self.hard_deadline_epoch
    }

    fn soft_yield_ticks(&self) -> u64 {
        self.soft_yield_ticks
    }

    fn set_epoch_deadlines(&mut self, hard_deadline_epoch: u64, soft_yield_ticks: u64) {
        self.hard_deadline_epoch = hard_deadline_epoch;
        self.soft_yield_ticks = soft_yield_ticks;
    }
}

impl Drop for CoreWasmStoreState {
    fn drop(&mut self) {
        self.live_stores.fetch_sub(1, Ordering::AcqRel);
    }
}

type CoreServiceDispatchFunc = TypedFunc<(i32, i32, i32, i32, i32, i32, i32), i32>;

struct CoreWasmLiveStore {
    store: Store<CoreWasmStoreState>,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    free: TypedFunc<(i32, i32), ()>,
    service_dispatch: Option<CoreServiceDispatchFunc>,
}

#[allow(clippy::disallowed_types)]
type SharedCoreLiveSlot = Arc<AsyncMutex<Option<CoreWasmLiveStore>>>;

const MAX_HOST_CALL_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

fn read_core_mem(
    memory: &Memory,
    store: &impl wasmtime::AsContext,
    ptr: i32,
    len: i32,
) -> Result<Vec<u8>, i32> {
    if len < 0 {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    let size = usize::try_from(len).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    if size > MAX_HOST_CALL_PAYLOAD_BYTES {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    let start = (ptr as u32) as usize;
    let data = memory.data(store);
    let end = start.checked_add(size).ok_or(STATUS_INVALID_ARGUMENT)?;
    if end > data.len() {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    Ok(data[start..end].to_vec())
}

fn write_core_mem(
    memory: &Memory,
    store: &mut impl wasmtime::AsContextMut,
    ptr: i32,
    bytes: &[u8],
) -> Result<(), i32> {
    let start = (ptr as u32) as usize;
    let data = memory.data_mut(store);
    let end = start
        .checked_add(bytes.len())
        .ok_or(STATUS_INVALID_ARGUMENT)?;
    if end > data.len() {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    data[start..end].copy_from_slice(bytes);
    Ok(())
}

fn psf(code: &str, message: impl Into<String>) -> PortableServiceFailure {
    PortableServiceFailure {
        code: code.to_owned(),
        message: message.into(),
        receipt: None,
    }
}

async fn free_core_buffers(
    slot_id: usize,
    live: &mut CoreWasmLiveStore,
    buffers: &[(i32, i32)],
) -> bool {
    for &(ptr, len) in buffers {
        if with_active_wasm_slot(slot_id, live.free.call_async(&mut live.store, (ptr, len)))
            .await
            .is_err()
        {
            return true;
        }
    }
    false
}

fn build_component_linker(engine: &Engine) -> Result<Arc<Linker<WasmStoreState>>, WasmLoadError> {
    let mut linker: Linker<WasmStoreState> = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)
        .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))?;
    wit_host::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
        .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))?;
    Ok(Arc::new(linker))
}

fn build_core_linker(engine: &Engine) -> Result<Arc<CoreLinker<CoreWasmStoreState>>, WasmLoadError> {
    let mut linker: CoreLinker<CoreWasmStoreState> = CoreLinker::new(engine);
    linker
        .func_wrap_async(
            "cordis",
            SYMBOL_HOST_CALL,
            |mut caller: Caller<'_, CoreWasmStoreState>,
             (op, req_ptr, req_len, out_ptr_ptr, out_len_ptr): (u32, i32, i32, i32, i32)| {
                Box::new(async move {
                    let Some(wasmtime::Extern::Memory(memory)) = caller.get_export("memory") else {
                        return Ok(STATUS_INTERNAL_ERROR);
                    };
                    let req_bytes = match read_core_mem(&memory, &caller, req_ptr, req_len) {
                        Ok(b) => b,
                        Err(code) => return Ok(code),
                    };

                    // Validate output pointer slots up front before capability checks
                    // or side-effectful host operations so invalid pointers cannot leave
                    // partially applied side effects behind.
                    if ((out_ptr_ptr as u32) == 0) != ((out_len_ptr as u32) == 0) {
                        return Ok(STATUS_INVALID_ARGUMENT);
                    }
                    if (out_ptr_ptr as u32) != 0 {
                        let mem_len = memory.data(&caller).len();
                        let valid_u32_slot = |ptr: i32| {
                            ((ptr as u32) as usize)
                                .checked_add(4)
                                .is_some_and(|end| end <= mem_len)
                        };
                        if !valid_u32_slot(out_ptr_ptr) || !valid_u32_slot(out_len_ptr) {
                            return Ok(STATUS_INVALID_ARGUMENT);
                        }
                    }

                    // Enforce capability grants for Core Wasm host calls, including
                    // exact target scope on `OP_CALL_SERVICE` and `OP_EMIT_EVENT`.
                    match op {
                        OP_PROVIDE_SERVICE => {
                            if !caller
                                .data()
                                .grants
                                .iter()
                                .any(|g| g.name == "service:provide" && !g.scope.is_empty())
                            {
                                caller.data().metrics.record_permission_denial();
                                return Ok(STATUS_UNAVAILABLE);
                            }
                        }
                        OP_CALL_SERVICE => {
                            let Ok(val) = serde_json::from_slice::<serde_json::Value>(&req_bytes)
                            else {
                                return Ok(STATUS_INVALID_ARGUMENT);
                            };
                            let Some(service) = val.get("service").and_then(|v| v.as_str()) else {
                                return Ok(STATUS_INVALID_ARGUMENT);
                            };
                            if !caller
                                .data()
                                .grants
                                .iter()
                                .any(|g| g.permits("service:call", service))
                            {
                                caller.data().metrics.record_permission_denial();
                                return Ok(STATUS_UNAVAILABLE);
                            }
                        }
                        OP_EMIT_EVENT => {
                            let Ok(val) = serde_json::from_slice::<serde_json::Value>(&req_bytes)
                            else {
                                return Ok(STATUS_INVALID_ARGUMENT);
                            };
                            let Some(event) = val.get("event").and_then(|v| v.as_str()) else {
                                return Ok(STATUS_INVALID_ARGUMENT);
                            };
                            if !caller
                                .data()
                                .grants
                                .iter()
                                .any(|g| g.permits("event:emit", event))
                            {
                                caller.data().metrics.record_permission_denial();
                                return Ok(STATUS_UNAVAILABLE);
                            }
                        }
                        _ => {}
                    }

                    let has_dispatch = caller.get_export(SYMBOL_SERVICE_DISPATCH).is_some();
                    let ctx = caller.data().context.clone();
                    let retained_ref = Arc::clone(&caller.data().retained);
                    let slot_weak = Weak::clone(&caller.data().live_slot);
                    let limits_ref = caller.data().limits.clone();
                    let metrics_ref = Arc::clone(&caller.data().metrics);
                    let grants_ref = caller.data().grants.clone();
                    let mirrored_epoch_ref = Arc::clone(&caller.data().mirrored_epoch);
                    let soft_yield_ticks_ref = caller.data().soft_yield_ticks;
                    let execution_semaphore_ref = Arc::clone(&caller.data().execution_semaphore);
                    // Hold any newly created `OP_PROVIDE_SERVICE` publication until
                    // the reply is successfully written back to guest memory so
                    // reply failures or traps roll back the publication automatically.
                    let mut pending_publication: Option<Box<dyn Any + Send + Sync>> = None;

                    let resp_bytes = match dispatch_c_abi_host_op_async(
                        &ctx,
                        &retained_ref,
                        op,
                        &req_bytes,
                        |service_name, codecs| {
                            if !has_dispatch {
                                return Err(STATUS_UNAVAILABLE);
                            }
                            if !grants_ref
                                .iter()
                                .any(|g| g.permits("service:provide", service_name))
                            {
                                metrics_ref.record_permission_denial();
                                return Err(STATUS_UNAVAILABLE);
                            }
                            let svc_name_owned = service_name.to_owned();
                            let weak_for_svc = Weak::clone(&slot_weak);
                            let limits_for_svc = limits_ref.clone();
                            let metrics_for_svc = Arc::clone(&metrics_ref);
                            let mirrored_epoch_for_svc = Arc::clone(&mirrored_epoch_ref);
                            let execution_semaphore_for_svc = Arc::clone(&execution_semaphore_ref);
                            let contract = PortableContract::new(
                                "cordis.portable",
                                "codec-v1",
                                service_name,
                                "1.0.0",
                                [0u8; 32],
                            )
                            .map_err(|_| STATUS_INVALID_ARGUMENT)?;

                            let publication = provide_codec_service(
                                &ctx,
                                ServiceName::from(service_name.to_owned()),
                                contract,
                                codecs,
                                move |request: CodecRequest| {
                                    let weak = Weak::clone(&weak_for_svc);
                                    let svc_name = svc_name_owned.clone();
                                    let limits_for_svc = limits_for_svc.clone();
                                    let metrics_for_svc = Arc::clone(&metrics_for_svc);
                                    let mirrored_epoch_for_svc = Arc::clone(&mirrored_epoch_for_svc);
                                    let execution_semaphore_for_svc = Arc::clone(&execution_semaphore_for_svc);
                                    Box::pin(async move {
                                        let _call_guard =
                                            CallDurationGuard::start(Arc::clone(&metrics_for_svc));
                                        let Some(slot_arc) = weak.upgrade() else {
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-disposed",
                                                "Core Wasm Fiber generation is disposed",
                                            ));
                                        };
                                        let slot_id = Arc::as_ptr(&slot_arc) as usize;
                                        if is_reentrant_wasm_slot(slot_id) {
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-reentrant-call",
                                                "reentrant call into Core Wasm instance is not supported",
                                            ));
                                        }
                                        let Ok(_exec_permit) = execution_semaphore_for_svc.acquire().await else {
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/executor-closed",
                                                "Core Wasm execution semaphore closed",
                                            ));
                                        };
                                        let mut slot_guard = WasmSlotCancelGuard::new(slot_arc.lock().await);
                                        let Some(live) = slot_guard.guard.as_mut() else {
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-disposed",
                                                "Core Wasm Store is closed",
                                            ));
                                        };
                                        let Some(dispatch_fn) = live.service_dispatch.clone() else {
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/missing-symbol",
                                                "missing cordis_service_dispatch export",
                                            ));
                                        };
                                        refill_store_quotas(
                                            &mut live.store,
                                            &limits_for_svc,
                                            &mirrored_epoch_for_svc,
                                            soft_yield_ticks_ref,
                                        );

                                        let Ok(svc_len) = i32::try_from(svc_name.len()) else {
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "service name exceeds i32",
                                            ));
                                        };
                                        let Ok(req_len) = i32::try_from(request.payload.len()) else {
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "request exceeds i32",
                                            ));
                                        };
                                        let svc_alloc_len = svc_len.max(1);
                                        let req_alloc_len = req_len.max(1);

                                        let svc_ptr = match with_active_wasm_slot(
                                            slot_id,
                                            live.alloc.call_async(&mut live.store, svc_alloc_len),
                                        )
                                        .await
                                        {
                                            Ok(0) => {
                                                slot_guard.disarm();
                                                metrics_for_svc.record_error();
                                                return Err(psf(
                                                    "cordis/wasm-memory",
                                                    "cordis_alloc returned null pointer",
                                                ));
                                            }
                                            Ok(p) => p,
                                            Err(e) => {
                                                metrics_for_svc.record_trap();
                                                metrics_for_svc.record_error();
                                                *slot_guard.guard = None;
                                                slot_guard.disarm();
                                                return Err(psf(
                                                    "cordis/wasm-trap",
                                                    format!("cordis_alloc trap: {e}"),
                                                ));
                                            }
                                        };
                                        if write_core_mem(
                                            &live.memory,
                                            &mut live.store,
                                            svc_ptr,
                                            svc_name.as_bytes(),
                                        )
                                        .is_err()
                                        {
                                            if free_core_buffers(
                                                slot_id,
                                                live,
                                                &[(svc_ptr, svc_alloc_len)],
                                            )
                                            .await
                                            {
                                                metrics_for_svc.record_trap();
                                                *slot_guard.guard = None;
                                            }
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "failed writing service name to linear memory",
                                            ));
                                        }

                                        let req_ptr = match with_active_wasm_slot(
                                            slot_id,
                                            live.alloc.call_async(&mut live.store, req_alloc_len),
                                        )
                                        .await
                                        {
                                            Ok(0) => {
                                                if free_core_buffers(
                                                    slot_id,
                                                    live,
                                                    &[(svc_ptr, svc_alloc_len)],
                                                )
                                                .await
                                                {
                                                    metrics_for_svc.record_trap();
                                                    *slot_guard.guard = None;
                                                }
                                                slot_guard.disarm();
                                                metrics_for_svc.record_error();
                                                return Err(psf(
                                                    "cordis/wasm-memory",
                                                    "cordis_alloc returned null pointer",
                                                ));
                                            }
                                            Ok(p) => p,
                                            Err(e) => {
                                                metrics_for_svc.record_trap();
                                                metrics_for_svc.record_error();
                                                *slot_guard.guard = None;
                                                slot_guard.disarm();
                                                return Err(psf(
                                                    "cordis/wasm-trap",
                                                    format!("cordis_alloc trap: {e}"),
                                                ));
                                            }
                                        };
                                        if !request.payload.is_empty()
                                            && write_core_mem(
                                                &live.memory,
                                                &mut live.store,
                                                req_ptr,
                                                &request.payload,
                                            )
                                            .is_err()
                                        {
                                            if free_core_buffers(
                                                slot_id,
                                                live,
                                                &[(req_ptr, req_alloc_len), (svc_ptr, svc_alloc_len)],
                                            )
                                            .await
                                            {
                                                metrics_for_svc.record_trap();
                                                *slot_guard.guard = None;
                                            }
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "failed writing request to linear memory",
                                            ));
                                        }

                                        // Reserve 8 bytes for `(out_ptr: u32, out_len: u32)`.
                                        let out_slots = match with_active_wasm_slot(
                                            slot_id,
                                            live.alloc.call_async(&mut live.store, 8),
                                        )
                                        .await
                                        {
                                            Ok(0) => {
                                                if free_core_buffers(
                                                    slot_id,
                                                    live,
                                                    &[(req_ptr, req_alloc_len), (svc_ptr, svc_alloc_len)],
                                                )
                                                .await
                                                {
                                                    metrics_for_svc.record_trap();
                                                    *slot_guard.guard = None;
                                                }
                                                slot_guard.disarm();
                                                metrics_for_svc.record_error();
                                                return Err(psf(
                                                    "cordis/wasm-memory",
                                                    "cordis_alloc returned null pointer",
                                                ));
                                            }
                                            Ok(p) => p,
                                            Err(e) => {
                                                metrics_for_svc.record_trap();
                                                metrics_for_svc.record_error();
                                                *slot_guard.guard = None;
                                                slot_guard.disarm();
                                                return Err(psf(
                                                    "cordis/wasm-trap",
                                                    format!("cordis_alloc trap: {e}"),
                                                ));
                                            }
                                        };
                                        if write_core_mem(
                                            &live.memory,
                                            &mut live.store,
                                            out_slots,
                                            &[0u8; 8],
                                        )
                                        .is_err()
                                        {
                                            if free_core_buffers(
                                                slot_id,
                                                live,
                                                &[
                                                    (out_slots, 8),
                                                    (req_ptr, req_alloc_len),
                                                    (svc_ptr, svc_alloc_len),
                                                ],
                                            )
                                            .await
                                            {
                                                metrics_for_svc.record_trap();
                                                *slot_guard.guard = None;
                                            }
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "failed initializing out_slots in linear memory",
                                            ));
                                        }

                                        let tag = codec_id_to_c_tag(request.codec) as i32;
                                        let Some(out_len_slot_u32) = (out_slots as u32).checked_add(4) else {
                                            if free_core_buffers(
                                                slot_id,
                                                live,
                                                &[
                                                    (out_slots, 8),
                                                    (req_ptr, req_alloc_len),
                                                    (svc_ptr, svc_alloc_len),
                                                ],
                                            )
                                            .await
                                            {
                                                metrics_for_svc.record_trap();
                                                *slot_guard.guard = None;
                                            }
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "out_slots pointer overflow",
                                            ));
                                        };
                                        let out_len_slot = out_len_slot_u32 as i32;
                                        let status = match with_active_wasm_slot(
                                            slot_id,
                                            dispatch_fn.call_async(
                                                &mut live.store,
                                                (
                                                    svc_ptr,
                                                    svc_len,
                                                    tag,
                                                    req_ptr,
                                                    req_len,
                                                    out_slots,
                                                    out_len_slot,
                                                ),
                                            ),
                                        )
                                        .await
                                        {
                                            Ok(s) => s,
                                            Err(e) => {
                                                metrics_for_svc.record_trap();
                                                metrics_for_svc.record_error();
                                                *slot_guard.guard = None;
                                                slot_guard.disarm();
                                                return Err(psf(
                                                    "cordis/wasm-trap",
                                                    format!("cordis_service_dispatch trap: {e}"),
                                                ));
                                            }
                                        };

                                        let out_hdr = match read_core_mem(
                                            &live.memory,
                                            &live.store,
                                            out_slots,
                                            8,
                                        ) {
                                            Ok(h) => h,
                                            Err(_) => {
                                                if free_core_buffers(
                                                    slot_id,
                                                    live,
                                                    &[
                                                        (svc_ptr, svc_alloc_len),
                                                        (req_ptr, req_alloc_len),
                                                        (out_slots, 8),
                                                    ],
                                                )
                                                .await
                                                {
                                                    metrics_for_svc.record_trap();
                                                    *slot_guard.guard = None;
                                                }
                                                slot_guard.disarm();
                                                metrics_for_svc.record_error();
                                                return Err(psf(
                                                    "cordis/wasm-memory",
                                                    "failed reading out_ptr/out_len",
                                                ));
                                            }
                                        };
                                        let resp_ptr_u32 = u32::from_le_bytes(
                                            out_hdr[0..4].try_into().unwrap_or([0; 4]),
                                        );
                                        let resp_len_u32 = u32::from_le_bytes(
                                            out_hdr[4..8].try_into().unwrap_or([0; 4]),
                                        );
                                        let resp_ptr = resp_ptr_u32 as i32;
                                        let resp_len = resp_len_u32 as i32;

                                        if status == STATUS_OK && resp_len_u32 > 0 && resp_ptr_u32 == 0
                                        {
                                            if free_core_buffers(
                                                slot_id,
                                                live,
                                                &[
                                                    (svc_ptr, svc_alloc_len),
                                                    (req_ptr, req_alloc_len),
                                                    (out_slots, 8),
                                                ],
                                            )
                                            .await
                                            {
                                                metrics_for_svc.record_trap();
                                                *slot_guard.guard = None;
                                            }
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/wasm-memory",
                                                "null response pointer with non-zero length from Core Wasm",
                                            ));
                                        }

                                        let resp_bytes = if status == STATUS_OK && resp_len_u32 > 0
                                        {
                                            match read_core_mem(
                                                &live.memory,
                                                &live.store,
                                                resp_ptr,
                                                resp_len,
                                            ) {
                                                Ok(b) => b,
                                                Err(_) => {
                                                    if free_core_buffers(
                                                        slot_id,
                                                        live,
                                                        &[
                                                            (svc_ptr, svc_alloc_len),
                                                            (req_ptr, req_alloc_len),
                                                            (out_slots, 8),
                                                        ],
                                                    )
                                                    .await
                                                    {
                                                        metrics_for_svc.record_trap();
                                                        *slot_guard.guard = None;
                                                    }
                                                    slot_guard.disarm();
                                                    metrics_for_svc.record_error();
                                                    return Err(psf(
                                                        "cordis/wasm-memory",
                                                        "out-of-bounds response buffer from Core Wasm",
                                                    ));
                                                }
                                            }
                                        } else {
                                            Vec::new()
                                        };

                                        let mut free_trapped = free_core_buffers(
                                            slot_id,
                                            live,
                                            &[
                                                (svc_ptr, svc_alloc_len),
                                                (req_ptr, req_alloc_len),
                                                (out_slots, 8),
                                            ],
                                        )
                                        .await;
                                        // Only free guest-returned response buffers when the guest
                                        // returned `STATUS_OK` and transferred ownership of a
                                        // non-null buffer.
                                        if !free_trapped
                                            && status == STATUS_OK
                                            && resp_ptr_u32 != 0
                                            && free_core_buffers(
                                                slot_id,
                                                live,
                                                &[(resp_ptr, resp_len)],
                                            )
                                            .await
                                        {
                                            free_trapped = true;
                                        }
                                        if free_trapped {
                                            metrics_for_svc.record_trap();
                                            metrics_for_svc.record_error();
                                            *slot_guard.guard = None;
                                            slot_guard.disarm();
                                            return Err(psf(
                                                "cordis/wasm-trap",
                                                "Core Wasm guest trapped in cordis_free",
                                            ));
                                        }

                                        slot_guard.disarm();
                                        if status != STATUS_OK {
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/core-wasm-error",
                                                format!(
                                                    "cordis_service_dispatch returned status {status}"
                                                ),
                                            ));
                                        }

                                        Ok(CodecResponse {
                                            codec: request.codec,
                                            payload: resp_bytes,
                                        })
                                    })
                                },
                            )
                            .map_err(|err| crate::c_abi_executor::portable_service_error_to_status(&err))?;
                            pending_publication = Some(Box::new(publication));
                            Ok(())
                        },
                    )
                    .await
                    {
                        Ok(bytes) => bytes,
                        Err(code) => return Ok(code),
                    };

                    if ((out_ptr_ptr as u32) == 0) != ((out_len_ptr as u32) == 0) {
                        return Ok(STATUS_INVALID_ARGUMENT);
                    }
                    if (out_ptr_ptr as u32) != 0 && (out_len_ptr as u32) != 0 {
                        if resp_bytes.is_empty() {
                            if write_core_mem(&memory, &mut caller, out_ptr_ptr, &0u32.to_le_bytes()).is_err()
                                || write_core_mem(&memory, &mut caller, out_len_ptr, &0u32.to_le_bytes()).is_err()
                            {
                                return Ok(STATUS_INVALID_ARGUMENT);
                            }
                        } else {
                            let Some(wasmtime::Extern::Func(alloc_func)) =
                                caller.get_export(SYMBOL_ALLOC)
                            else {
                                return Ok(STATUS_INTERNAL_ERROR);
                            };
                            let Ok(alloc) = alloc_func.typed::<i32, i32>(&caller) else {
                                return Ok(STATUS_INTERNAL_ERROR);
                            };
                            let Ok(resp_len_i32) = i32::try_from(resp_bytes.len()) else {
                                return Ok(STATUS_INVALID_ARGUMENT);
                            };
                            // Propagate nested `cordis_alloc` traps directly without
                            // calling `record_trap()` here; the enclosing guest call
                            // records the trap once so `traps_total` is not double-counted.
                            let guest_ptr = alloc.call_async(&mut caller, resp_len_i32).await?;
                            if guest_ptr == 0 {
                                return Ok(STATUS_INTERNAL_ERROR);
                            }
                            if write_core_mem(&memory, &mut caller, guest_ptr, &resp_bytes).is_err()
                                || write_core_mem(
                                    &memory,
                                    &mut caller,
                                    out_ptr_ptr,
                                    &(guest_ptr as u32).to_le_bytes(),
                                )
                                .is_err()
                                || write_core_mem(
                                    &memory,
                                    &mut caller,
                                    out_len_ptr,
                                    &(resp_bytes.len() as u32).to_le_bytes(),
                                )
                                .is_err()
                            {
                                if let Some(free_fn) = caller
                                    .get_export(SYMBOL_FREE)
                                    .and_then(|e| e.into_func())
                                    .and_then(|f| f.typed::<(i32, i32), ()>(&caller).ok())
                                {
                                    // Propagate nested `cordis_free` traps directly without
                                    // double-counting `traps_total`.
                                    free_fn
                                        .call_async(&mut caller, (guest_ptr, resp_len_i32))
                                        .await?;
                                }
                                return Ok(STATUS_INVALID_ARGUMENT);
                            }
                        }
                    }

                    if let Some(publication) = pending_publication.take() {
                        retained_ref.lock().push(publication);
                    }
                    Ok(STATUS_OK)
                })
            },
        )
        .map_err(|e| WasmLoadError::Engine(format!("core wasm link failed: {e:#}")))?;
    Ok(Arc::new(linker))
}

#[allow(clippy::too_many_arguments)]
async fn activate_core_wasm_module(
    engine: Arc<Engine>,
    core_linker: Arc<CoreLinker<CoreWasmStoreState>>,
    module: Arc<Module>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    grants: Vec<WasmCapabilityGrant>,
    config_bytes: Vec<u8>,
    core_live_slot: SharedCoreLiveSlot,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
    context: ForeignContext,
) -> Result<(), WasmLoadError> {
    let _exec_permit = execution_semaphore
        .acquire()
        .await
        .map_err(|_| WasmLoadError::Engine("wasm execution semaphore closed".into()))?;
    live_stores.fetch_add(1, Ordering::AcqRel);
    struct DrainRetainedOnErr {
        retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
        armed: bool,
    }
    impl Drop for DrainRetainedOnErr {
        fn drop(&mut self) {
            if self.armed {
                let drained = std::mem::take(&mut *self.retained.lock());
                drop(drained);
            }
        }
    }
    let mut drain_guard = DrainRetainedOnErr {
        retained: Arc::clone(&retained),
        armed: true,
    };

    let state = CoreWasmStoreState {
        context,
        grants,
        retained,
        live_slot: Arc::downgrade(&core_live_slot),
        live_stores,
        limits: limits.clone(),
        metrics: Arc::clone(&metrics),
        store_limits: build_store_limits(&limits),
        mirrored_epoch: Arc::clone(&mirrored_epoch),
        soft_yield_ticks,
        hard_deadline_epoch: u64::MAX,
        execution_semaphore: Arc::clone(&execution_semaphore),
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.store_limits);
    install_dual_threshold_epoch_callback(&mut store, Arc::clone(&mirrored_epoch));
    apply_store_quotas(&mut store, &limits, &mirrored_epoch, soft_yield_ticks)?;

    let instance = core_linker
        .instantiate_async(&mut store, &module)
        .await
        .map_err(|e| {
            metrics.record_trap();
            WasmLoadError::Trap {
                phase: "instantiate",
                detail: format!("{e:#}"),
            }
        })?;

    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| WasmLoadError::InvalidBinary("Core Wasm missing `memory` export".into()))?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&mut store, SYMBOL_ALLOC)
        .map_err(|e| {
            WasmLoadError::InvalidBinary(format!("Core Wasm missing `{SYMBOL_ALLOC}` export: {e}"))
        })?;
    let free = instance
        .get_typed_func::<(i32, i32), ()>(&mut store, SYMBOL_FREE)
        .map_err(|e| {
            WasmLoadError::InvalidBinary(format!("Core Wasm missing `{SYMBOL_FREE}` export: {e}"))
        })?;
    let entry = instance
        .get_typed_func::<(i32, i32), i32>(&mut store, SYMBOL_ENTRY)
        .map_err(|e| {
            WasmLoadError::InvalidBinary(format!("Core Wasm missing `{SYMBOL_ENTRY}` export: {e}"))
        })?;
    let service_dispatch = instance
        .get_typed_func::<(i32, i32, i32, i32, i32, i32, i32), i32>(
            &mut store,
            SYMBOL_SERVICE_DISPATCH,
        )
        .ok();

    let core_slot_id = Arc::as_ptr(&core_live_slot) as usize;
    let cfg_len = i32::try_from(config_bytes.len()).map_err(|_| {
        WasmLoadError::InvalidBinary("Core Wasm config payload exceeds i32 length".into())
    })?;
    let cfg_ptr = if cfg_len > 0 {
        let ptr = with_active_wasm_slot(core_slot_id, alloc.call_async(&mut store, cfg_len))
            .await
            .map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "cordis_alloc",
                    detail: format!("{e:#}"),
                }
            })?;
        if ptr == 0 {
            return Err(WasmLoadError::InvalidBinary(
                "Core Wasm `cordis_alloc` returned null ptr".into(),
            ));
        }
        write_core_mem(&memory, &mut store, ptr, &config_bytes).map_err(|_| {
            WasmLoadError::InvalidBinary("Core Wasm `cordis_alloc` returned out-of-bounds ptr".into())
        })?;
        ptr
    } else {
        0
    };

    // Mark the Core Wasm slot active during entry so reentrant self-calls
    // into services published during activation fail deterministically with
    // `cordis/wasm-reentrant-call`.
    let status = with_active_wasm_slot(
        core_slot_id,
        entry.call_async(&mut store, (cfg_ptr, cfg_len)),
    )
    .await
    .map_err(|e| {
            metrics.record_trap();
            WasmLoadError::Trap {
                phase: "cordis_plugin_entry",
                detail: format!("{e:#}"),
            }
        })?;

    if cfg_len > 0 {
        with_active_wasm_slot(core_slot_id, free.call_async(&mut store, (cfg_ptr, cfg_len)))
            .await
            .map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "cordis_free",
                    detail: format!("{e:#}"),
                }
            })?;
    }

    if status != STATUS_OK {
        return Err(WasmLoadError::PluginFailed {
            code: format!("cordis/core-wasm-status-{status}"),
            message: format!("Core Wasm `cordis_plugin_entry` returned status {status}"),
        });
    }

    *core_live_slot.lock().await = Some(CoreWasmLiveStore {
        store,
        memory,
        alloc,
        free,
        service_dispatch,
    });
    drain_guard.armed = false;
    Ok(())
}

/// Live generation-scoped Wasm plugin instance (Wasm Component or Core Wasm
/// Module, dispatched automatically from binary magic).
pub struct WasmComponentInstance {
    engine: Arc<Engine>,
    component_linker: Arc<Linker<WasmStoreState>>,
    core_linker: Arc<CoreLinker<CoreWasmStoreState>>,
    compiled: CompiledWasmArtifact,
    live_stores: Arc<AtomicUsize>,
    derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
    component_slots: Arc<SyncMutex<Vec<Weak<AsyncMutex<WasmSlotState>>>>>,
    definition: WasmComponentDefinition,
    live_slot: SharedLiveSlot,
    core_live_slot: SharedCoreLiveSlot,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
}

impl ForeignInstance for WasmComponentInstance {
    type Error = WasmLoadError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        let engine = Arc::clone(&self.engine);
        let component_linker = Arc::clone(&self.component_linker);
        let core_linker = Arc::clone(&self.core_linker);
        let compiled = self.compiled.clone();
        let live_stores = Arc::clone(&self.live_stores);
        let derived_context_count = Arc::clone(&self.derived_context_count);
        let mut limits = self.limits.clone();
        let pooling_mem_err = if matches!(limits.allocation_mode, WasmAllocationMode::Pooling { .. })
            && let Some(cap) = self.definition.max_memory_bytes
            && cap > limits.max_memory_bytes
        {
            Some(WasmLoadError::Engine(format!(
                "plugin max_memory_bytes ({cap}) exceeds Pooling executor max_memory_bytes ({})",
                limits.max_memory_bytes
            )))
        } else {
            None
        };
        if let Some(cap) = self.definition.max_memory_bytes {
            limits.max_memory_bytes = cap;
        }
        let metrics = Arc::clone(&self.metrics);
        let mirrored_epoch = Arc::clone(&self.mirrored_epoch);
        let soft_yield_ticks = self.soft_yield_ticks;
        let execution_semaphore = Arc::clone(&self.execution_semaphore);
        let component_slots = Arc::clone(&self.component_slots);
        let grants = self.definition.granted_capabilities.clone();
        let config_codec = self.definition.config_codec;
        let config_bytes = self.definition.config_bytes.clone();
        let permission_checker = self.definition.permission_checker.clone();
        let host_env = self.definition.host_env.clone();
        let hibernatable = self.definition.hibernatable;
        let live_slot = Arc::clone(&self.live_slot);
        let core_live_slot = Arc::clone(&self.core_live_slot);
        let retained = Arc::clone(&self.retained);
        let open_streams = Arc::clone(&self.open_streams);
        let stream_cancel = Arc::clone(&self.stream_cancel);
        let stream_cancelled = Arc::clone(&self.stream_cancelled);

        Box::pin(async move {
            if let Some(err) = pooling_mem_err {
                return Err(err);
            }
            let _ = context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::serialized(),
            );

            let component = match compiled {
                CompiledWasmArtifact::CoreModule(module) => {
                    return activate_core_wasm_module(
                        engine,
                        core_linker,
                        module,
                        live_stores,
                        limits,
                        metrics,
                        grants,
                        config_bytes,
                        core_live_slot,
                        retained,
                        mirrored_epoch,
                        soft_yield_ticks,
                        execution_semaphore,
                        context,
                    )
                    .await;
                }
                CompiledWasmArtifact::Component(component) => component,
            };

            let _exec_permit = execution_semaphore
                .acquire()
                .await
                .map_err(|_| WasmLoadError::Engine("wasm execution semaphore closed".into()))?;

            let wasi_ctx = match permission_checker.clone() {
                Some(checker) => crate::wasi_permissions::build_confined_wasi_ctx(checker, &host_env)
                    .map_err(WasmLoadError::Engine)?,
                None => WasiCtxBuilder::new().build(),
            };

            live_stores.fetch_add(1, Ordering::AcqRel);
            let generation_id = NEXT_WASM_GENERATION.fetch_add(1, Ordering::Relaxed);
            struct DrainComponentRetainedOnErr {
                retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
                armed: bool,
            }
            impl Drop for DrainComponentRetainedOnErr {
                fn drop(&mut self) {
                    if self.armed {
                        let drained = std::mem::take(&mut *self.retained.lock());
                        drop(drained);
                    }
                }
            }
            let mut drain_guard = DrainComponentRetainedOnErr {
                retained: Arc::clone(&retained),
                armed: true,
            };
            let codec_cache = Arc::new(PortableCodecCache::new());
            let next_handle_id = Arc::new(AtomicU64::new(1));
            let publications = Arc::new(SyncMutex::new(HashMap::new()));
            let state = WasmStoreState {
                generation_id,
                context: context.clone(),
                grants: grants.clone(),
                live_slot: Arc::downgrade(&live_slot),
                retained: Arc::clone(&retained),
                next_listener_id: AtomicU32::new(0),
                codec_cache: Arc::clone(&codec_cache),
                next_handle_id: Arc::clone(&next_handle_id),
                publications: Arc::clone(&publications),
                open_streams: Arc::clone(&open_streams),
                stream_cancel: Arc::clone(&stream_cancel),
                stream_cancelled: Arc::clone(&stream_cancelled),
                realm_handles: SyncMutex::new(HashMap::new()),
                scope_handles: SyncMutex::new(HashMap::new()),
                derived_contexts: SyncMutex::new(HashMap::new()),
                derived_context_count: Arc::clone(&derived_context_count),
                live_stores: Arc::clone(&live_stores),
                limits: limits.clone(),
                metrics: Arc::clone(&metrics),
                store_limits: build_store_limits(&limits),
                wasi_ctx,
                resource_table: ResourceTable::new(),
                mirrored_epoch: Arc::clone(&mirrored_epoch),
                soft_yield_ticks,
                hard_deadline_epoch: u64::MAX,
                execution_semaphore: Arc::clone(&execution_semaphore),
            };
            let mut store = Store::new(&engine, state);
            store.limiter(|s| &mut s.store_limits);
            install_dual_threshold_epoch_callback(&mut store, Arc::clone(&mirrored_epoch));
            apply_store_quotas(&mut store, &limits, &mirrored_epoch, soft_yield_ticks)?;

            let instance = component_linker
                .instantiate_async(&mut store, &component)
                .await
                .map_err(|e| {
                    metrics.record_trap();
                    WasmLoadError::Trap {
                        phase: "instantiate",
                        detail: format!("{e:#}"),
                    }
                })?;

            let has_rehydrate = find_rehydrate_export(&mut store, &instance).is_some();

            let bindings = wit_bindings::Plugin::new(&mut store, &instance).map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "instantiate",
                    detail: format!("{e:#}"),
                }
            })?;

            // 1. Validate declared required capabilities before activation.
            let descriptor = bindings
                .cordis_plugin_guest()
                .call_descriptor(&mut store)
                .await
                .map_err(|e| {
                    metrics.record_trap();
                    WasmLoadError::Trap {
                        phase: "descriptor",
                        detail: format!("{e:#}"),
                    }
                })?;

            for req in &descriptor.required_capabilities {
                if !grants.iter().any(|g| g.permits(&req.name, &req.scope)) {
                    metrics.record_permission_denial();
                    return Err(WasmLoadError::CapabilityDenied {
                        name: req.name.clone(),
                        scope: req.scope.clone(),
                    });
                }
            }

            // 2. Run guest activate() with the slot marked active so reentrant
            //    self-calls into services or event listeners published during
            //    activation fail deterministically with `cordis/wasm-reentrant-call`.
            let slot_id = Arc::as_ptr(&live_slot) as usize;
            match with_active_wasm_slot(
                slot_id,
                bindings
                    .cordis_plugin_guest()
                    .call_activate(&mut store, dual_codec_to_wit(config_codec), &config_bytes),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    return Err(WasmLoadError::PluginFailed {
                        code: err.code,
                        message: err.message,
                    });
                }
                Err(trap) => {
                    metrics.record_trap();
                    return Err(WasmLoadError::Trap {
                        phase: "activate",
                        detail: format!("{trap:#}"),
                    });
                }
            }

            // Strictly opt-in hibernation: ONLY plugins that BOTH declare
            // `hibernatable = true` AND export a WIT `rehydrate()` entrypoint
            // receive a hibernation blueprint. Non-hibernatable stateful plugins
            // are NEVER evicted.
            let hibernation_blueprint = if hibernatable && has_rehydrate {
                Some(Box::new(WasmHibernationBlueprint {
                    engine,
                    component,
                    component_linker,
                    generation_id,
                    context,
                    grants,
                    live_slot: Arc::downgrade(&live_slot),
                    retained,
                    codec_cache,
                    next_handle_id,
                    publications,
                    open_streams,
                    stream_cancel,
                    stream_cancelled,
                    live_stores,
                    derived_context_count,
                    limits,
                    metrics,
                    permission_checker,
                    host_env,
                    mirrored_epoch,
                    soft_yield_ticks,
                    execution_semaphore: Arc::clone(&execution_semaphore),
                }))
            } else {
                None
            };

            *live_slot.lock().await = WasmSlotState::Live(WasmLiveStore {
                store,
                bindings,
                hibernation_blueprint,
            });
            {
                let mut slots = component_slots.lock();
                slots.retain(|w| w.strong_count() > 0);
                slots.push(Arc::downgrade(&live_slot));
            }
            drain_guard.armed = false;
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            // Cancel and close all streams owned by this instance BEFORE awaiting
            // `self.live_slot.lock()` so blocked `stream_send`/`stream_recv` calls
            // unwind immediately and never stall Fiber disposal.
            self.stream_cancelled.store(true, Ordering::Release);
            self.stream_cancel.notify_waiters();
            let streams_to_close = std::mem::take(&mut *self.open_streams.lock());
            let reg = host_stream_registry();
            for (tx_handle, rx_handle) in streams_to_close {
                let _ = reg.close(rx_handle);
                let _ = reg.close(tx_handle);
            }

            let drained = std::mem::take(&mut *self.retained.lock());
            drop(drained);
            let slot_state = {
                let mut guard = self.live_slot.lock().await;
                std::mem::replace(&mut *guard, WasmSlotState::Closed)
            };
            let late_streams = std::mem::take(&mut *self.open_streams.lock());
            for (tx_handle, rx_handle) in late_streams {
                let _ = reg.close(rx_handle);
                let _ = reg.close(tx_handle);
            }
            if let WasmSlotState::Live(mut live) = slot_state {
                let _exec_permit = self.execution_semaphore.acquire().await.ok();
                refill_store_quotas(
                    &mut live.store,
                    &self.limits,
                    &self.mirrored_epoch,
                    self.soft_yield_ticks,
                );
                if live
                    .bindings
                    .cordis_plugin_guest()
                    .call_dispose(&mut live.store, WitCloseReason::Dispose)
                    .await
                    .is_err()
                {
                    self.metrics.record_trap();
                }
                drop(live);
            }
            let core_live = {
                let mut guard = self.core_live_slot.lock().await;
                guard.take()
            };
            drop(core_live);
            Ok(())
        })
    }
}

struct EpochTickerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EpochTickerGuard {
    fn spawn(engine: &Arc<Engine>, mirrored_epoch: Arc<AtomicU64>, interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let engine_weak = Arc::downgrade(engine);
        let sleep_step = interval.min(Duration::from_millis(25)).max(Duration::from_millis(1));
        let handle = std::thread::Builder::new()
            .name("cordis-wasm-epoch".into())
            .spawn(move || {
                let mut elapsed = Duration::ZERO;
                while !stop_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(sleep_step);
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    elapsed = elapsed.saturating_add(sleep_step);
                    if elapsed >= interval {
                        elapsed = Duration::ZERO;
                        let Some(engine) = engine_weak.upgrade() else {
                            break;
                        };
                        mirrored_epoch.fetch_add(1, Ordering::AcqRel);
                        engine.increment_epoch();
                    }
                }
            })
            .ok();
        Self { stop, handle }
    }
}

impl Drop for EpochTickerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn load_or_compile_component_sync(
    engine: &Engine,
    wasm_bytes: &[u8],
    cwasm_cache_dir: Option<&Path>,
    cwasm_stats: &CwasmCacheStats,
) -> Result<Arc<Component>, WasmLoadError> {
    if let Some(cache_dir) = cwasm_cache_dir {
        match validate_cwasm_cache_dir_impl(cache_dir) {
            Ok(()) => {
                let key = cwasm_cache_key(engine, WasmArtifactKind::Component, wasm_bytes);
                let cache_path = cache_dir.join(format!("{}.cwasm", hex_encode_32(&key)));
                if cache_path.exists() {
                    match validate_cwasm_cache_file_impl(&cache_path) {
                        Ok(()) => {
                            // SAFETY: `cache_dir` and `cache_path` were validated for
                            // owner-only permissions (`0o700` / `0o600`), non-symlink,
                            // and matching EUID, and the cache key binds
                            // `engine.precompile_compatibility_hash()` + `wasm_bytes`.
                            match unsafe { Component::deserialize_file(engine, &cache_path) } {
                                Ok(component) => {
                                    cwasm_stats.hits.fetch_add(1, Ordering::Relaxed);
                                    return Ok(Arc::new(component));
                                }
                                Err(_) => {
                                    cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(_) => {
                            cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else {
                    cwasm_stats.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(_) => {
                if cache_dir.exists() {
                    cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                } else {
                    cwasm_stats.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    let component = Component::new(engine, wasm_bytes)
        .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))?;

    if let Some(cache_dir) = cwasm_cache_dir {
        let key = cwasm_cache_key(engine, WasmArtifactKind::Component, wasm_bytes);
        let cache_path = cache_dir.join(format!("{}.cwasm", hex_encode_32(&key)));
        if let Ok(serialized) = component.serialize() {
            if write_cwasm_atomic(cache_dir, &cache_path, &serialized).is_err() {
                cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    Ok(Arc::new(component))
}

fn load_or_compile_module_sync(
    engine: &Engine,
    wasm_bytes: &[u8],
    cwasm_cache_dir: Option<&Path>,
    cwasm_stats: &CwasmCacheStats,
) -> Result<Arc<Module>, WasmLoadError> {
    if let Some(cache_dir) = cwasm_cache_dir {
        match validate_cwasm_cache_dir_impl(cache_dir) {
            Ok(()) => {
                let key = cwasm_cache_key(engine, WasmArtifactKind::CoreModule, wasm_bytes);
                let cache_path = cache_dir.join(format!("{}.cwasm", hex_encode_32(&key)));
                if cache_path.exists() {
                    match validate_cwasm_cache_file_impl(&cache_path) {
                        Ok(()) => {
                            // SAFETY: `cache_dir` and `cache_path` were validated for
                            // owner-only permissions (`0o700` / `0o600`), non-symlink,
                            // and matching EUID, and the cache key binds
                            // `engine.precompile_compatibility_hash()` + `wasm_bytes`.
                            match unsafe { Module::deserialize_file(engine, &cache_path) } {
                                Ok(module) => {
                                    cwasm_stats.hits.fetch_add(1, Ordering::Relaxed);
                                    return Ok(Arc::new(module));
                                }
                                Err(_) => {
                                    cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(_) => {
                            cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else {
                    cwasm_stats.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(_) => {
                if cache_dir.exists() {
                    cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                } else {
                    cwasm_stats.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    let module = Module::new(engine, wasm_bytes)
        .map_err(|e| WasmLoadError::InvalidBinary(format!("core wasm compile failed: {e:#}")))?;

    if let Some(cache_dir) = cwasm_cache_dir {
        let key = cwasm_cache_key(engine, WasmArtifactKind::CoreModule, wasm_bytes);
        let cache_path = cache_dir.join(format!("{}.cwasm", hex_encode_32(&key)));
        if let Ok(serialized) = module.serialize() {
            if write_cwasm_atomic(cache_dir, &cache_path, &serialized).is_err() {
                cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    Ok(Arc::new(module))
}

/// Executor hosting standard Wasm Components (`cordis:plugin@0.2.0`) and
/// C-symbol Core Wasm Modules (`c_abi_v1`), routing automatically by inspecting
/// the 8-byte Wasm binary header.
#[derive(Clone)]
pub struct WasmtimeExecutor {
    engine: Arc<Engine>,
    component_linker: Arc<Linker<WasmStoreState>>,
    core_linker: Arc<CoreLinker<CoreWasmStoreState>>,
    component_cache: Arc<SyncMutex<HashMap<[u8; 32], Weak<Component>>>>,
    module_cache: Arc<SyncMutex<HashMap<[u8; 32], Weak<Module>>>>,
    cwasm_cache_dir: Option<PathBuf>,
    cwasm_stats: Arc<CwasmCacheStats>,
    live_stores: Arc<AtomicUsize>,
    derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    _epoch_ticker: Arc<EpochTickerGuard>,
    execution_semaphore: Arc<Semaphore>,
    max_concurrent_executions: usize,
    #[allow(clippy::disallowed_types)]
    component_slots: Arc<SyncMutex<Vec<Weak<AsyncMutex<WasmSlotState>>>>>,
}

impl WasmtimeExecutor {
    /// Construct a new [`WasmtimeExecutor`] with the Default Low-Footprint
    /// Profile (`epoch_interruption(true)`, `consume_fuel(false)`, 2 MiB linear
    /// memory ceiling, 256 KiB async stack / 128 KiB Wasm stack, 32 concurrent
    /// executions).
    pub fn new() -> Result<Self, WasmLoadError> {
        let low_footprint = WasmResourceLimits {
            max_memory_bytes: DEFAULT_LOW_FOOTPRINT_MEMORY_BYTES,
            fuel_budget: None,
            fuel_async_yield_interval: None,
            epoch_deadline_ticks: Some(DEFAULT_HARD_DEADLINE_TICKS),
            ..WasmResourceLimits::default()
        };
        Self::with_limits(low_footprint)
    }

    /// Construct a new [`WasmtimeExecutor`] enforcing explicit
    /// [`WasmResourceLimits`] (memory ceiling, optional fuel budget, async
    /// yield interval, and dual-threshold epoch interruption).
    pub fn with_limits(limits: WasmResourceLimits) -> Result<Self, WasmLoadError> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);
        config.async_stack_size(DEFAULT_ASYNC_STACK_SIZE_BYTES);
        config.max_wasm_stack(DEFAULT_MAX_WASM_STACK_BYTES);
        if limits.fuel_budget.is_some() || limits.fuel_async_yield_interval.is_some() {
            config.consume_fuel(true);
        }
        #[cfg(target_pointer_width = "64")]
        if let WasmAllocationMode::Pooling {
            max_concurrent_instances,
            max_memories,
            max_tables,
        } = limits.allocation_mode
        {
            let mut pool = wasmtime::PoolingAllocationConfig::default();
            pool.total_component_instances(max_concurrent_instances);
            pool.total_core_instances(max_concurrent_instances.saturating_mul(8));
            pool.total_memories(max_memories);
            pool.total_tables(max_tables);
            pool.total_stacks(max_concurrent_instances);
            pool.max_memory_size(limits.max_memory_bytes);
            pool.table_elements(limits.max_table_elements as usize);
            config.allocation_strategy(wasmtime::InstanceAllocationStrategy::Pooling(pool));
        }
        #[cfg(not(target_pointer_width = "64"))]
        if matches!(limits.allocation_mode, WasmAllocationMode::Pooling { .. }) {
            return Err(WasmLoadError::Engine(
                "WasmAllocationMode::Pooling is only supported on 64-bit targets".to_owned(),
            ));
        }
        let engine = Arc::new(
            Engine::new(&config).map_err(|e| WasmLoadError::Engine(e.to_string()))?,
        );
        let component_linker = build_component_linker(&engine)?;
        let core_linker = build_core_linker(&engine)?;
        let mirrored_epoch = Arc::new(AtomicU64::new(0));
        let epoch_ticker = Arc::new(EpochTickerGuard::spawn(
            &engine,
            Arc::clone(&mirrored_epoch),
            DEFAULT_EPOCH_TICK_INTERVAL,
        ));
        Ok(Self {
            engine,
            component_linker,
            core_linker,
            component_cache: Arc::new(SyncMutex::new(HashMap::new())),
            module_cache: Arc::new(SyncMutex::new(HashMap::new())),
            cwasm_cache_dir: None,
            cwasm_stats: Arc::new(CwasmCacheStats::default()),
            live_stores: Arc::new(AtomicUsize::new(0)),
            derived_context_count: Arc::new(AtomicUsize::new(0)),
            limits,
            metrics: Arc::new(ExecutorMetrics::new()),
            mirrored_epoch,
            soft_yield_ticks: DEFAULT_SOFT_YIELD_TICKS,
            _epoch_ticker: epoch_ticker,
            execution_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_EXECUTIONS)),
            max_concurrent_executions: DEFAULT_MAX_CONCURRENT_EXECUTIONS,
            component_slots: Arc::new(SyncMutex::new(Vec::new())),
        })
    }

    /// Configure an optional hardened `.cwasm` precompilation disk cache
    /// directory (`0o700` owner-only on Unix).
    pub fn with_cwasm_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwasm_cache_dir = Some(dir.into());
        self
    }

    /// Configure the host-side concurrency semaphore ceiling for simultaneous
    /// Wasm executions.
    pub fn with_max_concurrent_executions(mut self, max_concurrent: usize) -> Self {
        let cap = max_concurrent.max(1);
        self.max_concurrent_executions = cap;
        self.execution_semaphore = Arc::new(Semaphore::new(cap));
        self
    }

    /// Configure the soft cooperative yield interval (in epoch ticks) used by
    /// the dual-threshold `epoch_deadline_callback`.
    pub fn with_soft_yield_ticks(mut self, ticks: u64) -> Self {
        self.soft_yield_ticks = ticks.max(1);
        self
    }

    /// Configure the background epoch ticker interval.
    pub fn with_epoch_tick_interval(mut self, interval: Duration) -> Self {
        let interval = interval.max(Duration::from_millis(1));
        self._epoch_ticker = Arc::new(EpochTickerGuard::spawn(
            &self.engine,
            Arc::clone(&self.mirrored_epoch),
            interval,
        ));
        self
    }

    /// Validate that `dir` satisfies `.cwasm` cache security requirements
    /// (non-symlink directory, owner-only `0o700` permissions and matching EUID
    /// on Unix).
    pub fn validate_cwasm_cache_dir(dir: &Path) -> Result<(), WasmLoadError> {
        validate_cwasm_cache_dir_impl(dir)
    }

    /// Returns the configured [`WasmResourceLimits`].
    pub fn limits(&self) -> &WasmResourceLimits {
        &self.limits
    }

    /// Returns the configured concurrency semaphore cap.
    pub fn max_concurrent_executions(&self) -> usize {
        self.max_concurrent_executions
    }

    /// Returns the shared lock-free [`ExecutorMetrics`] counters.
    pub fn metrics(&self) -> &Arc<ExecutorMetrics> {
        &self.metrics
    }

    /// Advances the Wasmtime engine epoch and mirrored epoch counter by 1 tick
    /// for cooperative yield and hard deadline interruption.
    pub fn increment_epoch(&self) {
        self.mirrored_epoch.fetch_add(1, Ordering::AcqRel);
        self.engine.increment_epoch();
    }

    /// Returns the current mirrored epoch counter value.
    pub fn current_epoch(&self) -> u64 {
        self.mirrored_epoch.load(Ordering::Acquire)
    }

    /// Number of currently live Wasmtime [`Store`] instances across all active
    /// generations. Drops to `0` once all generations have been disposed,
    /// hibernated, cancelled, or trapped.
    pub fn live_store_count(&self) -> usize {
        self.live_stores.load(Ordering::Acquire)
    }

    /// Number of currently live derived Wasm `Context` handles across all
    /// active component stores (must drop to `0` after handle drop / disposal).
    pub fn derived_context_count(&self) -> usize {
        self.derived_context_count.load(Ordering::Acquire)
    }

    /// Number of currently live, upgradeable deduplicated `Component` entries
    /// held in the content-hash `Weak<Component>` cache.
    pub fn cached_component_count(&self) -> usize {
        let mut cache = self.component_cache.lock();
        cache.retain(|_, w| w.strong_count() > 0);
        cache.len()
    }

    /// Number of currently live, upgradeable deduplicated Core `Module` entries
    /// held in the content-hash `Weak<Module>` cache.
    pub fn cached_module_count(&self) -> usize {
        let mut cache = self.module_cache.lock();
        cache.retain(|_, w| w.strong_count() > 0);
        cache.len()
    }

    /// Total successful `.cwasm` disk cache deserialization hits.
    pub fn cwasm_cache_hits(&self) -> u64 {
        self.cwasm_stats.hits.load(Ordering::Relaxed)
    }

    /// Total `.cwasm` disk cache misses that fell back to fresh compilation.
    pub fn cwasm_cache_misses(&self) -> u64 {
        self.cwasm_stats.misses.load(Ordering::Relaxed)
    }

    /// Total `.cwasm` disk cache rejections due to insecure permissions,
    /// wrong owner, symlinks, or invalid/incompatible precompiled artifacts.
    pub fn cwasm_cache_rejections(&self) -> u64 {
        self.cwasm_stats.rejections.load(Ordering::Relaxed)
    }

    /// Access the underlying shared Wasmtime [`Engine`].
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Precompile (or retrieve from the content-hash `Weak<Component>` dedup
    /// cache or hardened `.cwasm` disk cache) a Wasm Component on a blocking
    /// thread pool worker.
    pub async fn get_or_compile_component(
        &self,
        wasm_bytes: Arc<[u8]>,
    ) -> Result<Arc<Component>, WasmLoadError> {
        let hash = content_hash_bytes(&wasm_bytes);
        if let Some(existing) = self
            .component_cache
            .lock()
            .get(&hash)
            .and_then(Weak::upgrade)
        {
            return Ok(existing);
        }

        let engine = Arc::clone(&self.engine);
        let bytes = Arc::clone(&wasm_bytes);
        let cache_dir = self.cwasm_cache_dir.clone();
        let stats = Arc::clone(&self.cwasm_stats);
        let compiled = tokio::task::spawn_blocking(move || {
            load_or_compile_component_sync(&engine, &bytes, cache_dir.as_deref(), &stats)
        })
        .await
        .map_err(|e| WasmLoadError::Engine(format!("wasm precompile task failed: {e}")))??;

        let mut cache = self.component_cache.lock();
        if let Some(existing) = cache.get(&hash).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        cache.retain(|_, w| w.strong_count() > 0);
        cache.insert(hash, Arc::downgrade(&compiled));
        Ok(compiled)
    }

    /// Precompile (or retrieve from the content-hash `Weak<Module>` dedup
    /// cache or hardened `.cwasm` disk cache) a Core Wasm Module on a blocking
    /// thread pool worker.
    pub async fn get_or_compile_module(
        &self,
        wasm_bytes: Arc<[u8]>,
    ) -> Result<Arc<Module>, WasmLoadError> {
        let hash = content_hash_bytes(&wasm_bytes);
        if let Some(existing) = self.module_cache.lock().get(&hash).and_then(Weak::upgrade) {
            return Ok(existing);
        }

        let engine = Arc::clone(&self.engine);
        let bytes = Arc::clone(&wasm_bytes);
        let cache_dir = self.cwasm_cache_dir.clone();
        let stats = Arc::clone(&self.cwasm_stats);
        let compiled = tokio::task::spawn_blocking(move || {
            load_or_compile_module_sync(&engine, &bytes, cache_dir.as_deref(), &stats)
        })
        .await
        .map_err(|e| WasmLoadError::Engine(format!("core wasm precompile task failed: {e}")))??;

        let mut cache = self.module_cache.lock();
        if let Some(existing) = cache.get(&hash).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        cache.retain(|_, w| w.strong_count() > 0);
        cache.insert(hash, Arc::downgrade(&compiled));
        Ok(compiled)
    }

    /// Evict idle `Store`s for plugins that explicitly opted into hibernation
    /// (`hibernatable = true` AND exported WIT `rehydrate()`).
    ///
    /// Non-hibernatable stateful plugins and currently executing plugins are
    /// NEVER evicted. Returns the number of newly hibernated plugins.
    pub async fn hibernate_idle_plugins(&self) -> usize {
        let slots: Vec<SharedLiveSlot> = {
            let mut guard = self.component_slots.lock();
            guard.retain(|w| w.strong_count() > 0);
            guard.iter().filter_map(Weak::upgrade).collect()
        };
        let mut evicted = 0usize;
        for slot in slots {
            let Ok(mut state) = slot.try_lock() else {
                continue;
            };
            if let WasmSlotState::Live(ref mut live) = *state
                && let Some(bp) = live.hibernation_blueprint.take()
            {
                bp.codec_cache.clear();
                *state = WasmSlotState::Hibernated(bp);
                evicted += 1;
            }
        }
        evicted
    }

    /// Number of active component plugins currently in the hibernated state
    /// (zero resident `Store`, ready to wake via `rehydrate()`).
    pub fn hibernated_plugin_count(&self) -> usize {
        let slots: Vec<SharedLiveSlot> = {
            let mut guard = self.component_slots.lock();
            guard.retain(|w| w.strong_count() > 0);
            guard.iter().filter_map(Weak::upgrade).collect()
        };
        let mut count = 0usize;
        for slot in slots {
            if let Ok(state) = slot.try_lock()
                && matches!(*state, WasmSlotState::Hibernated(_))
            {
                count += 1;
            }
        }
        count
    }

    /// Wrap this executor as a `cordis-core` [`ForeignPlugin`].
    pub fn plugin(&self, name: impl Into<String>, inject: InjectSpec) -> ForeignPlugin<Self> {
        ForeignPlugin::new(name, Arc::new(self.clone())).with_inject(inject)
    }

    /// Validate a [`WasmComponentDefinition`] and seal a [`PreparedPlugin`]
    /// ready for `root.spawn(...)`.
    pub fn prepare_plugin(
        &self,
        definition: WasmComponentDefinition,
    ) -> Result<PreparedPlugin, WasmLoadError> {
        let mut inject_specs = definition.inject.clone().into_iter();
        let primary_inject = inject_specs.next().unwrap_or_else(InjectSpec::none);
        let plugin = self.plugin(definition.name.clone(), primary_inject);
        let input = plugin.prepare(definition)?;
        let mut prepared = PreparedPlugin::from_input(plugin, input);
        for extra in inject_specs {
            prepared = prepared.with_inject_overlay(extra);
        }
        Ok(prepared)
    }

    /// Validate a [`WasmComponentDefinition`] and seal a [`PreparedChange`]
    /// ready for hot-reload `FiberHandle::update` / `era_swap`.
    pub fn prepare_change(
        &self,
        definition: WasmComponentDefinition,
    ) -> Result<PreparedChange, WasmLoadError> {
        Ok(self.prepare_plugin(definition)?.into_change())
    }
}

impl PluginExecutor for WasmtimeExecutor {
    type Config = WasmComponentDefinition;
    type Definition = WasmComponentDefinition;
    type Instance = WasmComponentInstance;
    type Error = WasmLoadError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        let _kind = detect_wasm_artifact_kind(&config.wasm_bytes)?;
        if matches!(
            self.limits.allocation_mode,
            WasmAllocationMode::Pooling { .. }
        ) && let Some(cap) = config.max_memory_bytes
            && cap > self.limits.max_memory_bytes
        {
            return Err(WasmLoadError::Engine(format!(
                "plugin max_memory_bytes ({cap}) exceeds Pooling executor max_memory_bytes ({})",
                self.limits.max_memory_bytes
            )));
        }
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let executor = self.clone();
        Box::pin(async move {
            let compiled = match definition.artifact_kind {
                WasmArtifactKind::Component => CompiledWasmArtifact::Component(
                    executor
                        .get_or_compile_component(Arc::clone(&definition.wasm_bytes))
                        .await?,
                ),
                WasmArtifactKind::CoreModule => CompiledWasmArtifact::CoreModule(
                    executor
                        .get_or_compile_module(Arc::clone(&definition.wasm_bytes))
                        .await?,
                ),
            };
            Ok(WasmComponentInstance {
                engine: Arc::clone(&executor.engine),
                component_linker: Arc::clone(&executor.component_linker),
                core_linker: Arc::clone(&executor.core_linker),
                compiled,
                live_stores: Arc::clone(&executor.live_stores),
                derived_context_count: Arc::clone(&executor.derived_context_count),
                limits: executor.limits.clone(),
                metrics: Arc::clone(&executor.metrics),
                mirrored_epoch: Arc::clone(&executor.mirrored_epoch),
                soft_yield_ticks: executor.soft_yield_ticks,
                execution_semaphore: Arc::clone(&executor.execution_semaphore),
                component_slots: Arc::clone(&executor.component_slots),
                definition,
                #[allow(clippy::disallowed_types)]
                live_slot: Arc::new(AsyncMutex::new(WasmSlotState::Closed)),
                #[allow(clippy::disallowed_types)]
                core_live_slot: Arc::new(AsyncMutex::new(None)),
                retained: Arc::new(SyncMutex::new(Vec::new())),
                open_streams: Arc::new(SyncMutex::new(Vec::new())),
                stream_cancel: Arc::new(Notify::new()),
                stream_cancelled: Arc::new(AtomicBool::new(false)),
            })
        })
    }
}
