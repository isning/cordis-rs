//! Portable wire values, endpoint contracts, and execution-domain policy.

use super::*;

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

    pub(super) fn invoke(
        self,
        call: crate::capability::PortableAdmittedCall,
    ) -> PortableServiceFuture {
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
    SerializedWithCrossDomainParking,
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

/// Runtime-local waits between executor domains. Each admitted callback owns
/// its edge until completion or cancellation. A strictly serialized destination
/// without parking support cannot enter a cycle of actors waiting on one another.
#[cfg(feature = "experimental-foreign")]
#[derive(Default)]
pub(crate) struct PortableWaitGraph(
    parking_lot::Mutex<std::collections::HashMap<(usize, usize), usize>>,
);

#[cfg(feature = "experimental-foreign")]
impl PortableWaitGraph {
    pub(crate) fn reserve(
        self: &Arc<Self>,
        origin: &PortableExecutionDomain,
        targets: impl IntoIterator<Item = PortableExecutionDomain>,
    ) -> Result<PortableWait, ()> {
        let origin_id = origin.id();
        let mut targets: Vec<_> = targets.into_iter().collect();
        targets.sort_unstable_by_key(PortableExecutionDomain::id);
        targets.dedup_by_key(|target| target.id());
        if !targets.is_empty() {
            let mut edges = self.0.lock();
            for target in &targets {
                if !target.admits(origin)
                    || (target.policy == PortableExecutionDomainPolicy::Serialized
                        && Self::reaches(&edges, target.id(), origin_id))
                {
                    return Err(());
                }
            }
            for target in &targets {
                *edges.entry((origin_id, target.id())).or_default() += 1;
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
        let mut pending = vec![from];
        let mut visited = std::collections::HashSet::new();
        while let Some(current) = pending.pop() {
            if current == target {
                return true;
            }
            if visited.insert(current) {
                pending.extend(edges.keys().filter_map(|(source, destination)| {
                    (*source == current).then_some(*destination)
                }));
            }
        }
        false
    }
}

#[cfg(feature = "experimental-foreign")]
pub(crate) struct PortableWait {
    graph: Arc<PortableWaitGraph>,
    origin: PortableExecutionDomain,
    targets: Vec<PortableExecutionDomain>,
}

#[cfg(feature = "experimental-foreign")]
impl Drop for PortableWait {
    fn drop(&mut self) {
        if self.targets.is_empty() {
            return;
        }
        let mut edges = self.graph.0.lock();
        for target in &self.targets {
            let key = (self.origin.id(), target.id());
            let count = edges.get_mut(&key).expect("wait owns one graph edge");
            *count -= 1;
            if *count == 0 {
                edges.remove(&key);
            }
        }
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
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableCallFailure {
    pub(super) error: PortableServiceError,
    pub(super) recover: Option<crate::capability::PortableCallEnvelope>,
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

#[cfg(all(test, feature = "experimental-foreign"))]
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
