//! Wasmtime Component Model plugin executor (`cordis:plugin@0.2.0`).
//!
//! Instantiates a fresh Wasmtime [`Store`] per Cordis Fiber generation,
//! enforces explicit host capability grants, negotiates multi-codec
//! `Portable` Services (`rkyv`, `CBOR`, `JSON`), bridges scoped Events, and
//! guarantees zero leaked Stores on trap, cancellation, or disposal.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use cordis_core::event::{
    DispatchError, ListenerOptions, OpaqueWirePayload, QueryOutcome, Routing, WireBytes, mapper,
    observer, responder,
};
use cordis_core::service::{PortableContract, PortableServiceFailure, ServiceName};
use cordis_core::{InjectSpec, Plugin, PreparedChange, PreparedPlugin};
use cordis_permissions::PermissionChecker;
use parking_lot::Mutex as SyncMutex;
use thiserror::Error;
// Wasmtime `Store` async invocations require holding exclusive store access across `.await`.
#[allow(clippy::disallowed_types)]
use tokio::sync::Mutex as AsyncMutex;
use cordis_plugin_abi::c_abi_v1::{
    CODEC_MASK_POLYGLOT, ERR_CODE_EVENT_CODEC_CHANGED, HANDLE_KIND_SCOPE,
    HANDLE_KIND_SERVICE_REALM, OP_CALL_SERVICE, OP_EMIT_EVENT, OP_PROVIDE_SERVICE,
    STATUS_INTERNAL_ERROR, STATUS_INVALID_ARGUMENT, STATUS_OK, STATUS_UNAVAILABLE, SYMBOL_ALLOC,
    SYMBOL_ENTRY, SYMBOL_FREE, SYMBOL_HOST_CALL, SYMBOL_SERVICE_DISPATCH,
};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{
    Caller, Config, Engine, Linker as CoreLinker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc,
};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::c_abi_executor::{codec_id_to_c_tag, dispatch_c_abi_host_op_async};
use crate::sandbox::{ExecutorMetrics, WasmResourceLimits};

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
    ServiceEnvelope as WitServiceEnvelope,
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

struct WasmLiveStore {
    store: Store<WasmStoreState>,
    bindings: wit_bindings::Plugin,
}

#[allow(clippy::disallowed_types)]
type SharedLiveSlot = Arc<AsyncMutex<Option<WasmLiveStore>>>;

/// Cancellation-safe RAII guard around an async Wasm store lock: if the host
/// future is cancelled/dropped mid-guest-call before `disarm()` is invoked,
/// the Store is immediately cleared (`*guard = None`) so zero Stores remain
/// poisoned or leaked.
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

fn apply_store_quotas<T>(
    store: &mut Store<T>,
    limits: &WasmResourceLimits,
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
    if let Some(ticks) = limits.epoch_deadline_ticks {
        store.set_epoch_deadline(ticks);
    }
    Ok(())
}

fn refill_store_quotas<T>(store: &mut Store<T>, limits: &WasmResourceLimits) {
    if let Some(fuel) = limits.fuel_budget {
        let _ = store.set_fuel(fuel);
    } else if limits.fuel_async_yield_interval.is_some() {
        let _ = store.set_fuel(u64::MAX);
    }
    if let Some(ticks) = limits.epoch_deadline_ticks {
        store.set_epoch_deadline(ticks);
    }
}

struct WasmStoreState {
    generation_id: u64,
    context: ForeignContext,
    grants: Vec<WasmCapabilityGrant>,
    #[allow(clippy::disallowed_types)]
    live_slot: Weak<AsyncMutex<Option<WasmLiveStore>>>,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    next_listener_id: AtomicU32,
    codec_cache: Arc<PortableCodecCache>,
    next_handle_id: AtomicU64,
    realm_handles: SyncMutex<HashMap<u64, cordis_core::ServiceRealm>>,
    scope_handles: SyncMutex<HashMap<u64, cordis_core::event::Scope>>,
    derived_contexts: SyncMutex<HashMap<u64, ForeignContext>>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    store_limits: StoreLimits,
    wasi_ctx: WasiCtx,
    resource_table: ResourceTable,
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

impl Drop for WasmStoreState {
    fn drop(&mut self) {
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
        service_name: String,
        contract_id: String,
        codecs: Vec<WitCodec>,
        callback_id: u32,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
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

        let publication = provide_codec_service(
            &self.context,
            ServiceName::new(service_name),
            contract,
            codec_set,
            move |request: CodecRequest| {
                let live_slot = live_slot.clone();
                let limits = limits.clone();
                let metrics = Arc::clone(&metrics);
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
                    let mut slot_guard = WasmSlotCancelGuard::new(slot.lock().await);
                    let Some(live) = slot_guard.guard.as_mut() else {
                        slot_guard.disarm();
                        metrics.record_error();
                        return Err(PortableServiceFailure {
                            code: "cordis/stale-generation".into(),
                            message: "wasm store is no longer live".into(),
                            receipt: None,
                        });
                    };
                    refill_store_quotas(&mut live.store, &limits);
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
                            *slot_guard.guard = None;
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
                self.retained.lock().push(Box::new(pub_guard));
                Ok(Ok(()))
            }
            Err(err) => Ok(Err(plugin_err(
                "cordis/service-provide-failed",
                err.to_string(),
            ))),
        }
    }

    async fn negotiate_service_codec(
        &mut self,
        service_name: String,
        contract_id: String,
        preferred_codecs: Vec<WitCodec>,
    ) -> wasmtime::Result<Result<WitCodec, WitPluginError>> {
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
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
            .get_or_bind(0, &self.context, &name, &contract, &consumer_codecs)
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
        service_name: String,
        contract_id: String,
        codec: WitCodec,
        method: String,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<WitServiceEnvelope, WitPluginError>> {
        if let Err(err) = self.require_capability("service:call", &service_name) {
            return Ok(Err(err));
        }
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
                0,
                &self.context,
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
        event_name: String,
        role: WitEventRole,
        codecs: Vec<WitCodec>,
        callback_id: u32,
        global: bool,
    ) -> wasmtime::Result<Result<u32, WitPluginError>> {
        if let Err(err) = self.require_capability("event:subscribe", &event_name) {
            return Ok(Err(err));
        }
        if self.context.validate().is_err() {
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
        let target_name = event_name.clone();
        let opts = if global {
            ListenerOptions::default().global()
        } else {
            ListenerOptions::default()
        };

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
                        let mut slot_guard = WasmSlotCancelGuard::new(slot.lock().await);
                        let Some(live) = slot_guard.guard.as_mut() else {
                            slot_guard.disarm();
                            return Ok(());
                        };
                        refill_store_quotas(&mut live.store, &limits);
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
                                *slot_guard.guard = None;
                                slot_guard.disarm();
                                Err(WasmEventError(trap.to_string()))
                            }
                        }
                    }
                });
                self.context
                    .on_wire_with(event_name, codec_mask, listener, opts)
                    .map(|r| Box::new(RetainedListener(Some(r))) as Box<dyn Any + Send + Sync>)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Responder => {
                let listener = responder(move |_ctx, payload: OpaqueWirePayload| {
                    let live_slot = live_slot.clone();
                    let limits = limits.clone();
                    let metrics = Arc::clone(&metrics);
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
                        let mut slot_guard = WasmSlotCancelGuard::new(slot.lock().await);
                        let Some(live) = slot_guard.guard.as_mut() else {
                            slot_guard.disarm();
                            return Ok(None);
                        };
                        refill_store_quotas(&mut live.store, &limits);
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
                                *slot_guard.guard = None;
                                slot_guard.disarm();
                                Err(WasmEventError(trap.to_string()))
                            }
                        }
                    }
                });
                self.context
                    .on_wire_with(event_name, codec_mask, listener, opts)
                    .map(|r| Box::new(RetainedListener(Some(r))) as Box<dyn Any + Send + Sync>)
                    .map_err(|e| e.to_string())
            }
            WitEventRole::Mapper => {
                let listener = mapper(move |_ctx, payload: OpaqueWirePayload| {
                    let live_slot = live_slot.clone();
                    let limits = limits.clone();
                    let metrics = Arc::clone(&metrics);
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
                        let mut slot_guard = WasmSlotCancelGuard::new(slot.lock().await);
                        let Some(live) = slot_guard.guard.as_mut() else {
                            slot_guard.disarm();
                            return Ok(payload);
                        };
                        refill_store_quotas(&mut live.store, &limits);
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
                                *slot_guard.guard = None;
                                slot_guard.disarm();
                                Err(WasmEventError(trap.to_string()))
                            }
                        }
                    }
                });
                self.context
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
        event_name: String,
        codec: WitCodec,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<(), WitPluginError>> {
        if let Err(err) = self.require_capability("event:emit", &event_name) {
            return Ok(Err(err));
        }
        if self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let Ok(scope) = self.context.event_scope() else {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        };
        let dual_codec = wit_codec_to_dual(codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec.to_bit(),
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag: None,
        };
        match self
            .context
            .emit_wire(event_name, Routing::Scoped(scope), wire_payload)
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
        event_name: String,
        codec: WitCodec,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<Option<WitEventEnvelope>, WitPluginError>> {
        if let Err(err) = self.require_capability("event:query", &event_name) {
            return Ok(Err(err));
        }
        if self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let Ok(scope) = self.context.event_scope() else {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        };
        let dual_codec = wit_codec_to_dual(codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec.to_bit(),
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag: None,
        };
        match self
            .context
            .query_wire(event_name.clone(), Routing::Scoped(scope), wire_payload)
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
        event_name: String,
        codec: WitCodec,
        payload: Vec<u8>,
    ) -> wasmtime::Result<Result<WitEventEnvelope, WitPluginError>> {
        if let Err(err) = self.require_capability("event:waterfall", &event_name) {
            return Ok(Err(err));
        }
        if self.context.validate().is_err() {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        }
        let Ok(scope) = self.context.event_scope() else {
            return Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            )));
        };
        let dual_codec = wit_codec_to_dual(codec);
        let wire_payload = OpaqueWirePayload {
            codec: dual_codec.to_bit(),
            bytes: WireBytes::Shared(Arc::from(payload)),
            origin_tag: None,
        };
        match self
            .context
            .waterfall_wire(
                event_name.clone(),
                Routing::Scoped(scope),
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
        service_name: String,
    ) -> wasmtime::Result<Result<u64, WitPluginError>> {
        match self
            .context
            .with_isolated_service(ServiceName::new(service_name))
        {
            Ok(derived) => {
                let id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
                self.derived_contexts.lock().insert(id, derived);
                Ok(Ok(id))
            }
            Err(_) => Ok(Err(plugin_err(
                "cordis/stale-generation",
                "plugin generation is closed",
            ))),
        }
    }

    async fn with_service_realms(
        &mut self,
        mappings: Vec<WitRealmMapping>,
    ) -> wasmtime::Result<Result<u64, WitPluginError>> {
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
        match self.context.with_service_realms(resolved) {
            Ok(Ok(derived)) => {
                let id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
                self.derived_contexts.lock().insert(id, derived);
                Ok(Ok(id))
            }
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

    async fn scope(&mut self) -> wasmtime::Result<Result<u64, WitPluginError>> {
        match self.context.scope() {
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

    async fn with_child_scope(&mut self) -> wasmtime::Result<Result<u64, WitPluginError>> {
        match self.context.with_child_scope() {
            Ok(derived) => {
                let id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
                self.derived_contexts.lock().insert(id, derived);
                Ok(Ok(id))
            }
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
            _ => {
                self.derived_contexts.lock().remove(&handle_id);
            }
        }
        Ok(())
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

#[allow(clippy::too_many_arguments)]
async fn activate_core_wasm_module(
    engine: Arc<Engine>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    wasm_bytes: Arc<[u8]>,
    grants: Vec<WasmCapabilityGrant>,
    config_bytes: Vec<u8>,
    core_live_slot: SharedCoreLiveSlot,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
    context: ForeignContext,
) -> Result<(), WasmLoadError> {
    let module = Module::new(&engine, &wasm_bytes)
        .map_err(|e| WasmLoadError::InvalidBinary(format!("core wasm compile failed: {e:#}")))?;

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

    let mut linker: CoreLinker<CoreWasmStoreState> = CoreLinker::new(&engine);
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
                                        refill_store_quotas(&mut live.store, &limits_for_svc);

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
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.store_limits);
    apply_store_quotas(&mut store, &limits)?;

    let instance = linker
        .instantiate_async(&mut store, &module)
        .await
        .map_err(|e| {
            metrics.record_trap();
            WasmLoadError::Trap {
                phase: "instantiate",
                detail: e.to_string(),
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
                    detail: e.to_string(),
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
                detail: e.to_string(),
            }
        })?;

    if cfg_len > 0 {
        with_active_wasm_slot(core_slot_id, free.call_async(&mut store, (cfg_ptr, cfg_len)))
            .await
            .map_err(|e| {
                metrics.record_trap();
                WasmLoadError::Trap {
                    phase: "cordis_free",
                    detail: e.to_string(),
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
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
    definition: WasmComponentDefinition,
    live_slot: SharedLiveSlot,
    core_live_slot: SharedCoreLiveSlot,
    retained: Arc<SyncMutex<Vec<Box<dyn Any + Send + Sync>>>>,
}

impl ForeignInstance for WasmComponentInstance {
    type Error = WasmLoadError;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Self::Error>> {
        let engine = Arc::clone(&self.engine);
        let live_stores = Arc::clone(&self.live_stores);
        let limits = self.limits.clone();
        let metrics = Arc::clone(&self.metrics);
        let wasm_bytes = Arc::clone(&self.definition.wasm_bytes);
        let artifact_kind = self.definition.artifact_kind;
        let grants = self.definition.granted_capabilities.clone();
        let config_codec = self.definition.config_codec;
        let config_bytes = self.definition.config_bytes.clone();
        let permission_checker = self.definition.permission_checker.clone();
        let host_env = self.definition.host_env.clone();
        let live_slot = Arc::clone(&self.live_slot);
        let core_live_slot = Arc::clone(&self.core_live_slot);
        let retained = Arc::clone(&self.retained);

        Box::pin(async move {
            let _ = context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::serialized(),
            );

            if artifact_kind == WasmArtifactKind::CoreModule {
                return activate_core_wasm_module(
                    engine,
                    live_stores,
                    limits,
                    metrics,
                    wasm_bytes,
                    grants,
                    config_bytes,
                    core_live_slot,
                    retained,
                    context,
                )
                .await;
            }

            let component = Component::new(&engine, &wasm_bytes)
                .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))?;

            let mut linker: Linker<WasmStoreState> = Linker::new(&engine);
            wasmtime_wasi::p2::add_to_linker_async(&mut linker)
                .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))?;
            wit_host::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
                .map_err(|e| WasmLoadError::Engine(format!("{e:#}")))?;

            let wasi_ctx = match permission_checker {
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
            let state = WasmStoreState {
                generation_id,
                context,
                grants: grants.clone(),
                live_slot: Arc::downgrade(&live_slot),
                retained,
                next_listener_id: AtomicU32::new(0),
                codec_cache: Arc::new(PortableCodecCache::new()),
                next_handle_id: AtomicU64::new(1),
                realm_handles: SyncMutex::new(HashMap::new()),
                scope_handles: SyncMutex::new(HashMap::new()),
                derived_contexts: SyncMutex::new(HashMap::new()),
                live_stores,
                limits: limits.clone(),
                metrics: Arc::clone(&metrics),
                store_limits: build_store_limits(&limits),
                wasi_ctx,
                resource_table: ResourceTable::new(),
            };
            let mut store = Store::new(&engine, state);
            store.limiter(|s| &mut s.store_limits);
            apply_store_quotas(&mut store, &limits)?;

            let bindings = wit_bindings::Plugin::instantiate_async(&mut store, &component, &linker)
                .await
                .map_err(|e| {
                    metrics.record_trap();
                    WasmLoadError::Trap {
                        phase: "instantiate",
                        detail: e.to_string(),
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
                        detail: e.to_string(),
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
            //    Activation-phase publication contract: services and listeners
            //    registered during `activate()` are registered on the host
            //    immediately, while the live Wasm `Store` is published into
            //    `live_slot` only after `activate()` returns `Ok(())`.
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
                        detail: trap.to_string(),
                    });
                }
            }

            *live_slot.lock().await = Some(WasmLiveStore { store, bindings });
            drain_guard.armed = false;
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            let drained = std::mem::take(&mut *self.retained.lock());
            drop(drained);
            let live = {
                let mut guard = self.live_slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = live {
                refill_store_quotas(&mut live.store, &self.limits);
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

/// Executor hosting standard Wasm Components (`cordis:plugin@0.2.0`) and
/// C-symbol Core Wasm Modules (`c_abi_v1`), routing automatically by inspecting
/// the 8-byte Wasm binary header.
#[derive(Clone)]
pub struct WasmtimeExecutor {
    engine: Arc<Engine>,
    live_stores: Arc<AtomicUsize>,
    limits: WasmResourceLimits,
    metrics: Arc<ExecutorMetrics>,
}

impl WasmtimeExecutor {
    /// Construct a new [`WasmtimeExecutor`] with async Component Model support
    /// and default [`WasmResourceLimits`].
    pub fn new() -> Result<Self, WasmLoadError> {
        Self::with_limits(WasmResourceLimits::default())
    }

    /// Construct a new [`WasmtimeExecutor`] enforcing explicit
    /// [`WasmResourceLimits`] (memory ceiling, fuel budget, async yield
    /// interval, and epoch interruption).
    pub fn with_limits(limits: WasmResourceLimits) -> Result<Self, WasmLoadError> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        if limits.fuel_budget.is_some() || limits.fuel_async_yield_interval.is_some() {
            config.consume_fuel(true);
        }
        if limits.epoch_deadline_ticks.is_some() {
            config.epoch_interruption(true);
        }
        let engine = Engine::new(&config).map_err(|e| WasmLoadError::Engine(e.to_string()))?;
        Ok(Self {
            engine: Arc::new(engine),
            live_stores: Arc::new(AtomicUsize::new(0)),
            limits,
            metrics: Arc::new(ExecutorMetrics::new()),
        })
    }

    /// Returns the configured [`WasmResourceLimits`].
    pub fn limits(&self) -> &WasmResourceLimits {
        &self.limits
    }

    /// Returns the shared lock-free [`ExecutorMetrics`] counters.
    pub fn metrics(&self) -> &Arc<ExecutorMetrics> {
        &self.metrics
    }

    /// Advances the Wasmtime engine epoch by 1 tick for cooperative timeout
    /// interruption.
    pub fn increment_epoch(&self) {
        self.engine.increment_epoch();
    }

    /// Number of currently live Wasmtime [`Store`] instances across all active
    /// generations. Drops to `0` once all generations have been disposed,
    /// cancelled, or trapped.
    pub fn live_store_count(&self) -> usize {
        self.live_stores.load(Ordering::Acquire)
    }

    /// Access the underlying shared Wasmtime [`Engine`].
    pub fn engine(&self) -> &Engine {
        &self.engine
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
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let engine = Arc::clone(&self.engine);
        let live_stores = Arc::clone(&self.live_stores);
        let limits = self.limits.clone();
        let metrics = Arc::clone(&self.metrics);
        Box::pin(async move {
            Ok(WasmComponentInstance {
                engine,
                live_stores,
                limits,
                metrics,
                definition,
                #[allow(clippy::disallowed_types)]
                live_slot: Arc::new(AsyncMutex::new(None)),
                #[allow(clippy::disallowed_types)]
                core_live_slot: Arc::new(AsyncMutex::new(None)),
                retained: Arc::new(SyncMutex::new(Vec::new())),
            })
        })
    }
}
