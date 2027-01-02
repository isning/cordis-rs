//! Canonical 15-branch [`AbiStatusCode`] 1-to-1 bijection, fail-closed wire
//! codec conversions, and unified cross-backend error mapping for
//! `cordis-executor`.
//!
//! Eliminates per-backend ad-hoc status tables and `.unwrap_or(WireCodec::Json)`
//! silent fallbacks across `stabby_executor`, `c_abi_executor`, `wasm_executor`,
//! `dual_lane`, and `stream`.

use cordis_core::__internal::PortableCapabilityError;
use cordis_core::event::WireCodecId;
use cordis_core::service::{
    ExecutorLocalLookupError, ExecutorLocalPublishError, MultiLaneControlError,
    MultiLanePublishError, MultiLaneSetError, PortableFailureStatus, PortableServiceError,
    PortableServiceFailure, ServiceLookupError, ServicePublishError,
};
use cordis_plugin_abi::v1::{AbiError, AbiStatusCode, IntoBoundedString, WireCodec};

use crate::async_boundary::BoundaryError;
use crate::dual_lane::{CodecId, CodecNegotiationError, CodecServiceError, NativeAbiError};
use crate::foreign::{
    ForeignEventRegistrationError, ForeignHandleError, ForeignWireDispatchError,
    RootServiceInitError,
};
use crate::stream::CordisStreamError;

/// Exhaustive 14-non-`Ok` conversion from [`PortableFailureStatus`] (`1..=14`)
/// to [`AbiStatusCode`] (`1..=14`).
#[must_use]
pub const fn portable_failure_to_abi_status(status: PortableFailureStatus) -> AbiStatusCode {
    match status {
        PortableFailureStatus::InvalidArg => AbiStatusCode::InvalidArg,
        PortableFailureStatus::NotFound => AbiStatusCode::NotFound,
        PortableFailureStatus::PermissionDenied => AbiStatusCode::PermissionDenied,
        PortableFailureStatus::Timeout => AbiStatusCode::Timeout,
        PortableFailureStatus::Cancelled => AbiStatusCode::Cancelled,
        PortableFailureStatus::BackpressureFull => AbiStatusCode::BackpressureFull,
        PortableFailureStatus::QuotaExceeded => AbiStatusCode::QuotaExceeded,
        PortableFailureStatus::Draining => AbiStatusCode::Draining,
        PortableFailureStatus::Internal => AbiStatusCode::Internal,
        PortableFailureStatus::AbiMismatch => AbiStatusCode::AbiMismatch,
        PortableFailureStatus::Unavailable => AbiStatusCode::Unavailable,
        PortableFailureStatus::CodecUnsupported => AbiStatusCode::CodecUnsupported,
        PortableFailureStatus::PolledAfterCompletion => AbiStatusCode::PolledAfterCompletion,
        PortableFailureStatus::CodecChanged => AbiStatusCode::CodecChanged,
        _ => AbiStatusCode::Internal,
    }
}

/// Exhaustive 15-branch conversion from [`AbiStatusCode`] (`0..=14`) to
/// `Option<PortableFailureStatus>` (`None` for [`AbiStatusCode::Ok`]), written
/// without `_ =>` wildcards.
#[must_use]
pub const fn abi_status_to_portable_failure(
    status: AbiStatusCode,
) -> Option<PortableFailureStatus> {
    match status {
        AbiStatusCode::Ok => None,
        AbiStatusCode::InvalidArg => Some(PortableFailureStatus::InvalidArg),
        AbiStatusCode::NotFound => Some(PortableFailureStatus::NotFound),
        AbiStatusCode::PermissionDenied => Some(PortableFailureStatus::PermissionDenied),
        AbiStatusCode::Timeout => Some(PortableFailureStatus::Timeout),
        AbiStatusCode::Cancelled => Some(PortableFailureStatus::Cancelled),
        AbiStatusCode::BackpressureFull => Some(PortableFailureStatus::BackpressureFull),
        AbiStatusCode::QuotaExceeded => Some(PortableFailureStatus::QuotaExceeded),
        AbiStatusCode::Draining => Some(PortableFailureStatus::Draining),
        AbiStatusCode::Internal => Some(PortableFailureStatus::Internal),
        AbiStatusCode::AbiMismatch => Some(PortableFailureStatus::AbiMismatch),
        AbiStatusCode::Unavailable => Some(PortableFailureStatus::Unavailable),
        AbiStatusCode::CodecUnsupported => Some(PortableFailureStatus::CodecUnsupported),
        AbiStatusCode::PolledAfterCompletion => Some(PortableFailureStatus::PolledAfterCompletion),
        AbiStatusCode::CodecChanged => Some(PortableFailureStatus::CodecChanged),
    }
}

/// Constructs a `64 KiB`-bounded [`PortableServiceFailure`] preserving the
/// exact [`AbiStatusCode`] discriminant and canonical `default_code()`.
#[must_use]
pub fn core_psf(status: AbiStatusCode, message: impl IntoBoundedString) -> PortableServiceFailure {
    PortableServiceFailure {
        code: status.default_code().to_owned(),
        message: message.into_bounded_string(),
        receipt: None,
        status: abi_status_to_portable_failure(status),
    }
}

/// Resolves the canonical [`AbiStatusCode`] of a [`PortableServiceFailure`]:
/// explicit `failure.status` takes priority, followed by strict 15-branch
/// [`AbiStatusCode::from_code`], falling back to [`AbiStatusCode::Internal`].
#[must_use]
pub fn status_from_portable_failure(failure: &PortableServiceFailure) -> AbiStatusCode {
    if let Some(explicit) = failure.status {
        return portable_failure_to_abi_status(explicit);
    }
    match AbiStatusCode::from_code(failure.code.as_str()) {
        Some(AbiStatusCode::Ok) | None => AbiStatusCode::Internal,
        Some(non_ok) => non_ok,
    }
}

/// Converts a [`PortableServiceFailure`] into an [`AbiError`] without losing
/// its status discriminant or custom diagnostic code.
#[must_use]
pub fn portable_failure_to_abi_error(failure: &PortableServiceFailure) -> AbiError {
    let status = status_from_portable_failure(failure);
    let code = if failure.code.is_empty() {
        status.default_code()
    } else {
        failure.code.as_str()
    };
    AbiError::new(status, code, failure.message.as_str())
}

/// Converts an [`AbiError`] into a [`PortableServiceFailure`] preserving status,
/// code, and bounded message.
#[must_use]
pub fn abi_error_to_portable_failure(err: &AbiError) -> PortableServiceFailure {
    let code = if err.code.is_empty() {
        err.status.default_code().to_owned()
    } else {
        err.code.as_str().into_bounded_string()
    };
    PortableServiceFailure {
        code,
        message: err.message.as_str().into_bounded_string(),
        receipt: None,
        status: abi_status_to_portable_failure(err.status),
    }
}

/// Strict fail-closed conversion from `cordis_core::event::WireCodecId` to
/// [`WireCodec`], returning [`AbiStatusCode::CodecUnsupported`] on unknown bits.
pub fn try_wire_codec(id: WireCodecId) -> Result<WireCodec, AbiError> {
    WireCodec::try_from(id)
}

/// Strict fail-closed conversion from `cordis_core::event::WireCodecId` to
/// [`CodecId`], returning [`AbiStatusCode::CodecUnsupported`] on unknown bits.
pub fn try_dual_codec(id: WireCodecId) -> Result<CodecId, AbiError> {
    CodecId::from_bit(u8::from(id)).ok_or_else(|| {
        AbiError::codec_unsupported(format!(
            "unsupported cordis-core wire codec bit: {:#04x}",
            u8::from(id)
        ))
    })
}

/// Total lossless conversion from [`WireCodec`] to [`CodecId`].
#[must_use]
pub const fn wire_codec_to_dual(codec: WireCodec) -> CodecId {
    match codec {
        WireCodec::Json => CodecId::Json,
        WireCodec::Cbor => CodecId::Cbor,
        WireCodec::Rkyv => CodecId::Rkyv,
        WireCodec::Postcard => CodecId::Postcard,
    }
}

/// Total lossless conversion from [`CodecId`] to [`WireCodec`].
#[must_use]
pub const fn dual_codec_to_wire(codec: CodecId) -> WireCodec {
    match codec {
        CodecId::Json => WireCodec::Json,
        CodecId::Cbor => WireCodec::Cbor,
        CodecId::Rkyv => WireCodec::Rkyv,
        CodecId::Postcard => WireCodec::Postcard,
    }
}

/// Total lossless conversion from [`CodecId`] to [`WireCodecId`].
#[must_use]
pub fn dual_codec_to_wire_id(codec: CodecId) -> WireCodecId {
    WireCodecId::from(dual_codec_to_wire(codec))
}

/// Maps a [`PortableCapabilityError`] to an [`AbiError`].
#[must_use]
pub fn map_portable_capability_error(err: &PortableCapabilityError) -> AbiError {
    let status = match err {
        PortableCapabilityError::ExecutionDomainUnbound
        | PortableCapabilityError::ExecutionDomainReentryUnsupported
        | PortableCapabilityError::StaleGeneration
        | PortableCapabilityError::StaleOwnerGeneration
        | PortableCapabilityError::StaleDestinationGeneration
        | PortableCapabilityError::StaleOccurrence
        | PortableCapabilityError::StreamClosed => AbiStatusCode::Unavailable,
        PortableCapabilityError::ExecutionDomainBindingConflict
        | PortableCapabilityError::ContractMismatch => AbiStatusCode::AbiMismatch,
        PortableCapabilityError::DuplicateOwnedClaim
        | PortableCapabilityError::MissingOwnedClaim
        | PortableCapabilityError::ForeignRuntime
        | PortableCapabilityError::InvalidPacket(_) => AbiStatusCode::InvalidArg,
        PortableCapabilityError::CreditOverflow
        | PortableCapabilityError::IdentityExhausted
        | PortableCapabilityError::TransferExhausted => AbiStatusCode::QuotaExceeded,
        PortableCapabilityError::Provider(failure) => {
            return portable_failure_to_abi_error(failure);
        }
        PortableCapabilityError::ProviderPanicked { .. }
        | PortableCapabilityError::Cleanup { .. } => AbiStatusCode::Internal,
        _ => AbiStatusCode::Internal,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`PortableServiceError`] to an [`AbiError`].
#[must_use]
pub fn map_portable_service_error(err: &PortableServiceError) -> AbiError {
    let status = match err {
        PortableServiceError::Unavailable { .. } => AbiStatusCode::NotFound,
        PortableServiceError::ExecutionDomainUnbound
        | PortableServiceError::ExecutionDomainReentryUnsupported { .. }
        | PortableServiceError::StaleGeneration
        | PortableServiceError::StaleOccurrence { .. } => AbiStatusCode::Unavailable,
        PortableServiceError::ExecutionDomainBindingConflict
        | PortableServiceError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
        PortableServiceError::DuplicatePublication { .. }
        | PortableServiceError::InvalidPacket(_) => AbiStatusCode::InvalidArg,
        PortableServiceError::CapabilityClaim(cap_err) => {
            return map_portable_capability_error(cap_err);
        }
        PortableServiceError::Provider(failure) => return portable_failure_to_abi_error(failure),
        PortableServiceError::ProviderPanicked { .. } => AbiStatusCode::Internal,
        _ => AbiStatusCode::Internal,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`CodecServiceError`] to an [`AbiError`].
#[must_use]
pub fn map_codec_service_error(err: &CodecServiceError) -> AbiError {
    match err {
        CodecServiceError::Service(svc_err) => map_portable_service_error(svc_err),
        CodecServiceError::Negotiation(CodecNegotiationError::NoCommonCodec { .. }) => {
            AbiError::codec_unsupported(err.to_string())
        }
        CodecServiceError::MalformedEnvelope { .. } | CodecServiceError::EncodeFailed { .. } => {
            AbiError::invalid_arg(err.to_string())
        }
        CodecServiceError::ResponseCodecMismatch { .. } => AbiError::abi_mismatch(err.to_string()),
    }
}

/// Maps a [`MultiLanePublishError`] to an [`AbiError`].
#[must_use]
pub fn map_multi_lane_publish_error(err: &MultiLanePublishError) -> AbiError {
    let status = match err {
        MultiLanePublishError::InactiveContext
        | MultiLanePublishError::StaleExecutorLocalValue { .. } => AbiStatusCode::Unavailable,
        MultiLanePublishError::EmptyPayload { .. }
        | MultiLanePublishError::DuplicatePublication { .. }
        | MultiLanePublishError::ExecutorLocalValueGenerationMismatch { .. } => {
            AbiStatusCode::InvalidArg
        }
        MultiLanePublishError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
        _ => AbiStatusCode::Unavailable,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`MultiLaneSetError`] to an [`AbiError`].
#[must_use]
pub fn map_multi_lane_set_error(err: &MultiLaneSetError) -> AbiError {
    let status = match err {
        MultiLaneSetError::EmptyPayload { .. }
        | MultiLaneSetError::ExecutorLocalValueGenerationMismatch { .. } => {
            AbiStatusCode::InvalidArg
        }
        MultiLaneSetError::StalePublication { .. } => AbiStatusCode::NotFound,
        MultiLaneSetError::MutationClosed { .. } => AbiStatusCode::Draining,
        MultiLaneSetError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
        MultiLaneSetError::StaleExecutorLocalValue { .. } => AbiStatusCode::Unavailable,
        _ => AbiStatusCode::Unavailable,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`MultiLaneControlError`] to an [`AbiError`].
#[must_use]
pub fn map_multi_lane_control_error(err: &MultiLaneControlError) -> AbiError {
    let status = match err {
        MultiLaneControlError::StalePublication { .. } => AbiStatusCode::NotFound,
        MultiLaneControlError::MutationClosed { .. } => AbiStatusCode::Draining,
        _ => AbiStatusCode::Unavailable,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`ServicePublishError`] to an [`AbiError`].
#[must_use]
pub fn map_service_publish_error(err: &ServicePublishError) -> AbiError {
    let status = match err {
        ServicePublishError::InactiveContext => AbiStatusCode::Unavailable,
        ServicePublishError::DuplicatePublication { .. } => AbiStatusCode::InvalidArg,
        ServicePublishError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
        _ => AbiStatusCode::Internal,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`ServiceLookupError`] to an [`AbiError`].
#[must_use]
pub fn map_service_lookup_error(err: &ServiceLookupError) -> AbiError {
    let status = match err {
        ServiceLookupError::Unavailable { .. } => AbiStatusCode::NotFound,
        ServiceLookupError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
        _ => AbiStatusCode::Unavailable,
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`NativeAbiError`] to an [`AbiError`].
#[must_use]
pub fn map_native_abi_error(err: &NativeAbiError) -> AbiError {
    let status = match err {
        NativeAbiError::StaleGeneration | NativeAbiError::EndpointRetired => {
            AbiStatusCode::Unavailable
        }
        NativeAbiError::TypeMismatch => AbiStatusCode::AbiMismatch,
        NativeAbiError::Publish(pub_err) => match pub_err {
            ExecutorLocalPublishError::StaleGeneration
            | ExecutorLocalPublishError::StaleValue { .. } => AbiStatusCode::Unavailable,
            ExecutorLocalPublishError::DuplicatePublication { .. }
            | ExecutorLocalPublishError::ValueGenerationMismatch { .. } => {
                AbiStatusCode::InvalidArg
            }
            ExecutorLocalPublishError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
            _ => AbiStatusCode::Internal,
        },
        NativeAbiError::Lookup(look_err) => match look_err {
            ExecutorLocalLookupError::Unavailable { .. } => AbiStatusCode::NotFound,
            ExecutorLocalLookupError::ContractMismatch { .. } => AbiStatusCode::AbiMismatch,
            ExecutorLocalLookupError::StaleGeneration => AbiStatusCode::Unavailable,
            _ => AbiStatusCode::Unavailable,
        },
        NativeAbiError::Handle(h) => return map_foreign_handle_error(h),
    };
    AbiError::new(status, status.default_code(), err.to_string())
}

/// Maps a [`CordisStreamError`] to an [`AbiError`].
#[must_use]
pub fn map_stream_error(err: &CordisStreamError) -> AbiError {
    match err {
        CordisStreamError::MaxConcurrentStreamsExceeded { .. }
        | CordisStreamError::FrameTooLarge { .. } => AbiError::new(
            AbiStatusCode::QuotaExceeded,
            AbiStatusCode::QuotaExceeded.default_code(),
            err.to_string(),
        ),
        CordisStreamError::Codec(_) => AbiError::invalid_arg(err.to_string()),
        CordisStreamError::Capability(cap_err) => map_portable_capability_error(cap_err),
        CordisStreamError::Closed => AbiError::unavailable(err.to_string()),
        CordisStreamError::InvalidHandle(_) => AbiError::not_found(err.to_string()),
    }
}

/// Maps a [`BoundaryError`] to an [`AbiError`].
#[must_use]
pub fn map_boundary_error(err: &BoundaryError) -> AbiError {
    match err {
        BoundaryError::StaleGeneration => AbiError::draining(err.to_string()),
        BoundaryError::Cancelled => AbiError::new(
            AbiStatusCode::Cancelled,
            AbiStatusCode::Cancelled.default_code(),
            err.to_string(),
        ),
        BoundaryError::Panicked { .. } => AbiError::plugin_panicked(err.to_string()),
        BoundaryError::Context(h) => map_foreign_handle_error(h),
    }
}

/// Maps a [`ForeignHandleError`] to an [`AbiError`].
#[must_use]
pub fn map_foreign_handle_error(err: &ForeignHandleError) -> AbiError {
    match err {
        ForeignHandleError::StaleGeneration => AbiError::draining(err.to_string()),
        ForeignHandleError::Core(_) => AbiError::invalid_arg(err.to_string()),
    }
}

/// Maps a [`ForeignWireDispatchError`] to an [`AbiError`].
#[must_use]
pub fn map_foreign_wire_dispatch_error(err: &ForeignWireDispatchError) -> AbiError {
    match err {
        ForeignWireDispatchError::StaleGeneration => AbiError::draining(err.to_string()),
        ForeignWireDispatchError::Dispatch(dispatch_err) => AbiError::from(dispatch_err),
    }
}

/// Maps a [`ForeignEventRegistrationError`] to an [`AbiError`].
#[must_use]
pub fn map_foreign_event_registration_error(err: &ForeignEventRegistrationError) -> AbiError {
    match err {
        ForeignEventRegistrationError::StaleGeneration => AbiError::draining(err.to_string()),
        ForeignEventRegistrationError::Registration(reg_err) => AbiError::from(reg_err),
    }
}

/// Maps a [`RootServiceInitError`] to an [`AbiError`].
#[must_use]
pub fn map_root_service_init_error(err: &RootServiceInitError) -> AbiError {
    match err {
        RootServiceInitError::StaleGeneration => AbiError::draining(err.to_string()),
        RootServiceInitError::Publish(pub_err) => map_service_publish_error(pub_err),
        RootServiceInitError::Lookup(look_err) => map_service_lookup_error(look_err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // 1. Runner & Rig
    // =========================================================================

    struct StatusBijectionCase {
        abi_status: AbiStatusCode,
        raw: u32,
        code: &'static str,
        portable_failure: Option<PortableFailureStatus>,
    }

    const fn exhaustive_bijection_row(status: AbiStatusCode) -> StatusBijectionCase {
        // Zero `_ =>` wildcards: locks all 15 AbiStatusCode branches at compile time.
        match status {
            AbiStatusCode::Ok => StatusBijectionCase {
                abi_status: status,
                raw: 0,
                code: "cordis/ok",
                portable_failure: None,
            },
            AbiStatusCode::InvalidArg => StatusBijectionCase {
                abi_status: status,
                raw: 1,
                code: "cordis/invalid-arg",
                portable_failure: Some(PortableFailureStatus::InvalidArg),
            },
            AbiStatusCode::NotFound => StatusBijectionCase {
                abi_status: status,
                raw: 2,
                code: "cordis/not-found",
                portable_failure: Some(PortableFailureStatus::NotFound),
            },
            AbiStatusCode::PermissionDenied => StatusBijectionCase {
                abi_status: status,
                raw: 3,
                code: "cordis/permission-denied",
                portable_failure: Some(PortableFailureStatus::PermissionDenied),
            },
            AbiStatusCode::Timeout => StatusBijectionCase {
                abi_status: status,
                raw: 4,
                code: "cordis/timeout",
                portable_failure: Some(PortableFailureStatus::Timeout),
            },
            AbiStatusCode::Cancelled => StatusBijectionCase {
                abi_status: status,
                raw: 5,
                code: "cordis/cancelled",
                portable_failure: Some(PortableFailureStatus::Cancelled),
            },
            AbiStatusCode::BackpressureFull => StatusBijectionCase {
                abi_status: status,
                raw: 6,
                code: "cordis/backpressure-full",
                portable_failure: Some(PortableFailureStatus::BackpressureFull),
            },
            AbiStatusCode::QuotaExceeded => StatusBijectionCase {
                abi_status: status,
                raw: 7,
                code: "cordis/quota-exceeded",
                portable_failure: Some(PortableFailureStatus::QuotaExceeded),
            },
            AbiStatusCode::Draining => StatusBijectionCase {
                abi_status: status,
                raw: 8,
                code: "cordis/draining",
                portable_failure: Some(PortableFailureStatus::Draining),
            },
            AbiStatusCode::Internal => StatusBijectionCase {
                abi_status: status,
                raw: 9,
                code: "cordis/internal",
                portable_failure: Some(PortableFailureStatus::Internal),
            },
            AbiStatusCode::AbiMismatch => StatusBijectionCase {
                abi_status: status,
                raw: 10,
                code: "cordis/abi-mismatch",
                portable_failure: Some(PortableFailureStatus::AbiMismatch),
            },
            AbiStatusCode::Unavailable => StatusBijectionCase {
                abi_status: status,
                raw: 11,
                code: "cordis/unavailable",
                portable_failure: Some(PortableFailureStatus::Unavailable),
            },
            AbiStatusCode::CodecUnsupported => StatusBijectionCase {
                abi_status: status,
                raw: 12,
                code: "cordis/codec-unsupported",
                portable_failure: Some(PortableFailureStatus::CodecUnsupported),
            },
            AbiStatusCode::PolledAfterCompletion => StatusBijectionCase {
                abi_status: status,
                raw: 13,
                code: "cordis/polled-after-completion",
                portable_failure: Some(PortableFailureStatus::PolledAfterCompletion),
            },
            AbiStatusCode::CodecChanged => StatusBijectionCase {
                abi_status: status,
                raw: 14,
                code: "cordis/event-codec-changed",
                portable_failure: Some(PortableFailureStatus::CodecChanged),
            },
        }
    }

    // =========================================================================
    // 2. Positive & Single-Field Perturbation Table
    // =========================================================================

    #[test]
    fn fifteen_branch_status_bijection_roundtrips_symmetrically() {
        let mut failures = Vec::new();
        for status in AbiStatusCode::ALL {
            let row = exhaustive_bijection_row(status);
            if status as u32 != row.raw {
                failures.push(format!(
                    "{status:?}: expected raw {}, got {}",
                    row.raw, status as u32
                ));
            }
            if status.default_code() != row.code {
                failures.push(format!(
                    "{status:?}: code mismatch {}",
                    status.default_code()
                ));
            }
            if AbiStatusCode::from_code(row.code) != Some(row.abi_status) {
                failures.push(format!("{status:?}: from_code failed for {}", row.code));
            }
            let pf = abi_status_to_portable_failure(status);
            if pf != row.portable_failure {
                failures.push(format!("{status:?}: portable_failure mismatch {pf:?}"));
            }
            if let Some(non_ok) = pf {
                if portable_failure_to_abi_status(non_ok) != status {
                    failures.push(format!("{status:?}: reverse portable_failure failed"));
                }
                let psf = core_psf(status, "msg");
                let abi_err = portable_failure_to_abi_error(&psf);
                if abi_err.status != status || abi_err.code.as_str() != row.code {
                    failures.push(format!(
                        "{status:?}: core_psf -> AbiError mismatch {abi_err:?}"
                    ));
                }
                let round = abi_error_to_portable_failure(&abi_err);
                if round.status != Some(non_ok) || round.code != row.code {
                    failures.push(format!("{status:?}: AbiError -> PSF mismatch {round:?}"));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "15-branch status bijection failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn wire_and_dual_codec_conversions_preserve_all_four_codecs() {
        for (wire, dual) in [
            (WireCodec::Json, CodecId::Json),
            (WireCodec::Cbor, CodecId::Cbor),
            (WireCodec::Rkyv, CodecId::Rkyv),
            (WireCodec::Postcard, CodecId::Postcard),
        ] {
            assert_eq!(wire_codec_to_dual(wire), dual);
            assert_eq!(dual_codec_to_wire(dual), wire);
            let core_id = dual_codec_to_wire_id(dual);
            assert_eq!(try_wire_codec(core_id).unwrap(), wire);
            assert_eq!(try_dual_codec(core_id).unwrap(), dual);
        }
    }

    // =========================================================================
    // 3. Boundary & Fail-Closed Table
    // =========================================================================

    #[test]
    fn unknown_wire_codec_bits_and_non_canonical_failure_codes_fail_closed() {
        for bit in [1u8 << 4, 1u8 << 5, 1u8 << 6, 1u8 << 7] {
            let core_id = WireCodecId::from_bit(bit).expect("single upper bit");
            assert_eq!(
                try_wire_codec(core_id).unwrap_err().status,
                AbiStatusCode::CodecUnsupported
            );
            assert_eq!(
                try_dual_codec(core_id).unwrap_err().status,
                AbiStatusCode::CodecUnsupported
            );
        }

        let unknown_psf = PortableServiceFailure {
            code: "custom/domain-failure".to_owned(),
            message: "custom".to_owned(),
            receipt: None,
            status: None,
        };
        let mapped = portable_failure_to_abi_error(&unknown_psf);
        assert_eq!(mapped.status, AbiStatusCode::Internal);
        assert_eq!(mapped.code.as_str(), "custom/domain-failure");

        let ok_spoof_psf = PortableServiceFailure {
            code: "cordis/ok".to_owned(),
            message: "cannot spoof Ok on failure path".to_owned(),
            receipt: None,
            status: None,
        };
        assert_eq!(
            status_from_portable_failure(&ok_spoof_psf),
            AbiStatusCode::Internal
        );
    }

    // =========================================================================
    // 4. Concurrency / Resource / Complexity Probes
    // =========================================================================

    #[test]
    fn core_psf_pre_truncates_oversized_diagnostics_to_64_kib_utf8_boundary() {
        let limit = cordis_plugin_abi::v1::BoundaryLimits::DEFAULT.max_error_message_bytes;
        let mut huge = "a".repeat(limit - 1);
        huge.push('🦀'); // 4-byte emoji straddling 64 KiB boundary
        let psf = core_psf(AbiStatusCode::QuotaExceeded, huge);
        assert_eq!(psf.status, Some(PortableFailureStatus::QuotaExceeded));
        assert_eq!(psf.message.len(), limit - 1);
    }
}
