//! Application-facing entry point for the Cordis v3 runtime.
//!
//! `cordis-rs` preserves the historical `cordis` import name while the
//! canonical runtime contract lives in `cordis-core`. Framework and plugin
//! authors may depend on `cordis-core` directly; applications can depend on
//! this facade to keep `use cordis::...` imports.

pub use cordis_core::{
    BoxError, ConfigurableService, Context, Event, FiberHandle, FiberId, FiberState, InjectSpec,
    Level, Logger, Plugin, PreparedChange, PreparedPlugin, QueryOutcome, RootConfig, Routing, Scope, Service,
    ServiceRealm, UpdateOutcome, effect, lifecycle, logger, observation, plugin,
};

/// Stable typed event contracts and listener adapters.
pub mod event {
    pub use cordis_core::event::{
        DispatchError, DispatchOutcomeKind, Event, EventOperation, InvocationFailure,
        InvocationFailureKind, Listener, ListenerOptions, ListenerRegistration,
        ListenerRegistrationError, ListenerRegistrationId, ListenerRole, Next, ParallelFailures,
        QueryOutcome, Routing, Scope, StatefulCallback, around, mapper, mapper_sync, observer,
        observer_sync, responder, responder_sync, with_state,
    };
}

/// Stable typed Service contracts and publication handles.
pub mod service {
    pub use cordis_core::service::{
        ConfigResolutionError, ConfigurableService, RealmMappingError, Service,
        ServiceControlError, ServiceLookupError, ServicePublication, ServicePublishError,
        ServiceRealm,
    };
}
