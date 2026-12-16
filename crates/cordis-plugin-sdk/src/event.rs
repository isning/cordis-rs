//! Unified typed Event traits, listener builders (`observer`, `responder`,
//! `mapper`, `around`), and fail-closed codec negotiation (`AP-24`).

use cordis_plugin_abi::v1::{CodecMask, WireCodec};

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub use cordis_core::event::{
    Event, Listener, ListenerOptions, Next, QueryOutcome, around, mapper, mapper_sync, observer,
    observer_sync, responder, responder_sync,
};

/// Explicit, target-independent event routing mode unified across Static
/// (`host-static`), Stabby `cdylib`, and Wasm Component targets.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Routing {
    /// Deliver to all listeners regardless of scope.
    Unscoped,
    /// Deliver only within the specified scope lineage (plus global listeners).
    Scoped(crate::ScopeHandle),
}

impl Routing {
    /// Returns `true` when this routing mode is scoped.
    #[must_use]
    pub const fn is_scoped(&self) -> bool {
        matches!(self, Self::Scoped(_))
    }

    /// Converts this SDK routing mode into a `cordis_core::event::Routing` on
    /// `host-static` targets.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) fn to_core_routing(&self) -> Result<cordis_core::event::Routing, crate::EventError> {
        match self {
            Self::Unscoped => Ok(cordis_core::event::Routing::Unscoped),
            Self::Scoped(handle) => handle
                .as_core()
                .cloned()
                .map(cordis_core::event::Routing::Scoped)
                .ok_or_else(|| {
                    crate::EventError::new(
                        "Routing::Scoped handle does not belong to a host-static Context",
                    )
                }),
        }
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl From<cordis_core::event::Routing> for Routing {
    fn from(routing: cordis_core::event::Routing) -> Self {
        match routing {
            cordis_core::event::Routing::Unscoped => Self::Unscoped,
            cordis_core::event::Routing::Scoped(scope) => {
                Self::Scoped(crate::ScopeHandle::from_core(scope))
            }
            _ => Self::Unscoped,
        }
    }
}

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

/// Query outcome when `host-static` is disabled.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryOutcome<T> {
    /// A responder answered the query.
    Answer(T),
    /// No responder matched the query.
    Miss,
}

/// Immutable listener registration options aligned 1-to-1 with
/// `cordis_core::event::ListenerOptions`. Default is append, scoped, repeatable.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenerOptions {
    prepend: bool,
    global: bool,
    once: bool,
}

#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
impl ListenerOptions {
    /// Place this occurrence before existing registrations in the same typed stream.
    #[must_use]
    pub const fn prepend(mut self) -> Self {
        self.prepend = true;
        self
    }

    /// Make this registration globally reachable instead of Scope-limited.
    #[must_use]
    pub const fn global(mut self) -> Self {
        self.global = true;
        self
    }

    /// Mark this registration as claim-at-most-once.
    #[must_use]
    pub const fn once(mut self) -> Self {
        self.once = true;
        self
    }

    /// Whether this registration is prepended.
    #[must_use]
    pub const fn is_prepend(self) -> bool {
        self.prepend
    }

    /// Whether this registration is globally reachable.
    #[must_use]
    pub const fn is_global(self) -> bool {
        self.global
    }

    /// Whether this registration is claim-at-most-once.
    #[must_use]
    pub const fn is_once(self) -> bool {
        self.once
    }
}
