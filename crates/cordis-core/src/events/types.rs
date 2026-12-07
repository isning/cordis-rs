//! Typed Event contracts and semantic dispatch vocabulary.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[cfg(feature = "experimental-foreign")]
use super::listener::Next;
#[cfg(feature = "experimental-foreign")]
use crate::service::{PortableContract, ValuePacket};
#[cfg(feature = "experimental-foreign")]
use parking_lot::Mutex;
#[cfg(feature = "experimental-foreign")]
use std::future::Future;
#[cfg(feature = "experimental-foreign")]
use std::pin::Pin;

/// Internal Event-store key. Native Event names retain their public static
/// identity; foreign adapters may supply an owned semantic name.
#[derive(Clone)]
pub(crate) struct EventName {
    semantic: Arc<str>,
    native: Option<&'static str>,
    transient: bool,
}

impl EventName {
    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn dynamic(name: String) -> Self {
        Self {
            semantic: Arc::from(name),
            native: None,
            transient: false,
        }
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn foreign<E: Event>(name: String) -> Self {
        Self {
            transient: E::TRANSIENT_NAMED_CONTRACT,
            ..Self::dynamic(name)
        }
    }

    pub(crate) fn is_transient(&self) -> bool {
        self.transient
    }

    pub(crate) fn from_static(name: &'static str) -> Self {
        Self {
            semantic: Arc::from(name),
            native: Some(name),
            transient: false,
        }
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn semantic_name(&self) -> String {
        self.semantic.to_string()
    }

    pub(crate) fn dispatch_mismatch(&self) -> DispatchError {
        match self.native {
            Some(event) => DispatchError::EventContractMismatch { event },
            None => {
                #[cfg(feature = "experimental-foreign")]
                {
                    DispatchError::RuntimeEventContractMismatch {
                        event: self.semantic.to_string(),
                    }
                }
                #[cfg(not(feature = "experimental-foreign"))]
                unreachable!("only foreign adapters construct dynamic Event names")
            }
        }
    }

    pub(crate) fn registration_mismatch(&self) -> ListenerRegistrationError {
        match self.native {
            Some(event) => ListenerRegistrationError::EventContractMismatch { event },
            None => {
                #[cfg(feature = "experimental-foreign")]
                {
                    ListenerRegistrationError::RuntimeEventContractMismatch {
                        event: self.semantic.to_string(),
                    }
                }
                #[cfg(not(feature = "experimental-foreign"))]
                unreachable!("only foreign adapters construct dynamic Event names")
            }
        }
    }
}

impl PartialEq for EventName {
    fn eq(&self, other: &Self) -> bool {
        self.semantic == other.semantic && self.transient == other.transient
    }
}

impl Eq for EventName {}

impl Hash for EventName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.semantic.hash(state);
        self.transient.hash(state);
    }
}

impl fmt::Debug for EventName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.semantic.fmt(formatter)
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.semantic.fmt(formatter)
    }
}

/// A Runtime-local named typed Event contract.
///
/// The marker itself has no supertraits. The Runtime binds `NAME` to one
/// compatible `Args`/`Output` pair; Rust type identity never routes delivery.
pub trait Event {
    /// Runtime-local semantic Event name.
    const NAME: &'static str;
    /// Scope runtime-named contracts to their live listener list in a separate namespace.
    #[cfg(feature = "experimental-foreign")]
    #[doc(hidden)]
    const TRANSIENT_NAMED_CONTRACT: bool = false;
    /// Owned input carried by one dispatch invocation.
    type Args: Send + 'static;
    /// Owned semantic output produced by answering or waterfall roles.
    type Output: Send + 'static;
}

/// Exact runtime name and binary argument/output identities for one portable Event.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableEventContract {
    name: Arc<str>,
    args: PortableContract,
    output: PortableContract,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableEventContract {
    /// Construct one exact portable Event contract.
    pub fn new(
        name: impl Into<String>,
        args: PortableContract,
        output: PortableContract,
    ) -> Result<Self, PortableEventContractError> {
        let name = name.into();
        if name.is_empty() {
            return Err(PortableEventContractError::EmptyName);
        }
        Ok(Self {
            name: Arc::from(name),
            args,
            output,
        })
    }

    /// Runtime-local semantic Event name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Exact argument packet contract.
    pub fn args(&self) -> &PortableContract {
        &self.args
    }

    /// Exact output packet contract.
    pub fn output(&self) -> &PortableContract {
        &self.output
    }
}

/// Invalid portable Event contract identity.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PortableEventContractError {
    /// The semantic Event name was empty.
    #[error("portable Event name is empty")]
    EmptyName,
}

/// Contract-defined failure returned by a portable Event adapter.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PortableEventFailure {
    /// Stable generated contract error code.
    pub code: String,
    /// Human-readable generated diagnostic.
    pub message: String,
}

/// Structured Query callback failure before Core attaches the selected listener occurrence.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Debug, thiserror::Error)]
pub enum PortableQueryFailure {
    /// Contract-defined adapter failure.
    #[error("{0}")]
    Domain(PortableEventFailure),
    /// Executor runtime failure that Core must classify as a listener panic.
    #[error("{0}")]
    RuntimePanic(String),
    /// Executor or generation lifecycle ended before the callback could settle.
    #[error("{0}")]
    ExecutorLifecycle(String),
}

/// One owned portable Query callback future with lossless runtime classification.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub type PortableQueryFuture = Pin<
    Box<dyn Future<Output = Result<Option<ValuePacket>, PortableQueryFailure>> + Send + 'static>,
>;

/// Around failure preserving an already-normalized downstream invocation.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Debug, thiserror::Error)]
pub enum PortableAroundFailure {
    /// Contract-defined adapter failure.
    #[error("{0}")]
    Domain(PortableEventFailure),
    /// Failure already normalized by the authoritative downstream chain.
    #[error("{0}")]
    Invocation(InvocationFailure),
    /// Executor runtime failure that Core must classify against the selected listener occurrence.
    #[error("{0}")]
    RuntimePanic(String),
    /// Executor or generation lifecycle ended before the callback could settle.
    #[error("{0}")]
    ExecutorLifecycle(String),
}

/// One owned portable Around callback future.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub type PortableAroundFuture =
    Pin<Box<dyn Future<Output = Result<ValuePacket, PortableAroundFailure>> + Send + 'static>>;

/// Query callback implemented by a generated language adapter.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub trait PortableQueryEndpoint: Send + Sync + 'static {
    /// Invoke the generated adapter with one validated packet.
    fn invoke(&self, args: ValuePacket) -> PortableQueryFuture;
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl<F, Fut> PortableQueryEndpoint for F
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<ValuePacket>, PortableEventFailure>> + Send + 'static,
{
    fn invoke(&self, args: ValuePacket) -> PortableQueryFuture {
        let future = self(args);
        Box::pin(async move { future.await.map_err(PortableQueryFailure::Domain) })
    }
}

/// Around callback implemented by a generated language adapter.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub trait PortableAroundEndpoint: Send + Sync + 'static {
    /// Invoke the generated adapter with one validated packet and single-use continuation.
    fn invoke(&self, args: ValuePacket, next: PortableNext) -> PortableAroundFuture;
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl<F, Fut> PortableAroundEndpoint for F
where
    F: Fn(ValuePacket, PortableNext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableAroundFailure>> + Send + 'static,
{
    fn invoke(&self, args: ValuePacket, next: PortableNext) -> PortableAroundFuture {
        Box::pin(self(args, next))
    }
}

/// Opaque, invocation-owned, single-use continuation for one portable waterfall.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone)]
pub struct PortableNext {
    pub(crate) inner: Arc<Mutex<Option<Next<PortablePacketEvent>>>>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableNext {
    pub(crate) fn new(next: Next<PortablePacketEvent>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(next))),
        }
    }

    /// Consume this continuation once using one validated packet.
    pub async fn call(&self, args: ValuePacket) -> Result<ValuePacket, PortableNextError> {
        args.validate().map_err(PortableNextError::InvalidPacket)?;
        let next = self
            .inner
            .lock()
            .take()
            .ok_or(PortableNextError::AlreadyUsed)?;
        let output = next
            .call(args)
            .await
            .map_err(PortableNextError::Invocation)?;
        output
            .validate()
            .map_err(PortableNextError::InvalidPacket)?;
        Ok(output)
    }
}

/// Portable continuation failure.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PortableNextError {
    /// The same continuation capability was used more than once.
    #[error("portable Event continuation was already used")]
    AlreadyUsed,
    /// A packet failed graph validation.
    #[error(transparent)]
    InvalidPacket(#[from] crate::service::ValuePacketError),
    /// The authoritative Event chain failed.
    #[error(transparent)]
    Invocation(#[from] InvocationFailure),
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) struct PortablePacketEvent;

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Event for PortablePacketEvent {
    const NAME: &'static str = "cordis/internal/portable-event";
    type Args = ValuePacket;
    type Output = ValuePacket;
}

/// Explicit Event routing for every dispatch operation.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Routing {
    /// Consider registrations from every Scope.
    Unscoped,
    /// Consider globals plus registrations whose Scope is ancestor-or-self.
    Scoped(crate::context::Scope),
}

/// Sequential query result with explicit answer presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryOutcome<T> {
    /// No Responder produced an answer.
    Miss,
    /// The first Responder answer.
    Answer(T),
}

/// Opaque Runtime-local identity of one exact listener registration occurrence.
///
/// The identity is correlation-only: it grants no registration or removal authority.
#[derive(Clone)]
pub struct ListenerRegistrationId(Arc<u8>);

pub(crate) fn fresh_listener_registration_id() -> ListenerRegistrationId {
    ListenerRegistrationId(Arc::new(0))
}

impl PartialEq for ListenerRegistrationId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ListenerRegistrationId {}

impl Hash for ListenerRegistrationId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

impl fmt::Debug for ListenerRegistrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ListenerRegistrationId(..)")
    }
}

/// Semantic listener role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListenerRole {
    /// Notification participant; contributes no answer.
    Observer,
    /// Notification/query participant that may answer a query.
    Responder,
    /// Waterfall forward-transform participant.
    Mapper,
    /// Waterfall onion participant with a consuming [`crate::event::Next`].
    Around,
    /// Runtime-defined listener whose callback shape follows the dispatch operation.
    ///
    /// This role is reserved for foreign runtimes whose event contracts are
    /// discovered at run time rather than expressed through Rust types.
    #[cfg(feature = "experimental-foreign")]
    Dynamic,
}

/// Event operation used by role preflight diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EventOperation {
    /// Ordered awaited notification.
    Emit,
    /// Parallel notification operation.
    EmitParallel,
    /// Sequential first-answer query.
    Query,
    /// Owned Mapper/Around waterfall.
    Waterfall,
}

/// Semantic completion kind reported by Runtime observation.
///
/// This enum carries no display, wire-name, ordering, or serialization contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DispatchOutcomeKind {
    /// A notification or waterfall primitive completed successfully.
    Completed,
    /// A query completed with an answer.
    Answered,
    /// A query completed without an answer.
    Missed,
    /// The primitive completed with a dispatch failure.
    Failed,
}

/// Why one claimed listener invocation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvocationFailureKind {
    /// The user callback or tail returned an error.
    ReturnedError,
    /// A state factory, callback, or awaited future panicked. A user
    /// destructor panic may also be reported with this kind on a best-effort
    /// basis, but that is not guaranteed (ADR 0041).
    Panic,
}

/// Opaque normalized listener invocation failure.
#[derive(Debug)]
pub struct InvocationFailure {
    pub(crate) registration: Option<ListenerRegistrationId>,
    pub(crate) kind: InvocationFailureKind,
    pub(crate) diagnostic: String,
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) portable: Option<PortableEventFailure>,
}

impl InvocationFailure {
    /// Return the exact listener occurrence correlated with this failure.
    ///
    /// Framework tail execution has no listener occurrence and therefore returns `None`.
    pub fn registration_id(&self) -> Option<&ListenerRegistrationId> {
        self.registration.as_ref()
    }
    /// Return the normalized failure kind.
    pub fn kind(&self) -> InvocationFailureKind {
        self.kind
    }
    /// Return the owned failure diagnostic text.
    pub fn diagnostic(&self) -> &str {
        &self.diagnostic
    }
    /// Return the original generated portable failure, when the listener
    /// crossed a portable Event adapter boundary.
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub fn portable_failure(&self) -> Option<&PortableEventFailure> {
        self.portable.as_ref()
    }
    pub(crate) fn returned(diagnostic: String) -> Self {
        Self {
            registration: None,
            kind: InvocationFailureKind::ReturnedError,
            diagnostic,
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            portable: None,
        }
    }
    pub(crate) fn panic(diagnostic: String) -> Self {
        Self {
            registration: None,
            kind: InvocationFailureKind::Panic,
            diagnostic,
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            portable: None,
        }
    }
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) fn portable(failure: PortableEventFailure) -> Self {
        Self {
            registration: None,
            kind: InvocationFailureKind::ReturnedError,
            diagnostic: failure.to_string(),
            portable: Some(failure),
        }
    }
    pub(crate) fn correlate(mut self, registration: ListenerRegistrationId) -> Self {
        if self.registration.is_none() {
            self.registration = Some(registration);
        }
        self
    }
}

/// Opaque non-empty parallel-notification failure collection.
#[derive(Debug)]
pub struct ParallelFailures {
    failures: Vec<InvocationFailure>,
}

impl ParallelFailures {
    /// Return the failures in effective listener order.
    pub fn failures(&self) -> &[InvocationFailure] {
        &self.failures
    }

    pub(crate) fn new(failures: Vec<InvocationFailure>) -> Self {
        assert!(
            !failures.is_empty(),
            "ParallelFailures is constructed only for a non-empty failure set"
        );
        Self { failures }
    }
}

impl fmt::Display for InvocationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.diagnostic)
    }
}
impl std::error::Error for InvocationFailure {}

/// Dispatch preflight or invocation failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DispatchError {
    #[error("event `{event}` is already bound to an incompatible contract")]
    /// The name is already bound to another `Args`/`Output` contract.
    EventContractMismatch {
        /// Conflicting Runtime-local Event name.
        event: &'static str,
    },
    /// A foreign runtime name is already bound to another contract.
    #[cfg(feature = "experimental-foreign")]
    #[error("event `{event}` is already bound to an incompatible contract")]
    RuntimeEventContractMismatch {
        /// Owned conflicting Runtime-local Event name.
        event: String,
    },
    /// A portable packet graph was malformed before listener callback work.
    #[cfg(feature = "experimental-foreign")]
    #[error("invalid portable Event packet: {diagnostic}")]
    InvalidPortablePacket {
        /// Original packet validation diagnostic.
        diagnostic: String,
    },
    /// A selected portable callback would re-enter the caller's serialized executor.
    #[cfg(feature = "experimental-foreign")]
    #[error("portable Event cannot re-enter its serialized execution domain")]
    PortableExecutionDomainReentry,
    #[error("routing Scope belongs to another Runtime")]
    /// The supplied Scope belongs to another Runtime.
    ForeignScope,
    #[error("{role:?} listener is incompatible with {operation:?}")]
    /// A selected registration has a role incompatible with this operation.
    IncompatibleRole {
        /// Dispatch operation being attempted.
        operation: EventOperation,
        /// Incompatible selected listener role.
        role: ListenerRole,
    },
    #[error("listener invocation failed: {0}")]
    /// One claimed invocation failed after preflight.
    Invocation(InvocationFailure),
    #[error("parallel event dispatch failed")]
    /// One or more claimed parallel-notification invocations failed.
    Parallel(ParallelFailures),
}

/// Listener registration failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ListenerRegistrationError {
    #[error("cannot register listener on an inactive Context")]
    /// The registering Context's current Fiber generation is closed.
    InactiveContext,
    #[error("event `{event}` is already bound to an incompatible contract")]
    /// The name is already bound to another `Args`/`Output` contract.
    EventContractMismatch {
        /// Conflicting Runtime-local Event name.
        event: &'static str,
    },
    /// A foreign runtime name is already bound to another contract.
    #[cfg(feature = "experimental-foreign")]
    #[error("event `{event}` is already bound to an incompatible contract")]
    RuntimeEventContractMismatch {
        /// Owned conflicting Runtime-local Event name.
        event: String,
    },
}

#[doc(hidden)]
pub type ErasedPayload = Box<dyn std::any::Any + Send>;

pub(crate) fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    crate::contained::consume_panic_payload(payload, "listener panicked")
}
