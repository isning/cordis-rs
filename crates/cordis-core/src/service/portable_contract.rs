//! Portable wire values, endpoint contracts, and execution-domain policy.

#[cfg(verus)]
use vstd::prelude::*;

/// Validation error code returned by [`validate_value_packet_step`] when a node reference
/// exceeds the packet node table length.
pub(crate) const VALUE_PACKET_STEP_INVALID_REFERENCE: u8 = 1;
/// Validation error code returned by [`validate_value_packet_step`] when a node reference
/// targets an active gray ancestor (`state == 1`) on the DFS stack.
pub(crate) const VALUE_PACKET_STEP_CYCLE: u8 = 2;

/// Execution-domain policy tag for [`PortableExecutionDomainPolicy::Reentrant`].
pub(crate) const WAIT_POLICY_REENTRANT: u8 = 0;
/// Execution-domain policy tag for [`PortableExecutionDomainPolicy::Serialized`].
pub(crate) const WAIT_POLICY_SERIALIZED: u8 = 1;
/// Execution-domain policy tag for [`PortableExecutionDomainPolicy::SerializedWithCrossDomainParking`].
pub(crate) const WAIT_POLICY_SERIALIZED_PARKING: u8 = 2;

#[cfg(verus)]
verus! {

/// Mathematical predicate characterizing out-of-bounds node references in [`ValuePacket`].
pub open spec fn spec_value_packet_step_invalid_ref(reference: u32, state: Seq<u8>) -> bool {
    (reference as int) >= state.len()
}

/// Mathematical predicate characterizing gray DFS back-edges (`state == 1`) in [`ValuePacket`].
pub open spec fn spec_value_packet_step_cycle(reference: u32, state: Seq<u8>) -> bool {
    (reference as int) < state.len() && state[reference as int] == 1u8
}

/// Mathematical predicate characterizing admissible [`ValuePacket`] node transitions and whether
/// the target index is unvisited (`state == 0`, requiring DFS stack push) vs settled (`state != 0`).
pub open spec fn spec_value_packet_step_ok(
    reference: u32,
    state: Seq<u8>,
    idx: usize,
    should_push: bool,
) -> bool {
    (reference as int) < state.len()
        && state[reference as int] != 1u8
        && (idx as int) == (reference as int)
        && (should_push <==> state[reference as int] == 0u8)
}

/// Verified 3-color iterative DFS step classifier for [`ValuePacket::validate`].
pub fn validate_value_packet_step(reference: u32, state: &[u8]) -> (res: Result<(usize, bool), u8>)
    ensures
        (res == Err(1u8) <==> spec_value_packet_step_invalid_ref(reference, state@))
            && (res == Err(2u8) <==> spec_value_packet_step_cycle(reference, state@))
            && (res.is_ok()
                <==> ((reference as int) < state@.len() && state@[reference as int] != 1u8))
            && (match res {
                Ok((idx, should_push)) =>
                    spec_value_packet_step_ok(reference, state@, idx, should_push),
                Err(code) => code == 1u8 || code == 2u8,
            }),
{
    let n = state.len();
    if (reference as u64) >= (n as u64) {
        return Err(1u8);
    }
    let idx = reference as usize;
    let color = state[idx];
    if color == 1u8 {
        Err(2u8)
    } else {
        Ok((idx, color == 0u8))
    }
}

/// Mathematical admissibility specification for wait-graph edge reservation across
/// `Reentrant` (`0`), `Serialized` (`1`), and `SerializedWithCrossDomainParking` (`2`) domains.
pub open spec fn spec_wait_graph_policy_admits_edge(
    target_policy: u8,
    same_domain: bool,
    target_reaches_origin: bool,
) -> bool {
    (target_policy == 0u8)
        || (target_policy == 1u8 && !same_domain && !target_reaches_origin)
        || (target_policy == 2u8 && !same_domain)
}

/// Verified execution-domain and [`PortableWaitGraph`] cycle-rejection policy kernel.
pub fn wait_graph_policy_admits_edge(
    target_policy: u8,
    same_domain: bool,
    target_reaches_origin: bool,
) -> (admitted: bool)
    ensures
        (admitted
            <==> spec_wait_graph_policy_admits_edge(
                target_policy,
                same_domain,
                target_reaches_origin,
            ))
            && ((target_policy == 1u8 && (same_domain || target_reaches_origin)) ==> !admitted)
            && ((target_policy > 2u8) ==> !admitted),
{
    if target_policy == 0u8 {
        true
    } else if target_policy == 1u8 {
        !same_domain && !target_reaches_origin
    } else if target_policy == 2u8 {
        !same_domain
    } else {
        false
    }
}

} // verus!

#[cfg(not(verus))]
pub(crate) fn validate_value_packet_step(
    reference: u32,
    state: &[u8],
) -> Result<(usize, bool), u8> {
    let Ok(idx) = usize::try_from(reference) else {
        return Err(VALUE_PACKET_STEP_INVALID_REFERENCE);
    };
    let Some(&color) = state.get(idx) else {
        return Err(VALUE_PACKET_STEP_INVALID_REFERENCE);
    };
    if color == 1 {
        Err(VALUE_PACKET_STEP_CYCLE)
    } else {
        Ok((idx, color == 0))
    }
}

#[cfg(not(verus))]
pub(crate) const fn wait_graph_policy_admits_edge(
    target_policy: u8,
    same_domain: bool,
    target_reaches_origin: bool,
) -> bool {
    match target_policy {
        WAIT_POLICY_REENTRANT => true,
        WAIT_POLICY_SERIALIZED => !same_domain && !target_reaches_origin,
        WAIT_POLICY_SERIALIZED_PARKING => !same_domain,
        _ => false,
    }
}

#[cfg(not(verus))]
use super::*;

#[cfg(not(verus))]
/// Exact, versioned identity of one language-neutral portable contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg(not(verus))]
pub struct PortableContract {
    namespace: Arc<str>,
    package: Arc<str>,
    interface: Arc<str>,
    version: Arc<str>,
    schema_sha256: [u8; 32],
}

#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Invalid portable contract identity.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[cfg(not(verus))]
pub enum PortableContractError {
    /// A coordinate segment was empty.
    #[error("portable contract coordinate contains an empty segment")]
    EmptyCoordinateSegment,
}

#[cfg(not(verus))]
/// One node in a validated, non-recursive portable value packet.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// A language-neutral value graph validated before callback execution.
#[derive(Clone, Debug, PartialEq)]
#[cfg(not(verus))]
pub struct ValuePacket {
    /// Root node index.
    pub root: u32,
    /// Non-recursive node table.
    pub nodes: Vec<PortableValueNode>,
}

#[cfg(not(verus))]
impl ValuePacket {
    /// Validate references and reject cycles.
    pub fn validate(&self) -> Result<(), ValuePacketError> {
        let mut state = vec![0_u8; self.nodes.len()];
        let (root, _) = validate_value_packet_step(self.root, &state)
            .map_err(|_| ValuePacketError::InvalidReference)?;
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
                *next += 1;
                match validate_value_packet_step(reference, &state) {
                    Ok((child, true)) => {
                        state[child] = 1;
                        stack.push((child, 0));
                    }
                    Ok((_, false)) => continue,
                    Err(VALUE_PACKET_STEP_CYCLE) => return Err(ValuePacketError::Cycle),
                    Err(_) => return Err(ValuePacketError::InvalidReference),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Invalid portable value packet.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[cfg(not(verus))]
pub enum ValuePacketError {
    /// A node reference is outside the node table.
    #[error("portable value packet contains an invalid reference")]
    InvalidReference,
    /// The value graph contains a cycle.
    #[error("portable value packet contains a cycle")]
    Cycle,
}

#[cfg(not(verus))]
/// Flat wire frame for zero-tree-validation portable RPCs.
///
/// Pure-value RPCs (`transfer_count == 0`) bypass `ValuePacket` tree validation
/// and dictionary allocations completely while [`crate::events::WireBytes`]
/// preserves zero-copy aligned or host-owned byte buffers.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Future returned by a portable Service endpoint.
#[cfg(not(verus))]
pub type PortableServiceFuture =
    Pin<Box<dyn Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send>>;

#[cfg(not(verus))]
/// Future returned by a portable Service endpoint for a flat wire-frame call.
#[cfg(not(verus))]
pub type PortableFrameFuture =
    Pin<Box<dyn Future<Output = Result<PortableWireFrame, PortableServiceFailure>> + Send>>;

#[cfg(not(verus))]
/// Result of invoking a portable Service via the flat wire-frame path.
#[cfg(not(verus))]
pub type PortableFrameResult = Result<PortableWireFrame, PortableServiceError>;

#[cfg(not(verus))]
/// Move-only destination adapter reservation for one claim-bearing call.
#[cfg(not(verus))]
pub struct PortableCallReservation {
    invoke:
        Box<dyn FnOnce(crate::capability::PortableAdmittedCall) -> PortableServiceFuture + Send>,
}

#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Opaque semantic execution-domain capability owned by an executor adapter.
#[derive(Clone)]
#[cfg(not(verus))]
pub struct PortableExecutionDomain {
    identity: Arc<()>,
    policy: PortableExecutionDomainPolicy,
}

#[cfg(not(verus))]
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(not(verus))]
enum PortableExecutionDomainPolicy {
    Reentrant,
    Serialized,
    SerializedWithCrossDomainParking,
}

#[cfg(not(verus))]
impl PortableExecutionDomainPolicy {
    const fn tag(self) -> u8 {
        match self {
            Self::Reentrant => WAIT_POLICY_REENTRANT,
            Self::Serialized => WAIT_POLICY_SERIALIZED,
            Self::SerializedWithCrossDomainParking => WAIT_POLICY_SERIALIZED_PARKING,
        }
    }
}

#[cfg(not(verus))]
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
        wait_graph_policy_admits_edge(
            self.policy.tag(),
            Arc::ptr_eq(&self.identity, &consumer.identity),
            false,
        )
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

#[cfg(not(verus))]
/// Inline stack storage for up to 8 node IDs, spilling to `Vec` only on deep chains.
#[cfg(not(verus))]
struct InlineUsizeStack {
    inline: [usize; 8],
    len: usize,
    overflow: Option<Vec<usize>>,
}

#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Inline visited set for up to 8 node IDs, spilling to `HashSet` only on deep chains.
#[cfg(not(verus))]
struct InlineUsizeSet {
    inline: [usize; 8],
    len: usize,
    overflow: Option<std::collections::HashSet<usize>>,
}

#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Zero-allocation target set for common 0- and 1-target waits.
#[cfg(not(verus))]
enum WaitTargets {
    Empty,
    One(PortableExecutionDomain),
    Many(Vec<PortableExecutionDomain>),
}

#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Runtime-local waits between executor domains. Each admitted callback owns
/// its edge until completion or cancellation. A strictly serialized destination
/// without parking support cannot enter a cycle of actors waiting on one another.
#[derive(Default)]
#[cfg(not(verus))]
pub(crate) struct PortableWaitGraph(
    parking_lot::Mutex<std::collections::HashMap<usize, std::collections::HashMap<usize, usize>>>,
);

#[cfg(not(verus))]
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
                let reaches = target.policy == PortableExecutionDomainPolicy::Serialized
                    && Self::reaches(&edges, target.id(), origin_id);
                if !wait_graph_policy_admits_edge(
                    target.policy.tag(),
                    target.id() == origin_id,
                    reaches,
                ) {
                    return Err(());
                }
            }
            // Edge recording is unconditional so dynamically mounted Serialized
            // domains still observe in-flight transitive wait chains.
            let neighbors = edges.entry(origin_id).or_default();
            for target in slice {
                let count = neighbors.entry(target.id()).or_default();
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
        edges: &std::collections::HashMap<usize, std::collections::HashMap<usize, usize>>,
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
            if visited.insert(current)
                && let Some(neighbors) = edges.get(&current)
            {
                for &destination in neighbors.keys() {
                    pending.push(destination);
                }
            }
        }
        false
    }
}

#[cfg(not(verus))]
pub(crate) struct PortableWait {
    graph: Arc<PortableWaitGraph>,
    origin: PortableExecutionDomain,
    targets: WaitTargets,
}

#[cfg(not(verus))]
impl Drop for PortableWait {
    fn drop(&mut self) {
        let slice = self.targets.as_slice();
        if slice.is_empty() {
            return;
        }
        let mut edges = self.graph.0.lock();
        let origin_id = self.origin.id();
        let neighbors = edges
            .get_mut(&origin_id)
            .expect("wait owns one graph origin bucket");
        for target in slice {
            let target_id = target.id();
            let count = neighbors
                .get_mut(&target_id)
                .expect("wait owns one graph edge");
            *count = count
                .checked_sub(1)
                .expect("PortableWaitGraph edge refcount underflow");
            if *count == 0 {
                neighbors.remove(&target_id);
            }
        }
        if neighbors.is_empty() {
            edges.remove(&origin_id);
        }
    }
}

#[cfg(not(verus))]
/// Core-storable callback endpoint adapted by Rust, JavaScript, or Wasm executors.
#[cfg(not(verus))]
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

#[cfg(not(verus))]
struct ClosurePortableServiceEndpoint<F> {
    handler: F,
}

#[cfg(not(verus))]
impl<F, Fut> PortableServiceEndpoint for ClosurePortableServiceEndpoint<F>
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send + 'static,
{
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture {
        Box::pin((self.handler)(request))
    }
}

#[cfg(not(verus))]
/// Adapt one callback without attaching execution-domain semantics to it.
#[cfg(not(verus))]
pub fn portable_endpoint<F, Fut>(handler: F) -> Arc<dyn PortableServiceEndpoint>
where
    F: Fn(ValuePacket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ValuePacket, PortableServiceFailure>> + Send + 'static,
{
    Arc::new(ClosurePortableServiceEndpoint { handler })
}

#[cfg(not(verus))]
/// Provider-reported portable domain failure.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct PortableFailureReceipt {
    /// Provider-side invocation identity.
    pub invocation: u64,
    /// Exact provider occurrence identity within its executor domain.
    pub provider: Option<u64>,
    /// Exact borrowed capability occurrence, when codec rejection precedes provider work.
    pub reference: Option<u64>,
}

#[cfg(not(verus))]
/// Structured failure status carried across portable Service boundaries.
#[non_exhaustive]
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Provider-reported portable domain failure.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Failure to publish or resolve a portable Service.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[cfg(not(verus))]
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

#[cfg(not(verus))]
/// Portable call refusal with lossless pre-commit recovery. After commit,
/// `recover` is absent: transferred ownership belongs to destination/provider
/// journals, borrowed ownership remains in its source-owner journal, and the
/// provider journal owns callback cleanup.
#[cfg(not(verus))]
pub struct PortableCallFailure {
    pub(super) error: PortableServiceError,
    pub(super) recover: Option<crate::capability::PortableCallEnvelope>,
}

#[cfg(not(verus))]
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
#[cfg(not(verus))]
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
#[cfg(not(verus))]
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
#[cfg(not(verus))]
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

#[cfg(test)]
mod verus_and_wait_graph_contract_tests {
    use super::*;
    use crate::test_harness::SplitMix64;
    use std::collections::{BTreeMap, BTreeSet};

    struct ValuePacketStepSpecAnchorCase {
        name: &'static str,
        reference: u32,
        state: &'static [u8],
        expected: Result<(usize, bool), u8>,
    }

    const VALUE_PACKET_STEP_SPEC_ANCHOR_CASES: &[ValuePacketStepSpecAnchorCase] = &[
        ValuePacketStepSpecAnchorCase {
            name: "empty_table_zero_ref_rejected",
            reference: 0,
            state: &[],
            expected: Err(VALUE_PACKET_STEP_INVALID_REFERENCE),
        },
        ValuePacketStepSpecAnchorCase {
            name: "empty_table_max_ref_rejected",
            reference: u32::MAX,
            state: &[],
            expected: Err(VALUE_PACKET_STEP_INVALID_REFERENCE),
        },
        ValuePacketStepSpecAnchorCase {
            name: "single_unvisited_root_pushes",
            reference: 0,
            state: &[0],
            expected: Ok((0, true)),
        },
        ValuePacketStepSpecAnchorCase {
            name: "single_gray_root_detects_self_cycle",
            reference: 0,
            state: &[1],
            expected: Err(VALUE_PACKET_STEP_CYCLE),
        },
        ValuePacketStepSpecAnchorCase {
            name: "single_settled_root_skips_revisit",
            reference: 0,
            state: &[2],
            expected: Ok((0, false)),
        },
        ValuePacketStepSpecAnchorCase {
            name: "exact_len_boundary_rejected",
            reference: 3,
            state: &[0, 1, 2],
            expected: Err(VALUE_PACKET_STEP_INVALID_REFERENCE),
        },
        ValuePacketStepSpecAnchorCase {
            name: "last_valid_index_unvisited_pushes",
            reference: 2,
            state: &[1, 2, 0],
            expected: Ok((2, true)),
        },
        ValuePacketStepSpecAnchorCase {
            name: "last_valid_index_gray_cycle",
            reference: 2,
            state: &[0, 2, 1],
            expected: Err(VALUE_PACKET_STEP_CYCLE),
        },
        ValuePacketStepSpecAnchorCase {
            name: "last_valid_index_settled_dag_join",
            reference: 2,
            state: &[1, 0, 2],
            expected: Ok((2, false)),
        },
        ValuePacketStepSpecAnchorCase {
            name: "mid_table_unvisited_child_pushes",
            reference: 1,
            state: &[1, 0, 2, 0],
            expected: Ok((1, true)),
        },
        ValuePacketStepSpecAnchorCase {
            name: "mid_table_gray_ancestor_cycle",
            reference: 1,
            state: &[2, 1, 0, 2],
            expected: Err(VALUE_PACKET_STEP_CYCLE),
        },
        ValuePacketStepSpecAnchorCase {
            name: "high_u32_out_of_bounds_rejected",
            reference: 1_000_000,
            state: &[0, 0, 0, 0],
            expected: Err(VALUE_PACKET_STEP_INVALID_REFERENCE),
        },
    ];

    struct WaitGraphPolicySpecAnchorCase {
        name: &'static str,
        target_policy: u8,
        same_domain: bool,
        target_reaches_origin: bool,
        expected: bool,
    }

    const WAIT_GRAPH_POLICY_SPEC_ANCHOR_CASES: &[WaitGraphPolicySpecAnchorCase] = &[
        WaitGraphPolicySpecAnchorCase {
            name: "reentrant_distinct_acyclic_admitted",
            target_policy: WAIT_POLICY_REENTRANT,
            same_domain: false,
            target_reaches_origin: false,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "reentrant_same_domain_admitted",
            target_policy: WAIT_POLICY_REENTRANT,
            same_domain: true,
            target_reaches_origin: false,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "reentrant_with_back_path_admitted",
            target_policy: WAIT_POLICY_REENTRANT,
            same_domain: false,
            target_reaches_origin: true,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "reentrant_self_and_back_path_admitted",
            target_policy: WAIT_POLICY_REENTRANT,
            same_domain: true,
            target_reaches_origin: true,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "serialized_distinct_acyclic_admitted",
            target_policy: WAIT_POLICY_SERIALIZED,
            same_domain: false,
            target_reaches_origin: false,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "serialized_same_domain_rejected",
            target_policy: WAIT_POLICY_SERIALIZED,
            same_domain: true,
            target_reaches_origin: false,
            expected: false,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "serialized_transitive_cycle_rejected",
            target_policy: WAIT_POLICY_SERIALIZED,
            same_domain: false,
            target_reaches_origin: true,
            expected: false,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "serialized_self_and_cycle_rejected",
            target_policy: WAIT_POLICY_SERIALIZED,
            same_domain: true,
            target_reaches_origin: true,
            expected: false,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "parking_distinct_acyclic_admitted",
            target_policy: WAIT_POLICY_SERIALIZED_PARKING,
            same_domain: false,
            target_reaches_origin: false,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "parking_cross_domain_callback_admitted",
            target_policy: WAIT_POLICY_SERIALIZED_PARKING,
            same_domain: false,
            target_reaches_origin: true,
            expected: true,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "parking_direct_self_reentry_rejected",
            target_policy: WAIT_POLICY_SERIALIZED_PARKING,
            same_domain: true,
            target_reaches_origin: false,
            expected: false,
        },
        WaitGraphPolicySpecAnchorCase {
            name: "unknown_policy_tag_fail_closed",
            target_policy: 99,
            same_domain: false,
            target_reaches_origin: false,
            expected: false,
        },
    ];

    #[test]
    fn verus_spec_anchor_tables_hold() {
        let mut failures = Vec::new();
        for case in VALUE_PACKET_STEP_SPEC_ANCHOR_CASES {
            let actual = validate_value_packet_step(case.reference, case.state);
            if actual != case.expected {
                failures.push(format!(
                    "value_packet_step `{}`: expected {:?}, got {:?}",
                    case.name, case.expected, actual
                ));
            }
        }
        for case in WAIT_GRAPH_POLICY_SPEC_ANCHOR_CASES {
            let actual = wait_graph_policy_admits_edge(
                case.target_policy,
                case.same_domain,
                case.target_reaches_origin,
            );
            if actual != case.expected {
                failures.push(format!(
                    "wait_graph_policy `{}`: expected {}, got {}",
                    case.name, case.expected, actual
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "spec anchor mismatches:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn portable_failure_status_discriminants_and_optional_field_perturbation() {
        let all = [
            (PortableFailureStatus::InvalidArg, 1_u8),
            (PortableFailureStatus::NotFound, 2),
            (PortableFailureStatus::PermissionDenied, 3),
            (PortableFailureStatus::Timeout, 4),
            (PortableFailureStatus::Cancelled, 5),
            (PortableFailureStatus::BackpressureFull, 6),
            (PortableFailureStatus::QuotaExceeded, 7),
            (PortableFailureStatus::Draining, 8),
            (PortableFailureStatus::Internal, 9),
            (PortableFailureStatus::AbiMismatch, 10),
            (PortableFailureStatus::Unavailable, 11),
            (PortableFailureStatus::CodecUnsupported, 12),
            (PortableFailureStatus::PolledAfterCompletion, 13),
            (PortableFailureStatus::CodecChanged, 14),
        ];
        let mut failures = Vec::new();
        let mut seen = BTreeSet::new();
        for (variant, raw) in all {
            if variant as u8 != raw || !seen.insert(raw) {
                failures.push(format!("unexpected discriminant for {variant:?}: {raw}"));
            }
            let without_status = PortableServiceFailure {
                code: "err".into(),
                message: "msg".into(),
                receipt: None,
                status: None,
            };
            let with_status = PortableServiceFailure {
                status: Some(variant),
                ..without_status.clone()
            };
            if without_status == with_status || with_status.status != Some(variant) {
                failures.push(format!("status perturbation failed for {variant:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    fn model_reaches(
        edges: &BTreeMap<usize, BTreeMap<usize, usize>>,
        from: usize,
        target: usize,
    ) -> bool {
        let mut stack = vec![from];
        let mut seen = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            if cur == target {
                return true;
            }
            if seen.insert(cur)
                && let Some(nexts) = edges.get(&cur)
            {
                for (&dst, &cnt) in nexts {
                    if cnt > 0 {
                        stack.push(dst);
                    }
                }
            }
        }
        false
    }

    #[test]
    fn wait_graph_admits_diamond_dag_rejects_three_node_cycle_and_matches_splitmix64_model() {
        let graph = Arc::new(PortableWaitGraph::default());
        let a = PortableExecutionDomain::serialized();
        let b = PortableExecutionDomain::reentrant();
        let c = PortableExecutionDomain::reentrant();
        let d = PortableExecutionDomain::serialized();

        // Diamond DAG: A -> B, A -> C, B -> D, C -> D (two distinct paths A => D, zero cycles).
        let ab1 = graph.reserve(&a, [b.clone()]).expect("A -> B #1");
        let ab2 = graph
            .reserve(&a, [b.clone()])
            .expect("A -> B #2 parallel sibling edge");
        let _ac = graph.reserve(&a, [c.clone()]).expect("A -> C");
        let _bd = graph.reserve(&b, [d.clone()]).expect("B -> D");
        let _cd = graph.reserve(&c, [d.clone()]).expect("C -> D diamond join");

        // Closing C -> A or D -> A while A reaches them must fail closed.
        assert!(graph.reserve(&c, [a.clone()]).is_err());
        assert!(graph.reserve(&d, [a.clone()]).is_err());

        // Dropping one parallel edge A -> B retains sibling ab2, so B -> A is still cyclic!
        drop(ab1);
        assert!(graph.reserve(&b, [a.clone()]).is_err());
        drop(ab2);
        // A still reaches D via A -> C -> D, so D -> A remains cyclic while B -> A is now acyclic!
        assert!(graph.reserve(&d, [a.clone()]).is_err());
        let ba = graph
            .reserve(&b, [a.clone()])
            .expect("B -> A after both A -> B edges drop");
        drop(ba);

        // SplitMix64 randomized multi-edge model parity across mixed domain policies.
        let model_graph = Arc::new(PortableWaitGraph::default());
        let domains = [
            PortableExecutionDomain::serialized(),
            PortableExecutionDomain::serialized(),
            PortableExecutionDomain::reentrant(),
            PortableExecutionDomain::reentrant(),
            PortableExecutionDomain::serialized_with_cross_domain_parking(),
            PortableExecutionDomain::reentrant(),
        ];
        let mut model_edges: BTreeMap<usize, BTreeMap<usize, usize>> = BTreeMap::new();
        let mut active: Vec<(usize, Vec<usize>, PortableWait)> = Vec::new();
        let mut rng = SplitMix64::new(0xC04D_1504_2026_0024);

        for step in 0..200 {
            if !active.is_empty() && (active.len() >= 18 || rng.next_range(3) == 0) {
                let idx = rng.next_range(active.len());
                let (orig, tgts, wait) = active.swap_remove(idx);
                drop(wait);
                for t in tgts {
                    let bucket = model_edges.get_mut(&orig).unwrap();
                    let cnt = bucket.get_mut(&t).unwrap();
                    *cnt -= 1;
                    if *cnt == 0 {
                        bucket.remove(&t);
                    }
                    if bucket.is_empty() {
                        model_edges.remove(&orig);
                    }
                }
                continue;
            }

            let orig_idx = rng.next_range(domains.len());
            let arity = rng.next_range(3);
            let mut raw_tgts = Vec::with_capacity(arity);
            for _ in 0..arity {
                raw_tgts.push(rng.next_range(domains.len()));
            }
            let target_domains = raw_tgts
                .iter()
                .map(|&i| domains[i].clone())
                .collect::<Vec<_>>();
            let mut dedup_indices = raw_tgts.clone();
            dedup_indices.sort_unstable_by_key(|&i| domains[i].id());
            dedup_indices.dedup_by_key(|i| domains[*i].id());

            let expected_ok = dedup_indices.iter().all(|&ti| {
                let same = domains[ti].id() == domains[orig_idx].id();
                let reaches = domains[ti].policy == PortableExecutionDomainPolicy::Serialized
                    && model_reaches(&model_edges, domains[ti].id(), domains[orig_idx].id());
                wait_graph_policy_admits_edge(domains[ti].policy.tag(), same, reaches)
            });

            match model_graph.reserve(&domains[orig_idx], target_domains) {
                Ok(wait) => {
                    assert!(expected_ok, "step {step}: unexpected admission");
                    let orig_id = domains[orig_idx].id();
                    let mut recorded_ids = Vec::new();
                    for ti in dedup_indices {
                        let tid = domains[ti].id();
                        *model_edges
                            .entry(orig_id)
                            .or_default()
                            .entry(tid)
                            .or_default() += 1;
                        recorded_ids.push(tid);
                    }
                    active.push((orig_id, recorded_ids, wait));
                }
                Err(()) => {
                    assert!(!expected_ok, "step {step}: unexpected rejection");
                }
            }
        }
        drop(active);
        assert!(model_graph.0.lock().is_empty());
    }
}
