//! In-crate exhaustive inventories of the public vocabularies that are
//! `#[non_exhaustive]` for downstream crates.
//!
//! Downstream matches must carry a wildcard arm, so the compiler no longer
//! guards the normative inventories there. Inside this crate
//! `#[non_exhaustive]` has no effect, so each `match` below fails to compile
//! when a variant is added or removed without a deliberate update here. Field
//! patterns use `..` on purpose: only the variant inventory is normative, and
//! growing a record variant's fields stays additive.

use crate::effect::EffectFailureKind;
use crate::event::{
    DispatchErrorKind, DispatchOutcomeKind, EventOperation, InvocationFailureKind,
    ListenerRegistrationErrorKind, ListenerRole, Routing, WireBytes,
};
use crate::lifecycle::{LifecycleOperation, PluginFailureKind};
use crate::observation::{ObservationRouting, RuntimeObservation};
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use crate::service::PortableFailureStatus;

fn record_category(record: &RuntimeObservation) -> &'static str {
    match record {
        RuntimeObservation::FiberResidency { .. } => "FiberResidency",
        RuntimeObservation::FiberState { .. } => "FiberState",
        RuntimeObservation::ServiceVisibility { .. } => "ServiceVisibility",
        RuntimeObservation::ListenerRegistration { .. } => "ListenerRegistration",
        RuntimeObservation::DispatchCompleted { .. } => "DispatchCompleted",
    }
}

fn lifecycle_operation(value: LifecycleOperation) -> &'static str {
    match value {
        LifecycleOperation::Ready => "Ready",
        LifecycleOperation::WaitState => "WaitState",
        LifecycleOperation::Restart => "Restart",
        LifecycleOperation::Update => "Update",
        LifecycleOperation::EraSwap => "EraSwap",
        LifecycleOperation::Dispose => "Dispose",
        LifecycleOperation::RemovePlugins => "RemovePlugins",
    }
}

fn plugin_failure_kind(value: PluginFailureKind) -> &'static str {
    match value {
        PluginFailureKind::ReturnedError => "ReturnedError",
        PluginFailureKind::Panic => "Panic",
    }
}

fn effect_failure_kind(value: EffectFailureKind) -> &'static str {
    match value {
        EffectFailureKind::ReturnedError => "ReturnedError",
        EffectFailureKind::Panic => "Panic",
    }
}

fn invocation_failure_kind(value: InvocationFailureKind) -> &'static str {
    match value {
        InvocationFailureKind::ReturnedError => "ReturnedError",
        InvocationFailureKind::Panic => "Panic",
    }
}

fn dispatch_outcome_kind(value: DispatchOutcomeKind) -> &'static str {
    match value {
        DispatchOutcomeKind::Completed => "Completed",
        DispatchOutcomeKind::Answered => "Answered",
        DispatchOutcomeKind::Missed => "Missed",
        DispatchOutcomeKind::Failed => "Failed",
    }
}

fn dispatch_error_kind(value: DispatchErrorKind) -> &'static str {
    match value {
        DispatchErrorKind::ContractMismatch => "ContractMismatch",
        DispatchErrorKind::InvalidPortablePacket => "InvalidPortablePacket",
        DispatchErrorKind::ReentryUnavailable => "ReentryUnavailable",
        DispatchErrorKind::ForeignScope => "ForeignScope",
        DispatchErrorKind::IncompatibleRole => "IncompatibleRole",
        DispatchErrorKind::WireCodecUnsupported => "WireCodecUnsupported",
        DispatchErrorKind::InvocationFailure => "InvocationFailure",
        DispatchErrorKind::ParallelFailure => "ParallelFailure",
    }
}

fn listener_registration_error_kind(value: ListenerRegistrationErrorKind) -> &'static str {
    match value {
        ListenerRegistrationErrorKind::InactiveContext => "InactiveContext",
        ListenerRegistrationErrorKind::ContractMismatch => "ContractMismatch",
        ListenerRegistrationErrorKind::RoleMismatch => "RoleMismatch",
    }
}

fn wire_bytes_kind(value: &WireBytes) -> &'static str {
    match value {
        WireBytes::Shared(_) => "Shared",
        WireBytes::Owned(_) => "Owned",
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
fn portable_failure_status(value: PortableFailureStatus) -> u8 {
    match value {
        PortableFailureStatus::InvalidArg => 1,
        PortableFailureStatus::NotFound => 2,
        PortableFailureStatus::PermissionDenied => 3,
        PortableFailureStatus::Timeout => 4,
        PortableFailureStatus::Cancelled => 5,
        PortableFailureStatus::BackpressureFull => 6,
        PortableFailureStatus::QuotaExceeded => 7,
        PortableFailureStatus::Draining => 8,
        PortableFailureStatus::Internal => 9,
        PortableFailureStatus::AbiMismatch => 10,
        PortableFailureStatus::Unavailable => 11,
        PortableFailureStatus::CodecUnsupported => 12,
        PortableFailureStatus::PolledAfterCompletion => 13,
        PortableFailureStatus::CodecChanged => 14,
    }
}

fn event_operation(value: EventOperation) -> &'static str {
    match value {
        EventOperation::Emit => "Emit",
        EventOperation::EmitParallel => "EmitParallel",
        EventOperation::Query => "Query",
        EventOperation::Waterfall => "Waterfall",
    }
}

fn listener_role(value: ListenerRole) -> &'static str {
    match value {
        ListenerRole::Observer => "Observer",
        ListenerRole::Responder => "Responder",
        ListenerRole::Mapper => "Mapper",
        ListenerRole::Around => "Around",
        #[cfg(feature = "experimental-foreign")]
        ListenerRole::Dynamic => "Dynamic",
    }
}

fn routing(value: &Routing) -> &'static str {
    match value {
        Routing::Unscoped => "Unscoped",
        Routing::Scoped(_) => "Scoped",
    }
}

fn observation_routing(value: &ObservationRouting) -> &'static str {
    match value {
        ObservationRouting::Unscoped => "Unscoped",
        ObservationRouting::Scoped(_) => "Scoped",
    }
}

#[test]
fn runtime_observation_has_exactly_five_record_categories() {
    // ADR 0035: "exactly five immutable record categories". The exhaustive
    // match in `record_category` is the compiler guard; a constructible
    // record pins that its name is one of the five.
    const CATEGORIES: [&str; 5] = [
        "FiberResidency",
        "FiberState",
        "ServiceVisibility",
        "ListenerRegistration",
        "DispatchCompleted",
    ];
    let record = RuntimeObservation::DispatchCompleted {
        operation: EventOperation::Emit,
        event: "inventory".to_owned(),
        routing: ObservationRouting::Unscoped,
        outcome: DispatchOutcomeKind::Completed,
    };
    assert!(CATEGORIES.contains(&record_category(&record)));
}

#[test]
fn event_vocabularies_keep_their_inventories() {
    assert_eq!(
        [
            EventOperation::Emit,
            EventOperation::EmitParallel,
            EventOperation::Query,
            EventOperation::Waterfall,
        ]
        .map(event_operation),
        ["Emit", "EmitParallel", "Query", "Waterfall"]
    );
    assert_eq!(
        [
            ListenerRole::Observer,
            ListenerRole::Responder,
            ListenerRole::Mapper,
            ListenerRole::Around,
            #[cfg(feature = "experimental-foreign")]
            ListenerRole::Dynamic,
        ]
        .map(listener_role),
        [
            "Observer",
            "Responder",
            "Mapper",
            "Around",
            #[cfg(feature = "experimental-foreign")]
            "Dynamic",
        ]
    );
    assert_eq!(
        [
            DispatchOutcomeKind::Completed,
            DispatchOutcomeKind::Answered,
            DispatchOutcomeKind::Missed,
            DispatchOutcomeKind::Failed,
        ]
        .map(dispatch_outcome_kind),
        ["Completed", "Answered", "Missed", "Failed"]
    );
    assert_eq!(
        [
            DispatchErrorKind::ContractMismatch,
            DispatchErrorKind::InvalidPortablePacket,
            DispatchErrorKind::ReentryUnavailable,
            DispatchErrorKind::ForeignScope,
            DispatchErrorKind::IncompatibleRole,
            DispatchErrorKind::WireCodecUnsupported,
            DispatchErrorKind::InvocationFailure,
            DispatchErrorKind::ParallelFailure,
        ]
        .map(dispatch_error_kind),
        [
            "ContractMismatch",
            "InvalidPortablePacket",
            "ReentryUnavailable",
            "ForeignScope",
            "IncompatibleRole",
            "WireCodecUnsupported",
            "InvocationFailure",
            "ParallelFailure",
        ]
    );
    assert_eq!(
        [
            ListenerRegistrationErrorKind::InactiveContext,
            ListenerRegistrationErrorKind::ContractMismatch,
            ListenerRegistrationErrorKind::RoleMismatch,
        ]
        .map(listener_registration_error_kind),
        ["InactiveContext", "ContractMismatch", "RoleMismatch"]
    );
    let shared = WireBytes::Shared(std::sync::Arc::from([1_u8].as_slice()));
    let owned = WireBytes::Owned(std::sync::Arc::new([1_u8]));
    assert_eq!(
        [wire_bytes_kind(&shared), wire_bytes_kind(&owned)],
        ["Shared", "Owned"]
    );
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    assert_eq!(
        [
            PortableFailureStatus::InvalidArg,
            PortableFailureStatus::NotFound,
            PortableFailureStatus::PermissionDenied,
            PortableFailureStatus::Timeout,
            PortableFailureStatus::Cancelled,
            PortableFailureStatus::BackpressureFull,
            PortableFailureStatus::QuotaExceeded,
            PortableFailureStatus::Draining,
            PortableFailureStatus::Internal,
            PortableFailureStatus::AbiMismatch,
            PortableFailureStatus::Unavailable,
            PortableFailureStatus::CodecUnsupported,
            PortableFailureStatus::PolledAfterCompletion,
            PortableFailureStatus::CodecChanged,
        ]
        .map(portable_failure_status),
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]
    );

    // `ObservationRouting` is the one-to-one projection of `Routing`.
    let scoped = Routing::Scoped(crate::Context::new().scope());
    for (route, name) in [(Routing::Unscoped, "Unscoped"), (scoped, "Scoped")] {
        assert_eq!(routing(&route), name);
        assert_eq!(
            observation_routing(&ObservationRouting::from_routing(&route)),
            name
        );
    }
}

#[test]
fn lifecycle_operation_covers_every_refused_self_wait() {
    // ADR 0029: the recursion refusal "covers ready, wait_state, restart,
    // update, era swap, dispose, and typed group removal".
    assert_eq!(
        [
            LifecycleOperation::Ready,
            LifecycleOperation::WaitState,
            LifecycleOperation::Restart,
            LifecycleOperation::Update,
            LifecycleOperation::EraSwap,
            LifecycleOperation::Dispose,
            LifecycleOperation::RemovePlugins,
        ]
        .map(lifecycle_operation),
        [
            "Ready",
            "WaitState",
            "Restart",
            "Update",
            "EraSwap",
            "Dispose",
            "RemovePlugins"
        ]
    );
}

#[test]
fn failure_kinds_keep_returned_error_and_panic() {
    assert_eq!(
        [PluginFailureKind::ReturnedError, PluginFailureKind::Panic].map(plugin_failure_kind),
        ["ReturnedError", "Panic"]
    );
    assert_eq!(
        [EffectFailureKind::ReturnedError, EffectFailureKind::Panic].map(effect_failure_kind),
        ["ReturnedError", "Panic"]
    );
    assert_eq!(
        [
            InvocationFailureKind::ReturnedError,
            InvocationFailureKind::Panic,
        ]
        .map(invocation_failure_kind),
        ["ReturnedError", "Panic"]
    );
}
