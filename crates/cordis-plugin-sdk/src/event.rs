//! Unified typed Event traits, listener builders (`observer`, `responder`,
//! `mapper`, `around`), and fail-closed codec negotiation (`AP-24`).

use cordis_plugin_abi::v1::{CodecMask, WireCodec};

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub use cordis_core::event::{
    Event, Listener, ListenerOptions, Next, QueryOutcome, Routing, around, mapper, mapper_sync,
    observer, observer_sync, responder, responder_sync,
};

/// Selects the highest-priority wire codec from the intersection of `local` and
/// `remote` masks, failing closed (`None`) when the intersection is empty (`AP-24`).
#[must_use]
pub fn select_event_codec(local: CodecMask, remote: CodecMask) -> Option<WireCodec> {
    let common = local.intersection(remote);
    common.negotiate(&[
        WireCodec::Rkyv,
        WireCodec::Postcard,
        WireCodec::Cbor,
        WireCodec::Json,
    ])
}

/// Target-independent event contract when `host-static` is disabled (e.g.
/// `cdylib` or `wasm32` plugins).
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
pub trait Event: 'static {
    /// Canonical event name.
    const NAME: &'static str;
    /// Event argument payload type.
    type Args: Send + 'static;
    /// Event output type (`()` for observers, `T` for responders/waterfalls).
    type Output: Send + 'static;
}

/// Routing mode for event dispatch when `host-static` is disabled.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Routing {
    /// Deliver to all listeners regardless of scope.
    Unscoped,
    /// Deliver only within the current scope lineage.
    Scoped,
}

/// Query outcome when `host-static` is disabled.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryOutcome<T> {
    /// A responder answered the query.
    Answer(T),
    /// No responder matched the query.
    Miss,
}

/// Listener registration options when `host-static` is disabled.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenerOptions {
    /// Listen globally across scopes.
    pub global: bool,
    /// Prepend listener ahead of existing listeners.
    pub prepend: bool,
    /// Automatically remove after first trigger.
    pub once: bool,
}
