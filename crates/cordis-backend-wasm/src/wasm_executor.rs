//! Wasmtime Component Model plugin executor (`cordis:plugin@0.4.0`).
//!
//! Instantiates a Wasmtime [`Store`] per Cordis Fiber generation, enforces
//! explicit host capability grants, negotiates multi-codec `Portable` Services
//! (`rkyv`, `CBOR`, `JSON`, `postcard`), bridges scoped Events via Component
//! Model resources, supports transactional `Store` hibernation and rehydration,
//! and guarantees zero leaked Stores or handles on trap, cancellation, or
//! disposal.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use sha2::Digest as _;

use cordis_bundle::WasmBundleExtension;
use cordis_bundle::safe_fs::{self, OwnershipPolicy};
use cordis_core::event::{
    ListenerRegistration, OpaqueWirePayload, QueryOutcome, Routing, WireBytes, mapper, observer,
    responder,
};
use cordis_core::observation::RuntimeObservation;
use cordis_core::service::{
    MultiLaneServicePublication, PortableContract, PortableServiceFailure, ServiceName,
};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_foreign::async_boundary::InlineStack;
use cordis_foreign::{AsyncSlotMutex, AsyncSlotMutexGuard};
use cordis_permissions::{ContainerDirs, PluginAuthority, validate_identifier_256};
use cordis_plugin_abi::c_abi_v1::{
    LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE, LISTENER_FLAG_PREPEND, STATUS_INTERNAL,
    STATUS_INVALID_ARG, STATUS_OK, STATUS_PERMISSION_DENIED, STATUS_QUOTA_EXCEEDED,
    STATUS_UNAVAILABLE, SYMBOL_ALLOC, SYMBOL_ENTRY, SYMBOL_FREE, SYMBOL_HOST_CALL,
    SYMBOL_SERVICE_DISPATCH,
};
use cordis_plugin_abi::stabby_v1::AbiBytes;
use cordis_plugin_abi::v1::{
    AbiError, AbiStatusCode, BoundaryLimits, CodecMask, ContractFingerprint, IntoBoundedString,
    WireCodec,
};
use parking_lot::{Condvar, Mutex as SyncMutex};
use thiserror::Error;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use wasmtime::component::{Component, HasSelf, Linker, Resource, ResourceTable};
use wasmtime::{
    Caller, Config, Engine, Linker as CoreLinker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc, UpdateDeadline,
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use crate::core_host_op::dispatch_c_abi_host_op_async;
use crate::wasi_permissions::{
    DescriptorPermissionError, check_domain_authority_capability,
    check_scoped_authority_capability, current_host_caller_authority, default_restricted_authority,
    validate_descriptor_permissions_json, with_host_caller_authority,
};
use cordis_foreign::dual_lane::{
    CodecCacheTarget, CodecId, CodecRequest, CodecResponse, CodecSet, ExecutorCleanupError,
    MAX_HOST_HANDLES_PER_PLUGIN, MAX_PORTABLE_PAYLOAD_BYTES, PortableCodecCache,
    default_portable_contract, listener_options_from_flags, provide_codec_service,
};
use cordis_foreign::error_map::{
    abi_status_to_portable_failure, core_psf, dual_codec_to_wire_id, map_codec_service_error,
    map_foreign_event_registration_error, map_foreign_handle_error,
    map_foreign_wire_dispatch_error, map_multi_lane_control_error, map_stream_error,
    try_dual_codec,
};
use cordis_foreign::foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use cordis_foreign::sandbox::{
    CallLatencyGuard, ExecutorMetrics, WasmAllocationMode, WasmResourceLimits,
};
use cordis_foreign::stream::{CordisStreamLimits, HostStreamRegistry};

use cordis_wit_bindings as wit_bindings;

use wit_bindings::cordis::plugin::host::{
    self as wit_host, RealmMapping as WitRealmMapping, StreamPair as WitStreamPair,
};
use wit_bindings::cordis::plugin::types::{
    CloseReason as WitCloseReason, Codec as WitCodec, ContainerDirKind as WitContainerDirKind,
    EventEnvelope as WitEventEnvelope, EventRole as WitEventRole,
    ListenerFlags as WitListenerFlags, LogLevel as WitLogLevel, PluginError as WitPluginError,
    PortableServiceEntry as WitPortableServiceEntry, ServiceEnvelope as WitServiceEnvelope,
    StatusCode as WitStatusCode, StreamFrame as WitStreamFrame,
};

#[derive(Debug, Error)]
#[error("{0}")]
struct WasmEventError(String);

/// Canonical WIT package coordinate for the fixed Cordis framework world.
pub const CORDIS_WIT_PACKAGE: &str = "cordis:plugin@0.4.0";

/// Maximum `.cwasm` or `.wasm` artifact size read from disk (128 MiB).
const MAX_CWASM_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum serialized event payload size across Wasm boundaries (4 MiB).
const MAX_EVENT_PAYLOAD_BYTES: usize = BoundaryLimits::DEFAULT.max_event_payload_bytes;

/// Binary classification of a `.wasm` artifact detected from its 8-byte header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    /// One or more cleanup steps failed during Wasm instance teardown.
    #[error("wasm cleanup failed: {0}")]
    Cleanup(#[from] ExecutorCleanupError),
}

#[derive(Debug, Error)]
enum RehydrateError {
    #[error("wasm rehydrate plugin error ({code}): {message}")]
    Plugin {
        status: AbiStatusCode,
        code: String,
        message: String,
    },
    #[error("wasm rehydrate fatal failure: {0}")]
    Fatal(String),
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
/// `cordis:plugin@0.4.0` or a C-symbol Core Wasm Module targeting `c_abi_v1`)
/// bound to [`WasmtimeExecutor`].
#[derive(Clone)]
pub struct WasmComponentDefinition {
    id: String,
    name: String,
    wasm_bytes: Arc<[u8]>,
    file_stamp: Option<cordis_bundle::FileStamp>,
    content_digest: OnceLock<cordis_bundle::Sha256Digest>,
    artifact_kind: WasmArtifactKind,
    config_codec: CodecId,
    config_bytes: Vec<u8>,
    inject: Vec<InjectSpec>,
    authority: OnceLock<Arc<PluginAuthority>>,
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
    /// Lazily initializes a fail-closed deny-all [`PluginAuthority`] unless
    /// overridden via [`Self::with_authority`].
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
            file_stamp: None,
            content_digest: OnceLock::new(),
            artifact_kind,
            config_codec: CodecId::Json,
            config_bytes: b"{}".to_vec(),
            inject: Vec::new(),
            authority: OnceLock::new(),
            host_env: BTreeMap::new(),
            hibernatable: false,
            max_memory_bytes: None,
            cache_compiled_module: None,
        })
    }

    /// Create a new Wasm plugin definition by reading a bounded regular `.wasm`
    /// file from disk without following symlinks, capturing its [`cordis_bundle::FileStamp`]
    /// without eagerly computing SHA-256.
    pub fn from_file(
        id: impl Into<String>,
        name: impl Into<String>,
        path: impl AsRef<Path>,
    ) -> Result<Self, WasmLoadError> {
        let (bytes, file_stamp) = safe_fs::read_regular_file_bounded_with_stamp(
            path.as_ref(),
            MAX_CWASM_CACHE_BYTES,
            safe_fs::SymlinkPolicy::NoFollow,
        )
        .map_err(|err| match err {
            safe_fs::SafeFsError::Io { source, .. } => WasmLoadError::Io(source),
            other => WasmLoadError::Engine(format!("wasm artifact rejected: {other}")),
        })?;
        let mut def = Self::from_bytes(id, name, bytes)?;
        def.file_stamp = file_stamp;
        Ok(def)
    }

    /// Attach a pre-captured `O_NOFOLLOW` [`cordis_bundle::FileStamp`] for L1 cache lookup.
    #[must_use]
    pub fn with_file_stamp(mut self, file_stamp: Option<cordis_bundle::FileStamp>) -> Self {
        self.file_stamp = file_stamp;
        self
    }

    /// Lazily compute and memoize the SHA-256 content digest of the artifact bytes.
    pub fn content_digest(&self) -> cordis_bundle::Sha256Digest {
        *self
            .content_digest
            .get_or_init(|| cordis_bundle::sha256_of(&self.wasm_bytes))
    }

    /// Return whether the lazy SHA-256 content digest has already been computed.
    #[doc(hidden)]
    pub fn has_computed_content_digest(&self) -> bool {
        self.content_digest.get().is_some()
    }

    /// Return the detected [`WasmArtifactKind`] (`Component` or `CoreModule`).
    pub fn artifact_kind(&self) -> WasmArtifactKind {
        self.artifact_kind
    }

    /// Override the encoded config payload and codec passed to `guest.activate`
    /// and `guest.rehydrate`.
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

    /// Return the compiled component or module bytes.
    pub fn wasm_bytes(&self) -> &[u8] {
        &self.wasm_bytes
    }

    /// Return the fail-closed [`PluginAuthority`] governing this plugin.
    pub fn authority(&self) -> &Arc<PluginAuthority> {
        self.authority
            .get_or_init(|| default_restricted_authority(&self.id))
    }

    /// Opt this plugin into idle `Store` hibernation.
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
    /// confinement.
    pub fn with_authority(mut self, authority: Arc<PluginAuthority>) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(authority);
        self.authority = cell;
        self
    }

    /// Attach scoped [`ContainerDirs`] for WASI preopens and `container_dir` hostcalls.
    pub fn with_container_dirs(mut self, container_dirs: ContainerDirs) -> Self {
        let updated = Arc::new(self.authority().with_container_dirs(Some(container_dirs)));
        let cell = OnceLock::new();
        let _ = cell.set(updated);
        self.authority = cell;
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

    /// Apply load-time Wasm settings from a [`WasmBundleExtension`].
    pub fn with_bundle_extension(mut self, ext: &WasmBundleExtension) -> Self {
        self.hibernatable = ext.hibernatable;
        self.max_memory_bytes = Some(ext.max_memory_bytes);
        self.cache_compiled_module = Some(ext.cache_compiled_module);
        self
    }
}

static NEXT_WASM_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_REHYDRATE_EPOCH: AtomicU64 = AtomicU64::new(1);

const fn abi_status_to_wit(status: AbiStatusCode) -> WitStatusCode {
    match status {
        AbiStatusCode::Ok => WitStatusCode::Ok,
        AbiStatusCode::InvalidArg => WitStatusCode::InvalidArg,
        AbiStatusCode::NotFound => WitStatusCode::NotFound,
        AbiStatusCode::PermissionDenied => WitStatusCode::PermissionDenied,
        AbiStatusCode::Timeout => WitStatusCode::Timeout,
        AbiStatusCode::Cancelled => WitStatusCode::Cancelled,
        AbiStatusCode::BackpressureFull => WitStatusCode::BackpressureFull,
        AbiStatusCode::QuotaExceeded => WitStatusCode::QuotaExceeded,
        AbiStatusCode::Draining => WitStatusCode::Draining,
        AbiStatusCode::Internal => WitStatusCode::Internal,
        AbiStatusCode::AbiMismatch => WitStatusCode::AbiMismatch,
        AbiStatusCode::Unavailable => WitStatusCode::Unavailable,
        AbiStatusCode::CodecUnsupported => WitStatusCode::CodecUnsupported,
        AbiStatusCode::PolledAfterCompletion => WitStatusCode::PolledAfterCompletion,
        AbiStatusCode::CodecChanged => WitStatusCode::CodecChanged,
    }
}

const fn wit_status_to_abi(status: WitStatusCode) -> AbiStatusCode {
    match status {
        WitStatusCode::Ok => AbiStatusCode::Ok,
        WitStatusCode::InvalidArg => AbiStatusCode::InvalidArg,
        WitStatusCode::NotFound => AbiStatusCode::NotFound,
        WitStatusCode::PermissionDenied => AbiStatusCode::PermissionDenied,
        WitStatusCode::Timeout => AbiStatusCode::Timeout,
        WitStatusCode::Cancelled => AbiStatusCode::Cancelled,
        WitStatusCode::BackpressureFull => AbiStatusCode::BackpressureFull,
        WitStatusCode::QuotaExceeded => AbiStatusCode::QuotaExceeded,
        WitStatusCode::Draining => AbiStatusCode::Draining,
        WitStatusCode::Internal => AbiStatusCode::Internal,
        WitStatusCode::AbiMismatch => AbiStatusCode::AbiMismatch,
        WitStatusCode::Unavailable => AbiStatusCode::Unavailable,
        WitStatusCode::CodecUnsupported => AbiStatusCode::CodecUnsupported,
        WitStatusCode::PolledAfterCompletion => AbiStatusCode::PolledAfterCompletion,
        WitStatusCode::CodecChanged => AbiStatusCode::CodecChanged,
    }
}

fn plugin_err(
    status: AbiStatusCode,
    code: impl IntoBoundedString,
    message: impl IntoBoundedString,
) -> WitPluginError {
    let raw_code = code.into_bounded_string();
    let canonical_code = if raw_code.is_empty() {
        status.default_code().to_owned()
    } else {
        raw_code
    };
    WitPluginError {
        status: abi_status_to_wit(status),
        code: canonical_code,
        message: message.into_bounded_string(),
    }
}

fn plugin_status_err(status: AbiStatusCode, message: impl IntoBoundedString) -> WitPluginError {
    plugin_err(status, status.default_code(), message)
}

fn abi_error_to_wit(err: AbiError) -> WitPluginError {
    plugin_err(err.status, err.code.as_str(), err.message.as_str())
}

fn portable_contract_for_id(contract_id: &str) -> Result<PortableContract, WitPluginError> {
    default_portable_contract(contract_id)
        .map_err(|e| plugin_status_err(AbiStatusCode::InvalidArg, e))
}

const fn wit_codec_to_dual(codec: WitCodec) -> CodecId {
    match codec {
        WitCodec::Rkyv => CodecId::Rkyv,
        WitCodec::Cbor => CodecId::Cbor,
        WitCodec::Json => CodecId::Json,
        WitCodec::Postcard => CodecId::Postcard,
    }
}

const fn dual_codec_to_wit(codec: CodecId) -> WitCodec {
    match codec {
        CodecId::Cbor => WitCodec::Cbor,
        CodecId::Json => WitCodec::Json,
        CodecId::Postcard => WitCodec::Postcard,
        CodecId::Rkyv | _ => WitCodec::Rkyv,
    }
}

const fn wit_codec_to_wire(codec: WitCodec) -> WireCodec {
    match codec {
        WitCodec::Rkyv => WireCodec::Rkyv,
        WitCodec::Cbor => WireCodec::Cbor,
        WitCodec::Json => WireCodec::Json,
        WitCodec::Postcard => WireCodec::Postcard,
    }
}

const fn wire_codec_to_wit(codec: WireCodec) -> WitCodec {
    match codec {
        WireCodec::Rkyv => WitCodec::Rkyv,
        WireCodec::Cbor => WitCodec::Cbor,
        WireCodec::Json => WitCodec::Json,
        WireCodec::Postcard => WitCodec::Postcard,
    }
}

fn codecs_from_mask(mask: CodecMask) -> Vec<WitCodec> {
    let mut out = Vec::with_capacity(4);
    for (wire, wit) in [
        (WireCodec::Json, WitCodec::Json),
        (WireCodec::Cbor, WitCodec::Cbor),
        (WireCodec::Rkyv, WitCodec::Rkyv),
        (WireCodec::Postcard, WitCodec::Postcard),
    ] {
        if mask.contains(wire) {
            out.push(wit);
        }
    }
    out
}

fn parse_optional_fingerprint(
    raw: Option<u64>,
) -> Result<Option<ContractFingerprint>, WitPluginError> {
    match raw {
        None => Ok(None),
        Some(0) => Err(plugin_status_err(
            AbiStatusCode::InvalidArg,
            "contract-fingerprint must be non-zero when present",
        )),
        Some(nz) => Ok(NonZeroU64::new(nz).map(ContractFingerprint)),
    }
}

tokio::task_local! {
    static ACTIVE_WASM_SLOTS: InlineStack<usize, 8>;
}

fn is_reentrant_wasm_slot(slot_id: usize) -> bool {
    ACTIVE_WASM_SLOTS
        .try_with(|s| s.count_matching(|&id| id == slot_id) > 0)
        .unwrap_or(false)
}

async fn with_active_wasm_slot<F, R>(slot_id: usize, fut: F) -> R
where
    F: std::future::Future<Output = R>,
{
    let mut next = ACTIVE_WASM_SLOTS.try_with(Clone::clone).unwrap_or_default();
    next.push(slot_id);
    ACTIVE_WASM_SLOTS.scope(next, fut).await
}

struct Sha256StdHasher(sha2::Sha256);

impl std::hash::Hasher for Sha256StdHasher {
    fn finish(&self) -> u64 {
        unreachable!("Sha256StdHasher finalizes via inner Sha256, never Hasher::finish")
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

fn cwasm_cache_key(
    engine: &Engine,
    kind: WasmArtifactKind,
    wasm_digest: cordis_bundle::Sha256Digest,
) -> [u8; 32] {
    let mut hasher = Sha256StdHasher(sha2::Sha256::new());
    match kind {
        WasmArtifactKind::Component => hasher.0.update(b"cordis:cwasm:component:v1\0"),
        WasmArtifactKind::CoreModule => hasher.0.update(b"cordis:cwasm:module:v1\0"),
    }
    engine.precompile_compatibility_hash().hash(&mut hasher);
    hasher.0.update(b"\0");
    hasher.0.update(wasm_digest.as_raw());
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

enum CwasmReadOutcome {
    NotFound,
    Rejected,
    Verified(Vec<u8>),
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

fn read_verified_cwasm_cache_file(path: &Path) -> CwasmReadOutcome {
    let mut file = match safe_fs::open_regular_file(path, safe_fs::SymlinkPolicy::NoFollow) {
        Ok(f) => f,
        Err(safe_fs::SafeFsError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return CwasmReadOutcome::NotFound;
        }
        Err(_) => return CwasmReadOutcome::Rejected,
    };
    if safe_fs::verify_open_file_security(&file, path, OwnershipPolicy::private_owner_only())
        .is_err()
    {
        return CwasmReadOutcome::Rejected;
    }
    match safe_fs::read_open_file_bounded(&mut file, path, MAX_CWASM_CACHE_BYTES) {
        Ok(bytes) => CwasmReadOutcome::Verified(bytes),
        Err(_) => CwasmReadOutcome::Rejected,
    }
}

fn ensure_cwasm_cache_dir_impl(dir: &Path) -> Result<(), WasmLoadError> {
    if std::fs::symlink_metadata(dir).is_ok() {
        return validate_cwasm_cache_dir_impl(dir);
    }
    safe_fs::ensure_private_dir(dir).map_err(WasmLoadError::Io)?;
    validate_cwasm_cache_dir_impl(dir)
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
    compiles: AtomicU64,
}

#[derive(Clone)]
enum CompiledWasmArtifact {
    Component(Arc<Component>),
    CoreModule(Arc<Module>),
}

struct WeakMapCache<K, V> {
    entries: HashMap<K, Weak<V>>,
    next_sweep_len: usize,
}

impl<K: Eq + std::hash::Hash, V> WeakMapCache<K, V> {
    const INITIAL_SWEEP_LEN: usize = 8;

    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_sweep_len: Self::INITIAL_SWEEP_LEN,
        }
    }

    fn get(&self, key: &K) -> Option<Arc<V>> {
        self.entries.get(key).and_then(Weak::upgrade)
    }

    fn sweep(&mut self) {
        self.entries.retain(|_, w| w.strong_count() > 0);
        let floor = self.entries.len().max(Self::INITIAL_SWEEP_LEN);
        if self.entries.capacity() > floor.saturating_mul(4) {
            self.entries.shrink_to(floor.saturating_mul(2));
        }
        self.next_sweep_len = floor.saturating_mul(2);
    }

    fn insert(&mut self, key: K, weak: Weak<V>) {
        if self.entries.len() >= self.next_sweep_len {
            self.sweep();
        }
        self.entries.insert(key, weak);
    }

    fn live_count(&mut self) -> usize {
        self.sweep();
        self.entries.len()
    }
}

struct WeakSlotList<T> {
    entries: Vec<Weak<T>>,
    next_sweep_len: usize,
}

impl<T> WeakSlotList<T> {
    const INITIAL_SWEEP_LEN: usize = 8;

    fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_sweep_len: Self::INITIAL_SWEEP_LEN,
        }
    }

    fn push(&mut self, weak: Weak<T>) {
        if self.entries.len() >= self.next_sweep_len {
            self.entries.retain(|w| w.strong_count() > 0);
            self.next_sweep_len = self
                .entries
                .len()
                .max(Self::INITIAL_SWEEP_LEN)
                .saturating_mul(2);
        }
        self.entries.push(weak);
    }

    fn upgrade_all(&mut self) -> Vec<Arc<T>> {
        let mut out = Vec::with_capacity(self.entries.len());
        self.entries.retain(|w| match w.upgrade() {
            Some(arc) => {
                out.push(arc);
                true
            }
            None => false,
        });
        self.next_sweep_len = self
            .entries
            .len()
            .max(Self::INITIAL_SWEEP_LEN)
            .saturating_mul(2);
        out
    }
}

type CompileKey = (WasmArtifactKind, [u8; 32]);

#[derive(Clone)]
enum SharedCompileError {
    Io(std::io::ErrorKind, String),
    InvalidBinary(String),
    Engine(String),
}

impl SharedCompileError {
    fn from_load_error(err: &WasmLoadError) -> Self {
        match err {
            WasmLoadError::Io(io_err) => Self::Io(io_err.kind(), io_err.to_string()),
            WasmLoadError::InvalidBinary(msg) => Self::InvalidBinary(msg.clone()),
            other => Self::Engine(other.to_string()),
        }
    }

    fn into_load_error(self) -> WasmLoadError {
        match self {
            Self::Io(kind, msg) => WasmLoadError::Io(std::io::Error::new(kind, msg)),
            Self::InvalidBinary(msg) => WasmLoadError::InvalidBinary(msg),
            Self::Engine(msg) => WasmLoadError::Engine(msg),
        }
    }
}

struct InFlightCompileState {
    done: SyncMutex<Option<Result<CompiledWasmArtifact, SharedCompileError>>>,
    notify: Notify,
}

type InFlightCompileMap = Arc<SyncMutex<HashMap<CompileKey, Arc<InFlightCompileState>>>>;

struct InFlightCompileGuard {
    map: InFlightCompileMap,
    key: CompileKey,
    state: Arc<InFlightCompileState>,
    committed: bool,
}

impl InFlightCompileGuard {
    fn finish(mut self, outcome: Result<CompiledWasmArtifact, SharedCompileError>) {
        self.committed = true;
        self.map.lock().remove(&self.key);
        *self.state.done.lock() = Some(outcome);
        self.state.notify.notify_waiters();
    }
}

impl Drop for InFlightCompileGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.map.lock().remove(&self.key);
            self.state.notify.notify_waiters();
        }
    }
}
enum RegistrationKind {
    Service(u64),
    Event(u64),
    PortableObserver(u64),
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
    scope: cordis_core::event::Scope,
    generation_id: u64,
}

/// Host-side representation of the WIT `stream-tx` resource.
pub struct WasmStreamTx {
    handle: u64,
}

/// Host-side representation of the WIT `stream-rx` resource.
pub struct WasmStreamRx {
    handle: u64,
    exported: bool,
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
            self.plugin_derived_context_count
                .fetch_sub(1, Ordering::AcqRel);
            self.executor_derived_context_count
                .fetch_sub(1, Ordering::AcqRel);
            self.codec_cache.invalidate_realm(self.realm_key);
        }
    }
}

struct HostedServicePublication {
    realm_key: u64,
    service_name: String,
    contract_fingerprint: Option<ContractFingerprint>,
    codec_mask: u8,
    callback_id: Arc<AtomicU32>,
    rebound_in_epoch: u64,
    publication: MultiLaneServicePublication,
}

#[derive(Clone, PartialEq, Eq)]
enum EventListenerKey {
    Exact {
        realm_key: u64,
        event_name: String,
        role: u8,
        codec_mask: u8,
        flags: u8,
    },
    Prefix {
        realm_key: u64,
        prefix: String,
        codec_mask: u8,
        flags: u8,
    },
}

struct HostedEventListener {
    key: EventListenerKey,
    callback_id: Arc<AtomicU32>,
    rebound_in_epoch: u64,
    registration: ListenerRegistration,
}

struct HostedPortableObserver {
    realm_key: u64,
    callback_id: Arc<AtomicU32>,
    active: Arc<AtomicBool>,
    rebound_in_epoch: u64,
}

struct RehydrateLog {
    epoch: u64,
    new_publications: Vec<u64>,
    rebound_publications: Vec<(u64, u32, u64)>,
    new_listeners: Vec<u64>,
    rebound_listeners: Vec<(u64, u32, u64)>,
    new_observers: Vec<u64>,
    rebound_observers: Vec<(u64, u32, u64)>,
    new_streams: HashSet<u64>,
    new_exports: HashMap<u64, u64>,
}

impl RehydrateLog {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            new_publications: Vec::new(),
            rebound_publications: Vec::new(),
            new_listeners: Vec::new(),
            rebound_listeners: Vec::new(),
            new_observers: Vec::new(),
            rebound_observers: Vec::new(),
            new_streams: HashSet::new(),
            new_exports: HashMap::new(),
        }
    }
}

enum StoreLifecycleMode {
    Active,
    Rehydrating(Box<RehydrateLog>),
    Hibernating,
}

struct WasmHibernationBlueprint {
    engine: Arc<Engine>,
    component: Arc<Component>,
    component_linker: Arc<Linker<WasmStoreState>>,
    generation_id: u64,
    context: ForeignContext,
    config_codec: CodecId,
    config_bytes: Arc<[u8]>,
    live_slot: Weak<AsyncSlotMutex<WasmSlotState>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, HostedServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, HostedEventListener>>>,
    portable_observers: Arc<SyncMutex<HashMap<u64, HostedPortableObserver>>>,
    stream_registry: Arc<HostStreamRegistry>,
    open_streams: Arc<SyncMutex<HashSet<u64>>>,
    in_transit_exports: Arc<SyncMutex<HashMap<u64, u64>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    live_stores: Arc<AtomicUsize>,
    hibernated_slots: Arc<AtomicUsize>,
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

struct HibernatedSlot {
    blueprint: Option<Box<WasmHibernationBlueprint>>,
    counter: Arc<AtomicUsize>,
}

impl HibernatedSlot {
    fn enter(blueprint: Box<WasmHibernationBlueprint>, counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self {
            blueprint: Some(blueprint),
            counter,
        }
    }

    fn into_blueprint(mut self) -> Box<WasmHibernationBlueprint> {
        self.blueprint
            .take()
            .expect("HibernatedSlot carries a blueprint")
    }
}

impl Drop for HibernatedSlot {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct WasmLiveStore {
    store: Store<WasmStoreState>,
    bindings: wit_bindings::Plugin,
    hibernation_blueprint: Option<Box<WasmHibernationBlueprint>>,
    last_active: Instant,
}

enum WasmSlotState {
    Live(Box<WasmLiveStore>),
    Hibernated(HibernatedSlot),
    Closed,
}

type SharedLiveSlot = Arc<AsyncSlotMutex<WasmSlotState>>;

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

struct SlotCancelGuard<'a, T: ClosableSlot> {
    guard: AsyncSlotMutexGuard<'a, T>,
    completed: bool,
}

impl<'a, T: ClosableSlot> SlotCancelGuard<'a, T> {
    fn new(guard: AsyncSlotMutexGuard<'a, T>) -> Self {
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
    lifecycle_mode: StoreLifecycleMode,
    live_slot: Weak<AsyncSlotMutex<WasmSlotState>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, HostedServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, HostedEventListener>>>,
    portable_observers: Arc<SyncMutex<HashMap<u64, HostedPortableObserver>>>,
    stream_registry: Arc<HostStreamRegistry>,
    open_streams: Arc<SyncMutex<HashSet<u64>>>,
    in_transit_exports: Arc<SyncMutex<HashMap<u64, u64>>>,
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
        lifecycle_mode: params.lifecycle_mode,
        live_slot: params.live_slot,
        codec_cache: params.codec_cache,
        next_handle_id: params.next_handle_id,
        publications: params.publications,
        event_listeners: params.event_listeners,
        portable_observers: params.portable_observers,
        stream_registry: params.stream_registry,
        open_streams: params.open_streams,
        in_transit_exports: params.in_transit_exports,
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
            table.set_max_capacity(limits.max_resource_table_entries.max(1));
            table
        },
        cordis_handles: CordisResourceTables::new(limits.max_resource_table_entries),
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

async fn run_without_exec_permit_inner<F, T>(
    active_exec_permit: &mut Option<OwnedSemaphorePermit>,
    execution_semaphore: &Arc<Semaphore>,
    mirrored_epoch: &AtomicU64,
    hard_deadline_epoch: &mut u64,
    fut: F,
) -> wasmtime::Result<T>
where
    F: std::future::Future<Output = T>,
{
    let had_permit = active_exec_permit.take().is_some();
    let saved_deadline = *hard_deadline_epoch;
    let remaining_ticks = if saved_deadline == u64::MAX {
        None
    } else {
        let now = mirrored_epoch.load(Ordering::Acquire);
        Some(saved_deadline.saturating_sub(now))
    };
    *hard_deadline_epoch = u64::MAX;

    let output = fut.await;

    if had_permit {
        let permit = Arc::clone(execution_semaphore)
            .acquire_owned()
            .await
            .map_err(|_| {
                wasmtime::format_err!("wasm execution semaphore closed during hostcall")
            })?;
        *active_exec_permit = Some(permit);
    }
    if let Some(rem) = remaining_ticks {
        let now_after = mirrored_epoch.load(Ordering::Acquire);
        *hard_deadline_epoch = now_after.saturating_add(rem.max(1));
    }
    Ok(output)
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

    fn commit_live(mut self, mut store: Store<WasmStoreState>, bindings: wit_bindings::Plugin) {
        store.data_mut().lifecycle_mode = StoreLifecycleMode::Active;
        let bp = self
            .blueprint
            .take()
            .expect("blueprint present until committed");
        *self.slot_state = WasmSlotState::Live(Box::new(WasmLiveStore {
            store,
            bindings,
            hibernation_blueprint: Some(bp),
            last_active: Instant::now(),
        }));
    }
}

impl Drop for RehydrateRestoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(bp) = self.blueprint.take() {
            let counter = Arc::clone(&bp.hibernated_slots);
            *self.slot_state = WasmSlotState::Hibernated(HibernatedSlot::enter(bp, counter));
        }
    }
}

async fn ensure_live_component_store<'a>(
    slot_state: &'a mut WasmSlotState,
    slot_id: usize,
    exec_permit: &mut Option<OwnedSemaphorePermit>,
) -> Result<&'a mut WasmLiveStore, RehydrateError> {
    if matches!(slot_state, WasmSlotState::Hibernated(_)) {
        let WasmSlotState::Hibernated(hibernated) =
            std::mem::replace(slot_state, WasmSlotState::Closed)
        else {
            unreachable!();
        };
        let bp = hibernated.into_blueprint();
        let restore = RehydrateRestoreGuard {
            slot_state,
            blueprint: Some(bp),
        };
        let epoch = NEXT_REHYDRATE_EPOCH.fetch_add(1, Ordering::Relaxed);
        let bp = restore.bp();
        let mut store = build_component_store(ComponentStoreParams {
            engine: &bp.engine,
            generation_id: bp.generation_id,
            context: bp.context.clone(),
            lifecycle_mode: StoreLifecycleMode::Rehydrating(Box::new(RehydrateLog::new(epoch))),
            live_slot: Weak::clone(&bp.live_slot),
            codec_cache: Arc::clone(&bp.codec_cache),
            next_handle_id: Arc::clone(&bp.next_handle_id),
            publications: Arc::clone(&bp.publications),
            event_listeners: Arc::clone(&bp.event_listeners),
            portable_observers: Arc::clone(&bp.portable_observers),
            stream_registry: Arc::clone(&bp.stream_registry),
            open_streams: Arc::clone(&bp.open_streams),
            in_transit_exports: Arc::clone(&bp.in_transit_exports),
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
        })
        .map_err(|e| RehydrateError::Fatal(format!("rehydrate store build failed: {e}")))?;

        let instance = match with_host_caller_authority(
            None,
            with_active_wasm_slot(
                slot_id,
                restore
                    .bp()
                    .component_linker
                    .instantiate_async(&mut store, &restore.bp().component),
            ),
        )
        .await
        {
            Ok(inst) => inst,
            Err(e) => {
                restore.bp().metrics.record_trap();
                return Err(RehydrateError::Fatal(format!(
                    "rehydrate instantiate failed: {e}"
                )));
            }
        };
        let bindings = match wit_bindings::Plugin::new(&mut store, &instance) {
            Ok(b) => b,
            Err(e) => {
                restore.bp().metrics.record_trap();
                return Err(RehydrateError::Fatal(format!("rehydrate bind failed: {e}")));
            }
        };

        let root_ctx_res = store
            .data_mut()
            .push_context(WasmContextResource {
                realm_key: 0,
                context: restore.bp().context.clone(),
                is_root: true,
                plugin_derived_context_count: Arc::clone(
                    &restore.bp().plugin_derived_context_count,
                ),
                executor_derived_context_count: Arc::clone(
                    &restore.bp().executor_derived_context_count,
                ),
                codec_cache: Arc::clone(&restore.bp().codec_cache),
            })
            .map_err(|e| {
                RehydrateError::Fatal(format!(
                    "rehydrate failed to allocate root context resource: {e}"
                ))
            })?;

        store.data_mut().active_exec_permit = exec_permit.take();
        let config_codec = dual_codec_to_wit(restore.bp().config_codec);
        let config_bytes = Arc::clone(&restore.bp().config_bytes);
        let rehydrate_res = with_host_caller_authority(
            None,
            with_active_wasm_slot(
                slot_id,
                bindings.cordis_plugin_guest().call_rehydrate(
                    &mut store,
                    root_ctx_res,
                    config_codec,
                    &config_bytes,
                ),
            ),
        )
        .await;
        *exec_permit = store.data_mut().active_exec_permit.take();

        match rehydrate_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                return Err(RehydrateError::Plugin {
                    status: wit_status_to_abi(err.status),
                    code: err.code,
                    message: err.message,
                });
            }
            Err(trap) => {
                restore.bp().metrics.record_trap();
                return Err(RehydrateError::Fatal(format!("rehydrate trapped: {trap}")));
            }
        }
        if exec_permit.is_none() {
            let reacquired = Arc::clone(&restore.bp().execution_semaphore)
                .acquire_owned()
                .await
                .map_err(|_| {
                    RehydrateError::Fatal("wasm execution semaphore closed during rehydrate".into())
                })?;
            *exec_permit = Some(reacquired);
        }
        restore.commit_live(store, bindings);
    }

    match slot_state {
        WasmSlotState::Live(live) => {
            live.last_active = Instant::now();
            Ok(live.as_mut())
        }
        WasmSlotState::Hibernated(_) => unreachable!(),
        WasmSlotState::Closed => Err(RehydrateError::Closed),
    }
}

struct HandleTable<T> {
    next_rep: u32,
    entries: std::collections::BTreeMap<u32, T>,
    free_reps: Vec<u32>,
}

impl<T> HandleTable<T> {
    fn new() -> Self {
        Self {
            next_rep: 1,
            entries: std::collections::BTreeMap::new(),
            free_reps: Vec::new(),
        }
    }

    fn insert(&mut self, value: T) -> u32 {
        let rep = if let Some(recycled) = self.free_reps.pop() {
            recycled
        } else {
            let id = self.next_rep;
            self.next_rep = self
                .next_rep
                .checked_add(1)
                .expect("handle rep space exhausted");
            id
        };
        let prev = self.entries.insert(rep, value);
        debug_assert!(prev.is_none(), "allocated duplicate handle rep {rep}");
        rep
    }

    fn get(&self, rep: u32) -> Result<&T, &'static str> {
        self.entries
            .get(&rep)
            .ok_or("invalid or dropped host resource handle")
    }

    fn get_mut(&mut self, rep: u32) -> Result<&mut T, &'static str> {
        self.entries
            .get_mut(&rep)
            .ok_or("invalid or dropped host resource handle")
    }

    fn remove(&mut self, rep: u32) -> Option<T> {
        let removed = self.entries.remove(&rep)?;
        self.free_reps.push(rep);
        Some(removed)
    }
}

struct CordisResourceTables {
    max_entries: usize,
    live_custom_entries: usize,
    registrations: HandleTable<WasmRegistration>,
    service_realms: HandleTable<WasmServiceRealm>,
    scopes: HandleTable<WasmScope>,
    stream_txs: HandleTable<WasmStreamTx>,
    stream_rxs: HandleTable<WasmStreamRx>,
    contexts: HandleTable<WasmContextResource>,
}

impl CordisResourceTables {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            live_custom_entries: 0,
            registrations: HandleTable::new(),
            service_realms: HandleTable::new(),
            scopes: HandleTable::new(),
            stream_txs: HandleTable::new(),
            stream_rxs: HandleTable::new(),
            contexts: HandleTable::new(),
        }
    }
}

struct WasmStoreState {
    generation_id: u64,
    context: ForeignContext,
    lifecycle_mode: StoreLifecycleMode,
    live_slot: Weak<AsyncSlotMutex<WasmSlotState>>,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: Arc<AtomicU64>,
    publications: Arc<SyncMutex<HashMap<u64, HostedServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, HostedEventListener>>>,
    portable_observers: Arc<SyncMutex<HashMap<u64, HostedPortableObserver>>>,
    stream_registry: Arc<HostStreamRegistry>,
    open_streams: Arc<SyncMutex<HashSet<u64>>>,
    in_transit_exports: Arc<SyncMutex<HashMap<u64, u64>>>,
    stream_cancel: Arc<Notify>,
    stream_cancelled: Arc<AtomicBool>,
    live_stores: Arc<AtomicUsize>,
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    authority: Arc<PluginAuthority>,
    active_caller: Option<cordis_permissions::CallerContext>,
    store_limits: StoreLimits,
    wasi_ctx: WasiCtx,
    resource_table: ResourceTable,
    cordis_handles: CordisResourceTables,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    hard_deadline_epoch: u64,
    execution_semaphore: Arc<Semaphore>,
    active_exec_permit: Option<OwnedSemaphorePermit>,
}

impl WasmStoreState {
    fn sync_wasi_resource_capacity(&mut self) {
        let remaining = self
            .cordis_handles
            .max_entries
            .saturating_sub(self.cordis_handles.live_custom_entries);
        self.resource_table.set_max_capacity(remaining);
    }

    fn try_reserve_custom_slot(&mut self) -> Result<(), &'static str> {
        let wasi_live = self.resource_table.iter_mut().count();
        let total = wasi_live.saturating_add(self.cordis_handles.live_custom_entries);
        if total >= self.cordis_handles.max_entries {
            return Err("joint resource table entry quota exceeded");
        }
        self.cordis_handles.live_custom_entries += 1;
        self.sync_wasi_resource_capacity();
        Ok(())
    }

    fn release_custom_slot(&mut self) {
        self.cordis_handles.live_custom_entries =
            self.cordis_handles.live_custom_entries.saturating_sub(1);
        self.sync_wasi_resource_capacity();
    }

    fn push_registration(
        &mut self,
        value: WasmRegistration,
    ) -> Result<Resource<wit_host::Registration>, &'static str> {
        self.try_reserve_custom_slot()?;
        let rep = self.cordis_handles.registrations.insert(value);
        Ok(Resource::new_own(rep))
    }

    fn get_registration(
        &self,
        res: &Resource<wit_host::Registration>,
    ) -> Result<&WasmRegistration, &'static str> {
        self.cordis_handles.registrations.get(res.rep())
    }

    fn remove_registration(
        &mut self,
        res: Resource<wit_host::Registration>,
    ) -> Option<WasmRegistration> {
        if !res.owned() {
            return None;
        }
        let removed = self.cordis_handles.registrations.remove(res.rep())?;
        self.release_custom_slot();
        Some(removed)
    }

    fn push_service_realm(
        &mut self,
        value: WasmServiceRealm,
    ) -> Result<Resource<wit_host::ServiceRealm>, &'static str> {
        self.try_reserve_custom_slot()?;
        let rep = self.cordis_handles.service_realms.insert(value);
        Ok(Resource::new_own(rep))
    }

    fn get_service_realm(
        &self,
        res: &Resource<wit_host::ServiceRealm>,
    ) -> Result<&WasmServiceRealm, &'static str> {
        self.cordis_handles.service_realms.get(res.rep())
    }

    fn remove_service_realm(
        &mut self,
        res: Resource<wit_host::ServiceRealm>,
    ) -> Option<WasmServiceRealm> {
        if !res.owned() {
            return None;
        }
        let removed = self.cordis_handles.service_realms.remove(res.rep())?;
        self.release_custom_slot();
        Some(removed)
    }

    fn push_scope(&mut self, value: WasmScope) -> Result<Resource<wit_host::Scope>, &'static str> {
        self.try_reserve_custom_slot()?;
        let rep = self.cordis_handles.scopes.insert(value);
        Ok(Resource::new_own(rep))
    }

    fn get_scope(&self, res: &Resource<wit_host::Scope>) -> Result<&WasmScope, &'static str> {
        self.cordis_handles.scopes.get(res.rep())
    }

    fn remove_scope(&mut self, res: Resource<wit_host::Scope>) -> Option<WasmScope> {
        if !res.owned() {
            return None;
        }
        let removed = self.cordis_handles.scopes.remove(res.rep())?;
        self.release_custom_slot();
        Some(removed)
    }

    fn push_stream_tx(
        &mut self,
        value: WasmStreamTx,
    ) -> Result<Resource<wit_host::StreamTx>, &'static str> {
        self.try_reserve_custom_slot()?;
        let rep = self.cordis_handles.stream_txs.insert(value);
        Ok(Resource::new_own(rep))
    }

    fn get_stream_tx(
        &self,
        res: &Resource<wit_host::StreamTx>,
    ) -> Result<&WasmStreamTx, &'static str> {
        self.cordis_handles.stream_txs.get(res.rep())
    }

    fn remove_stream_tx(&mut self, res: Resource<wit_host::StreamTx>) -> Option<WasmStreamTx> {
        if !res.owned() {
            return None;
        }
        let removed = self.cordis_handles.stream_txs.remove(res.rep())?;
        self.release_custom_slot();
        Some(removed)
    }

    fn push_stream_rx(
        &mut self,
        value: WasmStreamRx,
    ) -> Result<Resource<wit_host::StreamRx>, &'static str> {
        self.try_reserve_custom_slot()?;
        let rep = self.cordis_handles.stream_rxs.insert(value);
        Ok(Resource::new_own(rep))
    }

    fn get_stream_rx(
        &self,
        res: &Resource<wit_host::StreamRx>,
    ) -> Result<&WasmStreamRx, &'static str> {
        self.cordis_handles.stream_rxs.get(res.rep())
    }

    fn get_stream_rx_mut(
        &mut self,
        res: &Resource<wit_host::StreamRx>,
    ) -> Result<&mut WasmStreamRx, &'static str> {
        self.cordis_handles.stream_rxs.get_mut(res.rep())
    }

    fn remove_stream_rx(&mut self, res: Resource<wit_host::StreamRx>) -> Option<WasmStreamRx> {
        if !res.owned() {
            return None;
        }
        let removed = self.cordis_handles.stream_rxs.remove(res.rep())?;
        self.release_custom_slot();
        Some(removed)
    }

    fn push_context(
        &mut self,
        value: WasmContextResource,
    ) -> Result<Resource<wit_host::Context>, &'static str> {
        self.try_reserve_custom_slot()?;
        let rep = self.cordis_handles.contexts.insert(value);
        Ok(Resource::new_own(rep))
    }

    fn get_context(
        &self,
        res: &Resource<wit_host::Context>,
    ) -> Result<&WasmContextResource, &'static str> {
        self.cordis_handles.contexts.get(res.rep())
    }

    fn remove_context(&mut self, res: Resource<wit_host::Context>) -> Option<WasmContextResource> {
        if !res.owned() {
            return None;
        }
        let removed = self.cordis_handles.contexts.remove(res.rep())?;
        self.release_custom_slot();
        Some(removed)
    }

    async fn run_without_exec_permit<F, T>(&mut self, fut: F) -> wasmtime::Result<T>
    where
        F: std::future::Future<Output = T>,
    {
        run_without_exec_permit_inner(
            &mut self.active_exec_permit,
            &self.execution_semaphore,
            &self.mirrored_epoch,
            &mut self.hard_deadline_epoch,
            fut,
        )
        .await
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
    live_slot: Weak<AsyncSlotMutex<WasmSlotState>>,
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
        callback_slot: &AtomicU32,
        request: CodecRequest,
        caller: Option<cordis_permissions::CallerContext>,
    ) -> Result<CodecResponse, PortableServiceFailure> {
        let _call_guard = CallLatencyGuard::new(Arc::clone(&self.metrics));
        let Some(slot) = self.live_slot.upgrade() else {
            self.metrics.record_error();
            return Err(core_psf(
                AbiStatusCode::Draining,
                "wasm fiber generation has been disposed",
            ));
        };
        let slot_id = Arc::as_ptr(&slot) as usize;
        if is_reentrant_wasm_slot(slot_id) {
            self.metrics.record_error();
            return Err(core_psf(
                AbiStatusCode::Unavailable,
                "reentrant call into wasm component store is not supported",
            ));
        }
        let raw_slot_guard = slot.lock().await;
        let Ok(exec_permit) = Arc::clone(&self.execution_semaphore).acquire_owned().await else {
            self.metrics.record_error();
            return Err(core_psf(
                AbiStatusCode::Unavailable,
                "wasm execution semaphore closed",
            ));
        };
        let mut exec_permit = Some(exec_permit);
        let mut slot_guard = SlotCancelGuard::new(raw_slot_guard);
        let live =
            match ensure_live_component_store(&mut slot_guard.guard, slot_id, &mut exec_permit)
                .await
            {
                Ok(live) => live,
                Err(RehydrateError::Plugin {
                    status,
                    code,
                    message,
                }) => {
                    slot_guard.disarm();
                    self.metrics.record_error();
                    let effective_status = if status == AbiStatusCode::Ok {
                        AbiStatusCode::Internal
                    } else {
                        status
                    };
                    return Err(PortableServiceFailure {
                        code: if code.is_empty() {
                            effective_status.default_code().to_owned()
                        } else {
                            code
                        },
                        message,
                        receipt: None,
                        status: abi_status_to_portable_failure(effective_status),
                    });
                }
                Err(RehydrateError::Fatal(msg)) => {
                    slot_guard.disarm();
                    self.metrics.record_error();
                    return Err(core_psf(AbiStatusCode::Internal, msg));
                }
                Err(RehydrateError::Closed) => {
                    slot_guard.disarm();
                    self.metrics.record_error();
                    return Err(core_psf(
                        AbiStatusCode::Draining,
                        "wasm store is no longer live",
                    ));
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
            return Err(core_psf(AbiStatusCode::QuotaExceeded, err.to_string()));
        }
        let callback_id = callback_slot.load(Ordering::Acquire);
        let envelope = WitServiceEnvelope {
            codec: dual_codec_to_wit(request.codec),
            method: request.method,
            payload: request.payload,
        };
        let prev_caller = std::mem::replace(&mut live.store.data_mut().active_caller, caller);
        live.store.data_mut().active_exec_permit = exec_permit.take();
        let invoke_result = cordis_permissions::with_optional_caller_context(
            None,
            with_host_caller_authority(
                None,
                with_active_wasm_slot(
                    slot_id,
                    live.bindings.cordis_plugin_guest().call_invoke_service(
                        &mut live.store,
                        callback_id,
                        &envelope,
                    ),
                ),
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
                    return Err(core_psf(
                        AbiStatusCode::QuotaExceeded,
                        format!(
                            "service reply payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                            reply.payload.len()
                        ),
                    ));
                }
                Ok(CodecResponse {
                    codec: wit_codec_to_dual(reply.codec),
                    payload: reply.payload,
                })
            }
            Ok(Err(err)) => {
                slot_guard.disarm();
                self.metrics.record_error();
                let mapped_status = wit_status_to_abi(err.status);
                let effective_status = if mapped_status == AbiStatusCode::Ok {
                    AbiStatusCode::Internal
                } else {
                    mapped_status
                };
                Err(PortableServiceFailure {
                    code: if err.code.is_empty() {
                        effective_status.default_code().to_owned()
                    } else {
                        err.code
                    },
                    message: err.message,
                    receipt: None,
                    status: abi_status_to_portable_failure(effective_status),
                })
            }
            Err(trap) => {
                self.metrics.record_trap();
                self.metrics.record_error();
                *slot_guard.guard = WasmSlotState::Closed;
                slot_guard.disarm();
                Err(core_psf(
                    AbiStatusCode::Internal,
                    format!("wasm-trap: {trap:#}"),
                ))
            }
        }
    }

    async fn invoke_event(
        &self,
        callback_slot: &AtomicU32,
        role_label: &'static str,
        env: &WitEventEnvelope,
    ) -> Result<Option<Option<WitEventEnvelope>>, WasmEventError> {
        let Some(slot) = self.live_slot.upgrade() else {
            return Ok(None);
        };
        let slot_id = Arc::as_ptr(&slot) as usize;
        if is_reentrant_wasm_slot(slot_id) {
            return Err(WasmEventError(format!(
                "{}: reentrant event {role_label} call into wasm store",
                AbiStatusCode::Unavailable.default_code()
            )));
        }
        let raw_slot_guard = slot.lock().await;
        let Ok(exec_permit) = Arc::clone(&self.execution_semaphore).acquire_owned().await else {
            self.metrics.record_error();
            return Err(WasmEventError(format!(
                "{}: wasm execution semaphore closed",
                AbiStatusCode::Unavailable.default_code()
            )));
        };
        let mut exec_permit = Some(exec_permit);
        let mut slot_guard = SlotCancelGuard::new(raw_slot_guard);
        let live =
            match ensure_live_component_store(&mut slot_guard.guard, slot_id, &mut exec_permit)
                .await
            {
                Ok(live) => live,
                Err(RehydrateError::Plugin { code, message, .. }) => {
                    slot_guard.disarm();
                    return Err(WasmEventError(format!("{code}: {message}")));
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
        let callback_id = callback_slot.load(Ordering::Acquire);
        live.store.data_mut().active_exec_permit = exec_permit.take();
        let prev_ev_caller = live.store.data_mut().active_caller.take();
        let event_result = cordis_permissions::with_optional_caller_context(
            None,
            with_host_caller_authority(
                None,
                with_active_wasm_slot(
                    slot_id,
                    live.bindings.cordis_plugin_guest().call_invoke_event(
                        &mut live.store,
                        callback_id,
                        env,
                    ),
                ),
            ),
        )
        .await;
        live.store.data_mut().active_caller = prev_ev_caller;
        live.store.data_mut().active_exec_permit = None;
        match event_result {
            Ok(Ok(reply)) => {
                slot_guard.disarm();
                Ok(Some(reply))
            }
            Ok(Err(err)) => {
                slot_guard.disarm();
                Err(WasmEventError(format!("{}: {}", err.code, err.message)))
            }
            Err(trap) => {
                self.metrics.record_trap();
                *slot_guard.guard = WasmSlotState::Closed;
                slot_guard.disarm();
                Err(WasmEventError(trap.to_string()))
            }
        }
    }

    async fn invoke_portable_service_change(
        &self,
        callback_slot: &AtomicU32,
        service_name: &str,
        entry: Option<&WitPortableServiceEntry>,
    ) {
        let Some(slot) = self.live_slot.upgrade() else {
            return;
        };
        let slot_id = Arc::as_ptr(&slot) as usize;
        if is_reentrant_wasm_slot(slot_id) {
            return;
        }
        let raw_slot_guard = slot.lock().await;
        let Ok(exec_permit) = Arc::clone(&self.execution_semaphore).acquire_owned().await else {
            self.metrics.record_error();
            return;
        };
        let mut exec_permit = Some(exec_permit);
        let mut slot_guard = SlotCancelGuard::new(raw_slot_guard);
        let Ok(live) =
            ensure_live_component_store(&mut slot_guard.guard, slot_id, &mut exec_permit).await
        else {
            slot_guard.disarm();
            return;
        };
        if refill_store_quotas(
            &mut live.store,
            &self.limits,
            &self.mirrored_epoch,
            self.soft_yield_ticks,
        )
        .is_err()
        {
            slot_guard.disarm();
            self.metrics.record_error();
            return;
        }
        let callback_id = callback_slot.load(Ordering::Acquire);
        live.store.data_mut().active_exec_permit = exec_permit.take();
        let res = with_host_caller_authority(
            None,
            with_active_wasm_slot(
                slot_id,
                live.bindings
                    .cordis_plugin_guest()
                    .call_on_portable_service_change(
                        &mut live.store,
                        callback_id,
                        service_name,
                        entry,
                    ),
            ),
        )
        .await;
        live.store.data_mut().active_exec_permit = None;
        match res {
            Ok(Ok(())) => {
                slot_guard.disarm();
            }
            Ok(Err(_)) => {
                slot_guard.disarm();
                self.metrics.record_error();
            }
            Err(_) => {
                self.metrics.record_trap();
                self.metrics.record_error();
                *slot_guard.guard = WasmSlotState::Closed;
                slot_guard.disarm();
            }
        }
    }
}

fn prepare_event_envelope(
    event_name: String,
    payload: &OpaqueWirePayload,
    preferred_codecs: &[CodecId],
) -> Result<WitEventEnvelope, WasmEventError> {
    let raw_bytes = payload.bytes.as_slice();
    if raw_bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(WasmEventError(format!(
            "{}: inbound event payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
            AbiStatusCode::QuotaExceeded.default_code(),
            raw_bytes.len()
        )));
    }
    let incoming_codec =
        try_dual_codec(payload.codec).map_err(|e| WasmEventError(e.to_string()))?;
    if !preferred_codecs.is_empty() && !preferred_codecs.contains(&incoming_codec) {
        return Err(WasmEventError(format!(
            "{}: event listener does not support incoming codec `{}`",
            AbiStatusCode::CodecUnsupported.default_code(),
            incoming_codec.as_str()
        )));
    }
    Ok(WitEventEnvelope {
        codec: dual_codec_to_wit(incoming_codec),
        event_name,
        payload: raw_bytes.to_vec(),
        origin_tag: payload.origin_tag,
    })
}

fn wire_reply_to_wit_envelope(
    event_name: String,
    reply: OpaqueWirePayload,
) -> Result<WitEventEnvelope, WitPluginError> {
    let raw_bytes = reply.bytes.as_slice();
    if raw_bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(plugin_status_err(
            AbiStatusCode::QuotaExceeded,
            format!(
                "event reply payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                raw_bytes.len()
            ),
        ));
    }
    let reply_codec = try_dual_codec(reply.codec).map_err(abi_error_to_wit)?;
    Ok(WitEventEnvelope {
        codec: dual_codec_to_wit(reply_codec),
        event_name,
        payload: raw_bytes.to_vec(),
        origin_tag: reply.origin_tag,
    })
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

fn collect_wit_portable_services(
    fctx: &ForeignContext,
    authority: &PluginAuthority,
) -> Result<Vec<WitPortableServiceEntry>, WitPluginError> {
    let gen_ctx = fctx
        .capability()
        .enter()
        .map_err(|_| plugin_status_err(AbiStatusCode::Draining, "plugin generation is closed"))?;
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
        if !check_scoped_authority_capability(authority, "service:call", name) {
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
            .map(NonZeroU64::get);
        entries.push(WitPortableServiceEntry {
            name: name.to_owned(),
            codecs: codecs_from_mask(codec_mask),
            contract_fingerprint: fp,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}
struct WireEventDispatchInput<'a> {
    event_name: &'a str,
    target_scope: Option<Resource<wit_host::Scope>>,
    codec: WitCodec,
    payload: Vec<u8>,
    origin_tag: Option<u64>,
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
            Err(plugin_status_err(
                AbiStatusCode::PermissionDenied,
                format!("capability `{name}` for scope `{scope}` was not granted"),
            ))
        }
    }

    fn require_domain_capability(&self, domain_prefix: &str) -> Result<(), WitPluginError> {
        if check_domain_authority_capability(&self.authority, domain_prefix) {
            Ok(())
        } else {
            self.metrics.record_permission_denial();
            Err(plugin_status_err(
                AbiStatusCode::PermissionDenied,
                format!("capability `{domain_prefix}` was not granted"),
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
    ) -> Result<Resource<wit_host::Context>, WitPluginError> {
        if cordis_core::__internal::fetch_increment_below_usize(
            &self.plugin_derived_context_count,
            MAX_HOST_HANDLES_PER_PLUGIN,
        )
        .is_none()
        {
            return Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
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
        self.push_context(res).map_err(|e| {
            plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!("failed to allocate context resource: {e}"),
            )
        })
    }

    fn resolve_target_routing(
        &self,
        target_scope: Option<Resource<wit_host::Scope>>,
    ) -> Result<Routing, WitPluginError> {
        match target_scope {
            None => Ok(Routing::Unscoped),
            Some(scope_res) => {
                let entry = self
                    .get_scope(&scope_res)
                    .map_err(|err| plugin_status_err(AbiStatusCode::InvalidArg, err.to_string()))?;
                if entry.generation_id != self.generation_id {
                    return Err(plugin_status_err(
                        AbiStatusCode::InvalidArg,
                        "scope handle belongs to a foreign generation",
                    ));
                }
                Ok(Routing::Scoped(entry.scope.clone()))
            }
        }
    }

    fn prepare_wire_event_dispatch(
        &self,
        cap_name: &str,
        target_ctx: ForeignContext,
        input: WireEventDispatchInput<'_>,
    ) -> Result<(ForeignContext, Routing, OpaqueWirePayload), WitPluginError> {
        validate_identifier_256(input.event_name)
            .map_err(|e| plugin_status_err(AbiStatusCode::InvalidArg, e))?;
        self.require_capability(cap_name, input.event_name)?;
        if input.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
            return Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!(
                    "event payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                    input.payload.len()
                ),
            ));
        }
        if target_ctx.validate().is_err() {
            return Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            ));
        }
        let routing = self.resolve_target_routing(input.target_scope)?;
        let dual_codec = wit_codec_to_dual(input.codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec_to_wire_id(dual_codec),
            bytes: WireBytes::Owned(Arc::new(input.payload)),
            origin_tag: input.origin_tag,
        };
        Ok((target_ctx, routing, wire_payload))
    }

    fn unregister_kind(&mut self, kind: &RegistrationKind) -> Result<(), WitPluginError> {
        match *kind {
            RegistrationKind::Service(pub_id) => {
                let removed = self.publications.lock().remove(&pub_id);
                if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                    log.new_publications.retain(|&id| id != pub_id);
                }
                if let Some(entry) = removed {
                    entry
                        .publication
                        .remove()
                        .map_err(|err| abi_error_to_wit(map_multi_lane_control_error(&err)))?;
                }
            }
            RegistrationKind::Event(listener_id) => {
                let removed = self.event_listeners.lock().remove(&listener_id);
                if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                    log.new_listeners.retain(|&id| id != listener_id);
                }
                if let Some(entry) = removed {
                    entry.registration.remove();
                }
            }
            RegistrationKind::PortableObserver(obs_id) => {
                let removed = self.portable_observers.lock().remove(&obs_id);
                if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                    log.new_observers.retain(|&id| id != obs_id);
                }
                if let Some(entry) = removed {
                    entry.active.store(false, Ordering::Release);
                }
            }
        }
        Ok(())
    }

    fn close_stream_handle(&mut self, handle: u64) -> Result<(), WitPluginError> {
        self.open_streams.lock().remove(&handle);
        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            log.new_streams.remove(&handle);
        }
        self.stream_registry
            .close(handle)
            .map_err(|err| abi_error_to_wit(map_stream_error(&err)))
    }
}

impl Drop for WasmStoreState {
    fn drop(&mut self) {
        match std::mem::replace(&mut self.lifecycle_mode, StoreLifecycleMode::Hibernating) {
            StoreLifecycleMode::Hibernating => {}
            StoreLifecycleMode::Active => {
                let streams: Vec<u64> = self.open_streams.lock().drain().collect();
                for handle in streams {
                    let _ = self.stream_registry.close(handle);
                }
                let exports: Vec<(u64, u64)> = self.in_transit_exports.lock().drain().collect();
                for (rx_handle, token) in exports {
                    let _ = self.stream_registry.close_if_unclaimed(rx_handle, token);
                }
            }
            StoreLifecycleMode::Rehydrating(log) => {
                let removed_pubs: Vec<HostedServicePublication> = {
                    let mut pubs = self.publications.lock();
                    for (id, old_cb, prev_epoch) in log.rebound_publications {
                        if let Some(entry) = pubs.get_mut(&id) {
                            entry.callback_id.store(old_cb, Ordering::Release);
                            entry.rebound_in_epoch = prev_epoch;
                        }
                    }
                    log.new_publications
                        .into_iter()
                        .filter_map(|id| pubs.remove(&id))
                        .collect()
                };
                for entry in removed_pubs {
                    let _ = entry.publication.remove();
                }

                let removed_listeners: Vec<HostedEventListener> = {
                    let mut listeners = self.event_listeners.lock();
                    for (id, old_cb, prev_epoch) in log.rebound_listeners {
                        if let Some(entry) = listeners.get_mut(&id) {
                            entry.callback_id.store(old_cb, Ordering::Release);
                            entry.rebound_in_epoch = prev_epoch;
                        }
                    }
                    log.new_listeners
                        .into_iter()
                        .filter_map(|id| listeners.remove(&id))
                        .collect()
                };
                for entry in removed_listeners {
                    entry.registration.remove();
                }

                let removed_observers: Vec<HostedPortableObserver> = {
                    let mut observers = self.portable_observers.lock();
                    for (id, old_cb, prev_epoch) in log.rebound_observers {
                        if let Some(entry) = observers.get_mut(&id) {
                            entry.callback_id.store(old_cb, Ordering::Release);
                            entry.rebound_in_epoch = prev_epoch;
                        }
                    }
                    log.new_observers
                        .into_iter()
                        .filter_map(|id| observers.remove(&id))
                        .collect()
                };
                for entry in removed_observers {
                    entry.active.store(false, Ordering::Release);
                }

                if !log.new_streams.is_empty() {
                    {
                        let mut open = self.open_streams.lock();
                        for &h in &log.new_streams {
                            open.remove(&h);
                        }
                    }
                    for h in log.new_streams {
                        let _ = self.stream_registry.close(h);
                    }
                }
                if !log.new_exports.is_empty() {
                    {
                        let mut in_transit = self.in_transit_exports.lock();
                        for &rx in log.new_exports.keys() {
                            in_transit.remove(&rx);
                        }
                    }
                    for (rx, token) in log.new_exports {
                        let _ = self.stream_registry.close_if_unclaimed(rx, token);
                    }
                }
            }
        }
        self.live_stores.fetch_sub(1, Ordering::AcqRel);
    }
}

impl wit_host::Host for WasmStoreState {
    async fn new_service_realm(
        &mut self,
    ) -> wasmtime::Result<Result<Resource<wit_host::ServiceRealm>, WitPluginError>> {
        match self.context.new_service_realm() {
            Ok(realm) => match self.push_service_realm(WasmServiceRealm { realm }) {
                Ok(res) => Ok(Ok(res)),
                Err(err) => Ok(Err(plugin_status_err(
                    AbiStatusCode::QuotaExceeded,
                    format!("failed to allocate service-realm resource: {err}"),
                ))),
            },
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_foreign_handle_error(&err),
            ))),
        }
    }
}

impl wit_host::HostRegistration for WasmStoreState {
    async fn unregister(
        &mut self,
        self_: Resource<wit_host::Registration>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let kind = match self.get_registration(&self_) {
            Ok(reg) => match reg.kind {
                RegistrationKind::Service(id) => RegistrationKind::Service(id),
                RegistrationKind::Event(id) => RegistrationKind::Event(id),
                RegistrationKind::PortableObserver(id) => RegistrationKind::PortableObserver(id),
            },
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        Ok(self.unregister_kind(&kind))
    }

    async fn drop(&mut self, rep: Resource<wit_host::Registration>) -> wasmtime::Result<()> {
        if let Some(reg) = self.remove_registration(rep) {
            let _ = self.unregister_kind(&reg.kind);
        }
        Ok(())
    }
}

impl wit_host::HostServiceRealm for WasmStoreState {
    async fn drop(&mut self, rep: Resource<wit_host::ServiceRealm>) -> wasmtime::Result<()> {
        let _ = self.remove_service_realm(rep);
        Ok(())
    }
}

impl wit_host::HostScope for WasmStoreState {
    async fn drop(&mut self, rep: Resource<wit_host::Scope>) -> wasmtime::Result<()> {
        let _ = self.remove_scope(rep);
        Ok(())
    }
}

impl wit_host::HostStreamTx for WasmStoreState {
    async fn send(
        &mut self,
        self_: Resource<wit_host::StreamTx>,
        codec: WitCodec,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let tx_handle = match self.get_stream_tx(&self_) {
            Ok(tx) => tx.handle,
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let reg = Arc::clone(&self.stream_registry);
        let max_frame_bytes = match reg.tx_max_frame_bytes(tx_handle) {
            Ok(limit) => limit,
            Err(err) => {
                return Ok(Err(abi_error_to_wit(map_stream_error(&err))));
            }
        };
        if payload.len() > max_frame_bytes {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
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
                return Err(plugin_status_err(
                    AbiStatusCode::Cancelled,
                    "wasm instance is closing",
                ));
            }
            tokio::select! {
                biased;
                _ = cancel => Err(plugin_status_err(
                    AbiStatusCode::Cancelled,
                    "wasm instance is closing",
                )),
                res = reg.send(tx_handle, wire_codec, owned) => {
                    res.map_err(|err| abi_error_to_wit(map_stream_error(&err)))
                }
            }
        })
        .await
    }

    async fn close(
        &mut self,
        self_: Resource<wit_host::StreamTx>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let tx_handle = match self.get_stream_tx(&self_) {
            Ok(tx) => tx.handle,
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        Ok(self.close_stream_handle(tx_handle))
    }

    async fn drop(&mut self, rep: Resource<wit_host::StreamTx>) -> wasmtime::Result<()> {
        if let Some(tx) = self.remove_stream_tx(rep) {
            let _ = self.close_stream_handle(tx.handle);
        }
        Ok(())
    }
}

impl wit_host::HostStreamRx for WasmStoreState {
    async fn recv(
        &mut self,
        self_: Resource<wit_host::StreamRx>,
    ) -> wasmtime::Result<Result<Option<WitStreamFrame>, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let rx_handle = match self.get_stream_rx(&self_) {
            Ok(rx) if rx.exported => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    "stream receiver already exported",
                )));
            }
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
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
                return Err(plugin_status_err(
                    AbiStatusCode::Cancelled,
                    "wasm instance is closing",
                ));
            }
            tokio::select! {
                biased;
                _ = cancel => Err(plugin_status_err(
                    AbiStatusCode::Cancelled,
                    "wasm instance is closing",
                )),
                res = reg.recv(rx_handle) => match res {
                    Ok(Some((wire_codec, owned))) => Ok(Some(WitStreamFrame {
                        codec: wire_codec_to_wit(wire_codec),
                        payload: owned.as_slice().to_vec(),
                    })),
                    Ok(None) => Ok(None),
                    Err(err) => Err(abi_error_to_wit(map_stream_error(&err))),
                },
            }
        })
        .await
    }

    async fn grant(
        &mut self,
        self_: Resource<wit_host::StreamRx>,
        credit: u32,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let rx_handle = match self.get_stream_rx(&self_) {
            Ok(rx) if rx.exported => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    "stream receiver already exported",
                )));
            }
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        match self.stream_registry.grant(rx_handle, credit) {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(abi_error_to_wit(map_stream_error(&err)))),
        }
    }

    async fn close(
        &mut self,
        self_: Resource<wit_host::StreamRx>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let rx_handle = match self.get_stream_rx(&self_) {
            Ok(rx) if rx.exported => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    "stream receiver already exported",
                )));
            }
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        Ok(self.close_stream_handle(rx_handle))
    }

    async fn export(
        &mut self,
        self_: Resource<wit_host::StreamRx>,
    ) -> wasmtime::Result<Result<(u64, u64), WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let rx_handle = match self.get_stream_rx(&self_) {
            Ok(rx) if rx.exported => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    "stream receiver already exported",
                )));
            }
            Ok(rx) => rx.handle,
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let owner_fiber = match self.context.fiber_projection() {
            Ok(proj) => proj.fiber_id().clone(),
            Err(err) => return Ok(Err(abi_error_to_wit(map_foreign_handle_error(&err)))),
        };
        let token = match self
            .stream_registry
            .prepare_export_rx(&owner_fiber, rx_handle)
        {
            Ok(tok) => tok,
            Err(err) => return Ok(Err(abi_error_to_wit(map_stream_error(&err)))),
        };
        self.open_streams.lock().remove(&rx_handle);
        self.in_transit_exports.lock().insert(rx_handle, token);
        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            log.new_streams.remove(&rx_handle);
            log.new_exports.insert(rx_handle, token);
        }
        if let Ok(rx) = self.get_stream_rx_mut(&self_) {
            rx.exported = true;
        }
        Ok(Ok((rx_handle, token)))
    }

    async fn drop(&mut self, rep: Resource<wit_host::StreamRx>) -> wasmtime::Result<()> {
        if let Some(rx) = self.remove_stream_rx(rep)
            && !rx.exported
        {
            let _ = self.close_stream_handle(rx.handle);
        }
        Ok(())
    }
}

impl wit_host::HostContext for WasmStoreState {
    async fn generation(&mut self, _self_: Resource<wit_host::Context>) -> wasmtime::Result<u64> {
        Ok(self.generation_id)
    }

    async fn provide_service(
        &mut self,
        self_: Resource<wit_host::Context>,
        service_name: String,
        contract_fingerprint: Option<u64>,
        codecs: Vec<WitCodec>,
        callback_id: u32,
    ) -> wasmtime::Result<Result<Resource<wit_host::Registration>, WitPluginError>> {
        if let Err(reason) = validate_identifier_256(&service_name) {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        let fingerprint = match parse_optional_fingerprint(contract_fingerprint) {
            Ok(fp) => fp,
            Err(err) => return Ok(Err(err)),
        };
        let (realm_key, target_ctx) = match self.get_context(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        if let Err(err) = self.require_capability("service:provide", &service_name) {
            return Ok(Err(err));
        }
        let codec_ids: Vec<CodecId> = codecs.into_iter().map(wit_codec_to_dual).collect();
        if codec_ids.is_empty() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::InvalidArg,
                "provide-service requires at least one codec",
            )));
        }
        let codec_set = CodecSet::new(codec_ids);
        let codec_mask = codec_set.to_mask();

        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            let rebound_id = {
                let mut pubs = self.publications.lock();
                pubs.iter_mut()
                    .find(|(_, entry)| {
                        entry.rebound_in_epoch != log.epoch
                            && entry.realm_key == realm_key
                            && entry.service_name == service_name
                            && entry.contract_fingerprint == fingerprint
                            && entry.codec_mask == codec_mask
                    })
                    .map(|(&id, entry)| {
                        let prev_cb = entry.callback_id.swap(callback_id, Ordering::AcqRel);
                        let prev_epoch = std::mem::replace(&mut entry.rebound_in_epoch, log.epoch);
                        (id, prev_cb, prev_epoch)
                    })
            };
            if let Some((pub_id, prev_cb, prev_epoch)) = rebound_id {
                log.rebound_publications.push((pub_id, prev_cb, prev_epoch));
                return match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::Service(pub_id),
                }) {
                    Ok(res) => Ok(Ok(res)),
                    Err(err) => Ok(Err(plugin_status_err(
                        AbiStatusCode::QuotaExceeded,
                        err.to_string(),
                    ))),
                };
            }
        }

        let contract = match portable_contract_for_id(&service_name) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        if self.publications.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!("service publication table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            )));
        }
        let invoker = WasmComponentInvoker::from_state(self);
        let callback_slot = Arc::new(AtomicU32::new(callback_id));
        let callback_for_closure = Arc::clone(&callback_slot);
        let publication = provide_codec_service(
            &target_ctx,
            ServiceName::new(service_name.clone()),
            contract,
            codec_set,
            fingerprint,
            move |request: CodecRequest| {
                let invoker = invoker.clone();
                let cb = Arc::clone(&callback_for_closure);
                let caller = current_host_caller_authority()
                    .map(|auth| cordis_permissions::CallerContext {
                        plugin_id: auth.plugin_id().to_owned(),
                        checker: auth,
                    })
                    .or_else(cordis_permissions::current_caller_context);
                Box::pin(async move { invoker.invoke_service(&cb, request, caller).await })
            },
        );
        match publication {
            Ok(pub_guard) => {
                let pub_id = self.next_id();
                self.publications.lock().insert(
                    pub_id,
                    HostedServicePublication {
                        realm_key,
                        service_name,
                        contract_fingerprint: fingerprint,
                        codec_mask,
                        callback_id: callback_slot,
                        rebound_in_epoch: match self.lifecycle_mode {
                            StoreLifecycleMode::Rehydrating(ref log) => log.epoch,
                            _ => 0,
                        },
                        publication: pub_guard,
                    },
                );
                match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::Service(pub_id),
                }) {
                    Ok(res) => {
                        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                            log.new_publications.push(pub_id);
                        }
                        Ok(Ok(res))
                    }
                    Err(err) => {
                        let removed = self.publications.lock().remove(&pub_id);
                        if let Some(entry) = removed {
                            let _ = entry.publication.remove();
                        }
                        Ok(Err(plugin_status_err(
                            AbiStatusCode::QuotaExceeded,
                            err.to_string(),
                        )))
                    }
                }
            }
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_portable_service_error(&err),
            ))),
        }
    }

    async fn service_codec_mask(
        &mut self,
        self_: Resource<wit_host::Context>,
        service_name: String,
    ) -> wasmtime::Result<Result<u8, WitPluginError>> {
        if let Err(reason) = validate_identifier_256(&service_name) {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
        let target_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let contract = match portable_contract_for_id(&service_name) {
            Ok(c) => c,
            Err(err) => return Ok(Err(err)),
        };
        match target_ctx.try_portable(&ServiceName::new(service_name), &contract) {
            Ok(svc_ref) => Ok(Ok(svc_ref.codec_mask().bits() & CodecMask::ALL.bits())),
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_portable_service_error(&err),
            ))),
        }
    }

    async fn list_portable_services(
        &mut self,
        self_: Resource<wit_host::Context>,
    ) -> wasmtime::Result<Result<Vec<WitPortableServiceEntry>, WitPluginError>> {
        let target_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        Ok(collect_wit_portable_services(&target_ctx, &self.authority))
    }

    async fn observe_portable_services(
        &mut self,
        self_: Resource<wit_host::Context>,
        callback_id: u32,
    ) -> wasmtime::Result<Result<Resource<wit_host::Registration>, WitPluginError>> {
        let (realm_key, target_ctx) = match self.get_context(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };

        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            let rebound_id = {
                let mut obs_map = self.portable_observers.lock();
                obs_map
                    .iter_mut()
                    .find(|(_, entry)| {
                        entry.rebound_in_epoch != log.epoch && entry.realm_key == realm_key
                    })
                    .map(|(&id, entry)| {
                        let prev_cb = entry.callback_id.swap(callback_id, Ordering::AcqRel);
                        let prev_epoch = std::mem::replace(&mut entry.rebound_in_epoch, log.epoch);
                        (id, prev_cb, prev_epoch)
                    })
            };
            if let Some((obs_id, prev_cb, prev_epoch)) = rebound_id {
                log.rebound_observers.push((obs_id, prev_cb, prev_epoch));
                return match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::PortableObserver(obs_id),
                }) {
                    Ok(res) => Ok(Ok(res)),
                    Err(err) => Ok(Err(plugin_status_err(
                        AbiStatusCode::QuotaExceeded,
                        err.to_string(),
                    ))),
                };
            }
        }

        if self.portable_observers.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!("portable observer limit of {MAX_HOST_HANDLES_PER_PLUGIN} reached"),
            )));
        }
        let Ok(gen_ctx) = target_ctx.capability().enter() else {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        };

        let invoker = WasmComponentInvoker::from_state(self);
        let callback_slot = Arc::new(AtomicU32::new(callback_id));
        let callback_for_closure = Arc::clone(&callback_slot);
        let active = Arc::new(AtomicBool::new(true));
        let active_for_closure = Arc::clone(&active);
        let authority = Arc::clone(&self.authority);
        let obs_fctx = target_ctx.clone();

        let reg_res =
            gen_ctx.observe_runtime(observer(move |_ctx, observation: RuntimeObservation| {
                let invoker = invoker.clone();
                let cb = Arc::clone(&callback_for_closure);
                let active = Arc::clone(&active_for_closure);
                let authority = Arc::clone(&authority);
                let obs_fctx = obs_fctx.clone();
                async move {
                    if !active.load(Ordering::Acquire) || !invoker.is_alive() {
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
                    if !check_scoped_authority_capability(&authority, "service:call", service) {
                        return Ok(());
                    }
                    let entry_opt = if current.is_some()
                        && let Some((contract, wire_mask)) = observation.portable_descriptor()
                        && let Some(cm) =
                            CodecMask::from_bits(wire_mask.bits() & CodecMask::ALL.bits())
                                .filter(|m| !m.is_empty())
                    {
                        let fp = obs_fctx
                            .try_portable(&ServiceName::new(service.as_str()), contract)
                            .ok()
                            .and_then(|r| r.contract_fingerprint())
                            .map(NonZeroU64::get);
                        Some(WitPortableServiceEntry {
                            name: service.clone(),
                            codecs: codecs_from_mask(cm),
                            contract_fingerprint: fp,
                        })
                    } else {
                        None
                    };
                    invoker
                        .invoke_portable_service_change(&cb, service, entry_opt.as_ref())
                        .await;
                    Ok(())
                }
            }));

        match reg_res {
            Ok(()) => {
                let obs_id = self.next_id();
                self.portable_observers.lock().insert(
                    obs_id,
                    HostedPortableObserver {
                        realm_key,
                        callback_id: callback_slot,
                        active,
                        rebound_in_epoch: match self.lifecycle_mode {
                            StoreLifecycleMode::Rehydrating(ref log) => log.epoch,
                            _ => 0,
                        },
                    },
                );
                match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::PortableObserver(obs_id),
                }) {
                    Ok(res) => {
                        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                            log.new_observers.push(obs_id);
                        }
                        Ok(Ok(res))
                    }
                    Err(err) => {
                        let removed = self.portable_observers.lock().remove(&obs_id);
                        if let Some(entry) = removed {
                            entry.active.store(false, Ordering::Release);
                        }
                        Ok(Err(plugin_status_err(
                            AbiStatusCode::QuotaExceeded,
                            err.to_string(),
                        )))
                    }
                }
            }
            Err(err) => Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                err.to_string(),
            ))),
        }
    }

    async fn call_service(
        &mut self,
        self_: Resource<wit_host::Context>,
        service_name: String,
        contract_fingerprint: Option<u64>,
        codec: WitCodec,
        method: String,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<WitServiceEnvelope, WitPluginError>> {
        if let Err(reason) = validate_identifier_256(&service_name) {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        if let Err(reason) = validate_identifier_256(&method) {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        let fingerprint = match parse_optional_fingerprint(contract_fingerprint) {
            Ok(fp) => fp,
            Err(err) => return Ok(Err(err)),
        };
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
        if payload.len() > MAX_PORTABLE_PAYLOAD_BYTES {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!(
                    "service payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                    payload.len()
                ),
            )));
        }
        let (realm_key, target_ctx) = match self.get_context(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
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
                    codec_cache.call_with_fixed_codec_invalidation(
                        CodecCacheTarget {
                            realm_key,
                            context: &target_ctx,
                            name: &name,
                            contract: &contract,
                            fingerprint,
                        },
                        dual_codec,
                        &method,
                        payload,
                    ),
                )
                .await
                .map(|reply_bytes| (method, reply_bytes))
            })
            .await?;
        match call_res {
            Ok((method, reply_bytes)) => Ok(Ok(WitServiceEnvelope {
                codec: dual_codec_to_wit(dual_codec),
                method,
                payload: reply_bytes,
            })),
            Err(err) => Ok(Err(abi_error_to_wit(map_codec_service_error(&err)))),
        }
    }

    async fn subscribe_event(
        &mut self,
        self_: Resource<wit_host::Context>,
        event_name: String,
        role: WitEventRole,
        codecs: Vec<WitCodec>,
        callback_id: u32,
        flags: WitListenerFlags,
    ) -> wasmtime::Result<Result<Resource<wit_host::Registration>, WitPluginError>> {
        if let Err(reason) = validate_identifier_256(&event_name) {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        if let Err(err) = self.require_capability("event:subscribe", &event_name) {
            return Ok(Err(err));
        }
        let (realm_key, target_ctx) = match self.get_context(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let preferred_codecs: Vec<CodecId> = codecs.into_iter().map(wit_codec_to_dual).collect();
        let codec_mask = if preferred_codecs.is_empty() {
            CodecMask::POLYGLOT.bits()
        } else {
            CodecSet::new(preferred_codecs.iter().copied()).to_mask()
        };
        if codec_mask == 0 {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::CodecUnsupported,
                "event subscription must advertise at least one codec",
            )));
        }
        let raw_flags = listener_flags_to_u8(flags);
        let role_tag = match role {
            WitEventRole::Observer => 0,
            WitEventRole::Responder => 1,
            WitEventRole::Mapper => 2,
        };
        let listener_key = EventListenerKey::Exact {
            realm_key,
            event_name: event_name.clone(),
            role: role_tag,
            codec_mask,
            flags: raw_flags,
        };

        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            let rebound_id = {
                let mut listeners = self.event_listeners.lock();
                listeners
                    .iter_mut()
                    .find(|(_, entry)| {
                        entry.rebound_in_epoch != log.epoch && entry.key == listener_key
                    })
                    .map(|(&id, entry)| {
                        let prev_cb = entry.callback_id.swap(callback_id, Ordering::AcqRel);
                        let prev_epoch = std::mem::replace(&mut entry.rebound_in_epoch, log.epoch);
                        (id, prev_cb, prev_epoch)
                    })
            };
            if let Some((listener_id, prev_cb, prev_epoch)) = rebound_id {
                log.rebound_listeners
                    .push((listener_id, prev_cb, prev_epoch));
                return match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::Event(listener_id),
                }) {
                    Ok(res) => Ok(Ok(res)),
                    Err(err) => Ok(Err(plugin_status_err(
                        AbiStatusCode::QuotaExceeded,
                        err.to_string(),
                    ))),
                };
            }
        }

        if self.event_listeners.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            )));
        }
        let invoker = WasmComponentInvoker::from_state(self);
        let callback_slot = Arc::new(AtomicU32::new(callback_id));
        let callback_for_closure = Arc::clone(&callback_slot);
        let target_name = event_name.clone();
        let opts = listener_options_from_flags(raw_flags);

        let reg_result = match role {
            WitEventRole::Observer => {
                let listener = observer(move |_ctx, payload: OpaqueWirePayload| {
                    let invoker = invoker.clone();
                    let cb = Arc::clone(&callback_for_closure);
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        if !invoker.is_alive() {
                            return Ok::<(), WasmEventError>(());
                        }
                        let env = prepare_event_envelope(target_name, &payload, &preferred_codecs)?;
                        invoker.invoke_event(&cb, "observer", &env).await?;
                        Ok(())
                    }
                });
                target_ctx.on_wire_with(event_name, codec_mask.into(), listener, opts)
            }
            WitEventRole::Responder => {
                let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                    let invoker = invoker.clone();
                    let cb = Arc::clone(&callback_for_closure);
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        if !invoker.is_alive() {
                            return Ok::<Option<OpaqueWirePayload>, WasmEventError>(None);
                        }
                        let env = prepare_event_envelope(target_name, &payload, &preferred_codecs)?;
                        match invoker.invoke_event(&cb, "responder", &env).await? {
                            Some(Some(reply)) => {
                                if reply.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                                    return Err(WasmEventError(format!(
                                        "{}: event responder reply payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                                        AbiStatusCode::QuotaExceeded.default_code(),
                                        reply.payload.len()
                                    )));
                                }
                                let reply_codec = wit_codec_to_dual(reply.codec);
                                Ok(Some(OpaqueWirePayload {
                                    codec: dual_codec_to_wire_id(reply_codec),
                                    bytes: WireBytes::Owned(Arc::new(reply.payload)),
                                    origin_tag: reply.origin_tag.or(payload.origin_tag),
                                }))
                            }
                            _ => Ok(None),
                        }
                    }
                });
                target_ctx.on_wire_with(event_name, codec_mask.into(), listener, opts)
            }
            WitEventRole::Mapper => {
                let listener = mapper(move |_ctx, payload: OpaqueWirePayload| {
                    let invoker = invoker.clone();
                    let cb = Arc::clone(&callback_for_closure);
                    let target_name = target_name.clone();
                    let preferred_codecs = preferred_codecs.clone();
                    async move {
                        if !invoker.is_alive() {
                            return Ok::<OpaqueWirePayload, WasmEventError>(payload);
                        }
                        let env = prepare_event_envelope(target_name, &payload, &preferred_codecs)?;
                        match invoker.invoke_event(&cb, "mapper", &env).await? {
                            Some(Some(reply)) => {
                                if reply.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                                    return Err(WasmEventError(format!(
                                        "{}: event mapper reply payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                                        AbiStatusCode::QuotaExceeded.default_code(),
                                        reply.payload.len()
                                    )));
                                }
                                let reply_codec = wit_codec_to_dual(reply.codec);
                                Ok(OpaqueWirePayload {
                                    codec: dual_codec_to_wire_id(reply_codec),
                                    bytes: WireBytes::Owned(Arc::new(reply.payload)),
                                    origin_tag: reply.origin_tag.or(payload.origin_tag),
                                })
                            }
                            _ => Ok(payload),
                        }
                    }
                });
                target_ctx.on_wire_with(event_name, codec_mask.into(), listener, opts)
            }
        };

        match reg_result {
            Ok(registration) => {
                let id = self.next_id();
                self.event_listeners.lock().insert(
                    id,
                    HostedEventListener {
                        key: listener_key,
                        callback_id: callback_slot,
                        rebound_in_epoch: match self.lifecycle_mode {
                            StoreLifecycleMode::Rehydrating(ref log) => log.epoch,
                            _ => 0,
                        },
                        registration,
                    },
                );
                match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::Event(id),
                }) {
                    Ok(res) => {
                        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                            log.new_listeners.push(id);
                        }
                        Ok(Ok(res))
                    }
                    Err(err) => {
                        let removed = self.event_listeners.lock().remove(&id);
                        if let Some(entry) = removed {
                            entry.registration.remove();
                        }
                        Ok(Err(plugin_status_err(
                            AbiStatusCode::QuotaExceeded,
                            err.to_string(),
                        )))
                    }
                }
            }
            Err(err) => Ok(Err(abi_error_to_wit(map_foreign_event_registration_error(
                &err,
            )))),
        }
    }

    async fn subscribe_event_prefix(
        &mut self,
        self_: Resource<wit_host::Context>,
        prefix: String,
        codecs: Vec<WitCodec>,
        callback_id: u32,
        flags: WitListenerFlags,
    ) -> wasmtime::Result<Result<Resource<wit_host::Registration>, WitPluginError>> {
        if !prefix.is_empty()
            && let Err(reason) = validate_identifier_256(&prefix)
        {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        if prefix.is_empty() {
            if let Err(err) = self.require_domain_capability("event:subscribe") {
                return Ok(Err(err));
            }
        } else if let Err(err) = self.require_capability("event:subscribe", &prefix) {
            return Ok(Err(err));
        }
        let (realm_key, target_ctx) = match self.get_context(&self_) {
            Ok(c) => (c.realm_key, c.context.clone()),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        if target_ctx.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let preferred_codecs: Vec<CodecId> = codecs.into_iter().map(wit_codec_to_dual).collect();
        if preferred_codecs.is_empty() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::InvalidArg,
                "prefix event subscription must advertise at least one codec",
            )));
        }
        let codec_mask = CodecSet::new(preferred_codecs.iter().copied()).to_mask();
        if codec_mask == 0 {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::CodecUnsupported,
                "prefix event subscription must advertise at least one codec",
            )));
        }
        let raw_flags = listener_flags_to_u8(flags);
        let listener_key = EventListenerKey::Prefix {
            realm_key,
            prefix: prefix.clone(),
            codec_mask,
            flags: raw_flags,
        };

        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            let rebound_id = {
                let mut listeners = self.event_listeners.lock();
                listeners
                    .iter_mut()
                    .find(|(_, entry)| {
                        entry.rebound_in_epoch != log.epoch && entry.key == listener_key
                    })
                    .map(|(&id, entry)| {
                        let prev_cb = entry.callback_id.swap(callback_id, Ordering::AcqRel);
                        let prev_epoch = std::mem::replace(&mut entry.rebound_in_epoch, log.epoch);
                        (id, prev_cb, prev_epoch)
                    })
            };
            if let Some((listener_id, prev_cb, prev_epoch)) = rebound_id {
                log.rebound_listeners
                    .push((listener_id, prev_cb, prev_epoch));
                return match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::Event(listener_id),
                }) {
                    Ok(res) => Ok(Ok(res)),
                    Err(err) => Ok(Err(plugin_status_err(
                        AbiStatusCode::QuotaExceeded,
                        err.to_string(),
                    ))),
                };
            }
        }

        if self.event_listeners.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::QuotaExceeded,
                format!("event listener table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
            )));
        }

        let invoker = WasmComponentInvoker::from_state(self);
        let callback_slot = Arc::new(AtomicU32::new(callback_id));
        let callback_for_closure = Arc::clone(&callback_slot);
        let authority = Arc::clone(&self.authority);
        let opts = listener_options_from_flags(raw_flags);

        let reg_result = target_ctx.on_wire_prefix_with(
            prefix,
            codec_mask.into(),
            move |_ctx, matched_name, payload: OpaqueWirePayload| {
                let invoker = invoker.clone();
                let cb = Arc::clone(&callback_for_closure);
                let authority = Arc::clone(&authority);
                let preferred_codecs = preferred_codecs.clone();
                let matched_owned = matched_name.to_owned();
                async move {
                    if !invoker.is_alive() {
                        return Ok::<Option<OpaqueWirePayload>, WasmEventError>(None);
                    }
                    if !check_scoped_authority_capability(
                        &authority,
                        "event:subscribe",
                        &matched_owned,
                    ) {
                        return Err(WasmEventError(format!(
                            "{}: capability `event:subscribe` for scope `{matched_owned}` was not granted",
                            AbiStatusCode::PermissionDenied.default_code()
                        )));
                    }
                    let env = prepare_event_envelope(matched_owned, &payload, &preferred_codecs)?;
                    match invoker.invoke_event(&cb, "prefix", &env).await? {
                        Some(Some(reply)) => {
                            if reply.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                                return Err(WasmEventError(format!(
                                    "{}: prefix callback reply payload of {} bytes exceeds limit of {MAX_EVENT_PAYLOAD_BYTES} bytes",
                                    AbiStatusCode::QuotaExceeded.default_code(),
                                    reply.payload.len()
                                )));
                            }
                            let reply_codec = wit_codec_to_dual(reply.codec);
                            Ok(Some(OpaqueWirePayload {
                                codec: dual_codec_to_wire_id(reply_codec),
                                bytes: WireBytes::Owned(Arc::new(reply.payload)),
                                origin_tag: reply.origin_tag.or(payload.origin_tag),
                            }))
                        }
                        _ => Ok(None),
                    }
                }
            },
            opts,
        );

        match reg_result {
            Ok(registration) => {
                let id = self.next_id();
                self.event_listeners.lock().insert(
                    id,
                    HostedEventListener {
                        key: listener_key,
                        callback_id: callback_slot,
                        rebound_in_epoch: match self.lifecycle_mode {
                            StoreLifecycleMode::Rehydrating(ref log) => log.epoch,
                            _ => 0,
                        },
                        registration,
                    },
                );
                match self.push_registration(WasmRegistration {
                    kind: RegistrationKind::Event(id),
                }) {
                    Ok(res) => {
                        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                            log.new_listeners.push(id);
                        }
                        Ok(Ok(res))
                    }
                    Err(err) => {
                        let removed = self.event_listeners.lock().remove(&id);
                        if let Some(entry) = removed {
                            entry.registration.remove();
                        }
                        Ok(Err(plugin_status_err(
                            AbiStatusCode::QuotaExceeded,
                            err.to_string(),
                        )))
                    }
                }
            }
            Err(err) => Ok(Err(abi_error_to_wit(map_foreign_event_registration_error(
                &err,
            )))),
        }
    }

    async fn event_codec_mask(
        &mut self,
        self_: Resource<wit_host::Context>,
        event_name: String,
        target_scope: Option<Resource<wit_host::Scope>>,
    ) -> wasmtime::Result<u8> {
        if validate_identifier_256(&event_name).is_err() {
            return Ok(CodecMask::EMPTY.bits());
        }
        let Ok(ctx_entry) = self.get_context(&self_) else {
            return Ok(CodecMask::EMPTY.bits());
        };
        let target_ctx = ctx_entry.context.clone();
        if target_ctx.validate().is_err() {
            return Ok(CodecMask::EMPTY.bits());
        }
        let allowed = self.is_capability_granted("event:emit", &event_name)
            || self.is_capability_granted("event:query", &event_name)
            || self.is_capability_granted("event:waterfall", &event_name)
            || self.is_capability_granted("event:subscribe", &event_name);
        if !allowed {
            return Ok(CodecMask::EMPTY.bits());
        }
        let Ok(routing) = self.resolve_target_routing(target_scope) else {
            return Ok(CodecMask::EMPTY.bits());
        };
        Ok(target_ctx
            .event_wire_codec_mask(&event_name, &routing)
            .bits()
            & CodecMask::ALL.bits())
    }

    async fn emit_event(
        &mut self,
        self_: Resource<wit_host::Context>,
        event_name: String,
        target_scope: Option<Resource<wit_host::Scope>>,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let (target_ctx, routing, wire_payload) = match self.prepare_wire_event_dispatch(
            "event:emit",
            base_ctx,
            WireEventDispatchInput {
                event_name: &event_name,
                target_scope,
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
                target_ctx
                    .emit_wire(event_name, routing, wire_payload)
                    .await
            })
            .await?;
        match emit_res {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(abi_error_to_wit(map_foreign_wire_dispatch_error(&err)))),
        }
    }

    async fn query_event(
        &mut self,
        self_: Resource<wit_host::Context>,
        event_name: String,
        target_scope: Option<Resource<wit_host::Scope>>,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<Option<WitEventEnvelope>, WitPluginError>> {
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let (target_ctx, routing, wire_payload) = match self.prepare_wire_event_dispatch(
            "event:query",
            base_ctx,
            WireEventDispatchInput {
                event_name: &event_name,
                target_scope,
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
                target_ctx
                    .query_wire(query_name, routing, wire_payload)
                    .await
            })
            .await?;
        match query_res {
            Ok(QueryOutcome::Answer(reply)) => {
                Ok(wire_reply_to_wit_envelope(event_name, reply).map(Some))
            }
            Ok(_) => Ok(Ok(None)),
            Err(err) => Ok(Err(abi_error_to_wit(map_foreign_wire_dispatch_error(&err)))),
        }
    }

    async fn waterfall_event(
        &mut self,
        self_: Resource<wit_host::Context>,
        event_name: String,
        target_scope: Option<Resource<wit_host::Scope>>,
        codec: WitCodec,
        payload: Vec<u8>,
        origin_tag: Option<u64>,
    ) -> wasmtime::Result<Result<WitEventEnvelope, WitPluginError>> {
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let (target_ctx, routing, wire_payload) = match self.prepare_wire_event_dispatch(
            "event:waterfall",
            base_ctx,
            WireEventDispatchInput {
                event_name: &event_name,
                target_scope,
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
            .await?;
        match wf_res {
            Ok(reply) => Ok(wire_reply_to_wit_envelope(event_name, reply)),
            Err(err) => Ok(Err(abi_error_to_wit(map_foreign_wire_dispatch_error(&err)))),
        }
    }

    async fn with_isolated_service(
        &mut self,
        self_: Resource<wit_host::Context>,
        service_name: String,
    ) -> wasmtime::Result<Result<Resource<wit_host::Context>, WitPluginError>> {
        if let Err(reason) = validate_identifier_256(&service_name) {
            return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
        }
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        match base_ctx.with_isolated_service(ServiceName::new(service_name)) {
            Ok(derived) => Ok(self.push_derived_context(derived)),
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_foreign_handle_error(&err),
            ))),
        }
    }

    async fn with_service_realms(
        &mut self,
        self_: Resource<wit_host::Context>,
        mappings: Vec<WitRealmMapping>,
    ) -> wasmtime::Result<Result<Resource<wit_host::Context>, WitPluginError>> {
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let mut resolved = Vec::with_capacity(mappings.len());
        for m in mappings {
            if let Err(reason) = validate_identifier_256(&m.service_name) {
                return Ok(Err(plugin_status_err(AbiStatusCode::InvalidArg, reason)));
            }
            let realm = match self.get_service_realm(&m.realm) {
                Ok(r) => r.realm.clone(),
                Err(err) => {
                    return Ok(Err(plugin_status_err(
                        AbiStatusCode::InvalidArg,
                        err.to_string(),
                    )));
                }
            };
            resolved.push((ServiceName::new(m.service_name), realm));
        }
        match base_ctx.with_service_realms(resolved) {
            Ok(Ok(derived)) => Ok(self.push_derived_context(derived)),
            Ok(Err(err)) => Ok(Err(plugin_status_err(
                AbiStatusCode::InvalidArg,
                err.to_string(),
            ))),
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_foreign_handle_error(&err),
            ))),
        }
    }

    async fn scope(
        &mut self,
        self_: Resource<wit_host::Context>,
    ) -> wasmtime::Result<Result<Resource<wit_host::Scope>, WitPluginError>> {
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let generation_id = self.generation_id;
        match base_ctx.scope() {
            Ok(scope) => match self.push_scope(WasmScope {
                scope,
                generation_id,
            }) {
                Ok(res) => Ok(Ok(res)),
                Err(err) => Ok(Err(plugin_status_err(
                    AbiStatusCode::QuotaExceeded,
                    err.to_string(),
                ))),
            },
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_foreign_handle_error(&err),
            ))),
        }
    }

    async fn with_child_scope(
        &mut self,
        self_: Resource<wit_host::Context>,
    ) -> wasmtime::Result<Result<Resource<wit_host::Context>, WitPluginError>> {
        let base_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        match base_ctx.with_child_scope() {
            Ok(derived) => Ok(self.push_derived_context(derived)),
            Err(err) => Ok(Err(abi_error_to_wit(
                cordis_foreign::error_map::map_foreign_handle_error(&err),
            ))),
        }
    }

    async fn log(
        &mut self,
        self_: Resource<wit_host::Context>,
        level: WitLogLevel,
        target: String,
        message: String,
    ) -> wasmtime::Result<()> {
        let ctx = self
            .get_context(&self_)
            .map(|c| c.context.clone())
            .unwrap_or_else(|_| self.context.clone());
        let base_logger = ctx.logger();
        let logger = if target.is_empty() {
            base_logger
        } else {
            base_logger.with_name(&target)
        };
        match level {
            WitLogLevel::Error => logger.error(&message),
            WitLogLevel::Warn => logger.warn(&message),
            WitLogLevel::Info => logger.info(&message),
            WitLogLevel::Debug | WitLogLevel::Trace => logger.debug(&message),
        }
        Ok(())
    }

    async fn caller_plugin_id(
        &mut self,
        _self_: Resource<wit_host::Context>,
    ) -> wasmtime::Result<Option<String>> {
        Ok(self
            .active_caller
            .as_ref()
            .map(|caller| caller.plugin_id.clone()))
    }

    async fn caller_has_permission(
        &mut self,
        _self_: Resource<wit_host::Context>,
        permission_id: String,
    ) -> wasmtime::Result<bool> {
        Ok(self.active_caller.as_ref().is_some_and(|caller| {
            caller
                .checker
                .has_permission(&caller.plugin_id, &permission_id)
        }))
    }

    async fn container_dir(
        &mut self,
        _self_: Resource<wit_host::Context>,
        kind: WitContainerDirKind,
    ) -> wasmtime::Result<Result<String, WitPluginError>> {
        if let Err(err) = self.require_domain_capability("fs:read") {
            return Ok(Err(err));
        }
        let Some(_dirs) = self.authority.container_dirs() else {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::NotFound,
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
        self_: Resource<wit_host::Context>,
        initial_credit: u32,
    ) -> wasmtime::Result<Result<WitStreamPair, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let target_ctx = match self.get_context(&self_) {
            Ok(c) => c.context.clone(),
            Err(err) => {
                return Ok(Err(plugin_status_err(
                    AbiStatusCode::InvalidArg,
                    err.to_string(),
                )));
            }
        };
        let limits = CordisStreamLimits::default();
        let reg = Arc::clone(&self.stream_registry);
        {
            let mut open = self.open_streams.lock();
            if open.len().saturating_add(2) > MAX_HOST_HANDLES_PER_PLUGIN {
                open.retain(|&h| reg.is_live(h));
                if open.len().saturating_add(2) > MAX_HOST_HANDLES_PER_PLUGIN {
                    return Ok(Err(plugin_status_err(
                        AbiStatusCode::QuotaExceeded,
                        format!("open stream table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                    )));
                }
            }
        }
        match reg.open_wire_stream_for_serialized_domain(&target_ctx, initial_credit, limits) {
            Ok((tx_handle, rx_handle)) => {
                {
                    let mut open = self.open_streams.lock();
                    if self.stream_cancelled.load(Ordering::Acquire) {
                        drop(open);
                        let _ = reg.close(rx_handle);
                        let _ = reg.close(tx_handle);
                        return Ok(Err(plugin_status_err(
                            AbiStatusCode::Draining,
                            "plugin generation is closed",
                        )));
                    }
                    open.insert(tx_handle);
                    open.insert(rx_handle);
                }
                let tx = match self.push_stream_tx(WasmStreamTx { handle: tx_handle }) {
                    Ok(r) => r,
                    Err(err) => {
                        {
                            let mut open = self.open_streams.lock();
                            open.remove(&tx_handle);
                            open.remove(&rx_handle);
                        }
                        let _ = reg.close(rx_handle);
                        let _ = reg.close(tx_handle);
                        return Ok(Err(plugin_status_err(
                            AbiStatusCode::QuotaExceeded,
                            err.to_string(),
                        )));
                    }
                };
                let rx = match self.push_stream_rx(WasmStreamRx {
                    handle: rx_handle,
                    exported: false,
                }) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = self.remove_stream_tx(tx);
                        {
                            let mut open = self.open_streams.lock();
                            open.remove(&tx_handle);
                            open.remove(&rx_handle);
                        }
                        let _ = reg.close(rx_handle);
                        let _ = reg.close(tx_handle);
                        return Ok(Err(plugin_status_err(
                            AbiStatusCode::QuotaExceeded,
                            err.to_string(),
                        )));
                    }
                };
                if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                    log.new_streams.insert(tx_handle);
                    log.new_streams.insert(rx_handle);
                }
                Ok(Ok(WitStreamPair { tx, rx }))
            }
            Err(err) => Ok(Err(abi_error_to_wit(map_stream_error(&err)))),
        }
    }

    async fn attach_stream_rx(
        &mut self,
        _self_: Resource<wit_host::Context>,
        rx_handle: u64,
        transfer_token: u64,
    ) -> wasmtime::Result<Result<Resource<wit_host::StreamRx>, WitPluginError>> {
        if self.stream_cancelled.load(Ordering::Acquire) || self.context.validate().is_err() {
            let _ = self
                .stream_registry
                .close_if_unclaimed(rx_handle, transfer_token);
            self.in_transit_exports.lock().remove(&rx_handle);
            if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                log.new_exports.remove(&rx_handle);
            }
            return Ok(Err(plugin_status_err(
                AbiStatusCode::Draining,
                "plugin generation is closed",
            )));
        }
        let reg = Arc::clone(&self.stream_registry);
        {
            let mut open = self.open_streams.lock();
            if open.len().saturating_add(1) > MAX_HOST_HANDLES_PER_PLUGIN {
                open.retain(|&h| reg.is_live(h));
                if open.len().saturating_add(1) > MAX_HOST_HANDLES_PER_PLUGIN {
                    return Ok(Err(plugin_status_err(
                        AbiStatusCode::QuotaExceeded,
                        format!("open stream table reached limit of {MAX_HOST_HANDLES_PER_PLUGIN}"),
                    )));
                }
            }
        }
        let dest_fiber = match self.context.fiber_projection() {
            Ok(proj) => proj.fiber_id().clone(),
            Err(err) => return Ok(Err(abi_error_to_wit(map_foreign_handle_error(&err)))),
        };
        if let Err(err) = reg.claim_rx(dest_fiber, rx_handle, transfer_token) {
            return Ok(Err(abi_error_to_wit(map_stream_error(&err))));
        }
        self.in_transit_exports.lock().remove(&rx_handle);
        self.open_streams.lock().insert(rx_handle);
        match self.push_stream_rx(WasmStreamRx {
            handle: rx_handle,
            exported: false,
        }) {
            Ok(res) => {
                if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                    log.new_exports.remove(&rx_handle);
                    log.new_streams.insert(rx_handle);
                }
                Ok(Ok(res))
            }
            Err(err) => {
                self.open_streams.lock().remove(&rx_handle);
                if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
                    log.new_exports.remove(&rx_handle);
                }
                let _ = reg.close(rx_handle);
                Ok(Err(plugin_status_err(
                    AbiStatusCode::QuotaExceeded,
                    err.to_string(),
                )))
            }
        }
    }

    async fn rollback_stream_rx(
        &mut self,
        _self_: Resource<wit_host::Context>,
        rx_handle: u64,
        transfer_token: u64,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        self.in_transit_exports.lock().remove(&rx_handle);
        if let StoreLifecycleMode::Rehydrating(ref mut log) = self.lifecycle_mode {
            log.new_exports.remove(&rx_handle);
        }
        match self
            .stream_registry
            .close_if_unclaimed(rx_handle, transfer_token)
        {
            Ok(()) => Ok(Ok(())),
            Err(err) => Ok(Err(abi_error_to_wit(map_stream_error(&err)))),
        }
    }

    async fn drop(&mut self, rep: Resource<wit_host::Context>) -> wasmtime::Result<()> {
        let _ = self.remove_context(rep);
        Ok(())
    }
}
struct CoreWasmStoreState {
    context: ForeignContext,
    authority: Arc<PluginAuthority>,
    retained: Arc<SyncMutex<Vec<MultiLaneServicePublication>>>,
    live_slot: Weak<AsyncSlotMutex<Option<CoreWasmLiveStore>>>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    store_limits: StoreLimits,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    hard_deadline_epoch: u64,
    execution_semaphore: Arc<Semaphore>,
    active_exec_permit: Option<OwnedSemaphorePermit>,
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

type SharedCoreLiveSlot = Arc<AsyncSlotMutex<Option<CoreWasmLiveStore>>>;

const MAX_HOST_CALL_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

const CORE_STATUS_OK: i32 = STATUS_OK as i32;
const CORE_STATUS_INVALID_ARG: i32 = STATUS_INVALID_ARG as i32;
const CORE_STATUS_INTERNAL: i32 = STATUS_INTERNAL as i32;

fn core_mem_region_valid(mem_len: usize, ptr: i32, len: i32) -> bool {
    (ptr != 0)
        && (len >= 0)
        && ((ptr as u32) as usize)
            .checked_add(len as usize)
            .is_some_and(|end| end <= mem_len)
}

fn read_core_mem(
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

async fn free_core_buffers(live: &mut CoreWasmLiveStore, buffers: &[(i32, i32)]) -> bool {
    for &(ptr, len) in buffers {
        let mem_len = live.memory.data(&live.store).len();
        if !core_mem_region_valid(mem_len, ptr, len) {
            continue;
        }
        if live
            .free
            .call_async(&mut live.store, (ptr, len))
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

fn build_core_linker(
    engine: &Engine,
) -> Result<Arc<CoreLinker<CoreWasmStoreState>>, WasmLoadError> {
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
                    let req_bytes = match read_core_mem(
                        &memory,
                        &caller,
                        req_ptr,
                        req_len,
                        MAX_HOST_CALL_PAYLOAD_BYTES,
                    ) {
                        Ok(b) => b,
                        Err(code) => return Ok(code),
                    };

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

                    let has_dispatch = caller
                        .get_export(SYMBOL_SERVICE_DISPATCH)
                        .and_then(|e| e.into_func())
                        .is_some_and(|f| {
                            f.typed::<(i32, i32, i32, i32, i32, i32, i32), i32>(&caller)
                                .is_ok()
                        });
                    let ctx = caller.data().context.clone();
                    let retained_ref = Arc::clone(&caller.data().retained);
                    let slot_weak = Weak::clone(&caller.data().live_slot);
                    let limits_ref = caller.data().limits.clone();
                    let metrics_ref = Arc::clone(&caller.data().metrics);
                    let authority_ref = Arc::clone(&caller.data().authority);
                    let mirrored_epoch_ref = Arc::clone(&caller.data().mirrored_epoch);
                    let soft_yield_ticks_ref = caller.data().soft_yield_ticks;
                    let execution_semaphore_ref = Arc::clone(&caller.data().execution_semaphore);

                    struct PendingCorePubGuard(Option<MultiLaneServicePublication>);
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

                    let host_op_res = {
                        let state = caller.data_mut();
                        run_without_exec_permit_inner(
                            &mut state.active_exec_permit,
                            &execution_semaphore_ref,
                            &mirrored_epoch_ref,
                            &mut state.hard_deadline_epoch,
                            with_host_caller_authority(
                                Some(Arc::clone(&authority_ref)),
                                dispatch_c_abi_host_op_async(
                                    &ctx,
                                    op,
                                    &req_bytes,
                                    |cap_name, scope| {
                                        if check_scoped_authority_capability(
                                            &authority_for_auth,
                                            cap_name,
                                            scope,
                                        ) {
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
                                        if retained_ref.lock().len() >= MAX_HOST_HANDLES_PER_PLUGIN
                                        {
                                            return Err(STATUS_QUOTA_EXCEEDED);
                                        }
                                        let svc_name_owned = service_name.to_owned();
                                        let weak_for_svc = Weak::clone(&slot_weak);
                                        let limits_for_svc = limits_ref.clone();
                                        let metrics_for_svc = Arc::clone(&metrics_ref);
                                        let mirrored_epoch_for_svc =
                                            Arc::clone(&mirrored_epoch_ref);
                                        let execution_semaphore_for_svc =
                                            Arc::clone(&execution_semaphore_ref);
                                        let contract = default_portable_contract(service_name)
                                            .map_err(|_| STATUS_INVALID_ARG)?;

                                        let publication = provide_codec_service(
                                            &ctx,
                                            ServiceName::from(service_name.to_owned()),
                                            contract,
                                            codecs,
                                            None,
                                            move |request: CodecRequest| {
                                                let weak = Weak::clone(&weak_for_svc);
                                                let svc_name = svc_name_owned.clone();
                                                let limits_for_svc = limits_for_svc.clone();
                                                let metrics_for_svc = Arc::clone(&metrics_for_svc);
                                                let mirrored_epoch_for_svc =
                                                    Arc::clone(&mirrored_epoch_for_svc);
                                                let execution_semaphore_for_svc =
                                                    Arc::clone(&execution_semaphore_for_svc);
                                                Box::pin(async move {
                                                    let _call_guard = CallLatencyGuard::new(
                                                        Arc::clone(&metrics_for_svc),
                                                    );
                                                    let Some(slot_arc) = weak.upgrade() else {
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::Draining,
                                                            "Core Wasm Fiber generation is disposed",
                                                        ));
                                                    };
                                                    let slot_id =
                                                        Arc::as_ptr(&slot_arc) as usize;
                                                    if is_reentrant_wasm_slot(slot_id) {
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::Unavailable,
                                                            "reentrant call into Core Wasm instance is not supported",
                                                        ));
                                                    }
                                                    let raw_slot_guard = slot_arc.lock().await;
                                                    let Ok(exec_permit) = Arc::clone(
                                                        &execution_semaphore_for_svc,
                                                    )
                                                    .acquire_owned()
                                                    .await
                                                    else {
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::Unavailable,
                                                            "Core Wasm execution semaphore closed",
                                                        ));
                                                    };
                                                    let mut slot_guard =
                                                        SlotCancelGuard::new(raw_slot_guard);
                                                    let Some(live) = slot_guard.guard.as_mut()
                                                    else {
                                                        slot_guard.disarm();
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::Draining,
                                                            "Core Wasm Store is closed",
                                                        ));
                                                    };
                                                    let Some(dispatch_fn) =
                                                        live.service_dispatch.clone()
                                                    else {
                                                        slot_guard.disarm();
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::Unavailable,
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
                                                        return Err(core_psf(
                                                            AbiStatusCode::QuotaExceeded,
                                                            err.to_string(),
                                                        ));
                                                    }

                                                    let Ok(svc_len) =
                                                        i32::try_from(svc_name.len())
                                                    else {
                                                        slot_guard.disarm();
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::InvalidArg,
                                                            "service name exceeds i32",
                                                        ));
                                                    };
                                                    let Ok(req_len) =
                                                        i32::try_from(request.payload.len())
                                                    else {
                                                        slot_guard.disarm();
                                                        metrics_for_svc.record_error();
                                                        return Err(core_psf(
                                                            AbiStatusCode::QuotaExceeded,
                                                            "request exceeds i32",
                                                        ));
                                                    };
                                                    let svc_alloc_len = svc_len.max(1);
                                                    let req_alloc_len = req_len.max(1);
                                                    let tag =
                                                        i32::from(request.codec.to_wire_codec() as u8);
                                                    live.store.data_mut().active_exec_permit =
                                                        Some(exec_permit);

                                                    let dispatch_res: Result<
                                                        (i32, Vec<u8>),
                                                        (PortableServiceFailure, bool),
                                                    > = with_active_wasm_slot(slot_id, async {
                                                        let svc_ptr = match live
                                                            .alloc
                                                            .call_async(
                                                                &mut live.store,
                                                                svc_alloc_len,
                                                            )
                                                            .await
                                                        {
                                                            Ok(0) => {
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Unavailable,
                                                                        "cordis_alloc returned null pointer",
                                                                    ),
                                                                    false,
                                                                ));
                                                            }
                                                            Ok(p) => p,
                                                            Err(e) => {
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Internal,
                                                                        format!(
                                                                            "cordis_alloc trap: {e}"
                                                                        ),
                                                                    ),
                                                                    true,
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
                                                            let trapped = free_core_buffers(
                                                                live,
                                                                &[(svc_ptr, svc_alloc_len)],
                                                            )
                                                            .await;
                                                            return Err((
                                                                core_psf(
                                                                    AbiStatusCode::Internal,
                                                                    "failed writing service name to linear memory",
                                                                ),
                                                                trapped,
                                                            ));
                                                        }

                                                        let req_ptr = match live
                                                            .alloc
                                                            .call_async(
                                                                &mut live.store,
                                                                req_alloc_len,
                                                            )
                                                            .await
                                                        {
                                                            Ok(0) => {
                                                                let trapped = free_core_buffers(
                                                                    live,
                                                                    &[(svc_ptr, svc_alloc_len)],
                                                                )
                                                                .await;
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Unavailable,
                                                                        "cordis_alloc returned null pointer",
                                                                    ),
                                                                    trapped,
                                                                ));
                                                            }
                                                            Ok(p) => p,
                                                            Err(e) => {
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Internal,
                                                                        format!(
                                                                            "cordis_alloc trap: {e}"
                                                                        ),
                                                                    ),
                                                                    true,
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
                                                            let trapped = free_core_buffers(
                                                                live,
                                                                &[
                                                                    (req_ptr, req_alloc_len),
                                                                    (svc_ptr, svc_alloc_len),
                                                                ],
                                                            )
                                                            .await;
                                                            return Err((
                                                                core_psf(
                                                                    AbiStatusCode::Internal,
                                                                    "failed writing request to linear memory",
                                                                ),
                                                                trapped,
                                                            ));
                                                        }

                                                        let out_slots = match live
                                                            .alloc
                                                            .call_async(&mut live.store, 8)
                                                            .await
                                                        {
                                                            Ok(0) => {
                                                                let trapped = free_core_buffers(
                                                                    live,
                                                                    &[
                                                                        (req_ptr, req_alloc_len),
                                                                        (svc_ptr, svc_alloc_len),
                                                                    ],
                                                                )
                                                                .await;
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Unavailable,
                                                                        "cordis_alloc returned null pointer",
                                                                    ),
                                                                    trapped,
                                                                ));
                                                            }
                                                            Ok(p) => p,
                                                            Err(e) => {
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Internal,
                                                                        format!(
                                                                            "cordis_alloc trap: {e}"
                                                                        ),
                                                                    ),
                                                                    true,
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
                                                            let trapped = free_core_buffers(
                                                                live,
                                                                &[
                                                                    (out_slots, 8),
                                                                    (req_ptr, req_alloc_len),
                                                                    (svc_ptr, svc_alloc_len),
                                                                ],
                                                            )
                                                            .await;
                                                            return Err((
                                                                core_psf(
                                                                    AbiStatusCode::Internal,
                                                                    "failed initializing out_slots in linear memory",
                                                                ),
                                                                trapped,
                                                            ));
                                                        }

                                                        let Some(out_len_slot_u32) =
                                                            (out_slots as u32).checked_add(4)
                                                        else {
                                                            let trapped = free_core_buffers(
                                                                live,
                                                                &[
                                                                    (out_slots, 8),
                                                                    (req_ptr, req_alloc_len),
                                                                    (svc_ptr, svc_alloc_len),
                                                                ],
                                                            )
                                                            .await;
                                                            return Err((
                                                                core_psf(
                                                                    AbiStatusCode::Internal,
                                                                    "out_slots pointer overflow",
                                                                ),
                                                                trapped,
                                                            ));
                                                        };
                                                        let out_len_slot = out_len_slot_u32 as i32;
                                                        let status = match with_host_caller_authority(
                                                            None,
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
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Internal,
                                                                        format!(
                                                                            "cordis_service_dispatch trap: {e}"
                                                                        ),
                                                                    ),
                                                                    true,
                                                                ));
                                                            }
                                                        };

                                                        let out_hdr = match read_core_mem(
                                                            &live.memory,
                                                            &live.store,
                                                            out_slots,
                                                            8,
                                                            8,
                                                        ) {
                                                            Ok(h) => h,
                                                            Err(_) => {
                                                                let trapped = free_core_buffers(
                                                                    live,
                                                                    &[
                                                                        (svc_ptr, svc_alloc_len),
                                                                        (req_ptr, req_alloc_len),
                                                                        (out_slots, 8),
                                                                    ],
                                                                )
                                                                .await;
                                                                return Err((
                                                                    core_psf(
                                                                        AbiStatusCode::Internal,
                                                                        "failed reading out_ptr/out_len",
                                                                    ),
                                                                    trapped,
                                                                ));
                                                            }
                                                        };
                                                        let resp_ptr_u32 = u32::from_le_bytes(
                                                            out_hdr[0..4]
                                                                .try_into()
                                                                .unwrap_or([0; 4]),
                                                        );
                                                        let resp_len_u32 = u32::from_le_bytes(
                                                            out_hdr[4..8]
                                                                .try_into()
                                                                .unwrap_or([0; 4]),
                                                        );
                                                        let resp_ptr = resp_ptr_u32 as i32;
                                                        let resp_len = resp_len_u32 as i32;

                                                        if status == CORE_STATUS_OK
                                                            && resp_len_u32 > 0
                                                            && resp_ptr_u32 == 0
                                                        {
                                                            let trapped = free_core_buffers(
                                                                live,
                                                                &[
                                                                    (svc_ptr, svc_alloc_len),
                                                                    (req_ptr, req_alloc_len),
                                                                    (out_slots, 8),
                                                                ],
                                                            )
                                                            .await;
                                                            return Err((
                                                                core_psf(
                                                                    AbiStatusCode::Internal,
                                                                    "null response pointer with non-zero length from Core Wasm",
                                                                ),
                                                                trapped,
                                                            ));
                                                        }

                                                        let resp_bytes = if status == CORE_STATUS_OK
                                                            && resp_len_u32 > 0
                                                        {
                                                            match read_core_mem(
                                                                &live.memory,
                                                                &live.store,
                                                                resp_ptr,
                                                                resp_len,
                                                                MAX_PORTABLE_PAYLOAD_BYTES,
                                                            ) {
                                                                Ok(b) => b,
                                                                Err(_) => {
                                                                    let mut trapped =
                                                                        free_core_buffers(
                                                                            live,
                                                                            &[
                                                                                (
                                                                                    svc_ptr,
                                                                                    svc_alloc_len,
                                                                                ),
                                                                                (
                                                                                    req_ptr,
                                                                                    req_alloc_len,
                                                                                ),
                                                                                (out_slots, 8),
                                                                            ],
                                                                        )
                                                                        .await;
                                                                    if !trapped
                                                                        && resp_ptr_u32 != 0
                                                                        && free_core_buffers(
                                                                            live,
                                                                            &[(resp_ptr, resp_len)],
                                                                        )
                                                                        .await
                                                                    {
                                                                        trapped = true;
                                                                    }
                                                                    return Err((
                                                                        core_psf(
                                                                            AbiStatusCode::QuotaExceeded,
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
                                                            &[
                                                                (svc_ptr, svc_alloc_len),
                                                                (req_ptr, req_alloc_len),
                                                                (out_slots, 8),
                                                            ],
                                                        )
                                                        .await;
                                                        if !free_trapped
                                                            && status == CORE_STATUS_OK
                                                            && resp_ptr_u32 != 0
                                                            && free_core_buffers(
                                                                live,
                                                                &[(resp_ptr, resp_len)],
                                                            )
                                                            .await
                                                        {
                                                            free_trapped = true;
                                                        }
                                                        if free_trapped {
                                                            return Err((
                                                                core_psf(
                                                                    AbiStatusCode::Internal,
                                                                    "Core Wasm guest trapped in cordis_free",
                                                                ),
                                                                true,
                                                            ));
                                                        }
                                                        Ok((status, resp_bytes))
                                                    })
                                                    .await;

                                                    if let Some(live) = slot_guard.guard.as_mut() {
                                                        live.store.data_mut().active_exec_permit =
                                                            None;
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
                                                        let mapped_status = u32::try_from(status)
                                                            .ok()
                                                            .and_then(AbiStatusCode::from_u32)
                                                            .filter(|&s| s != AbiStatusCode::Ok)
                                                            .unwrap_or(AbiStatusCode::Internal);
                                                        return Err(core_psf(
                                                            mapped_status,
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
                                        .map_err(|err| {
                                            cordis_foreign::error_map::map_portable_service_error(&err)
                                                .status as u32
                                        })?;
                                        pending_publication.0 = Some(publication);
                                        Ok(())
                                    },
                                ),
                            ),
                        )
                        .await?
                    };

                    let resp_bytes = match host_op_res {
                        Ok(bytes) => bytes,
                        Err(code) => return Ok(code as i32),
                    };

                    if ((out_ptr_ptr as u32) == 0) != ((out_len_ptr as u32) == 0) {
                        return Ok(CORE_STATUS_INVALID_ARG);
                    }
                    let mut allocated_reply: Option<(i32, i32)> = None;
                    if (out_ptr_ptr as u32) != 0 && (out_len_ptr as u32) != 0 {
                        if resp_bytes.is_empty() {
                            if write_core_mem(&memory, &mut caller, out_ptr_ptr, &0u32.to_le_bytes())
                                .is_err()
                                || write_core_mem(
                                    &memory,
                                    &mut caller,
                                    out_len_ptr,
                                    &0u32.to_le_bytes(),
                                )
                                .is_err()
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
                                let mem_len = memory.data(&caller).len();
                                if core_mem_region_valid(mem_len, guest_ptr, resp_len_i32)
                                    && let Some(free_fn) = caller
                                        .get_export(SYMBOL_FREE)
                                        .and_then(|e| e.into_func())
                                        .and_then(|f| f.typed::<(i32, i32), ()>(&caller).ok())
                                {
                                    free_fn
                                        .call_async(&mut caller, (guest_ptr, resp_len_i32))
                                        .await?;
                                }
                                return Ok(CORE_STATUS_INVALID_ARG);
                            }
                            allocated_reply = Some((guest_ptr, resp_len_i32));
                        }
                    }

                    if let Some(publication) = pending_publication.0.take() {
                        let rejected = {
                            let mut guard = retained_ref.lock();
                            if guard.len() >= MAX_HOST_HANDLES_PER_PLUGIN {
                                Some(publication)
                            } else {
                                guard.push(publication);
                                None
                            }
                        };
                        if let Some(rejected_pub) = rejected {
                            let _ = rejected_pub.remove();
                            if let Some((guest_ptr, resp_len_i32)) = allocated_reply {
                                let mem_len = memory.data(&caller).len();
                                if core_mem_region_valid(mem_len, guest_ptr, resp_len_i32)
                                    && let Some(free_fn) = caller
                                        .get_export(SYMBOL_FREE)
                                        .and_then(|e| e.into_func())
                                        .and_then(|f| f.typed::<(i32, i32), ()>(&caller).ok())
                                {
                                    free_fn
                                        .call_async(&mut caller, (guest_ptr, resp_len_i32))
                                        .await?;
                                }
                            }
                            if (out_ptr_ptr as u32) != 0 && (out_len_ptr as u32) != 0 {
                                let _ = write_core_mem(
                                    &memory,
                                    &mut caller,
                                    out_ptr_ptr,
                                    &0u32.to_le_bytes(),
                                );
                                let _ = write_core_mem(
                                    &memory,
                                    &mut caller,
                                    out_len_ptr,
                                    &0u32.to_le_bytes(),
                                );
                            }
                            return Ok(STATUS_QUOTA_EXCEEDED as i32);
                        }
                    }
                    Ok(CORE_STATUS_OK)
                })
            },
        )
        .map_err(|e| WasmLoadError::Engine(format!("core wasm link failed: {e:#}")))?;
    Ok(Arc::new(linker))
}

struct CoreWasmActivationParams {
    engine: Arc<Engine>,
    core_linker: Arc<CoreLinker<CoreWasmStoreState>>,
    module: Arc<Module>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    authority: Arc<PluginAuthority>,
    config_bytes: Vec<u8>,
    core_live_slot: SharedCoreLiveSlot,
    retained: Arc<SyncMutex<Vec<MultiLaneServicePublication>>>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
    context: ForeignContext,
}

async fn activate_core_wasm_module(params: CoreWasmActivationParams) -> Result<(), WasmLoadError> {
    let CoreWasmActivationParams {
        engine,
        core_linker,
        module,
        live_stores,
        limits,
        metrics,
        authority,
        config_bytes,
        core_live_slot,
        retained,
        mirrored_epoch,
        soft_yield_ticks,
        execution_semaphore,
        context,
    } = params;

    let core_slot_id = Arc::as_ptr(&core_live_slot) as usize;
    let mut core_slot_guard = core_live_slot.lock().await;
    let exec_permit = Arc::clone(&execution_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| WasmLoadError::Engine("wasm execution semaphore closed".into()))?;
    live_stores.fetch_add(1, Ordering::AcqRel);
    struct DrainRetainedOnErr {
        retained: Arc<SyncMutex<Vec<MultiLaneServicePublication>>>,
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
        with_active_wasm_slot(
            core_slot_id,
            core_linker.instantiate_async(&mut store, &module),
        ),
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
    let service_dispatch = match instance.get_export(&mut store, SYMBOL_SERVICE_DISPATCH) {
        None => None,
        Some(wasmtime::Extern::Func(func)) => Some(
            func.typed::<(i32, i32, i32, i32, i32, i32, i32), i32>(&store)
                .map_err(|e| {
                    WasmLoadError::InvalidBinary(format!(
                        "Core Wasm `{SYMBOL_SERVICE_DISPATCH}` export has invalid signature: {e}"
                    ))
                })?,
        ),
        Some(_) => {
            return Err(WasmLoadError::InvalidBinary(format!(
                "Core Wasm `{SYMBOL_SERVICE_DISPATCH}` export is not a function"
            )));
        }
    };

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
            WasmLoadError::InvalidBinary(
                "Core Wasm `cordis_alloc` returned out-of-bounds ptr".into(),
            )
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
        let mem_len = memory.data(&store).len();
        if core_mem_region_valid(mem_len, cfg_ptr, cfg_len) {
            with_host_caller_authority(
                None,
                with_active_wasm_slot(
                    core_slot_id,
                    free.call_async(&mut store, (cfg_ptr, cfg_len)),
                ),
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
    hibernated_slots: Arc<AtomicUsize>,
    plugin_derived_context_count: Arc<AtomicUsize>,
    executor_derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    execution_semaphore: Arc<Semaphore>,
    component_slots: Arc<SyncMutex<WeakSlotList<AsyncSlotMutex<WasmSlotState>>>>,
    definition: WasmComponentDefinition,
    live_slot: SharedLiveSlot,
    core_live_slot: SharedCoreLiveSlot,
    core_retained: Arc<SyncMutex<Vec<MultiLaneServicePublication>>>,
    publications: Arc<SyncMutex<HashMap<u64, HostedServicePublication>>>,
    event_listeners: Arc<SyncMutex<HashMap<u64, HostedEventListener>>>,
    portable_observers: Arc<SyncMutex<HashMap<u64, HostedPortableObserver>>>,
    stream_registry: Arc<SyncMutex<Option<Arc<HostStreamRegistry>>>>,
    open_streams: Arc<SyncMutex<HashSet<u64>>>,
    in_transit_exports: Arc<SyncMutex<HashMap<u64, u64>>>,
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
        let hibernated_slots = Arc::clone(&self.hibernated_slots);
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
        let authority = Arc::clone(self.definition.authority());
        let host_env = self.definition.host_env.clone();
        let hibernatable = self.definition.hibernatable;
        let live_slot = Arc::clone(&self.live_slot);
        let core_live_slot = Arc::clone(&self.core_live_slot);
        let core_retained = Arc::clone(&self.core_retained);
        let publications = Arc::clone(&self.publications);
        let event_listeners = Arc::clone(&self.event_listeners);
        let portable_observers = Arc::clone(&self.portable_observers);
        let stream_registry_slot = Arc::clone(&self.stream_registry);
        let open_streams = Arc::clone(&self.open_streams);
        let in_transit_exports = Arc::clone(&self.in_transit_exports);
        let stream_cancel = Arc::clone(&self.stream_cancel);
        let stream_cancelled = Arc::clone(&self.stream_cancelled);

        Box::pin(async move {
            if let Some(err) = pooling_mem_err {
                return Err(err);
            }
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::serialized(),
                )
                .map_err(|err| WasmLoadError::Engine(err.to_string()))?;

            let component = match compiled {
                CompiledWasmArtifact::CoreModule(module) => {
                    return activate_core_wasm_module(CoreWasmActivationParams {
                        engine,
                        core_linker,
                        module,
                        live_stores,
                        limits,
                        metrics,
                        authority,
                        config_bytes,
                        core_live_slot,
                        retained: core_retained,
                        mirrored_epoch,
                        soft_yield_ticks,
                        execution_semaphore,
                        context,
                    })
                    .await;
                }
                CompiledWasmArtifact::Component(component) => component,
            };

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
                publications: Arc<SyncMutex<HashMap<u64, HostedServicePublication>>>,
                event_listeners: Arc<SyncMutex<HashMap<u64, HostedEventListener>>>,
                portable_observers: Arc<SyncMutex<HashMap<u64, HostedPortableObserver>>>,
                stream_registry: Arc<HostStreamRegistry>,
                open_streams: Arc<SyncMutex<HashSet<u64>>>,
                in_transit_exports: Arc<SyncMutex<HashMap<u64, u64>>>,
                stream_cancel: Arc<Notify>,
                stream_cancelled: Arc<AtomicBool>,
                armed: bool,
            }
            impl Drop for DrainComponentHandlesOnErr {
                fn drop(&mut self) {
                    if self.armed {
                        self.stream_cancelled.store(true, Ordering::Release);
                        self.stream_cancel.notify_waiters();
                        let streams: Vec<u64> = self.open_streams.lock().drain().collect();
                        for h in streams {
                            let _ = self.stream_registry.close(h);
                        }
                        let exports: Vec<(u64, u64)> =
                            self.in_transit_exports.lock().drain().collect();
                        for (rx, tok) in exports {
                            let _ = self.stream_registry.close_if_unclaimed(rx, tok);
                        }
                        let pubs: Vec<_> =
                            self.publications.lock().drain().map(|(_, p)| p).collect();
                        for p in pubs {
                            let _ = p.publication.remove();
                        }
                        let listeners: Vec<_> = self
                            .event_listeners
                            .lock()
                            .drain()
                            .map(|(_, r)| r)
                            .collect();
                        for r in listeners {
                            r.registration.remove();
                        }
                        let observers: Vec<_> = self
                            .portable_observers
                            .lock()
                            .drain()
                            .map(|(_, o)| o)
                            .collect();
                        for o in observers {
                            o.active.store(false, Ordering::Release);
                        }
                    }
                }
            }
            let mut drain_guard = DrainComponentHandlesOnErr {
                publications: Arc::clone(&publications),
                event_listeners: Arc::clone(&event_listeners),
                portable_observers: Arc::clone(&portable_observers),
                stream_registry: Arc::clone(&stream_registry),
                open_streams: Arc::clone(&open_streams),
                in_transit_exports: Arc::clone(&in_transit_exports),
                stream_cancel: Arc::clone(&stream_cancel),
                stream_cancelled: Arc::clone(&stream_cancelled),
                armed: true,
            };
            let codec_cache = Arc::new(PortableCodecCache::new());
            let next_handle_id = Arc::new(AtomicU64::new(1));
            let mut store = build_component_store(ComponentStoreParams {
                engine: &engine,
                generation_id,
                context: context.clone(),
                lifecycle_mode: StoreLifecycleMode::Active,
                live_slot: Arc::downgrade(&live_slot),
                codec_cache: Arc::clone(&codec_cache),
                next_handle_id: Arc::clone(&next_handle_id),
                publications: Arc::clone(&publications),
                event_listeners: Arc::clone(&event_listeners),
                portable_observers: Arc::clone(&portable_observers),
                stream_registry: Arc::clone(&stream_registry),
                open_streams: Arc::clone(&open_streams),
                in_transit_exports: Arc::clone(&in_transit_exports),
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
                with_active_wasm_slot(
                    slot_id,
                    component_linker.instantiate_async(&mut store, &component),
                ),
            )
            .await
            .map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "instantiate",
                    detail: format!("{e:#}"),
                }
            })?;

            let bindings = wit_bindings::Plugin::new(&mut store, &instance).map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "instantiate",
                    detail: format!("{e:#}"),
                }
            })?;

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
            if let Some(ref perms_json) = descriptor.permissions_json {
                validate_descriptor_permissions_json(
                    &store.data().authority,
                    Some(&store.data().metrics),
                    perms_json,
                )
                .map_err(|err| match err {
                    DescriptorPermissionError::Invalid(msg) => WasmLoadError::Engine(msg),
                    DescriptorPermissionError::Denied { name, scope } => {
                        WasmLoadError::CapabilityDenied { name, scope }
                    }
                })?;
            }

            let root_ctx_res = store
                .data_mut()
                .push_context(WasmContextResource {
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

            let hibernation_blueprint = if hibernatable {
                Some(Box::new(WasmHibernationBlueprint {
                    engine,
                    component,
                    component_linker,
                    generation_id,
                    context,
                    config_codec,
                    config_bytes: Arc::from(config_bytes),
                    live_slot: Arc::downgrade(&live_slot),
                    codec_cache,
                    next_handle_id,
                    publications,
                    event_listeners,
                    portable_observers,
                    stream_registry,
                    open_streams,
                    in_transit_exports,
                    stream_cancel,
                    stream_cancelled,
                    live_stores,
                    hibernated_slots,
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

            *live_slot_guard = WasmSlotState::Live(Box::new(WasmLiveStore {
                store,
                bindings,
                hibernation_blueprint,
                last_active: Instant::now(),
            }));
            drop(live_slot_guard);
            component_slots.lock().push(Arc::downgrade(&live_slot));
            drain_guard.armed = false;
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut cleanup_err = ExecutorCleanupError::empty();

            self.stream_cancelled.store(true, Ordering::Release);
            self.stream_cancel.notify_waiters();
            let stream_reg = self.stream_registry.lock().clone();
            if let Some(ref reg) = stream_reg {
                let streams_to_close: Vec<u64> = self.open_streams.lock().drain().collect();
                for handle in streams_to_close {
                    let _ = reg.close(handle);
                }
                let exports_to_close: Vec<(u64, u64)> =
                    self.in_transit_exports.lock().drain().collect();
                for (rx_handle, token) in exports_to_close {
                    let _ = reg.close_if_unclaimed(rx_handle, token);
                }
            }

            // Take Core Wasm live slot BEFORE draining `core_retained` (dropping
            // the slot lock immediately) so an in-flight Core Wasm call cannot
            // publish a late service after `core_retained` is drained.
            let core_live = {
                let mut guard = self.core_live_slot.lock().await;
                guard.take()
            };

            let slot_state = {
                let mut guard = self.live_slot.lock().await;
                std::mem::replace(&mut *guard, WasmSlotState::Closed)
            };

            let drain_all_handles = |cleanup_err: &mut ExecutorCleanupError| {
                if let Some(ref reg) = stream_reg {
                    let late_streams: Vec<u64> = self.open_streams.lock().drain().collect();
                    for handle in late_streams {
                        let _ = reg.close(handle);
                    }
                    let late_exports: Vec<(u64, u64)> =
                        self.in_transit_exports.lock().drain().collect();
                    for (rx_handle, token) in late_exports {
                        let _ = reg.close_if_unclaimed(rx_handle, token);
                    }
                }
                let pubs: Vec<_> = self.publications.lock().drain().map(|(_, p)| p).collect();
                for p in pubs {
                    if let Err(err) = p.publication.remove() {
                        cleanup_err.push("wasm.publication.remove", err.to_string());
                    }
                }
                let listeners: Vec<_> = self
                    .event_listeners
                    .lock()
                    .drain()
                    .map(|(_, r)| r)
                    .collect();
                for r in listeners {
                    r.registration.remove();
                }
                let observers: Vec<_> = self
                    .portable_observers
                    .lock()
                    .drain()
                    .map(|(_, o)| o)
                    .collect();
                for o in observers {
                    o.active.store(false, Ordering::Release);
                }
                let core_pubs = std::mem::take(&mut *self.core_retained.lock());
                for p in core_pubs {
                    if let Err(err) = p.remove() {
                        cleanup_err.push("core_wasm.publication.remove", err.to_string());
                    }
                }
            };

            drain_all_handles(&mut cleanup_err);

            if let WasmSlotState::Live(mut live) = slot_state {
                let slot_id = Arc::as_ptr(&self.live_slot) as usize;
                match Arc::clone(&self.execution_semaphore).acquire_owned().await {
                    Err(_) => {
                        cleanup_err
                            .push("wasm.dispose.semaphore", "wasm execution semaphore closed");
                    }
                    Ok(permit) => {
                        live.store.data_mut().active_exec_permit = Some(permit);
                        if let Err(err) = refill_store_quotas(
                            &mut live.store,
                            &self.limits,
                            &self.mirrored_epoch,
                            self.soft_yield_ticks,
                        ) {
                            live.store.data_mut().active_exec_permit = None;
                            cleanup_err.push("wasm.dispose.quota", err.to_string());
                        } else {
                            let res = with_host_caller_authority(
                                None,
                                with_active_wasm_slot(
                                    slot_id,
                                    live.bindings
                                        .cordis_plugin_guest()
                                        .call_dispose(&mut live.store, WitCloseReason::Dispose),
                                ),
                            )
                            .await;
                            live.store.data_mut().active_exec_permit = None;
                            match res {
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
                    }
                }
                drop(live);
                drain_all_handles(&mut cleanup_err);
            }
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
    wasm_digest: cordis_bundle::Sha256Digest,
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
        let key = cwasm_cache_key(engine, kind, wasm_digest);
        cache_dir.join(format!("{}.cwasm", hex_encode_32(&key)))
    });

    let mut read_rejected = false;
    if let (Some(cache_dir), Some(cache_path)) = (cwasm_cache_dir, cache_path.as_ref()) {
        match validate_cwasm_cache_dir_impl(cache_dir) {
            Ok(()) => match read_verified_cwasm_cache_file(cache_path) {
                CwasmReadOutcome::Verified(verified_bytes) => {
                    match deserialize(engine, &verified_bytes) {
                        Ok(artifact) => {
                            cwasm_stats.hits.fetch_add(1, Ordering::Relaxed);
                            return Ok(Arc::new(artifact));
                        }
                        Err(_) => {
                            cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                            read_rejected = true;
                        }
                    }
                }
                CwasmReadOutcome::NotFound => {
                    cwasm_stats.misses.fetch_add(1, Ordering::Relaxed);
                }
                CwasmReadOutcome::Rejected => {
                    cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                    read_rejected = true;
                }
            },
            Err(WasmLoadError::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                cwasm_stats.misses.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
                read_rejected = true;
            }
        }
    }

    let artifact = compile(engine, wasm_bytes)?;
    cwasm_stats.compiles.fetch_add(1, Ordering::Relaxed);

    if let (Some(cache_dir), Some(cache_path)) = (cwasm_cache_dir, cache_path.as_ref())
        && let Ok(serialized) = serialize(&artifact)
        && write_cwasm_atomic(cache_dir, cache_path, &serialized).is_err()
        && !read_rejected
    {
        cwasm_stats.rejections.fetch_add(1, Ordering::Relaxed);
    }

    Ok(Arc::new(artifact))
}

/// Executor hosting standard Wasm Components (`cordis:plugin@0.4.0`) and
/// C-symbol Core Wasm Modules (`c_abi_v1`), routing automatically by inspecting
/// the 8-byte Wasm binary header.
#[derive(Clone)]
pub struct WasmtimeExecutor {
    engine: Arc<Engine>,
    component_linker: Arc<Linker<WasmStoreState>>,
    core_linker: Arc<CoreLinker<CoreWasmStoreState>>,
    component_l1_cache: Arc<SyncMutex<WeakMapCache<cordis_bundle::FileStamp, Component>>>,
    module_l1_cache: Arc<SyncMutex<WeakMapCache<cordis_bundle::FileStamp, Module>>>,
    component_cache: Arc<SyncMutex<WeakMapCache<[u8; 32], Component>>>,
    module_cache: Arc<SyncMutex<WeakMapCache<[u8; 32], Module>>>,
    in_flight_compiles: InFlightCompileMap,
    cwasm_cache_dir: Option<PathBuf>,
    cwasm_stats: Arc<CwasmCacheStats>,
    live_stores: Arc<AtomicUsize>,
    hibernated_slots: Arc<AtomicUsize>,
    derived_context_count: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    mirrored_epoch: Arc<AtomicU64>,
    soft_yield_ticks: u64,
    _epoch_ticker: Arc<EpochTickerGuard>,
    execution_semaphore: Arc<Semaphore>,
    max_concurrent_executions: usize,
    component_slots: Arc<SyncMutex<WeakSlotList<AsyncSlotMutex<WasmSlotState>>>>,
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
        let engine =
            Arc::new(Engine::new(&config).map_err(|e| WasmLoadError::Engine(e.to_string()))?);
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
            component_l1_cache: Arc::new(SyncMutex::new(WeakMapCache::new())),
            module_l1_cache: Arc::new(SyncMutex::new(WeakMapCache::new())),
            component_cache: Arc::new(SyncMutex::new(WeakMapCache::new())),
            module_cache: Arc::new(SyncMutex::new(WeakMapCache::new())),
            in_flight_compiles: Arc::new(SyncMutex::new(HashMap::new())),
            cwasm_cache_dir: None,
            cwasm_stats: Arc::new(CwasmCacheStats::default()),
            live_stores: Arc::new(AtomicUsize::new(0)),
            hibernated_slots: Arc::new(AtomicUsize::new(0)),
            derived_context_count: Arc::new(AtomicUsize::new(0)),
            limits,
            metrics: Arc::new(ExecutorMetrics::new()),
            mirrored_epoch,
            soft_yield_ticks: DEFAULT_SOFT_YIELD_TICKS,
            _epoch_ticker: epoch_ticker,
            execution_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_EXECUTIONS)),
            max_concurrent_executions: DEFAULT_MAX_CONCURRENT_EXECUTIONS,
            component_slots: Arc::new(SyncMutex::new(WeakSlotList::new())),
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
        self.component_cache.lock().live_count()
    }

    /// Number of currently live, upgradeable deduplicated Core `Module` entries
    /// held in the content-hash `Weak<Module>` cache.
    pub fn cached_module_count(&self) -> usize {
        self.module_cache.lock().live_count()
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

    /// Total fresh Cranelift compilation passes executed by this executor.
    pub fn fresh_compile_count(&self) -> u64 {
        self.cwasm_stats.compiles.load(Ordering::Relaxed)
    }

    /// Access the underlying shared Wasmtime [`Engine`].
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Precompile (or retrieve from the content-hash `Weak<Component>` dedup
    /// cache or hardened `.cwasm` disk cache) a Wasm Component on a blocking
    /// thread pool worker with single-flight deduplication.
    pub async fn get_or_compile_component(
        &self,
        wasm_bytes: Arc<[u8]>,
    ) -> Result<Arc<Component>, WasmLoadError> {
        self.get_or_compile_component_with_disk_cache(None, wasm_bytes, None, true)
            .await
    }

    /// Compile or fetch a [`Component`] from the L1 (`FileStamp`) / L2 (`Sha256Digest`) caches
    /// for a [`WasmComponentDefinition`], bypassing the optional `.cwasm` disk cache.
    #[doc(hidden)]
    pub async fn get_or_compile_definition_component(
        &self,
        definition: &WasmComponentDefinition,
    ) -> Result<Arc<Component>, WasmLoadError> {
        self.get_or_compile_component_with_disk_cache(
            definition.file_stamp.as_ref(),
            Arc::clone(&definition.wasm_bytes),
            Some(&definition.content_digest),
            false,
        )
        .await
    }

    /// Compile or fetch a core [`Module`] from the L1 (`FileStamp`) / L2 (`Sha256Digest`) caches
    /// for a [`WasmComponentDefinition`], bypassing the optional `.cwasm` disk cache.
    #[doc(hidden)]
    pub async fn get_or_compile_definition_module(
        &self,
        definition: &WasmComponentDefinition,
    ) -> Result<Arc<Module>, WasmLoadError> {
        self.get_or_compile_module_with_disk_cache(
            definition.file_stamp.as_ref(),
            Arc::clone(&definition.wasm_bytes),
            Some(&definition.content_digest),
            false,
        )
        .await
    }

    async fn get_or_compile_component_with_disk_cache(
        &self,
        file_stamp: Option<&cordis_bundle::FileStamp>,
        wasm_bytes: Arc<[u8]>,
        lazy_digest: Option<&OnceLock<cordis_bundle::Sha256Digest>>,
        use_disk_cache: bool,
    ) -> Result<Arc<Component>, WasmLoadError> {
        // L1 FileStamp fast path: zero SHA-256 computation on warm file hit.
        // Drop L1 lock immediately before touching in_flight_compiles or L2.
        if let Some(stamp) = file_stamp
            && let Some(existing) = self.component_l1_cache.lock().get(stamp)
        {
            return Ok(existing);
        }
        let digest = match lazy_digest {
            Some(cell) => *cell.get_or_init(|| cordis_bundle::sha256_of(&wasm_bytes)),
            None => cordis_bundle::sha256_of(&wasm_bytes),
        };
        let hash = *digest.as_raw();
        let key: CompileKey = (WasmArtifactKind::Component, hash);
        loop {
            if let Some(existing) = self.component_cache.lock().get(&hash) {
                if let Some(stamp) = file_stamp {
                    self.component_l1_cache
                        .lock()
                        .insert(stamp.clone(), Arc::downgrade(&existing));
                }
                return Ok(existing);
            }
            enum FlightRole {
                Leader(InFlightCompileGuard),
                Waiter(Arc<InFlightCompileState>),
            }
            let role = {
                let mut flights = self.in_flight_compiles.lock();
                if let Some(existing) = self.component_cache.lock().get(&hash) {
                    if let Some(stamp) = file_stamp {
                        self.component_l1_cache
                            .lock()
                            .insert(stamp.clone(), Arc::downgrade(&existing));
                    }
                    return Ok(existing);
                }
                if let Some(in_flight) = flights.get(&key) {
                    FlightRole::Waiter(Arc::clone(in_flight))
                } else {
                    let state = Arc::new(InFlightCompileState {
                        done: SyncMutex::new(None),
                        notify: Notify::new(),
                    });
                    flights.insert(key, Arc::clone(&state));
                    FlightRole::Leader(InFlightCompileGuard {
                        map: Arc::clone(&self.in_flight_compiles),
                        key,
                        state,
                        committed: false,
                    })
                }
            };
            match role {
                FlightRole::Waiter(state) => {
                    let mut notified = std::pin::pin!(state.notify.notified());
                    notified.as_mut().enable();
                    if let Some(outcome) = state.done.lock().clone() {
                        return match outcome {
                            Ok(CompiledWasmArtifact::Component(c)) => {
                                if let Some(stamp) = file_stamp {
                                    self.component_l1_cache
                                        .lock()
                                        .insert(stamp.clone(), Arc::downgrade(&c));
                                }
                                Ok(c)
                            }
                            Ok(CompiledWasmArtifact::CoreModule(_)) => unreachable!(),
                            Err(err) => Err(err.into_load_error()),
                        };
                    }
                    notified.await;
                    if let Some(outcome) = state.done.lock().clone() {
                        return match outcome {
                            Ok(CompiledWasmArtifact::Component(c)) => {
                                if let Some(stamp) = file_stamp {
                                    self.component_l1_cache
                                        .lock()
                                        .insert(stamp.clone(), Arc::downgrade(&c));
                                }
                                Ok(c)
                            }
                            Ok(CompiledWasmArtifact::CoreModule(_)) => unreachable!(),
                            Err(err) => Err(err.into_load_error()),
                        };
                    }
                }
                FlightRole::Leader(guard) => {
                    let engine = Arc::clone(&self.engine);
                    let bytes = Arc::clone(&wasm_bytes);
                    let cache_dir = use_disk_cache
                        .then(|| self.cwasm_cache_dir.clone())
                        .flatten();
                    let stats = Arc::clone(&self.cwasm_stats);
                    let join_res = tokio::task::spawn_blocking(move || {
                        load_or_compile_artifact_sync(
                            &engine,
                            WasmArtifactKind::Component,
                            digest,
                            &bytes,
                            cache_dir.as_deref(),
                            &stats,
                            ArtifactCodecFns {
                                deserialize: |eng, b| unsafe { Component::deserialize(eng, b) },
                                compile: |eng, b| {
                                    Component::new(eng, b)
                                        .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))
                                },
                                serialize: Component::serialize,
                            },
                        )
                    })
                    .await;
                    let result = match join_res {
                        Ok(Ok(compiled)) => {
                            let canonical = {
                                let mut cache = self.component_cache.lock();
                                let canonical = if let Some(existing) = cache.get(&hash) {
                                    existing
                                } else {
                                    cache.insert(hash, Arc::downgrade(&compiled));
                                    compiled
                                };
                                if let Some(stamp) = file_stamp {
                                    self.component_l1_cache
                                        .lock()
                                        .insert(stamp.clone(), Arc::downgrade(&canonical));
                                }
                                canonical
                            };
                            guard.finish(Ok(CompiledWasmArtifact::Component(Arc::clone(
                                &canonical,
                            ))));
                            Ok(canonical)
                        }
                        Ok(Err(err)) => {
                            guard.finish(Err(SharedCompileError::from_load_error(&err)));
                            Err(err)
                        }
                        Err(join_err) => {
                            let err = WasmLoadError::Engine(format!(
                                "wasm precompile task failed: {join_err}"
                            ));
                            guard.finish(Err(SharedCompileError::from_load_error(&err)));
                            Err(err)
                        }
                    };
                    return result;
                }
            }
        }
    }

    /// Precompile (or retrieve from the content-hash `Weak<Module>` dedup
    /// cache or hardened `.cwasm` disk cache) a Core Wasm Module on a blocking
    /// thread pool worker with single-flight deduplication.
    pub async fn get_or_compile_module(
        &self,
        wasm_bytes: Arc<[u8]>,
    ) -> Result<Arc<Module>, WasmLoadError> {
        self.get_or_compile_module_with_disk_cache(None, wasm_bytes, None, true)
            .await
    }

    async fn get_or_compile_module_with_disk_cache(
        &self,
        file_stamp: Option<&cordis_bundle::FileStamp>,
        wasm_bytes: Arc<[u8]>,
        lazy_digest: Option<&OnceLock<cordis_bundle::Sha256Digest>>,
        use_disk_cache: bool,
    ) -> Result<Arc<Module>, WasmLoadError> {
        if let Some(stamp) = file_stamp
            && let Some(existing) = self.module_l1_cache.lock().get(stamp)
        {
            return Ok(existing);
        }
        let digest = match lazy_digest {
            Some(cell) => *cell.get_or_init(|| cordis_bundle::sha256_of(&wasm_bytes)),
            None => cordis_bundle::sha256_of(&wasm_bytes),
        };
        let hash = *digest.as_raw();
        let key: CompileKey = (WasmArtifactKind::CoreModule, hash);
        loop {
            if let Some(existing) = self.module_cache.lock().get(&hash) {
                if let Some(stamp) = file_stamp {
                    self.module_l1_cache
                        .lock()
                        .insert(stamp.clone(), Arc::downgrade(&existing));
                }
                return Ok(existing);
            }
            enum FlightRole {
                Leader(InFlightCompileGuard),
                Waiter(Arc<InFlightCompileState>),
            }
            let role = {
                let mut flights = self.in_flight_compiles.lock();
                if let Some(existing) = self.module_cache.lock().get(&hash) {
                    if let Some(stamp) = file_stamp {
                        self.module_l1_cache
                            .lock()
                            .insert(stamp.clone(), Arc::downgrade(&existing));
                    }
                    return Ok(existing);
                }
                if let Some(in_flight) = flights.get(&key) {
                    FlightRole::Waiter(Arc::clone(in_flight))
                } else {
                    let state = Arc::new(InFlightCompileState {
                        done: SyncMutex::new(None),
                        notify: Notify::new(),
                    });
                    flights.insert(key, Arc::clone(&state));
                    FlightRole::Leader(InFlightCompileGuard {
                        map: Arc::clone(&self.in_flight_compiles),
                        key,
                        state,
                        committed: false,
                    })
                }
            };
            match role {
                FlightRole::Waiter(state) => {
                    let mut notified = std::pin::pin!(state.notify.notified());
                    notified.as_mut().enable();
                    if let Some(outcome) = state.done.lock().clone() {
                        return match outcome {
                            Ok(CompiledWasmArtifact::CoreModule(m)) => {
                                if let Some(stamp) = file_stamp {
                                    self.module_l1_cache
                                        .lock()
                                        .insert(stamp.clone(), Arc::downgrade(&m));
                                }
                                Ok(m)
                            }
                            Ok(CompiledWasmArtifact::Component(_)) => unreachable!(),
                            Err(err) => Err(err.into_load_error()),
                        };
                    }
                    notified.await;
                    if let Some(outcome) = state.done.lock().clone() {
                        return match outcome {
                            Ok(CompiledWasmArtifact::CoreModule(m)) => {
                                if let Some(stamp) = file_stamp {
                                    self.module_l1_cache
                                        .lock()
                                        .insert(stamp.clone(), Arc::downgrade(&m));
                                }
                                Ok(m)
                            }
                            Ok(CompiledWasmArtifact::Component(_)) => unreachable!(),
                            Err(err) => Err(err.into_load_error()),
                        };
                    }
                }
                FlightRole::Leader(guard) => {
                    let engine = Arc::clone(&self.engine);
                    let bytes = Arc::clone(&wasm_bytes);
                    let cache_dir = use_disk_cache
                        .then(|| self.cwasm_cache_dir.clone())
                        .flatten();
                    let stats = Arc::clone(&self.cwasm_stats);
                    let join_res = tokio::task::spawn_blocking(move || {
                        load_or_compile_artifact_sync(
                            &engine,
                            WasmArtifactKind::CoreModule,
                            digest,
                            &bytes,
                            cache_dir.as_deref(),
                            &stats,
                            ArtifactCodecFns {
                                deserialize: |eng, b| unsafe { Module::deserialize(eng, b) },
                                compile: |eng, b| {
                                    Module::new(eng, b).map_err(|e| {
                                        WasmLoadError::InvalidBinary(format!(
                                            "core wasm compile failed: {e:#}"
                                        ))
                                    })
                                },
                                serialize: Module::serialize,
                            },
                        )
                    })
                    .await;
                    let result = match join_res {
                        Ok(Ok(compiled)) => {
                            let canonical = {
                                let mut cache = self.module_cache.lock();
                                let canonical = if let Some(existing) = cache.get(&hash) {
                                    existing
                                } else {
                                    cache.insert(hash, Arc::downgrade(&compiled));
                                    compiled
                                };
                                if let Some(stamp) = file_stamp {
                                    self.module_l1_cache
                                        .lock()
                                        .insert(stamp.clone(), Arc::downgrade(&canonical));
                                }
                                canonical
                            };
                            guard.finish(Ok(CompiledWasmArtifact::CoreModule(Arc::clone(
                                &canonical,
                            ))));
                            Ok(canonical)
                        }
                        Ok(Err(err)) => {
                            guard.finish(Err(SharedCompileError::from_load_error(&err)));
                            Err(err)
                        }
                        Err(join_err) => {
                            let err = WasmLoadError::Engine(format!(
                                "core wasm precompile task failed: {join_err}"
                            ));
                            guard.finish(Err(SharedCompileError::from_load_error(&err)));
                            Err(err)
                        }
                    };
                    return result;
                }
            }
        }
    }

    /// Evict idle `Store`s for plugins that explicitly opted into hibernation
    /// (`hibernatable = true`), skipping plugins with open streams or
    /// in-transit exported stream receivers.
    pub async fn hibernate_idle_plugins(&self, min_idle: Duration) -> usize {
        let slots = self.component_slots.lock().upgrade_all();
        let mut evicted = 0usize;
        for slot in slots {
            let Some(mut state) = slot.try_lock() else {
                continue;
            };
            if let WasmSlotState::Live(ref mut live) = *state
                && live.last_active.elapsed() >= min_idle
                && live.hibernation_blueprint.as_ref().is_some_and(|bp| {
                    bp.open_streams.lock().is_empty() && bp.in_transit_exports.lock().is_empty()
                })
                && let Some(bp) = live.hibernation_blueprint.take()
            {
                bp.codec_cache.clear();
                live.store.data_mut().lifecycle_mode = StoreLifecycleMode::Hibernating;
                *state = WasmSlotState::Hibernated(HibernatedSlot::enter(
                    bp,
                    Arc::clone(&self.hibernated_slots),
                ));
                evicted += 1;
            }
        }
        evicted
    }

    /// Number of active component plugins currently in the hibernated state
    /// (zero resident `Store`, lock-free `O(1)` read).
    pub fn hibernated_plugin_count(&self) -> usize {
        self.hibernated_slots.load(Ordering::Acquire)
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
        let detected = detect_wasm_artifact_kind(&config.wasm_bytes)?;
        if detected != config.artifact_kind {
            return Err(WasmLoadError::Engine(format!(
                "wasm artifact kind mismatch: detected {detected:?}, configured {:?}",
                config.artifact_kind
            )));
        }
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
                            definition.file_stamp.as_ref(),
                            Arc::clone(&definition.wasm_bytes),
                            Some(&definition.content_digest),
                            use_disk_cache,
                        )
                        .await?,
                ),
                WasmArtifactKind::CoreModule => CompiledWasmArtifact::CoreModule(
                    executor
                        .get_or_compile_module_with_disk_cache(
                            definition.file_stamp.as_ref(),
                            Arc::clone(&definition.wasm_bytes),
                            Some(&definition.content_digest),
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
                hibernated_slots: Arc::clone(&executor.hibernated_slots),
                plugin_derived_context_count: Arc::new(AtomicUsize::new(0)),
                executor_derived_context_count: Arc::clone(&executor.derived_context_count),
                limits: executor.limits.clone(),
                metrics: Arc::clone(&executor.metrics),
                mirrored_epoch: Arc::clone(&executor.mirrored_epoch),
                soft_yield_ticks: executor.soft_yield_ticks,
                execution_semaphore: Arc::clone(&executor.execution_semaphore),
                component_slots: Arc::clone(&executor.component_slots),
                definition,
                live_slot: Arc::new(AsyncSlotMutex::new(WasmSlotState::Closed)),
                core_live_slot: Arc::new(AsyncSlotMutex::new(None)),
                core_retained: Arc::new(SyncMutex::new(Vec::new())),
                publications: Arc::new(SyncMutex::new(HashMap::new())),
                event_listeners: Arc::new(SyncMutex::new(HashMap::new())),
                portable_observers: Arc::new(SyncMutex::new(HashMap::new())),
                stream_registry: Arc::new(SyncMutex::new(None)),
                open_streams: Arc::new(SyncMutex::new(HashSet::new())),
                in_transit_exports: Arc::new(SyncMutex::new(HashMap::new())),
                stream_cancel: Arc::new(Notify::new()),
                stream_cancelled: Arc::new(AtomicBool::new(false)),
            })
        })
    }
}

#[cfg(test)]
mod cwasm_cache_dir_tests {
    use super::*;
    #[cfg(not(miri))]
    use crate::test_harness::{self as harness, cordis_test};

    struct CapExec(Arc<SyncMutex<Option<ForeignContext>>>);
    struct CapInst(Arc<SyncMutex<Option<ForeignContext>>>);
    impl cordis_foreign::PluginExecutor for CapExec {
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
        ) -> cordis_foreign::ExecutorFuture<'_, Result<CapInst, Self::Error>> {
            let s = Arc::clone(&self.0);
            Box::pin(async move { Ok(CapInst(s)) })
        }
    }
    impl cordis_foreign::ForeignInstance for CapInst {
        type Error = std::convert::Infallible;
        fn activate(
            &mut self,
            ctx: ForeignContext,
        ) -> cordis_foreign::ExecutorFuture<'_, Result<(), Self::Error>> {
            *self.0.lock() = Some(ctx);
            Box::pin(async { Ok(()) })
        }
        fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn cwasm_cache_dir_creates_missing_private_dir_and_rejects_symlinks_or_world_writable() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "cwasm_cache_dir_creates_missing_private_dir_and_rejects_symlinks_or_world_writable",
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let fresh = tmp.path().join("auto_cwasm_cache");
        assert!(std::fs::symlink_metadata(&fresh).is_err());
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
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture(
            "wasm_max_memory_bounds_and_host_context_permission_methods_hold",
        );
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
                    core_magic.clone(),
                )
                .expect("from_bytes")
                .with_max_memory_bytes(max_mem),
            )
            .is_ok()
        );
        assert!(
            exec.prepare(
                WasmComponentDefinition::from_bytes(
                    "test.mem.over",
                    "test.mem.over",
                    core_magic.clone(),
                )
                .expect("from_bytes")
                .with_max_memory_bytes(max_mem + 1),
            )
            .is_err()
        );
        let mut mismatched = WasmComponentDefinition::from_bytes(
            "test.kind.mismatch",
            "test.kind.mismatch",
            core_magic,
        )
        .expect("from_bytes");
        mismatched.artifact_kind = WasmArtifactKind::Component;
        assert!(exec.prepare(mismatched).is_err());

        block_on_std(async {
            let root = cordis_core::Context::new();
            let cap_slot = Arc::new(SyncMutex::new(None));
            let plugin = cordis_foreign::ForeignPlugin::new(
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
                    lifecycle_mode: StoreLifecycleMode::Active,
                    live_slot: Weak::new(),
                    codec_cache: Arc::new(PortableCodecCache::new()),
                    next_handle_id: Arc::new(AtomicU64::new(1)),
                    publications: Arc::new(SyncMutex::new(HashMap::new())),
                    event_listeners: Arc::new(SyncMutex::new(HashMap::new())),
                    portable_observers: Arc::new(SyncMutex::new(HashMap::new())),
                    stream_registry: Arc::clone(&stream_reg),
                    open_streams: Arc::new(SyncMutex::new(HashSet::new())),
                    in_transit_exports: Arc::new(SyncMutex::new(HashMap::new())),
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
            let caller_auth = make_auth("test.caller", &["demo:allowed"], None);
            ok_store.data_mut().active_caller = Some(cordis_permissions::CallerContext {
                plugin_id: caller_auth.plugin_id().to_owned(),
                checker: caller_auth,
            });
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

            // 1. prepare_event_envelope codec negotiation and passthrough invariants.
            let raw_cbor_opaque = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(CodecId::Cbor),
                bytes: WireBytes::Owned(Arc::new(vec![0xff])),
                origin_tag: None,
            };
            let env_empty_pref =
                prepare_event_envelope("ev.cbor".to_owned(), &raw_cbor_opaque, &[])
                    .expect("empty preferred_codecs passes incoming payload without transcoding");
            assert_eq!(env_empty_pref.codec, WitCodec::Cbor);
            assert_eq!(env_empty_pref.payload, vec![0xff]);
            let env_match_pref =
                prepare_event_envelope("ev.cbor".to_owned(), &raw_cbor_opaque, &[CodecId::Cbor])
                    .expect(
                        "matching preferred_codecs passes incoming payload without transcoding",
                    );
            assert_eq!(env_match_pref.codec, WitCodec::Cbor);
            assert_eq!(env_match_pref.payload, vec![0xff]);
            let env_mismatch_err =
                prepare_event_envelope("ev.cbor".to_owned(), &raw_cbor_opaque, &[CodecId::Json])
                    .expect_err("mismatched preferred_codecs must reject with CodecUnsupported");
            assert!(
                env_mismatch_err
                    .to_string()
                    .contains(AbiStatusCode::CodecUnsupported.default_code())
            );

            // 2. wit_host::HostContext::query_event returns Some(envelope) from live responder.
            let resp_reg = fctx
                .on_wire_with(
                    "wasm.unit.query",
                    cordis_core::event::WireCodecMask::from_bits(1),
                    cordis_core::event::responder(|_ctx, payload: OpaqueWirePayload| async move {
                        Ok::<_, std::convert::Infallible>(Some(payload))
                    }),
                    cordis_core::event::ListenerOptions::default(),
                )
                .expect("register unit wire responder");
            let mut query_store = build_state(make_auth(
                "test.wasm.query",
                &["event:query:wasm.unit.query"],
                None,
            ));
            let query_ctx_rep = query_store
                .data_mut()
                .push_context(WasmContextResource {
                    realm_key: 0,
                    context: fctx.clone(),
                    is_root: true,
                    plugin_derived_context_count: Arc::new(AtomicUsize::new(0)),
                    executor_derived_context_count: Arc::new(AtomicUsize::new(0)),
                    codec_cache: Arc::new(PortableCodecCache::new()),
                })
                .expect("push query root context")
                .rep();
            let q_ans = wit_host::HostContext::query_event(
                query_store.data_mut(),
                Resource::new_own(query_ctx_rep),
                "wasm.unit.query".to_owned(),
                None,
                WitCodec::Json,
                br#"{"ans":9}"#.to_vec(),
                None,
            )
            .await
            .expect("wasmtime result")
            .expect("query_event ok")
            .expect("query_event returned Some");
            assert_eq!(q_ans.payload, br#"{"ans":9}"#);
            resp_reg.remove();

            // 3. free_core_buffers returns false on clean free and true when guest cordis_free traps.
            {
                let trap_bytes = wat::parse_str(
                    r#"
                    (module
                        (memory (export "memory") 1)
                        (func (export "cordis_alloc") (param i32) (result i32) (i32.const 16))
                        (func (export "cordis_free") (param i32 i32)
                            (if (i32.eq (local.get 0) (i32.const 99))
                                (then (unreachable))
                            )
                        )
                    )
                    "#,
                )
                .expect("parse trap_mod wat");
                let trap_mod = Module::new(&exec.engine, &trap_bytes).expect("compile trap_mod");
                let live_stores_cnt = Arc::new(AtomicUsize::new(1));
                let mirrored_ep = Arc::new(AtomicU64::new(0));
                let mut core_store = Store::new(
                    &exec.engine,
                    CoreWasmStoreState {
                        context: fctx.clone(),
                        authority: make_auth("test.core.free", &[], None),
                        retained: Arc::new(SyncMutex::new(Vec::new())),
                        live_slot: Weak::new(),
                        live_stores: Arc::clone(&live_stores_cnt),
                        limits: exec.limits.clone(),
                        metrics: Arc::new(ExecutorMetrics::new()),
                        store_limits: build_store_limits(&exec.limits),
                        mirrored_epoch: Arc::clone(&mirrored_ep),
                        soft_yield_ticks: 10,
                        hard_deadline_epoch: u64::MAX,
                        execution_semaphore: Arc::new(Semaphore::new(2)),
                        active_exec_permit: None,
                    },
                );
                install_dual_threshold_epoch_callback(&mut core_store, Arc::clone(&mirrored_ep));
                apply_store_quotas(&mut core_store, &exec.limits, &mirrored_ep, 10)
                    .expect("apply core_store quotas");
                let core_inst = wasmtime::Instance::new_async(&mut core_store, &trap_mod, &[])
                    .await
                    .expect("instantiate trap_mod");
                let memory = core_inst.get_memory(&mut core_store, "memory").unwrap();
                let alloc = core_inst
                    .get_typed_func::<i32, i32>(&mut core_store, SYMBOL_ALLOC)
                    .unwrap();
                let free = core_inst
                    .get_typed_func::<(i32, i32), ()>(&mut core_store, SYMBOL_FREE)
                    .unwrap();
                let mut core_live = CoreWasmLiveStore {
                    store: core_store,
                    memory,
                    alloc,
                    free,
                    service_dispatch: None,
                };
                assert!(!free_core_buffers(&mut core_live, &[(16, 4)]).await);
                assert!(free_core_buffers(&mut core_live, &[(99, 4)]).await);
            }

            handle.dispose().await.unwrap();
        });
    }

    #[cfg(not(miri))]
    cordis_test! {
        async fn activate_error_drains_partial_component_publications() {
            let exec = WasmtimeExecutor::new().expect("new executor");
            let root = cordis_core::Context::new();
            let fail_slot = Arc::new(SyncMutex::new(None));
            let fail_plug = cordis_foreign::ForeignPlugin::new(
                "test.wasm.fail_cap",
                Arc::new(CapExec(Arc::clone(&fail_slot))),
            );
            let fail_in = cordis_core::Plugin::prepare(&fail_plug, ()).unwrap();
            let fail_handle = root
                .spawn(cordis_core::PreparedPlugin::from_input(fail_plug, fail_in))
                .await
                .expect("spawn fail_cap");
            let fctx_fail = fail_slot.lock().take().expect("captured fctx_fail");

            let fail_comp_wat = r#"
(component
  (import "cordis:plugin/types@0.3.0" (instance $types
    (type $d-codec (enum "json" "cbor" "rkyv" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-status-code (enum
      "ok" "invalid-arg" "not-found" "permission-denied" "timeout" "cancelled"
      "backpressure-full" "quota-exceeded" "draining" "internal" "abi-mismatch"
      "unavailable" "codec-unsupported" "polled-after-completion" "codec-changed"
    ))
    (export "status-code" (type $i-status-code (eq $d-status-code)))
    (type $d-event-role (enum "observer" "responder" "mapper" "around"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "status" $i-status-code) (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "inject" (list string))
      (field "permissions-json" string)
      (field "locales" string)
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))
  (alias export $types "codec" (type $t-codec))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))
  (import "cordis:plugin/host@0.3.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))
    (export "registration" (type $h-reg (sub resource)))
    (export "context" (type $h-ctx (sub resource)))
    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" u64)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
  ))
  (alias export $host "context" (type $t-ctx))
  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (global.get $bump))
      (global.set $bump (i32.add (local.get $ptr) (i32.and (i32.add (local.get 3) (i32.const 7)) (i32.const -8))))
      (local.get $ptr)
    )
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))
  (alias export $host "[method]context.provide-service" (func $f_provide))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $host_provide (param i32 i32 i32 i64 i32 i32 i32 i32)))
    (data (i32.const 0) "fail.comp")
    (data (i32.const 20) "FailComp")
    (data (i32.const 40) "0.3.0")
    (data (i32.const 120) "fail.svc1")
    (data (i32.const 160) "\00")
    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 9))
      (i32.store (i32.const 608) (i32.const 20))
      (i32.store (i32.const 612) (i32.const 8))
      (i32.store (i32.const 616) (i32.const 40))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 160))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.store (i32.const 632) (i32.const 0))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.store (i32.const 640) (i32.const 0))
      (i32.store (i32.const 644) (i32.const 0))
      (i32.store (i32.const 648) (i32.const 0))
      (i32.store (i32.const 652) (i32.const 0))
      (i32.const 600)
    )
    (func (export "activate") (param $ctx i32) (param i32 i32 i32) (result i32)
      (call $host_provide
        (local.get $ctx)
        (i32.const 120) (i32.const 9)
        (i64.const 0)
        (i32.const 160) (i32.const 1)
        (i32.const 1)
        (i32.const 800))
      (unreachable)
    )
    (func (export "invoke-service") (param i32 i32 i32 i32 i32 i32) (result i32) (unreachable))
    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32) (result i32) (unreachable))
    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )
  )
  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance (export "provide-service" (func $c_provide))))
  ))
  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )
  (instance $guest_export
    (export "context" (type $t-ctx))
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.3.0" (instance $guest_export))
)
"#;
            let fail_bytes = wat::parse_str(fail_comp_wat).expect("parse fail_comp_wat");
            let mut fail_def =
                WasmComponentDefinition::from_bytes("fail.comp", "FailComp", fail_bytes)
                    .unwrap()
                    .with_authority(make_auth(
                        "fail.comp",
                        &["service:provide:fail.svc1"],
                        None,
                    ));
            fail_def.cache_compiled_module = Some(false);
            let mut fail_inst = cordis_foreign::PluginExecutor::instantiate(&exec, fail_def)
                .await
                .expect("instantiate fail_comp");
            let act_res =
                cordis_foreign::ForeignInstance::activate(&mut fail_inst, fctx_fail.clone()).await;
            assert!(act_res.is_err());
            assert!(
                fctx_fail
                    .try_portable(
                        &ServiceName::new("fail.svc1"),
                        &default_portable_contract("fail.svc1").unwrap(),
                    )
                    .is_err(),
                "DrainComponentHandlesOnErr::drop must withdraw partial publications on activate error"
            );
            drop(fail_inst);
            fail_handle.dispose().await.unwrap();
        }
    }
}
