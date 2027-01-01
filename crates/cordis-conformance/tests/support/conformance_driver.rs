//! Shared defaultless `BackendConformanceDriver` trait and 6 orthogonal
//! capability sub-traits for Layer-3 cross-backend conformance testing
//! (`Static`, `Stabby v4`, `C-ABI v1`, `Wasm 0.4.0`, `V8`, `Embedded Bun`).
//!
//! Every trait in this module intentionally omits default method
//! implementations so any backend claiming a capability must implement its
//! entire verification surface at compile time (`Spec §2.1`).

use std::future::Future;
use std::pin::Pin;

use cordis_plugin_abi::v1::AbiStatusCode;

/// Boxed `Send` future returned by conformance driver verification methods.
pub type ConformanceFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Single row of the wildcard-free 15-branch [`AbiStatusCode`] bijection table.
#[derive(Clone, Copy, Debug)]
pub struct StatusRoundtripCase {
    /// Descriptive case name.
    pub name: &'static str,
    /// Canonical [`AbiStatusCode`] variant under test.
    pub status: AbiStatusCode,
    /// Expected raw `u32` FFI discriminant (`0..=14`).
    pub raw_u32: u32,
    /// Expected default machine-readable error code string.
    pub expected_default_code: &'static str,
}

/// Exhaustive 15-row [`AbiStatusCode`] bijection table (`0..=14`).
pub const ALL_15_STATUS_ROUNDTRIP_CASES: &[StatusRoundtripCase] = &[
    StatusRoundtripCase {
        name: "status_00_ok",
        status: AbiStatusCode::Ok,
        raw_u32: 0,
        expected_default_code: "cordis/ok",
    },
    StatusRoundtripCase {
        name: "status_01_invalid_arg",
        status: AbiStatusCode::InvalidArg,
        raw_u32: 1,
        expected_default_code: "cordis/invalid-arg",
    },
    StatusRoundtripCase {
        name: "status_02_not_found",
        status: AbiStatusCode::NotFound,
        raw_u32: 2,
        expected_default_code: "cordis/not-found",
    },
    StatusRoundtripCase {
        name: "status_03_permission_denied",
        status: AbiStatusCode::PermissionDenied,
        raw_u32: 3,
        expected_default_code: "cordis/permission-denied",
    },
    StatusRoundtripCase {
        name: "status_04_timeout",
        status: AbiStatusCode::Timeout,
        raw_u32: 4,
        expected_default_code: "cordis/timeout",
    },
    StatusRoundtripCase {
        name: "status_05_cancelled",
        status: AbiStatusCode::Cancelled,
        raw_u32: 5,
        expected_default_code: "cordis/cancelled",
    },
    StatusRoundtripCase {
        name: "status_06_backpressure_full",
        status: AbiStatusCode::BackpressureFull,
        raw_u32: 6,
        expected_default_code: "cordis/backpressure-full",
    },
    StatusRoundtripCase {
        name: "status_07_quota_exceeded",
        status: AbiStatusCode::QuotaExceeded,
        raw_u32: 7,
        expected_default_code: "cordis/quota-exceeded",
    },
    StatusRoundtripCase {
        name: "status_08_draining",
        status: AbiStatusCode::Draining,
        raw_u32: 8,
        expected_default_code: "cordis/draining",
    },
    StatusRoundtripCase {
        name: "status_09_internal",
        status: AbiStatusCode::Internal,
        raw_u32: 9,
        expected_default_code: "cordis/internal",
    },
    StatusRoundtripCase {
        name: "status_10_abi_mismatch",
        status: AbiStatusCode::AbiMismatch,
        raw_u32: 10,
        expected_default_code: "cordis/abi-mismatch",
    },
    StatusRoundtripCase {
        name: "status_11_unavailable",
        status: AbiStatusCode::Unavailable,
        raw_u32: 11,
        expected_default_code: "cordis/unavailable",
    },
    StatusRoundtripCase {
        name: "status_12_codec_unsupported",
        status: AbiStatusCode::CodecUnsupported,
        raw_u32: 12,
        expected_default_code: "cordis/codec-unsupported",
    },
    StatusRoundtripCase {
        name: "status_13_polled_after_completion",
        status: AbiStatusCode::PolledAfterCompletion,
        raw_u32: 13,
        expected_default_code: "cordis/polled-after-completion",
    },
    StatusRoundtripCase {
        name: "status_14_codec_changed",
        status: AbiStatusCode::CodecChanged,
        raw_u32: 14,
        expected_default_code: "cordis/event-codec-changed",
    },
];

/// Wildcard-free compile-time exhaustiveness witness over all 15 [`AbiStatusCode`] variants.
#[must_use]
pub const fn status_discriminant_no_wildcard(status: AbiStatusCode) -> u32 {
    match status {
        AbiStatusCode::Ok => 0,
        AbiStatusCode::InvalidArg => 1,
        AbiStatusCode::NotFound => 2,
        AbiStatusCode::PermissionDenied => 3,
        AbiStatusCode::Timeout => 4,
        AbiStatusCode::Cancelled => 5,
        AbiStatusCode::BackpressureFull => 6,
        AbiStatusCode::QuotaExceeded => 7,
        AbiStatusCode::Draining => 8,
        AbiStatusCode::Internal => 9,
        AbiStatusCode::AbiMismatch => 10,
        AbiStatusCode::Unavailable => 11,
        AbiStatusCode::CodecUnsupported => 12,
        AbiStatusCode::PolledAfterCompletion => 13,
        AbiStatusCode::CodecChanged => 14,
    }
}

/// Fault-injection modes for cross-fiber stream receiver handoff rollback testing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferFaultKind {
    /// Normal export + destination fiber claim + 100% frame delivery.
    None,
    /// Trailing field encode fails after `prepare_export_rx` before consumer attach.
    FailTrailingFieldEncode,
    /// Guest panics or traps after token rotation before returning envelope.
    PanicAfterExportBeforeReturn,
    /// Unrelated third fiber attempts to claim with a forged/stolen token.
    CrossFiberForgedClaim,
}

/// Single row of the cross-boundary stream RX transfer fault rollback table.
#[derive(Clone, Copy, Debug)]
pub struct TransferFaultCase {
    /// Case identifier.
    pub name: &'static str,
    /// Injected transfer fault mode.
    pub fault_injection: TransferFaultKind,
    /// Whether the upstream sender must immediately observe stream closure.
    pub expect_sender_observes_closed: bool,
    /// Expected active streams remaining in `HostStreamRegistry` after teardown.
    pub expect_active_streams_after_call: usize,
}

/// Canonical 4-row stream RX handoff rollback table (`Spec A8 §2.B`).
pub const STREAM_TRANSFER_FAULT_CASES: &[TransferFaultCase] = &[
    TransferFaultCase {
        name: "happy_transfer_and_consumer_attach_delivers_all_frames",
        fault_injection: TransferFaultKind::None,
        expect_sender_observes_closed: false,
        expect_active_streams_after_call: 0,
    },
    TransferFaultCase {
        name: "composite_return_second_field_encode_error_rolls_back_exported_rx",
        fault_injection: TransferFaultKind::FailTrailingFieldEncode,
        expect_sender_observes_closed: true,
        expect_active_streams_after_call: 0,
    },
    TransferFaultCase {
        name: "guest_panic_or_trap_after_token_rotation_reclaims_in_transit_stream",
        fault_injection: TransferFaultKind::PanicAfterExportBeforeReturn,
        expect_sender_observes_closed: true,
        expect_active_streams_after_call: 0,
    },
    TransferFaultCase {
        name: "forged_cross_fiber_transfer_token_claim_rejected_without_stealing_rx",
        fault_injection: TransferFaultKind::CrossFiberForgedClaim,
        expect_sender_observes_closed: true,
        expect_active_streams_after_call: 0,
    },
];

/// Deterministic 32-byte canary frame with embedded sequence number and 64-bit FNV-1a tag.
#[must_use]
pub fn build_canary_frame(seq: u32) -> [u8; 32] {
    let mut frame = [0u8; 32];
    frame[0..4].copy_from_slice(&0xC0DE_15A4_u32.wrapping_add(seq).to_le_bytes());
    frame[4..8].copy_from_slice(&seq.to_le_bytes());
    for (i, slot) in frame[8..24].iter_mut().enumerate() {
        *slot = ((seq.wrapping_mul(31).wrapping_add(i as u32)) & 0xFF) as u8;
    }
    let digest = fnv1a_64(&frame[0..24]);
    frame[24..32].copy_from_slice(&digest.to_le_bytes());
    frame
}

/// Verifies a 32-byte canary frame generated by [`build_canary_frame`].
#[must_use]
pub fn verify_canary_frame(seq: u32, bytes: &[u8]) -> bool {
    if bytes.len() != 32 {
        return false;
    }
    let expected = build_canary_frame(seq);
    bytes == expected
}

const fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

/// Base thin-waist conformance contract required of all 6 execution backends.
pub trait BackendConformanceDriver: Send + Sync {
    /// Human-readable backend identifier (e.g. `"stabby-v4"`, `"c-abi-v1"`).
    fn backend_name(&self) -> &'static str;

    /// Verifies `Pending -> Active -> Restart/Update -> Disposed` lifecycle convergence.
    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_>;

    /// Verifies concurrent `close()` while parked at a `RaceBarrier` prevents late publication.
    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_>;

    /// Verifies `ContractFingerprint(NonZeroU64)` mismatch rejection (`AbiMismatch`).
    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_>;

    /// Verifies one row of [`ALL_15_STATUS_ROUNDTRIP_CASES`] end-to-end across the ABI boundary.
    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a>;

    /// Verifies outbound `emit` event delivery and structured `log` forwarding.
    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_>;

    /// Verifies `64`-level JSON/CBOR nesting succeeds while `65`-level nesting fails closed.
    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_>;

    /// Verifies `> 4 KiB` / double-Drop guest panic or trap containment without aborting host.
    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_>;
}

/// Capability sub-trait 1/6: 4-codec (`Rkyv`, `Cbor`, `Json`, `Postcard`) roundtrip and in-place `set()`.
pub trait FullCodecConformance: BackendConformanceDriver {
    /// Verifies all 4 wire codecs roundtrip losslessly and reject trailing garbage bytes.
    fn verify_four_codec_roundtrip_and_trailing_bytes_rejection(&self) -> ConformanceFuture<'_>;

    /// Verifies atomic in-place `BridgedPublicationHandle::set` preserves `ServiceOccurrenceId`.
    fn verify_in_place_publication_set_preserves_occurrence_id(&self) -> ConformanceFuture<'_>;
}

/// Capability sub-trait 2/6: 16-byte `HostOwnedAbiBytes` alignment and zero-copy pointer identity.
pub trait ZeroCopyAlignmentConformance: BackendConformanceDriver {
    /// Verifies `HostOwnedAbiBytes::into_wire_bytes()` 16-byte alignment and zero-copy pointer identity.
    fn verify_host_owned_abi_bytes_16b_alignment_and_pointer_identity(
        &self,
    ) -> ConformanceFuture<'_>;
}

/// Capability sub-trait 3/6: `Observer` / `Responder` / `Mapper` listeners, `Once`, prefix cap, and subscribe auth.
pub trait EventListenerConformance: BackendConformanceDriver {
    /// Verifies `Observer` / `Responder` / `Mapper` fixed-snapshot dispatch and `Once` pre-consumption.
    fn verify_observer_responder_mapper_snapshot_and_once(&self) -> ConformanceFuture<'_>;

    /// Verifies closed-generation dispatch (`StaleGeneration`) vs stale registration removal.
    fn verify_closed_generation_dispatch_and_stale_registration_removal(
        &self,
    ) -> ConformanceFuture<'_>;

    /// Verifies `origin_tag` loop prevention, `4 MiB` `on_wire_prefix` cap, and `event:subscribe:<prefix>` auth.
    fn verify_origin_tag_loop_prevention_prefix_cap_and_subscribe_auth(
        &self,
    ) -> ConformanceFuture<'_>;
}

/// Capability sub-trait 4/6: `Around` waterfall onion ordering, single-shot `next`, and error preservation.
pub trait AroundWaterfallConformance: BackendConformanceDriver {
    /// Verifies `Around` onion ordering, duplicate `next` rejection, and verbatim downstream failure preservation.
    fn verify_around_onion_ordering_duplicate_next_and_downstream_error_preservation(
        &self,
    ) -> ConformanceFuture<'_>;
}

/// Capability sub-trait 5/6: credit-bounded stream backpressure, `65_536` cap, and transfer rollback.
pub trait StreamConformance: BackendConformanceDriver {
    /// Verifies initial `credit = 4` pushing 256 canary frames blocks at frame 5 and drains losslessly.
    fn verify_backpressure_blocks_at_frame_5_and_delivers_exact_256_canary_frames(
        &self,
    ) -> ConformanceFuture<'_>;

    /// Verifies `MAX_STREAM_CREDIT = 65_536` overflow fails closed without mutating existing credit.
    fn verify_max_stream_credit_65536_overflow_rejected(&self) -> ConformanceFuture<'_>;

    /// Verifies one row of [`STREAM_TRANSFER_FAULT_CASES`] reclaims unclaimed exported RX handles.
    fn verify_transfer_fault_case<'a>(
        &'a self,
        case: &'a TransferFaultCase,
    ) -> ConformanceFuture<'a>;
}

/// Capability sub-trait 6/6: `ServiceRealm` isolation, cross-generation handles, and `CallerTlsState`.
pub trait IsolationAndCallerTlsConformance: BackendConformanceDriver {
    /// Verifies cross-`ServiceRealm` invisibility and cross-generation `Scope`/`ServiceRealm` handle rejection.
    fn verify_cross_service_realm_invisibility_and_cross_generation_handle_rejection(
        &self,
    ) -> ConformanceFuture<'_>;

    /// Verifies multi-hop `A -> B -> C` caller identity/permission propagation and `Event`/`spawn_task` clearing.
    fn verify_caller_identity_and_permission_propagation_and_event_task_clearing(
        &self,
    ) -> ConformanceFuture<'_>;

    /// Verifies rejected hostcalls burn zero monotonic handle/registration slots.
    fn verify_rejected_calls_burn_zero_handles(&self) -> ConformanceFuture<'_>;
}
