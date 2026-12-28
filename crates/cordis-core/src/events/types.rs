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

/// Zero-allocation static or reference-counted dynamic event name backing.
#[derive(Clone)]
pub(crate) enum EventNameRepr {
    Static(&'static str),
    Dynamic(Arc<str>),
}

impl EventNameRepr {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(name) => name,
            Self::Dynamic(name) => name,
        }
    }
}

impl PartialEq for EventNameRepr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for EventNameRepr {}

impl Hash for EventNameRepr {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for EventNameRepr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(formatter)
    }
}

impl fmt::Display for EventNameRepr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(formatter)
    }
}

/// Internal Event-store key. Native Event names retain their public static
/// identity with zero heap allocations; foreign/wire adapters may supply an
/// owned semantic name.
///
/// Deliberately does NOT implement `Borrow<str>` because `Eq` and `Hash`
/// depend on `(name, transient)`.
#[derive(Clone)]
pub(crate) struct EventName {
    name: EventNameRepr,
    transient: bool,
}

impl EventName {
    pub(crate) fn dynamic(name: String) -> Self {
        Self {
            name: EventNameRepr::Dynamic(Arc::from(name)),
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

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        self.name.as_str()
    }

    #[inline]
    pub(crate) fn is_transient(&self) -> bool {
        self.transient
    }

    #[inline]
    pub(crate) fn from_static(name: &'static str) -> Self {
        Self {
            name: EventNameRepr::Static(name),
            transient: false,
        }
    }

    pub(crate) fn semantic_name(&self) -> String {
        self.name.as_str().to_owned()
    }

    pub(crate) fn dispatch_mismatch(&self) -> DispatchError {
        DispatchError::EventContractMismatch {
            event: self.semantic_name(),
        }
    }

    pub(crate) fn registration_mismatch(&self) -> ListenerRegistrationError {
        ListenerRegistrationError::EventContractMismatch {
            event: self.semantic_name(),
        }
    }
}

impl PartialEq for EventName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.transient == other.transient
    }
}

impl Eq for EventName {}

impl Hash for EventName {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.transient.hash(state);
    }
}

impl fmt::Debug for EventName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(formatter)
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(formatter)
    }
}

/// Zero-allocation borrowed lookup key matching [`EventName`]'s `(name, transient)`
/// equality and hash semantics.
pub(crate) trait EventNameKey {
    fn key_parts(&self) -> (&str, bool);
}

impl PartialEq for dyn EventNameKey + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn EventNameKey + '_ {}

impl Hash for dyn EventNameKey + '_ {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (name, transient) = self.key_parts();
        name.hash(state);
        transient.hash(state);
    }
}

impl EventNameKey for EventName {
    #[inline]
    fn key_parts(&self) -> (&str, bool) {
        (self.name.as_str(), self.transient)
    }
}

impl<'a> std::borrow::Borrow<dyn EventNameKey + 'a> for EventName {
    #[inline]
    fn borrow(&self) -> &(dyn EventNameKey + 'a) {
        self
    }
}

pub(crate) struct EventNameLookup<'a> {
    name: &'a str,
    transient: bool,
}

impl<'a> EventNameLookup<'a> {
    #[inline]
    pub(crate) fn new(name: &'a str) -> Self {
        Self {
            name,
            transient: false,
        }
    }
}

impl EventNameKey for EventNameLookup<'_> {
    #[inline]
    fn key_parts(&self) -> (&str, bool) {
        (self.name, self.transient)
    }
}

/// Minimal, consumer-agnostic, zero-`serde` shared byte buffer for zero-copy
/// wire event transport across native and foreign execution boundaries.
#[derive(Clone)]
#[non_exhaustive]
pub enum WireBytes {
    /// Reference-counted immutable byte slice.
    Shared(Arc<[u8]>),
    /// Foreign or custom-aligned owned byte buffer (e.g. 16-byte aligned or
    /// library-lease-guarded buffers implementing `AsRef<[u8]> + Send + Sync`).
    Owned(Arc<dyn AsRef<[u8]> + Send + Sync>),
}

impl WireBytes {
    /// Borrow the underlying bytes without copying.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Shared(bytes) => bytes,
            Self::Owned(owner) => (**owner).as_ref(),
        }
    }
}

impl std::ops::Deref for WireBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for WireBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl fmt::Debug for WireBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WireBytes")
            .field("len", &self.as_slice().len())
            .finish()
    }
}

impl PartialEq for WireBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for WireBytes {}

/// Opaque wire-encoded event envelope carried through `cordis-core`'s
/// dual-dispatch seam without coupling `cordis-core` to any codec or `serde`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpaqueWirePayload {
    /// Single-bit opaque codec identifier; `cordis-core` never interprets individual bits.
    pub codec: crate::codec::WireCodecId,
    /// Zero-copy shared wire bytes.
    pub bytes: WireBytes,
    /// Optional opaque origin tag for cross-ABI attribution or loop detection.
    pub origin_tag: Option<u64>,
}

/// Event contract marker for wire-lane listeners operating on [`OpaqueWirePayload`].
pub struct WireEvent;

impl Event for WireEvent {
    const NAME: &'static str = "cordis/wire";
    type Args = OpaqueWirePayload;
    type Output = OpaqueWirePayload;
}

/// Closure type for encoding a native value into an [`OpaqueWirePayload`].
pub(crate) type WireEncodeFn<T> =
    Arc<dyn Fn(&T) -> Result<OpaqueWirePayload, InvocationFailure> + Send + Sync>;

/// Closure type for decoding an [`OpaqueWirePayload`] into a native value.
pub(crate) type WireDecodeFn<T> =
    Arc<dyn Fn(OpaqueWirePayload) -> Result<T, InvocationFailure> + Send + Sync>;

/// Reusable transcoding closures for mixed-lane (`Native` <-> `Wire`) waterfall
/// chains. Closures are invoked lazily only at actual lane transitions.
pub struct WireTranscoder<A, O> {
    /// Encode native arguments into an opaque wire payload (`Native -> Wire`).
    pub(crate) encode_args: WireEncodeFn<A>,
    /// Decode an opaque wire payload into native arguments (`Wire -> Native`).
    pub(crate) decode_args: WireDecodeFn<A>,
    /// Encode native output into an opaque wire payload (`Native -> Wire`).
    pub(crate) encode_output: WireEncodeFn<O>,
    /// Decode an opaque wire payload into native output (`Wire -> Native`).
    pub(crate) decode_output: WireDecodeFn<O>,
}

impl<A, O> Clone for WireTranscoder<A, O> {
    fn clone(&self) -> Self {
        Self {
            encode_args: self.encode_args.clone(),
            decode_args: self.decode_args.clone(),
            encode_output: self.encode_output.clone(),
            decode_output: self.decode_output.clone(),
        }
    }
}

impl<A, O> fmt::Debug for WireTranscoder<A, O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WireTranscoder(..)")
    }
}

impl<A, O> WireTranscoder<A, O> {
    /// Construct a reusable transcoder from four fallible closures.
    pub fn new<EA, DA, EO, DO, Err>(
        encode_args: EA,
        decode_args: DA,
        encode_output: EO,
        decode_output: DO,
    ) -> Self
    where
        EA: Fn(&A) -> Result<OpaqueWirePayload, Err> + Send + Sync + 'static,
        DA: Fn(OpaqueWirePayload) -> Result<A, Err> + Send + Sync + 'static,
        EO: Fn(&O) -> Result<OpaqueWirePayload, Err> + Send + Sync + 'static,
        DO: Fn(OpaqueWirePayload) -> Result<O, Err> + Send + Sync + 'static,
        Err: fmt::Display + 'static,
    {
        Self {
            encode_args: Arc::new(move |args| {
                encode_args(args).map_err(|error| InvocationFailure::returned(error.to_string()))
            }),
            decode_args: Arc::new(move |payload| {
                decode_args(payload).map_err(|error| InvocationFailure::returned(error.to_string()))
            }),
            encode_output: Arc::new(move |output| {
                encode_output(output)
                    .map_err(|error| InvocationFailure::returned(error.to_string()))
            }),
            decode_output: Arc::new(move |payload| {
                decode_output(payload)
                    .map_err(|error| InvocationFailure::returned(error.to_string()))
            }),
        }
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
#[cfg(feature = "experimental-foreign")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableEventContract {
    name: Arc<str>,
    args: PortableContract,
    output: PortableContract,
}

#[cfg(feature = "experimental-foreign")]
impl PortableEventContract {
    /// Construct one exact portable Event contract.
    pub fn new(
        name: impl AsRef<str>,
        args: PortableContract,
        output: PortableContract,
    ) -> Result<Self, PortableEventContractError> {
        let name = name.as_ref();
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
#[cfg(feature = "experimental-foreign")]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PortableEventContractError {
    /// The semantic Event name was empty.
    #[error("portable Event name is empty")]
    EmptyName,
}

/// Contract-defined failure returned by a portable Event adapter.
#[cfg(feature = "experimental-foreign")]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PortableEventFailure {
    /// Stable generated contract error code.
    pub code: String,
    /// Human-readable generated diagnostic.
    pub message: String,
}

/// Structured Query callback failure before Core attaches the selected listener occurrence.
#[cfg(feature = "experimental-foreign")]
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
#[cfg(feature = "experimental-foreign")]
pub type PortableQueryFuture = Pin<
    Box<dyn Future<Output = Result<Option<ValuePacket>, PortableQueryFailure>> + Send + 'static>,
>;

/// Around failure preserving an already-normalized downstream invocation.
#[cfg(feature = "experimental-foreign")]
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
#[cfg(feature = "experimental-foreign")]
pub type PortableAroundFuture =
    Pin<Box<dyn Future<Output = Result<ValuePacket, PortableAroundFailure>> + Send + 'static>>;

/// Query callback implemented by a generated language adapter.
#[cfg(feature = "experimental-foreign")]
pub trait PortableQueryEndpoint: Send + Sync + 'static {
    /// Invoke the generated adapter with one validated packet.
    fn invoke(&self, args: ValuePacket) -> PortableQueryFuture;
}

#[cfg(feature = "experimental-foreign")]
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
#[cfg(feature = "experimental-foreign")]
pub trait PortableAroundEndpoint: Send + Sync + 'static {
    /// Invoke the generated adapter with one validated packet and single-use continuation.
    fn invoke(&self, args: ValuePacket, next: PortableNext) -> PortableAroundFuture;
}

#[cfg(feature = "experimental-foreign")]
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
#[cfg(feature = "experimental-foreign")]
#[derive(Clone)]
pub struct PortableNext {
    pub(crate) inner: Arc<Mutex<Option<Next<PortablePacketEvent>>>>,
}

#[cfg(feature = "experimental-foreign")]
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
            .map_err(|err| match err {
                DispatchError::Invocation(failure) => PortableNextError::Invocation(failure),
                other => PortableNextError::Dispatch(other),
            })?;
        output
            .validate()
            .map_err(PortableNextError::InvalidPacket)?;
        Ok(output)
    }
}

/// Portable continuation failure.
#[cfg(feature = "experimental-foreign")]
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
    /// The authoritative Event chain returned a framework dispatch error.
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
}

#[cfg(feature = "experimental-foreign")]
pub(crate) struct PortablePacketEvent;

#[cfg(feature = "experimental-foreign")]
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
    #[cfg(feature = "experimental-foreign")]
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
    #[cfg(feature = "experimental-foreign")]
    pub fn portable_failure(&self) -> Option<&PortableEventFailure> {
        self.portable.as_ref()
    }
    pub(crate) fn returned(diagnostic: String) -> Self {
        Self {
            registration: None,
            kind: InvocationFailureKind::ReturnedError,
            diagnostic,
            #[cfg(feature = "experimental-foreign")]
            portable: None,
        }
    }
    pub(crate) fn panic(diagnostic: String) -> Self {
        Self {
            registration: None,
            kind: InvocationFailureKind::Panic,
            diagnostic,
            #[cfg(feature = "experimental-foreign")]
            portable: None,
        }
    }
    #[cfg(feature = "experimental-foreign")]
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

/// Coarse, feature-clean semantic classification of [`DispatchError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DispatchErrorKind {
    /// The Event name is already bound to an incompatible contract.
    ContractMismatch,
    /// A portable packet graph failed validation before callback execution.
    InvalidPortablePacket,
    /// Dispatch would re-enter a serialized portable execution domain.
    ReentryUnavailable,
    /// The supplied routing [`crate::context::Scope`] belongs to another Runtime.
    ForeignScope,
    /// A selected listener has a [`ListenerRole`] incompatible with the operation.
    IncompatibleRole,
    /// The incoming wire codec is unsupported by the target bucket's live listeners.
    WireCodecUnsupported,
    /// A claimed sequential or waterfall listener invocation failed.
    InvocationFailure,
    /// One or more claimed parallel listener invocations failed.
    ParallelFailure,
}

/// Dispatch preflight or invocation failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DispatchError {
    #[error("event `{event}` is already bound to an incompatible contract")]
    /// The name is already bound to another `Args`/`Output` contract.
    EventContractMismatch {
        /// Conflicting Runtime-local Event name.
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
    /// The incoming wire codec bit is not supported by the event bucket's live listeners.
    #[error(
        "wire codec {incoming_codec} is not supported by bucket codec mask {bucket_codec_mask:?}"
    )]
    WireCodecUnsupported {
        /// Single-bit opaque incoming codec identifier.
        incoming_codec: crate::codec::WireCodecId,
        /// Atomic bucket wire codec mask observed under the EventStore lock.
        bucket_codec_mask: crate::codec::WireCodecMask,
    },
}

impl DispatchError {
    /// Return the feature-independent semantic category of this failure.
    #[must_use]
    pub fn kind(&self) -> DispatchErrorKind {
        match self {
            Self::EventContractMismatch { .. } => DispatchErrorKind::ContractMismatch,
            #[cfg(feature = "experimental-foreign")]
            Self::InvalidPortablePacket { .. } => DispatchErrorKind::InvalidPortablePacket,
            #[cfg(feature = "experimental-foreign")]
            Self::PortableExecutionDomainReentry => DispatchErrorKind::ReentryUnavailable,
            Self::ForeignScope => DispatchErrorKind::ForeignScope,
            Self::IncompatibleRole { .. } => DispatchErrorKind::IncompatibleRole,
            Self::WireCodecUnsupported { .. } => DispatchErrorKind::WireCodecUnsupported,
            Self::Invocation(_) => DispatchErrorKind::InvocationFailure,
            Self::Parallel(_) => DispatchErrorKind::ParallelFailure,
        }
    }
}

/// Coarse, feature-clean semantic classification of [`ListenerRegistrationError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ListenerRegistrationErrorKind {
    /// The registering [`crate::Context`]'s current Fiber generation is closed.
    InactiveContext,
    /// The Event name is already bound to an incompatible contract.
    ContractMismatch,
    /// A dual-lane registration supplied mismatched native and wire roles.
    RoleMismatch,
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
        event: String,
    },
    /// A dual-lane registration supplied native and wire handlers with
    /// mismatched [`ListenerRole`]s.
    #[error("dual-lane listener roles mismatch: native is {native:?}, wire is {wire:?}")]
    DualRoleMismatch {
        /// Role of the native handler.
        native: ListenerRole,
        /// Role of the wire handler.
        wire: ListenerRole,
    },
}

impl ListenerRegistrationError {
    /// Return the feature-independent semantic category of this failure.
    #[must_use]
    pub fn kind(&self) -> ListenerRegistrationErrorKind {
        match self {
            Self::InactiveContext => ListenerRegistrationErrorKind::InactiveContext,
            Self::EventContractMismatch { .. } => ListenerRegistrationErrorKind::ContractMismatch,
            Self::DualRoleMismatch { .. } => ListenerRegistrationErrorKind::RoleMismatch,
        }
    }
}

#[doc(hidden)]
pub type ErasedPayload = Box<dyn std::any::Any + Send>;

pub(crate) fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    crate::contained::consume_panic_payload(payload, "listener panicked")
}

#[cfg(test)]
mod c2_type_invariant_tests {
    use super::*;
    use std::collections::HashMap;
    use std::hash::DefaultHasher;

    #[test]
    fn event_name_repr_static_and_dynamic_have_identical_eq_and_hash() {
        let static_repr = EventNameRepr::Static("cordis/test/event");
        let dynamic_repr = EventNameRepr::Dynamic(Arc::from("cordis/test/event"));
        assert_eq!(static_repr, dynamic_repr);

        let hash_of = |value: &EventNameRepr| {
            let mut hasher = DefaultHasher::new();
            value.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash_of(&static_repr), hash_of(&dynamic_repr));

        // Static and Dynamic EventName keys collide identically in HashMap when
        // transient matches, and remain distinct when transient differs.
        let mut map = HashMap::new();
        let dyn_key = EventName::dynamic("cordis/test/event".to_owned());
        map.insert(dyn_key, 42usize);
        let static_key = EventName::from_static("cordis/test/event");
        assert_eq!(map.get(&static_key), Some(&42));
    }

    #[test]
    fn wire_bytes_shared_and_owned_preserve_zero_copy_pointer_identity() {
        let shared_buf: Arc<[u8]> = Arc::from([1u8, 2, 3, 4].as_slice());
        let shared_ptr = shared_buf.as_ptr();
        let wire_shared = WireBytes::Shared(shared_buf);
        let wire_shared_clone = wire_shared.clone();
        assert_eq!(wire_shared.as_ptr(), shared_ptr);
        assert_eq!(wire_shared_clone.as_ptr(), shared_ptr);
        assert_eq!(&*wire_shared, &[1, 2, 3, 4]);

        #[repr(align(16))]
        struct Aligned16([u8; 16]);
        impl AsRef<[u8]> for Aligned16 {
            fn as_ref(&self) -> &[u8] {
                &self.0[..4]
            }
        }

        let aligned = Arc::new(Aligned16([
            1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]));
        let aligned_ptr = aligned.0.as_ptr();
        let wire_owned = WireBytes::Owned(aligned);
        let wire_owned_clone = wire_owned.clone();
        assert_eq!(wire_owned.as_ptr(), aligned_ptr);
        assert_eq!(wire_owned_clone.as_ptr(), aligned_ptr);
        assert_eq!(wire_owned.as_ptr() as usize % 16, 0);
        assert_eq!(wire_shared, wire_owned);
    }
}
