//! Wasmtime Component Model plugin executor (`cordis:plugin@0.3.0`).
//!
//! Instantiates a fresh Wasmtime [`Store`] per Cordis Fiber generation,
//! enforces explicit host capability grants, negotiates multi-codec
//! `Portable` Services (`rkyv`, `CBOR`, `JSON`, `postcard`), bridges scoped
//! Events via Component Model resources, and guarantees zero leaked Stores on
//! trap, cancellation, or disposal.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use sha2::Digest as _;

use cordis_bundle::WasmBundleExtension;
use cordis_bundle::safe_fs::{self, OwnershipPolicy};
use cordis_core::event::{
    DispatchError, ListenerRegistration, OpaqueWirePayload, QueryOutcome, Routing, WireBytes,
    mapper, observer, responder,
};
use cordis_core::service::{
    MultiLaneServicePublication, PortableContract, PortableServiceFailure, ServiceName,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::{ContainerDirs, PluginAuthority};
use parking_lot::{Condvar, Mutex as SyncMutex};
use thiserror::Error;
// Wasmtime `Store` async invocations require holding exclusive store access across `.await`.
#[allow(clippy::disallowed_types)]
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{Notify, Semaphore};
use cordis_plugin_abi::c_abi_v1::{
    CODEC_MASK_POLYGLOT, ERR_CODE_EVENT_CODEC_CHANGED, LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE,
    LISTENER_FLAG_PREPEND, STATUS_INTERNAL, STATUS_INVALID_ARG, STATUS_OK,
    STATUS_PERMISSION_DENIED, STATUS_UNAVAILABLE, SYMBOL_ALLOC, SYMBOL_ENTRY, SYMBOL_FREE,
    SYMBOL_HOST_CALL, SYMBOL_SERVICE_DISPATCH,
};
use cordis_plugin_abi::stabby_v1::AbiBytes;
use cordis_plugin_abi::v1::WireCodec;
use wasmtime::component::{Component, HasSelf, Linker, Resource, ResourceTable};
use wasmtime::{
    Caller, Config, Engine, Linker as CoreLinker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc, UpdateDeadline,
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use crate::c_abi_executor::dispatch_c_abi_host_op_async;
use crate::sandbox::{ExecutionGuard, ExecutorMetrics, WasmAllocationMode, WasmResourceLimits};
use crate::stream::{CordisStreamLimits, HostStreamRegistry};
use crate::wasi_permissions::{
    DescriptorPermissionError, check_domain_authority_capability,
    check_scoped_authority_capability, current_host_caller_authority, default_restricted_authority,
    validate_descriptor_permissions_json, with_host_caller_authority,
};

use crate::dual_lane::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ExecutorCleanupError,
    MAX_HOST_HANDLES_PER_PLUGIN, MAX_PORTABLE_PAYLOAD_BYTES, PortableCodecCache,
    RetainedServicePublication, decode_cbor_bounded, default_portable_contract,
    listener_options_from_flags, provide_codec_service, provide_codec_service_with_fingerprint,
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
        with: {
            "cordis:plugin/host.registration": super::WasmRegistration,
            "cordis:plugin/host.service-realm": super::WasmServiceRealm,
            "cordis:plugin/host.scope": super::WasmScope,
            "cordis:plugin/host.stream-tx": super::WasmStreamTx,
            "cordis:plugin/host.stream-rx": super::WasmStreamRx,
            "cordis:plugin/host.context": super::WasmContextResource,
        },
    });
}

use wit_bindings::cordis::plugin::host::{
    self as wit_host, RealmMapping as WitRealmMapping, StreamPair as WitStreamPair,
};
use wit_bindings::cordis::plugin::types::{
    CloseReason as WitCloseReason, Codec as WitCodec, ContainerDirKind as WitContainerDirKind,
    EventEnvelope as WitEventEnvelope, EventRole as WitEventRole, ListenerFlags as WitListenerFlags,
    LogLevel as WitLogLevel, PluginError as WitPluginError, ServiceEnvelope as WitServiceEnvelope,
    StatusCode as WitStatusCode, StreamFrame as WitStreamFrame,
};

#[derive(Debug, Error)]
#[error("{0}")]
struct WasmEventError(String);

/// Canonical WIT package coordinate for the fixed Cordis framework world.
pub const CORDIS_WIT_PACKAGE: &str = "cordis:plugin@0.3.0";

/// Maximum `.cwasm` precompiled artifact size accepted from the disk cache (128 MiB).
const MAX_CWASM_CACHE_BYTES: u64 = 128 * 1024 * 1024;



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
    /// One or more cleanup steps failed during Wasm instance teardown (`AP-63`).
    #[error("wasm cleanup failed: {0}")]
    Cleanup(#[from] ExecutorCleanupError),
}

/// Typed outcome returned when waking a hibernated Wasm component store (`AP-78`).
#[derive(Debug, Error)]
pub enum RehydrateError {
    /// The guest's `rehydrate()` returned a structured plugin error; the slot
    /// remains hibernated and can be retried.
    #[error("wasm rehydrate plugin error ({code}): {message}")]
    Plugin {
        /// Machine-readable plugin error code.
        code: String,
        /// Human-readable diagnostic message.
        message: String,
    },
    /// Instantiation or `rehydrate()` trapped or failed fatally; the slot has
    /// been permanently transitioned to `Closed`.
    #[error("wasm rehydrate fatal failure: {0}")]
    Fatal(String),
    /// The Wasm store slot was already closed.
    #[error("wasm store is no longer live")]
    Closed,
}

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
/// `cordis:plugin@0.3.0` or a C-symbol Core Wasm Module targeting `c_abi_v1`)
/// bound to [`WasmtimeExecutor`].
#[derive(Clone)]
pub struct WasmComponentDefinition {
    id: String,
    name: String,
    wasm_bytes: Arc<[u8]>,
    artifact_kind: WasmArtifactKind,
    config_codec: CodecId,
    config_bytes: Vec<u8>,
    inject: Vec<InjectSpec>,
    authority: Arc<PluginAuthority>,
    host_env: BTreeMap<String, String>,
    hibernatable: bool,
    max_memory_bytes: Option<u64>,
    cache_compiled_module: Option<bool>,
}

impl WasmComponentDefinition {
    /// Create a new Wasm plugin definition from compiled `.wasm` bytes,
    /// classifying Component vs Core Module automatically from the 8-byte
    /// binary header.
    ///
    /// Defaults to a fail-closed deny-all [`PluginAuthority`]; callers must
    /// attach explicit grants via [`Self::with_authority`] for privileged
    /// WASI or Cordis hostcalls.
    pub fn from_bytes(
        id: impl Into<String>,
        name: impl Into<String>,
        wasm_bytes: impl Into<Vec<u8>>,
    ) -> Result<Self, WasmLoadError> {
        let bytes = wasm_bytes.into();
        let artifact_kind = detect_wasm_artifact_kind(&bytes)?;
        let id = id.into();
        let authority = default_restricted_authority(&id);
        Ok(Self {
            id,
            name: name.into(),
            wasm_bytes: Arc::from(bytes),
            artifact_kind,
            config_codec: CodecId::Json,
            config_bytes: b"{}".to_vec(),
            inject: Vec::new(),
            authority,
            host_env: BTreeMap::new(),
            hibernatable: false,
            max_memory_bytes: None,
            cache_compiled_module: None,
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

    /// Declare `cordis-core` Service injection dependencies for this Fiber.
    pub fn with_inject(mut self, inject: Vec<InjectSpec>) -> Self {
        self.inject = inject;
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

    /// Return the fail-closed [`PluginAuthority`] governing this plugin.
    pub fn authority(&self) -> &Arc<PluginAuthority> {
        &self.authority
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
    pub fn with_max_memory_bytes(mut self, max_memory_bytes: u64) -> Self {
        self.max_memory_bytes = Some(max_memory_bytes);
        self
    }

    /// Return the optional per-plugin linear memory ceiling override.
    pub fn max_memory_bytes(&self) -> Option<u64> {
        self.max_memory_bytes
    }

    /// Override the fail-closed [`PluginAuthority`] for `caller_plugin_id`,
    /// `caller_has_permission`, `container_dir`, Cordis hostcalls, and WASI
    /// confinement (`AP-70`).
    pub fn with_authority(mut self, authority: Arc<PluginAuthority>) -> Self {
        self.authority = authority;
        self
    }

    /// Attach scoped [`ContainerDirs`] for WASI preopens and `container_dir` hostcalls.
    pub fn with_container_dirs(mut self, container_dirs: ContainerDirs) -> Self {
        self.authority = Arc::new(self.authority.with_container_dirs(Some(container_dirs)));
        self
    }

    /// Override whether `.cwasm` disk caching is used for this plugin's compiled artifact.
    pub fn with_cache_compiled_module(mut self, enabled: bool) -> Self {
        self.cache_compiled_module = Some(enabled);
        self
    }

    /// Return the optional per-plugin `.cwasm` disk cache override.
    pub fn cache_compiled_module(&self) -> Option<bool> {
        self.cache_compiled_module
    }

    /// Apply load-time Wasm settings from a [`WasmBundleExtension`] (`AP-33`).
    pub fn with_bundle_extension(mut self, ext: &WasmBundleExtension) -> Self {
        self.hibernatable = ext.hibernatable;
        self.max_memory_bytes = Some(ext.max_memory_bytes);
        self.cache_compiled_module = Some(ext.cache_compiled_module);
        self
    }
}

static NEXT_WASM_GENERATION: AtomicU64 = AtomicU64::new(1);

fn portable_contract_for_id(contract_id: &str) -> Result<PortableContract, WitPluginError> {
    default_portable_contract(contract_id)
        .map_err(|e| plugin_err_with_status(WitStatusCode::InvalidArg, "cordis/invalid-contract", e))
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

fn plugin_err_with_status(
    status: WitStatusCode,
    code: impl Into<String>,
    message: impl Into<String>,
) -> WitPluginError {
    WitPluginError {
        status,
        code: code.into(),
        message: message.into(),
    }
}

fn plugin_err(code: impl Into<String>, message: impl Into<String>) -> WitPluginError {
    plugin_err_with_status(WitStatusCode::Internal, code, message)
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
                match decode_cbor_bounded::<serde_json::Value>(bytes) {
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

fn validate_cwasm_cache_dir_impl(dir: &Path) -> Result<(), WasmLoadError> {
    let dir_file = safe_fs::open_dir_nofollow(dir).map_err(|err| match err {
        safe_fs::SafeFsError::Io { source, .. } => WasmLoadError::Io(source),
        other => WasmLoadError::Engine(format!(
            "cwasm cache directory `{}` must be a real non-symlink directory: {other}",
            dir.display()
        )),
    })?;
    safe_fs::verify_open_dir_security(&dir_file, dir, OwnershipPolicy::private_owner_only())
        .map_err(|err| WasmLoadError::Engine(format!("cwasm cache directory rejected: {err}")))
}

fn read_verified_cwasm_cache_file(path: &Path) -> Result<Vec<u8>, WasmLoadError> {
    let mut file = safe_fs::open_regular_file(path, safe_fs::SymlinkPolicy::NoFollow)
        .map_err(|err| WasmLoadError::Engine(format!("cwasm cache file rejected: {err}")))?;
    safe_fs::verify_open_file_security(&file, path, OwnershipPolicy::private_owner_only())
        .map_err(|err| WasmLoadError::Engine(format!("cwasm cache file rejected: {err}")))?;
    safe_fs::read_open_file_bounded(&mut file, path, MAX_CWASM_CACHE_BYTES)
        .map_err(|err| WasmLoadError::Engine(format!("cwasm cache read failed: {err}")))
}

fn ensure_cwasm_cache_dir_impl(dir: &Path) -> Result<(), WasmLoadError> {
    match validate_cwasm_cache_dir_impl(dir) {
        Ok(()) => Ok(()),
        Err(WasmLoadError::Io(_)) => {
            safe_fs::ensure_private_dir(dir)?;
            validate_cwasm_cache_dir_impl(dir)
        }
        Err(err) => Err(err),
    }
}

fn write_cwasm_atomic(dir: &Path, final_path: &Path, bytes: &[u8]) -> Result<(), WasmLoadError> {
    ensure_cwasm_cache_dir_impl(dir)?;
    safe_fs::write_file_atomic(final_path, bytes, 0o600).map_err(|err| match err {
        safe_fs::SafeFsError::Io { source, .. } => WasmLoadError::Io(source),
        other => WasmLoadError::Engine(format!("cwasm cache write rejected: {other}")),
    })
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
    if let Some(iface_idx) = instance.get_export_index(&mut *store, None, "cordis:plugin/guest@0.3.0")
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

enum RegistrationKind {
    Service(u64),
    Event(u64),
}

/// Host-side representation of the WIT `registration` resource.
pub struct WasmRegistration {
    kind: RegistrationKind,
}

/// Host-side representation of the WIT `service-realm` resource.
pub struct WasmServiceRealm {
    realm: cordis_core::ServiceRealm,
}

/// Host-side representation of the WIT `scope` resource.
pub struct WasmScope {
    _scope: cordis_core::event::Scope,
}

/// Host-side representation of the WIT `stream-tx` resource.
pub struct WasmStreamTx {
    handle: u64,
}

/// Host-side representation of the WIT `stream-rx` resource.
pub struct WasmStreamRx {
    handle: u64,
}

/// Host-side representation of the WIT `context` resource.
pub struct WasmContextResource {
    realm_key: u64,
    context: ForeignContext,
    is_root: bool,
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    codec_cache: Arc<PortableCodecCache>,
}

impl Drop for WasmContextResource {
    fn drop(&mut self) {
        if !self.is_root {
            self.plugin_derived_context_count.fetch_sub(1, Ordering::AcqRel);
            self.executor_derived_context_count.fetch_sub(1, Ordering::AcqRel);
            self.codec_cache.invalidate_realm(self.realm_key);
        }
    }
}

struct WasmHibernationBlueprint {
    engine: Arc<Engine>,
    component: Arc<Component>,
    component_linker: Arc<Linker<WasmStoreState>>,
    generation_id: u64,
    context: ForeignContext,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<WasmSlotState>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, ListenerRegistration>>>,
    stream_registry: Arc<HostStreamRegistry>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    live_stores: Arc<AtomicUsize>,
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    authority: Arc<PluginAuthority>,
    host_env: BTreeMap<String, String>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
}

struct WasmLiveStore {
    store: Store<WasmStoreState>,
    bindings: wit_bindings::Plugin,
    hibernation_blueprint: Option<Box<WasmHibernationBlueprint>>,
    last_active: Instant,
}

enum WasmSlotState {
    Live(WasmLiveStore),
    Hibernated(Box<WasmHibernationBlueprint>),
    Closed,
}

#[allow(clippy::disallowed_types)]
type SharedLiveSlot = Arc<AsyncMutex<WasmSlotState>>;

/// Slot state that can be closed deterministically if an async host call is
/// cancelled mid-guest-execution.
trait ClosableSlot {
    fn close_on_cancel(&mut self);
}

impl ClosableSlot for WasmSlotState {
    fn close_on_cancel(&mut self) {
        if matches!(*self, WasmSlotState::Live(_)) {
            *self = WasmSlotState::Closed;
        }
    }
}

impl<T> ClosableSlot for Option<T> {
    fn close_on_cancel(&mut self) {
        *self = None;
    }
}

/// Cancellation-safe RAII guard around an async Wasm store lock: if the host
/// future is cancelled/dropped mid-guest-call before `disarm()` is invoked, the
/// slot is immediately closed so zero Stores remain poisoned or leaked.
struct SlotCancelGuard<'a, T: ClosableSlot> {
    guard: tokio::sync::MutexGuard<'a, T>,
    completed: bool,
}

impl<'a, T: ClosableSlot> SlotCancelGuard<'a, T> {
    fn new(guard: tokio::sync::MutexGuard<'a, T>) -> Self {
        Self {
            guard,
            completed: false,
        }
    }

    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl<T: ClosableSlot> Drop for SlotCancelGuard<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            self.guard.close_on_cancel();
        }
    }
}

struct ComponentStoreParams<'a> {
    engine: &'a Engine,
    generation_id: u64,
    context: ForeignContext,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<WasmSlotState>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, ListenerRegistration>>>,
    stream_registry: Arc<HostStreamRegistry>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    authority: Arc<PluginAuthority>,
    host_env: &'a BTreeMap<String, String>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
}

fn build_component_store(
    params: ComponentStoreParams<'_>,
) -> Result<Store<WasmStoreState>, WasmLoadError> {
    let wasi_ctx = crate::wasi_permissions::build_confined_wasi_ctx(
        Arc::clone(params.authority.checker_arc()),
        params.host_env,
    )
    .map_err(WasmLoadError::Engine)?;
    params.live_stores.fetch_add(1, Ordering::AcqRel);
    let limits = params.limits;
    let mirrored_epoch = params.mirrored_epoch;
    let soft_yield_ticks = params.soft_yield_ticks;
    let state = WasmStoreState {
        generation_id: params.generation_id,
        context: params.context,
        live_slot: params.live_slot,
        codec_cache: params.codec_cache,
        next_handle_id: params.next_handle_id,
        publications: params.publications,
        event_listeners: params.event_listeners,
        stream_registry: params.stream_registry,
        open_streams: params.open_streams,
        stream_cancel: params.stream_cancel,
        stream_cancelled: params.stream_cancelled,
        plugin_derived_context_count: params.plugin_derived_context_count,
        executor_derived_context_count: params.executor_derived_context_count,
        live_stores: params.live_stores,
        store_limits: build_store_limits(&limits),
        limits: limits.clone(),
        metrics: params.metrics,
        authority: params.authority,
        active_caller: None,
        wasi_ctx,
        resource_table: {
            let mut table = ResourceTable::new();
            table.set_max_capacity(limits.max_resource_table_entries.max(16));
            table
        },
        mirrored_epoch: Arc::clone(&mirrored_epoch),
        soft_yield_ticks,
        hard_deadline_epoch: u64::MAX,
        execution_semaphore: params.execution_semaphore,
        active_exec_permit: None,
    };
    let mut store = Store::new(params.engine, state);
    store.limiter(|s| &mut s.store_limits);
    install_dual_threshold_epoch_callback(&mut store, Arc::clone(&mirrored_epoch));
    apply_store_quotas(&mut store, &limits, &mirrored_epoch, soft_yield_ticks)?;
    Ok(store)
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
) -> Result<(), WasmLoadError> {
    if let Some(fuel) = limits.fuel_budget {
        store
            .set_fuel(fuel)
            .map_err(|e| WasmLoadError::Engine(format!("failed to refill store fuel: {e}")))?;
    } else if limits.fuel_async_yield_interval.is_some() {
        store
            .set_fuel(u64::MAX)
            .map_err(|e| WasmLoadError::Engine(format!("failed to refill store fuel: {e}")))?;
    }
    arm_epoch_deadline(store, limits, mirrored_epoch, soft_yield_ticks);
    Ok(())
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
            last_active: Instant::now(),
        });
    }

    fn discard_closed(mut self) {
        let _ = self.blueprint.take();
        *self.slot_state = WasmSlotState::Closed;
    }
}

impl Drop for RehydrateRestoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(bp) = self.blueprint.take() {
            *self.slot_state = WasmSlotState::Hibernated(bp);
        }
    }
}

async fn ensure_live_component_store(
    slot_state: &mut WasmSlotState,
    slot_id: usize,
) -> Result<&mut WasmLiveStore, RehydrateError> {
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
        let bp = restore.bp();
        let mut store = match build_component_store(ComponentStoreParams {
            engine: &bp.engine,
            generation_id: bp.generation_id,
            context: bp.context.clone(),
            live_slot: Weak::clone(&bp.live_slot),
            codec_cache: Arc::clone(&bp.codec_cache),
            next_handle_id: Arc::clone(&bp.next_handle_id),
            publications: Arc::clone(&bp.publications),
            event_listeners: Arc::clone(&bp.event_listeners),
            stream_registry: Arc::clone(&bp.stream_registry),
            open_streams: Arc::clone(&bp.open_streams),
            stream_cancel: Arc::clone(&bp.stream_cancel),
            stream_cancelled: Arc::clone(&bp.stream_cancelled),
            plugin_derived_context_count: Arc::clone(&bp.plugin_derived_context_count),
            executor_derived_context_count: Arc::clone(&bp.executor_derived_context_count),
            live_stores: Arc::clone(&bp.live_stores),
            limits: bp.limits.clone(),
            metrics: Arc::clone(&bp.metrics),
            authority: Arc::clone(&bp.authority),
            host_env: &bp.host_env,
            mirrored_epoch: Arc::clone(&bp.mirrored_epoch),
            soft_yield_ticks: bp.soft_yield_ticks,
            execution_semaphore: Arc::clone(&bp.execution_semaphore),
        }) {
            Ok(s) => s,
            Err(e) => {
                restore.discard_closed();
                return Err(RehydrateError::Fatal(format!("rehydrate store build failed: {e}")));
            }
        };

        let instance = match restore
            .bp()
            .component_linker
            .instantiate_async(&mut store, &restore.bp().component)
            .await
        {
            Ok(inst) => inst,
            Err(e) => {
                restore.bp().metrics.record_trap();
                restore.discard_closed();
                return Err(RehydrateError::Fatal(format!("rehydrate instantiate failed: {e}")));
            }
        };
        let bindings = match wit_bindings::Plugin::new(&mut store, &instance) {
            Ok(b) => b,
            Err(e) => {
                restore.bp().metrics.record_trap();
                restore.discard_closed();
                return Err(RehydrateError::Fatal(format!("rehydrate bind failed: {e}")));
            }
        };
        let Some(rehydrate_export) = find_rehydrate_export(&mut store, &instance) else {
            restore.discard_closed();
            return Err(RehydrateError::Fatal(
                "hibernated component no longer exports `rehydrate`".to_owned(),
            ));
        };
        match rehydrate_export {
            RehydrateExport::ResultVoid(func) => {
                match with_host_caller_authority(None, with_active_wasm_slot(slot_id, func.call_async(&mut store, ()))).await {
                    Ok((Ok(()),)) => {}
                    Ok((Err(plugin_err),)) => {
                        // Structured plugin error leaves blueprint intact in Hibernated state.
                        return Err(RehydrateError::Plugin {
                            code: plugin_err.code,
                            message: plugin_err.message,
                        });
                    }
                    Err(trap) => {
                        restore.bp().metrics.record_trap();
                        restore.discard_closed();
                        return Err(RehydrateError::Fatal(format!("rehydrate trapped: {trap}")));
                    }
                }
            }
            RehydrateExport::Void(func) => {
                match with_host_caller_authority(None, with_active_wasm_slot(slot_id, func.call_async(&mut store, ()))).await {
                    Ok(()) => {}
                    Err(trap) => {
                        restore.bp().metrics.record_trap();
                        restore.discard_closed();
                        return Err(RehydrateError::Fatal(format!("rehydrate trapped: {trap}")));
                    }
                }
            }
        }
        restore.commit_live(store, bindings);
    }

    match slot_state {
        WasmSlotState::Live(live) => {
            live.last_active = Instant::now();
            Ok(live)
        }
        WasmSlotState::Hibernated(_) => unreachable!(),
        WasmSlotState::Closed => Err(RehydrateError::Closed),
    }
}

struct WasmStoreState {
    generation_id: u64,
    context: ForeignContext,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<WasmSlotState>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, ListenerRegistration>>>,
    stream_registry: Arc<HostStreamRegistry>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    live_stores: Arc<AtomicUsize>,
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    authority: Arc<PluginAuthority>,
    active_caller: Option<Arc<PluginAuthority>>,
    store_limits: StoreLimits,
    wasi_ctx: WasiCtx,
    resource_table: ResourceTable,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    hard_deadline_epoch: u64,
    execution_semaphore: Arc<Semaphore>,
    active_exec_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl WasmStoreState {
    async fn run_without_exec_permit<F, T>(&mut self, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        let had_permit = self.active_exec_permit.take().is_some();
        let output = fut.await;
        if had_permit {
            self.active_exec_permit = self.execution_semaphore.clone().acquire_owned().await.ok();
        }
        output
    }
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

#[derive(Clone)]
struct WasmComponentInvoker {
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<WasmSlotState>>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
}

impl WasmComponentInvoker {
    fn from_state(state: &WasmStoreState) -> Self {
        Self {
            live_slot: state.live_slot.clone(),
            limits: state.limits.clone(),
            metrics: Arc::clone(&state.metrics),
            mirrored_epoch: Arc::clone(&state.mirrored_epoch),
            soft_yield_ticks: state.soft_yield_ticks,
            execution_semaphore: Arc::clone(&state.execution_semaphore),
        }
    }

    fn is_alive(&self) -> bool {
        self.live_slot.strong_count() > 0
    }

    async fn invoke_service(
        &self,
        callback_id: u32,
        request: CodecRequest,
        caller: Option<Arc<PluginAuthority>>,
    ) -> Result<CodecResponse, PortableServiceFailure> {
        let _call_guard = ExecutionGuard::metrics_only(Arc::clone(&self.metrics));
        let Some(slot) = self.live_slot.upgrade() else {
            self.metrics.record_error();
            return Err(PortableServiceFailure {
                code: "cordis/stale-generation".into(),
                message: "wasm fiber generation has been disposed".into(),
                receipt: None,
            });
        };
        let slot_id = Arc::as_ptr(&slot) as usize;
        if is_reentrant_wasm_slot(slot_id) {
            self.metrics.record_error();
            return Err(PortableServiceFailure {
                code: "cordis/wasm-reentrant-call".into(),
                message: "reentrant call into wasm component store is not supported".into(),
                receipt: None,
            });
        }
        // Enforce global lock order `slot -> execution_semaphore` so
        // `run_without_exec_permit` (which reacquires the semaphore while
        // holding `slot`) can never AB-BA deadlock with a concurrent caller.
        // Arm `SlotCancelGuard` only after obtaining the permit so cancelling
        // a queued caller never poisons a healthy `Live` store.
        let raw_slot_guard = slot.lock().await;
        let Ok(exec_permit) = Arc::clone(&self.execution_semaphore).acquire_owned().await else {
            self.metrics.record_error();
            return Err(PortableServiceFailure {
                code: "cordis/executor-closed".into(),
                message: "wasm execution semaphore closed".into(),
                receipt: None,
            });
        };
        let mut slot_guard = SlotCancelGuard::new(raw_slot_guard);
        let live = match ensure_live_component_store(&mut slot_guard.guard, slot_id).await {
            Ok(live) => live,
            Err(RehydrateError::Plugin { code, message }) => {
                slot_guard.disarm();
                self.metrics.record_error();
                return Err(PortableServiceFailure {
                    code,
                    message,
                    receipt: None,
                });
            }
            Err(RehydrateError::Fatal(msg)) => {
                slot_guard.disarm();
                self.metrics.record_error();
                return Err(PortableServiceFailure {
                    code: "cordis/wasm-trap".into(),
                    message: msg,
                    receipt: None,
                });
            }
            Err(RehydrateError::Closed) => {
                slot_guard.disarm();
                self.metrics.record_error();
                return Err(PortableServiceFailure {
                    code: "cordis/stale-generation".into(),
                    message: "wasm store is no longer live".into(),
                    receipt: None,
                });
            }
        };
        if let Err(err) = refill_store_quotas(
            &mut live.store,
            &self.limits,
            &self.mirrored_epoch,
            self.soft_yield_ticks,
        ) {
            slot_guard.disarm();
            self.metrics.record_error();
            return Err(PortableServiceFailure {
                code: "cordis/quota-error".into(),
                message: err.to_string(),
                receipt: None,
            });
        }
        let envelope = WitServiceEnvelope {
            codec: dual_codec_to_wit(request.codec),
            method: request.method,
            payload: request.payload,
        };
        let prev_caller = std::mem::replace(&mut live.store.data_mut().active_caller, caller);
        live.store.data_mut().active_exec_permit = Some(exec_permit);
        let invoke_result = with_host_caller_authority(
            None,
            with_active_wasm_slot(
                slot_id,
                live.bindings
                    .cordis_plugin_guest()
                    .call_invoke_service(&mut live.store, callback_id, &envelope),
            ),
        )
        .await;
        live.store.data_mut().active_exec_permit = None;
        live.store.data_mut().active_caller = prev_caller;
        match invoke_result {
            Ok(Ok(reply)) => {
                slot_guard.disarm();
                if reply.payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
                    self.metrics.record_error();
                    return Err(PortableServiceFailure {
                        code: "cordis/payload-too-large".into(),
                        message: format!(
                            "service reply payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                            reply.payload.len()
                        ),
                        receipt: None,
                    });
                }
                Ok(CodecResponse {
                    codec: wit_codec_to_dual(reply.codec),
                    payload: reply.payload,
                })
            }
            Ok(Err(err)) => {
                slot_guard.disarm();
                self.metrics.record_error();
                Err(PortableServiceFailure {
                    code: err.code,
                    message: err.message,
                    receipt: None,
                })
            }
            Err(trap) => {
                // Drop trapped Store immediately so zero Stores leak.
                self.metrics.record_trap();
                self.metrics.record_error();
                *slot_guard.guard = WasmSlotState::Closed;
                slot_guard.disarm();
                Err(PortableServiceFailure {
                    code: "cordis/wasm-trap".into(),
                    message: trap.to_string(),
                    receipt: None,
                })
            }
        }
    }

    async fn invoke_event(
        &self,
        callback_id: u32,
        role_label: &'static str,
        env: &WitEventEnvelope,
    ) -> Result<Option<Option<WitEventEnvelope>>, WasmEventError> {
        let Some(slot) = self.live_slot.upgrade() else {
            return Ok(None);
        };
        let slot_id = Arc::as_ptr(&slot) as usize;
        if is_reentrant_wasm_slot(slot_id) {
            return Err(WasmEventError(format!(
                "cordis/wasm-reentrant-call: reentrant event {role_label} call into wasm store"
            )));
        }
        // Enforce global lock order `slot -> execution_semaphore` (matching
        // `run_without_exec_permit`) and arm `SlotCancelGuard` after permit
        // acquisition so cancelling while queued never poisons the store.
        let raw_slot_guard = slot.lock().await;
        let Ok(exec_permit) = Arc::clone(&self.execution_semaphore).acquire_owned().await else {
            return Ok(None);
        };
        let mut slot_guard = SlotCancelGuard::new(raw_slot_guard);
        let live = match ensure_live_component_store(&mut slot_guard.guard, slot_id).await {
            Ok(live) => live,
            Err(RehydrateError::Plugin { message, .. }) => {
                slot_guard.disarm();
                return Err(WasmEventError(message));
            }
            Err(RehydrateError::Fatal(msg)) => {
                slot_guard.disarm();
                return Err(WasmEventError(msg));
            }
            Err(RehydrateError::Closed) => {
                slot_guard.disarm();
                return Ok(None);
            }
        };
        if let Err(err) = refill_store_quotas(
            &mut live.store,
            &self.limits,
            &self.mirrored_epoch,
            self.soft_yield_ticks,
        ) {
            slot_guard.disarm();
            return Err(WasmEventError(err.to_string()));
        }
        live.store.data_mut().active_exec_permit = Some(exec_permit);
        let event_result = with_host_caller_authority(
            None,
            with_active_wasm_slot(
                slot_id,
                live.bindings
                    .cordis_plugin_guest()
                    .call_invoke_event(&mut live.store, callback_id, env),
            ),
        )
        .await;
        live.store.data_mut().active_exec_permit = None;
        match event_result
        {
            Ok(Ok(reply)) => {
                slot_guard.disarm();
                Ok(Some(reply))
            }
            Ok(Err(err)) => {
                slot_guard.disarm();
                Err(WasmEventError(err.message))
            }
            Err(trap) => {
                self.metrics.record_trap();
                *slot_guard.guard = WasmSlotState::Closed;
                slot_guard.disarm();
                Err(WasmEventError(trap.to_string()))
            }
        }
    }
}

fn prepare_event_envelope(
    event_name: String,
    payload: &OpaqueWirePayload,
    preferred_codecs: &[CodecId],
) -> Result<WitEventEnvelope, WasmEventError> {
    let incoming_codec = CodecId::from_bit(payload.codec.into()).unwrap_or(CodecId::Json);
    let (codec, encoded) = if preferred_codecs.is_empty()
        || preferred_codecs.contains(&incoming_codec)
    {
        (incoming_codec, payload.bytes.as_slice().to_vec())
    } else {
        transcode_event_payload(incoming_codec, payload.bytes.as_slice(), preferred_codecs)
            .map_err(|err| WasmEventError(format!("{}: {}", err.code, err.message)))?
    };
    Ok(WitEventEnvelope {
        codec: dual_codec_to_wit(codec),
        event_name,
        payload: encoded,
    })
}

fn map_wire_dispatch_error(default_code: &str, err: ForeignWireDispatchError) -> WitPluginError {
    match err {
        ForeignWireDispatchError::StaleGeneration => {
            plugin_err("cordis/stale-generation", "plugin generation is closed")
        }
        ForeignWireDispatchError::Dispatch(DispatchError::WireCodecUnsupported { .. }) => {
            plugin_err(
                ERR_CODE_EVENT_CODEC_CHANGED,
                "event bucket wire codec mask does not support incoming codec",
            )
        }
        other => plugin_err(default_code, other.to_string()),
    }
}

fn wire_reply_to_wit_envelope(
    event_name: String,
    dual_codec: CodecId,
    reply: OpaqueWirePayload,
) -> WitEventEnvelope {
    let reply_codec = CodecId::from_bit(reply.codec.into()).unwrap_or(dual_codec);
    let (resp_codec, resp_bytes) = if reply_codec == dual_codec {
        (reply_codec, reply.bytes.as_slice().to_vec())
    } else {
        transcode_event_payload(reply_codec, reply.bytes.as_slice(), &[dual_codec])
            .unwrap_or_else(|_| (reply_codec, reply.bytes.as_slice().to_vec()))
    };
    WitEventEnvelope {
        codec: dual_codec_to_wit(resp_codec),
        event_name,
        payload: resp_bytes,
    }
}

fn listener_flags_to_u8(flags: WitListenerFlags) -> u8 {
    let mut out = 0u8;
    if flags.contains(WitListenerFlags::GLOBAL) {
        out |= LISTENER_FLAG_GLOBAL;
    }
    if flags.contains(WitListenerFlags::PREPEND) {
        out |= LISTENER_FLAG_PREPEND;
    }
    if flags.contains(WitListenerFlags::ONCE) {
        out |= LISTENER_FLAG_ONCE;
    }
    out
}

fn wit_codec_to_wire(codec: WitCodec) -> WireCodec {
    match codec {
        WitCodec::Rkyv => WireCodec::Rkyv,
        WitCodec::Cbor => WireCodec::Cbor,
        WitCodec::Json => WireCodec::Json,
        WitCodec::Postcard => WireCodec::Postcard,
    }
}

fn wire_codec_to_wit(codec: WireCodec) -> WitCodec {
    match codec {
        WireCodec::Rkyv => WitCodec::Rkyv,
        WireCodec::Cbor => WitCodec::Cbor,
        WireCodec::Json => WitCodec::Json,
        WireCodec::Postcard => WitCodec::Postcard,
    }
}

impl WasmStoreState {
    fn is_capability_granted(&self, name: &str, scope: &str) -> bool {
        check_scoped_authority_capability(&self.authority, name, scope)
    }

    fn require_capability(&self, name: &str, scope: &str) -> Result<(), WitPluginError> {
        if self.is_capability_granted(name, scope) {
            Ok(())
        } else {
            self.metrics.record_permission_denial();
            Err(plugin_err_with_status(
                WitStatusCode::PermissionDenied,
                "cordis/capability-denied",
                format!("capability `{name}` for scope `{scope}` was not granted"),
            ))
        }
    }

    fn next_id(&self) -> u64 {
        loop {
            let candidate = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
            if candidate != 0 {
                return candidate;
            }
        }
    }

    fn push_derived_context(
        &mut self,
        derived: ForeignContext,
    ) -> Result<Resource<WasmContextResource>, WitPluginError> {
        if self
            .plugin_derived_context_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < MAX_HOST_HANDLES_PER_PLUGIN).then_some(cur + 1)
            })
            .is_err()
        {
            return Err(plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/resource-limit-exceeded",
                format!(
                    "derived context handle table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                ),
            ));
        }
        self.executor_derived_context_count
            .fetch_add(1, Ordering::AcqRel);
        let realm_key = self.next_id();
        let res = WasmContextResource {
            realm_key,
            context: derived,
            is_root: false,
            plugin_derived_context_count: Arc::clone(&self.plugin_derived_context_count),
            executor_derived_context_count: Arc::clone(&self.executor_derived_context_count),
            codec_cache: Arc::clone(&self.codec_cache),
        };
        self.resource_table.push(res).map_err(|e| {
            plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/resource-limit-exceeded",
                format!("failed to allocate context resource: {e}"),
            )
        })
    }

    fn prepare_wire_event_dispatch(
        &self,
        cap_name: &str,
        target_ctx: ForeignContext,
        input: WireEventDispatchInput<'_>,
    ) -> Result<(ForeignContext, Routing, CodecId, OpaqueWirePayload), WitPluginError> {
        self.require_capability(cap_name, input.event_name)?;
        if input.payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
            return Err(plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/payload-too-large",
                format!(
                    "event payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                    input.payload.len()
                ),
            ));
        }
        if target_ctx.validate().is_err() {
            return Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            ));
        }
        let routing = if input.scoped {
            let Ok(scope) = target_ctx.event_scope() else {
                return Err(plugin_err_with_status(
                    WitStatusCode::Draining,
                    "cordis/stale-generation",
                    "plugin generation is closed",
                ));
            };
            Routing::Scoped(scope)
        } else {
            Routing::Unscoped
        };
        let dual_codec = wit_codec_to_dual(input.codec);
        let wire_payload = OpaqueWirePayload {
            codec: cordis_core::WireCodecId::from_bit(dual_codec.to_bit()).unwrap_or(
                cordis_core::WireCodecId::from_bit(CodecId::Json.to_bit())
                    .expect("Json bit is valid"),
            ),
            bytes: WireBytes::Owned(Arc::new(input.payload)),
            origin_tag: input.origin_tag,
        };
        Ok((target_ctx, routing, dual_codec, wire_payload))
    }

    fn unregister_kind(&self, kind: &RegistrationKind) -> Result<(), WitPluginError> {
        match *kind {
            RegistrationKind::Service(pub_id) => {
                if let Some(pub_guard) = self.publications.lock().remove(&pub_id)
                    && let Err(err) = pub_guard.remove()
                {
                    return Err(plugin_err_with_status(
                        WitStatusCode::Internal,
                        "cordis/unpublish-failed",
                        err.to_string(),
                    ));
                }
            }
            RegistrationKind::Event(listener_id) => {
                if let Some(reg) = self.event_listeners.lock().remove(&listener_id) {
                    reg.remove();
                }
            }
        }
        Ok(())
    }

    fn close_stream_handle(&self, handle: u64) -> Result<(), WitPluginError> {
        let reg = &self.stream_registry;
        let res = reg.close(handle);
        self.open_streams
            .lock()
            .retain(|&(tx, rx)| reg.is_live(tx) || reg.is_live(rx));
        res.map_err(|err| {
            plugin_err_with_status(
                WitStatusCode::Internal,
                "cordis/stream-close-failed",
                err.to_string(),
            )
        })
    }
}

struct WireEventDispatchInput<'a> {
    event_name: &'a str,
    scoped: bool,
    codec: WitCodec,
    payload: Vec<u8>,
    origin_tag: Option<u64>,
}

impl Drop for WasmStoreState {
    fn drop(&mut self) {
        let streams: Vec<(u64, u64)> = {
            let mut open = self.open_streams.lock();
            std::mem::take(&mut *open)
        };
        for (tx, rx) in streams {
            let _ = self.stream_registry.close(tx);
            let _ = self.stream_registry.close(rx);
        }
        self.live_stores.fetch_sub(1, Ordering::AcqRel);
    }
}

impl wit_host::Host for WasmStoreState {
    async fn new_service_realm(
        &mut self,
    ) -> wasmtime::Result<Result<Resource<WasmServiceRealm>, WitPluginError>> {
        match self.context.new_service_realm_checked() {
            Ok(realm) => match self.resource_table.push(WasmServiceRealm { realm }) {
                Ok(res) => Ok(Ok(res)),
                Err(err) => Ok(Err(plugin_err_with_status(
                    WitStatusCode::QuotaExceeded,
                    "cordis/resource-limit-exceeded",
                    format!("failed to allocate service-realm resource: {err}"),
                ))),
            },
            Err(_) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }
}

impl wit_host::HostRegistration for WasmStoreState {
    async fn unregister(
        &mut self,
        self_: Resource<WasmRegistration>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let kind = match self.resource_table.get(&self_) {
            Ok(reg) => match reg.kind {
                RegistrationKind::Service(id) => RegistrationKind::Service(id),
                RegistrationKind::Event(id) => RegistrationKind::Event(id),
            },
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        Ok(self.unregister_kind(&kind))
    }

    async fn drop(&mut self, rep: Resource<WasmRegistration>) -> wasmtime::Result<()> {
        if let Ok(reg) = self.resource_table.delete(rep) {
            let _ = self.unregister_kind(&reg.kind);
        }
        Ok(())
    }
}

impl wit_host::HostServiceRealm for WasmStoreState {
    async fn drop(&mut self, rep: Resource<WasmServiceRealm>) -> wasmtime::Result<()> {
        let _ = self.resource_table.delete(rep);
        Ok(())
    }
}

impl wit_host::HostScope for WasmStoreState {
    async fn drop(&mut self, rep: Resource<WasmScope>) -> wasmtime::Result<()> {
        let _ = self.resource_table.delete(rep);
        Ok(())
    }
}

impl wit_host::HostStreamTx for WasmStoreState {
    async fn send(
        &mut self,
        self_: Resource<WasmStreamTx>,
        codec: WitCodec,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let tx_handle = match self.resource_table.get(&self_) {
            Ok(tx) => tx.handle,
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let reg = Arc::clone(&self.stream_registry);
        let max_frame_bytes = match reg.tx_max_frame_bytes(tx_handle) {
            Ok(limit) => limit,
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::Internal,
                    "cordis/stream-send-failed",
                    err.to_string(),
                )));
            }
        };
        if payload.len() > max_frame_bytes {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/stream-send-failed",
                format!(
                    "stream frame size {} bytes exceeds max_frame_bytes limit ({max_frame_bytes})",
                    payload.len()
                ),
            )));
        }
        let owned = match codec {
            WitCodec::Rkyv => AbiBytes::from_slice(&payload),
            _ => AbiBytes::from_vec(payload),
        };
        let wire_codec = wit_codec_to_wire(codec);
        let stream_cancel = Arc::clone(&self.stream_cancel);
        let stream_cancelled = Arc::clone(&self.stream_cancelled);
        self.run_without_exec_permit(async move {
            let mut cancel = std::pin::pin!(stream_cancel.notified());
            cancel.as_mut().enable();
            if stream_cancelled.load(Ordering::Acquire) {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::Cancelled,
                    "cordis/stream-cancelled",
                    "wasm instance is closing",
                )));
            }
            tokio::select! {
                biased;
                _ = cancel => Ok(Err(plugin_err_with_status(
                    WitStatusCode::Cancelled,
                    "cordis/stream-cancelled",
                    "wasm instance is closing",
                ))),
                res = reg.send(tx_handle, wire_codec, owned) => match res {
                    Ok(()) => Ok(Ok(())),
                    Err(err) => Ok(Err(plugin_err_with_status(
                        WitStatusCode::Internal,
                        "cordis/stream-send-failed",
                        err.to_string(),
                    ))),
                },
            }
        })
        .await
    }

    async fn close(
        &mut self,
        self_: Resource<WasmStreamTx>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let tx_handle = match self.resource_table.get(&self_) {
            Ok(tx) => tx.handle,
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        Ok(self.close_stream_handle(tx_handle))
    }

    async fn drop(&mut self, rep: Resource<WasmStreamTx>) -> wasmtime::Result<()> {
        if let Ok(tx) = self.resource_table.delete(rep) {
            let _ = self.close_stream_handle(tx.handle);
        }
        Ok(())
    }
}

impl wit_host::HostStreamRx for WasmStoreState {
    async fn recv(
        &mut self,
        self_: Resource<WasmStreamRx>,
    ) -> wasmtime::Result<Result<Option<WitStreamFrame>, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let rx_handle = match self.resource_table.get(&self_) {
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let reg = Arc::clone(&self.stream_registry);
        let stream_cancel = Arc::clone(&self.stream_cancel);
        let stream_cancelled = Arc::clone(&self.stream_cancelled);
        self.run_without_exec_permit(async move {
            let mut cancel = std::pin::pin!(stream_cancel.notified());
            cancel.as_mut().enable();
            if stream_cancelled.load(Ordering::Acquire) {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::Cancelled,
                    "cordis/stream-cancelled",
                    "wasm instance is closing",
                )));
            }
            tokio::select! {
                biased;
                _ = cancel => Ok(Err(plugin_err_with_status(
                    WitStatusCode::Cancelled,
                    "cordis/stream-cancelled",
                    "wasm instance is closing",
                ))),
                res = reg.recv(rx_handle) => match res {
                    Ok(Some((wire_codec, owned))) => {
                        Ok(Ok(Some(WitStreamFrame {
                            codec: wire_codec_to_wit(wire_codec),
                            payload: owned.as_slice().to_vec(),
                        })))
                    }
                    Ok(None) => Ok(Ok(None)),
                    Err(err) => Ok(Err(plugin_err_with_status(
                        WitStatusCode::Internal,
                        "cordis/stream-recv-failed",
                        err.to_string(),
                    ))),
                },
            }
        })
        .await
    }

    async fn grant(
        &mut self,
        self_: Resource<WasmStreamRx>,
        credit: u32,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let rx_handle = match self.resource_table.get(&self_) {
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        match self.stream_registry.grant(rx_handle, credit) {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Internal,
                "cordis/stream-grant-failed",
                err.to_string(),
            ))),
        }
    }

    async fn close(
        &mut self,
        self_: Resource<WasmStreamRx>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let rx_handle = match self.resource_table.get(&self_) {
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        Ok(self.close_stream_handle(rx_handle))
    }

    async fn drop(&mut self, rep: Resource<WasmStreamRx>) -> wasmtime::Result<()> {
        if let Ok(rx) = self.resource_table.delete(rep) {
            let _ = self.close_stream_handle(rx.handle);
        }
        Ok(())
    }
}

impl wit_host::HostContext for WasmStoreState {
    async fn generation(&mut self, _self_: Resource<WasmContextResource>) -> wasmtime::Result<u64> {
        Ok(self.generation_id)
    }

    async fn provide_service(
        &mut self,
        self_: Resource<WasmContextResource>,
        service_name: String,
        contract_fingerprint: u64,
        codecs: Vec<WitCodec>,
        callback_id: u32,
    ) -> wasmtime::Result<Result<Resource<WasmRegistration>, WitPluginError>> {
        let target_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        if let Err(err) = self.require_capability("service:provide", &service_name) {
            return Ok(Err(err));
        }
        let codec_ids: Vec<CodecId> = codecs.into_iter().map(wit_codec_to_dual).collect();
        if codec_ids.is_empty() {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::InvalidArg,
                "cordis/invalid-codecs",
                "provide-service requires at least one codec",
            )));
        }
        let codec_set = CodecSet::new(codec_ids);
        let contract = match portable_contract_for_id(&service_name) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        if self.publications.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/resource-limit-exceeded",
                format!(
                    "service publication table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                ),
            )));
        }
        let invoker = WasmComponentInvoker::from_state(self);
        let publication = provide_codec_service_with_fingerprint(
            &target_ctx,
            ServiceName::new(service_name),
            contract,
            codec_set,
            contract_fingerprint,
            move |request: CodecRequest| {
                let invoker = invoker.clone();
                let caller = current_host_caller_authority();
                Box::pin(async move { invoker.invoke_service(callback_id, request, caller).await })
            },
        );
        match publication {
            Ok(pub_guard) => {
                let pub_id = self.next_id();
                self.publications.lock().insert(pub_id, pub_guard);
                match self.resource_table.push(WasmRegistration {
                    kind: RegistrationKind::Service(pub_id),
                }) {
                    Ok(res) => Ok(Ok(res)),
                    Err(err) => {
                        if let Some(removed) = self.publications.lock().remove(&pub_id) {
                            let _ = removed.remove();
                        }
                        Ok(Err(plugin_err_with_status(
                            WitStatusCode::QuotaExceeded,
                            "cordis/resource-limit-exceeded",
                            err.to_string(),
                        )))
                    }
                }
            }
            Err(err) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Unavailable,
                "cordis/service-provide-failed",
                err.to_string(),
            ))),
        }
    }

    async fn negotiate_service_codec(
        &mut self,
        self_: Resource<WasmContextResource>,
        service_name: String,
        _contract_fingerprint: u64,
        preferred_codecs: Vec<WitCodec>,
    ) -> wasmtime::Result<Result<WitCodec, WitPluginError>> {
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
        let (realm_key, target_ctx) = match self.resource_table.get(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let codec_ids: Vec<CodecId> = preferred_codecs
            .into_iter()
            .map(wit_codec_to_dual)
            .collect();
        let consumer_codecs = CodecSet::new(codec_ids);
        let contract = match portable_contract_for_id(&service_name) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        let name = ServiceName::new(service_name);
        match self
            .codec_cache
            .bind_fresh(realm_key, &target_ctx, &name, &contract, &consumer_codecs)
        {
            Ok(bound) => Ok(Ok(dual_codec_to_wit(bound.codec()))),
            Err(err) => Ok(Err(map_codec_service_error_to_wit(err))),
        }
    }

    async fn call_service(
        &mut self,
        self_: Resource<WasmContextResource>,
        service_name: String,
        contract_fingerprint: u64,
        codec: WitCodec,
        method: String,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<WitServiceEnvelope, WitPluginError>> {
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
        if payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/payload-too-large",
                format!(
                    "service payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            )));
        }
        let (realm_key, target_ctx) = match self.resource_table.get(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let dual_codec = wit_codec_to_dual(codec);
        let contract = match portable_contract_for_id(&service_name) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        let name = ServiceName::new(service_name);
        let caller_authority = Arc::clone(&self.authority);
        let codec_cache = Arc::clone(&self.codec_cache);
        let call_res = self
            .run_without_exec_permit(async move {
                with_host_caller_authority(
                    Some(caller_authority),
                    codec_cache.call_with_fixed_codec_invalidation_and_fingerprint(
                        realm_key,
                        &target_ctx,
                        &name,
                        &contract,
                        dual_codec,
                        &method,
                        payload,
                        contract_fingerprint,
                    ),
                )
                .await
                .map(|reply_bytes| (method, reply_bytes))
            })
            .await;
        match call_res {
            Ok((method, reply_bytes)) => Ok(Ok(WitServiceEnvelope {
                codec: dual_codec_to_wit(dual_codec),
                method,
                payload: reply_bytes,
            })),
            Err(err) => Ok(Err(map_codec_service_error_to_wit(err))),
        }
    }

    async fn subscribe_event(
        &mut self,
        self_: Resource<WasmContextResource>,
        event_name: String,
        role: WitEventRole,
        codecs: Vec<WitCodec>,
        callback_id: u32,
        flags: WitListenerFlags,
    ) -> wasmtime::Result<Result<Resource<WasmRegistration>, WitPluginError>> {
        if let Err(err) = self.require_capability("event:subscribe", &event_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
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
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::CodecUnsupported,
                "cordis/codec-unsupported",
                "event subscription must advertise at least one codec",
            )));
        }
        if self.event_listeners.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::QuotaExceeded,
                "cordis/resource-limit-exceeded",
                format!(
                    "event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                ),
            )));
        }
        let invoker = WasmComponentInvoker::from_state(self);
        let target_name = event_name.clone();
        let opts = listener_options_from_flags(listener_flags_to_u8(flags));

        let reg_result: Result<ListenerRegistration, String> = match role {
            WitEventRole::Observer => {
                let listener = observer(move |_ctx, payload: OpaqueWirePayload| {
                    let invoker = invoker.clone();
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        if !invoker.is_alive() {
                            return Ok::<(), WasmEventError>(());
                        }
                        let env = prepare_event_envelope(target_name, &payload, &preferred_codecs)?;
                        invoker.invoke_event(callback_id, "observer", &env).await?;
                        Ok(())
                    }
                });
                target_ctx
                    .on_wire_with(event_name, codec_mask.into(), listener, opts)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Responder => {
                let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                    let invoker = invoker.clone();
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        if !invoker.is_alive() {
                            return Ok::<Option<OpaqueWirePayload>, WasmEventError>(None);
                        }
                        let env = prepare_event_envelope(target_name, &payload, &preferred_codecs)?;
                        match invoker.invoke_event(callback_id, "responder", &env).await? {
                            Some(Some(reply)) => {
                                if reply.payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
                                    return Err(WasmEventError(format!(
                                        "cordis/payload-too-large: event responder reply payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                                        reply.payload.len()
                                    )));
                                }
                                let reply_codec = wit_codec_to_dual(reply.codec);
                                Ok(Some(OpaqueWirePayload {
                                    codec: cordis_core::WireCodecId::from_bit(reply_codec.to_bit()).unwrap_or(cordis_core::WireCodecId::from_bit(CodecId::Json.to_bit()).expect("Json bit is valid")),
                                    bytes: WireBytes::Owned(Arc::new(reply.payload)),
                                    origin_tag: payload.origin_tag,
                                }))
                            }
                            _ => Ok(None),
                        }
                    }
                });
                target_ctx
                    .on_wire_with(event_name, codec_mask.into(), listener, opts)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Mapper => {
                let listener = mapper(move |_ctx, payload: OpaqueWirePayload| {
                    let invoker = invoker.clone();
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        if !invoker.is_alive() {
                            return Ok::<OpaqueWirePayload, WasmEventError>(payload);
                        }
                        let env = prepare_event_envelope(target_name, &payload, &preferred_codecs)?;
                        match invoker.invoke_event(callback_id, "mapper", &env).await? {
                            Some(Some(reply)) => {
                                if reply.payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
                                    return Err(WasmEventError(format!(
                                        "cordis/payload-too-large: event mapper reply payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                                        reply.payload.len()
                                    )));
                                }
                                let reply_codec = wit_codec_to_dual(reply.codec);
                                Ok(OpaqueWirePayload {
                                    codec: cordis_core::WireCodecId::from_bit(reply_codec.to_bit()).unwrap_or(cordis_core::WireCodecId::from_bit(CodecId::Json.to_bit()).expect("Json bit is valid")),
                                    bytes: WireBytes::Owned(Arc::new(reply.payload)),
                                    origin_tag: payload.origin_tag,
                                })
                            }
                            _ => Ok(payload),
                        }
                    }
                });
                target_ctx
                    .on_wire_with(event_name, codec_mask.into(), listener, opts)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Around => Err("around role requires continuation support".into()),
        };

        match reg_result {
            Ok(reg) => {
                let id = self.next_id();
                self.event_listeners.lock().insert(id, reg);
                match self.resource_table.push(WasmRegistration {
                    kind: RegistrationKind::Event(id),
                }) {
                    Ok(res) => Ok(Ok(res)),
                    Err(err) => {
                        if let Some(removed) = self.event_listeners.lock().remove(&id) {
                            removed.remove();
                        }
                        Ok(Err(plugin_err_with_status(
                            WitStatusCode::QuotaExceeded,
                            "cordis/resource-limit-exceeded",
                            err.to_string(),
                        )))
                    }
                }
            }
            Err(err) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Internal,
                "cordis/event-subscribe-failed",
                err,
            ))),
        }
    }

    async fn emit_event(
        &mut self,
        self_: Resource<WasmContextResource>,
        event_name: String,
        scoped: bool,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let (target_ctx, routing, _dual_codec, wire_payload) = match self
            .prepare_wire_event_dispatch(
                "event:emit",
                base_ctx,
                WireEventDispatchInput {
                    event_name: &event_name,
                    scoped,
                    codec,
                    payload,
                    origin_tag,
                },
            ) {
            Ok(v) => v,
            Err(err) => return Ok(Err(err)),
        };
        let emit_res = self
            .run_without_exec_permit(async move {
                target_ctx.emit_wire(event_name, routing, wire_payload).await
            })
            .await;
        match emit_res {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(map_wire_dispatch_error(
                "cordis/event-emit-failed",
                err,
            ))),
        }
    }

    async fn query_event(
        &mut self,
        self_: Resource<WasmContextResource>,
        event_name: String,
        scoped: bool,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<Option<WitEventEnvelope>, WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let (target_ctx, routing, dual_codec, wire_payload) = match self
            .prepare_wire_event_dispatch(
                "event:query",
                base_ctx,
                WireEventDispatchInput {
                    event_name: &event_name,
                    scoped,
                    codec,
                    payload,
                    origin_tag,
                },
            ) {
            Ok(v) => v,
            Err(err) => return Ok(Err(err)),
        };
        let query_name = event_name.clone();
        let query_res = self
            .run_without_exec_permit(async move {
                target_ctx.query_wire(query_name, routing, wire_payload).await
            })
            .await;
        match query_res {
            Ok(QueryOutcome::Answer(reply)) => {
                Ok(Ok(Some(wire_reply_to_wit_envelope(event_name, dual_codec, reply))))
            }
            Ok(_) => Ok(Ok(None)),
            Err(err) => Ok(Err(map_wire_dispatch_error(
                "cordis/event-query-failed",
                err,
            ))),
        }
    }

    async fn waterfall_event(
        &mut self,
        self_: Resource<WasmContextResource>,
        event_name: String,
        scoped: bool,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<WitEventEnvelope, WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let (target_ctx, routing, dual_codec, wire_payload) = match self
            .prepare_wire_event_dispatch(
                "event:waterfall",
                base_ctx,
                WireEventDispatchInput {
                    event_name: &event_name,
                    scoped,
                    codec,
                    payload,
                    origin_tag,
                },
            ) {
            Ok(v) => v,
            Err(err) => return Ok(Err(err)),
        };
        let wf_name = event_name.clone();
        let wf_res = self
            .run_without_exec_permit(async move {
                target_ctx
                    .waterfall_wire(wf_name, routing, wire_payload, |p| async move {
                        Ok::<OpaqueWirePayload, std::convert::Infallible>(p)
                    })
                    .await
            })
            .await;
        match wf_res {
            Ok(reply) => Ok(Ok(wire_reply_to_wit_envelope(event_name, dual_codec, reply))),
            Err(err) => Ok(Err(map_wire_dispatch_error(
                "cordis/event-waterfall-failed",
                err,
            ))),
        }
    }

    async fn with_isolated_service(
        &mut self,
        self_: Resource<WasmContextResource>,
        service_name: String,
    ) -> wasmtime::Result<Result<Resource<WasmContextResource>, WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        match base_ctx.with_isolated_service(ServiceName::new(service_name)) {
            Ok(derived) => Ok(self.push_derived_context(derived)),
            Err(_) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn with_service_realms(
        &mut self,
        self_: Resource<WasmContextResource>,
        mappings: Vec<WitRealmMapping>,
    ) -> wasmtime::Result<Result<Resource<WasmContextResource>, WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let mut resolved = Vec::with_capacity(mappings.len());
        for m in mappings {
            let realm = match self.resource_table.get(&m.realm) {
                Ok(r) => r.realm.clone(),
                Err(err) => {
                    return Ok(Err(plugin_err_with_status(
                        WitStatusCode::InvalidArg,
                        "cordis/invalid-handle",
                        err.to_string(),
                    )));
                }
            };
            resolved.push((ServiceName::new(m.service_name), realm));
        }
        match base_ctx.with_service_realms(resolved) {
            Ok(Ok(derived)) => Ok(self.push_derived_context(derived)),
            Ok(Err(err)) => Ok(Err(plugin_err_with_status(
                WitStatusCode::InvalidArg,
                "cordis/realm-mapping-error",
                err.to_string(),
            ))),
            Err(_) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn scope(
        &mut self,
        self_: Resource<WasmContextResource>,
    ) -> wasmtime::Result<Result<Resource<WasmScope>, WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        match base_ctx.scope() {
            Ok(scope) => match self.resource_table.push(WasmScope { _scope: scope }) {
                Ok(res) => Ok(Ok(res)),
                Err(err) => Ok(Err(plugin_err_with_status(
                    WitStatusCode::QuotaExceeded,
                    "cordis/resource-limit-exceeded",
                    err.to_string(),
                ))),
            },
            Err(_) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn with_child_scope(
        &mut self,
        self_: Resource<WasmContextResource>,
    ) -> wasmtime::Result<Result<Resource<WasmContextResource>, WitPluginError>> {
        let base_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        match base_ctx.with_child_scope() {
            Ok(derived) => Ok(self.push_derived_context(derived)),
            Err(_) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn log(
        &mut self,
        self_: Resource<WasmContextResource>,
        level: WitLogLevel,
        target: String,
        message: String,
    ) -> wasmtime::Result<()> {
        let ctx = self
            .resource_table
            .get(&self_)
            .map(|c| c.context.clone())
            .unwrap_or_else(|_| self.context.clone());
        let logger = ctx.logger();
        let formatted = if target.is_empty() {
            message
        } else {
            format!("[{target}] {message}")
        };
        match level {
            WitLogLevel::Error => logger.error(&formatted),
            WitLogLevel::Warn => logger.warn(&formatted),
            WitLogLevel::Info => logger.info(&formatted),
            WitLogLevel::Debug => logger.debug(&formatted),
            WitLogLevel::Trace => logger.debug(&formatted),
        }
        Ok(())
    }

    async fn caller_plugin_id(
        &mut self,
        _self_: Resource<WasmContextResource>,
    ) -> wasmtime::Result<Option<String>> {
        Ok(self
            .active_caller
            .as_ref()
            .map(|caller| caller.plugin_id().to_owned()))
    }

    async fn caller_has_permission(
        &mut self,
        _self_: Resource<WasmContextResource>,
        permission_id: String,
    ) -> wasmtime::Result<bool> {
        Ok(self
            .active_caller
            .as_ref()
            .is_some_and(|caller| caller.checker().check_scoped_permission(&permission_id)))
    }

    async fn container_dir(
        &mut self,
        _self_: Resource<WasmContextResource>,
        kind: WitContainerDirKind,
    ) -> wasmtime::Result<Result<String, WitPluginError>> {
        if !check_domain_authority_capability(&self.authority, "fs:read") {
            self.metrics.record_permission_denial();
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::PermissionDenied,
                "cordis/capability-denied",
                "capability `fs:read` was not granted",
            )));
        }
        let Some(_dirs) = self.authority.container_dirs() else {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::NotFound,
                "cordis/container-dir-unconfigured",
                "container_dirs not configured for this plugin instance",
            )));
        };
        let virtual_path = match kind {
            WitContainerDirKind::Data => "/data",
            WitContainerDirKind::Cache => "/cache",
            WitContainerDirKind::Tmp => "/tmp",
        };
        Ok(Ok(virtual_path.to_owned()))
    }

    async fn stream_open(
        &mut self,
        self_: Resource<WasmContextResource>,
        initial_credit: u32,
    ) -> wasmtime::Result<Result<WitStreamPair, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_err_with_status(
                WitStatusCode::Draining,
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let target_ctx = match self.resource_table.get(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::InvalidArg,
                    "cordis/invalid-handle",
                    err.to_string(),
                )));
            }
        };
        let limits = CordisStreamLimits::default();
        let reg = Arc::clone(&self.stream_registry);
        {
            let mut open = self.open_streams.lock();
            open.retain(|&(tx, rx)| reg.is_live(tx) || reg.is_live(rx));
            if open.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                return Ok(Err(plugin_err_with_status(
                    WitStatusCode::QuotaExceeded,
                    "cordis/resource-limit-exceeded",
                    format!(
                        "open stream table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"
                    ),
                )));
            }
        }
        match reg.open_wire_stream_for_serialized_domain(&target_ctx, initial_credit, limits) {
            Ok((tx_handle, rx_handle)) => {
                let mut open = self.open_streams.lock();
                if self.stream_cancelled.load(Ordering::Acquire) {
                    drop(open);
                    let _ = reg.close(rx_handle);
                    let _ = reg.close(tx_handle);
                    return Ok(Err(plugin_err_with_status(
                        WitStatusCode::Draining,
                        "cordis/stale-generation",
                        "plugin generation is closed",
                    )));
                }
                open.retain(|&(tx, rx)| reg.is_live(tx) || reg.is_live(rx));
                open.push((tx_handle, rx_handle));
                drop(open);
                let tx = match self.resource_table.push(WasmStreamTx { handle: tx_handle }) {
                    Ok(r) => r,
                    Err(err) => {
                        self.open_streams
                            .lock()
                            .retain(|&(tx_id, rx_id)| tx_id != tx_handle || rx_id != rx_handle);
                        let _ = reg.close(rx_handle);
                        let _ = reg.close(tx_handle);
                        return Ok(Err(plugin_err_with_status(
                            WitStatusCode::QuotaExceeded,
                            "cordis/resource-limit-exceeded",
                            err.to_string(),
                        )));
                    }
                };
                let rx = match self.resource_table.push(WasmStreamRx { handle: rx_handle }) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = self.resource_table.delete(tx);
                        self.open_streams
                            .lock()
                            .retain(|&(tx_id, rx_id)| tx_id != tx_handle || rx_id != rx_handle);
                        let _ = reg.close(rx_handle);
                        let _ = reg.close(tx_handle);
                        return Ok(Err(plugin_err_with_status(
                            WitStatusCode::QuotaExceeded,
                            "cordis/resource-limit-exceeded",
                            err.to_string(),
                        )));
                    }
                };
                Ok(Ok(WitStreamPair { tx, rx }))
            }
            Err(err) => Ok(Err(plugin_err_with_status(
                WitStatusCode::Internal,
                "cordis/stream-open-failed",
                err.to_string(),
            ))),
        }
    }

    async fn drop(&mut self, rep: Resource<WasmContextResource>) -> wasmtime::Result<()> {
        let _ = self.resource_table.delete(rep);
        Ok(())
    }
}

struct CoreWasmStoreState {
    context: ForeignContext,
    authority: Arc<PluginAuthority>,
    retained: Arc<SyncMutex<Vec<RetainedServicePublication>>>,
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
    active_exec_permit: Option<tokio::sync::OwnedSemaphorePermit>,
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

const CORE_STATUS_OK: i32 = STATUS_OK as i32;
const CORE_STATUS_INVALID_ARG: i32 = STATUS_INVALID_ARG as i32;
const CORE_STATUS_INTERNAL: i32 = STATUS_INTERNAL as i32;

fn read_core_mem_with_limit(
    memory: &Memory,
    store: &impl wasmtime::AsContext,
    ptr: i32,
    len: i32,
    max_bytes: usize,
) -> Result<Vec<u8>, i32> {
    if len < 0 {
        return Err(CORE_STATUS_INVALID_ARG);
    }
    let size = usize::try_from(len).map_err(|_| CORE_STATUS_INVALID_ARG)?;
    if size > max_bytes {
        return Err(CORE_STATUS_INVALID_ARG);
    }
    let start = (ptr as u32) as usize;
    let data = memory.data(store);
    let end = start.checked_add(size).ok_or(CORE_STATUS_INVALID_ARG)?;
    if end > data.len() {
        return Err(CORE_STATUS_INVALID_ARG);
    }
    Ok(data[start..end].to_vec())
}

fn read_core_mem(
    memory: &Memory,
    store: &impl wasmtime::AsContext,
    ptr: i32,
    len: i32,
) -> Result<Vec<u8>, i32> {
    read_core_mem_with_limit(memory, store, ptr, len, MAX_HOST_CALL_PAYLOAD_BYTES)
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
        .ok_or(CORE_STATUS_INVALID_ARG)?;
    if end > data.len() {
        return Err(CORE_STATUS_INVALID_ARG);
    }
    data[start..end].copy_from_slice(bytes);
    Ok(())
}

fn map_codec_service_error_to_wit(err: crate::dual_lane::CodecServiceError) -> WitPluginError {
    use crate::dual_lane::CodecServiceError;
    use cordis_core::service::PortableServiceError;
    match err {
        CodecServiceError::Service(PortableServiceError::Provider(failure)) => {
            let status = match failure.code.as_str() {
                "cordis/abi-mismatch" => WitStatusCode::AbiMismatch,
                "cordis/permission-denied" | "cordis/capability-denied" => {
                    WitStatusCode::PermissionDenied
                }
                "cordis/not-found" => WitStatusCode::NotFound,
                "cordis/codec-unsupported" => WitStatusCode::CodecUnsupported,
                "cordis/invalid-arg" => WitStatusCode::InvalidArg,
                "cordis/draining" | "cordis/stale-generation" => WitStatusCode::Draining,
                "cordis/unavailable" => WitStatusCode::Unavailable,
                "cordis/timeout" => WitStatusCode::Timeout,
                "cordis/cancelled" => WitStatusCode::Cancelled,
                "cordis/quota-exceeded" | "cordis/payload-too-large" => {
                    WitStatusCode::QuotaExceeded
                }
                _ => WitStatusCode::Internal,
            };
            plugin_err_with_status(status, failure.code, failure.message)
        }
        CodecServiceError::Service(PortableServiceError::Unavailable { .. }) => {
            plugin_err_with_status(WitStatusCode::NotFound, "cordis/not-found", err.to_string())
        }
        CodecServiceError::Service(PortableServiceError::ContractMismatch { .. }) => {
            plugin_err_with_status(
                WitStatusCode::AbiMismatch,
                "cordis/contract-mismatch",
                err.to_string(),
            )
        }
        CodecServiceError::Service(
            PortableServiceError::StaleGeneration | PortableServiceError::StaleOccurrence { .. },
        ) => plugin_err_with_status(
            WitStatusCode::Draining,
            "cordis/stale-generation",
            err.to_string(),
        ),
        CodecServiceError::Negotiation(_) | CodecServiceError::ResponseCodecMismatch { .. } => {
            plugin_err_with_status(
                WitStatusCode::CodecUnsupported,
                "cordis/codec-unsupported",
                err.to_string(),
            )
        }
        CodecServiceError::MalformedEnvelope { .. } | CodecServiceError::EncodeFailed { .. } => {
            plugin_err_with_status(
                WitStatusCode::InvalidArg,
                "cordis/invalid-arg",
                err.to_string(),
            )
        }
        other => plugin_err_with_status(
            WitStatusCode::Internal,
            "cordis/service-call-failed",
            other.to_string(),
        ),
    }
}

fn psf(code: &str, message: impl Into<String>) -> PortableServiceFailure {
    PortableServiceFailure {
        code: code.to_owned(),
        message: message.into(),
        receipt: None,
    }
}

async fn free_core_buffers(live: &mut CoreWasmLiveStore, buffers: &[(i32, i32)]) -> bool {
    for &(ptr, len) in buffers {
        if live.free.call_async(&mut live.store, (ptr, len)).await.is_err() {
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
                        return Ok(CORE_STATUS_INTERNAL);
                    };
                    let req_bytes = match read_core_mem(&memory, &caller, req_ptr, req_len) {
                        Ok(b) => b,
                        Err(code) => return Ok(code),
                    };

                    // Validate output pointer slots up front before capability checks
                    // or side-effectful host operations so invalid pointers cannot leave
                    // partially applied side effects behind.
                    if ((out_ptr_ptr as u32) == 0) != ((out_len_ptr as u32) == 0) {
                        return Ok(CORE_STATUS_INVALID_ARG);
                    }
                    if (out_ptr_ptr as u32) != 0 {
                        let mem_len = memory.data(&caller).len();
                        let valid_u32_slot = |ptr: i32| {
                            ((ptr as u32) as usize)
                                .checked_add(4)
                                .is_some_and(|end| end <= mem_len)
                        };
                        if !valid_u32_slot(out_ptr_ptr) || !valid_u32_slot(out_len_ptr) {
                            return Ok(CORE_STATUS_INVALID_ARG);
                        }
                    }

                    let has_dispatch = caller.get_export(SYMBOL_SERVICE_DISPATCH).is_some();
                    let ctx = caller.data().context.clone();
                    let retained_ref = Arc::clone(&caller.data().retained);
                    let slot_weak = Weak::clone(&caller.data().live_slot);
                    let limits_ref = caller.data().limits.clone();
                    let metrics_ref = Arc::clone(&caller.data().metrics);
                    let authority_ref = Arc::clone(&caller.data().authority);
                    let mirrored_epoch_ref = Arc::clone(&caller.data().mirrored_epoch);
                    let soft_yield_ticks_ref = caller.data().soft_yield_ticks;
                    let execution_semaphore_ref = Arc::clone(&caller.data().execution_semaphore);
                    // Hold any newly created `OP_PROVIDE_SERVICE` publication until
                    // the reply is successfully written back to guest memory so
                    // reply failures or traps roll back the publication automatically.
                    struct PendingCorePubGuard(Option<RetainedServicePublication>);
                    impl Drop for PendingCorePubGuard {
                        fn drop(&mut self) {
                            if let Some(pub_guard) = self.0.take() {
                                let _ = pub_guard.remove();
                            }
                        }
                    }
                    let mut pending_publication = PendingCorePubGuard(None);

                    let authority_for_auth = Arc::clone(&authority_ref);
                    let metrics_for_auth = Arc::clone(&metrics_ref);
                    let had_exec_permit = caller.data_mut().active_exec_permit.take().is_some();

                    let host_op_res = with_host_caller_authority(
                        Some(Arc::clone(&authority_ref)),
                        dispatch_c_abi_host_op_async(
                        &ctx,
                        op,
                        &req_bytes,
                        |cap_name, scope| {
                            if check_scoped_authority_capability(&authority_for_auth, cap_name, scope) {
                                Ok(())
                            } else {
                                metrics_for_auth.record_permission_denial();
                                Err(STATUS_PERMISSION_DENIED)
                            }
                        },
                        |service_name, codecs| {
                            if !has_dispatch {
                                return Err(STATUS_UNAVAILABLE);
                            }
                            if retained_ref.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                                return Err(STATUS_UNAVAILABLE);
                            }
                            let svc_name_owned = service_name.to_owned();
                            let weak_for_svc = Weak::clone(&slot_weak);
                            let limits_for_svc = limits_ref.clone();
                            let metrics_for_svc = Arc::clone(&metrics_ref);
                            let mirrored_epoch_for_svc = Arc::clone(&mirrored_epoch_ref);
                            let execution_semaphore_for_svc = Arc::clone(&execution_semaphore_ref);
                            let contract = default_portable_contract(service_name)
                                .map_err(|_| STATUS_INVALID_ARG)?;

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
                                        let _call_guard = ExecutionGuard::metrics_only(Arc::clone(
                                            &metrics_for_svc,
                                        ));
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
                                        // Enforce global lock order `slot -> execution_semaphore`
                                        // (matching `cordis_host_call`'s permit release/reacquire)
                                        // and arm `SlotCancelGuard` only after acquiring the permit.
                                        let raw_slot_guard = slot_arc.lock().await;
                                        let Ok(exec_permit) =
                                            Arc::clone(&execution_semaphore_for_svc).acquire_owned().await
                                        else {
                                            metrics_for_svc.record_error();
                                            return Err(psf(
                                                "cordis/executor-closed",
                                                "Core Wasm execution semaphore closed",
                                            ));
                                        };
                                        let mut slot_guard = SlotCancelGuard::new(raw_slot_guard);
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
                                        if let Err(err) = refill_store_quotas(
                                            &mut live.store,
                                            &limits_for_svc,
                                            &mirrored_epoch_for_svc,
                                            soft_yield_ticks_ref,
                                        ) {
                                            slot_guard.disarm();
                                            metrics_for_svc.record_error();
                                            return Err(psf("cordis/quota-error", err.to_string()));
                                        }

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
                                        let tag = request.codec.to_abi_byte() as i32;
                                        live.store.data_mut().active_exec_permit = Some(exec_permit);

                                        let dispatch_res: Result<(i32, Vec<u8>), (PortableServiceFailure, bool)> =
                                            with_active_wasm_slot(slot_id, async {
                                                let svc_ptr = match live.alloc.call_async(&mut live.store, svc_alloc_len).await {
                                                    Ok(0) => {
                                                        return Err((
                                                            psf("cordis/wasm-memory", "cordis_alloc returned null pointer"),
                                                            false,
                                                        ));
                                                    }
                                                    Ok(p) => p,
                                                    Err(e) => {
                                                        return Err((
                                                            psf("cordis/wasm-trap", format!("cordis_alloc trap: {e}")),
                                                            true,
                                                        ));
                                                    }
                                                };
                                                if write_core_mem(&live.memory, &mut live.store, svc_ptr, svc_name.as_bytes()).is_err() {
                                                    let trapped = free_core_buffers(live, &[(svc_ptr, svc_alloc_len)]).await;
                                                    return Err((
                                                        psf("cordis/wasm-memory", "failed writing service name to linear memory"),
                                                        trapped,
                                                    ));
                                                }

                                                let req_ptr = match live.alloc.call_async(&mut live.store, req_alloc_len).await {
                                                    Ok(0) => {
                                                        let trapped = free_core_buffers(live, &[(svc_ptr, svc_alloc_len)]).await;
                                                        return Err((
                                                            psf("cordis/wasm-memory", "cordis_alloc returned null pointer"),
                                                            trapped,
                                                        ));
                                                    }
                                                    Ok(p) => p,
                                                    Err(e) => {
                                                        return Err((
                                                            psf("cordis/wasm-trap", format!("cordis_alloc trap: {e}")),
                                                            true,
                                                        ));
                                                    }
                                                };
                                                if !request.payload.is_empty()
                                                    && write_core_mem(&live.memory, &mut live.store, req_ptr, &request.payload).is_err()
                                                {
                                                    let trapped = free_core_buffers(
                                                        live,
                                                        &[(req_ptr, req_alloc_len), (svc_ptr, svc_alloc_len)],
                                                    )
                                                    .await;
                                                    return Err((
                                                        psf("cordis/wasm-memory", "failed writing request to linear memory"),
                                                        trapped,
                                                    ));
                                                }

                                                // Reserve 8 bytes for `(out_ptr: u32, out_len: u32)`.
                                                let out_slots = match live.alloc.call_async(&mut live.store, 8).await {
                                                    Ok(0) => {
                                                        let trapped = free_core_buffers(
                                                            live,
                                                            &[(req_ptr, req_alloc_len), (svc_ptr, svc_alloc_len)],
                                                        )
                                                        .await;
                                                        return Err((
                                                            psf("cordis/wasm-memory", "cordis_alloc returned null pointer"),
                                                            trapped,
                                                        ));
                                                    }
                                                    Ok(p) => p,
                                                    Err(e) => {
                                                        return Err((
                                                            psf("cordis/wasm-trap", format!("cordis_alloc trap: {e}")),
                                                            true,
                                                        ));
                                                    }
                                                };
                                                if write_core_mem(&live.memory, &mut live.store, out_slots, &[0u8; 8]).is_err() {
                                                    let trapped = free_core_buffers(
                                                        live,
                                                        &[(out_slots, 8), (req_ptr, req_alloc_len), (svc_ptr, svc_alloc_len)],
                                                    )
                                                    .await;
                                                    return Err((
                                                        psf("cordis/wasm-memory", "failed initializing out_slots in linear memory"),
                                                        trapped,
                                                    ));
                                                }

                                                let Some(out_len_slot_u32) = (out_slots as u32).checked_add(4) else {
                                                    let trapped = free_core_buffers(
                                                        live,
                                                        &[(out_slots, 8), (req_ptr, req_alloc_len), (svc_ptr, svc_alloc_len)],
                                                    )
                                                    .await;
                                                    return Err((
                                                        psf("cordis/wasm-memory", "out_slots pointer overflow"),
                                                        trapped,
                                                    ));
                                                };
                                                let out_len_slot = out_len_slot_u32 as i32;
                                                let status = match with_host_caller_authority(
                                                    None,
                                                    dispatch_fn.call_async(
                                                        &mut live.store,
                                                        (svc_ptr, svc_len, tag, req_ptr, req_len, out_slots, out_len_slot),
                                                    ),
                                                )
                                                .await
                                                {
                                                    Ok(s) => s,
                                                    Err(e) => {
                                                        return Err((
                                                            psf("cordis/wasm-trap", format!("cordis_service_dispatch trap: {e}")),
                                                            true,
                                                        ));
                                                    }
                                                };

                                                let out_hdr = match read_core_mem(&live.memory, &live.store, out_slots, 8) {
                                                    Ok(h) => h,
                                                    Err(_) => {
                                                        let trapped = free_core_buffers(
                                                            live,
                                                            &[(svc_ptr, svc_alloc_len), (req_ptr, req_alloc_len), (out_slots, 8)],
                                                        )
                                                        .await;
                                                        return Err((
                                                            psf("cordis/wasm-memory", "failed reading out_ptr/out_len"),
                                                            trapped,
                                                        ));
                                                    }
                                                };
                                                let resp_ptr_u32 = u32::from_le_bytes(out_hdr[0..4].try_into().unwrap_or([0; 4]));
                                                let resp_len_u32 = u32::from_le_bytes(out_hdr[4..8].try_into().unwrap_or([0; 4]));
                                                let resp_ptr = resp_ptr_u32 as i32;
                                                let resp_len = resp_len_u32 as i32;

                                                if status == CORE_STATUS_OK && resp_len_u32 > 0 && resp_ptr_u32 == 0 {
                                                    let trapped = free_core_buffers(
                                                        live,
                                                        &[(svc_ptr, svc_alloc_len), (req_ptr, req_alloc_len), (out_slots, 8)],
                                                    )
                                                    .await;
                                                    return Err((
                                                        psf(
                                                            "cordis/wasm-memory",
                                                            "null response pointer with non-zero length from Core Wasm",
                                                        ),
                                                        trapped,
                                                    ));
                                                }

                                                let resp_bytes = if status == CORE_STATUS_OK && resp_len_u32 > 0 {
                                                    match read_core_mem_with_limit(
                                                        &live.memory,
                                                        &live.store,
                                                        resp_ptr,
                                                        resp_len,
                                                        MAX_PORTABLE_PAYLOAD_BYTES,
                                                    ) {
                                                        Ok(b) => b,
                                                        Err(_) => {
                                                            let mut trapped = free_core_buffers(
                                                                live,
                                                                &[(svc_ptr, svc_alloc_len), (req_ptr, req_alloc_len), (out_slots, 8)],
                                                            )
                                                            .await;
                                                            if !trapped
                                                                && resp_ptr_u32 != 0
                                                                && free_core_buffers(live, &[(resp_ptr, resp_len)]).await
                                                            {
                                                                trapped = true;
                                                            }
                                                            return Err((
                                                                psf(
                                                                    "cordis/wasm-memory",
                                                                    "out-of-bounds or oversized response buffer from Core Wasm",
                                                                ),
                                                                trapped,
                                                            ));
                                                        }
                                                    }
                                                } else {
                                                    Vec::new()
                                                };

                                                let mut free_trapped = free_core_buffers(
                                                    live,
                                                    &[(svc_ptr, svc_alloc_len), (req_ptr, req_alloc_len), (out_slots, 8)],
                                                )
                                                .await;
                                                // Only free guest-returned response buffers when the guest
                                                // returned `STATUS_OK` and transferred ownership of a
                                                // non-null buffer.
                                                if !free_trapped
                                                    && status == CORE_STATUS_OK
                                                    && resp_ptr_u32 != 0
                                                    && free_core_buffers(live, &[(resp_ptr, resp_len)]).await
                                                {
                                                    free_trapped = true;
                                                }
                                                if free_trapped {
                                                    return Err((
                                                        psf("cordis/wasm-trap", "Core Wasm guest trapped in cordis_free"),
                                                        true,
                                                    ));
                                                }
                                                Ok((status, resp_bytes))
                                            })
                                            .await;

                                        if let Some(live) = slot_guard.guard.as_mut() {
                                            live.store.data_mut().active_exec_permit = None;
                                        }
                                        let (status, resp_bytes) = match dispatch_res {
                                            Ok(v) => v,
                                            Err((err, trapped)) => {
                                                if trapped {
                                                    metrics_for_svc.record_trap();
                                                    *slot_guard.guard = None;
                                                }
                                                slot_guard.disarm();
                                                metrics_for_svc.record_error();
                                                return Err(err);
                                            }
                                        };

                                        slot_guard.disarm();
                                        if status != CORE_STATUS_OK {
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
                            pending_publication.0 = Some(RetainedServicePublication::MultiLane(publication));
                            Ok(())
                        },
                    ),
                    )
                    .await;
                    if had_exec_permit {
                        caller.data_mut().active_exec_permit =
                            Arc::clone(&execution_semaphore_ref).acquire_owned().await.ok();
                    }
                    let resp_bytes = match host_op_res {
                        Ok(bytes) => bytes,
                        Err(code) => return Ok(code as i32),
                    };

                    if ((out_ptr_ptr as u32) == 0) != ((out_len_ptr as u32) == 0) {
                        return Ok(CORE_STATUS_INVALID_ARG);
                    }
                    if (out_ptr_ptr as u32) != 0 && (out_len_ptr as u32) != 0 {
                        if resp_bytes.is_empty() {
                            if write_core_mem(&memory, &mut caller, out_ptr_ptr, &0u32.to_le_bytes()).is_err()
                                || write_core_mem(&memory, &mut caller, out_len_ptr, &0u32.to_le_bytes()).is_err()
                            {
                                return Ok(CORE_STATUS_INVALID_ARG);
                            }
                        } else {
                            let Some(wasmtime::Extern::Func(alloc_func)) =
                                caller.get_export(SYMBOL_ALLOC)
                            else {
                                return Ok(CORE_STATUS_INTERNAL);
                            };
                            let Ok(alloc) = alloc_func.typed::<i32, i32>(&caller) else {
                                return Ok(CORE_STATUS_INTERNAL);
                            };
                            let Ok(resp_len_i32) = i32::try_from(resp_bytes.len()) else {
                                return Ok(CORE_STATUS_INVALID_ARG);
                            };
                            // Propagate nested `cordis_alloc` traps directly without
                            // calling `record_trap()` here; the enclosing guest call
                            // records the trap once so `traps_total` is not double-counted.
                            let guest_ptr = alloc.call_async(&mut caller, resp_len_i32).await?;
                            if guest_ptr == 0 {
                                return Ok(CORE_STATUS_INTERNAL);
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
                                return Ok(CORE_STATUS_INVALID_ARG);
                            }
                        }
                    }

                    if let Some(publication) = pending_publication.0.take() {
                        retained_ref.lock().push(publication);
                    }
                    Ok(CORE_STATUS_OK)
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
    authority: Arc<PluginAuthority>,
    config_bytes: Vec<u8>,
    core_live_slot: SharedCoreLiveSlot,
    retained: Arc<SyncMutex<Vec<RetainedServicePublication>>>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
    context: ForeignContext,
) -> Result<(), WasmLoadError> {
    // Enforce global lock order `slot -> execution_semaphore` across the entire
    // Core Wasm activation lifecycle (including `start` and `cordis_alloc`) so
    // any service published before `cordis_plugin_entry` cannot AB-BA deadlock
    // with `provide_codec_service` (`slot -> execution_semaphore`).
    let core_slot_id = Arc::as_ptr(&core_live_slot) as usize;
    let mut core_slot_guard = core_live_slot.lock().await;
    let exec_permit = Arc::clone(&execution_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| WasmLoadError::Engine("wasm execution semaphore closed".into()))?;
    live_stores.fetch_add(1, Ordering::AcqRel);
    struct DrainRetainedOnErr {
        retained: Arc<SyncMutex<Vec<RetainedServicePublication>>>,
        armed: bool,
    }
    impl Drop for DrainRetainedOnErr {
        fn drop(&mut self) {
            if self.armed {
                let drained = std::mem::take(&mut *self.retained.lock());
                for pub_guard in drained {
                    let _ = pub_guard.remove();
                }
            }
        }
    }
    let mut drain_guard = DrainRetainedOnErr {
        retained: Arc::clone(&retained),
        armed: true,
    };

    let state = CoreWasmStoreState {
        context,
        authority,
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
        active_exec_permit: Some(exec_permit),
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.store_limits);
    install_dual_threshold_epoch_callback(&mut store, Arc::clone(&mirrored_epoch));
    apply_store_quotas(&mut store, &limits, &mirrored_epoch, soft_yield_ticks)?;

    let instance = with_host_caller_authority(
        None,
        with_active_wasm_slot(core_slot_id, core_linker.instantiate_async(&mut store, &module)),
    )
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

    let cfg_len = i32::try_from(config_bytes.len()).map_err(|_| {
        WasmLoadError::InvalidBinary("Core Wasm config payload exceeds i32 length".into())
    })?;
    let cfg_ptr = if cfg_len > 0 {
        let ptr = with_host_caller_authority(
            None,
            with_active_wasm_slot(core_slot_id, alloc.call_async(&mut store, cfg_len)),
        )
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

    let status = with_host_caller_authority(
        None,
        with_active_wasm_slot(
            core_slot_id,
            entry.call_async(&mut store, (cfg_ptr, cfg_len)),
        ),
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
        with_host_caller_authority(
            None,
            with_active_wasm_slot(core_slot_id, free.call_async(&mut store, (cfg_ptr, cfg_len))),
        )
        .await
            .map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "cordis_free",
                    detail: format!("{e:#}"),
                }
            })?;
    }

    if status != CORE_STATUS_OK {
        return Err(WasmLoadError::PluginFailed {
            code: format!("cordis/core-wasm-status-{status}"),
            message: format!("Core Wasm `cordis_plugin_entry` returned status {status}"),
        });
    }

    store.data_mut().active_exec_permit = None;
    *core_slot_guard = Some(CoreWasmLiveStore {
        store,
        memory,
        alloc,
        free,
        service_dispatch,
    });
    drop(core_slot_guard);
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
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
    #[allow(clippy::disallowed_types)]
    component_slots: Arc<SyncMutex<Vec<Weak<AsyncMutex<WasmSlotState>>>>>,
    definition: WasmComponentDefinition,
    live_slot: SharedLiveSlot,
    core_live_slot: SharedCoreLiveSlot,
    core_retained: Arc<SyncMutex<Vec<RetainedServicePublication>>>,
    publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, ListenerRegistration>>>,
    stream_registry: Arc<SyncMutex<Option<Arc<HostStreamRegistry>>>>,
    open_streams: Arc<SyncMutex<Vec<(u64, u64)>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
}

fn resolve_plugin_max_memory_bytes(
    plugin_cap: Option<u64>,
    executor_max: usize,
) -> Result<usize, WasmLoadError> {
    match plugin_cap {
        Some(cap) => usize::try_from(cap)
            .ok()
            .filter(|&c| c <= executor_max)
            .ok_or_else(|| {
                WasmLoadError::Engine(format!(
                    "plugin max_memory_bytes ({cap}) exceeds executor max_memory_bytes ({executor_max})"
                ))
            }),
        None => Ok(executor_max),
    }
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
        let plugin_derived_context_count = Arc::clone(&self.plugin_derived_context_count);
        let executor_derived_context_count = Arc::clone(&self.executor_derived_context_count);
        let mut limits = self.limits.clone();
        let pooling_mem_err = match resolve_plugin_max_memory_bytes(
            self.definition.max_memory_bytes,
            limits.max_memory_bytes,
        ) {
            Ok(resolved_max) => {
                limits.max_memory_bytes = resolved_max;
                None
            }
            Err(err) => Some(err),
        };
        let metrics = Arc::clone(&self.metrics);
        let mirrored_epoch = Arc::clone(&self.mirrored_epoch);
        let soft_yield_ticks = self.soft_yield_ticks;
        let execution_semaphore = Arc::clone(&self.execution_semaphore);
        let component_slots = Arc::clone(&self.component_slots);
        let config_codec = self.definition.config_codec;
        let config_bytes = self.definition.config_bytes.clone();
        let authority = Arc::clone(&self.definition.authority);
        let host_env = self.definition.host_env.clone();
        let hibernatable = self.definition.hibernatable;
        let live_slot = Arc::clone(&self.live_slot);
        let core_live_slot = Arc::clone(&self.core_live_slot);
        let core_retained = Arc::clone(&self.core_retained);
        let publications = Arc::clone(&self.publications);
        let event_listeners = Arc::clone(&self.event_listeners);
        let stream_registry_slot = Arc::clone(&self.stream_registry);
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
                        authority,
                        config_bytes,
                        core_live_slot,
                        core_retained,
                        mirrored_epoch,
                        soft_yield_ticks,
                        execution_semaphore,
                        context,
                    )
                    .await;
                }
                CompiledWasmArtifact::Component(component) => component,
            };

            // Enforce global lock order `slot -> execution_semaphore` across the
            // entire Component activation lifecycle.
            let slot_id = Arc::as_ptr(&live_slot) as usize;
            let mut live_slot_guard = live_slot.lock().await;
            let exec_permit = Arc::clone(&execution_semaphore)
                .acquire_owned()
                .await
                .map_err(|_| WasmLoadError::Engine("wasm execution semaphore closed".into()))?;

            let stream_registry = HostStreamRegistry::for_context(&context).map_err(|e| {
                WasmLoadError::Engine(format!("failed to bind stream registry: {e}"))
            })?;
            *stream_registry_slot.lock() = Some(Arc::clone(&stream_registry));

            let generation_id = NEXT_WASM_GENERATION.fetch_add(1, Ordering::Relaxed);
            struct DrainComponentHandlesOnErr {
                publications: Arc<SyncMutex<HashMap<u64, MultiLaneServicePublication>>>,
                event_listeners: Arc<SyncMutex<HashMap<u64, ListenerRegistration>>>,
                armed: bool,
            }
            impl Drop for DrainComponentHandlesOnErr {
                fn drop(&mut self) {
                    if self.armed {
                        let pubs: Vec<_> = self.publications.lock().drain().map(|(_, p)| p).collect();
                        for p in pubs {
                            let _ = p.remove();
                        }
                        let listeners: Vec<_> = self.event_listeners.lock().drain().map(|(_, r)| r).collect();
                        for r in listeners {
                            r.remove();
                        }
                    }
                }
            }
            let mut drain_guard = DrainComponentHandlesOnErr {
                publications: Arc::clone(&publications),
                event_listeners: Arc::clone(&event_listeners),
                armed: true,
            };
            let codec_cache = Arc::new(PortableCodecCache::new());
            let next_handle_id = Arc::new(AtomicU64::new(1));
            let mut store = build_component_store(ComponentStoreParams {
                engine: &engine,
                generation_id,
                context: context.clone(),
                live_slot: Arc::downgrade(&live_slot),
                codec_cache: Arc::clone(&codec_cache),
                next_handle_id: Arc::clone(&next_handle_id),
                publications: Arc::clone(&publications),
                event_listeners: Arc::clone(&event_listeners),
                stream_registry: Arc::clone(&stream_registry),
                open_streams: Arc::clone(&open_streams),
                stream_cancel: Arc::clone(&stream_cancel),
                stream_cancelled: Arc::clone(&stream_cancelled),
                plugin_derived_context_count: Arc::clone(&plugin_derived_context_count),
                executor_derived_context_count: Arc::clone(&executor_derived_context_count),
                live_stores: Arc::clone(&live_stores),
                limits: limits.clone(),
                metrics: Arc::clone(&metrics),
                authority: Arc::clone(&authority),
                host_env: &host_env,
                mirrored_epoch: Arc::clone(&mirrored_epoch),
                soft_yield_ticks,
                execution_semaphore: Arc::clone(&execution_semaphore),
            })?;

            let instance = with_host_caller_authority(
                None,
                with_active_wasm_slot(slot_id, component_linker.instantiate_async(&mut store, &component)),
            )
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

            // 1. Probe static descriptor and enforce declared capabilities before activation.
            let descriptor = with_host_caller_authority(
                None,
                with_active_wasm_slot(
                    slot_id,
                    bindings.cordis_plugin_guest().call_descriptor(&mut store),
                ),
            )
            .await
            .map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "descriptor",
                    detail: format!("{e:#}"),
                }
            })?;
            validate_descriptor_permissions_json(
                &store.data().authority,
                Some(&store.data().metrics),
                &descriptor.permissions_json,
            )
            .map_err(|err| match err {
                DescriptorPermissionError::Invalid(msg) => WasmLoadError::Engine(msg),
                DescriptorPermissionError::Denied { name, scope } => {
                    WasmLoadError::CapabilityDenied { name, scope }
                }
            })?;

            // 2. Allocate root `context` resource and run guest activate() with
            //    the slot marked active so reentrant self-calls fail deterministically.
            let root_ctx_res = store
                .data_mut()
                .resource_table
                .push(WasmContextResource {
                    realm_key: 0,
                    context: context.clone(),
                    is_root: true,
                    plugin_derived_context_count: Arc::clone(&plugin_derived_context_count),
                    executor_derived_context_count: Arc::clone(&executor_derived_context_count),
                    codec_cache: Arc::clone(&codec_cache),
                })
                .map_err(|e| {
                    WasmLoadError::Engine(format!("failed to allocate root context resource: {e}"))
                })?;

            store.data_mut().active_exec_permit = Some(exec_permit);
            let activate_res = with_host_caller_authority(
                None,
                with_active_wasm_slot(
                    slot_id,
                    bindings.cordis_plugin_guest().call_activate(
                        &mut store,
                        root_ctx_res,
                        dual_codec_to_wit(config_codec),
                        &config_bytes,
                    ),
                ),
            )
            .await;
            store.data_mut().active_exec_permit = None;
            match activate_res {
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
                    live_slot: Arc::downgrade(&live_slot),
                    codec_cache,
                    next_handle_id,
                    publications,
                    event_listeners,
                    stream_registry,
                    open_streams,
                    stream_cancel,
                    stream_cancelled,
                    live_stores,
                    plugin_derived_context_count,
                    executor_derived_context_count,
                    limits,
                    metrics,
                    authority,
                    host_env,
                    mirrored_epoch,
                    soft_yield_ticks,
                    execution_semaphore: Arc::clone(&execution_semaphore),
                }))
            } else {
                None
            };

            *live_slot_guard = WasmSlotState::Live(WasmLiveStore {
                store,
                bindings,
                hibernation_blueprint,
                last_active: Instant::now(),
            });
            drop(live_slot_guard);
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
            let mut cleanup_err = ExecutorCleanupError::empty();

            // Cancel and close all streams owned by this instance BEFORE awaiting
            // `self.live_slot.lock()` so blocked `stream_send`/`stream_recv` calls
            // unwind immediately and never stall Fiber disposal.
            self.stream_cancelled.store(true, Ordering::Release);
            self.stream_cancel.notify_waiters();
            let stream_reg = self.stream_registry.lock().clone();
            let streams_to_close = std::mem::take(&mut *self.open_streams.lock());
            if let Some(ref reg) = stream_reg {
                for (tx_handle, rx_handle) in streams_to_close {
                    let _ = reg.close(rx_handle);
                    let _ = reg.close(tx_handle);
                }
            }

            // Unregister all component service publications & event listeners.
            let pubs: Vec<_> = self.publications.lock().drain().map(|(_, p)| p).collect();
            for p in pubs {
                if let Err(err) = p.remove() {
                    cleanup_err.push("wasm.publication.remove", err.to_string());
                }
            }
            let listeners: Vec<_> = self.event_listeners.lock().drain().map(|(_, r)| r).collect();
            for r in listeners {
                r.remove();
            }

            // Explicitly remove Core Wasm publications.
            let core_pubs = std::mem::take(&mut *self.core_retained.lock());
            for p in core_pubs {
                if let Err(err) = p.remove() {
                    cleanup_err.push("core_wasm.publication.remove", err.to_string());
                }
            }

            let slot_state = {
                let mut guard = self.live_slot.lock().await;
                std::mem::replace(&mut *guard, WasmSlotState::Closed)
            };
            let late_streams = std::mem::take(&mut *self.open_streams.lock());
            if let Some(ref reg) = stream_reg {
                for (tx_handle, rx_handle) in late_streams {
                    let _ = reg.close(rx_handle);
                    let _ = reg.close(tx_handle);
                }
            }
            if let WasmSlotState::Live(mut live) = slot_state {
                live.store.data_mut().active_exec_permit =
                    Arc::clone(&self.execution_semaphore).acquire_owned().await.ok();
                if let Err(err) = refill_store_quotas(
                    &mut live.store,
                    &self.limits,
                    &self.mirrored_epoch,
                    self.soft_yield_ticks,
                ) {
                    live.store.data_mut().active_exec_permit = None;
                    cleanup_err.push("wasm.dispose.quota", err.to_string());
                } else {
                    match with_host_caller_authority(
                        None,
                        live.bindings
                            .cordis_plugin_guest()
                            .call_dispose(&mut live.store, WitCloseReason::Dispose),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            cleanup_err.push(
                                "wasm.dispose.plugin_error",
                                format!("{}: {}", err.code, err.message),
                            );
                        }
                        Err(trap) => {
                            self.metrics.record_trap();
                            cleanup_err.push("wasm.dispose.trap", trap.to_string());
                        }
                    }
                }
                drop(live);
            }
            let core_live = {
                let mut guard = self.core_live_slot.lock().await;
                guard.take()
            };
            drop(core_live);

            if !cleanup_err.is_empty() {
                return Err(WasmLoadError::Cleanup(cleanup_err));
            }
            Ok(())
        })
    }
}

struct EpochTickerGuard {
    stop: Arc<(SyncMutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EpochTickerGuard {
    fn spawn(
        engine: &Arc<Engine>,
        mirrored_epoch: Arc<AtomicU64>,
        interval: Duration,
    ) -> Result<Self, WasmLoadError> {
        let stop = Arc::new((SyncMutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let engine_weak = Arc::downgrade(engine);
        let interval = interval.max(Duration::from_millis(1));
        let handle = std::thread::Builder::new()
            .name("cordis-wasm-epoch".into())
            .spawn(move || {
                let (lock, cvar) = &*stop_bg;
                let mut next_tick = Instant::now() + interval;
                let mut stopped = lock.lock();
                while !*stopped {
                    let now = Instant::now();
                    if now >= next_tick {
                        drop(stopped);
                        let Some(engine) = engine_weak.upgrade() else {
                            return;
                        };
                        mirrored_epoch.fetch_add(1, Ordering::AcqRel);
                        engine.increment_epoch();
                        next_tick = Instant::now() + interval;
                        stopped = lock.lock();
                    } else {
                        let wait = next_tick.saturating_duration_since(now);
                        cvar.wait_for(&mut stopped, wait);
                    }
                }
            })
            .map_err(|e| {
                WasmLoadError::Engine(format!("failed to spawn epoch ticker thread: {e}"))
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for EpochTickerGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop;
        {
            let mut stopped = lock.lock();
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ArtifactCodecFns<T> {
    deserialize: fn(&Engine, &[u8]) -> Result<T, wasmtime::Error>,
    compile: fn(&Engine, &[u8]) -> Result<T, WasmLoadError>,
    serialize: fn(&T) -> Result<Vec<u8>, wasmtime::Error>,
}

fn load_or_compile_artifact_sync<T>(
    engine: &Engine,
    kind: WasmArtifactKind,
    wasm_bytes: &[u8],
    cwasm_cache_dir: Option<&Path>,
    cwasm_stats: &CwasmCacheStats,
    codec: ArtifactCodecFns<T>,
) -> Result<Arc<T>, WasmLoadError> {
    let ArtifactCodecFns {
        deserialize,
        compile,
        serialize,
    } = codec;
    let cache_path = cwasm_cache_dir.map(|cache_dir| {
        let key = cwasm_cache_key(engine, kind, wasm_bytes);
        cache_dir.join(format!("{}.cwasm", hex_encode_32(&key)))
    });

    if let (Some(cache_dir), Some(cache_path)) = (cwasm_cache_dir, cache_path.as_ref()) {
        match validate_cwasm_cache_dir_impl(cache_dir) {
            Ok(()) => {
                if cache_path.exists() {
                    match read_verified_cwasm_cache_file(cache_path) {
                        Ok(verified_bytes) => {
                            // SAFETY: `cache_dir` and the opened file descriptor were
                            // verified via `fstat` (`safe_fs`) for owner-only permissions
                            // (`0o700` / `0o600`), non-symlink, matching EUID, and bounded
                            // size, then read directly from that verified fd (zero path
                            // TOCTOU), and the cache key binds
                            // `engine.precompile_compatibility_hash()` + `wasm_bytes`.
                            match deserialize(engine, &verified_bytes) {
                                Ok(artifact) => {
                                    cwasm_stats.hits.fetch_add(1, Ordering::Relaxed);
                                    return Ok(Arc::new(artifact));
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

    let artifact = compile(engine, wasm_bytes)?;

    if let (Some(cache_dir), Some(cache_path)) = (cwasm_cache_dir, cache_path.as_ref())
        && let Ok(serialized) = serialize(&artifact)
        && write_cwasm_atomic(cache_dir, cache_path, &serialized).is_err()
    {
        cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
    }

    Ok(Arc::new(artifact))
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
    #[allow(clippy::disallowed_types)]
    component_slots: Arc<SyncMutex<Vec<Weak<AsyncMutex<WasmSlotState>>>>>,
}

impl WasmtimeExecutor {
    /// Construct a new [`WasmtimeExecutor`] with the Default Low-Footprint
    /// Profile (`epoch_interruption(true)`, `consume_fuel(false)`, 2 MiB linear
    /// memory ceiling, 256 KiB async stack / 128 KiB Wasm stack, 32 concurrent
    /// executions).
    pub fn new() -> Result<Self, WasmLoadError> {
        Self::with_limits(WasmResourceLimits::default())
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
        )?);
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
    pub fn with_epoch_tick_interval(mut self, interval: Duration) -> Result<Self, WasmLoadError> {
        let interval = interval.max(Duration::from_millis(1));
        self._epoch_ticker = Arc::new(EpochTickerGuard::spawn(
            &self.engine,
            Arc::clone(&self.mirrored_epoch),
            interval,
        )?);
        Ok(self)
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
        self.get_or_compile_component_with_disk_cache(wasm_bytes, true)
            .await
    }

    async fn get_or_compile_component_with_disk_cache(
        &self,
        wasm_bytes: Arc<[u8]>,
        use_disk_cache: bool,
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
        let cache_dir = use_disk_cache.then(|| self.cwasm_cache_dir.clone()).flatten();
        let stats = Arc::clone(&self.cwasm_stats);
        let compiled = tokio::task::spawn_blocking(move || {
            load_or_compile_artifact_sync(
                &engine,
                WasmArtifactKind::Component,
                &bytes,
                cache_dir.as_deref(),
                &stats,
                ArtifactCodecFns {
                    deserialize: |eng, bytes| unsafe { Component::deserialize(eng, bytes) },
                    compile: |eng, b| {
                        Component::new(eng, b).map_err(|e| WasmLoadError::Engine(format!("{e:#}")))
                    },
                    serialize: Component::serialize,
                },
            )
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
        self.get_or_compile_module_with_disk_cache(wasm_bytes, true)
            .await
    }

    async fn get_or_compile_module_with_disk_cache(
        &self,
        wasm_bytes: Arc<[u8]>,
        use_disk_cache: bool,
    ) -> Result<Arc<Module>, WasmLoadError> {
        let hash = content_hash_bytes(&wasm_bytes);
        if let Some(existing) = self.module_cache.lock().get(&hash).and_then(Weak::upgrade) {
            return Ok(existing);
        }

        let engine = Arc::clone(&self.engine);
        let bytes = Arc::clone(&wasm_bytes);
        let cache_dir = use_disk_cache.then(|| self.cwasm_cache_dir.clone()).flatten();
        let stats = Arc::clone(&self.cwasm_stats);
        let compiled = tokio::task::spawn_blocking(move || {
            load_or_compile_artifact_sync(
                &engine,
                WasmArtifactKind::CoreModule,
                &bytes,
                cache_dir.as_deref(),
                &stats,
                ArtifactCodecFns {
                    deserialize: |eng, bytes| unsafe { Module::deserialize(eng, bytes) },
                    compile: |eng, b| {
                        Module::new(eng, b).map_err(|e| {
                            WasmLoadError::InvalidBinary(format!("core wasm compile failed: {e:#}"))
                        })
                    },
                    serialize: Module::serialize,
                },
            )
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
    pub async fn hibernate_idle_plugins(&self, min_idle: Duration) -> usize {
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
                && live.last_active.elapsed() >= min_idle
                && live
                    .hibernation_blueprint
                    .as_ref()
                    .is_some_and(|bp| bp.open_streams.lock().is_empty())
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
        resolve_plugin_max_memory_bytes(config.max_memory_bytes, self.limits.max_memory_bytes)?;
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let executor = self.clone();
        Box::pin(async move {
            let use_disk_cache = definition.cache_compiled_module.unwrap_or(true);
            let compiled = match definition.artifact_kind {
                WasmArtifactKind::Component => CompiledWasmArtifact::Component(
                    executor
                        .get_or_compile_component_with_disk_cache(
                            Arc::clone(&definition.wasm_bytes),
                            use_disk_cache,
                        )
                        .await?,
                ),
                WasmArtifactKind::CoreModule => CompiledWasmArtifact::CoreModule(
                    executor
                        .get_or_compile_module_with_disk_cache(
                            Arc::clone(&definition.wasm_bytes),
                            use_disk_cache,
                        )
                        .await?,
                ),
            };
            Ok(WasmComponentInstance {
                engine: Arc::clone(&executor.engine),
                component_linker: Arc::clone(&executor.component_linker),
                core_linker: Arc::clone(&executor.core_linker),
                compiled,
                live_stores: Arc::clone(&executor.live_stores),
                plugin_derived_context_count: Arc::new(AtomicUsize::new(0)),
                executor_derived_context_count: Arc::clone(&executor.derived_context_count),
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
                core_retained: Arc::new(SyncMutex::new(Vec::new())),
                publications: Arc::new(SyncMutex::new(HashMap::new())),
                event_listeners: Arc::new(SyncMutex::new(HashMap::new())),
                stream_registry: Arc::new(SyncMutex::new(None)),
                open_streams: Arc::new(SyncMutex::new(Vec::new())),
                stream_cancel: Arc::new(Notify::new()),
                stream_cancelled: Arc::new(AtomicBool::new(false)),
            })
        })
    }
}

#[cfg(test)]
mod cwasm_cache_dir_tests {
    use super::*;

    #[test]
    fn cwasm_cache_dir_creates_missing_private_dir_and_rejects_symlinks_or_world_writable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fresh = tmp.path().join("auto_cwasm_cache");
        assert!(!fresh.exists());
        ensure_cwasm_cache_dir_impl(&fresh).expect("create missing private cache dir");
        assert!(fresh.is_dir());
        validate_cwasm_cache_dir_impl(&fresh).expect("validate fresh private cache dir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};

            let link = tmp.path().join("symlink_cache");
            symlink(&fresh, &link).expect("create symlink");
            assert!(validate_cwasm_cache_dir_impl(&link).is_err());
            assert!(ensure_cwasm_cache_dir_impl(&link).is_err());

            if unsafe { libc::geteuid() } != 0 {
                std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o777))
                    .expect("chmod 0777");
                assert!(validate_cwasm_cache_dir_impl(&fresh).is_err());
                assert!(ensure_cwasm_cache_dir_impl(&fresh).is_err());
                std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o700))
                    .expect("restore 0700");
            }
        }
    }

    fn block_on_std<F: std::future::Future>(fut: F) -> F::Output {
        struct ThreadWaker(std::thread::Thread);
        impl std::task::Wake for ThreadWaker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut fut = std::pin::pin!(fut);
        loop {
            if let std::task::Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
                return val;
            }
            std::thread::park();
        }
    }

    fn make_auth(
        plugin_id: &str,
        allow: &[&str],
        dirs: Option<ContainerDirs>,
    ) -> Arc<PluginAuthority> {
        let grant = cordis_permissions::PermissionGrant::compile(
            plugin_id,
            &cordis_permissions::PermissionEntitlements::default(),
            None,
            &cordis_permissions::PermissionPolicyConfig {
                preset: cordis_permissions::PermissionPreset::Restricted,
                allow: allow.iter().copied().map(str::to_owned).collect(),
                ..Default::default()
            },
            dirs,
        )
        .expect("compile test auth");
        Arc::new(PluginAuthority::from_grant(grant))
    }

    #[test]
    fn wasm_max_memory_bounds_and_host_context_permission_methods_hold() {
        assert_eq!(
            resolve_plugin_max_memory_bytes(None, 16_777_216).unwrap(),
            16_777_216
        );
        assert_eq!(
            resolve_plugin_max_memory_bytes(Some(2_097_152), 16_777_216).unwrap(),
            2_097_152
        );
        assert_eq!(
            resolve_plugin_max_memory_bytes(Some(16_777_216), 16_777_216).unwrap(),
            16_777_216
        );
        assert!(resolve_plugin_max_memory_bytes(Some(16_777_217), 16_777_216).is_err());

        let exec = WasmtimeExecutor::new().expect("new executor");
        let max_mem = exec.limits.max_memory_bytes as u64;
        let core_magic = b"\0asm\x01\0\0\0".to_vec();
        assert!(
            exec.prepare(
                WasmComponentDefinition::from_bytes(
                    "test.mem.ok",
                    "test.mem.ok",
                    core_magic.clone()
                )
                .expect("from_bytes")
                .with_max_memory_bytes(max_mem)
            )
            .is_ok()
        );
        assert!(
            exec.prepare(
                WasmComponentDefinition::from_bytes("test.mem.over", "test.mem.over", core_magic)
                    .expect("from_bytes")
                    .with_max_memory_bytes(max_mem + 1)
            )
            .is_err()
        );

        struct CapExec(Arc<SyncMutex<Option<ForeignContext>>>);
        struct CapInst(Arc<SyncMutex<Option<ForeignContext>>>);
        impl crate::PluginExecutor for CapExec {
            type Config = ();
            type Definition = ();
            type Instance = CapInst;
            type Error = std::convert::Infallible;
            fn prepare(&self, (): ()) -> Result<(), Self::Error> {
                Ok(())
            }
            fn instantiate(
                &self,
                (): (),
            ) -> crate::ExecutorFuture<'_, Result<CapInst, Self::Error>> {
                let s = Arc::clone(&self.0);
                Box::pin(async move { Ok(CapInst(s)) })
            }
        }
        impl crate::ForeignInstance for CapInst {
            type Error = std::convert::Infallible;
            fn activate(
                &mut self,
                ctx: ForeignContext,
            ) -> crate::ExecutorFuture<'_, Result<(), Self::Error>> {
                *self.0.lock() = Some(ctx);
                Box::pin(async { Ok(()) })
            }
            fn close(self) -> crate::ExecutorFuture<'static, Result<(), Self::Error>> {
                Box::pin(async { Ok(()) })
            }
        }

        block_on_std(async {
            let root = cordis_core::Context::new();
            let cap_slot = Arc::new(SyncMutex::new(None));
            let plugin = crate::ForeignPlugin::new(
                "test.wasm.cap",
                Arc::new(CapExec(Arc::clone(&cap_slot))),
            );
            let input = cordis_core::Plugin::prepare(&plugin, ()).unwrap();
            let handle = root
                .spawn(cordis_core::PreparedPlugin::from_input(plugin, input))
                .await
                .expect("spawn capture");
            let fctx = cap_slot.lock().take().expect("captured ForeignContext");

            let tmp = tempfile::tempdir().expect("tempdir");
            let dirs = ContainerDirs::try_new(
                tmp.path().join("d"),
                tmp.path().join("c"),
                tmp.path().join("t"),
            )
            .expect("container dirs");

            let stream_reg = HostStreamRegistry::for_context(&fctx).expect("stream reg");
            let host_env = BTreeMap::new();
            let build_state = |auth: Arc<PluginAuthority>| {
                build_component_store(ComponentStoreParams {
                    engine: &exec.engine,
                    generation_id: 1,
                    context: fctx.clone(),
                    live_slot: Weak::new(),
                    codec_cache: Arc::new(PortableCodecCache::new()),
                    next_handle_id: Arc::new(AtomicU64::new(1)),
                    publications: Arc::new(SyncMutex::new(HashMap::new())),
                    event_listeners: Arc::new(SyncMutex::new(HashMap::new())),
                    stream_registry: Arc::clone(&stream_reg),
                    open_streams: Arc::new(SyncMutex::new(Vec::new())),
                    stream_cancel: Arc::new(Notify::new()),
                    stream_cancelled: Arc::new(AtomicBool::new(false)),
                    plugin_derived_context_count: Arc::new(AtomicUsize::new(0)),
                    executor_derived_context_count: Arc::new(AtomicUsize::new(0)),
                    live_stores: Arc::new(AtomicUsize::new(0)),
                    limits: exec.limits.clone(),
                    metrics: Arc::new(ExecutorMetrics::new()),
                    authority: auth,
                    host_env: &host_env,
                    mirrored_epoch: Arc::new(AtomicU64::new(0)),
                    soft_yield_ticks: 10,
                    execution_semaphore: Arc::new(Semaphore::new(4)),
                })
                .expect("build store")
            };

            let mut denied_store = build_state(make_auth("test.wasm.denied", &[], None));
            assert!(!denied_store.data().is_capability_granted("fs:read", "data"));
            assert!(
                !wit_host::HostContext::caller_has_permission(
                    denied_store.data_mut(),
                    Resource::new_own(0),
                    "demo:perm".to_owned(),
                )
                .await
                .unwrap()
            );
            assert!(
                wit_host::HostContext::container_dir(
                    denied_store.data_mut(),
                    Resource::new_own(0),
                    WitContainerDirKind::Data,
                )
                .await
                .unwrap()
                .is_err()
            );

            let mut nodir_store = build_state(make_auth("test.wasm.nodir", &["fs:read"], None));
            assert!(
                wit_host::HostContext::container_dir(
                    nodir_store.data_mut(),
                    Resource::new_own(0),
                    WitContainerDirKind::Data,
                )
                .await
                .unwrap()
                .is_err()
            );

            let mut ok_store = build_state(make_auth(
                "test.wasm.ok",
                &["fs:read", "service:call:svc.ok"],
                Some(dirs),
            ));
            assert!(
                ok_store
                    .data()
                    .is_capability_granted("service:call", "svc.ok")
            );
            ok_store.data_mut().active_caller =
                Some(make_auth("test.caller", &["demo:allowed"], None));
            assert!(
                wit_host::HostContext::caller_has_permission(
                    ok_store.data_mut(),
                    Resource::new_own(0),
                    "demo:allowed".to_owned(),
                )
                .await
                .unwrap()
            );
            assert!(
                !wit_host::HostContext::caller_has_permission(
                    ok_store.data_mut(),
                    Resource::new_own(0),
                    "demo:missing".to_owned(),
                )
                .await
                .unwrap()
            );
            assert_eq!(
                wit_host::HostContext::container_dir(
                    ok_store.data_mut(),
                    Resource::new_own(0),
                    WitContainerDirKind::Data,
                )
                .await
                .unwrap()
                .unwrap(),
                "/data"
            );
            assert_eq!(
                wit_host::HostContext::container_dir(
                    ok_store.data_mut(),
                    Resource::new_own(0),
                    WitContainerDirKind::Cache,
                )
                .await
                .unwrap()
                .unwrap(),
                "/cache"
            );
            assert_eq!(
                wit_host::HostContext::container_dir(
                    ok_store.data_mut(),
                    Resource::new_own(0),
                    WitContainerDirKind::Tmp,
                )
                .await
                .unwrap()
                .unwrap(),
                "/tmp"
            );

            handle.dispose().await.unwrap();
        });
    }
}
