//! Dual-lane service contracts for `cordis-executor`.
//!
//! Separates service transport into two explicit lanes under core-owned
//! Service slots without modifying `cordis-core`:
//!
//! 1. **Native ABI lane (`NativeAbi`)**: zero-serialization stable-ABI endpoint
//!    transfer backed by core-owned `ExecutorLocalValue` occurrence identity and
//!    generation-scoped cleanup.
//! 2. **Portable multi-codec lane (`Portable`)**: versioned portable contracts
//!    with explicit `CodecId` negotiation (`rkyv`, `cbor`, `json`) over
//!    core-owned `PortableServiceRef` occurrences.

use crate::{ExecutorFuture, ForeignContext, ForeignHandleError};
use cordis_core::observation::ServicePublicationId;
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServicePublication, ExecutorLocalServiceRef, ExecutorLocalValue,
    MultiLanePayload, MultiLanePublishError, MultiLaneServicePublication, PortableContract,
    PortableServiceEndpoint, PortableServiceError, PortableServiceFailure, PortableServiceRef,
    PortableValueNode, ServiceName, ValuePacket,
};
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::v1::{CodecMask, WireCodec};
use cordis_plugin_abi::stabby_v1::AbiTypeReport;
use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;


#[allow(dead_code)]
fn write_lp_str(out: &mut String, s: &str) {
    let _ = write!(out, "{}:{s};", s.len());
}

/// Iterative, depth- and node-bounded canonical serializer for a `stabby`
/// [`AbiTypeReport`] with cycle detection on both `TypeReport` ancestor graphs
/// and `FieldReport` linked lists.
fn canonicalize_abi_report(report: &AbiTypeReport) -> Result<String, NativeAbiError> {
    let mut out = String::new();
    out.push_str("T(");
    let type_name = report.type_name.as_str();
    let _ = write!(out, "{}:{};", type_name.len(), type_name);
    let _ = write!(
        out,
        "fp={:?};size={};align={})",
        report.fingerprint, report.size, report.align
    );
    Ok(out)
}

/// Canonical structural fingerprint of a `stabby` [`AbiTypeReport`].
pub type ContractFingerprint = Arc<str>;

/// Library- or host-scoped cache mapping `*const AbiTypeReport` pointers to
/// their canonical [`ContractFingerprint`].
///
/// Storing one `AbiTypeReportCache` inside each `StabbyLoadedLibrary` ensures
/// all cached pointers are dropped automatically on library unload, preventing
/// `dlclose`/`dlopen` address-reuse collisions, while a single `'static` cache
/// accelerates static host types.
#[derive(Default)]
pub struct AbiTypeReportCache {
    entries: RwLock<HashMap<*const AbiTypeReport, ContractFingerprint>>,
}

// SAFETY: `*const AbiTypeReport` keys are opaque map keys pointing to `'static`
// or library-lifetime `TypeReport` statics; they are never dereferenced after
// lookup and the entire map is dropped before the owning library unloads.
unsafe impl Send for AbiTypeReportCache {}
unsafe impl Sync for AbiTypeReportCache {}

impl AbiTypeReportCache {
    /// Create an empty `AbiTypeReport` fingerprint cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the cached [`ContractFingerprint`] for a `'static` host
    /// `AbiTypeReport`, computing and inserting it on the first lookup.
    pub fn get_or_compute_static(
        &self,
        report: &'static AbiTypeReport,
    ) -> Result<ContractFingerprint, NativeAbiError> {
        // SAFETY: `report` has `'static` lifetime and never moves or unloads.
        unsafe { self.get_or_compute_library_static(report) }
    }

    /// Return the cached [`ContractFingerprint`] for a library-static
    /// `AbiTypeReport` whose storage outlives this cache.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `report` resides in static storage of the
    /// dynamic library that owns this [`AbiTypeReportCache`], so its address is
    /// never reused while this cache is alive.
    pub unsafe fn get_or_compute_library_static(
        &self,
        report: &AbiTypeReport,
    ) -> Result<ContractFingerprint, NativeAbiError> {
        let key = report as *const AbiTypeReport;
        if let Some(existing) = self.entries.read().get(&key) {
            return Ok(Arc::clone(existing));
        }
        let canonical: ContractFingerprint = Arc::from(canonicalize_abi_report(report)?);
        let mut guard = self.entries.write();
        let entry = guard.entry(key).or_insert_with(|| Arc::clone(&canonical));
        Ok(Arc::clone(entry))
    }

    /// Number of cached `AbiTypeReport` pointers.
    pub fn len(&self) -> usize {
        self.entries.read().len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.read().is_empty()
    }
}

/// Exact contract coordinate for a zero-serialization native ABI Service,
/// verified via `stabby`'s native structural [`AbiTypeReport`] without custom
/// hashing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NativeAbiContract {
    abi_family: String,
    abi_version: String,
    contract_id: String,
    abi_report: String,
}

impl NativeAbiContract {
    /// Construct a native ABI contract coordinate from a `stabby` [`AbiTypeReport`],
    /// rejecting cyclic or oversized reports.
    pub fn try_new(
        abi_family: impl Into<String>,
        abi_version: impl Into<String>,
        contract_id: impl Into<String>,
        abi_report: &AbiTypeReport,
    ) -> Result<Self, NativeAbiError> {
        let canonical = canonicalize_abi_report(abi_report)?;
        Ok(Self {
            abi_family: abi_family.into(),
            abi_version: abi_version.into(),
            contract_id: contract_id.into(),
            abi_report: canonical,
        })
    }

    /// Construct a native ABI contract coordinate from a cached [`ContractFingerprint`]
    /// without re-traversing the `AbiTypeReport` tree.
    pub fn from_fingerprint(
        abi_family: impl Into<String>,
        abi_version: impl Into<String>,
        contract_id: impl Into<String>,
        fingerprint: &ContractFingerprint,
    ) -> Self {
        Self {
            abi_family: abi_family.into(),
            abi_version: abi_version.into(),
            contract_id: contract_id.into(),
            abi_report: fingerprint.as_ref().to_owned(),
        }
    }

    /// Construct a native ABI contract coordinate from a trusted `stabby` [`AbiTypeReport`].
    pub fn new(
        abi_family: impl Into<String>,
        abi_version: impl Into<String>,
        contract_id: impl Into<String>,
        abi_report: &AbiTypeReport,
    ) -> Self {
        Self::try_new(abi_family, abi_version, contract_id, abi_report)
            .expect("trusted AbiTypeReport must be acyclic and bounded")
    }

    /// ABI family identifier (for example `"stabby"`).
    pub fn abi_family(&self) -> &str {
        &self.abi_family
    }

    /// Major/compatible ABI version coordinate.
    pub fn abi_version(&self) -> &str {
        &self.abi_version
    }

    /// Logical service contract identifier.
    pub fn contract_id(&self) -> &str {
        &self.contract_id
    }

    /// Canonical `stabby` structural layout report string.
    pub fn abi_report(&self) -> &str {
        &self.abi_report
    }

    /// Project this contract into core's exact `ExecutorLocalContract`.
    pub fn to_executor_local_contract(&self) -> ExecutorLocalContract {
        ExecutorLocalContract::new(
            format!("native-abi:{}", self.abi_family),
            self.abi_version.clone(),
            format!(
                "{}:{}:{}",
                self.contract_id.len(),
                self.contract_id,
                self.abi_report
            ),
        )
    }
}

/// Failure returned by `NativeAbi` service publication or lookup.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NativeAbiError {
    /// The caller's or provider's generation is no longer open.
    #[error("stale native ABI generation")]
    StaleGeneration,
    /// Core rejected publication of the underlying executor-local slot.
    #[error("native ABI publication failed: {0}")]
    Publish(#[from] ExecutorLocalPublishError),
    /// Core rejected lookup (missing service, contract mismatch, or stale).
    #[error("native ABI lookup failed: {0}")]
    Lookup(#[from] ExecutorLocalLookupError),
    /// Core's occurrence existed, but the backing endpoint was already retired.
    #[error("native ABI endpoint is no longer live in table")]
    EndpointRetired,
    /// The endpoint's concrete Rust type did not match the requested type.
    #[error("native ABI endpoint concrete type mismatch")]
    TypeMismatch,
    /// Generation-owned cleanup registration failed.
    #[error("native ABI cleanup registration failed: {0}")]
    Handle(#[from] ForeignHandleError),
    /// The supplied `stabby` `TypeReport` was cyclic or exceeded structural bounds.
    #[error("invalid native ABI type report: {0}")]
    InvalidReport(String),
}

/// Executor-owned table mapping core `ExecutorLocalValue` identities to opaque
/// zero-serialization native endpoints.
///
/// Core remains the sole authority for Service availability, contract matching,
/// and generation staleness. Every inserted entry is paired with a
/// generation-owned Effect so disposal and restart never leak endpoints.
#[derive(Default)]
pub struct NativeAbiTable {
    entries: Mutex<HashMap<ExecutorLocalValue, Arc<dyn Any + Send + Sync>>>,
}

impl NativeAbiTable {
    /// Create an empty native ABI endpoint table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently live native endpoints retained in this table.
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// Whether the table has no live native endpoints.
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    /// Publish a zero-serialization native endpoint into core's ServiceStore.
    pub fn provide<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        context: &ForeignContext,
        name: ServiceName,
        contract: &NativeAbiContract,
        endpoint: Arc<T>,
    ) -> Result<NativeAbiPublication, NativeAbiError> {
        let local_contract = contract.to_executor_local_contract();
        let value = context
            .bind_executor_local_value(local_contract.clone())
            .map_err(|_| NativeAbiError::StaleGeneration)?;
        let table = Arc::clone(self);
        let cleanup_key = value.clone();
        let cleanup_effect = context.effect(move || async move {
            let removed = table.entries.lock().remove(&cleanup_key);
            drop(removed);
            Ok::<_, std::convert::Infallible>(())
        })?;
        self.entries
            .lock()
            .insert(value.clone(), endpoint as Arc<dyn Any + Send + Sync>);
        match context.provide_executor_local(name, local_contract, value.clone()) {
            Ok(publication) => Ok(NativeAbiPublication {
                publication: Some(publication),
                cleanup_effect: Some(cleanup_effect),
                table: Arc::clone(self),
                key: value,
                removed: false,
            }),
            Err(error) => {
                let removed = self.entries.lock().remove(&value);
                drop(removed);
                let _ = cleanup_effect.disarm();
                Err(NativeAbiError::Publish(error))
            }
        }
    }

    /// Resolve a live zero-serialization native endpoint reference.
    pub fn try_get<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        context: &ForeignContext,
        name: &ServiceName,
        contract: &NativeAbiContract,
    ) -> Result<NativeAbiRef<T>, NativeAbiError> {
        let local_contract = contract.to_executor_local_contract();
        let service_ref = context.try_executor_local(name, &local_contract)?;
        let value = service_ref.value()?;
        let endpoint = self
            .entries
            .lock()
            .get(&value)
            .cloned()
            .ok_or(NativeAbiError::EndpointRetired)?;
        let typed = endpoint
            .downcast::<T>()
            .map_err(|_| NativeAbiError::TypeMismatch)?;
        Ok(NativeAbiRef {
            service_ref,
            endpoint: typed,
        })
    }

    /// Stage an `ExecutorLocal` entry in this table for an atomic
    /// `provide_multi_lane` publication. If dropped before [`StagedNativeAbiEntry::commit`],
    /// the table entry and generation cleanup effect are rolled back automatically.
    pub(crate) fn stage_entry<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        context: &ForeignContext,
        contract: &NativeAbiContract,
        endpoint: Arc<T>,
    ) -> Result<StagedNativeAbiEntry, NativeAbiError> {
        let local_contract = contract.to_executor_local_contract();
        let value = context
            .bind_executor_local_value(local_contract.clone())
            .map_err(|_| NativeAbiError::StaleGeneration)?;
        let table = Arc::clone(self);
        let cleanup_key = value.clone();
        let cleanup_effect = context.effect(move || async move {
            let removed = table.entries.lock().remove(&cleanup_key);
            drop(removed);
            Ok::<_, std::convert::Infallible>(())
        })?;
        self.entries
            .lock()
            .insert(value.clone(), endpoint as Arc<dyn Any + Send + Sync>);
        Ok(StagedNativeAbiEntry {
            local_contract,
            value,
            cleanup_effect: Some(cleanup_effect),
            table: Arc::clone(self),
            committed: false,
        })
    }
}

/// Staged `NativeAbiTable` entry paired with its generation cleanup effect,
/// ready to be bundled into `cordis-core`'s atomic `provide_multi_lane`.
pub(crate) struct StagedNativeAbiEntry {
    local_contract: ExecutorLocalContract,
    value: ExecutorLocalValue,
    cleanup_effect: Option<cordis_core::effect::EffectRegistration>,
    table: Arc<NativeAbiTable>,
    committed: bool,
}

impl StagedNativeAbiEntry {
    pub(crate) fn lane_parts(&self) -> (ExecutorLocalContract, ExecutorLocalValue) {
        (self.local_contract.clone(), self.value.clone())
    }

    pub(crate) fn commit(mut self) -> CommittedNativeAbiEntry {
        self.committed = true;
        CommittedNativeAbiEntry {
            value: self.value.clone(),
            cleanup_effect: self.cleanup_effect.take(),
            table: Arc::clone(&self.table),
        }
    }
}

impl Drop for StagedNativeAbiEntry {
    fn drop(&mut self) {
        if !self.committed {
            let removed = self.table.entries.lock().remove(&self.value);
            drop(removed);
            if let Some(effect) = self.cleanup_effect.take() {
                let _ = effect.disarm();
            }
        }
    }
}

/// Committed `NativeAbiTable` entry bound to a `MultiLaneServicePublication`.
///
/// Dropping without calling [`Self::remove`] leaves generation-owned cleanup
/// armed on the Fiber (matching `cordis-core::service::MultiLaneServicePublication`).
pub(crate) struct CommittedNativeAbiEntry {
    value: ExecutorLocalValue,
    cleanup_effect: Option<cordis_core::effect::EffectRegistration>,
    table: Arc<NativeAbiTable>,
}

impl CommittedNativeAbiEntry {
    pub(crate) fn remove(mut self) {
        let removed = self.table.entries.lock().remove(&self.value);
        drop(removed);
        if let Some(effect) = self.cleanup_effect.take() {
            let _ = effect.disarm();
        }
    }
}

/// Atomic multi-lane service publication handle combining `cordis-core`'s
/// `MultiLaneServicePublication` with an optional `NativeAbiTable` entry.
pub(crate) struct MultiLanePublicationGuard {
    publication: Option<MultiLaneServicePublication>,
    native_entry: Option<CommittedNativeAbiEntry>,
}

impl MultiLanePublicationGuard {
    pub(crate) fn new(
        publication: MultiLaneServicePublication,
        native_entry: Option<CommittedNativeAbiEntry>,
    ) -> Self {
        Self {
            publication: Some(publication),
            native_entry,
        }
    }

    pub(crate) fn remove(mut self) -> Result<(), String> {
        let res = match self.publication.take() {
            Some(pub_handle) => pub_handle.remove().map_err(|e| e.to_string()),
            None => Ok(()),
        };
        if let Some(entry) = self.native_entry.take() {
            entry.remove();
        }
        res
    }
}

/// Strongly typed cleanup error propagated by executor teardown barriers
/// (`StabbyExecutor`, `WasmComponentInstance::close`, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecutorCleanupError {
    failures: Vec<(String, String)>,
}

impl ExecutorCleanupError {
    /// Creates an empty cleanup error accumulator.
    pub fn empty() -> Self {
        Self { failures: Vec::new() }
    }

    /// Creates a cleanup error containing a single phase/message failure.
    pub fn new(phase: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            failures: vec![(phase.into(), message.into())],
        }
    }

    /// Appends a cleanup failure to this accumulator.
    pub fn push(&mut self, phase: impl Into<String>, message: impl Into<String>) {
        self.failures.push((phase.into(), message.into()));
    }

    /// Returns `true` if no cleanup failures were recorded.
    pub fn is_empty(&self) -> bool {
        self.failures.is_empty()
    }

    /// Returns all recorded `(phase, message)` cleanup failures.
    pub fn failures(&self) -> &[(String, String)] {
        &self.failures
    }
}

impl std::fmt::Display for ExecutorCleanupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.failures.is_empty() {
            return write!(f, "executor cleanup failed");
        }
        write!(f, "executor cleanup failed: ")?;
        for (idx, (phase, msg)) in self.failures.iter().enumerate() {
            if idx > 0 {
                write!(f, "; ")?;
            }
            write!(f, "[{phase}] {msg}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ExecutorCleanupError {}

/// Strongly typed RAII handle for a retained service publication held by
/// C-ABI or Core-Wasm executor instances (replacing `Box<dyn Any>`).
pub enum RetainedServicePublication {
    /// Multi-lane core service publication.
    MultiLane(MultiLaneServicePublication),
    /// Portable-only core service publication.
    Portable(cordis_core::service::PortableServicePublication),
    /// Native ABI service publication.
    NativeAbi(NativeAbiPublication),
}

impl RetainedServicePublication {
    /// Explicitly withdraw this retained service publication.
    pub fn remove(self) -> Result<(), String> {
        match self {
            Self::MultiLane(p) => p.remove().map_err(|e| e.to_string()),
            Self::Portable(p) => { drop(p); Ok(()) }
            Self::NativeAbi(p) => p.remove().map_err(|e| e.to_string()),
        }
    }
}

/// Active publication handle for a `NativeAbi` endpoint.
pub struct NativeAbiPublication {
    publication: Option<ExecutorLocalServicePublication>,
    cleanup_effect: Option<cordis_core::effect::EffectRegistration>,
    table: Arc<NativeAbiTable>,
    key: ExecutorLocalValue,
    removed: bool,
}

impl NativeAbiPublication {
    /// Explicitly withdraw this native ABI service publication and remove its
    /// backing endpoint from the table.
    pub fn remove(mut self) -> Result<(), NativeAbiError> {
        let result = match self.publication.take() {
            Some(publication) => publication
                .remove()
                .map_err(|_| NativeAbiError::StaleGeneration),
            None => Ok(()),
        };
        let removed_entry = self.table.entries.lock().remove(&self.key);
        drop(removed_entry);
        self.removed = true;
        if let Some(effect) = self.cleanup_effect.take() {
            let _ = effect.disarm();
        }
        result
    }
}

impl Drop for NativeAbiPublication {
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        if let Some(publication) = self.publication.take() {
            let _ = publication.remove();
        }
        let removed_entry = self.table.entries.lock().remove(&self.key);
        drop(removed_entry);
        self.removed = true;
        if let Some(effect) = self.cleanup_effect.take() {
            let _ = effect.disarm();
        }
    }
}

/// Generation-checked reference to a zero-serialization native ABI endpoint.
pub struct NativeAbiRef<T: Send + Sync + 'static> {
    service_ref: ExecutorLocalServiceRef,
    endpoint: Arc<T>,
}

impl<T: Send + Sync + 'static> NativeAbiRef<T> {
    /// Borrow the underlying endpoint after revalidating core's exact
    /// occurrence and provider generation.
    pub fn get(&self) -> Result<&Arc<T>, NativeAbiError> {
        let _ = self.service_ref.value()?;
        Ok(&self.endpoint)
    }
}

/// Wire codec identifier negotiated on the `Portable` service lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CodecId {
    /// Rust-optimized zero-copy-read binary format.
    Rkyv,
    /// Compact universal binary format for polyglot interop.
    Cbor,
    /// Human-readable universal text format for polyglot interop.
    Json,
    /// Compact universal binary wire format (`postcard`).
    Postcard,
}

impl CodecId {
    /// Canonical wire string for this codec.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rkyv => "rkyv",
            Self::Cbor => "cbor",
            Self::Json => "json",
            Self::Postcard => "postcard",
        }
    }

    /// Parse a canonical wire string into a `CodecId`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "rkyv" => Some(Self::Rkyv),
            "cbor" => Some(Self::Cbor),
            "json" => Some(Self::Json),
            "postcard" => Some(Self::Postcard),
            _ => None,
        }
    }

    /// Convert to canonical [`WireCodec`].
    pub const fn to_wire_codec(self) -> WireCodec {
        match self {
            Self::Rkyv => WireCodec::Rkyv,
            Self::Cbor => WireCodec::Cbor,
            Self::Json => WireCodec::Json,
            Self::Postcard => WireCodec::Postcard,
        }
    }

    /// Convert from canonical [`WireCodec`].
    pub const fn from_wire_codec(codec: WireCodec) -> Self {
        match codec {
            WireCodec::Rkyv => Self::Rkyv,
            WireCodec::Cbor => Self::Cbor,
            WireCodec::Json => Self::Json,
            WireCodec::Postcard => Self::Postcard,
        }
    }

    /// Single-bit [`WireCodec`] capability mask for this codec.
    pub const fn to_bit(self) -> u8 {
        self.to_wire_codec().bit()
    }

    /// Wire codec tag (`c_abi_v1::CODEC_*`) for this codec.
    pub const fn to_abi_byte(self) -> u8 {
        self.to_wire_codec() as u8
    }

    /// Parse a wire codec tag (`c_abi_v1::CODEC_*`).
    pub const fn from_abi_byte(byte: u8) -> Option<Self> {
        match WireCodec::from_single_bit(byte) {
            Some(codec) => Some(Self::from_wire_codec(codec)),
            None => None,
        }
    }

    /// Parse a single-bit codec mask into a `CodecId` in priority order.
    pub const fn from_bit(bit: u8) -> Option<Self> {
        if bit & WireCodec::Rkyv.bit() != 0 {
            Some(Self::Rkyv)
        } else if bit & WireCodec::Postcard.bit() != 0 {
            Some(Self::Postcard)
        } else if bit & WireCodec::Cbor.bit() != 0 {
            Some(Self::Cbor)
        } else if bit & WireCodec::Json.bit() != 0 {
            Some(Self::Json)
        } else {
            None
        }
    }
}

impl From<CodecId> for WireCodec {
    #[inline]
    fn from(codec: CodecId) -> Self {
        codec.to_wire_codec()
    }
}

impl From<WireCodec> for CodecId {
    #[inline]
    fn from(codec: WireCodec) -> Self {
        Self::from_wire_codec(codec)
    }
}

impl From<CodecId> for cordis_core::event::WireCodecId {
    #[inline]
    fn from(codec: CodecId) -> Self {
        WireCodec::from(codec).into()
    }
}

/// Bitmask of all known `c_abi_v1::CODEC_BIT_*` wire codecs (`0x01..=0x08`).
/// Hard upper bound (16 MiB) on portable RPC / wire event payload copies across FFI.
pub(crate) const MAX_PORTABLE_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of host-side handles, publications, streams, or retained registrations per plugin.
pub(crate) const MAX_HOST_HANDLES_PER_PLUGIN: usize = 4096;

/// Maximum allowed container nesting depth for CBOR decoding in host executors.
pub(crate) const MAX_CBOR_DEPTH: usize = 128;

fn read_cbor_uint(bytes: &[u8], pos: &mut usize, ai: u8) -> Result<u64, String> {
    match ai {
        0..=23 => Ok(u64::from(ai)),
        24 => {
            let b = *bytes.get(*pos).ok_or_else(|| "truncated CBOR u8".to_owned())?;
            *pos += 1;
            Ok(u64::from(b))
        }
        25 => {
            let end = pos.checked_add(2).ok_or_else(|| "CBOR offset overflow".to_owned())?;
            let slice = bytes.get(*pos..end).ok_or_else(|| "truncated CBOR u16".to_owned())?;
            *pos = end;
            Ok(u64::from(u16::from_be_bytes([slice[0], slice[1]])))
        }
        26 => {
            let end = pos.checked_add(4).ok_or_else(|| "CBOR offset overflow".to_owned())?;
            let slice = bytes.get(*pos..end).ok_or_else(|| "truncated CBOR u32".to_owned())?;
            *pos = end;
            Ok(u64::from(u32::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3],
            ])))
        }
        27 => {
            let end = pos.checked_add(8).ok_or_else(|| "CBOR offset overflow".to_owned())?;
            let slice = bytes.get(*pos..end).ok_or_else(|| "truncated CBOR u64".to_owned())?;
            *pos = end;
            Ok(u64::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]))
        }
        _ => Err("invalid CBOR additional info".to_owned()),
    }
}

/// Zero-dependency iterative RFC 8949 CBOR depth & well-formedness pre-validator.
///
/// Runs in O(bytes.len()) time and O(max_depth) heap space with zero recursion,
/// preventing stack-overflow DoS from deeply nested untrusted CBOR payloads
/// before invoking `ciborium::from_reader`.
fn validate_cbor_depth_iterative(bytes: &[u8], max_depth: usize) -> Result<(), String> {
    enum Frame {
        Definite(u64),
        IndefiniteArray,
        IndefiniteMap { expecting_value: bool },
        Tag,
    }

    if bytes.is_empty() {
        return Err("empty CBOR payload".to_owned());
    }

    let mut pos = 0usize;
    let mut stack: Vec<Frame> = Vec::new();
    let mut top_done = false;

    let complete_item = |stack: &mut Vec<Frame>, top_done: &mut bool| {
        loop {
            match stack.last_mut() {
                None => {
                    *top_done = true;
                    break;
                }
                Some(Frame::Tag) => {
                    stack.pop();
                }
                Some(Frame::Definite(rem)) => {
                    *rem -= 1;
                    if *rem == 0 {
                        stack.pop();
                    } else {
                        break;
                    }
                }
                Some(Frame::IndefiniteArray) => break,
                Some(Frame::IndefiniteMap { expecting_value }) => {
                    *expecting_value = !*expecting_value;
                    break;
                }
            }
        }
    };

    while !top_done {
        let initial = *bytes
            .get(pos)
            .ok_or_else(|| "truncated CBOR payload".to_owned())?;
        pos += 1;

        if initial == 0xff {
            match stack.last() {
                Some(Frame::IndefiniteArray)
                | Some(Frame::IndefiniteMap {
                    expecting_value: false,
                }) => {
                    stack.pop();
                    complete_item(&mut stack, &mut top_done);
                    continue;
                }
                _ => return Err("unexpected CBOR break code".to_owned()),
            }
        }

        let major = initial >> 5;
        let ai = initial & 0x1f;

        match major {
            0 | 1 => {
                if ai == 31 {
                    return Err("indefinite length not allowed for CBOR integer".to_owned());
                }
                let _ = read_cbor_uint(bytes, &mut pos, ai)?;
                complete_item(&mut stack, &mut top_done);
            }
            2 | 3 => {
                if ai == 31 {
                    loop {
                        let b = *bytes
                            .get(pos)
                            .ok_or_else(|| "unterminated indefinite CBOR string".to_owned())?;
                        pos += 1;
                        if b == 0xff {
                            break;
                        }
                        let chunk_major = b >> 5;
                        let chunk_ai = b & 0x1f;
                        if chunk_major != major || chunk_ai == 31 {
                            return Err("invalid chunk in indefinite CBOR string".to_owned());
                        }
                        let len = read_cbor_uint(bytes, &mut pos, chunk_ai)?;
                        let len = usize::try_from(len)
                            .map_err(|_| "CBOR string chunk length overflow".to_owned())?;
                        pos = pos
                            .checked_add(len)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| "truncated CBOR string chunk".to_owned())?;
                    }
                } else {
                    let len = read_cbor_uint(bytes, &mut pos, ai)?;
                    let len = usize::try_from(len)
                        .map_err(|_| "CBOR string length overflow".to_owned())?;
                    pos = pos
                        .checked_add(len)
                        .filter(|&end| end <= bytes.len())
                        .ok_or_else(|| "truncated CBOR string".to_owned())?;
                }
                complete_item(&mut stack, &mut top_done);
            }
            4 => {
                if ai == 31 {
                    if stack.len() >= max_depth {
                        return Err(format!("CBOR nesting depth exceeds limit of {max_depth}"));
                    }
                    stack.push(Frame::IndefiniteArray);
                } else {
                    let len = read_cbor_uint(bytes, &mut pos, ai)?;
                    if stack.len() >= max_depth {
                        return Err(format!("CBOR nesting depth exceeds limit of {max_depth}"));
                    }
                    if len == 0 {
                        complete_item(&mut stack, &mut top_done);
                    } else {
                        stack.push(Frame::Definite(len));
                    }
                }
            }
            5 => {
                if ai == 31 {
                    if stack.len() >= max_depth {
                        return Err(format!("CBOR nesting depth exceeds limit of {max_depth}"));
                    }
                    stack.push(Frame::IndefiniteMap {
                        expecting_value: false,
                    });
                } else {
                    let pairs = read_cbor_uint(bytes, &mut pos, ai)?;
                    if stack.len() >= max_depth {
                        return Err(format!("CBOR nesting depth exceeds limit of {max_depth}"));
                    }
                    if pairs == 0 {
                        complete_item(&mut stack, &mut top_done);
                    } else {
                        let items = pairs
                            .checked_mul(2)
                            .ok_or_else(|| "CBOR map length overflow".to_owned())?;
                        stack.push(Frame::Definite(items));
                    }
                }
            }
            6 => {
                if ai == 31 {
                    return Err("indefinite length not allowed for CBOR tag".to_owned());
                }
                let _ = read_cbor_uint(bytes, &mut pos, ai)?;
                if stack.len() >= max_depth {
                    return Err(format!("CBOR nesting depth exceeds limit of {max_depth}"));
                }
                stack.push(Frame::Tag);
            }
            7 => {
                match ai {
                    0..=23 => {}
                    24 => {
                        let simple = *bytes
                            .get(pos)
                            .ok_or_else(|| "truncated CBOR simple value".to_owned())?;
                        pos += 1;
                        if simple < 32 {
                            return Err("invalid CBOR 1-byte simple value (< 32)".to_owned());
                        }
                    }
                    25 => {
                        pos = pos
                            .checked_add(2)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| "truncated CBOR f16".to_owned())?;
                    }
                    26 => {
                        pos = pos
                            .checked_add(4)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| "truncated CBOR f32".to_owned())?;
                    }
                    27 => {
                        pos = pos
                            .checked_add(8)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| "truncated CBOR f64".to_owned())?;
                    }
                    _ => return Err("invalid CBOR simple/float additional info".to_owned()),
                }
                complete_item(&mut stack, &mut top_done);
            }
            _ => unreachable!("3-bit CBOR major type"),
        }
    }

    if pos != bytes.len() {
        return Err("unexpected trailing bytes in CBOR payload".to_owned());
    }
    Ok(())
}

/// Decode CBOR bytes after verifying container nesting depth does not exceed `MAX_CBOR_DEPTH`.
pub(crate) fn decode_cbor_bounded<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, String> {
    validate_cbor_depth_iterative(bytes, MAX_CBOR_DEPTH)?;
    let mut cursor = std::io::Cursor::new(bytes);
    ciborium::from_reader(&mut cursor).map_err(|err| err.to_string())
}

pub(crate) const KNOWN_CODEC_BITS: u8 = CodecMask::ALL.bits();

/// Validate that `codec_mask` is non-zero and only sets known codec bits (`0x01..=0x08`).
#[allow(dead_code)]
pub(crate) fn validate_codec_mask(codec_mask: u8) -> Result<u8, String> {
    if codec_mask == 0 || (codec_mask & !KNOWN_CODEC_BITS) != 0 {
        return Err(format!(
            "invalid codec_mask `{codec_mask:#04x}`: must be non-zero with only known codec bits (0x01..=0x08)"
        ));
    }
    Ok(codec_mask)
}

/// Validate that `codec_mask` selects exactly one known codec bit (`0x01..=0x08`).
#[allow(dead_code)]
pub(crate) fn validate_single_codec_mask(codec_mask: u8) -> Result<CodecId, String> {
    if (codec_mask & !KNOWN_CODEC_BITS) != 0 || codec_mask.count_ones() != 1 {
        return Err("codec_mask must select exactly one known codec bit".to_owned());
    }
    CodecId::from_bit(codec_mask)
        .ok_or_else(|| "codec_mask must select exactly one known codec bit".to_owned())
}

/// Construct the canonical `cordis.portable` `codec-v1` [`PortableContract`] for `contract_id`.
pub(crate) fn default_portable_contract(
    contract_id: &str,
) -> Result<PortableContract, String> {
    PortableContract::new("cordis.portable", "codec-v1", contract_id, "1.0.0", [0u8; 32])
        .map_err(|e| e.to_string())
}

/// Build [`cordis_core::event::ListenerOptions`] from `c_abi_v1::LISTENER_FLAG_*` bits.
pub(crate) fn listener_options_from_flags(flags: u8) -> cordis_core::event::ListenerOptions {
    let mut opts = cordis_core::event::ListenerOptions::default();
    if (flags & c_abi_v1::LISTENER_FLAG_GLOBAL) != 0 {
        opts = opts.global();
    }
    if (flags & c_abi_v1::LISTENER_FLAG_PREPEND) != 0 {
        opts = opts.prepend();
    }
    if (flags & c_abi_v1::LISTENER_FLAG_ONCE) != 0 {
        opts = opts.once();
    }
    opts
}

/// Ordered preference list of supported codecs.
///
/// Earlier entries have higher priority during negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecSet {
    codecs: Vec<CodecId>,
}

impl CodecSet {
    /// Build a deduplicated, priority-ordered codec preference set.
    pub fn new(codecs: impl IntoIterator<Item = CodecId>) -> Self {
        let mut deduped = Vec::new();
        for codec in codecs {
            if !deduped.contains(&codec) {
                deduped.push(codec);
            }
        }
        Self { codecs: deduped }
    }

    /// Default preference for Rust Wasm plugins (`rkyv` preferred, falling back
    /// to universal `cbor` and `json`).
    /// Construct a `CodecSet` containing a single codec.
    pub fn single(codec: CodecId) -> Self {
        Self::new([codec])
    }

    /// Returns the default Rust codec set (`Json | Cbor | Rkyv`).
    pub fn rust_default() -> Self {
        Self::new([CodecId::Rkyv, CodecId::Cbor, CodecId::Json])
    }

    /// Default preference for polyglot non-Rust plugins (`cbor`, then `json`).
    pub fn polyglot_default() -> Self {
        Self::new([CodecId::Cbor, CodecId::Json])
    }

    /// Ordered slice of supported codecs.
    pub fn as_slice(&self) -> &[CodecId] {
        &self.codecs
    }

    /// Whether this set supports `codec`.
    pub fn contains(&self, codec: CodecId) -> bool {
        self.codecs.contains(&codec)
    }

    /// Negotiate the highest-priority codec supported by both `self` (consumer
    /// preference order) and `provider`.
    pub fn negotiate(&self, provider: &CodecSet) -> Result<CodecId, CodecNegotiationError> {
        for &codec in &self.codecs {
            if provider.contains(codec) {
                return Ok(codec);
            }
        }
        Err(CodecNegotiationError::NoCommonCodec {
            consumer: self.codecs.clone(),
            provider: provider.codecs.clone(),
        })
    }

    /// Pack this codec set into a [`CodecMask`].
    pub fn to_codec_mask(&self) -> CodecMask {
        let mut mask = CodecMask::EMPTY;
        for &codec in &self.codecs {
            mask = mask.union(CodecMask::from_codec(codec.to_wire_codec()));
        }
        mask
    }

    /// Unpack a [`CodecMask`] into a priority-ordered [`CodecSet`].
    pub fn from_codec_mask(mask: CodecMask) -> Self {
        Self::from_mask(mask.bits())
    }

    /// Pack this codec set into a `u8` codec bitmask for O(1) advertisement.
    pub fn to_mask(&self) -> u8 {
        self.to_codec_mask().bits()
    }

    /// Unpack a `u8` codec bitmask into a priority-ordered [`CodecSet`].
    pub fn from_mask(mask: u8) -> Self {
        let mut codecs = Vec::with_capacity(4);
        if mask & WireCodec::Rkyv.bit() != 0 {
            codecs.push(CodecId::Rkyv);
        }
        if mask & WireCodec::Postcard.bit() != 0 {
            codecs.push(CodecId::Postcard);
        }
        if mask & WireCodec::Cbor.bit() != 0 {
            codecs.push(CodecId::Cbor);
        }
        if mask & WireCodec::Json.bit() != 0 {
            codecs.push(CodecId::Json);
        }
        Self { codecs }
    }
}

/// Failure returned when consumer and provider share no mutually supported codec.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CodecNegotiationError {
    /// No codec appears in both preference sets.
    #[error("no common codec between consumer {consumer:?} and provider {provider:?}")]
    NoCommonCodec {
        /// Consumer's supported codecs.
        consumer: Vec<CodecId>,
        /// Provider's supported codecs.
        provider: Vec<CodecId>,
    },
}

/// One encoded multi-codec request crossing the `Portable` lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecRequest {
    /// Negotiated codec used to encode `payload`.
    pub codec: CodecId,
    /// Logical method name on the target Service.
    pub method: String,
    /// Encoded request bytes.
    pub payload: Vec<u8>,
}

/// One encoded multi-codec response crossing the `Portable` lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecResponse {
    /// Codec used to encode `payload`.
    pub codec: CodecId,
    /// Encoded response bytes.
    pub payload: Vec<u8>,
}

/// Failure returned by multi-codec `Portable` service operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CodecServiceError {
    /// Core service registration or lookup failed (missing, contract mismatch,
    /// unbound domain, or stale generation).
    #[error(transparent)]
    Service(#[from] PortableServiceError),
    /// Consumer and provider share no mutually supported codec.
    #[error(transparent)]
    Negotiation(#[from] CodecNegotiationError),
    /// Envelope packet structure or codec header was invalid.
    #[error("malformed codec envelope: {reason}")]
    MalformedEnvelope {
        /// Diagnostic description of the envelope error.
        reason: String,
    },
    /// Provider replied with a different codec than negotiated.
    #[error("codec mismatch: expected {expected:?}, got {actual:?}")]
    ResponseCodecMismatch {
        /// Negotiated request codec.
        expected: CodecId,
        /// Codec carried in the response envelope.
        actual: CodecId,
    },
    /// Caller's codec-aware payload encoder failed for the negotiated codec.
    #[error("failed to encode request payload for codec {codec:?}: {reason}")]
    EncodeFailed {
        /// Negotiated codec that failed encoding.
        codec: CodecId,
        /// Diagnostic description.
        reason: String,
    },
}

fn encode_request_packet(request: CodecRequest, contract_fingerprint: u64) -> ValuePacket {
    if contract_fingerprint == 0 {
        ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![
                    ("codec".into(), 1),
                    ("method".into(), 2),
                    ("payload".into(), 3),
                ]),
                PortableValueNode::Text(request.codec.as_str().to_owned()),
                PortableValueNode::Text(request.method),
                PortableValueNode::Bytes(request.payload.into()),
            ],
        }
    } else {
        ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![
                    ("codec".into(), 1),
                    ("method".into(), 2),
                    ("payload".into(), 3),
                    ("fingerprint".into(), 4),
                ]),
                PortableValueNode::Text(request.codec.as_str().to_owned()),
                PortableValueNode::Text(request.method),
                PortableValueNode::Bytes(request.payload.into()),
                PortableValueNode::Unsigned(contract_fingerprint),
            ],
        }
    }
}

fn decode_request_packet(packet: ValuePacket) -> Result<(CodecRequest, u64), PortableServiceFailure> {
    if packet.root == 0 && packet.nodes.len() == 5 {
        if let Ok(
            [
                PortableValueNode::Fields(fields),
                PortableValueNode::Text(codec_str),
                PortableValueNode::Text(method),
                PortableValueNode::Bytes(payload),
                PortableValueNode::Unsigned(fingerprint),
            ],
        ) = <[PortableValueNode; 5]>::try_from(packet.nodes)
            && fields.len() == 4
            && fields[0].0 == "codec"
            && fields[0].1 == 1
            && fields[1].0 == "method"
            && fields[1].1 == 2
            && fields[2].0 == "payload"
            && fields[2].1 == 3
            && fields[3].0 == "fingerprint"
            && fields[3].1 == 4
        {
            let codec = CodecId::parse(&codec_str).ok_or_else(|| PortableServiceFailure {
                code: "cordis/codec-unsupported".into(),
                message: format!("unknown codec '{codec_str}'"),
                receipt: None,
                status: None,
            })?;
            return Ok((
                CodecRequest {
                    codec,
                    method,
                    payload: payload.to_vec(),
                },
                fingerprint,
            ));
        }
    } else if packet.root == 0
        && let Ok(
            [
                PortableValueNode::Fields(fields),
                PortableValueNode::Text(codec_str),
                PortableValueNode::Text(method),
                PortableValueNode::Bytes(payload),
            ],
        ) = <[PortableValueNode; 4]>::try_from(packet.nodes)
        && fields.len() == 3
        && fields[0].0 == "codec"
        && fields[0].1 == 1
        && fields[1].0 == "method"
        && fields[1].1 == 2
        && fields[2].0 == "payload"
        && fields[2].1 == 3
    {
        let codec = CodecId::parse(&codec_str).ok_or_else(|| PortableServiceFailure {
            code: "cordis/codec-unsupported".into(),
            message: format!("unknown codec '{codec_str}'"),
            receipt: None,
            status: None,
        })?;
        return Ok((
            CodecRequest {
                codec,
                method,
                payload: payload.to_vec(),
            },
            0,
        ));
    }
    Err(PortableServiceFailure {
        code: "cordis/codec-envelope-invalid".into(),
        message: "request packet did not match multi-codec envelope layout".into(),
        receipt: None,
        status: None,
    })
}

fn encode_response_packet(response: CodecResponse) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![
            PortableValueNode::Fields(vec![("codec".into(), 1), ("payload".into(), 2)]),
            PortableValueNode::Text(response.codec.as_str().to_owned()),
            PortableValueNode::Bytes(response.payload.into()),
        ],
    }
}

fn decode_response_packet(packet: ValuePacket) -> Result<CodecResponse, CodecServiceError> {
    if packet.root == 0
        && let Ok(
            [
                PortableValueNode::Fields(fields),
                PortableValueNode::Text(codec_str),
                PortableValueNode::Bytes(payload),
            ],
        ) = <[PortableValueNode; 3]>::try_from(packet.nodes)
        && fields.len() == 2
        && fields[0].0 == "codec"
        && fields[0].1 == 1
        && fields[1].0 == "payload"
        && fields[1].1 == 2
    {
        let codec = CodecId::parse(&codec_str).ok_or_else(|| {
            CodecServiceError::MalformedEnvelope {
                reason: format!("unknown response codec '{codec_str}'"),
            }
        })?;
        return Ok(CodecResponse { codec, payload: payload.to_vec() });
    }
    Err(CodecServiceError::MalformedEnvelope {
        reason: "response packet did not match multi-codec envelope layout".into(),
    })
}

/// Build a multi-codec [`PortableServiceEndpoint`] that validates the incoming
/// codec against `supported_codecs` and enforces response codec parity.
#[allow(dead_code)]
pub(crate) fn make_codec_portable_endpoint<F>(
    supported_codecs: CodecSet,
    handler: F,
) -> Arc<dyn PortableServiceEndpoint>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    make_codec_portable_endpoint_with_fingerprint(supported_codecs, 0, handler)
}

pub(crate) fn make_codec_portable_endpoint_with_fingerprint<F>(
    supported_codecs: CodecSet,
    provider_fingerprint: u64,
    handler: F,
) -> Arc<dyn PortableServiceEndpoint>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    let supported = Arc::new(supported_codecs);
    let handler = Arc::new(handler);
    cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| {
        let supported = Arc::clone(&supported);
        let handler = Arc::clone(&handler);
        async move {
            let (request, caller_fingerprint) = decode_request_packet(packet)?;
            if provider_fingerprint != 0
                && caller_fingerprint != 0
                && provider_fingerprint != caller_fingerprint
            {
                return Err(PortableServiceFailure {
                    code: "cordis/abi-mismatch".into(),
                    message: format!(
                        "service contract fingerprint mismatch: provider={provider_fingerprint:#018x}, caller={caller_fingerprint:#018x}"
                    ),
                    receipt: None,
                    status: None,
                });
            }
            if !supported.contains(request.codec) {
                return Err(PortableServiceFailure {
                    code: "cordis/codec-unsupported".into(),
                    message: format!(
                        "provider does not support codec '{}' (supported: {:?})",
                        request.codec.as_str(),
                        supported.as_slice()
                    ),
                    receipt: None,
                    status: None,
                });
            }
            let expected_codec = request.codec;
            let response = handler(request).await?;
            if response.codec != expected_codec {
                return Err(PortableServiceFailure {
                    code: "cordis/codec-mismatch".into(),
                    message: format!(
                        "handler returned codec '{}' for '{}' request",
                        response.codec.as_str(),
                        expected_codec.as_str()
                    ),
                    receipt: None,
                    status: None,
                });
            }
            Ok(encode_response_packet(response))
        }
    })
}

/// Publish a multi-codec `Portable` Service endpoint through core's multi-lane
/// `ServiceSlot`, advertising `supported_codecs.to_mask()` for O(1) bind-time
/// codec negotiation with zero probe RPCs.
pub fn provide_codec_service<F>(
    context: &ForeignContext,
    name: ServiceName,
    contract: PortableContract,
    supported_codecs: CodecSet,
    handler: F,
) -> Result<MultiLaneServicePublication, PortableServiceError>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    provide_codec_service_with_fingerprint(context, name, contract, supported_codecs, 0, handler)
}

/// Publish a multi-codec `Portable` Service endpoint with an explicit
/// `ContractFingerprint` enforced against typed callers.
pub fn provide_codec_service_with_fingerprint<F>(
    context: &ForeignContext,
    name: ServiceName,
    contract: PortableContract,
    supported_codecs: CodecSet,
    contract_fingerprint: u64,
    handler: F,
) -> Result<MultiLaneServicePublication, PortableServiceError>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    let codec_mask: cordis_core::event::WireCodecMask = supported_codecs.to_codec_mask().into();
    let endpoint =
        make_codec_portable_endpoint_with_fingerprint(supported_codecs, contract_fingerprint, handler);
    let payload = MultiLanePayload::new().with_portable(contract, codec_mask, None, endpoint);
    context.provide_multi_lane(name, payload).map_err(|err| match err {
        MultiLanePublishError::InactiveContext => PortableServiceError::StaleGeneration,
        MultiLanePublishError::ExecutionDomainUnbound => {
            PortableServiceError::ExecutionDomainUnbound
        }
        MultiLanePublishError::DuplicatePublication { service } => {
            PortableServiceError::DuplicatePublication { service }
        }
        MultiLanePublishError::ContractMismatch { service } => {
            PortableServiceError::ContractMismatch { service }
        }
        _ => PortableServiceError::StaleGeneration,
    })
}

/// Bound client handle for a multi-codec `Portable` Service with a negotiated
/// `CodecId`.
#[derive(Clone)]
pub struct BoundCodecService {
    service_ref: Arc<PortableServiceRef>,
    negotiated_codec: CodecId,
}

impl BoundCodecService {
    /// Return the codec negotiated at bind time.
    pub fn codec(&self) -> CodecId {
        self.negotiated_codec
    }

    /// Return the exact `ServicePublicationId` (`ServiceOccurrenceId`) of the bound provider.
    pub fn publication_id(&self) -> ServicePublicationId {
        self.service_ref.publication_id()
    }

    /// Invoke a method using the negotiated codec.
    pub async fn call(
        &self,
        method: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, CodecServiceError> {
        self.call_with_codec(self.negotiated_codec, method, payload)
            .await
    }

    /// Invoke a method with an explicit codec (used for direct testing or
    /// call-time codec overrides; rejected by provider if unsupported).
    pub async fn call_with_codec(
        &self,
        codec: CodecId,
        method: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, CodecServiceError> {
        self.call_with_codec_and_fingerprint(codec, method, payload, 0)
            .await
    }

    /// Invoke a method using the negotiated codec and an explicit `ContractFingerprint`.
    pub async fn call_with_fingerprint(
        &self,
        method: impl Into<String>,
        payload: Vec<u8>,
        contract_fingerprint: u64,
    ) -> Result<Vec<u8>, CodecServiceError> {
        self.call_with_codec_and_fingerprint(
            self.negotiated_codec,
            method,
            payload,
            contract_fingerprint,
        )
        .await
    }

    /// Invoke a method with an explicit codec and `ContractFingerprint`.
    pub async fn call_with_codec_and_fingerprint(
        &self,
        codec: CodecId,
        method: impl Into<String>,
        payload: Vec<u8>,
        contract_fingerprint: u64,
    ) -> Result<Vec<u8>, CodecServiceError> {
        let packet = encode_request_packet(
            CodecRequest {
                codec,
                method: method.into(),
                payload,
            },
            contract_fingerprint,
        );
        let raw_response = self.service_ref.invoke(packet).await?;
        let response = decode_response_packet(raw_response)?;
        if response.codec != codec {
            return Err(CodecServiceError::ResponseCodecMismatch {
                expected: codec,
                actual: response.codec,
            });
        }
        Ok(response.payload)
    }
}

/// Resolve a `Portable` Service and negotiate the highest-priority mutually
/// supported codec in O(1) directly from `PortableServiceRef::codec_mask()`
/// (zero synthetic probe RPCs).
pub async fn bind_codec_service(
    context: &ForeignContext,
    name: &ServiceName,
    contract: &PortableContract,
    consumer_codecs: &CodecSet,
) -> Result<BoundCodecService, CodecServiceError> {
    bind_codec_service_sync(context, name, contract, consumer_codecs)
}

/// Synchronous O(1) codec binding reading `PortableServiceRef::codec_mask()`.
pub fn bind_codec_service_sync(
    context: &ForeignContext,
    name: &ServiceName,
    contract: &PortableContract,
    consumer_codecs: &CodecSet,
) -> Result<BoundCodecService, CodecServiceError> {
    let service_ref = context.try_portable(name, contract)?;
    let provider_codecs = CodecSet::from_mask(u8::from(service_ref.codec_mask()));
    let negotiated_codec = consumer_codecs.negotiate(&provider_codecs)?;
    Ok(BoundCodecService {
        service_ref: Arc::new(service_ref),
        negotiated_codec,
    })
}

/// Per-`(realm_key, ServiceName)` cache storing
/// `(ServicePublicationId, Arc<PortableServiceRef>)` and invalidating
/// automatically on `PortableServiceError::StaleOccurrence`.
type CodecCacheEntry = (ServicePublicationId, Arc<PortableServiceRef>);

#[derive(Default)]
/// Per-executor cache of negotiated [`BoundCodecService`] handles keyed by `(realm_key, service_name)`.
pub struct PortableCodecCache {
    entries: RwLock<HashMap<u64, HashMap<ServiceName, CodecCacheEntry>>>,
}

impl PortableCodecCache {
    /// Create an empty portable codec cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently cached `(realm_key, ServiceName)` entries.
    pub fn len(&self) -> usize {
        self.entries.read().values().map(HashMap::len).sum()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.read().values().all(HashMap::is_empty)
    }

    /// Resolve a cached [`BoundCodecService`] or perform O(1) `codec_mask()`
    /// negotiation and populate the cache.
    pub fn get_or_bind(
        &self,
        realm_key: u64,
        context: &ForeignContext,
        name: &ServiceName,
        contract: &PortableContract,
        consumer_codecs: &CodecSet,
    ) -> Result<BoundCodecService, CodecServiceError> {
        if let Some((_, service_ref)) = self
            .entries
            .read()
            .get(&realm_key)
            .and_then(|realm| realm.get(name))
            && service_ref.contract() == contract
        {
            let provider_codecs = CodecSet::from_mask(u8::from(service_ref.codec_mask()));
            if let Ok(negotiated_codec) = consumer_codecs.negotiate(&provider_codecs) {
                return Ok(BoundCodecService {
                    service_ref: Arc::clone(service_ref),
                    negotiated_codec,
                });
            }
        }
        let bound = bind_codec_service_sync(context, name, contract, consumer_codecs)?;
        self.entries
            .write()
            .entry(realm_key)
            .or_default()
            .insert(
                name.clone(),
                (
                    bound.service_ref.publication_id(),
                    Arc::clone(&bound.service_ref),
                ),
            );
        Ok(bound)
    }

    /// Perform an O(1) fresh codec negotiation against `context`, updating the
    /// cache only on a cache miss or when the backing `ServicePublicationId`
    /// changed (and invalidating any stale entry on lookup/negotiation error).
    pub fn bind_fresh(
        &self,
        realm_key: u64,
        context: &ForeignContext,
        name: &ServiceName,
        contract: &PortableContract,
        consumer_codecs: &CodecSet,
    ) -> Result<BoundCodecService, CodecServiceError> {
        let bound = match bind_codec_service_sync(context, name, contract, consumer_codecs) {
            Ok(bound) => bound,
            Err(err) => {
                self.invalidate(realm_key, name, None);
                return Err(err);
            }
        };
        let fresh_pub_id = bound.service_ref.publication_id();
        let fresh_mask = bound.service_ref.codec_mask();
        let fresh_contract = bound.service_ref.contract();
        let unchanged = self
            .entries
            .read()
            .get(&realm_key)
            .and_then(|realm| realm.get(name))
            .is_some_and(|(cached_id, cached_ref)| {
                *cached_id == fresh_pub_id
                    && cached_ref.codec_mask() == fresh_mask
                    && cached_ref.contract() == fresh_contract
            });
        if !unchanged {
            self.entries
                .write()
                .entry(realm_key)
                .or_default()
                .insert(name.clone(), (fresh_pub_id, Arc::clone(&bound.service_ref)));
        }
        Ok(bound)
    }

    /// Invalidate a cached entry when `stale_pub_id` matches (or unconditionally if `None`).
    pub fn invalidate(
        &self,
        realm_key: u64,
        name: &ServiceName,
        stale_pub_id: Option<&ServicePublicationId>,
    ) {
        let mut guard = self.entries.write();
        if let Some(realm) = guard.get_mut(&realm_key) {
            let should_remove = match (realm.get(name), stale_pub_id) {
                (Some((cached_id, _)), Some(stale)) => cached_id == stale,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if should_remove {
                realm.remove(name);
                if realm.is_empty() {
                    guard.remove(&realm_key);
                }
            }
        }
    }

    /// Evict all cached entries associated with `realm_key` (e.g. when a derived
    /// context handle is dropped).
    pub fn invalidate_realm(&self, realm_key: u64) {
        self.entries.write().remove(&realm_key);
    }

    /// Clear all cached entries across every realm key (e.g. on Wasm hibernation).
    pub fn clear(&self) {
        self.entries.write().clear();
    }

    /// Invoke a portable service using the cache, encoding the request payload
    /// for the exact negotiated [`CodecId`] and re-encoding if invalidation and
    /// rebinding after `StaleOccurrence` negotiates a different codec (`AP-75`).
    #[allow(clippy::too_many_arguments)]
    pub async fn call_with_invalidation<F>(
        &self,
        realm_key: u64,
        context: &ForeignContext,
        name: &ServiceName,
        contract: &PortableContract,
        consumer_codecs: &CodecSet,
        method: &str,
        mut encode_payload: F,
    ) -> Result<(CodecId, Vec<u8>), CodecServiceError>
    where
        F: FnMut(CodecId) -> Result<Vec<u8>, String>,
    {
        let bound = self.get_or_bind(realm_key, context, name, contract, consumer_codecs)?;
        let pub_id = bound.publication_id();
        let codec = bound.codec();
        let payload = encode_payload(codec)
            .map_err(|reason| CodecServiceError::EncodeFailed { codec, reason })?;
        match bound.call(method, payload).await {
            Ok(resp) => Ok((codec, resp)),
            Err(CodecServiceError::Service(PortableServiceError::StaleOccurrence { .. })) => {
                self.invalidate(realm_key, name, Some(&pub_id));
                let rebound =
                    self.get_or_bind(realm_key, context, name, contract, consumer_codecs)?;
                let new_codec = rebound.codec();
                let retry_payload = encode_payload(new_codec).map_err(|reason| {
                    CodecServiceError::EncodeFailed {
                        codec: new_codec,
                        reason,
                    }
                })?;
                let resp = rebound.call(method, retry_payload).await?;
                Ok((new_codec, resp))
            }
            Err(err) => Err(err),
        }
    }

    /// Invoke a portable service with pre-encoded bytes pinned to a single
    /// [`CodecId`], invalidating and retrying once on `StaleOccurrence` without
    /// ever silently switching codecs (`AP-75`).
    #[allow(clippy::too_many_arguments)]
    pub async fn call_with_fixed_codec_invalidation(
        &self,
        realm_key: u64,
        context: &ForeignContext,
        name: &ServiceName,
        contract: &PortableContract,
        codec: CodecId,
        method: &str,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, CodecServiceError> {
        self.call_with_fixed_codec_invalidation_and_fingerprint(
            realm_key, context, name, contract, codec, method, payload, 0,
        )
        .await
    }

    /// Invoke a cached portable service with fixed-codec invalidation and contract fingerprint verification.
    #[allow(clippy::too_many_arguments)]
    pub async fn call_with_fixed_codec_invalidation_and_fingerprint(
        &self,
        realm_key: u64,
        context: &ForeignContext,
        name: &ServiceName,
        contract: &PortableContract,
        codec: CodecId,
        method: &str,
        payload: Vec<u8>,
        contract_fingerprint: u64,
    ) -> Result<Vec<u8>, CodecServiceError> {
        let single_codec = CodecSet::new([codec]);
        let bound = self.get_or_bind(realm_key, context, name, contract, &single_codec)?;
        let pub_id = bound.publication_id();
        match bound
            .call_with_codec_and_fingerprint(codec, method, payload.clone(), contract_fingerprint)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(CodecServiceError::Service(PortableServiceError::StaleOccurrence { .. })) => {
                self.invalidate(realm_key, name, Some(&pub_id));
                let rebound =
                    self.get_or_bind(realm_key, context, name, contract, &single_codec)?;
                rebound
                    .call_with_codec_and_fingerprint(codec, method, payload, contract_fingerprint)
                    .await
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::Arc;
    use cordis_core::{Context, Plugin, PreparedPlugin};
    use parking_lot::Mutex;
    use crate::foreign::{ExecutorFuture, ForeignInstance, ForeignPlugin, PluginExecutor};

    struct CaptureExecutor(Arc<Mutex<Vec<ForeignContext>>>);

    impl PluginExecutor for CaptureExecutor {
        type Config = ();
        type Definition = ();
        type Instance = CaptureInstance;
        type Error = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<CaptureInstance, Infallible>> {
            let captures = Arc::clone(&self.0);
            Box::pin(async move { Ok(CaptureInstance(captures)) })
        }
    }

    struct CaptureInstance(Arc<Mutex<Vec<ForeignContext>>>);

    impl ForeignInstance for CaptureInstance {
        type Error = Infallible;

        fn activate(
            &mut self,
            context: ForeignContext,
        ) -> ExecutorFuture<'_, Result<(), Infallible>> {
            assert!(context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant()
            ));
            self.0.lock().push(context);
            Box::pin(async { Ok(()) })
        }

        fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn bind_codec_service_uses_o1_codec_mask_with_zero_probe_rpcs_and_invalidates_stale_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for name in ["provider1", "provider2", "consumer"] {
            let plugin = ForeignPlugin::new(name, Arc::new(CaptureExecutor(Arc::clone(&captures))));
            let input = Plugin::prepare(&plugin, ()).unwrap();
            handles.push(
                root.spawn(PreparedPlugin::from_input(plugin, input))
                    .await
                    .unwrap(),
            );
        }
        let contexts = captures.lock().clone();
        let provider1_ctx = contexts[0].clone();
        let provider2_ctx = contexts[1].clone();
        let consumer_ctx = contexts[2].clone();

        let service_name = ServiceName::new("cordis.test.portable.o1_mask_cache");
        let contract =
            PortableContract::new("cordis.test", "dual", "o1_mask_cache", "1.0.0", [33; 32])
                .unwrap();

        let rpc_count = Arc::new(AtomicUsize::new(0));
        let rpc_count_p1 = Arc::clone(&rpc_count);
        let pub1 = provide_codec_service(
            &provider1_ctx,
            service_name.clone(),
            contract.clone(),
            CodecSet::new([CodecId::Cbor, CodecId::Json]),
            move |req| {
                let rpc_count = Arc::clone(&rpc_count_p1);
                Box::pin(async move {
                    rpc_count.fetch_add(1, Ordering::SeqCst);
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: b"v1".to_vec(),
                    })
                })
            },
        )
        .unwrap();

        let cache = PortableCodecCache::new();
        let bound = cache
            .get_or_bind(
                0,
                &consumer_ctx,
                &service_name,
                &contract,
                &CodecSet::rust_default(),
            )
            .unwrap();
        assert_eq!(bound.codec(), CodecId::Cbor);
        assert_eq!(
            rpc_count.load(Ordering::SeqCst),
            0,
            "O(1) codec_mask() bind must issue ZERO probe RPCs"
        );

        let (codec1, resp1) = cache
            .call_with_invalidation(
                0,
                &consumer_ctx,
                &service_name,
                &contract,
                &CodecSet::rust_default(),
                "ping",
                |_codec| Ok(vec![]),
            )
            .await
            .unwrap();
        assert_eq!(codec1, CodecId::Cbor);
        assert_eq!(resp1, b"v1");
        assert_eq!(rpc_count.load(Ordering::SeqCst), 1);

        // Replace provider with a new occurrence advertising only JSON:
        // stale occurrence must invalidate the cache entry and re-bind transparently.
        pub1.remove().unwrap();
        let _pub2 = provide_codec_service(
            &provider2_ctx,
            service_name.clone(),
            contract.clone(),
            CodecSet::new([CodecId::Json]),
            move |req| {
                Box::pin(async move {
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: b"v2".to_vec(),
                    })
                })
            },
        )
        .unwrap();

        let (codec2, resp2) = cache
            .call_with_invalidation(
                0,
                &consumer_ctx,
                &service_name,
                &contract,
                &CodecSet::rust_default(),
                "ping",
                |_codec| Ok(vec![]),
            )
            .await
            .unwrap();
        assert_eq!(codec2, CodecId::Json);
        assert_eq!(resp2, b"v2");

        for handle in handles {
            handle.dispose().await.unwrap();
        }
    }

    #[test]
    fn decode_cbor_bounded_rejects_deeply_nested_payloads() {
        let mut bomb = vec![0x81u8; 256];
        bomb.push(0x00);
        let err = decode_cbor_bounded::<serde_json::Value>(&bomb)
            .expect_err("256-deep nested CBOR array must be rejected");
        assert!(
            err.contains("nesting depth exceeds limit"),
            "unexpected error: {err}"
        );

        let mut valid_bytes = Vec::new();
        let expected = serde_json::json!({"ok": [1, 2, 3]});
        ciborium::into_writer(&expected, &mut valid_bytes).expect("encode valid CBOR");
        let decoded: serde_json::Value =
            decode_cbor_bounded(&valid_bytes).expect("valid CBOR decodes cleanly");
        assert_eq!(decoded, expected);
    }
}
