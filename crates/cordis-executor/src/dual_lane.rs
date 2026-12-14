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
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServicePublication, ExecutorLocalServiceRef, ExecutorLocalValue,
    PortableContract, PortableServiceError, PortableServiceFailure,
    PortableServicePublication, PortableServiceRef, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_plugin_abi::stabby_v1::stabby::abi::report::{FieldReport, TyTy};
use cordis_plugin_abi::stabby_v1::AbiTypeReport;
use parking_lot::Mutex;
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

const MAX_ABI_REPORT_DEPTH: usize = 32;
const MAX_ABI_REPORT_NODES: usize = 1024;

fn write_lp_str(out: &mut String, s: &str) {
    let _ = write!(out, "{}:{s};", s.len());
}

/// Iterative, depth- and node-bounded canonical serializer for a `stabby`
/// [`AbiTypeReport`] with cycle detection on both `TypeReport` ancestor graphs
/// and `FieldReport` linked lists.
fn canonicalize_abi_report(root: &AbiTypeReport) -> Result<String, NativeAbiError> {
    enum Frame<'a> {
        Enter(&'a AbiTypeReport, usize),
        Exit(usize),
        FieldHeader(&'a str),
        EndFields,
    }

    let mut out = String::new();
    let mut stack: Vec<Frame<'_>> = vec![Frame::Enter(root, 0)];
    let mut active_types: HashSet<usize> = HashSet::new();
    let mut visited_nodes: usize = 0;

    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Exit(addr) => {
                active_types.remove(&addr);
            }
            Frame::FieldHeader(name) => {
                out.push_str("F(");
                write_lp_str(&mut out, name);
            }
            Frame::EndFields => {
                out.push(')');
            }
            Frame::Enter(report, depth) => {
                if depth > MAX_ABI_REPORT_DEPTH {
                    return Err(NativeAbiError::InvalidReport(format!(
                        "ABI TypeReport exceeded max depth {MAX_ABI_REPORT_DEPTH}"
                    )));
                }
                visited_nodes += 1;
                if visited_nodes > MAX_ABI_REPORT_NODES {
                    return Err(NativeAbiError::InvalidReport(format!(
                        "ABI TypeReport exceeded max node budget {MAX_ABI_REPORT_NODES}"
                    )));
                }
                let addr = (report as *const AbiTypeReport) as usize;
                if !active_types.insert(addr) {
                    return Err(NativeAbiError::InvalidReport(
                        "cycle detected in ABI TypeReport graph".to_owned(),
                    ));
                }

                out.push_str("T(");
                write_lp_str(&mut out, report.module.as_ref());
                write_lp_str(&mut out, report.name.as_ref());
                let _ = write!(out, "v{};", report.version);
                match report.tyty {
                    TyTy::Struct => out.push_str("S;"),
                    TyTy::Union => out.push_str("U;"),
                    TyTy::Enum(repr) => {
                        out.push_str("E:");
                        write_lp_str(&mut out, repr.as_ref());
                    }
                }

                let mut fields: Vec<(&str, &AbiTypeReport)> = Vec::new();
                let mut seen_fields: HashSet<usize> = HashSet::new();
                let mut cur: Option<&FieldReport> = *report.fields.as_ref();
                while let Some(field) = cur {
                    let f_addr = (field as *const FieldReport) as usize;
                    if !seen_fields.insert(f_addr) {
                        return Err(NativeAbiError::InvalidReport(
                            "cycle detected in ABI FieldReport list".to_owned(),
                        ));
                    }
                    visited_nodes += 1;
                    if visited_nodes > MAX_ABI_REPORT_NODES {
                        return Err(NativeAbiError::InvalidReport(format!(
                            "ABI TypeReport exceeded max node budget {MAX_ABI_REPORT_NODES}"
                        )));
                    }
                    fields.push((field.name.as_ref(), field.ty));
                    cur = *field.next_field.as_ref();
                }

                stack.push(Frame::Exit(addr));
                stack.push(Frame::EndFields);
                for (fname, fty) in fields.into_iter().rev() {
                    stack.push(Frame::EndFields);
                    stack.push(Frame::Enter(fty, depth + 1));
                    stack.push(Frame::FieldHeader(fname));
                }
            }
        }
    }

    Ok(out)
}

const CODEC_DISCOVERY_METHOD: &str = "__cordis/codecs";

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

    fn encode_wire(&self) -> Vec<u8> {
        self.codecs
            .iter()
            .map(|codec| codec.as_str())
            .collect::<Vec<_>>()
            .join(",")
            .into_bytes()
    }

    fn decode_wire(bytes: &[u8]) -> Result<Self, CodecServiceError> {
        let text = std::str::from_utf8(bytes).map_err(|_| CodecServiceError::MalformedEnvelope {
            reason: "codec discovery payload was not valid UTF-8".into(),
        })?;
        let mut codecs = Vec::new();
        for part in text.split(',').filter(|s| !s.is_empty()) {
            let codec = CodecId::parse(part).ok_or_else(|| CodecServiceError::MalformedEnvelope {
                reason: format!("unknown codec identifier '{part}'"),
            })?;
            codecs.push(codec);
        }
        Ok(Self::new(codecs))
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
}

fn encode_request_packet(request: CodecRequest) -> ValuePacket {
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
            PortableValueNode::Bytes(request.payload),
        ],
    }
}

fn decode_request_packet(packet: ValuePacket) -> Result<CodecRequest, PortableServiceFailure> {
    match packet.nodes.as_slice() {
        [
            PortableValueNode::Fields(fields),
            PortableValueNode::Text(codec_str),
            PortableValueNode::Text(method),
            PortableValueNode::Bytes(payload),
        ] if packet.root == 0
            && fields.len() == 3
            && fields[0] == ("codec".to_owned(), 1)
            && fields[1] == ("method".to_owned(), 2)
            && fields[2] == ("payload".to_owned(), 3) =>
        {
            let codec = CodecId::parse(codec_str).ok_or_else(|| PortableServiceFailure {
                code: "cordis/codec-unsupported".into(),
                message: format!("unknown codec '{codec_str}'"),
                receipt: None,
            })?;
            Ok(CodecRequest {
                codec,
                method: method.clone(),
                payload: payload.clone(),
            })
        }
        _ => Err(PortableServiceFailure {
            code: "cordis/codec-envelope-invalid".into(),
            message: "request packet did not match multi-codec envelope layout".into(),
            receipt: None,
        }),
    }
}

fn encode_response_packet(response: CodecResponse) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![
            PortableValueNode::Fields(vec![("codec".into(), 1), ("payload".into(), 2)]),
            PortableValueNode::Text(response.codec.as_str().to_owned()),
            PortableValueNode::Bytes(response.payload),
        ],
    }
}

fn decode_response_packet(packet: ValuePacket) -> Result<CodecResponse, CodecServiceError> {
    match packet.nodes.as_slice() {
        [
            PortableValueNode::Fields(fields),
            PortableValueNode::Text(codec_str),
            PortableValueNode::Bytes(payload),
        ] if packet.root == 0
            && fields.len() == 2
            && fields[0] == ("codec".to_owned(), 1)
            && fields[1] == ("payload".to_owned(), 2) =>
        {
            let codec = CodecId::parse(codec_str).ok_or_else(|| {
                CodecServiceError::MalformedEnvelope {
                    reason: format!("unknown response codec '{codec_str}'"),
                }
            })?;
            Ok(CodecResponse {
                codec,
                payload: payload.clone(),
            })
        }
        _ => Err(CodecServiceError::MalformedEnvelope {
            reason: "response packet did not match multi-codec envelope layout".into(),
        }),
    }
}

/// Publish a multi-codec `Portable` Service endpoint through core.
///
/// The provider's `supported_codecs` are advertised for bind-time negotiation
/// and enforced on every call before `handler` is invoked.
pub fn provide_codec_service<F>(
    context: &ForeignContext,
    name: ServiceName,
    contract: PortableContract,
    supported_codecs: CodecSet,
    handler: F,
) -> Result<PortableServicePublication, PortableServiceError>
where
    F: Fn(CodecRequest) -> ExecutorFuture<'static, Result<CodecResponse, PortableServiceFailure>>
        + Send
        + Sync
        + 'static,
{
    let supported = Arc::new(supported_codecs);
    let handler = Arc::new(handler);
    context.provide_portable(
        name,
        contract,
        cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| {
            let supported = Arc::clone(&supported);
            let handler = Arc::clone(&handler);
            async move {
                let request = decode_request_packet(packet)?;
                if request.method == CODEC_DISCOVERY_METHOD {
                    if request.codec != CodecId::Json {
                        return Err(PortableServiceFailure {
                            code: "cordis/codec-unsupported".into(),
                            message: format!(
                                "codec discovery requires '{}' codec, got '{}'",
                                CodecId::Json.as_str(),
                                request.codec.as_str()
                            ),
                            receipt: None,
                        });
                    }
                    return Ok(encode_response_packet(CodecResponse {
                        codec: CodecId::Json,
                        payload: supported.encode_wire(),
                    }));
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
                    });
                }
                Ok(encode_response_packet(response))
            }
        }),
    )
}

/// Bound client handle for a multi-codec `Portable` Service with a negotiated
/// `CodecId`.
pub struct BoundCodecService {
    service_ref: PortableServiceRef,
    negotiated_codec: CodecId,
}

impl BoundCodecService {
    /// Return the codec negotiated at bind time.
    pub fn codec(&self) -> CodecId {
        self.negotiated_codec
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
        let packet = encode_request_packet(CodecRequest {
            codec,
            method: method.into(),
            payload,
        });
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
/// supported codec at bind time.
pub async fn bind_codec_service(
    context: &ForeignContext,
    name: &ServiceName,
    contract: &PortableContract,
    consumer_codecs: &CodecSet,
) -> Result<BoundCodecService, CodecServiceError> {
    let service_ref = context.try_portable(name, contract)?;
    let discovery_packet = encode_request_packet(CodecRequest {
        codec: CodecId::Json,
        method: CODEC_DISCOVERY_METHOD.into(),
        payload: Vec::new(),
    });
    let raw = service_ref.invoke(discovery_packet).await?;
    let response = decode_response_packet(raw)?;
    if response.codec != CodecId::Json {
        return Err(CodecServiceError::ResponseCodecMismatch {
            expected: CodecId::Json,
            actual: response.codec,
        });
    }
    let provider_codecs = CodecSet::decode_wire(&response.payload)?;
    let negotiated_codec = consumer_codecs.negotiate(&provider_codecs)?;
    Ok(BoundCodecService {
        service_ref,
        negotiated_codec,
    })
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
    async fn bind_codec_service_rejects_non_json_discovery_response_codec() {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for name in ["provider", "consumer"] {
            let plugin = ForeignPlugin::new(name, Arc::new(CaptureExecutor(Arc::clone(&captures))));
            let input = Plugin::prepare(&plugin, ()).unwrap();
            handles.push(
                root.spawn(PreparedPlugin::from_input(plugin, input))
                    .await
                    .unwrap(),
            );
        }
        let contexts = captures.lock().clone();
        let provider_ctx = contexts[0].clone();
        let consumer_ctx = contexts[1].clone();

        let service_name = ServiceName::new("cordis.test.portable.bad_discovery_codec");
        let contract =
            PortableContract::new("cordis.test", "dual", "bad_discovery", "1.0.0", [33; 32])
                .unwrap();

        let _pub = provider_ctx
            .provide_portable(
                service_name.clone(),
                contract.clone(),
                cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| async move {
                    let req = decode_request_packet(packet)?;
                    assert_eq!(req.method, CODEC_DISCOVERY_METHOD);
                    let wire = CodecSet::polyglot_default().encode_wire();
                    Ok(encode_response_packet(CodecResponse {
                        codec: CodecId::Cbor,
                        payload: wire,
                    }))
                }),
            )
            .unwrap();

        let err = match bind_codec_service(
            &consumer_ctx,
            &service_name,
            &contract,
            &CodecSet::polyglot_default(),
        )
        .await
        {
            Ok(_) => panic!("non-JSON discovery response must fail"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                CodecServiceError::ResponseCodecMismatch {
                    expected: CodecId::Json,
                    actual: CodecId::Cbor,
                }
            ),
            "expected ResponseCodecMismatch(Json, Cbor), got {err:?}"
        );

        for handle in handles {
            handle.dispose().await.unwrap();
        }
    }
}
