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
use parking_lot::Mutex;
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

#[cfg(all(not(test), feature = "experimental-foreign"))]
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

#[cfg(all(not(test), feature = "experimental-foreign"))]
async fn probe_portable_completion() {}

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
fn probe_portable_admission_publish() {
    if let Some(probe) = PORTABLE_ADMISSION_PUBLISH_PROBE.lock().clone() {
        probe.reached.wait();
        probe.resume.wait();
    }
}

#[cfg(all(not(test), feature = "experimental-foreign"))]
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

#[cfg(all(not(test), feature = "experimental-foreign"))]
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

#[cfg(all(not(test), feature = "experimental-foreign"))]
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
    #[cfg(feature = "internal-api")]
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
                #[cfg(feature = "internal-api")]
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
        let current = match &mut slot.value {
            ServicePayload::Native(current) => current,
            #[cfg(feature = "internal-api")]
            _ => {
                return Err((
                    ServiceControlError::StalePublication { service: name },
                    value,
                ));
            }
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
struct PortableInvocationRetirement {
    owner: Arc<Fiber>,
    token: crate::effect::DisposableToken,
    completion: Arc<PortableInvocationCompletion>,
    settled: Option<tokio::sync::oneshot::Receiver<()>>,
    started: bool,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableInvocationRetirement {
    fn start(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        if self.started {
            return None;
        }
        self.started = true;
        let barrier = self.completion.clone();
        let replacement = crate::effect::normalized_async_cleanup(move || async move {
            barrier.wait().await;
        });
        if let Ok(cleanup) = self.owner.replace_disposable(self.token, replacement) {
            let owner = self.owner.clone();
            let token = self.token;
            let completion = self.completion.clone();
            let (done, wait) = tokio::sync::oneshot::channel();
            crate::effect::detach_cleanup(async move {
                let failure = crate::effect::execute_cleanup(cleanup).await.finish().await;
                debug_assert!(failure.is_none(), "portable callback cleanup is infallible");
                completion.finish();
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
            return Some(wait);
        }
        None
    }

    async fn finish(mut self) {
        if let Some(wait) = self.start() {
            let _ = wait.await;
        } else {
            self.completion.wait().await;
        }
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
            claim_refused: false,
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
            probe_portable_completion().await;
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
        probe_portable_result().await;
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
mod semantic_commit_tests;

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) mod portable_admission_tests;
