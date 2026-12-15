//! Services — exact-contract, reactive dependency slots (mirrors `service.ts` +
//! `reflect.ts`).
//!
//! In cordis, services are values exposed on the context by name. The Rust
//! port makes the contract explicit: [`Service`] ties a native type to a
//! service name, while `ExecutorLocalContract` ties an opaque foreign value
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
#[cfg(any(all(test, feature = "experimental-foreign"), all(feature = "internal-api", feature = "experimental-foreign")))]
use parking_lot::Mutex;
use parking_lot::RwLock;
use std::any::Any;
use std::collections::HashMap;
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use std::future::Future;
use std::hash::{Hash, Hasher};
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use std::pin::Pin;
use std::sync::{Arc, Weak};

mod executor_local;
#[cfg(feature = "internal-api")]
pub use executor_local::*;
#[cfg(not(feature = "internal-api"))]
pub(crate) use executor_local::{ExecutorLocalContract, ServiceName};
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
mod portable_contract;
#[cfg(feature = "experimental-foreign")]
pub(crate) use portable_contract::{PortableWait, PortableWaitGraph};

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub use portable_contract::*;

#[cfg(test)]
struct VisiblePublishProbe {
    root: Weak<Root>,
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
struct PortableCompletionProbe {
    reached: Arc<tokio::sync::Semaphore>,
    resume: Arc<tokio::sync::Semaphore>,
    finished: Arc<tokio::sync::Semaphore>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableAdmissionPublishProbe {
    reached: Arc<std::sync::Barrier>,
    resume: Arc<std::sync::Barrier>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableResultProbe {
    reached: Arc<tokio::sync::Semaphore>,
    resume: Arc<tokio::sync::Semaphore>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
struct PortableCleanupProbe {
    reached: Arc<tokio::sync::Semaphore>,
    resume: Arc<tokio::sync::Semaphore>,
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
fn probe_portable_admission(store: &ServiceStore) {
    let probe = store.portable_probes.admission.lock().clone();
    if let Some(probe) = probe {
        probe.reached.wait();
        probe.resume.wait();
    }
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
async fn probe_portable_completion(store: &ServiceStore) {
    let probe = store.portable_probes.completion.lock().clone();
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

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
fn probe_portable_admission_publish(store: &ServiceStore) {
    let probe = store.portable_probes.admission_publish.lock().clone();
    if let Some(probe) = probe {
        probe.reached.wait();
        probe.resume.wait();
    }
}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
async fn probe_portable_result(store: &ServiceStore) {
    let probe = store.portable_probes.result.lock().clone();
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

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
async fn probe_portable_cleanup(store: &ServiceStore) {
    let probe = store.portable_probes.cleanup.lock().clone();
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

#[cfg(test)]
fn probe_visible_publish(root: &Arc<Root>, service: &'static str) {
    let probe = VISIBLE_PUBLISH_PROBE.lock().clone();
    if let Some(probe) =
        probe.filter(|probe| probe.service == service && probe.root.as_ptr() == Arc::as_ptr(root))
    {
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

    #[cfg(feature = "internal-api")]
    pub(crate) fn downgrade(&self) -> realm_projection::WeakServiceRealm {
        realm_projection::WeakServiceRealm {
            membership: Arc::downgrade(&self.membership),
            key: Arc::downgrade(&self.key),
        }
    }
}

#[cfg(feature = "internal-api")]
pub(crate) mod realm_projection {
    use super::{RealmKey, RealmMembership, ServiceRealm};

    /// A non-owning foreign projection of a Core Service realm.
    #[doc(hidden)]
    pub struct WeakServiceRealm {
        pub(super) membership: std::sync::Weak<RealmMembership>,
        pub(super) key: std::sync::Weak<RealmKey>,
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BindingMode {
    SingleLane,
    #[cfg_attr(not(feature = "internal-api"), allow(dead_code))]
    MultiLane,
}

/// Runtime-wide monotonic per-lane contract binding for one `ServiceName`.
///
/// Separate `SingleLane` publications of different lanes remain mutually
/// exclusive (`ContractMismatch`). A `MultiLane` publication binds all of its
/// lanes atomically into one `ServiceSlot` under one `ServiceOccurrenceId`, and
/// later `MultiLane` publications in other realms may monotonically bind
/// additional unoccupied lanes while enforcing exact equality on every already
/// bound lane.
#[derive(Clone, PartialEq, Eq)]
struct ServiceContractBinding {
    mode: BindingMode,
    native: Option<std::any::TypeId>,
    #[cfg(feature = "internal-api")]
    executor_local: Option<ExecutorLocalContract>,
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    portable: Option<PortableContract>,
}

impl ServiceContractBinding {
    fn is_compatible(&self, incoming: &Self) -> bool {
        if self.mode == BindingMode::SingleLane {
            return incoming.mode == BindingMode::SingleLane && *self == *incoming;
        }
        if let (Some(a), Some(b)) = (self.native, incoming.native)
            && a != b
        {
            return false;
        }
        #[cfg(feature = "internal-api")]
        if let (Some(a), Some(b)) = (&self.executor_local, &incoming.executor_local)
            && a != b
        {
            return false;
        }
        #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
        if let (Some(a), Some(b)) = (&self.portable, &incoming.portable)
            && a != b
        {
            return false;
        }
        if incoming.mode == BindingMode::SingleLane {
            if incoming.native.is_some() && self.native.is_none() {
                return false;
            }
            #[cfg(feature = "internal-api")]
            if incoming.executor_local.is_some() && self.executor_local.is_none() {
                return false;
            }
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            if incoming.portable.is_some() && self.portable.is_none() {
                return false;
            }
        }
        true
    }

    fn merge_from(&mut self, incoming: &Self) {
        if self.mode == BindingMode::MultiLane && incoming.mode == BindingMode::MultiLane {
            if self.native.is_none() {
                self.native = incoming.native;
            }
            #[cfg(feature = "internal-api")]
            if self.executor_local.is_none() {
                self.executor_local = incoming.executor_local.clone();
            }
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            if self.portable.is_none() {
                self.portable = incoming.portable.clone();
            }
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) struct PortableLaneSlot {
    pub(crate) contract: PortableContract,
    /// Opaque wire-codec bitmask; `cordis-core` does not interpret bits.
    pub(crate) codec_mask: u8,
    pub(crate) domain: PortableExecutionDomain,
    pub(crate) endpoint: Arc<dyn PortableServiceEndpoint>,
}

pub(crate) struct ServiceSlot {
    pub(crate) owner: Weak<Fiber>,
    #[cfg(feature = "internal-api")]
    #[allow(dead_code)]
    pub(crate) generation: crate::fiber::GenerationId,
    pub(crate) occurrence_id: ServiceOccurrenceId,
    pub(crate) native: Option<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>,
    #[cfg(feature = "internal-api")]
    pub(crate) executor_local: Option<Box<(ExecutorLocalContract, ExecutorLocalValue)>>,
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub(crate) portable: Option<Box<PortableLaneSlot>>,
}

impl ServiceSlot {
    fn binding(&self, mode: BindingMode) -> ServiceContractBinding {
        ServiceContractBinding {
            mode,
            native: self.native.as_ref().map(|(ty, _)| *ty),
            #[cfg(feature = "internal-api")]
            executor_local: self.executor_local.as_ref().map(|entry| entry.0.clone()),
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            portable: self
                .portable
                .as_ref()
                .map(|entry| entry.contract.clone()),
        }
    }
}

#[derive(Default)]
struct ServiceState {
    /// A Service name binds one contract (SingleLane or MultiLane) for the Runtime lifetime.
    contracts: HashMap<ServiceName, ServiceContractBinding>,
    /// Two-level map: `RealmKey -> (ServiceName -> ServiceSlot)`.
    /// `ServiceName: Borrow<str>` enables zero-allocation lookups by `(realm, name: &str)`.
    slots: HashMap<RealmKey, HashMap<ServiceName, ServiceSlot>>,
    /// Inverted index from Fiber allocation address (`Arc::as_ptr(&fiber) as usize`)
    /// to `(RealmKey, ServiceName)` pairs owned by that Fiber for O(k) teardown.
    slots_by_fiber: HashMap<usize, Vec<(RealmKey, ServiceName)>>,
}

impl ServiceState {
    fn get_slot(&self, key: RealmKey, name: &str) -> Option<&ServiceSlot> {
        self.slots.get(&key)?.get(name)
    }

    fn get_slot_mut(&mut self, key: RealmKey, name: &str) -> Option<&mut ServiceSlot> {
        self.slots.get_mut(&key)?.get_mut(name)
    }

    fn index_remove(&mut self, owner_ptr: usize, key: RealmKey, name: &str) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.slots_by_fiber.entry(owner_ptr)
        {
            let list = entry.get_mut();
            if let Some(pos) = list
                .iter()
                .position(|(k, n)| *k == key && n.as_str() == name)
            {
                list.swap_remove(pos);
            }
            if list.is_empty() {
                entry.remove();
            }
        }
    }

    fn index_insert(&mut self, owner_ptr: usize, key: RealmKey, name: ServiceName) {
        self.slots_by_fiber
            .entry(owner_ptr)
            .or_default()
            .push((key, name));
    }

    fn remove_slot(&mut self, key: RealmKey, name: &str) -> Option<ServiceSlot> {
        let removed = {
            let realm = self.slots.get_mut(&key)?;
            let removed = realm.remove(name)?;
            if realm.is_empty() {
                self.slots.remove(&key);
            }
            removed
        };
        let owner_ptr = removed.owner.as_ptr() as usize;
        self.index_remove(owner_ptr, key, name);
        Some(removed)
    }
}

#[derive(Debug, Clone, Copy)]
enum ServiceInstallRefusal {
    Duplicate,
    ContractMismatch,
}

type ServiceInstallSuccess = (Option<ServiceSlot>, Option<CommittedServiceDrift>);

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
    mode: BindingMode,
    slot: Option<ServiceSlot>,
    evicted: Option<ServiceSlot>,
    drift: Option<CommittedServiceDrift>,
    refusal: Option<ServiceInstallRefusal>,
}

impl crate::gated::PublishStep for ServiceSlotPublish<'_> {
    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        match self.store.install(
            self.root,
            self.owner,
            &mut self.slot,
            self.key,
            &self.name,
            self.mode,
        ) {
            Ok((evicted, drift)) => {
                self.evicted = evicted;
                self.drift = drift;
                Ok(())
            }
            Err(refusal) => {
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
#[cfg(all(test, feature = "experimental-foreign"))]
#[derive(Default)]
struct PortableTestProbes {
    admission: Mutex<Option<Arc<PortableAdmissionProbe>>>,
    admission_publish: Mutex<Option<Arc<PortableAdmissionPublishProbe>>>,
    completion: Mutex<Option<Arc<PortableCompletionProbe>>>,
    result: Mutex<Option<Arc<PortableResultProbe>>>,
    cleanup: Mutex<Option<Arc<PortableCleanupProbe>>>,
}

#[derive(Default)]
pub(crate) struct ServiceStore {
    state: RwLock<ServiceState>,
    #[cfg(all(test, feature = "experimental-foreign"))]
    portable_probes: PortableTestProbes,
}

pub(crate) enum ServiceDependencyResolution {
    Assigned(ServiceOccurrenceId),
    Missing,
    #[cfg_attr(not(feature = "internal-api"), allow(dead_code))]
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
        slot: &mut Option<ServiceSlot>,
        key: RealmKey,
        name: &ServiceName,
        mode: BindingMode,
    ) -> std::result::Result<ServiceInstallSuccess, ServiceInstallRefusal> {
        let mut state = self.state.write();
        let incoming_binding = slot.as_ref().expect("publish runs once").binding(mode);
        if let Some(existing_binding) = state.contracts.get(name.as_str())
            && !existing_binding.is_compatible(&incoming_binding)
        {
            return Err(ServiceInstallRefusal::ContractMismatch);
        }

        if let Some(existing) = state.get_slot(key, name.as_str())
            && existing
                .owner
                .upgrade()
                .is_some_and(|fiber| fiber.is_alive())
        {
            return Err(ServiceInstallRefusal::Duplicate);
        }

        // Visibility and its durable affected-set obligation are one semantic
        // commit (ADR 0031). Commit the revision before mutating the slot while
        // holding the ServiceStore write lock: target reconstruction cannot observe
        // the new slot until every pre-existing dependent already carries the
        // obligation. A dependent registered after this snapshot blocks on this
        // same lock in its initial target read and therefore sees the new slot.
        let drift = (owner.state() == crate::fiber::FiberState::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.as_str().to_owned(), key)]));

        if let Some(existing_binding) = state.contracts.get_mut(name.as_str()) {
            existing_binding.merge_from(&incoming_binding);
        } else {
            state.contracts.insert(name.clone(), incoming_binding);
        }

        let evicted = state
            .slots
            .entry(key)
            .or_default()
            .insert(
                name.clone(),
                slot.take()
                    .expect("validated slot remains owned by the publish step"),
            );

        // ABA cleanup: on every eviction (whether the old Fiber Arc was dropped
        // or is dead), remove its `(key, name)` entry from `slots_by_fiber`
        // BEFORE inserting the new owner's entry so heap-address reuse by a
        // future `Arc<Fiber>` can never inherit stale slot entries.
        if let Some(ref old_slot) = evicted {
            let old_owner_ptr = old_slot.owner.as_ptr() as usize;
            state.index_remove(old_owner_ptr, key, name.as_str());
        }
        let new_owner_ptr = Arc::as_ptr(owner) as usize;
        state.index_insert(new_owner_ptr, key, name.clone());

        Ok((evicted, drift))
    }

    fn visible(slot: &ServiceSlot) -> bool {
        slot.owner.upgrade().is_some_and(|fiber| {
            fiber.is_alive() && fiber.state() == crate::fiber::FiberState::Active
        })
    }

    pub(crate) fn dependency_resolution(
        &self,
        key: &RealmKey,
        name: &str,
        executor_local_contract: Option<&ExecutorLocalContract>,
    ) -> ServiceDependencyResolution {
        let state = self.state.read();
        let Some(bound_contract) = state.contracts.get(name) else {
            return ServiceDependencyResolution::Missing;
        };
        #[cfg(feature = "internal-api")]
        if let Some(contract) = executor_local_contract {
            if bound_contract.mode == BindingMode::SingleLane {
                if bound_contract.executor_local.as_ref() != Some(contract) {
                    return ServiceDependencyResolution::ContractMismatch;
                }
            } else if bound_contract
                .executor_local
                .as_ref()
                .is_some_and(|bound| bound != contract)
            {
                return ServiceDependencyResolution::ContractMismatch;
            }
        }
        #[cfg(not(feature = "internal-api"))]
        let _ = (bound_contract, executor_local_contract);

        let Some(slot) = state.get_slot(*key, name) else {
            return ServiceDependencyResolution::Missing;
        };
        #[cfg(feature = "internal-api")]
        if let Some(contract) = executor_local_contract {
            match slot.executor_local.as_deref() {
                Some((slot_contract, _)) if slot_contract == contract => {}
                Some(_) => return ServiceDependencyResolution::ContractMismatch,
                None => return ServiceDependencyResolution::Missing,
            }
        }
        if Self::visible(slot) {
            ServiceDependencyResolution::Assigned(slot.occurrence_id.clone())
        } else {
            ServiceDependencyResolution::Missing
        }
    }

    fn visible_value<S: Service>(
        &self,
        key: RealmKey,
    ) -> std::result::Result<Arc<S>, ServiceLookupError> {
        let value = {
            let state = self.state.read();
            let Some(binding) = state.contracts.get(S::NAME) else {
                return Err(ServiceLookupError::Unavailable { service: S::NAME });
            };
            let expected_ty = std::any::TypeId::of::<S>();
            if binding.mode == BindingMode::SingleLane {
                if binding.native != Some(expected_ty) {
                    return Err(ServiceLookupError::ContractMismatch { service: S::NAME });
                }
            } else if let Some(bound_ty) = binding.native {
                if bound_ty != expected_ty {
                    return Err(ServiceLookupError::ContractMismatch { service: S::NAME });
                }
            } else {
                return Err(ServiceLookupError::Unavailable { service: S::NAME });
            }
            let Some(slot) = state
                .get_slot(key, S::NAME)
                .filter(|slot| Self::visible(slot))
            else {
                return Err(ServiceLookupError::Unavailable { service: S::NAME });
            };
            match &slot.native {
                Some((ty, value)) if *ty == expected_ty => value.clone(),
                Some(_) => return Err(ServiceLookupError::ContractMismatch { service: S::NAME }),
                None => return Err(ServiceLookupError::Unavailable { service: S::NAME }),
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
        let state = self.state.read();
        if let Some(binding) = state.contracts.get(name.as_str()) {
            if binding.mode == BindingMode::SingleLane {
                if binding.executor_local.as_ref() != Some(contract) {
                    return Err(ExecutorLocalLookupError::ContractMismatch {
                        service: name.clone(),
                    });
                }
            } else if binding
                .executor_local
                .as_ref()
                .is_some_and(|bound| bound != contract)
            {
                return Err(ExecutorLocalLookupError::ContractMismatch {
                    service: name.clone(),
                });
            }
        }
        let Some(slot) = state
            .get_slot(key, name.as_str())
            .filter(|slot| Self::visible(slot) || Weak::ptr_eq(&slot.owner, consumer))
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
        if expected.is_some_and(|expected| slot.occurrence_id != *expected) {
            return Err(ExecutorLocalLookupError::StaleOccurrence {
                service: name.clone(),
            });
        }
        match slot.executor_local.as_deref() {
            Some((slot_contract, value)) if slot_contract == contract => {
                Ok((slot.occurrence_id.clone(), value.clone()))
            }
            Some(_) => Err(ExecutorLocalLookupError::ContractMismatch {
                service: name.clone(),
            }),
            None => Err(match expected {
                Some(_) => ExecutorLocalLookupError::StaleOccurrence {
                    service: name.clone(),
                },
                None => ExecutorLocalLookupError::Unavailable {
                    service: name.clone(),
                },
            }),
        }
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
        let state = self.state.read();
        if let Some(binding) = state.contracts.get(name.as_str()) {
            if binding.mode == BindingMode::SingleLane {
                if binding.portable.as_ref() != Some(contract) {
                    return Err(PortableServiceError::ContractMismatch {
                        service: name.clone(),
                    });
                }
            } else if binding
                .portable
                .as_ref()
                .is_some_and(|bound| bound != contract)
            {
                return Err(PortableServiceError::ContractMismatch {
                    service: name.clone(),
                });
            }
        }
        let Some(slot) = state.get_slot(key, name.as_str()).filter(|slot| {
            Self::visible(slot) || Weak::ptr_eq(&slot.owner, &Arc::downgrade(&consumer))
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
        if expected.is_some_and(|expected| slot.occurrence_id != *expected) {
            return Err(PortableServiceError::StaleOccurrence {
                service: name.clone(),
            });
        }
        let Some(portable) = slot.portable.as_deref() else {
            return Err(match expected {
                Some(_) => PortableServiceError::StaleOccurrence {
                    service: name.clone(),
                },
                None => PortableServiceError::Unavailable {
                    service: name.clone(),
                },
            });
        };
        if portable.contract != *contract {
            return Err(PortableServiceError::ContractMismatch {
                service: name.clone(),
            });
        }
        Ok((
            slot.occurrence_id.clone(),
            PortableAdmissionTarget {
                provider: slot.owner.clone(),
                provider_generation: slot.generation.clone(),
                domain: portable.domain.clone(),
                endpoint: portable.endpoint.clone(),
                codec_mask: portable.codec_mask,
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
        let mut state = self.state.write();
        if let Some(binding) = state.contracts.get(name.as_str()) {
            if binding.mode == BindingMode::SingleLane {
                if binding.executor_local.as_ref() != Some(contract) {
                    return Err(ExecutorLocalSetError::ContractMismatch {
                        service: name.clone(),
                    });
                }
            } else if binding
                .executor_local
                .as_ref()
                .is_some_and(|bound| bound != contract)
            {
                return Err(ExecutorLocalSetError::ContractMismatch {
                    service: name.clone(),
                });
            }
        }
        let Some(slot) = state.get_slot_mut(key, name.as_str()) else {
            return Err(ExecutorLocalSetError::Unavailable {
                service: name.clone(),
            });
        };
        if !Weak::ptr_eq(&slot.owner, &Arc::downgrade(owner)) {
            return Err(ExecutorLocalSetError::ForeignProvider {
                service: name.clone(),
            });
        }
        let Some((slot_contract, current)) = slot.executor_local.as_deref_mut() else {
            return Err(ExecutorLocalSetError::ContractMismatch {
                service: name.clone(),
            });
        };
        if slot_contract != contract {
            return Err(ExecutorLocalSetError::ContractMismatch {
                service: name.clone(),
            });
        }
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
            .read()
            .get_slot(key, name.as_str())
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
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
        let mut state = self.state.write();
        if !state
            .get_slot(key, name.as_str())
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(ExecutorLocalControlError::StaleOccurrence {
                service: name.clone(),
            });
        }
        let drift = (owner.state() == crate::fiber::FiberState::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.as_str().to_owned(), key)]));
        let removed = state
            .remove_slot(key, name.as_str())
            .expect("verified slot exists under write lock");
        Ok((removed, drift))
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
        if !self
            .state
            .read()
            .get_slot(key, name)
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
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
        let mut state = self.state.write();
        let Some(slot) = state.get_slot_mut(key, name) else {
            return Err((
                ServiceControlError::StalePublication { service: name },
                value,
            ));
        };
        if slot.occurrence_id != *occurrence {
            return Err((
                ServiceControlError::StalePublication { service: name },
                value,
            ));
        }
        let Some((_, current)) = slot.native.as_mut() else {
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
        if !self
            .state
            .read()
            .get_slot(key, name)
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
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
        let mut state = self.state.write();
        if !state
            .get_slot(key, name)
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(ServiceControlError::StalePublication { service: name });
        }
        let drift = (owner_state == crate::fiber::FiberState::Active).then(|| {
            // Commit before removing the visible slot while the ServiceStore
            // write lock excludes target reconstruction. This closes the same
            // publication-to-revision window as active late publication.
            CommittedServiceDrift::commit(root, &[(name.to_owned(), key)])
        });
        let removed = state
            .remove_slot(key, name)
            .expect("verified slot exists under write lock");
        Ok((removed, drift))
    }

    #[cfg(feature = "internal-api")]
    #[allow(clippy::too_many_arguments)]
    fn set_multi_lane(
        &self,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        generation: Option<&crate::fiber::GenerationId>,
        native: Option<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>,
        executor_local: Option<(ExecutorLocalContract, ExecutorLocalValue)>,
        #[cfg(feature = "experimental-foreign")] portable: Option<PortableLaneSlot>,
    ) -> std::result::Result<ReplacedLanes, (MultiLaneSetError, ReplacedLanes)> {
        let mut incoming = ReplacedLanes {
            native,
            executor_local: executor_local.map(Box::new),
            #[cfg(feature = "experimental-foreign")]
            portable: portable.map(Box::new),
        };
        if !self
            .state
            .read()
            .get_slot(key, name.as_str())
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err((
                MultiLaneSetError::StalePublication {
                    service: name.clone(),
                },
                incoming,
            ));
        }
        let Some(fiber) = owner.upgrade() else {
            return Err((
                MultiLaneSetError::MutationClosed {
                    service: name.clone(),
                },
                incoming,
            ));
        };
        let _gate = fiber.service_mutation_gate.lock();
        let admitted = match generation {
            Some(gen_id) => fiber.admits_generation_while_gated(gen_id),
            None => fiber.assert_can_register().is_ok(),
        };
        if !admitted {
            return Err((
                MultiLaneSetError::MutationClosed {
                    service: name.clone(),
                },
                incoming,
            ));
        }
        let mut state = self.state.write();
        let incoming_binding = ServiceContractBinding {
            mode: BindingMode::MultiLane,
            native: incoming.native.as_ref().map(|(ty, _)| *ty),
            executor_local: incoming.executor_local.as_ref().map(|entry| entry.0.clone()),
            #[cfg(feature = "experimental-foreign")]
            portable: incoming
                .portable
                .as_ref()
                .map(|entry| entry.contract.clone()),
        };
        if let Some(bound) = state.contracts.get(name.as_str())
            && !bound.is_compatible(&incoming_binding)
        {
            return Err((
                MultiLaneSetError::ContractMismatch {
                    service: name.clone(),
                },
                incoming,
            ));
        }
        let Some(slot) = state.get_slot_mut(key, name.as_str()) else {
            return Err((
                MultiLaneSetError::StalePublication {
                    service: name.clone(),
                },
                incoming,
            ));
        };
        if slot.occurrence_id != *occurrence {
            return Err((
                MultiLaneSetError::StalePublication {
                    service: name.clone(),
                },
                incoming,
            ));
        }
        // Atomically update all provided lanes under the single write lock so
        // concurrent readers never observe divergent values across lanes.
        let mut replaced = ReplacedLanes::default();
        if let Some(new_native) = incoming.native.take() {
            replaced.native = slot.native.replace(new_native);
        }
        if let Some(new_el) = incoming.executor_local.take() {
            replaced.executor_local = slot.executor_local.replace(new_el);
        }
        #[cfg(feature = "experimental-foreign")]
        if let Some(new_portable) = incoming.portable.take() {
            replaced.portable = slot.portable.replace(new_portable);
        }
        if let Some(bound) = state.contracts.get_mut(name.as_str()) {
            bound.merge_from(&incoming_binding);
        }
        Ok(replaced)
    }

    #[cfg(feature = "internal-api")]
    fn remove_multi_lane(
        &self,
        root: &Root,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        generation: Option<&crate::fiber::GenerationId>,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), MultiLaneControlError>
    {
        if !self
            .state
            .read()
            .get_slot(key, name.as_str())
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(MultiLaneControlError::StalePublication {
                service: name.clone(),
            });
        }
        let Some(fiber) = owner.upgrade() else {
            return Err(MultiLaneControlError::MutationClosed {
                service: name.clone(),
            });
        };
        let _gate = fiber.service_mutation_gate.lock();
        let admitted = match generation {
            Some(gen_id) => fiber.admits_generation_while_gated(gen_id),
            None => fiber.assert_can_register().is_ok(),
        };
        if !admitted {
            return Err(MultiLaneControlError::MutationClosed {
                service: name.clone(),
            });
        }
        let owner_state = fiber.state();
        let mut state = self.state.write();
        if !state
            .get_slot(key, name.as_str())
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(MultiLaneControlError::StalePublication {
                service: name.clone(),
            });
        }
        let drift = (owner_state == crate::fiber::FiberState::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.as_str().to_owned(), key)]));
        let removed = state
            .remove_slot(key, name.as_str())
            .expect("verified slot exists under write lock");
        Ok((removed, drift))
    }

    fn withdraw_exact_name(
        &self,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
    ) {
        let removed = {
            let mut state = self.state.write();
            if state
                .get_slot(key, name.as_str())
                .is_some_and(|slot| slot.occurrence_id == *occurrence)
            {
                state.remove_slot(key, name.as_str())
            } else {
                None
            }
        };
        // The slot contains an Arc<S>; destroy it only after bookkeeping
        // synchronization is released.
        drop(removed);
    }

    /// Exact occupied slots owned by `fiber`. O(k) via the `slots_by_fiber`
    /// inverted index.
    pub(crate) fn slots_owned_by(&self, fiber: &Arc<Fiber>) -> Vec<(String, RealmKey)> {
        let state = self.state.read();
        let owner_ptr = Arc::as_ptr(fiber) as usize;
        let owner_weak = Arc::downgrade(fiber);
        let Some(entries) = state.slots_by_fiber.get(&owner_ptr) else {
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|(key, name)| {
                let slot = state.get_slot(*key, name.as_str())?;
                Weak::ptr_eq(&slot.owner, &owner_weak).then(|| (name.as_str().to_owned(), *key))
            })
            .collect()
    }

    /// Publish an Active-visibility lifecycle boundary together with the
    /// complete dependent recheck obligation in one ServiceStore critical
    /// section (ADR 0031). Target reconstruction takes a read lock on this
    /// same `RwLock`, so acquiring the write lock here ensures it cannot
    /// observe the new provider state before pre-existing dependents carry
    /// the matching durable revision.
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

        let state = self.state.write();
        let owner_ptr = Arc::as_ptr(fiber) as usize;
        let owner_weak = Arc::downgrade(fiber);
        let visibility = state
            .slots_by_fiber
            .get(&owner_ptr)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(key, name)| {
                        let slot = state.get_slot(*key, name.as_str())?;
                        Weak::ptr_eq(&slot.owner, &owner_weak).then(|| {
                            ServiceVisibilityOccurrence {
                                service: name.as_str().to_owned(),
                                realm: *key,
                                occurrence: slot.occurrence_id.clone(),
                                #[cfg(feature = "experimental-foreign")]
                                portable: slot
                                    .portable
                                    .as_ref()
                                    .map(|lane| (lane.contract.clone(), lane.codec_mask)),
                            }
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let drift = (!visibility.is_empty()).then(|| {
            let edges = visibility
                .iter()
                .map(|slot| (slot.service.clone(), slot.realm))
                .collect::<Vec<_>>();
            CommittedServiceDrift::commit(root, &edges)
        });

        // Revision first, visibility second, under the write lock that target
        // readers also synchronize against. A holder that already read the old
        // target will observe the new revision and retry; a holder retrying
        // after that observation blocks here until the new provider state is visible.
        fiber.set_state(next);
        drop(state);
        (visibility, drift)
    }

    pub(crate) fn snapshot_occurrences(&self) -> Vec<ServiceOccurrenceSnapshot> {
        let state = self.state.read();
        state
            .slots
            .iter()
            .flat_map(|(realm, realm_slots)| {
                realm_slots.iter().filter_map(move |(service, slot)| {
                    let fiber = slot.owner.upgrade()?;
                    let fiber_state = fiber.state();
                    // Current publication truth follows the same generation gate as
                    // mutation/registration. A restart/dispose closes that gate
                    // synchronously before the later Unloading publication, so an
                    // Active-looking physical row can already be stale.
                    let current = fiber.assert_can_register().is_ok();
                    current.then(|| ServiceOccurrenceSnapshot {
                        id: slot.occurrence_id.clone(),
                        service: service.as_str().to_owned(),
                        realm: *realm,
                        provider: fiber.id().clone(),
                        visible: fiber_state == crate::fiber::FiberState::Active,
                        #[cfg(feature = "experimental-foreign")]
                        portable: slot
                            .portable
                            .as_ref()
                            .map(|lane| (lane.contract.clone(), lane.codec_mask)),
                    })
                })
            })
            .collect()
    }
}

#[cfg(feature = "internal-api")]
#[derive(Default)]
struct ReplacedLanes {
    native: Option<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>,
    executor_local: Option<Box<(ExecutorLocalContract, ExecutorLocalValue)>>,
    #[cfg(feature = "experimental-foreign")]
    portable: Option<Box<PortableLaneSlot>>,
}

pub(crate) struct ServiceVisibilityOccurrence {
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) occurrence: ServiceOccurrenceId,
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable: Option<(PortableContract, u8)>,
}

pub(crate) struct ServiceOccurrenceSnapshot {
    pub(crate) id: ServiceOccurrenceId,
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) provider: crate::fiber::FiberId,
    pub(crate) visible: bool,
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable: Option<(PortableContract, u8)>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PortableAdmissionTarget {
    provider: Weak<Fiber>,
    provider_generation: crate::fiber::GenerationId,
    domain: PortableExecutionDomain,
    endpoint: Arc<dyn PortableServiceEndpoint>,
    codec_mask: u8,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum PortableInvocationSlot {
    Pending,
    Running(tokio::task::JoinHandle<()>),
    Done,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PortableInvocationRetirement {
    owner: Arc<Fiber>,
    token: crate::effect::DisposableToken,
    completion: crate::effect::EffectCleanupReceipt,
    settled: Option<tokio::sync::oneshot::Receiver<()>>,
    started: bool,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableInvocationRetirement {
    async fn finish(mut self) {
        self.started = true;
        let completion = self.completion.clone();
        let replacement = crate::effect::normalized_async_cleanup(move || async move {
            completion.wait().await;
        });
        let replacement_receipt = replacement.completion_receipt();
        let receipt = if let Ok(cleanup) = self.owner.replace_disposable(self.token, replacement) {
            let owner = self.owner.clone();
            let token = self.token;
            crate::effect::detach_cleanup(async move {
                let failure = crate::effect::execute_cleanup(cleanup).await.finish().await;
                debug_assert!(failure.is_none(), "portable callback cleanup is infallible");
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
            });
            // The provider drain may have claimed the replacement itself.
            replacement_receipt
        } else {
            self.completion.clone()
        };
        receipt.wait().await;
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Drop for PortableInvocationRetirement {
    fn drop(&mut self) {
        if !self.started
            && let Some(settled) = self.settled.take()
        {
            let retirement = Self {
                owner: self.owner.clone(),
                token: self.token,
                completion: self.completion.clone(),
                settled: None,
                started: false,
            };
            // Caller cancellation abandons the result. Only provider teardown
            // may stop a callback that still owns admitted work.
            crate::effect::detach_cleanup(async move {
                let _ = settled.await;
                retirement.finish().await;
            });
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
    claim_refused: bool,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl crate::gated::PublishStep for PortableInvocationAdmission<'_> {
    fn publish(&mut self) -> Result<(), crate::gated::PublishRefused> {
        #[cfg(test)]
        probe_portable_admission_publish(self.store);
        let state = self.store.state.read();
        let slot = state
            .get_slot(self.key, self.name.as_str())
            .filter(|slot| {
                (ServiceStore::visible(slot)
                    || Weak::ptr_eq(&slot.owner, &Arc::downgrade(self.consumer)))
                    && slot.occurrence_id == *self.occurrence
                    && slot.generation == *self.provider_generation
            })
            .ok_or(crate::gated::PublishRefused)?;
        let Some(portable) = slot.portable.as_deref() else {
            return Err(crate::gated::PublishRefused);
        };
        if portable.contract != *self.contract {
            return Err(crate::gated::PublishRefused);
        }
        if let Some(claims) = self.claims
            && claims.publish_claims().is_err()
        {
            self.claim_refused = true;
            return Err(crate::gated::PublishRefused);
        }
        self.endpoint = Some(portable.endpoint.clone());
        Ok(())
    }

    fn commit_owner_tokens(&mut self, tokens: &[crate::effect::DisposableToken]) {
        if let Some(claims) = self.claims {
            claims.commit_stream_owner_tokens(tokens);
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct GuardedFrameFuture {
    fut: PortableFrameFuture,
    _wait: PortableWait,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
fn drop_guarded_frame_future(fut: GuardedFrameFuture) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        drop(fut);
    })) {
        let diagnostic =
            crate::contained::consume_panic_payload(payload, "non-string panic payload");
        crate::contained::report_text(
            None,
            format!("cordis: portable Service callback drop panicked: {diagnostic}"),
        );
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum CallSlot {
    Idle {
        fut: GuardedFrameFuture,
        waker: Option<std::task::Waker>,
    },
    Polling,
    Done,
    Aborted,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct InlineCallState {
    slot: Mutex<CallSlot>,
    poll_finished: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl InlineCallState {
    fn new_polling() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(CallSlot::Polling),
            poll_finished: Mutex::new(None),
        })
    }

    fn notify_poll_finished(&self) {
        let notify = self.poll_finished.lock().clone();
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum InlineCallFuture {
    Ready(Option<PortableFrameResult>),
    Active {
        state: Arc<InlineCallState>,
        provider: Arc<Fiber>,
        token: crate::effect::DisposableToken,
        completion: crate::effect::EffectCleanupReceipt,
        service_name: ServiceName,
        detached: bool,
    },
    WaitingCompletion {
        wait_fut: Pin<Box<dyn Future<Output = ()> + Send>>,
        result: Option<PortableFrameResult>,
    },
    Spawned(Pin<Box<dyn Future<Output = PortableFrameResult> + Send>>),
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Future for InlineCallFuture {
    type Output = PortableFrameResult;

    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            match this {
                Self::Ready(res) => {
                    return std::task::Poll::Ready(
                        res.take().expect("InlineCallFuture polled after completion"),
                    );
                }
                Self::WaitingCompletion { wait_fut, result } => {
                    match wait_fut.as_mut().poll(cx) {
                        std::task::Poll::Pending => return std::task::Poll::Pending,
                        std::task::Poll::Ready(()) => {
                            let res = result
                                .take()
                                .expect("InlineCallFuture polled after completion");
                            *this = Self::Ready(None);
                            return std::task::Poll::Ready(res);
                        }
                    }
                }
                Self::Spawned(fut) => return fut.as_mut().poll(cx),
                Self::Active {
                    state,
                    provider,
                    token,
                    completion,
                    service_name,
                    ..
                } => {
                    let mut fut = {
                        let mut slot = state.slot.lock();
                        match std::mem::replace(&mut *slot, CallSlot::Polling) {
                            CallSlot::Idle { fut, .. } => fut,
                            CallSlot::Aborted => {
                                *slot = CallSlot::Aborted;
                                drop(slot);
                                let wait_fut = Box::pin(completion.clone().wait());
                                let err = Err(PortableServiceError::StaleOccurrence {
                                    service: service_name.clone(),
                                });
                                *this = Self::WaitingCompletion {
                                    wait_fut,
                                    result: Some(err),
                                };
                                continue;
                            }
                            CallSlot::Done => {
                                *slot = CallSlot::Done;
                                unreachable!("Active InlineCallFuture observed Done slot");
                            }
                            CallSlot::Polling => {
                                unreachable!("Active InlineCallFuture polled re-entrantly");
                            }
                        }
                    };

                    // Poll inline on the caller's task stack without holding `slot` lock.
                    let poll_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        fut.fut.as_mut().poll(cx)
                    }));

                    if let Ok(std::task::Poll::Pending) = poll_result {
                        let mut slot = state.slot.lock();
                        match *slot {
                            CallSlot::Polling => {
                                *slot = CallSlot::Idle {
                                    fut,
                                    waker: Some(cx.waker().clone()),
                                };
                                return std::task::Poll::Pending;
                            }
                            CallSlot::Aborted => {
                                drop(slot);
                                // Drop `fut` (and `_wait`) strictly before transitioning
                                // `Aborted -> Done` and signaling `poll_finished`.
                                drop_guarded_frame_future(fut);
                                {
                                    let mut slot = state.slot.lock();
                                    *slot = CallSlot::Done;
                                }
                                state.notify_poll_finished();
                                let wait_fut = Box::pin(completion.clone().wait());
                                let err = Err(PortableServiceError::StaleOccurrence {
                                    service: service_name.clone(),
                                });
                                *this = Self::WaitingCompletion {
                                    wait_fut,
                                    result: Some(err),
                                };
                                continue;
                            }
                            CallSlot::Idle { .. } | CallSlot::Done => {
                                unreachable!("unexpected CallSlot state after Pending poll");
                            }
                        }
                    }

                    let res: PortableFrameResult = match poll_result {
                        Ok(std::task::Poll::Ready(Ok(frame))) => Ok(frame),
                        Ok(std::task::Poll::Ready(Err(failure))) => {
                            Err(PortableServiceError::from(failure))
                        }
                        Err(payload) => Err(PortableServiceError::ProviderPanicked {
                            diagnostic: crate::contained::consume_panic_payload(
                                payload,
                                "non-string panic payload",
                            ),
                        }),
                        Ok(std::task::Poll::Pending) => unreachable!(),
                    };

                    // Always drop `fut` (and `_wait`) inside `catch_unwind` strictly
                    // before transitioning `Polling | Aborted -> Done` and waking
                    // any racing provider `dispose()`.
                    drop_guarded_frame_future(fut);
                    let was_aborted = {
                        let mut slot = state.slot.lock();
                        matches!(
                            std::mem::replace(&mut *slot, CallSlot::Done),
                            CallSlot::Aborted
                        )
                    };
                    if was_aborted {
                        state.notify_poll_finished();
                    }

                    if let Some(cleanup) = provider.remove_disposable(*token) {
                        drop(cleanup);
                        *this = Self::Ready(None);
                        return std::task::Poll::Ready(res);
                    }

                    // Rare race: provider drain already claimed the disposable token.
                    let wait_fut = Box::pin(completion.clone().wait());
                    *this = Self::WaitingCompletion {
                        wait_fut,
                        result: Some(res),
                    };
                }
            }
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Drop for InlineCallFuture {
    fn drop(&mut self) {
        if let Self::Active {
            detached, state, ..
        } = self
            && !*detached
            && !matches!(*state.slot.lock(), CallSlot::Aborted | CallSlot::Done)
        {
            *detached = true;
            let moved = std::mem::replace(self, Self::Ready(None));
            // Caller cancellation abandons only the result; never drop an
            // admitted provider future inline. Detach onto Cordis's completion
            // runtime so the provider future finishes naturally or is stopped
            // by provider teardown.
            crate::effect::detach_cleanup(async move {
                let _ = moved.await;
            });
        }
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
    codec_mask: u8,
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

    /// Opaque wire-codec bitmask advertised by the provider's portable lane.
    ///
    /// `cordis-core` does not interpret individual bits and never exposes codec
    /// metadata on public `RuntimeObservation::ServiceVisibility`.
    #[doc(hidden)]
    pub fn codec_mask(&self) -> u8 {
        self.codec_mask
    }

    /// Validate the request, invoke the exact current provider callback, and validate the response.
    pub async fn invoke(&self, request: ValuePacket) -> Result<ValuePacket, PortableServiceError> {
        self.invoke_call(crate::capability::PortableCallEnvelope::new(request))
            .await
            .map_err(|failure| failure.error)
    }

    /// Invoke the exact retained provider occurrence with a flat wire frame.
    ///
    /// Pure-value calls (`frame.transfer_count == 0`) run inline on the
    /// caller's task via an abortable `CallSlot` (zero `tokio::spawn`, zero
    /// `ValuePacket` tree validation). Calls with `frame.transfer_count > 0`
    /// use the spawned bilateral lifecycle path.
    pub fn invoke_frame(
        &self,
        frame: PortableWireFrame,
    ) -> impl Future<Output = PortableFrameResult> + Send + 'static + use<> {
        if frame.transfer_count > 0 {
            return self.invoke_frame_spawned(frame);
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
            Err(error) => return InlineCallFuture::Ready(Some(Err(error))),
        };
        let Some(provider) = target.provider.upgrade() else {
            return InlineCallFuture::Ready(Some(Err(PortableServiceError::StaleOccurrence {
                service: self.name.clone(),
            })));
        };
        let Some(consumer) = self.consumer.upgrade() else {
            return InlineCallFuture::Ready(Some(Err(PortableServiceError::StaleGeneration)));
        };
        let wait = match self
            .root
            .capabilities
            .wait_graph
            .reserve(&self.consumer_domain, [target.domain.clone()])
        {
            Ok(wait) => wait,
            Err(()) => {
                return InlineCallFuture::Ready(Some(Err(
                    PortableServiceError::ExecutionDomainReentryUnsupported {
                        service: self.name.clone(),
                    },
                )));
            }
        };

        // Initialize `CallSlot::Polling` BEFORE `push_gated_portable_call` so
        // any concurrent provider `dispose()` racing between admission and
        // `endpoint.invoke_frame(frame)` sees `Polling`, marks `Aborted`, and
        // blocks on `poll_finished` until `invoke_frame` finishes or unwinds.
        let state = InlineCallState::new_polling();
        let cleanup_state = state.clone();
        let cleanup = crate::effect::normalized_async_cleanup(move || async move {
            let notify = {
                let mut slot = cleanup_state.slot.lock();
                match std::mem::replace(&mut *slot, CallSlot::Aborted) {
                    CallSlot::Idle { fut, waker } => {
                        drop(slot);
                        // Drop `fut` (and its embedded `PortableWait`) inside
                        // `catch_unwind` FIRST, then wake any parked caller task.
                        drop_guarded_frame_future(fut);
                        if let Some(waker) = waker {
                            waker.wake();
                        }
                        return;
                    }
                    CallSlot::Polling => cleanup_state
                        .poll_finished
                        .lock()
                        .get_or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                        .clone(),
                    CallSlot::Done => {
                        *slot = CallSlot::Done;
                        return;
                    }
                    CallSlot::Aborted => {
                        return;
                    }
                }
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            {
                let slot = cleanup_state.slot.lock();
                if matches!(*slot, CallSlot::Done) {
                    return;
                }
                notified.as_mut().enable();
            }
            notified.await;
        });
        let completion = cleanup.completion_receipt();
        let mut admission = PortableInvocationAdmission {
            store: &self.root.services,
            key: self.key,
            name: &self.name,
            contract: &self.contract,
            occurrence: &self.occurrence,
            provider_generation: &target.provider_generation,
            consumer: &consumer,
            endpoint: None,
            claims: None,
            claim_refused: false,
        };
        #[cfg(test)]
        probe_portable_admission(&self.root.services);
        let (token, _) = match crate::gated::push_gated_portable_call(
            crate::gated::ExactGeneration {
                fiber: &consumer,
                generation: &self.generation,
            },
            crate::gated::ExactGeneration {
                fiber: &provider,
                generation: &target.provider_generation,
            },
            &[],
            &[],
            cleanup,
            &mut admission,
        ) {
            Ok(admitted) => admitted,
            Err(error) => {
                use crate::gated::TransferGatedError::*;
                let error = match error {
                    CallerInactive => PortableServiceError::StaleGeneration,
                    DestinationInactive | PublishRefused | ProviderInactive | SourceInactive
                    | SourceObligationLost => PortableServiceError::StaleOccurrence {
                        service: self.name.clone(),
                    },
                };
                drop(admission);
                drop(wait);
                return InlineCallFuture::Ready(Some(Err(error)));
            }
        };
        let endpoint = admission
            .endpoint
            .take()
            .expect("successful portable callback admission captures its endpoint");
        drop(admission);

        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            endpoint.invoke_frame(frame)
        })) {
            Ok(fut) => {
                let guarded = GuardedFrameFuture { fut, _wait: wait };
                let mut slot = state.slot.lock();
                match *slot {
                    CallSlot::Polling => {
                        *slot = CallSlot::Idle {
                            fut: guarded,
                            waker: None,
                        };
                        drop(slot);
                        InlineCallFuture::Active {
                            state,
                            provider,
                            token,
                            completion,
                            service_name: self.name.clone(),
                            detached: false,
                        }
                    }
                    CallSlot::Aborted => {
                        drop(slot);
                        drop_guarded_frame_future(guarded);
                        {
                            let mut slot = state.slot.lock();
                            *slot = CallSlot::Done;
                        }
                        state.notify_poll_finished();
                        InlineCallFuture::WaitingCompletion {
                            wait_fut: Box::pin(completion.wait()),
                            result: Some(Err(PortableServiceError::StaleOccurrence {
                                service: self.name.clone(),
                            })),
                        }
                    }
                    CallSlot::Idle { .. } | CallSlot::Done => {
                        unreachable!("unexpected CallSlot state during invoke_frame installation");
                    }
                }
            }
            Err(payload) => {
                let diagnostic =
                    crate::contained::consume_panic_payload(payload, "non-string panic payload");
                drop(wait);
                let was_aborted = {
                    let mut slot = state.slot.lock();
                    matches!(
                        std::mem::replace(&mut *slot, CallSlot::Done),
                        CallSlot::Aborted
                    )
                };
                if was_aborted {
                    state.notify_poll_finished();
                }
                let err = Err(PortableServiceError::ProviderPanicked { diagnostic });
                if let Some(cleanup) = provider.remove_disposable(token) {
                    drop(cleanup);
                    InlineCallFuture::Ready(Some(err))
                } else {
                    InlineCallFuture::WaitingCompletion {
                        wait_fut: Box::pin(completion.wait()),
                        result: Some(err),
                    }
                }
            }
        }
    }

    fn invoke_frame_spawned(&self, frame: PortableWireFrame) -> InlineCallFuture {
        let root = self.root.clone();
        let consumer_weak = self.consumer.clone();
        let generation = self.generation.clone();
        let key = self.key;
        let name = self.name.clone();
        let contract = self.contract.clone();
        let occurrence = self.occurrence.clone();
        let consumer_domain = self.consumer_domain.clone();
        InlineCallFuture::Spawned(Box::pin(async move {
            let (_, target) = root.services.visible_portable(
                key,
                &name,
                &contract,
                Some(&occurrence),
                &consumer_weak,
                &generation,
            )?;
            let Some(provider) = target.provider.upgrade() else {
                return Err(PortableServiceError::StaleOccurrence { service: name });
            };
            let Some(consumer) = consumer_weak.upgrade() else {
                return Err(PortableServiceError::StaleGeneration);
            };
            let wait = root
                .capabilities
                .wait_graph
                .reserve(&consumer_domain, [target.domain.clone()])
                .map_err(|()| PortableServiceError::ExecutionDomainReentryUnsupported {
                    service: name.clone(),
                })?;
            let slot = Arc::new(Mutex::new(PortableInvocationSlot::Pending));
            let parked = Arc::new(tokio::sync::Notify::new());
            let cleanup_slot = slot.clone();
            let cleanup_parked = parked.clone();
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
                        task.abort();
                        crate::contained::contain_join("portable Service callback", None, task)
                            .await;
                        return;
                    }
                    notified.await;
                }
            });
            let completion = cleanup.completion_receipt();
            let mut admission = PortableInvocationAdmission {
                store: &root.services,
                key,
                name: &name,
                contract: &contract,
                occurrence: &occurrence,
                provider_generation: &target.provider_generation,
                consumer: &consumer,
                endpoint: None,
                claims: None,
                claim_refused: false,
            };
            let (token, _) = match crate::gated::push_gated_portable_call(
                crate::gated::ExactGeneration {
                    fiber: &consumer,
                    generation: &generation,
                },
                crate::gated::ExactGeneration {
                    fiber: &provider,
                    generation: &target.provider_generation,
                },
                &[],
                &[],
                cleanup,
                &mut admission,
            ) {
                Ok(admitted) => admitted,
                Err(error) => {
                    drop(admission);
                    use crate::gated::TransferGatedError::*;
                    let error = match error {
                        CallerInactive => PortableServiceError::StaleGeneration,
                        DestinationInactive | PublishRefused | ProviderInactive | SourceInactive
                        | SourceObligationLost => {
                            PortableServiceError::StaleOccurrence { service: name }
                        }
                    };
                    return Err(error);
                }
            };
            let endpoint = admission
                .endpoint
                .take()
                .expect("successful portable callback admission captures its endpoint");
            drop(admission);
            let (result_tx, result_rx) = tokio::sync::oneshot::channel();
            let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
            let task = crate::effect::spawn_completion(async move {
                let _wait = wait;
                let result = match crate::contained::catch_contained(async move {
                    endpoint.invoke_frame(frame).await
                })
                .await
                {
                    Ok(Ok(response)) => Ok(response),
                    Ok(Err(error)) => Err(PortableServiceError::from(error)),
                    Err(diagnostic) => Err(PortableServiceError::ProviderPanicked { diagnostic }),
                };
                let _ = result_tx.send(result);
                let _ = settled_tx.send(());
            });
            *slot.lock() = PortableInvocationSlot::Running(task);
            parked.notify_waiters();

            let retirement = PortableInvocationRetirement {
                owner: provider,
                token,
                completion,
                settled: Some(settled_rx),
                started: false,
            };
            let result = result_rx
                .await
                .map_err(|_| PortableServiceError::StaleOccurrence {
                    service: name.clone(),
                });
            retirement.finish().await;
            match result {
                Ok(inner) => inner,
                Err(error) => Err(error),
            }
        }))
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
        let wait = match self
            .root
            .capabilities
            .wait_graph
            .reserve(&self.consumer_domain, [target.domain.clone()])
        {
            Ok(wait) => wait,
            Err(()) => {
                return Err(PortableCallFailure {
                    error: PortableServiceError::ExecutionDomainReentryUnsupported {
                        service: self.name.clone(),
                    },
                    recover: Some(envelope),
                });
            }
        };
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
        let prepared =
            match crate::capability::PreparedPortableCall::prepare(
                envelope,
                provider.clone(),
                target.provider_generation.clone(),
                &self.root.capabilities,
            ) {
                Ok(prepared) => prepared,
                Err((error, envelope)) => {
                    return Err(PortableCallFailure {
                    error: match error {
                        crate::capability::PortableCapabilityError::StaleDestinationGeneration => {
                            PortableServiceError::StaleOccurrence { service: self.name.clone() }
                        }
                        crate::capability::PortableCapabilityError::ExecutionDomainUnbound => {
                            PortableServiceError::ExecutionDomainUnbound
                        }
                        error => PortableServiceError::CapabilityClaim(error),
                    },
                    recover: Some(envelope),
                });
                }
            };
        let slot = Arc::new(Mutex::new(PortableInvocationSlot::Pending));
        let parked = Arc::new(tokio::sync::Notify::new());
        #[cfg(test)]
        let cleanup_root = self.root.clone();
        let cleanup_slot = slot.clone();
        let cleanup_parked = parked.clone();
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
                    #[cfg(test)]
                    probe_portable_cleanup(&cleanup_root.services).await;
                    task.abort();
                    crate::contained::contain_join("portable Service callback", None, task).await;
                    return;
                }
                notified.await;
            }
        });
        let completion = cleanup.completion_receipt();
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
            claim_refused: false,
        };
        #[cfg(test)]
        probe_portable_admission(&self.root.services);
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
            Err(error) => {
                use crate::capability::PortableCapabilityError;
                use crate::gated::TransferGatedError::*;
                let error = match error {
                    CallerInactive => PortableServiceError::StaleGeneration,
                    SourceInactive | SourceObligationLost => PortableServiceError::CapabilityClaim(
                        PortableCapabilityError::StaleOwnerGeneration,
                    ),
                    ProviderInactive => PortableServiceError::CapabilityClaim(
                        PortableCapabilityError::StaleOccurrence,
                    ),
                    PublishRefused if admission.claim_refused => {
                        PortableServiceError::CapabilityClaim(
                            PortableCapabilityError::StaleOccurrence,
                        )
                    }
                    DestinationInactive | PublishRefused => PortableServiceError::StaleOccurrence {
                        service: self.name.clone(),
                    },
                };
                drop(admission);
                return Err(PortableCallFailure {
                    error,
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
        let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let callback_root = self.root.clone();
        let task = crate::effect::spawn_completion(async move {
            let _wait = wait;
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
            #[cfg(test)]
            probe_portable_completion(&callback_root.services).await;
            let _ = settled_tx.send(());
        });
        *slot.lock() = PortableInvocationSlot::Running(task);
        parked.notify_waiters();

        let retirement = PortableInvocationRetirement {
            owner: provider,
            token,
            completion,
            settled: Some(settled_rx),
            started: false,
        };
        let result = result_rx
            .await
            .map_err(|_| PortableServiceError::StaleOccurrence {
                service: self.name.clone(),
            });
        #[cfg(test)]
        probe_portable_result(&self.root.services).await;
        retirement.finish().await;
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
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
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
            mode: BindingMode::SingleLane,
            slot: Some(ServiceSlot {
                owner: Arc::downgrade(&owner),
                generation: generation.clone(),
                occurrence_id: occurrence.clone(),
                native: None,
                executor_local: None,
                portable: Some(Box::new(PortableLaneSlot {
                    contract: contract.clone(),
                    codec_mask: 0,
                    domain,
                    endpoint,
                })),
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
                    portable: Some((contract, 0)),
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
        let (occurrence, target) = root.services.visible_portable(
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
            codec_mask: target.codec_mask,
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
            previous.contract().clone(),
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
        if value.contract() != &contract {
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
            mode: BindingMode::SingleLane,
            slot: Some(ServiceSlot {
                owner: Arc::downgrade(&owner),
                generation: generation.clone(),
                occurrence_id: occurrence.clone(),
                native: None,
                executor_local: Some(Box::new((contract, value))),
                #[cfg(feature = "experimental-foreign")]
                portable: None,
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
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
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
        if value.contract() != &contract {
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
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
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
        #[cfg(feature = "internal-api")]
        let slot_generation = match &generation {
            crate::gated::RegistrationGeneration::Current => fiber
                .capture_generation()
                .map_err(|_| ServicePublishError::InactiveContext)?,
            crate::gated::RegistrationGeneration::Exact(gen_id) => gen_id.clone(),
        };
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
            mode: BindingMode::SingleLane,
            slot: Some(ServiceSlot {
                owner: Arc::downgrade(&fiber),
                #[cfg(feature = "internal-api")]
                generation: slot_generation,
                occurrence_id: occurrence.clone(),
                native: Some((std::any::TypeId::of::<S>(), value)),
                #[cfg(feature = "internal-api")]
                executor_local: None,
                #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
                portable: None,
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
            probe_visible_publish(&self.root, S::NAME);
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
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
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


/// Portable lane payload for a multi-lane Service publication or atomic update.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableLane {
    /// Exact portable contract identity.
    pub contract: PortableContract,
    /// Opaque wire-codec bitmask (`cordis-core` does not interpret bits).
    pub codec_mask: u8,
    /// Portable service callback endpoint.
    pub endpoint: Arc<dyn PortableServiceEndpoint>,
}

/// Multi-lane payload bundling up to three coexisting lanes into one atomic
/// `ServiceSlot` under a single `ServiceOccurrenceId`.
#[cfg(feature = "internal-api")]
#[derive(Default)]
pub struct MultiLanePayload {
    /// Optional native Rust lane `(TypeId, Arc<dyn Any + Send + Sync>)`.
    pub native: Option<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>,
    /// Optional executor-local lane `(ExecutorLocalContract, ExecutorLocalValue)`.
    pub executor_local: Option<(ExecutorLocalContract, ExecutorLocalValue)>,
    /// Optional portable ABI lane.
    #[cfg(feature = "experimental-foreign")]
    pub portable: Option<PortableLane>,
}

#[cfg(feature = "internal-api")]
impl MultiLanePayload {
    /// Construct an empty multi-lane payload builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a typed native Rust lane.
    pub fn with_native<S: Service>(mut self, value: Arc<S>) -> Self {
        self.native = Some((std::any::TypeId::of::<S>(), value));
        self
    }

    /// Attach a type-erased native Rust lane.
    pub fn with_native_erased(
        mut self,
        type_id: std::any::TypeId,
        value: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        self.native = Some((type_id, value));
        self
    }

    /// Attach an executor-local lane.
    pub fn with_executor_local(
        mut self,
        contract: ExecutorLocalContract,
        value: ExecutorLocalValue,
    ) -> Self {
        self.executor_local = Some((contract, value));
        self
    }

    /// Attach a portable ABI lane with an opaque `codec_mask`.
    #[cfg(feature = "experimental-foreign")]
    pub fn with_portable(
        mut self,
        contract: PortableContract,
        codec_mask: u8,
        endpoint: Arc<dyn PortableServiceEndpoint>,
    ) -> Self {
        self.portable = Some(PortableLane {
            contract,
            codec_mask,
            endpoint,
        });
        self
    }

    fn is_empty(&self) -> bool {
        #[cfg(feature = "experimental-foreign")]
        {
            self.native.is_none() && self.executor_local.is_none() && self.portable.is_none()
        }
        #[cfg(not(feature = "experimental-foreign"))]
        {
            self.native.is_none() && self.executor_local.is_none()
        }
    }
}

/// Admission failure for a multi-lane Service publication.
#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiLanePublishError {
    /// The issuing Context generation is closed or stale.
    #[error("the current Context generation is closed")]
    InactiveContext,
    /// No lanes were supplied in the multi-lane payload.
    #[error("service `{service}` multi-lane publication must include at least one lane")]
    EmptyPayload {
        /// The Service name.
        service: ServiceName,
    },
    /// The exact slot already has an eligible current publication.
    #[error("service `{service}` already has a publication in this realm")]
    DuplicatePublication {
        /// The occupied Service name.
        service: ServiceName,
    },
    /// The Runtime already binds this name to an incompatible contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to a closed or replaced generation.
    #[error("service `{service}` received a stale executor-local value")]
    StaleExecutorLocalValue {
        /// The Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to another generation.
    #[error("service `{service}` received a value from another generation")]
    ExecutorLocalValueGenerationMismatch {
        /// The Service name.
        service: ServiceName,
    },
    /// The portable lane requires a bound execution domain on the provider generation.
    #[cfg(feature = "experimental-foreign")]
    #[error("the provider generation has no bound portable execution domain")]
    ExecutionDomainUnbound,
}

/// Failure to atomically update lanes on an existing multi-lane publication.
#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiLaneSetError {
    /// No lanes were supplied in the update payload.
    #[error("service `{service}` multi-lane update must include at least one lane")]
    EmptyPayload {
        /// The Service name.
        service: ServiceName,
    },
    /// The capability no longer names the current occurrence in its exact slot.
    #[error("service `{service}` publication is stale")]
    StalePublication {
        /// The Service name.
        service: ServiceName,
    },
    /// The exact occurrence is still current, but its generation no longer admits mutation.
    #[error("service `{service}` publication mutation is closed")]
    MutationClosed {
        /// The Service name.
        service: ServiceName,
    },
    /// One or more lanes conflict with the Runtime-wide contract binding.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to a closed or replaced generation.
    #[error("service `{service}` received a stale executor-local value")]
    StaleExecutorLocalValue {
        /// The Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to another generation.
    #[error("service `{service}` received a value from another generation")]
    ExecutorLocalValueGenerationMismatch {
        /// The Service name.
        service: ServiceName,
    },
    /// The portable lane requires a bound execution domain on the provider generation.
    #[cfg(feature = "experimental-foreign")]
    #[error("the provider generation has no bound portable execution domain")]
    ExecutionDomainUnbound,
}

/// Failure to withdraw an exact multi-lane publication occurrence.
#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiLaneControlError {
    /// The capability no longer names the current occurrence in its exact slot.
    #[error("service `{service}` publication is stale")]
    StalePublication {
        /// The Service name.
        service: ServiceName,
    },
    /// The exact occurrence is still current, but its generation no longer admits mutation.
    #[error("service `{service}` publication mutation is closed")]
    MutationClosed {
        /// The Service name.
        service: ServiceName,
    },
}

/// Move-only authority for one atomic multi-lane Service publication occurrence.
#[cfg(feature = "internal-api")]
#[must_use = "dropping a MultiLaneServicePublication leaves generation-owned cleanup armed"]
pub struct MultiLaneServicePublication {
    root: Arc<Root>,
    owner: Weak<Fiber>,
    owner_generation: Option<crate::fiber::GenerationId>,
    key: RealmKey,
    name: ServiceName,
    occurrence: ServiceOccurrenceId,
    cleanup: crate::effect::DisposableToken,
}

#[cfg(feature = "internal-api")]
impl MultiLaneServicePublication {
    /// Read-only identity of this multi-lane publication occurrence.
    pub fn publication_id(&self) -> crate::observation::ServicePublicationId {
        crate::observation::ServicePublicationId(self.occurrence.clone())
    }

    /// Atomically replace all provided lanes in this exact publication occurrence
    /// under a single write lock, preserving occurrence identity.
    pub fn set(&self, payload: MultiLanePayload) -> std::result::Result<(), MultiLaneSetError> {
        if payload.is_empty() {
            return Err(MultiLaneSetError::EmptyPayload {
                service: self.name.clone(),
            });
        }
        let Some(owner_fiber) = self.owner.upgrade() else {
            return Err(MultiLaneSetError::MutationClosed {
                service: self.name.clone(),
            });
        };
        if let Some((ref contract, ref value)) = payload.executor_local {
            if value.contract() != contract {
                return Err(MultiLaneSetError::ContractMismatch {
                    service: self.name.clone(),
                });
            }
            if value.validate().is_err() {
                return Err(MultiLaneSetError::StaleExecutorLocalValue {
                    service: self.name.clone(),
                });
            }
            let expected_gen = match &self.owner_generation {
                Some(gen_id) => gen_id.clone(),
                None => owner_fiber
                    .capture_generation()
                    .map_err(|_| MultiLaneSetError::MutationClosed {
                        service: self.name.clone(),
                    })?,
            };
            if !Weak::ptr_eq(&value.owner, &self.owner) || value.owner_generation != expected_gen {
                return Err(MultiLaneSetError::ExecutorLocalValueGenerationMismatch {
                    service: self.name.clone(),
                });
            }
        }
        #[cfg(feature = "experimental-foreign")]
        let portable_slot = match payload.portable {
            Some(lane) => {
                let gen_id = match &self.owner_generation {
                    Some(gen_id) => gen_id.clone(),
                    None => owner_fiber
                        .capture_generation()
                        .map_err(|_| MultiLaneSetError::MutationClosed {
                            service: self.name.clone(),
                        })?,
                };
                let domain = owner_fiber
                    .portable_execution_domain(&gen_id)
                    .map_err(|_| MultiLaneSetError::MutationClosed {
                        service: self.name.clone(),
                    })?
                    .ok_or(MultiLaneSetError::ExecutionDomainUnbound)?;
                Some(PortableLaneSlot {
                    contract: lane.contract,
                    codec_mask: lane.codec_mask,
                    domain,
                    endpoint: lane.endpoint,
                })
            }
            None => None,
        };
        match self.root.services.set_multi_lane(
            self.key,
            &self.name,
            &self.occurrence,
            &self.owner,
            self.owner_generation.as_ref(),
            payload.native,
            payload.executor_local,
            #[cfg(feature = "experimental-foreign")]
            portable_slot,
        ) {
            Ok(replaced) => {
                drop(replaced);
                Ok(())
            }
            Err((error, rejected)) => {
                drop(rejected);
                Err(error)
            }
        }
    }

    /// Consume this authority and remove only its exact multi-lane occurrence.
    pub fn remove(self) -> std::result::Result<(), MultiLaneControlError> {
        let (removed, drift) = self.root.services.remove_multi_lane(
            &self.root,
            self.key,
            &self.name,
            &self.occurrence,
            &self.owner,
            self.owner_generation.as_ref(),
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
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
                },
            );
        }
        drop(claimed_cleanup);
        drop(removed);
        Ok(())
    }
}

#[cfg(feature = "internal-api")]
impl<S: Service> ServicePublication<S> {
    /// Atomically replace lanes on this exact publication occurrence under a
    /// single write lock.
    #[doc(hidden)]
    pub fn set_multi_lane(
        &self,
        payload: MultiLanePayload,
    ) -> std::result::Result<(), MultiLaneSetError> {
        let name = ServiceName::from(S::NAME);
        if payload.is_empty() {
            return Err(MultiLaneSetError::EmptyPayload { service: name });
        }
        #[cfg_attr(not(feature = "experimental-foreign"), allow(unused_variables))]
        let Some(owner_fiber) = self.owner.upgrade() else {
            return Err(MultiLaneSetError::MutationClosed { service: name });
        };
        #[cfg(feature = "experimental-foreign")]
        let portable_slot = match payload.portable {
            Some(lane) => {
                let gen_id = owner_fiber
                    .capture_generation()
                    .map_err(|_| MultiLaneSetError::MutationClosed {
                        service: name.clone(),
                    })?;
                let domain = owner_fiber
                    .portable_execution_domain(&gen_id)
                    .map_err(|_| MultiLaneSetError::MutationClosed {
                        service: name.clone(),
                    })?
                    .ok_or(MultiLaneSetError::ExecutionDomainUnbound)?;
                Some(PortableLaneSlot {
                    contract: lane.contract,
                    codec_mask: lane.codec_mask,
                    domain,
                    endpoint: lane.endpoint,
                })
            }
            None => None,
        };
        match self.root.services.set_multi_lane(
            self.key,
            &name,
            &self.occurrence,
            &self.owner,
            None,
            payload.native,
            payload.executor_local,
            #[cfg(feature = "experimental-foreign")]
            portable_slot,
        ) {
            Ok(replaced) => {
                drop(replaced);
                Ok(())
            }
            Err((error, rejected)) => {
                drop(rejected);
                Err(error)
            }
        }
    }
}

#[cfg(feature = "internal-api")]
impl Context {
    /// Atomically publish a multi-lane Service occurrence (Native, ExecutorLocal,
    /// and/or Portable) into one `ServiceSlot` under a single `ServiceOccurrenceId`.
    #[doc(hidden)]
    pub fn provide_multi_lane(
        &self,
        name: ServiceName,
        payload: MultiLanePayload,
    ) -> std::result::Result<MultiLaneServicePublication, MultiLanePublishError> {
        self.provide_multi_lane_for_generation(
            name,
            payload,
            crate::gated::RegistrationGeneration::Current,
        )
    }

    fn provide_multi_lane_for_generation(
        &self,
        name: ServiceName,
        payload: MultiLanePayload,
        generation: crate::gated::RegistrationGeneration,
    ) -> std::result::Result<MultiLaneServicePublication, MultiLanePublishError> {
        if payload.is_empty() {
            return Err(MultiLanePublishError::EmptyPayload { service: name });
        }
        let fiber = self.fiber().clone();
        let (slot_generation, exact_generation) = match &generation {
            crate::gated::RegistrationGeneration::Current => (
                fiber
                    .capture_generation()
                    .map_err(|_| MultiLanePublishError::InactiveContext)?,
                None,
            ),
            crate::gated::RegistrationGeneration::Exact(gen_id) => {
                (gen_id.clone(), Some(gen_id.clone()))
            }
        };
        if let Some((ref contract, ref value)) = payload.executor_local {
            if value.contract() != contract {
                return Err(MultiLanePublishError::ContractMismatch { service: name });
            }
            if value.validate().is_err() {
                return Err(MultiLanePublishError::StaleExecutorLocalValue { service: name });
            }
            if !Weak::ptr_eq(&value.owner, &Arc::downgrade(&fiber))
                || value.owner_generation != slot_generation
            {
                return Err(MultiLanePublishError::ExecutorLocalValueGenerationMismatch {
                    service: name,
                });
            }
        }
        #[cfg(feature = "experimental-foreign")]
        let portable_slot = match payload.portable {
            Some(lane) => {
                let domain = fiber
                    .portable_execution_domain(&slot_generation)
                    .map_err(|_| MultiLanePublishError::InactiveContext)?
                    .ok_or(MultiLanePublishError::ExecutionDomainUnbound)?;
                Some(Box::new(PortableLaneSlot {
                    contract: lane.contract,
                    codec_mask: lane.codec_mask,
                    domain,
                    endpoint: lane.endpoint,
                }))
            }
            None => None,
        };
        let has_executor_local = payload.executor_local.is_some();
        let key = self.isolate_key(name.as_str());
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = self.root.clone();
        let cleanup_owner = Arc::downgrade(&fiber);
        let cleanup_name = name.clone();
        let cleanup_occurrence = occurrence.clone();
        #[cfg(feature = "experimental-foreign")]
        let portable_meta = portable_slot
            .as_ref()
            .map(|lane| (lane.contract.clone(), lane.codec_mask));
        let mut step = ServiceSlotPublish {
            root: &self.root,
            owner: &fiber,
            store: &self.root.services,
            key,
            name: name.clone(),
            mode: BindingMode::MultiLane,
            slot: Some(ServiceSlot {
                owner: Arc::downgrade(&fiber),
                generation: slot_generation,
                occurrence_id: occurrence.clone(),
                native: payload.native,
                executor_local: payload.executor_local.map(Box::new),
                #[cfg(feature = "experimental-foreign")]
                portable: portable_slot,
            }),
            evicted: None,
            drift: None,
            refusal: None,
        };
        let cleanup_obligation = if has_executor_local {
            crate::effect::normalized_async_cleanup(move || async move {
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
            })
        } else {
            crate::effect::sync_cleanup(move || {
                cleanup_root
                    .services
                    .withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            })
        };
        let committed =
            crate::gated::push_gated_for(&fiber, generation, cleanup_obligation, &mut step);
        let cleanup = match committed {
            Ok(cleanup) => cleanup,
            Err(_) => {
                return Err(match step.refusal.take() {
                    Some(ServiceInstallRefusal::Duplicate) => {
                        MultiLanePublishError::DuplicatePublication { service: name }
                    }
                    Some(ServiceInstallRefusal::ContractMismatch) => {
                        MultiLanePublishError::ContractMismatch { service: name }
                    }
                    None => MultiLanePublishError::InactiveContext,
                });
            }
        };
        let drift = step.drift.take();
        let became_visible = drift.is_some();
        drop(step);
        if let Some(drift) = drift {
            drift.kick(&self.root);
        }
        if became_visible {
            self.root.observations.publish(
                crate::observation::RuntimeObservation::ServiceVisibility {
                    service: name.as_str().to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), key),
                    previous: None,
                    current: Some(crate::observation::ServicePublicationId(occurrence.clone())),
                    #[cfg(feature = "experimental-foreign")]
                    portable: portable_meta,
                },
            );
        }
        Ok(MultiLaneServicePublication {
            root: self.root.clone(),
            owner: Arc::downgrade(&fiber),
            owner_generation: exact_generation,
            key,
            name,
            occurrence,
            cleanup,
        })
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

    /// Atomically publish a multi-lane Service occurrence through this
    /// capability's exact generation and isolate axis.
    #[doc(hidden)]
    pub fn provide_multi_lane(
        &self,
        name: ServiceName,
        payload: MultiLanePayload,
    ) -> std::result::Result<MultiLaneServicePublication, MultiLanePublishError> {
        let (context, generation) = self
            .semantic_context()
            .map_err(|_| MultiLanePublishError::InactiveContext)?;
        context.provide_multi_lane_for_generation(
            name,
            payload,
            crate::gated::RegistrationGeneration::Exact(generation),
        )
    }
}

#[cfg(test)]
mod semantic_commit_tests;

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) mod portable_admission_tests;

#[cfg(test)]
mod c1_index_invariants {
    use super::*;
    use crate::fiber::Fiber;

    struct SvcA;
    impl Service for SvcA {
        const NAME: &'static str = "c1/svc-a";
    }

    struct SvcB;
    impl Service for SvcB {
        const NAME: &'static str = "c1/svc-b";
    }

    #[test]
    fn two_level_slots_and_fiber_index_stay_in_sync_and_prune_on_removal() {
        let root = Context::new();
        let realm_1 = root.with_isolated_service(SvcA::NAME);
        let pub_a_default = root.provide(Arc::new(SvcA)).unwrap();
        let pub_a_realm1 = realm_1.provide(Arc::new(SvcA)).unwrap();
        let pub_b_default = root.provide(Arc::new(SvcB)).unwrap();

        let root_ptr = Arc::as_ptr(root.fiber()) as usize;
        {
            let state = root.root.services.state.read();
            assert_eq!(state.slots.len(), 2, "two distinct realms occupied");
            assert_eq!(
                state.slots_by_fiber.get(&root_ptr).map(Vec::len),
                Some(3),
                "root fiber inverted index tracks all 3 slots"
            );
        }
        assert_eq!(root.root.services.slots_owned_by(root.fiber()).len(), 3);

        pub_a_realm1.remove().unwrap();
        {
            let state = root.root.services.state.read();
            assert_eq!(
                state.slots.len(),
                1,
                "empty realm inner map is pruned on removal"
            );
            assert_eq!(state.slots_by_fiber.get(&root_ptr).map(Vec::len), Some(2));
        }

        pub_a_default.remove().unwrap();
        pub_b_default.remove().unwrap();
        {
            let state = root.root.services.state.read();
            assert!(state.slots.is_empty());
            assert!(
                !state.slots_by_fiber.contains_key(&root_ptr),
                "empty fiber index entry is pruned on removal"
            );
        }
    }

    #[tokio::test]
    async fn aba_safe_eviction_cleans_dead_fiber_index_entries() {
        struct NoopPlugin;
        impl crate::Plugin for NoopPlugin {
            type Config = ();
            type Input = ();
            type PrepareError = std::convert::Infallible;
            type ApplyError = std::convert::Infallible;
            fn prepare(&self, (): ()) -> Result<(), std::convert::Infallible> {
                Ok(())
            }
            async fn apply(&self, _ctx: Context, (): &()) -> Result<(), std::convert::Infallible> {
                Ok(())
            }
        }

        let root = Context::new();
        let key = RealmKey::DEFAULT;
        let name = ServiceName::from(SvcA::NAME);

        // Case 1: Dead fiber whose Arc is still alive (!is_alive())
        let handle = root
            .spawn(crate::PreparedPlugin::from_input(NoopPlugin, ()))
            .await
            .unwrap();
        let dead_fiber = handle.fiber.clone();
        handle.dispose().await.unwrap();
        assert!(!dead_fiber.is_alive());
        let dead_ptr = Arc::as_ptr(&dead_fiber) as usize;
        let mut dead_slot = Some(ServiceSlot {
            owner: Arc::downgrade(&dead_fiber),
            #[cfg(feature = "internal-api")]
            generation: root.fiber().capture_generation().unwrap(),
            occurrence_id: ServiceOccurrenceId::fresh(),
            native: Some((std::any::TypeId::of::<SvcA>(), Arc::new(SvcA))),
            #[cfg(feature = "internal-api")]
            executor_local: None,
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            portable: None,
        });
        root.root
            .services
            .install(&root.root, &dead_fiber, &mut dead_slot, key, &name, BindingMode::SingleLane)
            .unwrap();
        assert_eq!(
            root.root.services.state.read().slots_by_fiber.get(&dead_ptr).map(Vec::len),
            Some(1)
        );

        // Evict with a live replacement fiber.
        let replacement = root.provide(Arc::new(SvcA)).unwrap();
        {
            let state = root.root.services.state.read();
            assert!(
                !state.slots_by_fiber.contains_key(&dead_ptr),
                "evicting a dead fiber slot must remove its slots_by_fiber entry"
            );
            assert_eq!(
                state
                    .slots_by_fiber
                    .get(&(Arc::as_ptr(root.fiber()) as usize))
                    .map(Vec::len),
                Some(1)
            );
        }
        replacement.remove().unwrap();

        // Case 2: Dropped fiber whose Weak::upgrade() is None.
        let dropped_ptr = {
            let ephemeral = Fiber::new("ephemeral-owner");
            let ptr = Arc::as_ptr(&ephemeral) as usize;
            let mut slot = Some(ServiceSlot {
                owner: Arc::downgrade(&ephemeral),
                #[cfg(feature = "internal-api")]
                generation: root.fiber().capture_generation().unwrap(),
                occurrence_id: ServiceOccurrenceId::fresh(),
                native: Some((std::any::TypeId::of::<SvcA>(), Arc::new(SvcA))),
                #[cfg(feature = "internal-api")]
                executor_local: None,
                #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
                portable: None,
            });
            root.root
                .services
                .install(&root.root, &ephemeral, &mut slot, key, &name, BindingMode::SingleLane)
                .unwrap();
            ptr
        };
        assert!(
            root.root
                .services
                .state
                .read()
                .slots_by_fiber
                .contains_key(&dropped_ptr)
        );

        let replacement2 = root.provide(Arc::new(SvcA)).unwrap();
        {
            let state = root.root.services.state.read();
            // If allocator happened to reuse `dropped_ptr` for `root.fiber()`,
            // the count must still be exactly 1 (never 2). Otherwise `dropped_ptr`
            // must be completely absent.
            let root_ptr = Arc::as_ptr(root.fiber()) as usize;
            if dropped_ptr != root_ptr {
                assert!(
                    !state.slots_by_fiber.contains_key(&dropped_ptr),
                    "evicting a dropped fiber slot must prune its slots_by_fiber entry"
                );
            }
            assert_eq!(state.slots_by_fiber.get(&root_ptr).map(Vec::len), Some(1));
        }
        replacement2.remove().unwrap();
    }
}
