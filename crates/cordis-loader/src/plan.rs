//! Immutable Loader plan construction and serialized source schema.
//!
//! A [`LoadPlanBuilder`] owns one plan lineage. Successful additions return
//! opaque [`EntryId`] correlations. [`LoadPlanBuilder::finish`] validates and
//! freezes the declarations into a cloneable [`LoadPlan`] without exposing
//! backing topology, navigation, or mutation.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[cfg(feature = "internal-api")]
use crate::handoff::FiberRollbackGuard;
use crate::handoff::LoadOutcomeHandoff;

struct Lineage;
struct Occurrence;

/// Opaque correlation identity for one declarative entry in one plan lineage.
///
/// Cloning preserves identity. IDs returned by one builder survive finish and
/// [`LoadPlan`] clones. Independently rebuilding equal source creates a fresh
/// lineage and unequal IDs. `EntryId` has no public constructor, number,
/// ordering, display, serialization, path, index, lookup, or control contract.
#[derive(Clone)]
pub struct EntryId {
    lineage: Arc<Lineage>,
    occurrence: Arc<Occurrence>,
}

impl EntryId {
    fn new(lineage: &Arc<Lineage>) -> Self {
        Self {
            lineage: Arc::clone(lineage),
            occurrence: Arc::new(Occurrence),
        }
    }

    fn belongs_to(&self, lineage: &Arc<Lineage>) -> bool {
        Arc::ptr_eq(&self.lineage, lineage)
    }
}

impl fmt::Debug for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EntryId(..)")
    }
}

impl PartialEq for EntryId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.lineage, &other.lineage)
            && Arc::ptr_eq(&self.occurrence, &other.occurrence)
    }
}
impl Eq for EntryId {}
impl Hash for EntryId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.lineage), state);
        std::ptr::hash(Arc::as_ptr(&self.occurrence), state);
    }
}

/// Mutable serialized source for one Plugin declaration.
///
/// `config` is required in the wire form. Unit configuration is JSON `null`.
/// Unknown fields are rejected: a misspelled declaration such as `disable` or
/// `isolated` would otherwise fall back to a default and change what executes.
///
/// The struct is `#[non_exhaustive]` so a serde-defaulted field can be added
/// without breaking Rust-constructed plans. Fields stay `pub` and assignable;
/// build a row with [`PluginEntry::new`] and then set what differs:
///
/// ```
/// use cordis_loader::PluginEntry;
///
/// let mut e = PluginEntry::new(serde_json::json!({ "port": 8080 }));
/// e.key = Some("server".into());
/// e.disabled = true;
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PluginEntry {
    /// Explicit Plugin resolution key, preferred over [`PluginEntry::name`].
    pub key: Option<String>,
    /// Optional human-readable name and resolve-key fallback.
    pub name: Option<String>,
    /// Required JSON source configuration.
    pub config: Value,
    /// Whether this Plugin declaration disables its execution subtree.
    #[serde(default)]
    pub disabled: bool,
    /// Declarative Service dependencies.
    #[serde(default)]
    pub inject: Vec<InjectEntry>,
    /// Declarative Service placement policy.
    #[serde(default)]
    pub isolate: Vec<IsolateEntry>,
}

impl PluginEntry {
    /// Create a row with the given source `config` and every other field at
    /// its wire default: no `key` or `name`, enabled, and empty `inject` and
    /// `isolate`.
    ///
    /// The result equals deserializing `{"config": <config>}`. Assign the
    /// public fields to override a default. Use JSON `null` for unit
    /// configuration.
    pub fn new(config: Value) -> Self {
        Self {
            key: None,
            name: None,
            config,
            disabled: false,
            inject: Vec::new(),
            isolate: Vec::new(),
        }
    }
}

/// Mutable serialized source for one structural sequencing group.
///
/// Unknown fields are rejected. The struct is `#[non_exhaustive]`; construct it
/// with [`EntryGroup::new`]. The `name` field stays `pub` and assignable.
///
/// ```
/// use cordis_loader::EntryGroup;
///
/// let mut g = EntryGroup::new("workers");
/// g.name = "renamed".into();
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct EntryGroup {
    /// Human-readable source-only group name.
    ///
    /// Groups are structural sequencing syntax. The name is accepted for
    /// configuration readability but is not retained in the frozen plan or
    /// surfaced in execution outcomes.
    pub name: String,
}

impl EntryGroup {
    /// Create a group row with the given source-only `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

/// One declarative Service dependency in a [`PluginEntry`].
///
/// Wire syntax is explicitly tagged as `required` or `configured` and does not
/// depend on Rust enum layout. Fields the tagged form does not define, such as
/// a `config` on `required`, are rejected.
#[derive(Debug, Clone, PartialEq)]
pub enum InjectEntry {
    /// Require a Service by semantic name.
    Required(String),
    /// Require a Service with JSON configuration for resolver preparation.
    Configured {
        /// Semantic Service name.
        service: String,
        /// JSON source configuration.
        config: Value,
    },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum InjectEntryRef<'a> {
    Required { service: &'a str },
    Configured { service: &'a str, config: &'a Value },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum InjectEntryWire {
    Required { service: String },
    Configured { service: String, config: Value },
}

impl Serialize for InjectEntry {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Required(service) => InjectEntryRef::Required { service }.serialize(serializer),
            Self::Configured { service, config } => {
                InjectEntryRef::Configured { service, config }.serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for InjectEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match InjectEntryWire::deserialize(deserializer)? {
            InjectEntryWire::Required { service } => Self::Required(service),
            InjectEntryWire::Configured { service, config } => Self::Configured { service, config },
        })
    }
}

impl InjectEntry {
    fn service(&self) -> &str {
        match self {
            Self::Required(service) | Self::Configured { service, .. } => service,
        }
    }
}

/// One declarative Service realm-selection row in a [`PluginEntry`].
///
/// Unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolateEntry {
    /// Semantic Service name whose placement this row selects.
    pub service: String,
    /// Loader-local realm policy interpreted independently for each execution.
    pub policy: RealmPolicy,
}

/// Loader-local declarative Service realm policy.
///
/// Wire syntax is explicitly tagged; shared labels rendezvous only within one
/// future plan execution and are never core realm identities. Fields that the
/// tagged variant does not define, such as a `label` on `private`, are rejected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", from = "RealmPolicyWire")]
#[non_exhaustive]
pub enum RealmPolicy {
    /// Select a fresh private realm when the plan is executed.
    Private,
    /// Rendezvous by label only within one future plan execution.
    Shared {
        /// Declarative per-execution rendezvous label.
        label: String,
    },
}

// Strict deserialization form. An internally tagged *unit* variant ignores
// `deny_unknown_fields`, so `Private` is an empty struct variant here; the
// public enum keeps its unit variant and unchanged serialization.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum RealmPolicyWire {
    Private {},
    Shared { label: String },
}

impl From<RealmPolicyWire> for RealmPolicy {
    fn from(wire: RealmPolicyWire) -> Self {
        match wire {
            RealmPolicyWire::Private {} => Self::Private,
            RealmPolicyWire::Shared { label } => Self::Shared { label },
        }
    }
}

/// Validation failure while constructing an immutable [`LoadPlan`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PlanError {
    /// A parent is not an already-admitted parent-capable entry in this lineage.
    #[error("parent {parent:?} is not an admitted entry in this plan lineage")]
    ForeignParent {
        /// Rejected parent correlation identity.
        parent: EntryId,
    },
    /// A Plugin declaration has neither a key nor a name fallback.
    #[error("entry {entry:?} has no resolve identity")]
    MissingResolveIdentity {
        /// Rejected declaration identity.
        entry: EntryId,
    },
    /// One Plugin declaration names the same injected Service more than once.
    #[error("entry {entry:?} declares injected service `{service}` more than once")]
    DuplicateInjectService {
        /// Rejected declaration identity.
        entry: EntryId,
        /// Duplicated semantic Service name.
        service: String,
    },
    /// One Plugin declaration names the same isolated Service more than once.
    #[error("entry {entry:?} declares isolated service `{service}` more than once")]
    DuplicateIsolateService {
        /// Rejected declaration identity.
        entry: EntryId,
        /// Duplicated semantic Service name.
        service: String,
    },
}

#[derive(Clone)]
enum PlanEntry {
    Plugin(PluginEntry),
    Group,
}

#[derive(Clone)]
struct PlanNode {
    id: EntryId,
    parent: Option<EntryId>,
    entry: PlanEntry,
}

/// Builder for one validated plan lineage.
///
/// Construction starts a fresh lineage. Every parent must identify an
/// already-admitted, parent-capable declaration from this exact builder. Each
/// add validates before admission and is failure-atomic.
pub struct LoadPlanBuilder {
    lineage: Arc<Lineage>,
    nodes: Vec<PlanNode>,
    parent_capable: HashSet<EntryId>,
}

impl Default for LoadPlanBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadPlanBuilder {
    /// Start a fresh empty plan lineage.
    pub fn new() -> Self {
        Self {
            lineage: Arc::new(Lineage),
            nodes: Vec::new(),
            parent_capable: HashSet::new(),
        }
    }

    /// Validate and admit one Plugin declaration.
    pub fn add_plugin(
        &mut self,
        parent: Option<&EntryId>,
        entry: PluginEntry,
    ) -> Result<EntryId, PlanError> {
        self.validate_parent(parent)?;
        let id = EntryId::new(&self.lineage);
        validate_plugin(&id, &entry)?;
        self.parent_capable.insert(id.clone());
        self.nodes.push(PlanNode {
            id: id.clone(),
            parent: parent.cloned(),
            entry: PlanEntry::Plugin(entry),
        });
        Ok(id)
    }

    /// Validate and admit one structural sequencing group.
    pub fn add_group(
        &mut self,
        parent: Option<&EntryId>,
        group: EntryGroup,
    ) -> Result<EntryId, PlanError> {
        self.validate_parent(parent)?;
        // Group names are source syntax; frozen group semantics are structural only.
        let _ = group;
        let id = EntryId::new(&self.lineage);
        self.parent_capable.insert(id.clone());
        self.nodes.push(PlanNode {
            id: id.clone(),
            parent: parent.cloned(),
            entry: PlanEntry::Group,
        });
        Ok(id)
    }

    /// Freeze the already-validated lineage and precompute execution order without renumbering IDs.
    pub fn finish(self) -> Result<LoadPlan, PlanError> {
        let execution_order = compute_execution_order(&self.nodes);
        Ok(LoadPlan {
            inner: Arc::new(LoadPlanInner {
                nodes: self.nodes,
                execution_order,
            }),
        })
    }

    fn validate_parent(&self, parent: Option<&EntryId>) -> Result<(), PlanError> {
        let Some(parent) = parent else {
            return Ok(());
        };
        if parent.belongs_to(&self.lineage) && self.parent_capable.contains(parent) {
            Ok(())
        } else {
            Err(PlanError::ForeignParent {
                parent: parent.clone(),
            })
        }
    }
}

/// One immutable, validated declarative Loader capability.
///
/// Cloning shares the same frozen plan lineage and preserves every `EntryId`.
/// Repeated execution preserves those correlations and semantic ordering while
/// realm identities, Fiber identities, Service publication occurrences, outcome
/// values, and FiberHandle ownership are created fresh for that execution. Structural
/// parentage is private sequencing input only: `LoadPlan` exposes no entry
/// iterator, children, arbitrary enablement query, path/index lookup, mutation,
/// patch, or removal API.
#[derive(Clone)]
pub struct LoadPlan {
    inner: Arc<LoadPlanInner>,
}

// Frozen backing topology remains private; execution consumes it without
// publishing navigation or storage representation.
struct LoadPlanInner {
    nodes: Vec<PlanNode>,
    execution_order: Box<[usize]>,
}

/// Ephemeral realm-label interpretation for one `LoadPlan::load` call.
///
/// Text labels terminate here in Loader. Every stored realm is allocated from
/// the execution's caller-supplied Context, so the table can rendezvous only
/// rows from this execution and can never become a cross-load/core interner.
struct RealmEnvironment {
    shared: HashMap<String, cordis_core::ServiceRealm>,
}

impl RealmEnvironment {
    fn new() -> Self {
        Self {
            shared: HashMap::new(),
        }
    }

    fn place(
        &mut self,
        ctx: &cordis_core::Context,
        declarations: &[IsolateEntry],
    ) -> cordis_core::Context {
        if declarations.is_empty() {
            return ctx.clone();
        }

        let mappings = declarations.iter().map(|declaration| {
            let realm = match &declaration.policy {
                RealmPolicy::Private => ctx.new_service_realm(),
                RealmPolicy::Shared { label } => self
                    .shared
                    .entry(label.clone())
                    .or_insert_with(|| ctx.new_service_realm())
                    .clone(),
            };
            (declaration.service.clone(), realm)
        });

        // Plan validation already rejects duplicate Service rows, and every realm
        // above was allocated from this exact Context's Runtime. Both public
        // RealmMappingError causes are therefore impossible at this private seam.
        ctx.with_service_realms(mappings).expect(
            "validated Loader isolate declarations use unique services and execution-local realms",
        )
    }
}

impl LoadPlan {
    /// Execute this plan while Loader retains the exact successful Core occurrences.
    ///
    /// The returned [`crate::ManagedLoad`] is the sole lifecycle owner. Its
    /// startup evidence deliberately contains no `FiberHandle` controls.
    #[cfg(feature = "internal-api")]
    pub async fn load_managed<R>(
        &self,
        ctx: &cordis_core::Context,
        resolver: &R,
    ) -> crate::ManagedLoad
    where
        R: crate::resolver::PluginResolver + ?Sized,
    {
        use crate::managed::{
            ManagedAdmissionBatch, ManagedAdmissionCandidate, ManagedAdmissionOutcome,
            ManagedHandoff,
        };
        use crate::{ManagedStartupEntry, ManagedStartupState};

        let mut handoff = ManagedHandoff::with_capacity(self.inner.nodes.len(), ctx.logger());
        let mut candidate_groups: Vec<(Option<EntryId>, Vec<ManagedAdmissionCandidate>)> =
            Vec::new();
        let mut disabled_by_entry = HashMap::<EntryId, EntryId>::new();
        let mut realms = RealmEnvironment::new();
        let mut startup = Vec::with_capacity(self.inner.nodes.len());

        for &index in self.execution_order() {
            let node = &self.inner.nodes[index];
            let inherited_disabled = node
                .parent
                .as_ref()
                .and_then(|parent| disabled_by_entry.get(parent))
                .cloned();
            let state = if let Some(disabled_ancestor) = inherited_disabled {
                disabled_by_entry.insert(node.id.clone(), disabled_ancestor);
                ManagedStartupState::Pruned
            } else {
                match &node.entry {
                    PlanEntry::Group => ManagedStartupState::Group,
                    PlanEntry::Plugin(entry) if entry.disabled => {
                        disabled_by_entry.insert(node.id.clone(), node.id.clone());
                        ManagedStartupState::Disabled
                    }
                    PlanEntry::Plugin(entry) => {
                        match crate::resolver::resolve_entry(entry, resolver) {
                            Err(failure) => ManagedStartupState::Failed {
                                diagnostic: failure.to_string(),
                            },
                            Ok(None) => ManagedStartupState::Failed {
                                diagnostic: "resolver did not recognize occurrence".into(),
                            },
                            Ok(Some(prepared)) => {
                                let placed = realms.place(ctx, &entry.isolate);
                                let parent = node.parent.clone();
                                if candidate_groups
                                    .last()
                                    .is_none_or(|(current, _)| *current != parent)
                                {
                                    candidate_groups.push((parent, Vec::new()));
                                }
                                candidate_groups
                                    .last_mut()
                                    .expect("candidate has a group")
                                    .1
                                    .push(ManagedAdmissionCandidate {
                                        id: node.id.clone(),
                                        entry: entry.clone(),
                                        context: placed,
                                        prepared,
                                    });
                                startup.push(None);
                                continue;
                            }
                        }
                    }
                }
            };
            startup.push(Some(ManagedStartupEntry {
                id: node.id.clone(),
                state,
            }));
        }

        let groups = candidate_groups.into_iter().map(|(_, rows)| rows).collect();
        let mut admissions = ManagedAdmissionBatch::admit_all(groups, ctx.logger()).await;
        for slot in startup.iter_mut().filter(|slot| slot.is_none()) {
            let ready = match admissions
                .front()
                .expect("each pending startup row has one admission outcome")
            {
                ManagedAdmissionOutcome::Ready { fiber, .. } => Some(fiber.clone().ready().await),
                ManagedAdmissionOutcome::Failed { .. } => None,
            };
            let admitted = admissions
                .pop_front()
                .expect("each pending startup row has one admission outcome");
            let ManagedAdmissionOutcome::Ready {
                id,
                entry,
                context,
                fiber,
            } = admitted
            else {
                let ManagedAdmissionOutcome::Failed { id, diagnostic } = admitted else {
                    unreachable!()
                };
                *slot = Some(ManagedStartupEntry {
                    id,
                    state: ManagedStartupState::Failed { diagnostic },
                });
                continue;
            };
            let mut fiber_guard = FiberRollbackGuard::new(ctx.logger());
            fiber_guard.push_fiber(fiber);
            let state = match ready.expect("ready outcome accompanies admitted Fiber") {
                Ok(cordis_core::FiberState::Active) => {
                    let fiber = fiber_guard
                        .into_single_fiber()
                        .expect("rollback guard owns the admitted fiber");
                    handoff.push_owned(id.clone(), entry, context, fiber);
                    ManagedStartupState::Active
                }
                Ok(cordis_core::FiberState::Pending) => {
                    let fiber = fiber_guard
                        .into_single_fiber()
                        .expect("rollback guard owns the admitted fiber");
                    handoff.push_owned(id.clone(), entry, context, fiber);
                    ManagedStartupState::Pending
                }
                Ok(state) => {
                    fiber_guard.rollback_async().await;
                    ManagedStartupState::Failed {
                        diagnostic: format!(
                            "Core occurrence settled as {state:?} during admission"
                        ),
                    }
                }
                Err(error) => {
                    fiber_guard.rollback_async().await;
                    ManagedStartupState::Failed {
                        diagnostic: error.to_string(),
                    }
                }
            };
            *slot = Some(ManagedStartupEntry { id, state });
        }
        for entry in startup {
            handoff.push_startup(entry.expect("every startup slot is classified"));
        }

        handoff.finish()
    }

    /// Asynchronously pre-resolves every non-disabled entry via
    /// [`crate::routing::UnifiedArtifactResolver::resolve_with_backends`] and executes
    /// [`Self::load_managed`] without blocking a worker thread.
    #[cfg(feature = "polyglot-routing")]
    pub async fn load_managed_with_backends(
        &self,
        ctx: &cordis_core::Context,
        resolver: &crate::routing::UnifiedArtifactResolver,
    ) -> crate::ManagedLoad {
        let pre = self.pre_resolve_with_backends(resolver).await;
        self.load_managed(ctx, &pre).await
    }

    /// Asynchronously pre-resolves every non-disabled entry via
    /// [`crate::routing::UnifiedArtifactResolver::resolve_with_backends`] and executes
    /// [`Self::load`] without blocking a worker thread.
    #[cfg(feature = "polyglot-routing")]
    pub async fn load_with_backends(
        &self,
        ctx: &cordis_core::Context,
        resolver: &crate::routing::UnifiedArtifactResolver,
    ) -> crate::outcome::LoadOutcome {
        let pre = self.pre_resolve_with_backends(resolver).await;
        self.load(ctx, &pre).await
    }

    #[cfg(feature = "polyglot-routing")]
    async fn pre_resolve_with_backends(
        &self,
        resolver: &crate::routing::UnifiedArtifactResolver,
    ) -> PreResolvedBackendMap {
        let mut results: HashMap<String, Result<Option<cordis_core::PreparedPlugin>, String>> =
            HashMap::new();
        let mut disabled_by_entry = HashMap::<EntryId, EntryId>::new();
        for &index in self.execution_order() {
            let node = &self.inner.nodes[index];
            let inherited_disabled = node
                .parent
                .as_ref()
                .and_then(|parent| disabled_by_entry.get(parent))
                .cloned();
            if let Some(disabled_ancestor) = inherited_disabled {
                disabled_by_entry.insert(node.id.clone(), disabled_ancestor);
                continue;
            }
            if let PlanEntry::Plugin(entry) = &node.entry {
                if entry.disabled {
                    disabled_by_entry.insert(node.id.clone(), node.id.clone());
                    continue;
                }
                let req = crate::resolver::PluginRequest::from_entry(entry);
                let key = req.resolve_key().to_owned();
                let res = resolver
                    .resolve_with_backends(req)
                    .await
                    .map_err(|err| err.to_string());
                results.insert(key, res);
            }
        }
        PreResolvedBackendMap {
            results: parking_lot::Mutex::new(results),
        }
    }

    /// Execute this frozen plan partially and return one semantic outcome per entry.
    ///
    /// Traversal is deterministic depth-first plan order: every parent precedes
    /// all descendants and siblings retain declaration order. Disabled Plugin
    /// ancestry is execution-local pruning only and never mutates the frozen plan;
    /// ordinary resolver or spawn failure affects only its own row.
    ///
    /// Each call creates one ephemeral Loader realm environment. `Private`
    /// declarations allocate fresh opaque core realms; equal `Shared` labels
    /// rendezvous only inside this call. Labels never enter core or survive into
    /// another execution, and structural parentage contributes no placement.
    /// Plan EntryIds/order remain stable while realms, Fibers, publications,
    /// outcomes, and FiberHandle ownership are execution-specific. Core owns each
    /// in-progress spawn through its FiberHandle handoff. After a successful spawn,
    /// Loader owns that FiberHandle until the complete outcome is returned; abandoning
    /// this future transfers all already-obtained FiberHandles to framework-owned,
    /// reverse-success-order attempt-all disposal. Each spawn runs inside this
    /// future, so while it is alive but no longer polled the entry being created
    /// does not advance and nothing is rolled back; see
    /// [`Context::spawn`](cordis_core::Context::spawn). Ordinary entry failure remains
    /// partial and never triggers rollback. Once this method returns, ownership is
    /// the caller's and dropping the delivered outcome or its FiberHandles is inert.
    pub async fn load<R>(
        &self,
        ctx: &cordis_core::Context,
        resolver: &R,
    ) -> crate::outcome::LoadOutcome
    where
        R: crate::resolver::PluginResolver + ?Sized,
    {
        use crate::outcome::{EntryOutcome, LoaderFailure};

        let mut handoff = LoadOutcomeHandoff::with_capacity(self.inner.nodes.len(), ctx.logger());
        let mut disabled_by_entry = HashMap::<EntryId, EntryId>::new();
        let mut realms = RealmEnvironment::new();

        for &index in self.execution_order() {
            let node = &self.inner.nodes[index];
            let inherited_disabled = node
                .parent
                .as_ref()
                .and_then(|parent| disabled_by_entry.get(parent))
                .cloned();

            let outcome = if let Some(disabled_ancestor) = inherited_disabled {
                disabled_by_entry.insert(node.id.clone(), disabled_ancestor.clone());
                EntryOutcome::Pruned {
                    id: node.id.clone(),
                    disabled_ancestor,
                }
            } else {
                match &node.entry {
                    PlanEntry::Group => EntryOutcome::Group {
                        id: node.id.clone(),
                    },
                    PlanEntry::Plugin(entry) if entry.disabled => {
                        disabled_by_entry.insert(node.id.clone(), node.id.clone());
                        EntryOutcome::Disabled {
                            id: node.id.clone(),
                        }
                    }
                    PlanEntry::Plugin(entry) => {
                        let resolve_key = entry
                            .key
                            .as_deref()
                            .or(entry.name.as_deref())
                            .expect("validated Plugin entries always carry a resolve identity")
                            .to_owned();
                        match crate::resolver::resolve_entry(entry, resolver) {
                            Err(failure) => EntryOutcome::Failed {
                                id: node.id.clone(),
                                resolve_key,
                                failure: LoaderFailure::Resolver(failure),
                            },
                            Ok(None) => EntryOutcome::Failed {
                                id: node.id.clone(),
                                resolve_key: resolve_key.clone(),
                                failure: LoaderFailure::UnresolvedKey { key: resolve_key },
                            },
                            Ok(Some(prepared)) => {
                                let placed = realms.place(ctx, &entry.isolate);
                                match placed.spawn(prepared).await {
                                    Ok(fiber_handle) => {
                                        if let Some(domain) = fiber_handle.executor_domain() {
                                            handoff.push_runtime_domain(domain);
                                        }
                                        EntryOutcome::Spawned {
                                            id: node.id.clone(),
                                            resolve_key,
                                            fiber_handle,
                                        }
                                    }
                                    Err(failure) => EntryOutcome::Failed {
                                        id: node.id.clone(),
                                        resolve_key,
                                        failure: LoaderFailure::Spawn(failure),
                                    },
                                }
                            }
                        }
                    }
                }
            };
            handoff.push(outcome);
        }

        debug_assert_eq!(handoff.len(), self.inner.nodes.len());
        handoff.finish()
    }

    /// Return precomputed semantic execution order without allocating.
    fn execution_order(&self) -> &[usize] {
        &self.inner.execution_order
    }
}

/// Compute semantic execution order without exposing or mutating topology.
///
/// Child vectors are populated by frozen declaration order. Traversal only
/// reads those vectors, so HashMap bucket order can never influence outcomes.
fn compute_execution_order(nodes: &[PlanNode]) -> Box<[usize]> {
    let mut roots = Vec::new();
    let mut children = HashMap::<EntryId, Vec<usize>>::new();

    for (index, node) in nodes.iter().enumerate() {
        if let Some(parent) = &node.parent {
            children.entry(parent.clone()).or_default().push(index);
        } else {
            roots.push(index);
        }
    }

    let mut order = Vec::with_capacity(nodes.len());
    let mut stack = roots.into_iter().rev().collect::<Vec<_>>();
    while let Some(index) = stack.pop() {
        order.push(index);
        if let Some(descendants) = children.get(&nodes[index].id) {
            stack.extend(descendants.iter().rev().copied());
        }
    }
    debug_assert_eq!(order.len(), nodes.len());
    order.into_boxed_slice()
}

fn validate_plugin(id: &EntryId, entry: &PluginEntry) -> Result<(), PlanError> {
    if entry.key.is_none() && entry.name.is_none() {
        return Err(PlanError::MissingResolveIdentity { entry: id.clone() });
    }

    let mut inject = HashSet::with_capacity(entry.inject.len());
    for declaration in &entry.inject {
        let service = declaration.service();
        if !inject.insert(service) {
            return Err(PlanError::DuplicateInjectService {
                entry: id.clone(),
                service: service.to_owned(),
            });
        }
    }

    let mut isolate = HashSet::with_capacity(entry.isolate.len());
    for declaration in &entry.isolate {
        if !isolate.insert(declaration.service.as_str()) {
            return Err(PlanError::DuplicateIsolateService {
                entry: id.clone(),
                service: declaration.service.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(key: &str) -> PluginEntry {
        PluginEntry {
            key: Some(key.to_owned()),
            name: None,
            config: Value::Null,
            disabled: false,
            inject: Vec::new(),
            isolate: Vec::new(),
        }
    }

    #[test]
    fn finish_retains_the_exact_admitted_identities() {
        let mut builder = LoadPlanBuilder::new();
        let root = builder
            .add_group(
                None,
                EntryGroup {
                    name: "root".into(),
                },
            )
            .unwrap();
        let child = builder.add_plugin(Some(&root), plugin("child")).unwrap();

        let plan = builder.finish().unwrap();
        assert!(plan.inner.nodes.iter().any(|node| node.id == root));
        assert!(plan.inner.nodes.iter().any(|node| node.id == child));

        let cloned = plan.clone();
        assert!(cloned.inner.nodes.iter().any(|node| node.id == root));
        assert!(cloned.inner.nodes.iter().any(|node| node.id == child));
    }

    #[test]
    fn thousand_node_plan_builds_and_exposes_precomputed_execution_order() {
        let mut builder = LoadPlanBuilder::default();
        let root = builder.add_plugin(None, plugin("root")).unwrap();
        for i in 1..1_024 {
            builder
                .add_plugin(Some(&root), plugin(&format!("child-{i}")))
                .unwrap();
        }

        let plan = builder.finish().unwrap();
        let order = plan.execution_order();
        assert_eq!(order.len(), 1_024);
        assert_eq!(order[0], 0);
        // Repeated reads return the exact precomputed slice pointer with zero heap allocation.
        assert_eq!(order.as_ptr(), plan.execution_order().as_ptr());
    }
}

#[cfg(feature = "polyglot-routing")]
struct PreResolvedBackendMap {
    results:
        parking_lot::Mutex<HashMap<String, Result<Option<cordis_core::PreparedPlugin>, String>>>,
}

#[cfg(feature = "polyglot-routing")]
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
struct PreResolvedBackendError(String);

#[cfg(feature = "polyglot-routing")]
impl crate::resolver::PluginResolver for PreResolvedBackendMap {
    type Error = PreResolvedBackendError;

    fn resolve(
        &self,
        request: crate::resolver::PluginRequest<'_>,
    ) -> Result<Option<cordis_core::PreparedPlugin>, Self::Error> {
        match self.results.lock().remove(request.resolve_key()) {
            Some(Ok(opt)) => Ok(opt),
            Some(Err(msg)) => Err(PreResolvedBackendError(msg)),
            None => Ok(None),
        }
    }
}
