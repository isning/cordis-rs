//! Typed Event contracts, semantic listener roles, and explicit Scope routing.
//!
//! Event identity is Runtime-local name plus compatible `Args`/`Output`.
//! Listener callbacks select an explicit Observer, Responder, Mapper, or Around
//! role through adapters; routing is supplied independently to dispatch.

mod dispatch;
mod listener;
mod store;
mod types;

pub use crate::codec::{InvalidWireCodecId, WireCodecId, WireCodecMask};
pub use crate::context::Scope;
pub use listener::{
    Listener, ListenerOptions, ListenerRegistration, Next, StatefulCallback, around, mapper,
    mapper_sync, observer, observer_sync, responder, responder_sync, with_state,
};
pub use types::{
    DispatchError, DispatchErrorKind, DispatchOutcomeKind, Event, EventOperation,
    InvocationFailure, InvocationFailureKind, ListenerRegistrationError,
    ListenerRegistrationErrorKind, ListenerRegistrationId, ListenerRole, OpaqueWirePayload,
    ParallelFailures, QueryOutcome, Routing, WireBytes, WireEvent, WireTranscoder,
};
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub use types::{
    PortableAroundEndpoint, PortableAroundFailure, PortableAroundFuture, PortableEventContract,
    PortableEventContractError, PortableEventFailure, PortableNext, PortableNextError,
    PortableQueryEndpoint, PortableQueryFailure, PortableQueryFuture,
};

pub(crate) use listener::{AroundAdapter, MapperAdapter, normalize_returned};
pub(crate) use store::EventStore;
#[cfg(feature = "internal-api")]
pub(crate) use types::EventName;
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) use types::PortablePacketEvent;
pub(crate) use types::{fresh_listener_registration_id, panic_message};
