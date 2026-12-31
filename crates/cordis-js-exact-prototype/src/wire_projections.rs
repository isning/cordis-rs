//! Portable request and reply representations shared by the JS backends.

use super::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PortableCapabilityOwnerProjection {
    pub(super) handle: u32,
    pub(super) descriptor: PortableContractProjection,
}

/// Explicit generated-JavaScript projection of one portable contract.
///
/// This boundary is deliberately separate from the opaque exact-JavaScript
/// Service lane. It carries the complete binary contract identity into Core.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortableContractProjection {
    pub(super) service: String,
    pub(super) namespace: String,
    pub(super) package: String,
    pub(super) interface: String,
    pub(super) version: String,
    pub(super) schema_sha256: Vec<u8>,
}

impl PortableContractProjection {
    pub(super) fn from_capability(contract: &PortableContract) -> Self {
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortableEventContractProjection {
    pub(super) event: String,
    pub(super) args: PortablePacketContractProjection,
    pub(super) output: PortablePacketContractProjection,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortablePacketContractProjection {
    pub(super) namespace: String,
    pub(super) package: String,
    pub(super) interface: String,
    pub(super) version: String,
    pub(super) schema_sha256: Vec<u8>,
}

impl PortablePacketContractProjection {
    pub(super) fn into_core(self) -> Result<PortableContract, deno_error::JsErrorBox> {
        let schema_sha256: [u8; 32] = self.schema_sha256.try_into().map_err(|_| {
            deno_error::JsErrorBox::type_error(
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
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))
    }
}

impl PortableEventContractProjection {
    pub(super) fn into_core(self) -> Result<PortableEventContract, deno_error::JsErrorBox> {
        PortableEventContract::new(self.event, self.args.into_core()?, self.output.into_core()?)
            .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))
    }
}

impl PortableContractProjection {
    pub(super) fn into_core(
        self,
    ) -> Result<(ServiceName, PortableContract), deno_error::JsErrorBox> {
        let schema_sha256: [u8; 32] = self.schema_sha256.try_into().map_err(|_| {
            deno_error::JsErrorBox::type_error(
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
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))?;
        Ok((ServiceName::new(self.service), contract))
    }
}

/// Non-JSON V8 projection of the portable packet vocabulary.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub(super) enum PortableNodeProjection {
    Unit,
    Boolean(bool),
    Signed(String),
    Unsigned(String),
    Float64(f64),
    Text(String),
    Bytes(Vec<u8>),
    Sequence(Vec<u32>),
    Fields(Vec<(String, u32)>),
    Variant(String, Option<u32>),
}

impl TryFrom<PortableNodeProjection> for PortableValueNode {
    type Error = deno_error::JsErrorBox;

    fn try_from(node: PortableNodeProjection) -> Result<Self, Self::Error> {
        Ok(match node {
            PortableNodeProjection::Unit => Self::Unit,
            PortableNodeProjection::Boolean(value) => Self::Boolean(value),
            PortableNodeProjection::Signed(value) => Self::Signed(value.parse().map_err(|_| {
                deno_error::JsErrorBox::type_error("portable signed value is not an i64")
            })?),
            PortableNodeProjection::Unsigned(value) => {
                Self::Unsigned(value.parse().map_err(|_| {
                    deno_error::JsErrorBox::type_error("portable unsigned value is not a u64")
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
    type Error = deno_error::JsErrorBox;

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
                return Err(deno_error::JsErrorBox::type_error(
                    "portable response contains an unsupported node kind",
                ));
            }
        })
    }
}

#[cfg(feature = "v8")]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortablePacketProjection {
    pub(super) root: u32,
    pub(super) nodes: Vec<PortableNodeProjection>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortableErrorProjection {
    pub(super) kind: &'static str,
    pub(super) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) diagnostic: Option<String>,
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

#[cfg(all(target_os = "linux", feature = "bun-catalog"))]
pub(super) type BunCapabilityHandleProjection = PortableCapabilityHandleProjection;

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableCapabilityHandleProjection {
    Ok { handle: std::num::NonZeroU32 },
    Error { error: PortableErrorProjection },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableCapabilityUnitProjection {
    Ok,
    Error { error: PortableErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableCapabilityInvokeProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableErrorProjection,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortableFailureReceiptProjection {
    pub(super) invocation: String,
    pub(super) provider: Option<String>,
    pub(super) reference: Option<String>,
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
    type Error = deno_error::JsErrorBox;

    fn try_from(receipt: PortableFailureReceiptProjection) -> Result<Self, Self::Error> {
        let parse = |field: &'static str, value: String| {
            value.parse::<u64>().map_err(|_| {
                deno_error::JsErrorBox::type_error(format!("invalid portable {field} receipt"))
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

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableCapabilityStreamProjection {
    Ok { sender: u32, receiver: u32 },
    Error { error: PortableErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableCapabilityReceiveProjection {
    Item { packet: PortablePacketProjection },
    Closed,
    Error { error: PortableErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortableCapabilitySnapshotProjection {
    pub(super) resources: usize,
    pub(super) operations: usize,
    pub(super) streams: usize,
    pub(super) stream_items: usize,
    pub(super) stream_credits: usize,
    pub(super) waiting_senders: usize,
    pub(super) adapter_providers: usize,
}

#[cfg(feature = "v8")]
impl PortableCapabilitySnapshotProjection {
    pub(super) fn new(snapshot: PortableCapabilitySnapshot, adapter_providers: usize) -> Self {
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

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableResolveProjection {
    Ok { reference: u32 },
    Error { error: PortableErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableInvokeProjection {
    Cancelled,
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableErrorProjection,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableCallProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableErrorProjection,
        committed: bool,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableProvideProjection {
    Ok,
    Error { error: PortableErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableEventQueryProjection {
    Miss,
    Answer { packet: PortablePacketProjection },
    Error { error: PortableEventErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableEventWaterfallProjection {
    Tail {
        suspension: u32,
        packet: PortablePacketProjection,
    },
    Complete {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableEventErrorProjection,
    },
}

#[cfg(feature = "v8")]
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableWaterfallTailOutcomeProjection {
    Ok { packet: PortablePacketProjection },
    Error { code: String, message: String },
    Next { receipt: u32 },
    Panic { diagnostic: String },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableEventRegistrationProjection {
    Ok { registration: u32 },
    Error { error: PortableEventErrorProjection },
}

#[cfg(feature = "v8")]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableEventNextProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        error: PortableEventErrorProjection,
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<u32>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PortableEventErrorProjection {
    pub(super) kind: &'static str,
    pub(super) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) code: Option<String>,
    pub(super) diagnostic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) receipt: Option<u32>,
}

impl PortableEventErrorProjection {
    pub(super) fn stale() -> Self {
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

#[cfg(feature = "v8")]
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum PortableProviderOutcomeProjection {
    Ok {
        packet: PortablePacketProjection,
    },
    Error {
        code: String,
        message: String,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[cfg(feature = "v8")]
impl TryFrom<PortablePacketProjection> for ValuePacket {
    type Error = deno_error::JsErrorBox;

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

#[cfg(feature = "v8")]
impl TryFrom<ValuePacket> for PortablePacketProjection {
    type Error = deno_error::JsErrorBox;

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
