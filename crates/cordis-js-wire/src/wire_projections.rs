//! Portable request and reply representations shared by the JS backends.

use super::*;

/// Wire projection struct `PortableCapabilityOwnerProjection`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableCapabilityOwnerProjection {
    /// `handle` field.
    pub handle: u32,
    /// `descriptor` field.
    pub descriptor: PortableContractProjection,
}

/// Explicit generated-JavaScript projection of one portable contract.
///
/// This boundary is deliberately separate from the opaque exact-JavaScript
/// Service lane. It carries the complete binary contract identity into Core.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableContractProjection {
    /// `service` field.
    pub service: String,
    /// `namespace` field.
    pub namespace: String,
    /// `package` field.
    pub package: String,
    /// `interface` field.
    pub interface: String,
    /// `version` field.
    pub version: String,
    /// `schema_sha256` field.
    pub schema_sha256: Vec<u8>,
}

impl PortableContractProjection {
    /// Wire projection fn `from_capability`.
    pub fn from_capability(contract: &PortableContract) -> Self {
        Self {
            service: "cordis.portable.capability".into(),
            namespace: contract.namespace().into(),
            package: contract.package().into(),
            interface: contract.interface().into(),
            version: contract.version().into(),
            schema_sha256: contract.schema_sha256().to_vec(),
        }
    }
}

/// Wire projection struct `PortableEventContractProjection`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableEventContractProjection {
    /// `event` field.
    pub event: String,
    /// `args` field.
    pub args: PortablePacketContractProjection,
    /// `output` field.
    pub output: PortablePacketContractProjection,
}

/// Wire projection struct `PortablePacketContractProjection`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortablePacketContractProjection {
    /// `namespace` field.
    pub namespace: String,
    /// `package` field.
    pub package: String,
    /// `interface` field.
    pub interface: String,
    /// `version` field.
    pub version: String,
    /// `schema_sha256` field.
    pub schema_sha256: Vec<u8>,
}

impl PortablePacketContractProjection {
    /// Wire projection fn `into_core`.
    pub fn into_core(self) -> Result<PortableContract, WireProjectionError> {
        let schema_sha256: [u8; 32] = self.schema_sha256.try_into().map_err(|_| {
            WireProjectionError::type_error(
                "portable Event schemaSha256 must contain exactly 32 bytes",
            )
        })?;
        PortableContract::new(
            self.namespace,
            self.package,
            self.interface,
            self.version,
            schema_sha256,
        )
        .map_err(|error| WireProjectionError::type_error(error.to_string()))
    }
}

impl PortableEventContractProjection {
    /// Wire projection fn `into_core`.
    pub fn into_core(self) -> Result<PortableEventContract, WireProjectionError> {
        PortableEventContract::new(self.event, self.args.into_core()?, self.output.into_core()?)
            .map_err(|error| WireProjectionError::type_error(error.to_string()))
    }
}

impl PortableContractProjection {
    /// Wire projection fn `into_core`.
    pub fn into_core(
        self,
    ) -> Result<(ServiceName, PortableContract), WireProjectionError> {
        let schema_sha256: [u8; 32] = self.schema_sha256.try_into().map_err(|_| {
            WireProjectionError::type_error(
                "portable contract schemaSha256 must contain exactly 32 bytes",
            )
        })?;
        let contract = PortableContract::new(
            self.namespace,
            self.package,
            self.interface,
            self.version,
            schema_sha256,
        )
        .map_err(|error| WireProjectionError::type_error(error.to_string()))?;
        Ok((ServiceName::new(self.service), contract))
    }
}

/// Non-JSON V8 projection of the portable packet vocabulary.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum PortableNodeProjection {
    /// `Unit` projection variant.
    Unit,
    /// `Boolean` projection variant.
    Boolean(bool),
    /// `Signed` projection variant.
    Signed(String),
    /// `Unsigned` projection variant.
    Unsigned(String),
    /// `Float64` projection variant.
    Float64(f64),
    /// `Text` projection variant.
    Text(String),
    /// `Bytes` projection variant.
    Bytes(Vec<u8>),
    /// `Sequence` projection variant.
    Sequence(Vec<u32>),
    /// `Fields` projection variant.
    Fields(Vec<(String, u32)>),
    /// `Variant` projection variant.
    Variant(String, Option<u32>),
}

impl TryFrom<PortableNodeProjection> for PortableValueNode {
    type Error = WireProjectionError;

    fn try_from(node: PortableNodeProjection) -> Result<Self, Self::Error> {
        Ok(match node {
            PortableNodeProjection::Unit => Self::Unit,
            PortableNodeProjection::Boolean(value) => Self::Boolean(value),
            PortableNodeProjection::Signed(value) => Self::Signed(value.parse().map_err(|_| {
                WireProjectionError::type_error("portable signed value is not an i64")
            })?),
            PortableNodeProjection::Unsigned(value) => {
                Self::Unsigned(value.parse().map_err(|_| {
                    WireProjectionError::type_error("portable unsigned value is not a u64")
                })?)
            }
            PortableNodeProjection::Float64(value) => Self::Float64(value),
            PortableNodeProjection::Text(value) => Self::Text(value),
            PortableNodeProjection::Bytes(value) => Self::Bytes(value.into()),
            PortableNodeProjection::Sequence(value) => Self::Sequence(value),
            PortableNodeProjection::Fields(value) => Self::Fields(value),
            PortableNodeProjection::Variant(case, value) => Self::Variant(case, value),
        })
    }
}

impl TryFrom<PortableValueNode> for PortableNodeProjection {
    type Error = WireProjectionError;

    fn try_from(node: PortableValueNode) -> Result<Self, Self::Error> {
        Ok(match node {
            PortableValueNode::Unit => Self::Unit,
            PortableValueNode::Boolean(value) => Self::Boolean(value),
            PortableValueNode::Signed(value) => Self::Signed(value.to_string()),
            PortableValueNode::Unsigned(value) => Self::Unsigned(value.to_string()),
            PortableValueNode::Float64(value) => Self::Float64(value),
            PortableValueNode::Text(value) => Self::Text(value),
            PortableValueNode::Bytes(value) => Self::Bytes(value.to_vec()),
            PortableValueNode::Sequence(value) => Self::Sequence(value),
            PortableValueNode::Fields(value) => Self::Fields(value),
            PortableValueNode::Variant(case, value) => Self::Variant(case, value),
            _ => {
                return Err(WireProjectionError::type_error(
                    "portable response contains an unsupported node kind",
                ));
            }
        })
    }
}

/// Wire projection struct `PortablePacketProjection`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortablePacketProjection {
    /// `root` field.
    pub root: u32,
    /// `nodes` field.
    pub nodes: Vec<PortableNodeProjection>,
}

/// Wire projection struct `PortableErrorProjection`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableErrorProjection {
    /// `kind` field.
    pub kind: &'static str,
    /// `message` field.
    pub message: String,
    /// `service` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// `code` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// `diagnostic` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

impl From<PortableCapabilityError> for PortableErrorProjection {
    fn from(error: PortableCapabilityError) -> Self {
        let message = error.to_string();
        let (kind, code, diagnostic) = match error {
            PortableCapabilityError::ExecutionDomainUnbound => {
                ("executionDomainUnbound", None, None)
            }
            PortableCapabilityError::ExecutionDomainReentryUnsupported => {
                ("executionDomainReentryUnsupported", None, None)
            }
            PortableCapabilityError::ExecutionDomainBindingConflict => {
                ("executionDomainBindingConflict", None, None)
            }
            PortableCapabilityError::StaleGeneration => ("staleGeneration", None, None),
            PortableCapabilityError::StaleOwnerGeneration => ("staleOwnerGeneration", None, None),
            PortableCapabilityError::StaleDestinationGeneration => {
                ("staleDestinationGeneration", None, None)
            }
            PortableCapabilityError::StaleOccurrence => ("staleOccurrence", None, None),
            PortableCapabilityError::ContractMismatch => ("contractMismatch", None, None),
            PortableCapabilityError::DuplicateOwnedClaim => ("duplicateOwnedClaim", None, None),
            PortableCapabilityError::MissingOwnedClaim => ("missingOwnedClaim", None, None),
            PortableCapabilityError::ForeignRuntime => ("foreignRuntime", None, None),
            PortableCapabilityError::InvalidPacket(error) => {
                ("invalidPacket", None, Some(error.to_string()))
            }
            PortableCapabilityError::Provider(failure) => {
                ("provider", Some(failure.code), Some(failure.message))
            }
            PortableCapabilityError::ProviderPanicked { diagnostic } => {
                ("providerPanicked", None, Some(diagnostic))
            }
            PortableCapabilityError::StreamClosed => ("streamClosed", None, None),
            PortableCapabilityError::CreditOverflow => ("creditOverflow", None, None),
            PortableCapabilityError::IdentityExhausted => ("identityExhausted", None, None),
            PortableCapabilityError::TransferExhausted => ("transferExhausted", None, None),
            PortableCapabilityError::Cleanup { failure } => {
                ("cleanup", None, Some(failure.to_string()))
            }
            _ => ("unknown", None, None),
        };
        Self {
            kind,
            message,
            service: None,
            code,
            diagnostic,
        }
    }
}

/// Wire projection type `BunCapabilityHandleProjection`.
pub type BunCapabilityHandleProjection = PortableCapabilityHandleProjection;

/// Wire projection enum `PortableCapabilityHandleProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableCapabilityHandleProjection {
    /// `Ok` projection variant.
    Ok {
        /// `handle` field.
        handle: std::num::NonZeroU32,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
    },
}

/// Wire projection enum `PortableCapabilityUnitProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableCapabilityUnitProjection {
    /// `Ok` projection variant.
    Ok,
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
    },
}

/// Wire projection enum `PortableCapabilityInvokeProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableCapabilityInvokeProjection {
    /// `Ok` projection variant.
    Ok {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
        /// `receipt` field.
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

/// Wire projection struct `PortableFailureReceiptProjection`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableFailureReceiptProjection {
    /// `invocation` field.
    pub invocation: String,
    /// `provider` field.
    pub provider: Option<String>,
    /// `reference` field.
    pub reference: Option<String>,
}

impl From<PortableFailureReceipt> for PortableFailureReceiptProjection {
    fn from(receipt: PortableFailureReceipt) -> Self {
        Self {
            invocation: receipt.invocation.to_string(),
            provider: receipt.provider.map(|value| value.to_string()),
            reference: receipt.reference.map(|value| value.to_string()),
        }
    }
}

impl TryFrom<PortableFailureReceiptProjection> for PortableFailureReceipt {
    type Error = WireProjectionError;

    fn try_from(receipt: PortableFailureReceiptProjection) -> Result<Self, Self::Error> {
        let parse = |field: &'static str, value: String| {
            value.parse::<u64>().map_err(|_| {
                WireProjectionError::type_error(format!("invalid portable {field} receipt"))
            })
        };
        Ok(Self {
            invocation: parse("invocation", receipt.invocation)?,
            provider: receipt
                .provider
                .map(|value| parse("provider", value))
                .transpose()?,
            reference: receipt
                .reference
                .map(|value| parse("reference", value))
                .transpose()?,
        })
    }
}

/// Wire projection enum `PortableCapabilityStreamProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableCapabilityStreamProjection {
    /// `Ok` projection variant.
    Ok {
        /// `sender` field.
        sender: u32,
        /// `receiver` field.
        receiver: u32,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
    },
}

/// Wire projection enum `PortableCapabilityReceiveProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableCapabilityReceiveProjection {
    /// `Item` projection variant.
    Item {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Closed` projection variant.
    Closed,
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
    },
}

/// Wire projection struct `PortableCapabilitySnapshotProjection`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableCapabilitySnapshotProjection {
    /// `resources` field.
    pub resources: usize,
    /// `operations` field.
    pub operations: usize,
    /// `streams` field.
    pub streams: usize,
    /// `stream_items` field.
    pub stream_items: usize,
    /// `stream_credits` field.
    pub stream_credits: usize,
    /// `waiting_senders` field.
    pub waiting_senders: usize,
    /// `adapter_providers` field.
    pub adapter_providers: usize,
}

impl PortableCapabilitySnapshotProjection {
    /// Wire projection fn `new`.
    pub fn new(snapshot: PortableCapabilitySnapshot, adapter_providers: usize) -> Self {
        Self {
            resources: snapshot.resources,
            operations: snapshot.operations,
            streams: snapshot.streams,
            stream_items: snapshot.stream_items,
            stream_credits: snapshot.stream_credits,
            waiting_senders: snapshot.waiting_senders,
            adapter_providers,
        }
    }
}

impl From<PortableServiceError> for PortableErrorProjection {
    fn from(error: PortableServiceError) -> Self {
        let message = error.to_string();
        match error {
            PortableServiceError::ExecutionDomainUnbound => Self {
                kind: "executionDomainUnbound",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
            PortableServiceError::ExecutionDomainBindingConflict => Self {
                kind: "executionDomainBindingConflict",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
            PortableServiceError::CapabilityClaim(failure) => Self {
                message,
                ..Self::from(failure)
            },
            PortableServiceError::StaleGeneration => Self {
                kind: "staleGeneration",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
            PortableServiceError::Unavailable { service } => Self {
                kind: "unavailable",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::ContractMismatch { service } => Self {
                kind: "contractMismatch",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::DuplicatePublication { service } => Self {
                kind: "duplicatePublication",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::StaleOccurrence { service } => Self {
                kind: "staleOccurrence",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            PortableServiceError::InvalidPacket(error) => Self {
                kind: "invalidPacket",
                message,
                service: None,
                code: None,
                diagnostic: Some(error.to_string()),
            },
            PortableServiceError::Provider(failure) => Self {
                kind: "provider",
                message: failure.message,
                service: None,
                code: Some(failure.code),
                diagnostic: None,
            },
            PortableServiceError::ProviderPanicked { diagnostic } => Self {
                kind: "providerPanicked",
                message,
                service: None,
                code: None,
                diagnostic: Some(diagnostic),
            },
            PortableServiceError::ExecutionDomainReentryUnsupported { service } => Self {
                kind: "executionDomainReentryUnsupported",
                message,
                service: Some(service.as_str().into()),
                code: None,
                diagnostic: None,
            },
            _ => Self {
                kind: "unknown",
                message,
                service: None,
                code: None,
                diagnostic: None,
            },
        }
    }
}

/// Wire projection enum `PortableResolveProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableResolveProjection {
    /// `Ok` projection variant.
    Ok {
        /// `reference` field.
        reference: u32,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
    },
}

/// Wire projection enum `PortableInvokeProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableInvokeProjection {
    /// `Cancelled` projection variant.
    Cancelled,
    /// `Ok` projection variant.
    Ok {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
        /// `receipt` field.
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

/// Wire projection enum `PortableCallProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableCallProjection {
    /// `Ok` projection variant.
    Ok {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
        /// `committed` field.
        committed: bool,
        /// `receipt` field.
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

/// Wire projection enum `PortableProvideProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableProvideProjection {
    /// `Ok` projection variant.
    Ok,
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableErrorProjection,
    },
}

/// Wire projection enum `PortableEventQueryProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableEventQueryProjection {
    /// `Miss` projection variant.
    Miss,
    /// `Answer` projection variant.
    Answer {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableEventErrorProjection,
    },
}

/// Wire projection enum `PortableEventWaterfallProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableEventWaterfallProjection {
    /// `Tail` projection variant.
    Tail {
        /// `suspension` field.
        suspension: u32,
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Complete` projection variant.
    Complete {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableEventErrorProjection,
    },
}

/// Wire projection enum `PortableWaterfallTailOutcomeProjection`.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableWaterfallTailOutcomeProjection {
    /// `Ok` projection variant.
    Ok {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `code` field.
        code: String,
        /// `message` field.
        message: String,
    },
    /// `Next` projection variant.
    Next {
        /// `receipt` field.
        receipt: u32,
    },
    /// `Panic` projection variant.
    Panic {
        /// `diagnostic` field.
        diagnostic: String,
    },
}

/// Wire projection enum `PortableEventRegistrationProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableEventRegistrationProjection {
    /// `Ok` projection variant.
    Ok {
        /// `registration` field.
        registration: u32,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableEventErrorProjection,
    },
}

/// Wire projection enum `PortableEventNextProjection`.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableEventNextProjection {
    /// `Ok` projection variant.
    Ok {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `error` field.
        error: PortableEventErrorProjection,
        /// `receipt` field.
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<u32>,
    },
}

/// Wire projection struct `PortableEventErrorProjection`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableEventErrorProjection {
    /// `kind` field.
    pub kind: &'static str,
    /// `message` field.
    pub message: String,
    /// `code` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// `diagnostic` field.
    pub diagnostic: String,
    /// `receipt` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<u32>,
}

impl PortableEventErrorProjection {
    /// Wire projection fn `stale`.
    pub fn stale() -> Self {
        Self {
            kind: "staleGeneration",
            message: "foreign handle generation is stale".into(),
            code: None,
            diagnostic: "the issuing plugin generation no longer admits Event operations".into(),
            receipt: None,
        }
    }
}

impl From<PortableEventDispatchError> for PortableEventErrorProjection {
    fn from(error: PortableEventDispatchError) -> Self {
        match error {
            PortableEventDispatchError::StaleGeneration => Self::stale(),
            PortableEventDispatchError::Dispatch(error) => {
                let message = error.to_string();
                match error {
                    DispatchError::EventContractMismatch { .. } => Self {
                        kind: "contractMismatch",
                        diagnostic: message.clone(),
                        message,
                        code: None,
                        receipt: None,
                    },
                    DispatchError::InvalidPortablePacket { diagnostic } => Self {
                        kind: "invalidPacket",
                        message,
                        code: None,
                        diagnostic,
                        receipt: None,
                    },
                    DispatchError::Invocation(failure) => {
                        if let Some(domain) = failure.portable_failure() {
                            Self {
                                kind: if domain.code == "invalid-packet" {
                                    "invalidPacket"
                                } else {
                                    "listenerDomain"
                                },
                                message: domain.message.clone(),
                                code: Some(domain.code.clone()),
                                diagnostic: failure.diagnostic().into(),
                                receipt: None,
                            }
                        } else {
                            Self {
                                kind: match failure.kind() {
                                    InvocationFailureKind::Panic => "listenerPanic",
                                    InvocationFailureKind::ReturnedError => "dispatch",
                                    _ => "dispatch",
                                },
                                message,
                                code: None,
                                diagnostic: failure.diagnostic().into(),
                                receipt: None,
                            }
                        }
                    }
                    other => Self {
                        kind: "dispatch",
                        diagnostic: other.to_string(),
                        message,
                        code: None,
                        receipt: None,
                    },
                }
            }
            other => Self {
                kind: "dispatch",
                message: other.to_string(),
                code: None,
                diagnostic: other.to_string(),
                receipt: None,
            },
        }
    }
}

impl From<PortableWaterfallSuspensionError> for PortableEventErrorProjection {
    fn from(error: PortableWaterfallSuspensionError) -> Self {
        match error {
            PortableWaterfallSuspensionError::StaleGeneration => Self::stale(),
            PortableWaterfallSuspensionError::Dispatch(error) => {
                PortableEventDispatchError::Dispatch(error).into()
            }
            other => Self {
                kind: "adapter",
                message: other.to_string(),
                code: None,
                diagnostic: other.to_string(),
                receipt: None,
            },
        }
    }
}

/// Wire projection enum `PortableProviderOutcomeProjection`.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum PortableProviderOutcomeProjection {
    /// `Ok` projection variant.
    Ok {
        /// `packet` field.
        packet: PortablePacketProjection,
    },
    /// `Error` projection variant.
    Error {
        /// `code` field.
        code: String,
        /// `message` field.
        message: String,
        /// `receipt` field.
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

impl TryFrom<PortablePacketProjection> for ValuePacket {
    type Error = WireProjectionError;

    fn try_from(packet: PortablePacketProjection) -> Result<Self, Self::Error> {
        Ok(Self {
            root: packet.root,
            nodes: packet
                .nodes
                .into_iter()
                .map(PortableValueNode::try_from)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<ValuePacket> for PortablePacketProjection {
    type Error = WireProjectionError;

    fn try_from(packet: ValuePacket) -> Result<Self, Self::Error> {
        Ok(Self {
            root: packet.root,
            nodes: packet
                .nodes
                .into_iter()
                .map(PortableNodeProjection::try_from)
                .collect::<Result<_, _>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    #[test]
    fn capability_handle_and_unit_projections_are_sentinel_free() {
        let handle = NonZeroU32::new(7).expect("non-zero handle");
        let ok_handle =
            serde_json::to_value(PortableCapabilityHandleProjection::Ok { handle }).unwrap();
        assert_eq!(
            ok_handle,
            serde_json::json!({ "status": "ok", "handle": 7 })
        );

        let ok_unit = serde_json::to_value(PortableCapabilityUnitProjection::Ok).unwrap();
        assert_eq!(ok_unit, serde_json::json!({ "status": "ok" }));
        assert!(ok_unit.get("handle").is_none());

        let err_unit = serde_json::to_value(PortableCapabilityUnitProjection::Error {
            error: PortableCapabilityError::StreamClosed.into(),
        })
        .unwrap();
        assert_eq!(err_unit["status"], "error");
        assert_eq!(err_unit["error"]["kind"], "streamClosed");
    }

    #[test]
    fn packet_and_contract_projections_enforce_exact_bounds_table() {
        struct PacketCase {
            name: &'static str,
            node: PortableNodeProjection,
            expect_ok: bool,
        }
        let cases = [
            PacketCase {
                name: "unit",
                node: PortableNodeProjection::Unit,
                expect_ok: true,
            },
            PacketCase {
                name: "signed_min",
                node: PortableNodeProjection::Signed(i64::MIN.to_string()),
                expect_ok: true,
            },
            PacketCase {
                name: "signed_overflow",
                node: PortableNodeProjection::Signed("9223372036854775808".into()),
                expect_ok: false,
            },
            PacketCase {
                name: "unsigned_max",
                node: PortableNodeProjection::Unsigned(u64::MAX.to_string()),
                expect_ok: true,
            },
            PacketCase {
                name: "unsigned_negative",
                node: PortableNodeProjection::Unsigned("-1".into()),
                expect_ok: false,
            },
        ];
        for case in cases {
            let proj = PortablePacketProjection {
                root: 0,
                nodes: vec![case.node],
            };
            let converted = ValuePacket::try_from(proj);
            assert_eq!(converted.is_ok(), case.expect_ok, "case={}", case.name);
            if let Ok(core_pkt) = converted {
                let round = PortablePacketProjection::try_from(core_pkt).unwrap();
                assert_eq!(round.nodes.len(), 1, "case={}", case.name);
            }
        }

        let short_contract = PortableContractProjection {
            service: "svc".into(),
            namespace: "ns".into(),
            package: "pkg".into(),
            interface: "iface".into(),
            version: "1.0.0".into(),
            schema_sha256: vec![0u8; 31],
        };
        assert!(short_contract.into_core().is_err());
    }
}
