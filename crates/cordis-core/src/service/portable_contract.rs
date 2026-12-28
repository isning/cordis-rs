//! Portable wire values, endpoint contracts, and execution-domain policy.

use super::*;

/// Exact, versioned identity of one language-neutral portable contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PortableContract {
    namespace: Arc<str>,
    package: Arc<str>,
    interface: Arc<str>,
    version: Arc<str>,
    schema_sha256: [u8; 32],
}

impl PortableContract {
    /// Construct a contract coordinate. Empty coordinate segments are rejected.
    pub fn new(
        namespace: impl AsRef<str>,
        package: impl AsRef<str>,
        interface: impl AsRef<str>,
        version: impl AsRef<str>,
        schema_sha256: [u8; 32],
    ) -> Result<Self, PortableContractError> {
        let parts = [
            namespace.as_ref(),
            package.as_ref(),
            interface.as_ref(),
            version.as_ref(),
        ];
        if parts.iter().any(|part| part.is_empty()) {
            return Err(PortableContractError::EmptyCoordinateSegment);
        }
        let [namespace, package, interface, version] = parts;
        Ok(Self {
            namespace: Arc::from(namespace),
            package: Arc::from(package),
            interface: Arc::from(interface),
            version: Arc::from(version),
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
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PortableContractError {
    /// A coordinate segment was empty.
    #[error("portable contract coordinate contains an empty segment")]
    EmptyCoordinateSegment,
}

/// One node in a validated, non-recursive portable value packet.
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
    Bytes(std::sync::Arc<[u8]>),
    /// Ordered child node references.
    Sequence(Vec<u32>),
    /// Named child node references.
    Fields(Vec<(String, u32)>),
    /// Named variant case with an optional payload reference.
    Variant(String, Option<u32>),
}

/// A language-neutral value graph validated before callback execution.
#[derive(Clone, Debug, PartialEq)]
pub struct ValuePacket {
    /// Root node index.
    pub root: u32,
    /// Non-recursive node table.
    pub nodes: Vec<PortableValueNode>,
}

impl ValuePacket {
    /// Validate references and reject cycles.
    pub fn validate(&self) -> Result<(), ValuePacketError> {
        let root = usize::try_from(self.root).map_err(|_| ValuePacketError::InvalidReference)?;
        if root >= self.nodes.len() {
            return Err(ValuePacketError::InvalidReference);
        }
        let mut state = vec![0_u8; self.nodes.len()];
        let mut stack = Vec::new();
        for start in std::iter::once(root).chain(0..self.nodes.len()) {
            if state[start] != 0 {
                continue;
            }
            stack.push((start, 0_usize));
            state[start] = 1;
            while let Some((index, next)) = stack.last_mut() {
                let reference = match &self.nodes[*index] {
                    PortableValueNode::Sequence(items) => items.get(*next).copied(),
                    PortableValueNode::Fields(fields) => fields.get(*next).map(|(_, child)| *child),
                    PortableValueNode::Variant(_, child) if *next == 0 => *child,
                    _ => None,
                };
                let Some(reference) = reference else {
                    state[*index] = 2;
                    stack.pop();
                    continue;
                };
                let child =
                    usize::try_from(reference).map_err(|_| ValuePacketError::InvalidReference)?;
                *next += 1;
                if child >= self.nodes.len() {
                    return Err(ValuePacketError::InvalidReference);
                }
                match state[child] {
                    1 => return Err(ValuePacketError::Cycle),
                    2 => continue,
                    _ => {
                        state[child] = 1;
                        stack.push((child, 0));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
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
    fn validates_shared_nodes_and_checks_every_named_field() {
        let mut packet = ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![("first".into(), 1), ("second".into(), 2)]),
                PortableValueNode::Unit,
                PortableValueNode::Variant("shared".into(), Some(1)),
            ],
        };
        assert_eq!(packet.validate(), Ok(()));

        packet.nodes[2] = PortableValueNode::Variant("cycle".into(), Some(0));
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

/// Flat wire frame for zero-tree-validation portable RPCs.
///
/// Pure-value RPCs (`transfer_count == 0`) bypass `ValuePacket` tree validation
/// and dictionary allocations completely while [`crate::events::WireBytes`]
/// preserves zero-copy aligned or host-owned byte buffers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableWireFrame {
    /// Target method name within the portable service contract.
    pub method: std::borrow::Cow<'static, str>,
    /// Opaque wire-codec identifier negotiated by executors.
    pub codec: u8,
    /// Zero-copy wire payload bytes.
    pub payload: crate::events::WireBytes,
    /// Number of transferred or borrowed capability claims attached to the call.
    /// `0` denotes a pure-value RPC eligible for the zero-spawn inline path.
    pub transfer_count: usize,
}

/// Future returned by a portable Service endpoint.
pub type PortableServiceFuture =
    Pin<Box<dyn Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send>>;

/// Future returned by a portable Service endpoint for a flat wire-frame call.
pub type PortableFrameFuture =
    Pin<Box<dyn Future<Output = Result<PortableWireFrame, PortableServiceFailure>> + Send>>;

/// Result of invoking a portable Service via the flat wire-frame path.
pub type PortableFrameResult = Result<PortableWireFrame, PortableServiceError>;

/// Move-only destination adapter reservation for one claim-bearing call.
pub struct PortableCallReservation {
    invoke:
        Box<dyn FnOnce(crate::capability::PortableAdmittedCall) -> PortableServiceFuture + Send>,
}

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

    pub(super) fn invoke(
        self,
        call: crate::capability::PortableAdmittedCall,
    ) -> PortableServiceFuture {
        (self.invoke)(call)
    }
}

/// Opaque semantic execution-domain capability owned by an executor adapter.
#[derive(Clone)]
pub struct PortableExecutionDomain {
    identity: Arc<()>,
    policy: PortableExecutionDomainPolicy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PortableExecutionDomainPolicy {
    Reentrant,
    Serialized,
    SerializedWithCrossDomainParking,
}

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

    /// Issue a domain that can service a parked callback from another domain.
    ///
    /// The executor must retain the parked invocation and fence its exact
    /// generation while it services an admitted cross-domain callback.
    #[doc(hidden)]
    pub fn serialized_with_cross_domain_parking() -> Self {
        Self {
            identity: Arc::new(()),
            policy: PortableExecutionDomainPolicy::SerializedWithCrossDomainParking,
        }
    }

    pub(crate) fn admits(&self, consumer: &Self) -> bool {
        self.is_reentrant() || !Arc::ptr_eq(&self.identity, &consumer.identity)
    }

    fn id(&self) -> usize {
        Arc::as_ptr(&self.identity) as usize
    }

    pub(crate) fn is_reentrant(&self) -> bool {
        self.policy == PortableExecutionDomainPolicy::Reentrant
    }

    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.policy == other.policy && Arc::ptr_eq(&self.identity, &other.identity)
    }
}

/// Inline stack storage for up to 8 node IDs, spilling to `Vec` only on deep chains.
struct InlineUsizeStack {
    inline: [usize; 8],
    len: usize,
    overflow: Option<Vec<usize>>,
}

impl InlineUsizeStack {
    #[inline]
    fn new() -> Self {
        Self {
            inline: [0; 8],
            len: 0,
            overflow: None,
        }
    }

    #[inline]
    fn push(&mut self, value: usize) {
        if let Some(overflow) = &mut self.overflow {
            overflow.push(value);
        } else if self.len < self.inline.len() {
            self.inline[self.len] = value;
            self.len += 1;
        } else {
            let mut vec = Vec::with_capacity(16);
            vec.extend_from_slice(&self.inline);
            vec.push(value);
            self.overflow = Some(vec);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<usize> {
        if let Some(overflow) = &mut self.overflow {
            overflow.pop()
        } else if self.len > 0 {
            self.len -= 1;
            Some(self.inline[self.len])
        } else {
            None
        }
    }
}

/// Inline visited set for up to 8 node IDs, spilling to `HashSet` only on deep chains.
struct InlineUsizeSet {
    inline: [usize; 8],
    len: usize,
    overflow: Option<std::collections::HashSet<usize>>,
}

impl InlineUsizeSet {
    #[inline]
    fn new() -> Self {
        Self {
            inline: [0; 8],
            len: 0,
            overflow: None,
        }
    }

    #[inline]
    fn insert(&mut self, value: usize) -> bool {
        if let Some(set) = &mut self.overflow {
            return set.insert(value);
        }
        if self.inline[..self.len].contains(&value) {
            return false;
        }
        if self.len < self.inline.len() {
            self.inline[self.len] = value;
            self.len += 1;
        } else {
            let mut set = std::collections::HashSet::with_capacity(16);
            set.extend(self.inline);
            set.insert(value);
            self.overflow = Some(set);
        }
        true
    }
}

/// Zero-allocation target set for common 0- and 1-target waits.
enum WaitTargets {
    Empty,
    One(PortableExecutionDomain),
    Many(Vec<PortableExecutionDomain>),
}

impl WaitTargets {
    fn from_iter(targets: impl IntoIterator<Item = PortableExecutionDomain>) -> Self {
        let mut iter = targets.into_iter();
        let Some(first) = iter.next() else {
            return Self::Empty;
        };
        let Some(second) = iter.next() else {
            return Self::One(first);
        };
        let mut vec = Vec::with_capacity(iter.size_hint().0.saturating_add(2));
        vec.push(first);
        vec.push(second);
        vec.extend(iter);
        vec.sort_unstable_by_key(PortableExecutionDomain::id);
        vec.dedup_by_key(|target| target.id());
        if vec.len() == 1 {
            Self::One(vec.pop().unwrap())
        } else {
            Self::Many(vec)
        }
    }

    fn as_slice(&self) -> &[PortableExecutionDomain] {
        match self {
            Self::Empty => &[],
            Self::One(target) => std::slice::from_ref(target),
            Self::Many(targets) => targets.as_slice(),
        }
    }
}

/// Runtime-local waits between executor domains. Each admitted callback owns
/// its edge until completion or cancellation. A strictly serialized destination
/// without parking support cannot enter a cycle of actors waiting on one another.
#[derive(Default)]
pub(crate) struct PortableWaitGraph(
    parking_lot::Mutex<std::collections::HashMap<(usize, usize), usize>>,
);

impl PortableWaitGraph {
    pub(crate) fn reserve(
        self: &Arc<Self>,
        origin: &PortableExecutionDomain,
        targets: impl IntoIterator<Item = PortableExecutionDomain>,
    ) -> Result<PortableWait, ()> {
        let origin_id = origin.id();
        let targets = WaitTargets::from_iter(targets);
        let slice = targets.as_slice();
        if !slice.is_empty() {
            // Fast lock-free self-reentry refusal before acquiring the graph lock.
            for target in slice {
                if !target.admits(origin) {
                    return Err(());
                }
            }
            let mut edges = self.0.lock();
            for target in slice {
                if target.policy == PortableExecutionDomainPolicy::Serialized
                    && Self::reaches(&edges, target.id(), origin_id)
                {
                    return Err(());
                }
            }
            // Edge recording is unconditional so dynamically mounted Serialized
            // domains still observe in-flight transitive wait chains.
            for target in slice {
                let count = edges.entry((origin_id, target.id())).or_default();
                *count = count
                    .checked_add(1)
                    .expect("PortableWaitGraph edge refcount overflow");
            }
        }
        Ok(PortableWait {
            graph: self.clone(),
            origin: origin.clone(),
            targets,
        })
    }

    fn reaches(
        edges: &std::collections::HashMap<(usize, usize), usize>,
        from: usize,
        target: usize,
    ) -> bool {
        let mut pending = InlineUsizeStack::new();
        let mut visited = InlineUsizeSet::new();
        pending.push(from);
        while let Some(current) = pending.pop() {
            if current == target {
                return true;
            }
            if visited.insert(current) {
                for &(source, destination) in edges.keys() {
                    if source == current {
                        pending.push(destination);
                    }
                }
            }
        }
        false
    }
}

pub(crate) struct PortableWait {
    graph: Arc<PortableWaitGraph>,
    origin: PortableExecutionDomain,
    targets: WaitTargets,
}

impl Drop for PortableWait {
    fn drop(&mut self) {
        let slice = self.targets.as_slice();
        if slice.is_empty() {
            return;
        }
        let mut edges = self.graph.0.lock();
        for target in slice {
            let key = (self.origin.id(), target.id());
            let count = edges.get_mut(&key).expect("wait owns one graph edge");
            *count = count
                .checked_sub(1)
                .expect("PortableWaitGraph edge refcount underflow");
            if *count == 0 {
                edges.remove(&key);
            }
        }
    }
}

/// Core-storable callback endpoint adapted by Rust, JavaScript, or Wasm executors.
pub trait PortableServiceEndpoint: Send + Sync + 'static {
    /// Invoke the provider callback.
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture;

    /// Invoke the provider callback with a flat wire frame, bypassing
    /// `ValuePacket` tree validation and allocation.
    fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
        Box::pin(std::future::ready(Err(PortableServiceFailure {
            code: "portable-wire-frame-unsupported".into(),
            message: "this endpoint does not implement flat wire-frame invocation".into(),
            receipt: None,
            status: None,
        })))
    }

    /// Reserve destination adapter state before Core commits authority.
    /// The default rejects reservations. Value-only calls use Self::invoke.
    fn reserve_call(
        &self,
        _envelope: &crate::capability::PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        Err(PortableServiceFailure {
            code: "portable-claims-unsupported".into(),
            message: "this endpoint has no generated capability carrier".into(),
            receipt: None,
            status: None,
        })
    }
}

struct ClosurePortableServiceEndpoint<F> {
    handler: F,
}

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
pub fn portable_endpoint<F, Fut>(handler: F) -> Arc<dyn PortableServiceEndpoint>
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send + 'static,
{
    Arc::new(ClosurePortableServiceEndpoint { handler })
}

/// Provider-reported portable domain failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableFailureReceipt {
    /// Provider-side invocation identity.
    pub invocation: u64,
    /// Exact provider occurrence identity within its executor domain.
    pub provider: Option<u64>,
    /// Exact borrowed capability occurrence, when codec rejection precedes provider work.
    pub reference: Option<u64>,
}

/// Structured failure status carried across portable Service boundaries.
#[non_exhaustive]
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PortableFailureStatus {
    /// Invalid caller argument or payload.
    InvalidArg = 1,
    /// Target Service or method was not found.
    NotFound = 2,
    /// Caller lacked required permission.
    PermissionDenied = 3,
    /// Invocation exceeded its deadline.
    Timeout = 4,
    /// Invocation was cancelled.
    Cancelled = 5,
    /// Stream or channel backpressure capacity is full.
    BackpressureFull = 6,
    /// Resource or payload quota was exceeded.
    QuotaExceeded = 7,
    /// Provider or executor generation is draining.
    Draining = 8,
    /// Unclassified internal provider or adapter error.
    Internal = 9,
    /// Contract or ABI fingerprint mismatch.
    AbiMismatch = 10,
    /// Target capability or runtime service is unavailable.
    Unavailable = 11,
    /// Wire codec is not supported by the target endpoint.
    CodecUnsupported = 12,
    /// One-shot future or continuation was polled after completion.
    PolledAfterCompletion = 13,
    /// Cached codec negotiation was invalidated by a provider change.
    CodecChanged = 14,
}

/// Provider-reported portable domain failure.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PortableServiceFailure {
    /// Stable contract-defined error code.
    pub code: String,
    /// Human-readable detail.
    pub message: String,
    /// Structured executor receipt, independent from contract code and message.
    pub receipt: Option<PortableFailureReceipt>,
    /// Optional structured failure status preserved across ABI boundaries.
    pub status: Option<PortableFailureStatus>,
}

/// Failure to publish or resolve a portable Service.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PortableServiceError {
    /// The executor did not bind this Context to an execution domain.
    #[error("the portable execution domain is not bound")]
    ExecutionDomainUnbound,
    /// A native adapter requires a reentrant execution domain.
    #[error("the Context is already bound to a serialized execution domain")]
    ExecutionDomainBindingConflict,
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
    /// A move-only or borrowed claim could not be admitted.
    #[error("portable Service capability claim was refused: {0}")]
    CapabilityClaim(#[source] crate::capability::PortableCapabilityError),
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
pub struct PortableCallFailure {
    pub(super) error: PortableServiceError,
    pub(super) recover: Option<crate::capability::PortableCallEnvelope>,
}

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

#[cfg(test)]
#[test]
fn wait_graph_tracks_reentrant_hops_to_a_serialized_domain() {
    let graph = Arc::new(PortableWaitGraph::default());
    let serialized = PortableExecutionDomain::serialized();
    let first = PortableExecutionDomain::reentrant();
    let second = PortableExecutionDomain::reentrant();
    let _outer = graph.reserve(&serialized, [first.clone()]).unwrap();
    let middle = graph.reserve(&first, [second.clone()]).unwrap();

    assert!(graph.reserve(&second, [serialized.clone()]).is_err());
    drop(middle);
    assert!(graph.reserve(&second, [serialized]).is_ok());
}

#[cfg(test)]
#[test]
fn wait_graph_unconditionally_records_edges_under_dynamic_serialized_mount() {
    let graph = Arc::new(PortableWaitGraph::default());
    let b = PortableExecutionDomain::reentrant();
    let c = PortableExecutionDomain::reentrant();
    // In-flight edge B -> C recorded while no Serialized domain exists yet.
    let bc = graph.reserve(&b, [c.clone()]).unwrap();

    // Serialized domain A dynamically mounts and waits on B.
    let a = PortableExecutionDomain::serialized();
    let _ab = graph.reserve(&a, [b.clone()]).unwrap();

    // C -> A would close the A -> B -> C -> A cycle and must be rejected.
    assert!(graph.reserve(&c, [a.clone()]).is_err());

    // Once B -> C finishes, C -> A is acyclic and succeeds.
    drop(bc);
    assert!(graph.reserve(&c, [a]).is_ok());
}

#[cfg(test)]
#[test]
fn wait_graph_rejects_self_reentry_lock_free_and_handles_deep_chain_overflow() {
    let graph = Arc::new(PortableWaitGraph::default());
    let serialized = PortableExecutionDomain::serialized();

    // Holding the wait-graph Mutex proves `!target.admits(origin)` runs lock-free.
    {
        let _held = graph.0.lock();
        assert!(graph.reserve(&serialized, [serialized.clone()]).is_err());
    }

    // Build a 16-hop chain (exceeding the 8-element inline stack/set capacity)
    // from `serialized` through 15 reentrant domains, then verify cycle detection.
    let mut chain = vec![serialized.clone()];
    for _ in 0..15 {
        chain.push(PortableExecutionDomain::reentrant());
    }
    let mut waits = Vec::new();
    for pair in chain.windows(2) {
        waits.push(graph.reserve(&pair[0], [pair[1].clone()]).unwrap());
    }
    let tail = chain.last().unwrap();
    assert!(graph.reserve(tail, [serialized.clone()]).is_err());

    // Break the chain in the middle and verify cycle is cleared.
    waits.remove(8);
    assert!(graph.reserve(tail, [serialized]).is_ok());
}
