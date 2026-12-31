//! Dual-lane service contracts for `cordis-executor`.
//!
//! Separates service transport into two explicit lanes under core-owned
//! Service slots without modifying `cordis-core`:
//!
//! 1. **Native ABI lane (`NativeAbi`)**: zero-serialization stable-ABI endpoint
//!    transfer backed by core-owned `ExecutorLocalValue` occurrence identity and
//!    generation-scoped cleanup.
//! 2. **Portable multi-codec lane (`Portable`)**: versioned portable contracts
//!    with explicit `CodecId` negotiation (`rkyv`, `postcard`, `cbor`, `json`)
//!    over core-owned `PortableServiceRef` occurrences.

use std::any::Any;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use cordis_core::observation::ServicePublicationId;
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServicePublication, ExecutorLocalServiceRef, ExecutorLocalValue, MultiLanePayload,
    MultiLanePublishError, MultiLaneServicePublication, PortableContract, PortableServiceEndpoint,
    PortableServiceError, PortableServiceFailure, PortableServiceRef, PortableValueNode,
    ServiceName, ValuePacket,
};
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
use cordis_core::service::{MultiLaneControlError, MultiLaneSetError};
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::stabby_v1::AbiTypeReport;
use cordis_plugin_abi::v1::{
    AbiStatusCode, BoundaryLimits, CodecMask, ContractFingerprint, WireCodec,
};
use parking_lot::{Mutex, RwLock};

use crate::error_map::core_psf;
use crate::{ExecutorFuture, ForeignContext, ForeignHandleError};

/// Deterministic structural serializer for a `stabby` [`AbiTypeReport`].
fn canonicalize_abi_report(report: &AbiTypeReport) -> String {
    let mut out = String::new();
    out.push_str("T(");
    let type_name = report.type_name.as_str();
    let _ = write!(out, "{}:{};", type_name.len(), type_name);
    let _ = write!(
        out,
        "fp={:?};size={};align={})",
        report.fingerprint, report.size, report.align
    );
    out
}

/// Exact contract coordinate for a zero-serialization native ABI Service,
/// verified via `stabby`'s structural [`AbiTypeReport`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NativeAbiContract {
    abi_family: String,
    abi_version: String,
    contract_id: String,
    abi_report: String,
}

impl NativeAbiContract {
    /// Construct a native ABI contract coordinate from a `stabby` [`AbiTypeReport`].
    pub fn new(
        abi_family: impl Into<String>,
        abi_version: impl Into<String>,
        contract_id: impl Into<String>,
        abi_report: &AbiTypeReport,
    ) -> Self {
        Self {
            abi_family: abi_family.into(),
            abi_version: abi_version.into(),
            contract_id: contract_id.into(),
            abi_report: canonicalize_abi_report(abi_report),
        }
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
}

/// Executor-owned table mapping core `ExecutorLocalValue` identities to opaque
/// zero-serialization native endpoints.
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
    /// `provide_multi_lane` or `MultiLanePublicationGuard::set` operation.
    #[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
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

/// Staged `NativeAbiTable` entry paired with its generation cleanup effect.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) struct StagedNativeAbiEntry {
    local_contract: ExecutorLocalContract,
    value: ExecutorLocalValue,
    cleanup_effect: Option<cordis_core::effect::EffectRegistration>,
    table: Arc<NativeAbiTable>,
    committed: bool,
}

#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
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

#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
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
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) struct CommittedNativeAbiEntry {
    value: ExecutorLocalValue,
    cleanup_effect: Option<cordis_core::effect::EffectRegistration>,
    table: Arc<NativeAbiTable>,
}

#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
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
/// `MultiLaneServicePublication` with an optional `NativeAbiTable` entry,
/// supporting atomic in-place `set` (preserving `ServiceOccurrenceId`) and
/// strongly typed `remove`.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) struct MultiLanePublicationGuard {
    publication: Option<MultiLaneServicePublication>,
    native_entry: Mutex<Option<CommittedNativeAbiEntry>>,
}

#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
impl MultiLanePublicationGuard {
    pub(crate) fn new(
        publication: MultiLaneServicePublication,
        native_entry: Option<CommittedNativeAbiEntry>,
    ) -> Self {
        Self {
            publication: Some(publication),
            native_entry: Mutex::new(native_entry),
        }
    }

    pub(crate) fn set(
        &self,
        payload: MultiLanePayload,
        next_native: Option<StagedNativeAbiEntry>,
    ) -> Result<(), MultiLaneSetError> {
        let Some(ref pub_handle) = self.publication else {
            return Err(MultiLaneSetError::StalePublication {
                service: ServiceName::new("<removed>"),
            });
        };
        let prev = {
            let mut slot = self.native_entry.lock();
            pub_handle.set(payload)?;
            let committed = next_native.map(StagedNativeAbiEntry::commit);
            std::mem::replace(&mut *slot, committed)
        };
        if let Some(old) = prev {
            old.remove();
        }
        Ok(())
    }

    pub(crate) fn remove(mut self) -> Result<(), MultiLaneControlError> {
        let res = match self.publication.take() {
            Some(pub_handle) => pub_handle.remove(),
            None => Ok(()),
        };
        let prev = self.native_entry.get_mut().take();
        if let Some(entry) = prev {
            entry.remove();
        }
        res
    }
}

/// Strongly typed cleanup error propagated by executor teardown barriers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecutorCleanupError {
    failures: Vec<(String, String)>,
}

impl ExecutorCleanupError {
    /// Creates an empty cleanup error accumulator.
    pub fn empty() -> Self {
        Self::default()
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

/// Hard upper bound (16 MiB) on portable RPC payload copies across FFI.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) const MAX_PORTABLE_PAYLOAD_BYTES: usize = BoundaryLimits::DEFAULT.max_payload_bytes;

/// Hard upper bound (4 MiB) on portable event payload copies across FFI.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) const MAX_EVENT_PAYLOAD_BYTES: usize = BoundaryLimits::DEFAULT.max_event_payload_bytes;

/// Maximum number of host-side handles, publications, streams, or retained registrations per plugin.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) const MAX_HOST_HANDLES_PER_PLUGIN: usize = 4_096;

/// Maximum allowed container nesting depth (`64`) for CBOR and JSON decoding in host executors.
pub(crate) const MAX_CBOR_DEPTH: usize = BoundaryLimits::DEFAULT.max_nesting_depth;

fn read_cbor_uint(bytes: &[u8], pos: &mut usize, ai: u8) -> Result<u64, String> {
    match ai {
        0..=23 => Ok(u64::from(ai)),
        24 => {
            let b = *bytes
                .get(*pos)
                .ok_or_else(|| "truncated CBOR u8".to_owned())?;
            *pos += 1;
            Ok(u64::from(b))
        }
        25 => {
            let end = pos
                .checked_add(2)
                .ok_or_else(|| "CBOR offset overflow".to_owned())?;
            let slice = bytes
                .get(*pos..end)
                .ok_or_else(|| "truncated CBOR u16".to_owned())?;
            *pos = end;
            Ok(u64::from(u16::from_be_bytes([slice[0], slice[1]])))
        }
        26 => {
            let end = pos
                .checked_add(4)
                .ok_or_else(|| "CBOR offset overflow".to_owned())?;
            let slice = bytes
                .get(*pos..end)
                .ok_or_else(|| "truncated CBOR u32".to_owned())?;
            *pos = end;
            Ok(u64::from(u32::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3],
            ])))
        }
        27 => {
            let end = pos
                .checked_add(8)
                .ok_or_else(|| "CBOR offset overflow".to_owned())?;
            let slice = bytes
                .get(*pos..end)
                .ok_or_else(|| "truncated CBOR u64".to_owned())?;
            *pos = end;
            Ok(u64::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]))
        }
        _ => Err("invalid CBOR additional info".to_owned()),
    }
}

/// Zero-dependency iterative RFC 8949 CBOR depth & well-formedness pre-validator.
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

/// Decode CBOR bytes after verifying container nesting depth does not exceed `MAX_CBOR_DEPTH` (`64`).
pub(crate) fn decode_cbor_bounded<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, String> {
    validate_cbor_depth_iterative(bytes, MAX_CBOR_DEPTH)?;
    let mut cursor = std::io::Cursor::new(bytes);
    ciborium::from_reader(&mut cursor).map_err(|err| err.to_string())
}

/// Decode JSON bytes after verifying container nesting depth does not exceed
/// [`BoundaryLimits::DEFAULT`]'s `64`-level limit (`O(n)` single-pass pre-scan).
pub(crate) fn decode_json_bounded<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, String> {
    BoundaryLimits::validate_json_nesting_depth(bytes, MAX_CBOR_DEPTH)
        .map_err(|err| err.message.as_str().to_owned())?;
    serde_json::from_slice(bytes).map_err(|err| err.to_string())
}

/// Construct the canonical `cordis.portable` `codec-v1` [`PortableContract`] for `contract_id`.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
pub(crate) fn default_portable_contract(contract_id: &str) -> Result<PortableContract, String> {
    PortableContract::new(
        "cordis.portable",
        "codec-v1",
        contract_id,
        "1.0.0",
        [0u8; 32],
    )
    .map_err(|e| e.to_string())
}

/// Build [`cordis_core::event::ListenerOptions`] from `c_abi_v1::LISTENER_FLAG_*` bits.
#[cfg(any(feature = "native-dlopen", feature = "wasm-host", test))]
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

    /// Construct a `CodecSet` containing a single codec.
    pub fn single(codec: CodecId) -> Self {
        Self::new([codec])
    }

    /// Returns the default Rust codec set (`Rkyv -> Cbor -> Json`).
    pub fn rust_default() -> Self {
        Self::new([CodecId::Rkyv, CodecId::Cbor, CodecId::Json])
    }

    /// Default preference for polyglot non-Rust plugins (`Cbor -> Json`).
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
    /// Core service registration or lookup failed.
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

pub(crate) fn encode_request_packet(
    request: CodecRequest,
    contract_fingerprint: Option<ContractFingerprint>,
) -> ValuePacket {
    match contract_fingerprint {
        None => ValuePacket {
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
        },
        Some(fp) => ValuePacket {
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
                PortableValueNode::Unsigned(fp.as_u64()),
            ],
        },
    }
}

fn decode_request_packet(
    packet: ValuePacket,
) -> Result<(CodecRequest, Option<ContractFingerprint>), PortableServiceFailure> {
    if packet.root == 0 && packet.nodes.len() == 5 {
        if let Ok(
            [
                PortableValueNode::Fields(fields),
                PortableValueNode::Text(codec_str),
                PortableValueNode::Text(method),
                PortableValueNode::Bytes(payload),
                PortableValueNode::Unsigned(raw_fingerprint),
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
            let fp = ContractFingerprint::new(raw_fingerprint).ok_or_else(|| {
                core_psf(
                    AbiStatusCode::InvalidArg,
                    "wire contract fingerprint must be non-zero",
                )
            })?;
            let codec = CodecId::parse(&codec_str).ok_or_else(|| {
                core_psf(
                    AbiStatusCode::CodecUnsupported,
                    format!("unknown codec '{codec_str}'"),
                )
            })?;
            return Ok((
                CodecRequest {
                    codec,
                    method,
                    payload: payload.to_vec(),
                },
                Some(fp),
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
        let codec = CodecId::parse(&codec_str).ok_or_else(|| {
            core_psf(
                AbiStatusCode::CodecUnsupported,
                format!("unknown codec '{codec_str}'"),
            )
        })?;
        return Ok((
            CodecRequest {
                codec,
                method,
                payload: payload.to_vec(),
            },
            None,
        ));
    }
    Err(core_psf(
        AbiStatusCode::InvalidArg,
        "request packet did not match multi-codec envelope layout",
    ))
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
        let codec =
            CodecId::parse(&codec_str).ok_or_else(|| CodecServiceError::MalformedEnvelope {
                reason: format!("unknown response codec '{codec_str}'"),
            })?;
        return Ok(CodecResponse {
            codec,
            payload: payload.to_vec(),
        });
    }
    Err(CodecServiceError::MalformedEnvelope {
        reason: "response packet did not match multi-codec envelope layout".into(),
    })
}

/// Build a multi-codec [`PortableServiceEndpoint`] that validates the optional
/// [`ContractFingerprint`], checks the incoming codec against
/// `supported_codecs`, and enforces response codec parity.
fn codec_id_to_wire_u8(codec: CodecId) -> u8 {
    WireCodec::from(codec) as u8
}

fn codec_id_from_wire_u8(raw: u8) -> Option<CodecId> {
    if raw == WireCodec::Json as u8 {
        Some(CodecId::Json)
    } else if raw == WireCodec::Cbor as u8 {
        Some(CodecId::Cbor)
    } else if raw == WireCodec::Rkyv as u8 {
        Some(CodecId::Rkyv)
    } else if raw == WireCodec::Postcard as u8 {
        Some(CodecId::Postcard)
    } else {
        None
    }
}

struct CodecPortableEndpoint<F> {
    supported: CodecSet,
    provider_fingerprint: Option<ContractFingerprint>,
    handler: F,
}

impl<F> PortableServiceEndpoint for CodecPortableEndpoint<F>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    fn invoke(&self, packet: ValuePacket) -> cordis_core::service::PortableServiceFuture {
        let (request, caller_fingerprint) = match decode_request_packet(packet) {
            Ok(decoded) => decoded,
            Err(err) => return Box::pin(std::future::ready(Err(err))),
        };
        if let (Some(prov_fp), Some(call_fp)) = (self.provider_fingerprint, caller_fingerprint)
            && prov_fp != call_fp
        {
            return Box::pin(std::future::ready(Err(core_psf(
                AbiStatusCode::AbiMismatch,
                format!(
                    "service contract fingerprint mismatch: provider={:#018x}, caller={:#018x}",
                    prov_fp.as_u64(),
                    call_fp.as_u64()
                ),
            ))));
        }
        if !self.supported.contains(request.codec) {
            return Box::pin(std::future::ready(Err(core_psf(
                AbiStatusCode::CodecUnsupported,
                format!(
                    "provider does not support codec '{}' (supported: {:?})",
                    request.codec.as_str(),
                    self.supported.as_slice()
                ),
            ))));
        }
        let expected_codec = request.codec;
        let fut = (self.handler)(request);
        Box::pin(async move {
            let response = fut.await?;
            if response.codec != expected_codec {
                return Err(core_psf(
                    AbiStatusCode::AbiMismatch,
                    format!(
                        "handler returned codec '{}' for '{}' request",
                        response.codec.as_str(),
                        expected_codec.as_str()
                    ),
                ));
            }
            Ok(encode_response_packet(response))
        })
    }

    fn invoke_frame(
        &self,
        frame: cordis_core::service::PortableWireFrame,
    ) -> cordis_core::service::PortableFrameFuture {
        let Some(codec) = codec_id_from_wire_u8(frame.codec) else {
            return Box::pin(std::future::ready(Err(core_psf(
                AbiStatusCode::CodecUnsupported,
                format!("unknown wire codec byte {}", frame.codec),
            ))));
        };
        if !self.supported.contains(codec) {
            return Box::pin(std::future::ready(Err(core_psf(
                AbiStatusCode::CodecUnsupported,
                format!(
                    "provider does not support codec '{}' (supported: {:?})",
                    codec.as_str(),
                    self.supported.as_slice()
                ),
            ))));
        }
        let request = CodecRequest {
            codec,
            method: frame.method.into_owned(),
            payload: frame.payload.as_slice().to_vec(),
        };
        let fut = (self.handler)(request);
        Box::pin(async move {
            let response = fut.await?;
            if response.codec != codec {
                return Err(core_psf(
                    AbiStatusCode::AbiMismatch,
                    format!(
                        "handler returned codec '{}' for '{}' request",
                        response.codec.as_str(),
                        codec.as_str()
                    ),
                ));
            }
            Ok(cordis_core::service::PortableWireFrame {
                method: std::borrow::Cow::Borrowed(""),
                codec: codec_id_to_wire_u8(response.codec),
                payload: cordis_core::event::WireBytes::Shared(Arc::from(response.payload)),
                transfer_count: 0,
            })
        })
    }
}

pub(crate) fn make_codec_portable_endpoint<F>(
    supported_codecs: CodecSet,
    provider_fingerprint: Option<ContractFingerprint>,
    handler: F,
) -> Arc<dyn PortableServiceEndpoint>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(CodecPortableEndpoint {
        supported: supported_codecs,
        provider_fingerprint,
        handler,
    })
}

/// Publish a multi-codec `Portable` Service endpoint through core's multi-lane
/// `ServiceSlot`, advertising `supported_codecs.to_mask()` for O(1) bind-time
/// codec negotiation and optionally enforcing `contract_fingerprint`.
pub fn provide_codec_service<F>(
    context: &ForeignContext,
    name: ServiceName,
    contract: PortableContract,
    supported_codecs: CodecSet,
    contract_fingerprint: Option<ContractFingerprint>,
    handler: F,
) -> Result<MultiLaneServicePublication, PortableServiceError>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    let codec_mask: cordis_core::event::WireCodecMask = supported_codecs.to_codec_mask().into();
    let raw_fp = contract_fingerprint.map(|fp| fp.0);
    let endpoint = make_codec_portable_endpoint(supported_codecs, contract_fingerprint, handler);
    let payload = MultiLanePayload::new().with_portable(contract, codec_mask, raw_fp, endpoint);
    context
        .provide_multi_lane(name, payload)
        .map_err(|err| match err {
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
/// [`CodecId`].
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

    /// Invoke `method` using the negotiated codec.
    pub async fn call(
        &self,
        method: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, CodecServiceError> {
        self.call_with_fingerprint(method, payload, None).await
    }

    pub(crate) async fn call_with_fingerprint(
        &self,
        method: impl Into<String>,
        payload: Vec<u8>,
        contract_fingerprint: Option<ContractFingerprint>,
    ) -> Result<Vec<u8>, CodecServiceError> {
        let codec = self.negotiated_codec;
        let method_str = method.into();
        if contract_fingerprint.is_none() {
            let wire_payload = cordis_core::event::WireBytes::Shared(Arc::from(payload));
            let frame = cordis_core::service::PortableWireFrame {
                method: std::borrow::Cow::Owned(method_str.clone()),
                codec: codec_id_to_wire_u8(codec),
                payload: wire_payload.clone(),
                transfer_count: 0,
            };
            match self.service_ref.invoke_frame(frame).await {
                Ok(resp_frame) => {
                    let Some(actual) = codec_id_from_wire_u8(resp_frame.codec) else {
                        return Err(CodecServiceError::MalformedEnvelope {
                            reason: format!(
                                "unknown response wire codec byte {}",
                                resp_frame.codec
                            ),
                        });
                    };
                    if actual != codec {
                        return Err(CodecServiceError::ResponseCodecMismatch {
                            expected: codec,
                            actual,
                        });
                    }
                    return Ok(resp_frame.payload.as_slice().to_vec());
                }
                Err(PortableServiceError::Provider(ref failure))
                    if failure.code == "portable-wire-frame-unsupported" =>
                {
                    let packet = encode_request_packet(
                        CodecRequest {
                            codec,
                            method: method_str,
                            payload: wire_payload.as_slice().to_vec(),
                        },
                        None,
                    );
                    let raw_response = self.service_ref.invoke(packet).await?;
                    let response = decode_response_packet(raw_response)?;
                    if response.codec != codec {
                        return Err(CodecServiceError::ResponseCodecMismatch {
                            expected: codec,
                            actual: response.codec,
                        });
                    }
                    return Ok(response.payload);
                }
                Err(err) => return Err(CodecServiceError::from(err)),
            }
        }
        let packet = encode_request_packet(
            CodecRequest {
                codec,
                method: method_str,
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
pub fn bind_codec_service(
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

/// Bundled lookup target passed to [`PortableCodecCache`] invocation helpers.
#[derive(Clone, Copy)]
pub struct CodecCacheTarget<'a> {
    /// Executor-specific realm cache key (`0` for root/default realm).
    pub realm_key: u64,
    /// Caller's [`ForeignContext`].
    pub context: &'a ForeignContext,
    /// Target service name.
    pub name: &'a ServiceName,
    /// Target portable contract.
    pub contract: &'a PortableContract,
    /// Optional non-zero structural schema fingerprint.
    pub fingerprint: Option<ContractFingerprint>,
}

type CodecCacheEntry = (ServicePublicationId, Arc<PortableServiceRef>);

/// Per-executor cache of negotiated [`BoundCodecService`] handles keyed by
/// `(realm_key, service_name)`.
#[derive(Default)]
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
        let bound = bind_codec_service(context, name, contract, consumer_codecs)?;
        self.entries.write().entry(realm_key).or_default().insert(
            name.clone(),
            (
                bound.service_ref.publication_id(),
                Arc::clone(&bound.service_ref),
            ),
        );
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

    /// Evict all cached entries associated with `realm_key`.
    pub fn invalidate_realm(&self, realm_key: u64) {
        self.entries.write().remove(&realm_key);
    }

    /// Clear all cached entries across every realm key.
    pub fn clear(&self) {
        self.entries.write().clear();
    }

    /// Invoke a portable service using the cache, encoding the request payload
    /// for the exact negotiated [`CodecId`] and re-encoding if invalidation and
    /// rebinding after `StaleOccurrence` negotiates a different codec (`AP-75`).
    pub async fn call_with_invalidation<F>(
        &self,
        target: CodecCacheTarget<'_>,
        consumer_codecs: &CodecSet,
        method: &str,
        mut encode_payload: F,
    ) -> Result<(CodecId, Vec<u8>), CodecServiceError>
    where
        F: FnMut(CodecId) -> Result<Vec<u8>, String>,
    {
        let bound = self.get_or_bind(
            target.realm_key,
            target.context,
            target.name,
            target.contract,
            consumer_codecs,
        )?;
        let pub_id = bound.publication_id();
        let codec = bound.codec();
        let payload = encode_payload(codec)
            .map_err(|reason| CodecServiceError::EncodeFailed { codec, reason })?;
        match bound
            .call_with_fingerprint(method, payload, target.fingerprint)
            .await
        {
            Ok(resp) => Ok((codec, resp)),
            Err(CodecServiceError::Service(PortableServiceError::StaleOccurrence { .. })) => {
                self.invalidate(target.realm_key, target.name, Some(&pub_id));
                let rebound = self.get_or_bind(
                    target.realm_key,
                    target.context,
                    target.name,
                    target.contract,
                    consumer_codecs,
                )?;
                let new_codec = rebound.codec();
                let retry_payload = encode_payload(new_codec).map_err(|reason| {
                    CodecServiceError::EncodeFailed {
                        codec: new_codec,
                        reason,
                    }
                })?;
                let resp = rebound
                    .call_with_fingerprint(method, retry_payload, target.fingerprint)
                    .await?;
                Ok((new_codec, resp))
            }
            Err(err) => Err(err),
        }
    }

    /// Invoke a portable service with pre-encoded bytes pinned to a single
    /// [`CodecId`], invalidating and retrying once on `StaleOccurrence` without
    /// ever silently switching codecs (`AP-75`).
    pub async fn call_with_fixed_codec_invalidation(
        &self,
        target: CodecCacheTarget<'_>,
        codec: CodecId,
        method: &str,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, CodecServiceError> {
        let single_codec = CodecSet::single(codec);
        let bound = self.get_or_bind(
            target.realm_key,
            target.context,
            target.name,
            target.contract,
            &single_codec,
        )?;
        let pub_id = bound.publication_id();
        match bound
            .call_with_fingerprint(method, payload.clone(), target.fingerprint)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(CodecServiceError::Service(PortableServiceError::StaleOccurrence { .. })) => {
                self.invalidate(target.realm_key, target.name, Some(&pub_id));
                let rebound = self.get_or_bind(
                    target.realm_key,
                    target.context,
                    target.name,
                    target.contract,
                    &single_codec,
                )?;
                rebound
                    .call_with_fingerprint(method, payload, target.fingerprint)
                    .await
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foreign::{ExecutorFuture, ForeignInstance, ForeignPlugin, PluginExecutor};
    #[cfg(not(miri))]
    use crate::test_harness::{self as harness, cordis_test};
    use cordis_core::{Context, Plugin, PreparedPlugin};
    use parking_lot::Mutex;
    use std::convert::Infallible;
    use std::sync::Arc;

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
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .unwrap();
            self.0.lock().push(context);
            Box::pin(async { Ok(()) })
        }

        fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[cfg(not(miri))]
    cordis_test! {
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
        let contexts = std::mem::take(&mut *captures.lock());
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
            None,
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

        let target = CodecCacheTarget {
            realm_key: 0,
            context: &consumer_ctx,
            name: &service_name,
            contract: &contract,
            fingerprint: None,
        };
        let (codec1, resp1) = cache
            .call_with_invalidation(target, &CodecSet::rust_default(), "ping", |_codec| {
                Ok(vec![])
            })
            .await
            .unwrap();
        assert_eq!(codec1, CodecId::Cbor);
        assert_eq!(resp1, b"v1");
        assert_eq!(rpc_count.load(Ordering::SeqCst), 1);

        pub1.remove().unwrap();
        let _pub2 = provide_codec_service(
            &provider2_ctx,
            service_name.clone(),
            contract.clone(),
            CodecSet::new([CodecId::Json]),
            None,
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
            .call_with_invalidation(target, &CodecSet::rust_default(), "ping", |_codec| {
                Ok(vec![])
            })
            .await
            .unwrap();
        assert_eq!(codec2, CodecId::Json);
        assert_eq!(resp2, b"v2");

        for handle in handles {
            handle.dispose().await.unwrap();
        }
        }
    }

    #[test]
    fn decode_cbor_and_json_bounded_enforce_64_depth_ceiling() {
        let mut cbor_65 = vec![0x81u8; 65];
        cbor_65.push(0x00);
        let err = decode_cbor_bounded::<serde_json::Value>(&cbor_65)
            .expect_err("65-deep nested CBOR array must be rejected");
        assert!(
            err.contains("nesting depth exceeds limit of 64"),
            "unexpected error: {err}"
        );

        let mut cbor_64 = vec![0x81u8; 64];
        cbor_64.push(0x00);
        assert!(decode_cbor_bounded::<serde_json::Value>(&cbor_64).is_ok());

        let json_65 = format!("{}0{}", "[".repeat(65), "]".repeat(65));
        assert!(decode_json_bounded::<serde_json::Value>(json_65.as_bytes()).is_err());

        let json_64 = format!("{}0{}", "[".repeat(64), "]".repeat(64));
        assert!(decode_json_bounded::<serde_json::Value>(json_64.as_bytes()).is_ok());

        // Exercise 1-, 2-, 4-, and 8-byte CBOR uint headers (`ai` = 24, 25, 26, 27) and truncation rejections.
        assert_eq!(decode_cbor_bounded::<u64>(&[0x18, 0x2a]).unwrap(), 42);
        assert_eq!(
            decode_cbor_bounded::<u64>(&[0x19, 0x01, 0x02]).unwrap(),
            0x0102
        );
        assert_eq!(
            decode_cbor_bounded::<u64>(&[0x1a, 0x00, 0x01, 0x00, 0x02]).unwrap(),
            0x0001_0002
        );
        assert_eq!(
            decode_cbor_bounded::<u64>(&[0x1b, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02])
                .unwrap(),
            0x0000_0001_0000_0002
        );
        for truncated in [
            &[0x18u8][..],
            &[0x19, 0x00][..],
            &[0x1a, 0x00, 0x00][..],
            &[0x1b, 0x00, 0x00, 0x00][..],
        ] {
            assert!(decode_cbor_bounded::<u64>(truncated).is_err());
        }
    }
}
