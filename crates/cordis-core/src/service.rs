//! Services — exact-contract, reactive dependency slots (mirrors `service.ts` +
//! `reflect.ts`).
//!
//! In cordis, services are values exposed on the context by name. The Rust
//! port makes the contract explicit: [`Service`] ties a native type to a
//! service name, while [`ExecutorLocalContract`] ties an opaque foreign value
//! identity to one exact executor compatibility contract. Both use the same
//! Runtime contract table and occurrence store. Slots are stored per
//! **Service realm** so Context derivation
//! ([`with_isolated_service`](crate::Context::with_isolated_service) /
//! [`with_service_realms`](crate::Context::with_service_realms))
//! privatizes them exactly like upstream isolation. Each exact
//! `(Service, ServiceRealm)` slot carries at most one current publication
//! occurrence. Loading occupation is invisible; Active publication is visible;
//! lifecycle close withdraws visibility before generation-owned cleanup removes
//! the physical row. Dependency targets use exact publication occurrence
//! identity rather than provider identity.

use crate::context::{Context, RealmKey, Root};
use crate::fiber::Fiber;
use parking_lot::Mutex;
use std::any::Any;
use std::borrow::Borrow;
use std::collections::HashMap;
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use std::future::Future;
use std::hash::{Hash, Hasher};
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use std::pin::Pin;
use std::sync::{Arc, Weak};

#[cfg(test)]
struct VisiblePublishProbe {
    service: &'static str,
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(test)]
static VISIBLE_PUBLISH_PROBE: parking_lot::Mutex<Option<Arc<VisiblePublishProbe>>> =
    parking_lot::Mutex::new(None);

#[cfg(test)]
struct DriftKickProbe {
    root: Weak<Root>,
    armed: std::sync::atomic::AtomicBool,
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(test)]
static DRIFT_KICK_PROBE: parking_lot::Mutex<Option<Arc<DriftKickProbe>>> =
    parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableAdmissionProbe {
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
static PORTABLE_ADMISSION_PROBE: parking_lot::Mutex<Option<Arc<PortableAdmissionProbe>>> =
    parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableCompletionProbe {
    reached: Arc<tokio::sync::Semaphore>,
    resume: Arc<tokio::sync::Semaphore>,
    finished: Arc<tokio::sync::Semaphore>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
static PORTABLE_COMPLETION_PROBE: parking_lot::Mutex<Option<Arc<PortableCompletionProbe>>> =
    parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableAdmissionPublishProbe {
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
static PORTABLE_ADMISSION_PUBLISH_PROBE: parking_lot::Mutex<
    Option<Arc<PortableAdmissionPublishProbe>>,
> = parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableResultProbe {
    reached: Arc<tokio::sync::Semaphore>,
    resume: Arc<tokio::sync::Semaphore>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
static PORTABLE_RESULT_PROBE: parking_lot::Mutex<Option<Arc<PortableResultProbe>>> =
    parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableCleanupProbe {
    reached: Arc<tokio::sync::Semaphore>,
    resume: Arc<tokio::sync::Semaphore>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
static PORTABLE_CLEANUP_PROBE: parking_lot::Mutex<Option<Arc<PortableCleanupProbe>>> =
    parking_lot::Mutex::new(None);

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
fn probe_portable_admission() {
    if let Some(probe) = PORTABLE_ADMISSION_PROBE.lock().clone() {
        probe.reached.wait();
        probe.resume.wait();
    }
}

#[cfg(not(all(test, feature = "internal-api", feature = "experimental-foreign")))]
fn probe_portable_admission() {}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
async fn probe_portable_completion() {
    let probe = PORTABLE_COMPLETION_PROBE.lock().clone();
    if let Some(probe) = probe {
        struct Finished(Arc<tokio::sync::Semaphore>);

        impl Drop for Finished {
            fn drop(&mut self) {
                self.0.add_permits(1);
            }
        }

        let _finished = Finished(probe.finished.clone());
        probe.reached.add_permits(1);
        probe
            .resume
            .acquire()
            .await
            .expect("portable completion probe remains open")
            .forget();
    }
}

#[cfg(not(all(test, feature = "internal-api", feature = "experimental-foreign")))]
async fn probe_portable_completion() {}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
fn probe_portable_admission_publish() {
    if let Some(probe) = PORTABLE_ADMISSION_PUBLISH_PROBE.lock().clone() {
        probe.reached.wait();
        probe.resume.wait();
    }
}

#[cfg(not(all(test, feature = "internal-api", feature = "experimental-foreign")))]
fn probe_portable_admission_publish() {}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
async fn probe_portable_result() {
    let probe = PORTABLE_RESULT_PROBE.lock().clone();
    if let Some(probe) = probe {
        probe.reached.add_permits(1);
        probe
            .resume
            .acquire()
            .await
            .expect("portable result probe remains open")
            .forget();
    }
}

#[cfg(not(all(test, feature = "internal-api", feature = "experimental-foreign")))]
async fn probe_portable_result() {}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
async fn probe_portable_cleanup() {
    let probe = PORTABLE_CLEANUP_PROBE.lock().clone();
    if let Some(probe) = probe {
        probe.reached.add_permits(1);
        probe
            .resume
            .acquire()
            .await
            .expect("portable cleanup probe remains open")
            .forget();
    }
}

#[cfg(not(all(test, feature = "internal-api", feature = "experimental-foreign")))]
async fn probe_portable_cleanup() {}

#[cfg(test)]
fn probe_visible_publish(service: &'static str) {
    let probe = VISIBLE_PUBLISH_PROBE.lock().clone();
    if let Some(probe) = probe.filter(|probe| probe.service == service) {
        probe.reached.wait();
        probe.resume.wait();
    }
}

/// Private, non-zero-sized token proving a realm's Runtime membership.
pub(crate) struct RealmMembership {
    _identity: u8,
}

impl RealmMembership {
    pub(crate) fn new() -> Self {
        Self { _identity: 0 }
    }
}

/// An opaque Runtime-local placement identity for exact Service slots.
///
/// A realm carries no Service name, hierarchy, fallback rule, Event routing,
/// lifecycle ownership, or textual rendezvous policy. Allocate one through
/// [`Context::new_service_realm`] and install mappings atomically through
/// [`Context::with_service_realms`]. Realms from different Runtimes always
/// compare unequal.
#[derive(Clone)]
pub struct ServiceRealm {
    membership: Arc<RealmMembership>,
    key: Arc<RealmKey>,
}

impl ServiceRealm {
    pub(crate) fn new(membership: Arc<RealmMembership>, key: RealmKey) -> Self {
        Self {
            membership,
            key: Arc::new(key),
        }
    }

    pub(crate) fn belongs_to(&self, membership: &Arc<RealmMembership>) -> bool {
        Arc::ptr_eq(&self.membership, membership)
    }

    pub(crate) fn key(&self) -> RealmKey {
        *self.key
    }

    pub(crate) fn downgrade(&self) -> WeakServiceRealm {
        WeakServiceRealm {
            membership: Arc::downgrade(&self.membership),
            key: Arc::downgrade(&self.key),
        }
    }
}

/// A non-owning foreign projection of a Core Service realm.
#[doc(hidden)]
pub struct WeakServiceRealm {
    membership: std::sync::Weak<RealmMembership>,
    key: std::sync::Weak<RealmKey>,
}

impl WeakServiceRealm {
    /// Resolve the exact realm while a Core Context or caller retains it.
    pub fn upgrade(&self) -> Option<ServiceRealm> {
        Some(ServiceRealm {
            membership: self.membership.upgrade()?,
            key: self.key.upgrade()?,
        })
    }
}

impl std::fmt::Debug for ServiceRealm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ServiceRealm(..)")
    }
}

impl PartialEq for ServiceRealm {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && Arc::ptr_eq(&self.membership, &other.membership)
    }
}

impl Eq for ServiceRealm {}

impl Hash for ServiceRealm {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.membership), state);
        self.key.hash(state);
    }
}

/// A complete Service-realm mapping batch was invalid.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RealmMappingError {
    /// One Service name occurred more than once in the batch.
    #[error("service `{service}` is mapped more than once")]
    DuplicateService {
        /// The duplicated Service name.
        service: String,
    },
    /// A mapping used a realm allocated by another Runtime.
    #[error("service `{service}` uses a realm from another Runtime")]
    ForeignRealm {
        /// The Service name carrying the foreign realm.
        service: String,
    },
}

/// Marker trait linking a Rust type to one Runtime-local named Service contract.
pub trait Service: Send + Sync + 'static {
    /// The Service contract name.
    const NAME: &'static str;
}

/// Exact, versioned identity of one language-neutral portable contract.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PortableContract {
    namespace: Arc<str>,
    package: Arc<str>,
    interface: Arc<str>,
    version: Arc<str>,
    schema_sha256: [u8; 32],
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableContract {
    /// Construct a contract coordinate. Empty coordinate segments are rejected.
    pub fn new(
        namespace: impl Into<String>,
        package: impl Into<String>,
        interface: impl Into<String>,
        version: impl Into<String>,
        schema_sha256: [u8; 32],
    ) -> Result<Self, PortableContractError> {
        let parts = [
            namespace.into(),
            package.into(),
            interface.into(),
            version.into(),
        ];
        if parts.iter().any(|part| part.is_empty()) {
            return Err(PortableContractError::EmptyCoordinateSegment);
        }
        Ok(Self {
            namespace: Arc::from(parts[0].clone()),
            package: Arc::from(parts[1].clone()),
            interface: Arc::from(parts[2].clone()),
            version: Arc::from(parts[3].clone()),
            schema_sha256,
        })
    }

    /// Namespace coordinate.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Package coordinate.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Interface coordinate.
    pub fn interface(&self) -> &str {
        &self.interface
    }

    /// Exact semantic version coordinate.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Binary SHA-256 digest of the contract schema.
    pub fn schema_sha256(&self) -> &[u8; 32] {
        &self.schema_sha256
    }
}

/// Invalid portable contract identity.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PortableContractError {
    /// A coordinate segment was empty.
    #[error("portable contract coordinate contains an empty segment")]
    EmptyCoordinateSegment,
}

/// One node in a validated, non-recursive portable value packet.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum PortableValueNode {
    /// Unit.
    Unit,
    /// Boolean.
    Boolean(bool),
    /// Signed integer.
    Signed(i64),
    /// Unsigned integer.
    Unsigned(u64),
    /// IEEE-754 binary64.
    Float64(f64),
    /// Unicode text.
    Text(String),
    /// Opaque bytes.
    Bytes(Vec<u8>),
    /// Ordered child node references.
    Sequence(Vec<u32>),
    /// Named child node references.
    Fields(Vec<(String, u32)>),
    /// Named variant case with an optional payload reference.
    Variant(String, Option<u32>),
}

/// A language-neutral value graph validated before callback execution.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq)]
pub struct ValuePacket {
    /// Root node index.
    pub root: u32,
    /// Non-recursive node table.
    pub nodes: Vec<PortableValueNode>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl ValuePacket {
    /// Validate references and reject cycles.
    pub fn validate(&self) -> Result<(), ValuePacketError> {
        let root = usize::try_from(self.root).map_err(|_| ValuePacketError::InvalidReference)?;
        if root >= self.nodes.len() {
            return Err(ValuePacketError::InvalidReference);
        }
        let children = |index: usize| -> Vec<u32> {
            match &self.nodes[index] {
                PortableValueNode::Sequence(items) => items.clone(),
                PortableValueNode::Fields(fields) => {
                    fields.iter().map(|(_, child)| *child).collect()
                }
                PortableValueNode::Variant(_, child) => child.iter().copied().collect(),
                _ => Vec::new(),
            }
        };
        let mut state = vec![0_u8; self.nodes.len()];
        for start in std::iter::once(root).chain(0..self.nodes.len()) {
            if state[start] != 0 {
                continue;
            }
            let mut stack = vec![(start, children(start), 0_usize)];
            state[start] = 1;
            while let Some((index, references, next)) = stack.last_mut() {
                if *next == references.len() {
                    state[*index] = 2;
                    stack.pop();
                    continue;
                }
                let child = usize::try_from(references[*next])
                    .map_err(|_| ValuePacketError::InvalidReference)?;
                *next += 1;
                if child >= self.nodes.len() {
                    return Err(ValuePacketError::InvalidReference);
                }
                match state[child] {
                    1 => return Err(ValuePacketError::Cycle),
                    2 => continue,
                    _ => {
                        state[child] = 1;
                        stack.push((child, children(child), 0));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
mod portable_value_tests {
    use super::{PortableValueNode, ValuePacket, ValuePacketError};

    #[test]
    fn rejects_an_invalid_reference_in_an_unreachable_node() {
        let packet = ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Unit,
                PortableValueNode::Sequence(vec![2]),
            ],
        };

        assert_eq!(packet.validate(), Err(ValuePacketError::InvalidReference));
    }

    #[test]
    fn rejects_a_cycle_in_an_unreachable_component() {
        let packet = ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Unit,
                PortableValueNode::Sequence(vec![2]),
                PortableValueNode::Variant("back".into(), Some(1)),
            ],
        };

        assert_eq!(packet.validate(), Err(ValuePacketError::Cycle));
    }

    #[test]
    fn validates_a_deep_node_table_without_using_the_host_stack() {
        let depth = 100_000_u32;
        let mut nodes = (1..depth)
            .map(|next| PortableValueNode::Sequence(vec![next]))
            .collect::<Vec<_>>();
        nodes.push(PortableValueNode::Unit);
        let packet = ValuePacket { root: 0, nodes };

        assert_eq!(packet.validate(), Ok(()));
    }
}

/// Invalid portable value packet.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ValuePacketError {
    /// A node reference is outside the node table.
    #[error("portable value packet contains an invalid reference")]
    InvalidReference,
    /// The value graph contains a cycle.
    #[error("portable value packet contains a cycle")]
    Cycle,
}

/// Future returned by a portable Service endpoint.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub type PortableServiceFuture =
    Pin<Box<dyn Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send>>;

/// Move-only destination adapter reservation for one claim-bearing call.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableCallReservation {
    invoke:
        Box<dyn FnOnce(crate::capability::PortableAdmittedCall) -> PortableServiceFuture + Send>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableCallReservation {
    /// Reserve destination-local state without publishing authority. Dropping
    /// this value rolls that reservation back.
    pub fn new<F>(invoke: F) -> Self
    where
        F: FnOnce(crate::capability::PortableAdmittedCall) -> PortableServiceFuture
            + Send
            + 'static,
    {
        Self {
            invoke: Box::new(invoke),
        }
    }

    fn invoke(self, call: crate::capability::PortableAdmittedCall) -> PortableServiceFuture {
        (self.invoke)(call)
    }
}

/// Opaque semantic execution-domain capability owned by an executor adapter.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone)]
pub struct PortableExecutionDomain {
    identity: Arc<()>,
    policy: PortableExecutionDomainPolicy,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PortableExecutionDomainPolicy {
    Reentrant,
    Serialized,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableExecutionDomain {
    /// Issue a domain whose callbacks may re-enter from any origin.
    pub fn reentrant() -> Self {
        Self {
            identity: Arc::new(()),
            policy: PortableExecutionDomainPolicy::Reentrant,
        }
    }

    /// Issue a serialized domain that refuses invocation from itself.
    pub fn serialized() -> Self {
        Self {
            identity: Arc::new(()),
            policy: PortableExecutionDomainPolicy::Serialized,
        }
    }

    pub(crate) fn admits(&self, consumer: &Self) -> bool {
        match self.policy {
            PortableExecutionDomainPolicy::Reentrant => true,
            PortableExecutionDomainPolicy::Serialized
                if Arc::ptr_eq(&self.identity, &consumer.identity) =>
            {
                false
            }
            PortableExecutionDomainPolicy::Serialized => true,
        }
    }

    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.policy == other.policy && Arc::ptr_eq(&self.identity, &other.identity)
    }
}

/// Core-storable callback endpoint adapted by Rust, JavaScript, or Wasm executors.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub trait PortableServiceEndpoint: Send + Sync + 'static {
    /// Invoke the provider callback.
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture;

    /// Reserve destination adapter state before Core commits authority.
    /// Value-only endpoints accept only empty claim sets.
    fn reserve_call(
        &self,
        envelope: &crate::capability::PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        let _ = envelope;
        Err(PortableServiceFailure {
            code: "portable-claims-unsupported".into(),
            message: "this endpoint has no generated capability carrier".into(),
            receipt: None,
        })
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct ClosurePortableServiceEndpoint<F> {
    handler: F,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl<F, Fut> PortableServiceEndpoint for ClosurePortableServiceEndpoint<F>
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send + 'static,
{
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture {
        Box::pin((self.handler)(request))
    }
}

/// Adapt one callback without attaching execution-domain semantics to it.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub fn portable_endpoint<F, Fut>(handler: F) -> Arc<dyn PortableServiceEndpoint>
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send + 'static,
{
    Arc::new(ClosurePortableServiceEndpoint { handler })
}

/// Provider-reported portable domain failure.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableFailureReceipt {
    /// Provider-side invocation identity.
    pub invocation: u64,
    /// Exact provider occurrence identity within its executor domain.
    pub provider: Option<u64>,
    /// Exact borrowed capability occurrence, when codec rejection precedes provider work.
    pub reference: Option<u64>,
}

/// Provider-reported portable domain failure.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PortableServiceFailure {
    /// Stable contract-defined error code.
    pub code: String,
    /// Human-readable detail.
    pub message: String,
    /// Structured executor receipt, independent from contract code and message.
    pub receipt: Option<PortableFailureReceipt>,
}

/// Failure to publish or resolve a portable Service.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PortableServiceError {
    /// The executor did not bind this Context to an execution domain.
    #[error("the portable execution domain is not bound")]
    ExecutionDomainUnbound,
    /// The current generation is closed.
    #[error("the current Context generation is closed")]
    StaleGeneration,
    /// No visible occurrence exists in the selected realm.
    #[error("service `{service}` is unavailable")]
    Unavailable {
        /// Requested Service name.
        service: ServiceName,
    },
    /// The name is bound to another exact contract.
    #[error("service `{service}` belongs to a different portable contract")]
    ContractMismatch {
        /// Conflicting Service name.
        service: ServiceName,
    },
    /// The slot already has a live occurrence.
    #[error("service `{service}` already has a publication in this realm")]
    DuplicatePublication {
        /// Occupied Service name.
        service: ServiceName,
    },
    /// A retained occurrence was withdrawn or replaced.
    #[error("service `{service}` occurrence is stale")]
    StaleOccurrence {
        /// Withdrawn Service name.
        service: ServiceName,
    },
    /// The request or response packet is malformed.
    #[error(transparent)]
    InvalidPacket(#[from] ValuePacketError),
    /// The provider returned a contract-defined failure.
    #[error(transparent)]
    Provider(#[from] PortableServiceFailure),
    /// The provider callback panicked while handling the request.
    #[error("portable Service provider panicked: {diagnostic}")]
    ProviderPanicked {
        /// Normalized panic diagnostic.
        diagnostic: String,
    },
    /// The provider executor cannot re-enter the caller's serialized execution domain.
    #[error("service `{service}` cannot re-enter its serialized execution domain")]
    ExecutionDomainReentryUnsupported {
        /// Service whose provider would have to re-enter itself.
        service: ServiceName,
    },
}

/// Portable call refusal with lossless pre-commit recovery. After commit,
/// `recover` is absent: transferred ownership belongs to destination/provider
/// journals, borrowed ownership remains in its source-owner journal, and the
/// provider journal owns callback cleanup.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableCallFailure {
    error: PortableServiceError,
    recover: Option<crate::capability::PortableCallEnvelope>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableCallFailure {
    /// Construct an adapter-side post-commit failure without recovery authority.
    pub fn post_commit(error: PortableServiceError) -> Self {
        Self {
            error,
            recover: None,
        }
    }
    /// Exact portable Service failure.
    pub fn error(&self) -> &PortableServiceError {
        &self.error
    }
    /// Consume the failure and recover the intact pre-commit envelope, if any.
    pub fn into_parts(
        self,
    ) -> (
        PortableServiceError,
        Option<crate::capability::PortableCallEnvelope>,
    ) {
        (self.error, self.recover)
    }

    /// Consume this failure into its error and typed pre-commit recovery.
    /// Post-commit failures return no recovery authority.
    pub fn into_recovery(
        self,
    ) -> (
        PortableServiceError,
        Option<crate::capability::PortableCallRecovery>,
    ) {
        (
            self.error,
            self.recover
                .map(crate::capability::PortableCallRecovery::new),
        )
    }
}

/// An owned, Runtime-usable Service name.
///
/// Native [`Service`] implementations continue to use their static `NAME`.
/// Foreign adapters use this type so a runtime name never has to be leaked to
/// obtain a `'static` reference.
#[derive(Clone, Eq)]
pub struct ServiceName(Arc<str>);

impl ServiceName {
    /// Own one exact Service name.
    pub fn new(name: impl Into<String>) -> Self {
        Self(Arc::from(name.into()))
    }

    /// Borrow the exact textual name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&'static str> for ServiceName {
    fn from(name: &'static str) -> Self {
        Self(Arc::from(name))
    }
}

impl From<String> for ServiceName {
    fn from(name: String) -> Self {
        Self(Arc::from(name))
    }
}

impl Borrow<str> for ServiceName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for ServiceName {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Hash for ServiceName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl std::fmt::Debug for ServiceName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("ServiceName").field(&self.0).finish()
    }
}

impl std::fmt::Display for ServiceName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Exact contract identity for an opaque value that stays inside one executor
/// compatibility domain.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExecutorLocalContract {
    executor_family: Arc<str>,
    binding_abi: Arc<str>,
    local_contract: Arc<str>,
}

impl ExecutorLocalContract {
    /// Construct one exact executor-local contract coordinate.
    pub fn new(
        executor_family: impl Into<String>,
        binding_abi: impl Into<String>,
        local_contract: impl Into<String>,
    ) -> Self {
        Self {
            executor_family: Arc::from(executor_family.into()),
            binding_abi: Arc::from(binding_abi.into()),
            local_contract: Arc::from(local_contract.into()),
        }
    }

    /// Executor implementation family participating in local identity.
    pub fn executor_family(&self) -> &str {
        &self.executor_family
    }

    /// Exact host-binding ABI identity.
    pub fn binding_abi(&self) -> &str {
        &self.binding_abi
    }

    /// Exact executor-local value/call contract.
    pub fn local_contract(&self) -> &str {
        &self.local_contract
    }
}

/// Opaque, generation-bound identity of one executor-local value.
///
/// The engine keeps the actual object/function/resource in its compatibility
/// domain. Core stores only this identity in the authoritative Service
/// occurrence; it never downcasts or serializes the engine value. A value is
/// issued by one `ForeignContextCapability`
/// generation and must be explicitly rebound to obtain a wrapper for a later
/// generation. Clones never acquire new lifecycle authority.
#[derive(Clone)]
pub struct ExecutorLocalValue {
    identity: Arc<()>,
    contract: ExecutorLocalContract,
    #[cfg(feature = "internal-api")]
    owner: Weak<Fiber>,
    #[cfg(feature = "internal-api")]
    owner_generation: crate::fiber::GenerationId,
}

impl ExecutorLocalValue {
    #[cfg(feature = "internal-api")]
    fn bound(
        identity: Arc<()>,
        contract: ExecutorLocalContract,
        owner: Weak<Fiber>,
        owner_generation: crate::fiber::GenerationId,
    ) -> Self {
        Self {
            identity,
            contract,
            owner,
            owner_generation,
        }
    }

    /// Return the exact executor-local contract carried by this wrapper.
    pub fn contract(&self) -> &ExecutorLocalContract {
        &self.contract
    }

    /// Validate the exact provider generation that issued this wrapper.
    ///
    /// Executor/domain code must call this before dereferencing the opaque
    /// identity. Success is a point-in-time preflight; semantic publication
    /// validates again at its own core-owned commit boundary.
    #[cfg(feature = "internal-api")]
    pub fn validate(&self) -> std::result::Result<(), ExecutorLocalValueError> {
        let owner = self
            .owner
            .upgrade()
            .ok_or(ExecutorLocalValueError::StaleGeneration)?;
        owner
            .admits_generation(&self.owner_generation)
            .then_some(())
            .ok_or(ExecutorLocalValueError::StaleGeneration)
    }
}

impl PartialEq for ExecutorLocalValue {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl Eq for ExecutorLocalValue {}

impl Hash for ExecutorLocalValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.identity), state);
    }
}

/// Failure to dereference one executor-local value wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExecutorLocalValueError {
    /// The generation that issued this wrapper is closed or replaced.
    #[error("the executor-local value generation is stale")]
    StaleGeneration,
}

impl std::fmt::Debug for ExecutorLocalValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ExecutorLocalValue(..)")
    }
}

/// Failure to resolve or use one exact executor-local Service occurrence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExecutorLocalLookupError {
    /// The calling foreign generation is no longer admitted.
    #[error("the foreign Context generation is stale")]
    StaleGeneration,
    /// The selected exact realm has no visible occurrence.
    #[error("service `{service}` is unavailable")]
    Unavailable {
        /// Requested Service name.
        service: ServiceName,
    },
    /// The Runtime already bound the name to another exact contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// Name already bound to another exact contract.
        service: ServiceName,
    },
    /// A previously resolved occurrence was withdrawn or replaced.
    #[error("service `{service}` occurrence is stale")]
    StaleOccurrence {
        /// Service whose resolved occurrence is no longer current.
        service: ServiceName,
    },
}

/// Admission failure for an executor-local Service publication.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExecutorLocalPublishError {
    /// The issuing foreign generation is no longer admitted.
    #[error("the foreign Context generation is stale")]
    StaleGeneration,
    /// The opaque value wrapper belongs to a closed or replaced generation.
    #[error("service `{service}` received a stale executor-local value")]
    StaleValue {
        /// Service that rejected the stale value.
        service: ServiceName,
    },
    /// The opaque value wrapper belongs to another currently-live generation.
    #[error("service `{service}` received a value from another generation")]
    ValueGenerationMismatch {
        /// Service that rejected the foreign generation value.
        service: ServiceName,
    },
    /// The exact slot already has a live current occurrence.
    #[error("service `{service}` already has a publication in this realm")]
    DuplicatePublication {
        /// Occupied Service name.
        service: ServiceName,
    },
    /// The Runtime already bound the name to another exact contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// Name already bound to another exact contract.
        service: ServiceName,
    },
}

/// Failure to replace the value of one current executor-local Service
/// occurrence through its exact provider generation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExecutorLocalSetError {
    /// The calling foreign generation is no longer admitted.
    #[error("the foreign Context generation is stale")]
    StaleGeneration,
    /// The opaque value wrapper belongs to a closed or replaced generation.
    #[error("service `{service}` received a stale executor-local value")]
    StaleValue {
        /// Service that rejected the stale value.
        service: ServiceName,
    },
    /// The opaque value wrapper belongs to another currently-live generation.
    #[error("service `{service}` received a value from another generation")]
    ValueGenerationMismatch {
        /// Service that rejected the foreign generation value.
        service: ServiceName,
    },
    /// The selected exact realm has no current occurrence.
    #[error("service `{service}` is unavailable")]
    Unavailable {
        /// Requested Service name.
        service: ServiceName,
    },
    /// The current occurrence belongs to another provider Fiber.
    #[error("service `{service}` belongs to another provider")]
    ForeignProvider {
        /// Service owned by another provider.
        service: ServiceName,
    },
    /// The Runtime already bound the name to another exact contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// Name already bound to another exact contract.
        service: ServiceName,
    },
}

/// Failure to control one exact executor-local publication occurrence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExecutorLocalControlError {
    /// The publication was withdrawn or replaced.
    #[error("service `{service}` publication is stale")]
    StaleOccurrence {
        /// Service whose publication occurrence is no longer current.
        service: ServiceName,
    },
    /// The publication's issuing generation is no longer admitted.
    #[error("service `{service}` publication generation is stale")]
    StaleGeneration {
        /// Service whose issuing generation is closed.
        service: ServiceName,
    },
}

/// A Service contract that owns typed source preparation and layer composition.
pub trait ConfigurableService: Service {
    /// Consumer-facing source configuration.
    type Config;
    /// One prepared configuration layer retained by the framework.
    type Layer: Send + Sync + 'static;
    /// The complete composed configuration delivered to the operation.
    type Resolved: Send + 'static;
    /// Failure while preparing source configuration.
    type PrepareError: std::error::Error;
    /// Failure while composing prepared layers.
    type ComposeError: std::error::Error;

    /// Validate and prepare one source configuration synchronously.
    fn prepare_config(config: Self::Config)
    -> std::result::Result<Self::Layer, Self::PrepareError>;

    /// Compose the optional base, ordered intercept layers, and optional head.
    fn compose_config<'a>(
        base: Option<&'a Self::Layer>,
        layers: impl IntoIterator<Item = &'a Self::Layer>,
        head: Option<&'a Self::Layer>,
    ) -> std::result::Result<Self::Resolved, Self::ComposeError>;
}

/// Failure to resolve one ConfigurableService's complete typed configuration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigResolutionError<E: std::error::Error> {
    /// A same-name prepared layer belongs to another Service contract.
    #[error("configuration for service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: &'static str,
    },
    /// The Service contract rejected composition.
    #[error("service configuration composition failed: {0}")]
    Compose(E),
}

/// Exact visible lookup failure.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceLookupError {
    /// The exact selected realm has no visible publication.
    #[error("service `{service}` is unavailable")]
    Unavailable {
        /// The requested Service name.
        service: &'static str,
    },
    /// The Runtime already binds this name to another typed contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: &'static str,
    },
}

/// Service publication admission failure.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServicePublishError {
    /// The current Context generation no longer admits registrations.
    #[error("the current Context generation is closed")]
    InactiveContext,
    /// The exact slot already has an eligible current publication.
    #[error("service `{service}` already has a publication in this realm")]
    DuplicatePublication {
        /// The occupied Service name.
        service: &'static str,
    },
    /// The Runtime already binds this name to another typed contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: &'static str,
    },
}

/// Failure to control one exact Service publication occurrence.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceControlError {
    /// The capability no longer names the current occurrence in its exact slot.
    #[error("service `{service}` publication is stale")]
    StalePublication {
        /// The Service whose exact publication is no longer current.
        service: &'static str,
    },
    /// The exact occurrence is still current, but its generation no longer admits mutation.
    #[error("service `{service}` publication mutation is closed")]
    MutationClosed {
        /// The Service whose current publication can no longer be mutated.
        service: &'static str,
    },
}

/// Opaque identity of one successful Service publication occurrence.
///
/// Equality is allocation identity: every replacement receives a fresh value,
/// so stale cleanup can never compare equal to a later publication.
#[derive(Clone)]
pub(crate) struct ServiceOccurrenceId(Arc<u8>);

impl ServiceOccurrenceId {
    pub(crate) fn fresh() -> Self {
        Self(Arc::new(0))
    }
}

impl PartialEq for ServiceOccurrenceId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ServiceOccurrenceId {}
impl std::hash::Hash for ServiceOccurrenceId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

impl std::fmt::Debug for ServiceOccurrenceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServiceOccurrenceId(..)")
    }
}

#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "internal-api"), allow(dead_code))]
enum ServiceContractIdentity {
    Native(std::any::TypeId),
    ExecutorLocal(ExecutorLocalContract),
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    Portable(PortableContract),
}

#[cfg_attr(not(feature = "internal-api"), allow(dead_code))]
enum ServicePayload {
    Native(Arc<dyn Any + Send + Sync>),
    ExecutorLocal(ExecutorLocalValue),
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    Portable(PortableEndpointOccurrence),
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PortableEndpointOccurrence {
    endpoint: Arc<dyn PortableServiceEndpoint>,
    domain: PortableExecutionDomain,
    provider_generation: crate::fiber::GenerationId,
}

struct ServiceSlot {
    occurrence: ServiceOccurrenceId,
    value: ServicePayload,
    contract: ServiceContractIdentity,
    fiber: Weak<Fiber>,
}

#[derive(Default)]
struct ServiceState {
    /// A Service name binds one typed contract for the Runtime lifetime.
    contracts: HashMap<ServiceName, ServiceContractIdentity>,
    /// Exactly one current occupied occurrence per `(Service, realm)` slot.
    slots: HashMap<(RealmKey, ServiceName), ServiceSlot>,
}

#[derive(Clone, Copy)]
enum ServiceInstallRefusal {
    Duplicate,
    ContractMismatch,
}

type ServiceInstallSuccess = (Option<ServiceSlot>, Option<CommittedServiceDrift>);
type ServiceInstallError = (ServiceInstallRefusal, Box<ServiceSlot>);

/// Durable Service-drift obligations committed inside the ServiceStore semantic
/// mutation section. Driving them is deliberately deferred until after every
/// Service lock is released.
pub(crate) struct CommittedServiceDrift {
    affected: Vec<Arc<Fiber>>,
    /// When the derived dependency index is unavailable, retain the complete
    /// Registry snapshot until after the enclosing ServiceStore lock is gone.
    /// Filtering that snapshot inside the semantic commit must not run a
    /// potentially last-reference Fiber/plugin/config drop under ServiceStore
    /// synchronization (ADR 0029).
    retained_snapshot: Vec<Arc<Fiber>>,
}

impl CommittedServiceDrift {
    /// Called only from a ServiceStore semantic-mutation critical section.
    ///
    /// The proved nested bookkeeping direction is ServiceStore -> dependency
    /// projection/Registry. Those stores never call back into ServiceStore while
    /// holding their guards. The complete-index path already retains one Arc for
    /// every deduplicated Fiber before redundant clones drop; the fallback path
    /// explicitly retains every resident Arc until [`Self::kick`] runs outside
    /// ServiceStore synchronization.
    fn commit(root: &Root, edges: &[(String, RealmKey)]) -> Self {
        let (affected, retained_snapshot) = root.dependents_for_edges_with_retention(edges);
        for fiber in &affected {
            fiber.slot.commit_recheck();
        }
        Self {
            affected,
            retained_snapshot,
        }
    }

    pub(crate) fn kick(self, root: &Arc<Root>) {
        let Self {
            affected,
            retained_snapshot,
        } = self;
        #[cfg(test)]
        if let Some(probe) = DRIFT_KICK_PROBE.lock().clone()
            && probe.root.ptr_eq(&Arc::downgrade(root))
            && probe.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            probe.reached.wait();
            probe.resume.wait();
        }
        for fiber in affected {
            fiber.kick_committed_recheck(root);
            // Disposal can unlink this dependent after the semantic snapshot.
            // Its last Arc can then destroy a user Plugin or Input while the
            // provider still holds its lifecycle slot.
            let logger = root.logger.logger_for_fiber(&fiber.name);
            crate::contained::contain("Service dependent destruction", Some(&logger), || {
                drop(fiber)
            });
        }
        // The fallback is test-only today, but has the same ownership rule.
        // Keep each destructor separate so one panic cannot skip the rest.
        for fiber in retained_snapshot {
            let logger = root.logger.logger_for_fiber(&fiber.name);
            crate::contained::contain("Service snapshot destruction", Some(&logger), || {
                drop(fiber)
            });
        }
    }
}

struct ServiceSlotPublish<'a> {
    root: &'a Arc<Root>,
    owner: &'a Arc<Fiber>,
    store: &'a ServiceStore,
    key: RealmKey,
    name: ServiceName,
    slot: Option<ServiceSlot>,
    evicted: Option<ServiceSlot>,
    drift: Option<CommittedServiceDrift>,
    refusal: Option<ServiceInstallRefusal>,
}

impl crate::gated::PublishStep for ServiceSlotPublish<'_> {
    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        let slot = self.slot.take().expect("publish runs once");
        match self
            .store
            .install(self.root, self.owner, slot, self.key, self.name.clone())
        {
            Ok((evicted, drift)) => {
                self.evicted = evicted;
                self.drift = drift;
                Ok(())
            }
            Err((refusal, slot)) => {
                self.slot = Some(*slot);
                self.refusal = Some(refusal);
                // The gated seam needs only an abort signal here. The exact
                // operation error is retained privately on this publish step
                // and returned by Context::provide after every lock is released.
                Err(crate::gated::PublishRefused)
            }
        }
    }
}

/// Runtime-local Service contract binding and exact-slot occurrence store.
#[derive(Default)]
pub(crate) struct ServiceStore {
    state: Mutex<ServiceState>,
}

pub(crate) enum ServiceDependencyResolution {
    Assigned(ServiceOccurrenceId),
    Missing,
    ContractMismatch,
}

impl ServiceDependencyResolution {
    pub(crate) fn occurrence(self) -> Option<ServiceOccurrenceId> {
        match self {
            Self::Assigned(occurrence) => Some(occurrence),
            Self::Missing | Self::ContractMismatch => None,
        }
    }
}

impl ServiceStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn install(
        &self,
        root: &Root,
        owner: &Arc<Fiber>,
        slot: ServiceSlot,
        key: RealmKey,
        name: ServiceName,
    ) -> std::result::Result<ServiceInstallSuccess, ServiceInstallError> {
        let mut state = self.state.lock();
        if let Some(contract) = state.contracts.get(name.as_str()) {
            if *contract != slot.contract {
                return Err((ServiceInstallRefusal::ContractMismatch, Box::new(slot)));
            }
        } else {
            state.contracts.insert(name.clone(), slot.contract.clone());
        }

        if let Some(existing) = state.slots.get(&(key, name.clone()))
            && existing
                .fiber
                .upgrade()
                .is_some_and(|fiber| fiber.is_alive())
        {
            return Err((ServiceInstallRefusal::Duplicate, Box::new(slot)));
        }

        // Visibility and its durable affected-set obligation are one semantic
        // commit (ADR 0031). Commit the revision before mutating the slot while
        // holding the ServiceStore lock: target reconstruction cannot observe
        // the new slot until every pre-existing dependent already carries the
        // obligation. A dependent registered after this snapshot blocks on this
        // same lock in its initial target read and therefore sees the new slot.
        let drift = (owner.state() == crate::fiber::FiberState::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.as_str().to_owned(), key)]));
        let evicted = state.slots.remove(&(key, name.clone()));
        state.slots.insert((key, name), slot);
        Ok((evicted, drift))
    }

    fn visible(slot: &ServiceSlot) -> bool {
        slot.fiber.upgrade().is_some_and(|fiber| {
            fiber.is_alive() && fiber.state() == crate::fiber::FiberState::Active
        })
    }

    pub(crate) fn dependency_resolution(
        &self,
        key: &RealmKey,
        name: &str,
        executor_local_contract: Option<&ExecutorLocalContract>,
    ) -> ServiceDependencyResolution {
        let state = self.state.lock();
        let Some((canonical_name, bound_contract)) = state.contracts.get_key_value(name) else {
            return ServiceDependencyResolution::Missing;
        };
        if let Some(contract) = executor_local_contract {
            let expected = ServiceContractIdentity::ExecutorLocal(contract.clone());
            if *bound_contract != expected {
                return ServiceDependencyResolution::ContractMismatch;
            }
        }
        let Some(slot) = state.slots.get(&(*key, canonical_name.clone())) else {
            return ServiceDependencyResolution::Missing;
        };
        if let Some(contract) = executor_local_contract
            && slot.contract != ServiceContractIdentity::ExecutorLocal(contract.clone())
        {
            return ServiceDependencyResolution::ContractMismatch;
        }
        if Self::visible(slot) {
            ServiceDependencyResolution::Assigned(slot.occurrence.clone())
        } else {
            ServiceDependencyResolution::Missing
        }
    }

    fn visible_value<S: Service>(
        &self,
        key: RealmKey,
    ) -> std::result::Result<Arc<S>, ServiceLookupError> {
        let value = {
            let state = self.state.lock();
            let Some((name, contract)) = state.contracts.get_key_value(S::NAME) else {
                return Err(ServiceLookupError::Unavailable { service: S::NAME });
            };
            if *contract != ServiceContractIdentity::Native(std::any::TypeId::of::<S>()) {
                return Err(ServiceLookupError::ContractMismatch { service: S::NAME });
            }
            let Some(slot) = state
                .slots
                .get(&(key, name.clone()))
                .filter(|slot| Self::visible(slot))
            else {
                return Err(ServiceLookupError::Unavailable { service: S::NAME });
            };
            match &slot.value {
                ServicePayload::Native(value) => value.clone(),
                ServicePayload::ExecutorLocal(_) => {
                    return Err(ServiceLookupError::ContractMismatch { service: S::NAME });
                }
                #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
                ServicePayload::Portable(_) => {
                    return Err(ServiceLookupError::ContractMismatch { service: S::NAME });
                }
            }
        };
        value
            .downcast::<S>()
            .map_err(|_| ServiceLookupError::ContractMismatch { service: S::NAME })
    }

    #[cfg(feature = "internal-api")]
    fn visible_executor_local(
        &self,
        key: RealmKey,
        name: &ServiceName,
        contract: &ExecutorLocalContract,
        expected: Option<&ServiceOccurrenceId>,
        consumer: &Weak<Fiber>,
        generation: &crate::fiber::GenerationId,
    ) -> std::result::Result<(ServiceOccurrenceId, ExecutorLocalValue), ExecutorLocalLookupError>
    {
        let Some(consumer_fiber) = consumer.upgrade() else {
            return Err(ExecutorLocalLookupError::StaleGeneration);
        };
        if !consumer_fiber.admits_generation(generation) {
            return Err(ExecutorLocalLookupError::StaleGeneration);
        }
        let state = self.state.lock();
        let expected_contract = ServiceContractIdentity::ExecutorLocal(contract.clone());
        if state
            .contracts
            .get(name.as_str())
            .is_some_and(|bound| *bound != expected_contract)
        {
            return Err(ExecutorLocalLookupError::ContractMismatch {
                service: name.clone(),
            });
        }
        let Some(slot) = state
            .slots
            .get(&(key, name.clone()))
            .filter(|slot| Self::visible(slot) || Weak::ptr_eq(&slot.fiber, consumer))
        else {
            return Err(match expected {
                Some(_) => ExecutorLocalLookupError::StaleOccurrence {
                    service: name.clone(),
                },
                None => ExecutorLocalLookupError::Unavailable {
                    service: name.clone(),
                },
            });
        };
        if slot.contract != expected_contract {
            return Err(ExecutorLocalLookupError::ContractMismatch {
                service: name.clone(),
            });
        }
        if expected.is_some_and(|expected| slot.occurrence != *expected) {
            return Err(ExecutorLocalLookupError::StaleOccurrence {
                service: name.clone(),
            });
        }
        let ServicePayload::ExecutorLocal(value) = &slot.value else {
            return Err(ExecutorLocalLookupError::ContractMismatch {
                service: name.clone(),
            });
        };
        Ok((slot.occurrence.clone(), value.clone()))
    }

    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    fn visible_portable(
        &self,
        key: RealmKey,
        name: &ServiceName,
        contract: &PortableContract,
        expected: Option<&ServiceOccurrenceId>,
        consumer: &Weak<Fiber>,
        generation: &crate::fiber::GenerationId,
    ) -> Result<(ServiceOccurrenceId, PortableAdmissionTarget), PortableServiceError> {
        let Some(consumer) = consumer.upgrade() else {
            return Err(PortableServiceError::StaleGeneration);
        };
        if !consumer.admits_generation(generation) {
            return Err(PortableServiceError::StaleGeneration);
        }
        let state = self.state.lock();
        let identity = ServiceContractIdentity::Portable(contract.clone());
        if state
            .contracts
            .get(name.as_str())
            .is_some_and(|bound| *bound != identity)
        {
            return Err(PortableServiceError::ContractMismatch {
                service: name.clone(),
            });
        }
        let Some(slot) = state.slots.get(&(key, name.clone())).filter(|slot| {
            Self::visible(slot) || Weak::ptr_eq(&slot.fiber, &Arc::downgrade(&consumer))
        }) else {
            return Err(match expected {
                Some(_) => PortableServiceError::StaleOccurrence {
                    service: name.clone(),
                },
                None => PortableServiceError::Unavailable {
                    service: name.clone(),
                },
            });
        };
        if slot.contract != identity {
            return Err(PortableServiceError::ContractMismatch {
                service: name.clone(),
            });
        }
        if expected.is_some_and(|expected| slot.occurrence != *expected) {
            return Err(PortableServiceError::StaleOccurrence {
                service: name.clone(),
            });
        }
        let ServicePayload::Portable(portable) = &slot.value else {
            return Err(PortableServiceError::ContractMismatch {
                service: name.clone(),
            });
        };
        Ok((
            slot.occurrence.clone(),
            PortableAdmissionTarget {
                provider: slot.fiber.clone(),
                provider_generation: portable.provider_generation.clone(),
                domain: portable.domain.clone(),
                endpoint: portable.endpoint.clone(),
            },
        ))
    }

    #[cfg(feature = "internal-api")]
    fn set_executor_local(
        &self,
        key: RealmKey,
        name: &ServiceName,
        contract: &ExecutorLocalContract,
        owner: &Arc<Fiber>,
        generation: &crate::fiber::GenerationId,
        value: ExecutorLocalValue,
    ) -> std::result::Result<ExecutorLocalValue, ExecutorLocalSetError> {
        let _gate = owner.service_mutation_gate.lock();
        if !owner.admits_generation_while_gated(generation) {
            return Err(ExecutorLocalSetError::StaleGeneration);
        }
        let mut state = self.state.lock();
        let expected_contract = ServiceContractIdentity::ExecutorLocal(contract.clone());
        if state
            .contracts
            .get(name.as_str())
            .is_some_and(|bound| *bound != expected_contract)
        {
            return Err(ExecutorLocalSetError::ContractMismatch {
                service: name.clone(),
            });
        }
        let Some(slot) = state.slots.get_mut(&(key, name.clone())) else {
            return Err(ExecutorLocalSetError::Unavailable {
                service: name.clone(),
            });
        };
        if slot.contract != expected_contract {
            return Err(ExecutorLocalSetError::ContractMismatch {
                service: name.clone(),
            });
        }
        if !Weak::ptr_eq(&slot.fiber, &Arc::downgrade(owner)) {
            return Err(ExecutorLocalSetError::ForeignProvider {
                service: name.clone(),
            });
        }
        let ServicePayload::ExecutorLocal(current) = &mut slot.value else {
            return Err(ExecutorLocalSetError::ContractMismatch {
                service: name.clone(),
            });
        };
        Ok(std::mem::replace(current, value))
    }

    #[cfg(feature = "internal-api")]
    fn remove_executor_local(
        &self,
        root: &Root,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        generation: &crate::fiber::GenerationId,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), ExecutorLocalControlError>
    {
        // Preserve stale-occurrence precedence without nesting the ServiceStore
        // outside the generation gate. The commit revalidates after acquiring
        // the canonical gate -> store order.
        if !self
            .state
            .lock()
            .slots
            .get(&(key, name.clone()))
            .is_some_and(|slot| slot.occurrence == *occurrence)
        {
            return Err(ExecutorLocalControlError::StaleOccurrence {
                service: name.clone(),
            });
        }
        let Some(owner) = owner.upgrade() else {
            return Err(ExecutorLocalControlError::StaleGeneration {
                service: name.clone(),
            });
        };
        let _gate = owner.service_mutation_gate.lock();
        if !owner.admits_generation_while_gated(generation) {
            return Err(ExecutorLocalControlError::StaleGeneration {
                service: name.clone(),
            });
        }
        let mut state = self.state.lock();
        let entry = match state.slots.entry((key, name.clone())) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().occurrence == *occurrence =>
            {
                entry
            }
            _ => {
                return Err(ExecutorLocalControlError::StaleOccurrence {
                    service: name.clone(),
                });
            }
        };
        let drift = (owner.state() == crate::fiber::FiberState::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.as_str().to_owned(), key)]));
        Ok((entry.remove(), drift))
    }

    fn set_exact(
        &self,
        key: RealmKey,
        name: &'static str,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        value: Arc<dyn Any + Send + Sync>,
    ) -> std::result::Result<
        Arc<dyn Any + Send + Sync>,
        (ServiceControlError, Arc<dyn Any + Send + Sync>),
    > {
        let service_name = ServiceName::from(name);
        if !self
            .state
            .lock()
            .slots
            .get(&(key, service_name.clone()))
            .is_some_and(|slot| slot.occurrence == *occurrence)
        {
            return Err((
                ServiceControlError::StalePublication { service: name },
                value,
            ));
        }
        let fiber = owner.upgrade();
        let _gate = fiber
            .as_ref()
            .map(|fiber| fiber.service_mutation_gate.lock());
        if !fiber
            .as_ref()
            .is_some_and(|fiber| fiber.assert_can_register().is_ok())
        {
            return Err((ServiceControlError::MutationClosed { service: name }, value));
        }
        let mut state = self.state.lock();
        let Some(slot) = state.slots.get_mut(&(key, service_name)) else {
            return Err((
                ServiceControlError::StalePublication { service: name },
                value,
            ));
        };
        if slot.occurrence != *occurrence {
            return Err((
                ServiceControlError::StalePublication { service: name },
                value,
            ));
        }
        let ServicePayload::Native(current) = &mut slot.value else {
            return Err((
                ServiceControlError::StalePublication { service: name },
                value,
            ));
        };
        Ok(std::mem::replace(current, value))
    }

    fn remove_exact(
        &self,
        root: &Root,
        key: RealmKey,
        name: &'static str,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), ServiceControlError>
    {
        let service_name = ServiceName::from(name);
        if !self
            .state
            .lock()
            .slots
            .get(&(key, service_name.clone()))
            .is_some_and(|slot| slot.occurrence == *occurrence)
        {
            return Err(ServiceControlError::StalePublication { service: name });
        }
        let fiber = owner.upgrade();
        let _gate = fiber
            .as_ref()
            .map(|fiber| fiber.service_mutation_gate.lock());
        let Some(owner_state) = fiber
            .as_ref()
            .filter(|fiber| fiber.assert_can_register().is_ok())
            .map(|fiber| fiber.state())
        else {
            return Err(ServiceControlError::MutationClosed { service: name });
        };
        let mut state = self.state.lock();
        let entry = match state.slots.entry((key, service_name)) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().occurrence == *occurrence =>
            {
                entry
            }
            _ => return Err(ServiceControlError::StalePublication { service: name }),
        };
        let drift = (owner_state == crate::fiber::FiberState::Active).then(|| {
            // Commit before removing the visible slot while the ServiceStore
            // lock excludes target reconstruction. This closes the same
            // publication-to-revision window as active late publication.
            CommittedServiceDrift::commit(root, &[(name.to_owned(), key)])
        });
        Ok((entry.remove(), drift))
    }

    fn withdraw_exact_name(
        &self,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
    ) {
        let removed = {
            let mut state = self.state.lock();
            match state.slots.entry((key, name.clone())) {
                std::collections::hash_map::Entry::Occupied(entry)
                    if entry.get().occurrence == *occurrence =>
                {
                    Some(entry.remove())
                }
                _ => None,
            }
        };
        // The slot contains an Arc<S>; destroy it only after bookkeeping
        // synchronization is released.
        drop(removed);
    }

    /// Exact occupied slots owned by `fiber`. Called immediately after a
    /// lifecycle state transition; because visibility is exactly Active,
    /// entering or leaving Active makes precisely these slots change visibility.
    pub(crate) fn slots_owned_by(&self, fiber: &Arc<Fiber>) -> Vec<(String, RealmKey)> {
        let owner = Arc::downgrade(fiber);
        self.state
            .lock()
            .slots
            .iter()
            .filter(|(_, slot)| Weak::ptr_eq(&slot.fiber, &owner))
            .map(|((key, name), _)| (name.as_str().to_owned(), *key))
            .collect()
    }

    /// Publish an Active-visibility lifecycle boundary together with the
    /// complete dependent recheck obligation in one ServiceStore critical
    /// section (ADR 0031). Target reconstruction takes this same lock, so it
    /// cannot observe the new provider state before pre-existing dependents
    /// carry the matching durable revision.
    pub(crate) fn commit_fiber_transition(
        &self,
        root: &Root,
        fiber: &Arc<Fiber>,
        old: crate::fiber::FiberState,
        next: crate::fiber::FiberState,
    ) -> (
        Vec<ServiceVisibilityOccurrence>,
        Option<CommittedServiceDrift>,
    ) {
        debug_assert_ne!(old, next);
        debug_assert_ne!(
            old == crate::fiber::FiberState::Active,
            next == crate::fiber::FiberState::Active,
            "only Active visibility boundaries use the Service semantic commit"
        );

        let state = self.state.lock();
        let owner = Arc::downgrade(fiber);
        let visibility = state
            .slots
            .iter()
            .filter(|(_, slot)| Weak::ptr_eq(&slot.fiber, &owner))
            .map(|((key, name), slot)| ServiceVisibilityOccurrence {
                service: name.as_str().to_owned(),
                realm: *key,
                occurrence: slot.occurrence.clone(),
            })
            .collect::<Vec<_>>();
        let drift = (!visibility.is_empty()).then(|| {
            let edges = visibility
                .iter()
                .map(|slot| (slot.service.clone(), slot.realm))
                .collect::<Vec<_>>();
            CommittedServiceDrift::commit(root, &edges)
        });

        // Revision first, visibility second, under the one lock target readers
        // also take. A holder that already read the old target will observe the
        // new revision and retry; a holder retrying after that observation blocks
        // here until the new provider state is visible.
        fiber.set_state(next);
        drop(state);
        (visibility, drift)
    }

    pub(crate) fn snapshot_occurrences(&self) -> Vec<ServiceOccurrenceSnapshot> {
        let state = self.state.lock();
        state
            .slots
            .iter()
            .filter_map(|((realm, service), slot)| {
                let fiber = slot.fiber.upgrade()?;
                let fiber_state = fiber.state();
                // Current publication truth follows the same generation gate as
                // mutation/registration. A restart/dispose closes that gate
                // synchronously before the later Unloading publication, so an
                // Active-looking physical row can already be stale.
                let current = fiber.assert_can_register().is_ok();
                current.then(|| ServiceOccurrenceSnapshot {
                    id: slot.occurrence.clone(),
                    service: service.as_str().to_owned(),
                    realm: *realm,
                    provider: fiber.id().clone(),
                    visible: fiber_state == crate::fiber::FiberState::Active,
                })
            })
            .collect()
    }
}

pub(crate) struct ServiceVisibilityOccurrence {
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) occurrence: ServiceOccurrenceId,
}

pub(crate) struct ServiceOccurrenceSnapshot {
    pub(crate) id: ServiceOccurrenceId,
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) provider: crate::fiber::FiberId,
    pub(crate) visible: bool,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PortableAdmissionTarget {
    provider: Weak<Fiber>,
    provider_generation: crate::fiber::GenerationId,
    domain: PortableExecutionDomain,
    endpoint: Arc<dyn PortableServiceEndpoint>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum PortableInvocationSlot {
    Pending,
    Running(tokio::task::JoinHandle<()>),
    Done,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[derive(Default)]
struct PortableInvocationCompletion {
    complete: std::sync::atomic::AtomicBool,
    changed: tokio::sync::Notify,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableInvocationCompletion {
    fn finish(&self) {
        self.complete
            .store(true, std::sync::atomic::Ordering::Release);
        self.changed.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.complete.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PortableInvocationAdmission<'a> {
    store: &'a ServiceStore,
    key: RealmKey,
    name: &'a ServiceName,
    contract: &'a PortableContract,
    occurrence: &'a ServiceOccurrenceId,
    provider_generation: &'a crate::fiber::GenerationId,
    consumer: &'a Arc<Fiber>,
    endpoint: Option<Arc<dyn PortableServiceEndpoint>>,
    claims: Option<&'a crate::capability::PreparedPortableCall>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl crate::gated::PublishStep for PortableInvocationAdmission<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        probe_portable_admission_publish();
        let state = self.store.state.lock();
        let identity = ServiceContractIdentity::Portable(self.contract.clone());
        let slot = state
            .slots
            .get(&(self.key, self.name.clone()))
            .filter(|slot| {
                (ServiceStore::visible(slot)
                    || Weak::ptr_eq(&slot.fiber, &Arc::downgrade(self.consumer)))
                    && slot.occurrence == *self.occurrence
                    && slot.contract == identity
            })
            .ok_or(crate::gated::PublishRefused)?;
        let ServicePayload::Portable(portable) = &slot.value else {
            return Err(crate::gated::PublishRefused);
        };
        if portable.provider_generation != *self.provider_generation {
            return Err(crate::gated::PublishRefused);
        }
        if let Some(claims) = self.claims {
            claims.publish_claims()?;
        }
        self.endpoint = Some(portable.endpoint.clone());
        Ok(())
    }
}

/// Generation-bound reference to one exact portable Service occurrence.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableServiceRef {
    root: Arc<Root>,
    consumer: Weak<Fiber>,
    generation: crate::fiber::GenerationId,
    key: RealmKey,
    name: ServiceName,
    contract: PortableContract,
    occurrence: ServiceOccurrenceId,
    consumer_domain: PortableExecutionDomain,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl std::fmt::Debug for PortableServiceRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortableServiceRef")
            .field("service", &self.name)
            .field("contract", &self.contract)
            .finish_non_exhaustive()
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableServiceRef {
    /// Read-only identity of the publication selected by this reference.
    #[doc(hidden)]
    pub fn publication_id(&self) -> crate::observation::ServicePublicationId {
        crate::observation::ServicePublicationId(self.occurrence.clone())
    }

    /// The exact contract selected by this reference.
    #[doc(hidden)]
    pub fn contract(&self) -> &PortableContract {
        &self.contract
    }

    /// Validate the request, invoke the exact current provider callback, and validate the response.
    pub async fn invoke(&self, request: ValuePacket) -> Result<ValuePacket, PortableServiceError> {
        self.invoke_call(crate::capability::PortableCallEnvelope::new(request))
            .await
            .map_err(|failure| failure.error)
    }

    /// Admit one move-only capability-bearing call and invoke the exact
    /// retained provider occurrence.
    #[allow(
        clippy::result_large_err,
        reason = "Pre-admission refusal returns the original envelope with its move-only claims."
    )]
    pub async fn invoke_call(
        &self,
        envelope: crate::capability::PortableCallEnvelope,
    ) -> Result<ValuePacket, PortableCallFailure> {
        if let Err(error) = envelope.value().validate() {
            return Err(PortableCallFailure {
                error: error.into(),
                recover: Some(envelope),
            });
        }
        let (_, target) = match self.root.services.visible_portable(
            self.key,
            &self.name,
            &self.contract,
            Some(&self.occurrence),
            &self.consumer,
            &self.generation,
        ) {
            Ok(target) => target,
            Err(error) => {
                return Err(PortableCallFailure {
                    error,
                    recover: Some(envelope),
                });
            }
        };
        let Some(provider) = target.provider.upgrade() else {
            return Err(PortableCallFailure {
                error: PortableServiceError::StaleOccurrence {
                    service: self.name.clone(),
                },
                recover: Some(envelope),
            });
        };
        let Some(consumer) = self.consumer.upgrade() else {
            return Err(PortableCallFailure {
                error: PortableServiceError::StaleGeneration,
                recover: Some(envelope),
            });
        };
        if !target.domain.admits(&self.consumer_domain) {
            return Err(PortableCallFailure {
                error: PortableServiceError::ExecutionDomainReentryUnsupported {
                    service: self.name.clone(),
                },
                recover: Some(envelope),
            });
        }
        let reservation = if envelope.transfer_count() == 0
            && envelope.borrow_count() == 0
            && envelope.stream_sender_count() == 0
            && envelope.stream_receiver_count() == 0
        {
            None
        } else {
            match target.endpoint.reserve_call(&envelope) {
                Ok(reservation) => Some(reservation),
                Err(error) => {
                    return Err(PortableCallFailure {
                        error: error.into(),
                        recover: Some(envelope),
                    });
                }
            }
        };
        let prepared = match crate::capability::PreparedPortableCall::prepare(
            envelope,
            provider.clone(),
            target.provider_generation.clone(),
            &self.root.capabilities,
        ) {
            Ok(prepared) => prepared,
            Err(envelope) => {
                return Err(PortableCallFailure {
                    error: PortableServiceError::StaleOccurrence {
                        service: self.name.clone(),
                    },
                    recover: Some(envelope),
                });
            }
        };
        let slot = Arc::new(Mutex::new(PortableInvocationSlot::Pending));
        let parked = Arc::new(tokio::sync::Notify::new());
        let completion = Arc::new(PortableInvocationCompletion::default());
        let cleanup_slot = slot.clone();
        let cleanup_parked = parked.clone();
        let cleanup_completion = completion.clone();
        let cleanup = crate::effect::normalized_async_cleanup(move || async move {
            loop {
                let notified = cleanup_parked.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let running = {
                    let mut slot = cleanup_slot.lock();
                    match std::mem::replace(&mut *slot, PortableInvocationSlot::Done) {
                        PortableInvocationSlot::Running(task) => Some(task),
                        PortableInvocationSlot::Pending => {
                            *slot = PortableInvocationSlot::Pending;
                            None
                        }
                        PortableInvocationSlot::Done => return,
                    }
                };
                if let Some(task) = running {
                    probe_portable_cleanup().await;
                    task.abort();
                    crate::contained::contain_join("portable Service callback", None, task).await;
                    cleanup_completion.finish();
                    return;
                }
                notified.await;
            }
        });
        let mut admission = PortableInvocationAdmission {
            store: &self.root.services,
            key: self.key,
            name: &self.name,
            contract: &self.contract,
            occurrence: &self.occurrence,
            provider_generation: &target.provider_generation,
            consumer: &consumer,
            endpoint: None,
            claims: Some(&prepared),
        };
        probe_portable_admission();
        let admitted = {
            let sources = prepared.transfer_sources();
            let observers = prepared.observers();
            crate::gated::push_gated_portable_call(
                crate::gated::ExactGeneration {
                    fiber: &consumer,
                    generation: &self.generation,
                },
                crate::gated::ExactGeneration {
                    fiber: &provider,
                    generation: &target.provider_generation,
                },
                &sources,
                &observers,
                cleanup,
                &mut admission,
            )
        };
        let (token, moved_tokens) = match admitted {
            Ok(admitted) => admitted,
            Err(_) => {
                drop(admission);
                return Err(PortableCallFailure {
                    error: PortableServiceError::StaleOccurrence {
                        service: self.name.clone(),
                    },
                    recover: Some(prepared.recover()),
                });
            }
        };
        let endpoint = admission
            .endpoint
            .take()
            .expect("successful portable callback admission captures its endpoint");
        drop(admission);
        let call = prepared.finish(moved_tokens);
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let task = crate::effect::spawn_completion(async move {
            let result = match crate::contained::catch_contained(async move {
                if let Some(reservation) = reservation {
                    reservation.invoke(call).await
                } else {
                    let (value, owned, borrowed) = match call.into_parts() {
                        Ok(parts) => parts,
                        Err(_) => {
                            return Err(PortableServiceFailure {
                                code: "portable-claims-unsupported".into(),
                                message: "value-only endpoint cannot admit stream halves".into(),
                                receipt: None,
                            });
                        }
                    };
                    debug_assert!(owned.is_empty() && borrowed.is_empty());
                    endpoint.invoke(value).await
                }
            })
            .await
            {
                Ok(Ok(response)) => response
                    .validate()
                    .map(|()| response)
                    .map_err(PortableServiceError::from),
                Ok(Err(error)) => Err(PortableServiceError::from(error)),
                Err(diagnostic) => Err(PortableServiceError::ProviderPanicked { diagnostic }),
            };
            let _ = result_tx.send(result);
            probe_portable_completion().await;
        });
        *slot.lock() = PortableInvocationSlot::Running(task);
        parked.notify_waiters();

        let result = result_rx
            .await
            .map_err(|_| PortableServiceError::StaleOccurrence {
                service: self.name.clone(),
            });
        probe_portable_result().await;
        let replacement_completion = completion.clone();
        let replacement = crate::effect::normalized_async_cleanup(move || async move {
            replacement_completion.wait().await;
        });
        match provider.replace_disposable(token, replacement) {
            Ok(cleanup) => {
                let owner = provider.clone();
                let completed = completion.clone();
                let (done, wait) = tokio::sync::oneshot::channel();
                crate::effect::detach_cleanup(async move {
                    let failure = crate::effect::execute_cleanup(cleanup).await.finish().await;
                    debug_assert!(failure.is_none(), "portable callback cleanup is infallible");
                    completed.finish();
                    if let Some(replacement) = owner.remove_disposable(token) {
                        let failure = crate::effect::execute_cleanup(replacement)
                            .await
                            .finish()
                            .await;
                        debug_assert!(
                            failure.is_none(),
                            "portable callback completion barrier is infallible"
                        );
                    }
                    let _ = done.send(());
                });
                let _ = wait.await;
            }
            Err(_unpublished_replacement) => completion.wait().await,
        }
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) | Err(error) => Err(PortableCallFailure {
                error,
                recover: None,
            }),
        }
    }
}

/// Generation-owned authority for one portable Service publication.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
#[must_use = "dropping a publication leaves generation-owned cleanup armed"]
pub struct PortableServicePublication {
    _cleanup: crate::effect::DisposableToken,
}

/// A generation-bound reference to one exact executor-local Service
/// occurrence.
#[cfg(feature = "internal-api")]
pub struct ExecutorLocalServiceRef {
    root: Arc<Root>,
    consumer: Weak<Fiber>,
    consumer_generation: crate::fiber::GenerationId,
    key: RealmKey,
    name: ServiceName,
    contract: ExecutorLocalContract,
    occurrence: ServiceOccurrenceId,
}

#[cfg(feature = "internal-api")]
impl std::fmt::Debug for ExecutorLocalServiceRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecutorLocalServiceRef")
            .field("service", &self.name)
            .field("contract", &self.contract)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "internal-api")]
impl ExecutorLocalServiceRef {
    /// Resolve the opaque value only while both the consumer generation and
    /// exact provider occurrence remain current.
    pub fn value(&self) -> std::result::Result<ExecutorLocalValue, ExecutorLocalLookupError> {
        let (_, value) = self.root.services.visible_executor_local(
            self.key,
            &self.name,
            &self.contract,
            Some(&self.occurrence),
            &self.consumer,
            &self.consumer_generation,
        )?;
        value
            .validate()
            .map_err(|_| ExecutorLocalLookupError::StaleOccurrence {
                service: self.name.clone(),
            })?;
        Ok(value)
    }
}

/// Move-only authority for one executor-local Service publication occurrence.
#[cfg(feature = "internal-api")]
#[must_use = "dropping a publication leaves generation-owned cleanup armed"]
pub struct ExecutorLocalServicePublication {
    root: Arc<Root>,
    owner: Weak<Fiber>,
    owner_generation: crate::fiber::GenerationId,
    key: RealmKey,
    name: ServiceName,
    occurrence: ServiceOccurrenceId,
    cleanup: crate::effect::DisposableToken,
}

#[cfg(feature = "internal-api")]
impl ExecutorLocalServicePublication {
    /// Consume this authority and withdraw only its exact occurrence.
    pub fn remove(self) -> std::result::Result<(), ExecutorLocalControlError> {
        let (removed, drift) = self.root.services.remove_executor_local(
            &self.root,
            self.key,
            &self.name,
            &self.occurrence,
            &self.owner,
            &self.owner_generation,
        )?;
        let was_visible = drift.is_some();
        let claimed_cleanup = self
            .owner
            .upgrade()
            .and_then(|fiber| fiber.remove_disposable(self.cleanup));
        if let Some(drift) = drift {
            drift.kick(&self.root);
        }
        if was_visible {
            self.root.observations.publish(
                crate::observation::RuntimeObservation::ServiceVisibility {
                    service: self.name.as_str().to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), self.key),
                    previous: Some(crate::observation::ServicePublicationId(
                        self.occurrence.clone(),
                    )),
                    current: None,
                },
            );
        }
        drop(claimed_cleanup);
        drop(removed);
        Ok(())
    }
}

#[cfg(feature = "internal-api")]
impl crate::context::ForeignContextCapability {
    /// Publish a language-neutral callback through the authoritative ServiceStore.
    #[cfg(feature = "experimental-foreign")]
    pub fn provide_portable(
        &self,
        name: ServiceName,
        contract: PortableContract,
        endpoint: Arc<dyn PortableServiceEndpoint>,
    ) -> Result<PortableServicePublication, PortableServiceError> {
        let domain = self.portable_execution_domain()?;
        let (root, owner, generation, key) = self
            .service_parts(name.as_str())
            .map_err(|_| PortableServiceError::StaleGeneration)?;
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = root.clone();
        let cleanup_name = name.clone();
        let cleanup_occurrence = occurrence.clone();
        let mut step = ServiceSlotPublish {
            root: &root,
            owner: &owner,
            store: &root.services,
            key,
            name: name.clone(),
            slot: Some(ServiceSlot {
                occurrence: occurrence.clone(),
                value: ServicePayload::Portable(PortableEndpointOccurrence {
                    endpoint,
                    domain,
                    provider_generation: generation.clone(),
                }),
                contract: ServiceContractIdentity::Portable(contract),
                fiber: Arc::downgrade(&owner),
            }),
            evicted: None,
            drift: None,
            refusal: None,
        };
        let committed = crate::gated::push_gated_generation(
            &owner,
            &generation,
            crate::effect::normalized_async_cleanup(move || async move {
                cleanup_root
                    .services
                    .withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            }),
            &mut step,
        );
        let cleanup = committed.map_err(|_| match step.refusal {
            Some(ServiceInstallRefusal::Duplicate) => PortableServiceError::DuplicatePublication {
                service: name.clone(),
            },
            Some(ServiceInstallRefusal::ContractMismatch) => {
                PortableServiceError::ContractMismatch {
                    service: name.clone(),
                }
            }
            None => PortableServiceError::StaleGeneration,
        })?;
        let drift = step.drift.take();
        let became_visible = drift.is_some();
        drop(step);
        if let Some(drift) = drift {
            drift.kick(&root);
        }
        if became_visible {
            root.observations
                .publish(crate::observation::RuntimeObservation::ServiceVisibility {
                    service: name.as_str().to_owned(),
                    realm: ServiceRealm::new(root.realm_membership.clone(), key),
                    previous: None,
                    current: Some(crate::observation::ServicePublicationId(occurrence)),
                });
        }
        Ok(PortableServicePublication { _cleanup: cleanup })
    }

    /// Resolve one exact portable Service occurrence.
    #[cfg(feature = "experimental-foreign")]
    pub fn try_portable(
        &self,
        name: &ServiceName,
        contract: &PortableContract,
    ) -> Result<PortableServiceRef, PortableServiceError> {
        let consumer_domain = self.portable_execution_domain()?;
        let (root, consumer, generation, key) = self
            .service_parts(name.as_str())
            .map_err(|_| PortableServiceError::StaleGeneration)?;
        let (occurrence, _) = root.services.visible_portable(
            key,
            name,
            contract,
            None,
            &Arc::downgrade(&consumer),
            &generation,
        )?;
        Ok(PortableServiceRef {
            root,
            consumer: Arc::downgrade(&consumer),
            generation,
            key,
            name: name.clone(),
            contract: contract.clone(),
            occurrence,
            consumer_domain,
        })
    }

    /// Bind one fresh executor-local identity to this exact generation and
    /// contract.
    pub fn bind_executor_local_value(
        &self,
        contract: ExecutorLocalContract,
    ) -> std::result::Result<ExecutorLocalValue, crate::context::StaleForeignGeneration> {
        let (owner, generation) = self.generation_parts()?;
        Ok(ExecutorLocalValue::bound(
            Arc::new(()),
            contract,
            Arc::downgrade(&owner),
            generation,
        ))
    }

    /// Explicitly wrap the same compatibility-domain identity for this exact
    /// generation. The old wrapper remains bound to its issuing generation;
    /// this operation never revives or mutates it.
    pub fn rebind_executor_local_value(
        &self,
        previous: &ExecutorLocalValue,
    ) -> std::result::Result<ExecutorLocalValue, crate::context::StaleForeignGeneration> {
        let (owner, generation) = self.generation_parts()?;
        Ok(ExecutorLocalValue::bound(
            previous.identity.clone(),
            previous.contract.clone(),
            Arc::downgrade(&owner),
            generation,
        ))
    }

    /// Publish one opaque executor-local value through the unique core
    /// ServiceStore and this capability's exact Context realm/generation.
    pub fn provide_executor_local(
        &self,
        name: ServiceName,
        contract: ExecutorLocalContract,
        value: ExecutorLocalValue,
    ) -> std::result::Result<ExecutorLocalServicePublication, ExecutorLocalPublishError> {
        let (root, owner, generation, key) = self
            .service_parts(name.as_str())
            .map_err(|_| ExecutorLocalPublishError::StaleGeneration)?;
        if value.contract != contract {
            return Err(ExecutorLocalPublishError::ContractMismatch { service: name });
        }
        if value.validate().is_err() {
            return Err(ExecutorLocalPublishError::StaleValue { service: name });
        }
        if !Weak::ptr_eq(&value.owner, &Arc::downgrade(&owner))
            || value.owner_generation != generation
        {
            return Err(ExecutorLocalPublishError::ValueGenerationMismatch { service: name });
        }
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = root.clone();
        let cleanup_owner = Arc::downgrade(&owner);
        let cleanup_name = name.clone();
        let cleanup_occurrence = occurrence.clone();
        let mut step = ServiceSlotPublish {
            root: &root,
            owner: &owner,
            store: &root.services,
            key,
            name: name.clone(),
            slot: Some(ServiceSlot {
                occurrence: occurrence.clone(),
                value: ServicePayload::ExecutorLocal(value),
                contract: ServiceContractIdentity::ExecutorLocal(contract),
                fiber: Arc::downgrade(&owner),
            }),
            evicted: None,
            drift: None,
            refusal: None,
        };
        let committed = crate::gated::push_gated_generation(
            &owner,
            &generation,
            crate::effect::normalized_async_cleanup(move || async move {
                // Active -> Unloading commits and kicks dependency drift before
                // generation drain. Retain this exact edge in the publication
                // cleanup so even a late publication registered after foreign
                // activation settles its consumers before physical withdrawal
                // and later provider-side cleanup.
                if let Some(owner) = cleanup_owner.upgrade() {
                    let edge = [(cleanup_name.as_str().to_owned(), key)];
                    for dependent in cleanup_root.dependents_for_edges(&edge) {
                        if Arc::ptr_eq(&owner, &dependent) {
                            continue;
                        }
                        let _ = crate::fiber::FiberHandle::new(dependent).ready().await;
                    }
                }
                cleanup_root
                    .services
                    .withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            }),
            &mut step,
        );
        let cleanup = match committed {
            Ok(cleanup) => cleanup,
            Err(_) => {
                return Err(match step.refusal.take() {
                    Some(ServiceInstallRefusal::Duplicate) => {
                        ExecutorLocalPublishError::DuplicatePublication {
                            service: name.clone(),
                        }
                    }
                    Some(ServiceInstallRefusal::ContractMismatch) => {
                        ExecutorLocalPublishError::ContractMismatch {
                            service: name.clone(),
                        }
                    }
                    None => ExecutorLocalPublishError::StaleGeneration,
                });
            }
        };
        let drift = step.drift.take();
        let became_visible = drift.is_some();
        drop(step);
        if let Some(drift) = drift {
            drift.kick(&root);
        }
        if became_visible {
            root.observations
                .publish(crate::observation::RuntimeObservation::ServiceVisibility {
                    service: name.as_str().to_owned(),
                    realm: ServiceRealm::new(root.realm_membership.clone(), key),
                    previous: None,
                    current: Some(crate::observation::ServicePublicationId(occurrence.clone())),
                });
        }
        Ok(ExecutorLocalServicePublication {
            root,
            owner: Arc::downgrade(&owner),
            owner_generation: generation,
            key,
            name,
            occurrence,
            cleanup,
        })
    }

    /// Replace the value of this generation's current executor-local Service
    /// occurrence without changing its core-owned occurrence identity.
    pub fn set_executor_local(
        &self,
        name: ServiceName,
        contract: ExecutorLocalContract,
        value: ExecutorLocalValue,
    ) -> std::result::Result<ExecutorLocalValue, ExecutorLocalSetError> {
        let (root, owner, generation, key) = self
            .service_parts(name.as_str())
            .map_err(|_| ExecutorLocalSetError::StaleGeneration)?;
        if value.contract != contract {
            return Err(ExecutorLocalSetError::ContractMismatch { service: name });
        }
        if value.validate().is_err() {
            return Err(ExecutorLocalSetError::StaleValue { service: name });
        }
        if !Weak::ptr_eq(&value.owner, &Arc::downgrade(&owner))
            || value.owner_generation != generation
        {
            return Err(ExecutorLocalSetError::ValueGenerationMismatch { service: name });
        }
        root.services
            .set_executor_local(key, &name, &contract, &owner, &generation, value)
    }

    /// Read a publication from the root realm of an admitted foreign Context.
    #[doc(hidden)]
    pub fn try_root_executor_local(
        &self,
        name: &ServiceName,
        contract: &ExecutorLocalContract,
    ) -> std::result::Result<ExecutorLocalValue, ExecutorLocalLookupError> {
        let (context, _) = self
            .semantic_context()
            .map_err(|_| ExecutorLocalLookupError::StaleGeneration)?;
        Self::capture(&context.root())
            .map_err(|_| ExecutorLocalLookupError::StaleGeneration)?
            .try_executor_local(name, contract)?
            .value()
    }

    /// Resolve one exact executor-local Service occurrence in this Context's
    /// selected realm and contract.
    pub fn try_executor_local(
        &self,
        name: &ServiceName,
        contract: &ExecutorLocalContract,
    ) -> std::result::Result<ExecutorLocalServiceRef, ExecutorLocalLookupError> {
        let (root, consumer, generation, key) = self
            .service_parts(name.as_str())
            .map_err(|_| ExecutorLocalLookupError::StaleGeneration)?;
        let (occurrence, value) = root.services.visible_executor_local(
            key,
            name,
            contract,
            None,
            &Arc::downgrade(&consumer),
            &generation,
        )?;
        value
            .validate()
            .map_err(|_| ExecutorLocalLookupError::StaleOccurrence {
                service: name.clone(),
            })?;
        Ok(ExecutorLocalServiceRef {
            root,
            consumer: Arc::downgrade(&consumer),
            consumer_generation: generation,
            key,
            name: name.clone(),
            contract: contract.clone(),
            occurrence,
        })
    }
}

/// Move-only opaque capability naming one exact Service publication occurrence.
///
/// The capability is the sole mutation authority for the occurrence that created
/// it. Dropping it is inert: the owning generation retains its cleanup claim.
#[must_use = "dropping a ServicePublication leaves generation-owned publication cleanup armed"]
pub struct ServicePublication<S: Service> {
    root: Arc<Root>,
    key: RealmKey,
    occurrence: ServiceOccurrenceId,
    owner: Weak<Fiber>,
    cleanup: crate::effect::DisposableToken,
    _service: std::marker::PhantomData<fn() -> S>,
}

impl<S: Service> ServicePublication<S> {
    /// Replace only this exact publication occurrence's payload.
    ///
    /// Publication identity is preserved, so a successful set does not create
    /// dependency-target drift. Exact staleness is checked before generation
    /// closure. Rejected incoming values and replaced outgoing values are
    /// destroyed only after Service synchronization is released.
    pub fn set(&self, value: Arc<S>) -> std::result::Result<(), ServiceControlError> {
        let erased: Arc<dyn Any + Send + Sync> = value;
        match self
            .root
            .services
            .set_exact(self.key, S::NAME, &self.occurrence, &self.owner, erased)
        {
            Ok(outgoing) => {
                drop(outgoing);
                Ok(())
            }
            Err((error, rejected)) => {
                drop(rejected);
                Err(error)
            }
        }
    }

    /// Consume this capability and remove only its exact publication occurrence.
    ///
    /// A successful visible withdrawal creates dependency drift once. The
    /// generation-owned cleanup claim is disarmed when still available; if the
    /// generation drain already claimed it, its exact cleanup becomes a stale
    /// no-op. Stale identity is reported before a closed-generation error.
    pub fn remove(self) -> std::result::Result<(), ServiceControlError> {
        let (removed, drift) = self.root.services.remove_exact(
            &self.root,
            self.key,
            S::NAME,
            &self.occurrence,
            &self.owner,
        )?;
        let was_visible = drift.is_some();

        let claimed_cleanup = self
            .owner
            .upgrade()
            .and_then(|fiber| fiber.remove_disposable(self.cleanup));

        if let Some(drift) = drift {
            // Executor-dependent driving stays outside the ServiceStore lock;
            // the durable obligation was already committed with the removal.
            drift.kick(&self.root);
        }
        if was_visible {
            self.root.observations.publish(
                crate::observation::RuntimeObservation::ServiceVisibility {
                    service: S::NAME.to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), self.key),
                    previous: Some(crate::observation::ServicePublicationId(
                        self.occurrence.clone(),
                    )),
                    current: None,
                },
            );
        }

        // Both values can own user-authored Service payloads or captures. Every
        // framework lock is already released before either destruction occurs.
        drop(claimed_cleanup);
        drop(removed);
        Ok(())
    }
}

impl Context {
    /// Publish one generation-owned occurrence into the exact Service slot
    /// selected by this Context's isolate axis.
    pub fn provide<S: Service>(
        &self,
        value: Arc<S>,
    ) -> std::result::Result<ServicePublication<S>, ServicePublishError> {
        self.provide_for_generation(value, crate::gated::RegistrationGeneration::Current)
    }

    fn provide_for_generation<S: Service>(
        &self,
        value: Arc<S>,
        generation: crate::gated::RegistrationGeneration,
    ) -> std::result::Result<ServicePublication<S>, ServicePublishError> {
        let fiber = self.fiber().clone();
        let key = self.isolate_key(S::NAME);
        let name = ServiceName::from(S::NAME);
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = self.root.clone();
        let cleanup_occurrence = occurrence.clone();
        let cleanup_name = name.clone();
        let mut step = ServiceSlotPublish {
            root: &self.root,
            owner: &fiber,
            store: &self.root.services,
            key,
            name,
            slot: Some(ServiceSlot {
                occurrence: occurrence.clone(),
                value: ServicePayload::Native(value),
                contract: ServiceContractIdentity::Native(std::any::TypeId::of::<S>()),
                fiber: Arc::downgrade(&fiber),
            }),
            evicted: None,
            drift: None,
            refusal: None,
        };
        let cleanup_obligation = crate::effect::sync_cleanup(move || {
            // Gate close already made an Active occurrence invisible and
            // emitted its drift. Physical stale cleanup is identity-checked
            // and semantically inert.
            cleanup_root
                .services
                .withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
        });
        let committed =
            crate::gated::push_gated_for(&fiber, generation, cleanup_obligation, &mut step);
        let cleanup = match committed {
            Ok(cleanup) => cleanup,
            Err(_) => {
                return Err(match step.refusal.take() {
                    Some(ServiceInstallRefusal::Duplicate) => {
                        ServicePublishError::DuplicatePublication { service: S::NAME }
                    }
                    Some(ServiceInstallRefusal::ContractMismatch) => {
                        ServicePublishError::ContractMismatch { service: S::NAME }
                    }
                    None => ServicePublishError::InactiveContext,
                });
            }
        };
        #[cfg(test)]
        if step.drift.is_some() {
            // Deterministic seam for the ADR 0031 regression: the ServiceStore
            // mutation and durable revisions have committed, but executor-
            // dependent kicks have not run yet.
            probe_visible_publish(S::NAME);
        }
        let drift = step.drift.take();
        let became_visible = drift.is_some();
        drop(step);

        // Loading installation is occupied but invisible. Active late/root
        // publication committed its dependent revisions inside ServiceStore;
        // only executor-dependent driving and observation remain here.
        if let Some(drift) = drift {
            drift.kick(&self.root);
        }
        if became_visible {
            self.root.observations.publish(
                crate::observation::RuntimeObservation::ServiceVisibility {
                    service: S::NAME.to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), key),
                    previous: None,
                    current: Some(crate::observation::ServicePublicationId(occurrence.clone())),
                },
            );
        }

        Ok(ServicePublication {
            root: self.root.clone(),
            key,
            occurrence,
            owner: Arc::downgrade(&fiber),
            cleanup,
            _service: std::marker::PhantomData,
        })
    }

    /// Resolve only the exact Service slot selected by this Context's isolate
    /// axis. InjectSpec membership is irrelevant and no fallback/provider
    /// predicate is consulted.
    pub fn try_service<S: Service>(&self) -> std::result::Result<Arc<S>, ServiceLookupError> {
        let key = self.isolate_key(S::NAME);
        self.root.services.visible_value::<S>(key)
    }
}

#[cfg(feature = "internal-api")]
impl crate::context::ForeignContextCapability {
    /// Publish through this capability's exact generation and isolate axis.
    #[doc(hidden)]
    pub fn provide_typed<S: Service>(
        &self,
        value: Arc<S>,
    ) -> std::result::Result<
        std::result::Result<ServicePublication<S>, ServicePublishError>,
        crate::context::StaleForeignGeneration,
    > {
        let (context, generation) = self.semantic_context()?;
        Ok(context.provide_for_generation(
            value,
            crate::gated::RegistrationGeneration::Exact(generation),
        ))
    }

    /// Resolve through this capability's exact isolate axis after checking its
    /// issuing generation is still live.
    #[doc(hidden)]
    pub fn try_typed_service<S: Service>(
        &self,
    ) -> std::result::Result<
        std::result::Result<Arc<S>, ServiceLookupError>,
        crate::context::StaleForeignGeneration,
    > {
        let (context, _) = self.semantic_context()?;
        Ok(context.try_service::<S>())
    }
}

#[cfg(test)]
mod semantic_commit_tests {
    use super::{DRIFT_KICK_PROBE, DriftKickProbe, VISIBLE_PUBLISH_PROBE, VisiblePublishProbe};
    use crate::logger::{BufferExporter, Level};
    use crate::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin, Service};
    use std::convert::Infallible;
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Panic only when the retained snapshot releases the dependent's final Arc.
    struct PanicOnFinalInputDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for PanicOnFinalInputDrop {
        fn drop(&mut self) {
            if self.0.load(Ordering::SeqCst) {
                panic!("dependent input last Arc dropped during provider restart");
            }
        }
    }

    struct DropDependent;
    impl Plugin for DropDependent {
        type Config = ();
        type Input = PanicOnFinalInputDrop;
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn inject(&self) -> InjectSpec {
            InjectSpec::none().require(AtomicVisibility::NAME)
        }
        fn prepare(&self, _: ()) -> Result<Self::Input, Infallible> {
            unreachable!()
        }
        async fn apply(&self, _: Context, _: &Self::Input) -> Result<(), Infallible> {
            Ok(())
        }
    }

    struct PublicProvider;
    impl Plugin for PublicProvider {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, _: ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
            let _publication = ctx.provide(Arc::new(AtomicVisibility)).unwrap();
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disposed_dependent_last_arc_does_not_orphan_provider_restart() {
        let root = Context::new();
        let buffer = Arc::new(BufferExporter::new(8, Level::Debug).unwrap());
        let _exporter = root.add_exporter(buffer.clone()).unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(PublicProvider, ()))
            .await
            .unwrap();
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                DropDependent,
                PanicOnFinalInputDrop(armed.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Active);
        let survivor = root
            .spawn(PreparedPlugin::from_input(
                WantsAtomicVisibility(Arc::new(AtomicUsize::new(0))),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(survivor.state(), FiberState::Active);
        let weak = Arc::downgrade(&dependent.fiber);
        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        // Pause the public restart after its Service transition has retained
        // the dependent, before the snapshot Arc is released.
        *DRIFT_KICK_PROBE.lock() = Some(Arc::new(DriftKickProbe {
            root: Arc::downgrade(&root.root),
            armed: std::sync::atomic::AtomicBool::new(true),
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                *DRIFT_KICK_PROBE.lock() = None;
            }
        }
        let _reset = Reset;
        let restarting = provider.clone();
        let task = tokio::spawn(async move { restarting.restart().await });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();
        dependent.dispose().await.unwrap();
        drop(dependent);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while weak.strong_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("semantic snapshot is the dependent's last Arc");
        armed.store(true, Ordering::SeqCst);
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("provider restart owner must finish")
            .expect("dependent Input Drop must be contained");
        outcome.unwrap();
        assert_eq!(provider.ready().await.unwrap(), FiberState::Active);
        assert_eq!(survivor.ready().await.unwrap(), FiberState::Active);
        let reports = buffer
            .snapshot()
            .into_iter()
            .filter(|record| {
                record
                    .text()
                    .contains("Service dependent destruction panicked")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reports.len(),
            1,
            "one routed diagnostic per destructor panic"
        );
        assert_eq!(reports[0].level(), Level::Warn);
        assert!(
            reports[0]
                .text()
                .contains("dependent input last Arc dropped during provider restart")
        );
        assert!(weak.upgrade().is_none());
        survivor.dispose().await.unwrap();
        provider.dispose().await.unwrap();
    }

    struct AtomicVisibility;

    impl Service for AtomicVisibility {
        const NAME: &'static str = "issue101/atomic-visibility";
    }

    struct WantsAtomicVisibility(Arc<AtomicUsize>);

    impl Plugin for WantsAtomicVisibility {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn inject(&self) -> InjectSpec {
            InjectSpec::none().require(AtomicVisibility::NAME)
        }

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn apply(
            &self,
            ctx: Context,
            _prepared: &(),
        ) -> impl Future<Output = Result<(), Infallible>> + Send {
            let applies = self.0.clone();
            async move {
                ctx.try_service::<AtomicVisibility>()
                    .expect("committed visible Service is available to the dependent");
                applies.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
    }

    struct ProbeReset;

    impl Drop for ProbeReset {
        fn drop(&mut self) {
            *VISIBLE_PUBLISH_PROBE.lock() = None;
        }
    }

    #[tokio::test]
    async fn visible_publish_commits_recheck_before_kick_window() {
        let root = Context::new();
        let applies = Arc::new(AtomicUsize::new(0));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                WantsAtomicVisibility(applies.clone()),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);

        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *VISIBLE_PUBLISH_PROBE.lock() = Some(Arc::new(VisiblePublishProbe {
            service: AtomicVisibility::NAME,
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        let _reset = ProbeReset;

        let provider = std::thread::spawn({
            let root = root.clone();
            move || {
                let _publication = root.provide(Arc::new(AtomicVisibility)).unwrap();
            }
        });
        reached.wait();

        // The Service occurrence is already published, but its ordinary kick is
        // deliberately paused. ADR 0031 requires the durable recheck to have
        // committed in the same semantic transaction, so ready() must discover
        // the obligation, drive it itself, and converge to the visible target.
        // The historical ordering (publish -> later commit_recheck) returned
        // Pending here even though ServiceStore already exposed the occurrence.
        let ready = crate::deadline::bounded(2000, dependent.ready()).await;

        resume.wait();
        provider.join().unwrap();

        assert_eq!(
            ready
                .expect("ready drives the already-committed recheck")
                .unwrap(),
            FiberState::Active
        );
        assert_eq!(applies.load(Ordering::SeqCst), 1);
        root.try_service::<AtomicVisibility>()
            .expect("dropping the publication capability is inert");
    }
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
mod portable_admission_tests {
    use super::{
        PORTABLE_ADMISSION_PROBE, PORTABLE_ADMISSION_PUBLISH_PROBE, PORTABLE_CLEANUP_PROBE,
        PORTABLE_COMPLETION_PROBE, PORTABLE_RESULT_PROBE, PortableAdmissionProbe,
        PortableAdmissionPublishProbe, PortableCleanupProbe, PortableCompletionProbe,
        PortableContract, PortableExecutionDomain, PortableResultProbe, PortableServiceError,
        PortableValueNode, Service, ServiceName, ValuePacket, portable_endpoint,
    };
    use crate::context::ForeignContextCapability;
    use crate::{Context, Plugin, PreparedChange, PreparedPlugin};
    use parking_lot::Mutex;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[allow(clippy::disallowed_types)]
    static PORTABLE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Default)]
    struct Captures {
        foreign: Mutex<Vec<ForeignContextCapability>>,
        native: Mutex<Vec<Context>>,
    }

    struct Capture(Arc<Captures>);

    impl Plugin for Capture {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, context: Context, (): &()) -> Result<(), Infallible> {
            let foreign = ForeignContextCapability::capture(&context)
                .expect("apply generation is open while its Context is captured");
            assert!(foreign.bind_portable_execution_domain(PortableExecutionDomain::reentrant()));
            self.0.foreign.lock().push(foreign);
            self.0.native.lock().push(context);
            Ok(())
        }
    }

    struct CaptureTwice(Arc<Mutex<Vec<ForeignContextCapability>>>);

    impl Plugin for CaptureTwice {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, context: Context, (): &()) -> Result<(), Infallible> {
            let first = ForeignContextCapability::capture(&context).unwrap();
            let second = ForeignContextCapability::capture(&context).unwrap();
            self.0.lock().extend([first, second]);
            Ok(())
        }
    }

    struct NativeControl;

    impl Service for NativeControl {
        const NAME: &'static str = "cordis.test.native-lock-order";
    }

    struct ProbeReset;

    impl Drop for ProbeReset {
        fn drop(&mut self) {
            *PORTABLE_ADMISSION_PROBE.lock() = None;
            *PORTABLE_ADMISSION_PUBLISH_PROBE.lock() = None;
            *PORTABLE_COMPLETION_PROBE.lock() = None;
            *PORTABLE_RESULT_PROBE.lock() = None;
            *PORTABLE_CLEANUP_PROBE.lock() = None;
            *crate::fiber::ERA_JOURNAL_PROBE.lock() = None;
        }
    }

    fn portable_test_contract(name: &str) -> PortableContract {
        PortableContract::new("cordis.test", "domain", name, "1.0.0", [41; 32]).unwrap()
    }

    #[tokio::test]
    async fn execution_domain_binding_is_shared_by_every_capture_of_one_generation() {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let _fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureTwice(captures.clone()),
                (),
            ))
            .await
            .unwrap();
        let contexts = captures.lock().clone();
        let domain = PortableExecutionDomain::serialized();

        assert!(contexts[0].bind_portable_execution_domain(domain.clone()));
        assert!(!contexts[1].bind_portable_execution_domain(PortableExecutionDomain::serialized()));
        assert!(contexts[1].bind_portable_execution_domain(domain));

        let name = ServiceName::new("cordis.test.shared-domain");
        let contract = portable_test_contract("shared");
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        let reference = contexts[1].try_portable(&name, &contract).unwrap();
        assert!(matches!(
            reference
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit]
                })
                .await,
            Err(PortableServiceError::ExecutionDomainReentryUnsupported { .. })
        ));
    }

    #[tokio::test]
    async fn binding_through_one_capture_becomes_visible_to_all_generation_captures() {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let _fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureTwice(captures.clone()),
                (),
            ))
            .await
            .unwrap();
        let contexts = captures.lock().clone();
        let name = ServiceName::new("cordis.test.cross-capture-binding");
        let contract = portable_test_contract("cross-capture");

        assert!(matches!(
            contexts[0].try_portable(&name, &contract),
            Err(PortableServiceError::ExecutionDomainUnbound)
        ));
        assert!(contexts[1].bind_portable_execution_domain(PortableExecutionDomain::reentrant()));
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        assert!(contexts[1].try_portable(&name, &contract).is_ok());
    }

    #[tokio::test]
    async fn restart_retires_the_old_domain_binding_and_opens_an_unbound_generation() {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CaptureTwice(captures.clone()),
                (),
            ))
            .await
            .unwrap();
        let old = captures.lock()[0].clone();
        assert!(old.bind_portable_execution_domain(PortableExecutionDomain::serialized()));

        fiber.restart().await.unwrap();
        let all = captures.lock().clone();
        let current = all[2].clone();
        let name = ServiceName::new("cordis.test.restarted-domain");
        let contract = portable_test_contract("restart");

        assert!(!old.bind_portable_execution_domain(PortableExecutionDomain::serialized()));
        assert!(matches!(
            old.try_portable(&name, &contract),
            Err(PortableServiceError::StaleGeneration)
        ));
        assert!(matches!(
            current.try_portable(&name, &contract),
            Err(PortableServiceError::ExecutionDomainUnbound)
        ));
        assert!(current.bind_portable_execution_domain(PortableExecutionDomain::reentrant()));
        let _publication = current
            .provide_portable(
                name,
                contract,
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn era_replacement_and_portable_admission_share_gate_then_journal_order() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let contexts = captures.foreign.lock().clone();
        let name = ServiceName::new("cordis.test.portable-era-order");
        let contract =
            PortableContract::new("cordis.test", "portable", "era-order", "1.0.0", [32; 32])
                .unwrap();
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *crate::fiber::ERA_JOURNAL_PROBE.lock() = Some(Arc::new(crate::fiber::EraJournalProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        let _reset = ProbeReset;

        let replacement = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .era_swap(PreparedChange::from_input::<Capture>(()))
                    .await
            }
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();
        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        tokio::task::yield_now().await;
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();

        let successor = tokio::time::timeout(std::time::Duration::from_secs(2), replacement)
            .await
            .expect("era replacement cannot deadlock portable admission")
            .unwrap()
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
                .await
                .expect("portable admission observes the committed replacement")
                .unwrap(),
            Err(PortableServiceError::StaleOccurrence { .. })
        ));
        successor.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consumer_close_between_validation_and_provider_admission_refuses_callback() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let contexts = captures.foreign.lock().clone();
        let name = ServiceName::new("cordis.test.bilateral-admission");
        let contract = PortableContract::new(
            "cordis.test",
            "portable",
            "bilateral-admission",
            "1.0.0",
            [19; 32],
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(move |packet: ValuePacket| {
                    callback_calls.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(packet) }
                }),
            )
            .unwrap();
        let endpoint = contexts[1].try_portable(&name, &contract).unwrap();

        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *PORTABLE_ADMISSION_PROBE.lock() = Some(Arc::new(PortableAdmissionProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        let _reset = ProbeReset;

        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();
        consumer.dispose().await.unwrap();
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();

        assert!(matches!(
            invocation.await.unwrap(),
            Err(PortableServiceError::StaleOccurrence { .. })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        provider.dispose().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn portable_admission_and_native_set_share_gate_then_store_order() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let foreign = captures.foreign.lock().clone();
        let native = captures.native.lock().clone();
        let name = ServiceName::new("cordis.test.portable-lock-order");
        let contract =
            PortableContract::new("cordis.test", "portable", "lock-order", "1.0.0", [23; 32])
                .unwrap();
        let _portable = foreign[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        let native_publication = native[0].provide(Arc::new(NativeControl)).unwrap();
        let endpoint = foreign[1].try_portable(&name, &contract).unwrap();

        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *PORTABLE_ADMISSION_PUBLISH_PROBE.lock() = Some(Arc::new(PortableAdmissionPublishProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        let _reset = ProbeReset;

        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();

        // Admission owns the provider generation gate but has not yet entered
        // ServiceStore. A native set must wait at that same gate without
        // retaining ServiceStore, otherwise resuming admission deadlocks.
        let set =
            tokio::task::spawn_blocking(move || native_publication.set(Arc::new(NativeControl)));
        tokio::task::yield_now().await;
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
            .await
            .expect("portable admission is not deadlocked by native set")
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), set)
            .await
            .expect("native set completes after portable admission")
            .unwrap()
            .unwrap();
        provider.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn portable_admission_and_native_remove_share_gate_then_store_order() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let foreign = captures.foreign.lock().clone();
        let native = captures.native.lock().clone();
        let name = ServiceName::new("cordis.test.portable-lock-order-remove");
        let contract = PortableContract::new(
            "cordis.test",
            "portable",
            "lock-order-remove",
            "1.0.0",
            [24; 32],
        )
        .unwrap();
        let _portable = foreign[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        let native_publication = native[0].provide(Arc::new(NativeControl)).unwrap();
        let endpoint = foreign[1].try_portable(&name, &contract).unwrap();

        let reached = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        *PORTABLE_ADMISSION_PUBLISH_PROBE.lock() = Some(Arc::new(PortableAdmissionPublishProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        }));
        let _reset = ProbeReset;

        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .unwrap();
        let remove = tokio::task::spawn_blocking(move || native_publication.remove());
        tokio::task::yield_now().await;
        tokio::task::spawn_blocking(move || resume.wait())
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
            .await
            .expect("portable admission is not deadlocked by native removal")
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), remove)
            .await
            .expect("native removal completes after portable admission")
            .unwrap()
            .unwrap();
        provider.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn successful_invocation_joins_callback_task_before_releasing_occurrence() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let contexts = captures.foreign.lock().clone();
        let name = ServiceName::new("cordis.test.portable-completion");
        let contract =
            PortableContract::new("cordis.test", "portable", "completion", "1.0.0", [29; 32])
                .unwrap();
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
        let reached = Arc::new(tokio::sync::Semaphore::new(0));
        let resume = Arc::new(tokio::sync::Semaphore::new(0));
        let finished = Arc::new(tokio::sync::Semaphore::new(0));
        *PORTABLE_COMPLETION_PROBE.lock() = Some(Arc::new(PortableCompletionProbe {
            reached: reached.clone(),
            resume,
            finished: finished.clone(),
        }));
        let _reset = ProbeReset;

        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        reached.acquire().await.unwrap().forget();
        invocation.await.unwrap().unwrap();
        finished
            .try_acquire()
            .expect("invoke joins the completion task before releasing ownership")
            .forget();

        provider.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn t105_provider_drift_preserves_accepted_settlement() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let contexts = captures.foreign.lock().clone();
        let name = ServiceName::new("cordis.test.portable-completion-dispose");
        let contract = PortableContract::new(
            "cordis.test",
            "portable",
            "completion-dispose",
            "1.0.0",
            [30; 32],
        )
        .unwrap();
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|_: ValuePacket| async move {
                    Ok(ValuePacket {
                        root: 0,
                        nodes: vec![PortableValueNode::Signed(105)],
                    })
                }),
            )
            .unwrap();
        let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
        let completion_reached = Arc::new(tokio::sync::Semaphore::new(0));
        let completion_resume = Arc::new(tokio::sync::Semaphore::new(0));
        let completion_finished = Arc::new(tokio::sync::Semaphore::new(0));
        *PORTABLE_COMPLETION_PROBE.lock() = Some(Arc::new(PortableCompletionProbe {
            reached: completion_reached.clone(),
            resume: completion_resume,
            finished: completion_finished.clone(),
        }));
        let result_reached = Arc::new(tokio::sync::Semaphore::new(0));
        let result_resume = Arc::new(tokio::sync::Semaphore::new(0));
        *PORTABLE_RESULT_PROBE.lock() = Some(Arc::new(PortableResultProbe {
            reached: result_reached.clone(),
            resume: result_resume.clone(),
        }));
        let _reset = ProbeReset;

        let retained = contexts[1].try_portable(&name, &contract).unwrap();
        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        completion_reached.acquire().await.unwrap().forget();
        result_reached.acquire().await.unwrap().forget();

        let disposal = tokio::spawn(async move { provider.dispose().await });
        tokio::time::timeout(std::time::Duration::from_secs(2), disposal)
            .await
            .expect("provider terminal barrier joins the admitted callback")
            .unwrap()
            .unwrap();
        completion_finished
            .try_acquire()
            .expect("callback task is gone before the provider barrier completes")
            .forget();

        *PORTABLE_COMPLETION_PROBE.lock() = None;
        *PORTABLE_RESULT_PROBE.lock() = None;
        let replacement = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let replacement_context = captures.foreign.lock()[2].clone();
        let replacement_packet = ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Signed(205)],
        };
        let returned = replacement_packet.clone();
        let _replacement_publication = replacement_context
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(move |_: ValuePacket| {
                    let returned = returned.clone();
                    async move { Ok(returned) }
                }),
            )
            .unwrap();
        let fresh = contexts[1].try_portable(&name, &contract).unwrap();
        assert_eq!(
            fresh
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit]
                })
                .await
                .unwrap(),
            replacement_packet
        );
        assert!(
            matches!(retained.invoke(ValuePacket { root: 0, nodes: vec![PortableValueNode::Unit] }).await,
            Err(PortableServiceError::StaleOccurrence { service }) if service == name)
        );
        result_resume.add_permits(1);
        let settled = invocation.await.unwrap().unwrap();
        assert_eq!(
            settled,
            ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Signed(105)]
            },
            "old accepted settlement must not rebind to replacement"
        );
        assert_eq!(
            completion_finished.available_permits(),
            0,
            "callback cleanup occurs exactly once"
        );
        replacement.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
        assert!(root.runtime_snapshot().services().is_empty());
        assert!(
            root.runtime_snapshot()
                .fibers()
                .iter()
                .all(|f| f.role() != crate::lifecycle::FiberRole::Ordinary)
        );
        println!(
            "operation=settlement old=105 replacement=205 stale=StaleOccurrence cleanup=1 services=0 ordinary_fibers=0"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelled_invoker_cannot_abandon_claimed_callback_cleanup() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let contexts = captures.foreign.lock().clone();
        let name = ServiceName::new("cordis.test.portable-cancelled-cleanup");
        let contract = PortableContract::new(
            "cordis.test",
            "portable",
            "cancelled-cleanup",
            "1.0.0",
            [33; 32],
        )
        .unwrap();
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
            )
            .unwrap();
        let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
        let cleanup_reached = Arc::new(tokio::sync::Semaphore::new(0));
        let cleanup_resume = Arc::new(tokio::sync::Semaphore::new(0));
        *PORTABLE_CLEANUP_PROBE.lock() = Some(Arc::new(PortableCleanupProbe {
            reached: cleanup_reached.clone(),
            resume: cleanup_resume.clone(),
        }));
        let _reset = ProbeReset;

        let invocation = tokio::spawn(async move {
            endpoint
                .invoke(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Unit],
                })
                .await
        });
        cleanup_reached.acquire().await.unwrap().forget();
        invocation.abort();
        assert!(invocation.await.unwrap_err().is_cancelled());

        let mut disposal = tokio::spawn(async move { provider.dispose().await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut disposal)
                .await
                .is_err(),
            "provider barrier must retain the replacement cleanup obligation"
        );
        cleanup_resume.add_permits(1);
        tokio::time::timeout(std::time::Duration::from_secs(2), disposal)
            .await
            .expect("framework-owned cleanup completes after caller cancellation")
            .unwrap()
            .unwrap();
        consumer.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn callback_panic_is_reported_as_provider_panic_not_staleness() {
        let _serial = PORTABLE_TEST_LOCK.lock().await;
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let provider = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let consumer = root
            .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
            .await
            .unwrap();
        let contexts = captures.foreign.lock().clone();
        let name = ServiceName::new("cordis.test.portable-panic");
        let contract =
            PortableContract::new("cordis.test", "portable", "panic", "1.0.0", [31; 32]).unwrap();
        let _publication = contexts[0]
            .provide_portable(
                name.clone(),
                contract.clone(),
                portable_endpoint(|_packet: ValuePacket| async move {
                    panic!("portable callback exploded")
                }),
            )
            .unwrap();
        let endpoint = contexts[1].try_portable(&name, &contract).unwrap();

        let error = endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            PortableServiceError::ProviderPanicked { ref diagnostic }
                if diagnostic.contains("portable callback exploded")
        ));
        provider.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
    }
}
