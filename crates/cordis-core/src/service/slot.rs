use super::*;

struct SlotTarget<'a> {
    root: &'a Root,
    pub(super) key: RealmKey,
    name: &'a str,
    occurrence: &'a ServiceOccurrenceId,
    owner: &'a Weak<Fiber>,
}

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
pub(super) enum BindingMode {
    SingleLane,
    #[cfg(feature = "internal-api")]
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
pub(super) struct ServiceContractBinding {
    mode: BindingMode,
    native: Option<std::any::TypeId>,
    #[cfg(feature = "internal-api")]
    executor_local: Option<ExecutorLocalContract>,
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    portable: Option<PortableContract>,
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    portable_fingerprint: Option<core::num::NonZeroU64>,
}

impl ServiceContractBinding {
    fn ensure_compatible(&self, incoming: &Self) -> std::result::Result<(), ()> {
        if self.is_compatible(incoming) {
            Ok(())
        } else {
            Err(())
        }
    }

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
        #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
        if let (Some(a), Some(b)) = (self.portable_fingerprint, incoming.portable_fingerprint)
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
        #[cfg(not(feature = "internal-api"))]
        let _ = incoming;
        #[cfg(feature = "internal-api")]
        if self.mode == BindingMode::MultiLane && incoming.mode == BindingMode::MultiLane {
            if self.native.is_none() {
                self.native = incoming.native;
            }
            if self.executor_local.is_none() {
                self.executor_local = incoming.executor_local.clone();
            }
            #[cfg(feature = "experimental-foreign")]
            if self.portable.is_none() {
                self.portable = incoming.portable.clone();
            }
            #[cfg(feature = "experimental-foreign")]
            if self.portable_fingerprint.is_none() {
                self.portable_fingerprint = incoming.portable_fingerprint;
            }
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) struct PortableLaneSlot {
    pub(crate) contract: PortableContract,
    /// Opaque wire-codec bitmask; `cordis-core` does not interpret bits.
    pub(crate) codec_mask: crate::event::WireCodecMask,
    pub(crate) contract_fingerprint: Option<core::num::NonZeroU64>,
    pub(crate) domain: PortableExecutionDomain,
    pub(crate) endpoint: Arc<dyn PortableServiceEndpoint>,
}

pub(crate) struct ServiceSlot {
    pub(crate) owner: Weak<Fiber>,
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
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
            portable: self.portable.as_ref().map(|entry| entry.contract.clone()),
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
            portable_fingerprint: self
                .portable
                .as_ref()
                .and_then(|entry| entry.contract_fingerprint),
        }
    }
}

#[derive(Default)]
pub(super) struct ServiceState {
    /// A Service name binds one contract (SingleLane or MultiLane) for the Runtime lifetime.
    contracts: HashMap<ServiceName, ServiceContractBinding>,
    /// Two-level map: `RealmKey -> (ServiceName -> ServiceSlot)`.
    /// `ServiceName: Borrow<str>` enables zero-allocation lookups by `(realm, name: &str)`.
    slots: HashMap<RealmKey, HashMap<ServiceName, ServiceSlot>>,
    /// Inverted index from Fiber allocation address (`Arc::as_ptr(&fiber) as usize`)
    /// to `RealmKey -> HashSet<ServiceName>` owned by that Fiber for O(1) `&str` removal and O(k) teardown.
    slots_by_fiber: HashMap<usize, HashMap<RealmKey, std::collections::HashSet<ServiceName>>>,
}

impl ServiceState {
    pub(super) fn get_slot(&self, key: RealmKey, name: &str) -> Option<&ServiceSlot> {
        self.slots.get(&key)?.get(name)
    }

    fn get_slot_mut(&mut self, key: RealmKey, name: &str) -> Option<&mut ServiceSlot> {
        self.slots.get_mut(&key)?.get_mut(name)
    }

    fn index_remove(&mut self, owner_ptr: usize, key: RealmKey, name: &str) {
        if let std::collections::hash_map::Entry::Occupied(mut fiber_entry) =
            self.slots_by_fiber.entry(owner_ptr)
        {
            let realms = fiber_entry.get_mut();
            if let std::collections::hash_map::Entry::Occupied(mut realm_entry) = realms.entry(key)
            {
                realm_entry.get_mut().remove(name);
                if realm_entry.get().is_empty() {
                    realm_entry.remove();
                }
            }
            if realms.is_empty() {
                fiber_entry.remove();
            }
        }
    }

    fn index_insert(&mut self, owner_ptr: usize, key: RealmKey, name: ServiceName) {
        self.slots_by_fiber
            .entry(owner_ptr)
            .or_default()
            .entry(key)
            .or_default()
            .insert(name);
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
pub(super) enum ServiceInstallRefusal {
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
        {
            let probe = DRIFT_KICK_PROBE.lock().clone();
            if let Some(probe) = probe
                && probe.root.ptr_eq(&Arc::downgrade(root))
                && probe.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                crate::test_barrier_wait(&probe.reached);
                crate::test_barrier_wait(&probe.resume);
            }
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

pub(super) struct ServiceSlotPublish<'a> {
    pub(super) root: &'a Arc<Root>,
    pub(super) owner: &'a Arc<Fiber>,
    pub(super) store: &'a ServiceStore,
    pub(super) key: RealmKey,
    pub(super) name: ServiceName,
    pub(super) mode: BindingMode,
    pub(super) slot: Option<ServiceSlot>,
    pub(super) evicted: Option<ServiceSlot>,
    pub(super) drift: Option<CommittedServiceDrift>,
    pub(super) refusal: Option<ServiceInstallRefusal>,
}

impl crate::gated::PublishStep for ServiceSlotPublish<'_> {
    type Output = ();
    type Error = crate::gated::PublishRefused;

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
pub(super) struct PortableTestProbes {
    pub(super) admission: Mutex<Option<Arc<PortableAdmissionProbe>>>,
    pub(super) admission_publish: Mutex<Option<Arc<PortableAdmissionPublishProbe>>>,
    pub(super) completion: Mutex<Option<Arc<PortableCompletionProbe>>>,
    pub(super) result: Mutex<Option<Arc<PortableResultProbe>>>,
    pub(super) cleanup: Mutex<Option<Arc<PortableCleanupProbe>>>,
}

#[derive(Default)]
pub(crate) struct ServiceStore {
    pub(super) state: RwLock<ServiceState>,
    #[cfg(all(test, feature = "experimental-foreign"))]
    pub(super) portable_probes: PortableTestProbes,
}

pub(crate) enum ServiceDependencyResolution {
    Assigned(ServiceOccurrenceId),
    Missing,
    #[cfg(feature = "internal-api")]
    ContractMismatch,
}

impl ServiceDependencyResolution {
    pub(crate) fn occurrence(self) -> Option<ServiceOccurrenceId> {
        match self {
            Self::Assigned(occurrence) => Some(occurrence),
            Self::Missing => None,
            #[cfg(feature = "internal-api")]
            Self::ContractMismatch => None,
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
        if let Some(existing_binding) = state.contracts.get(name.as_str()) {
            existing_binding
                .ensure_compatible(&incoming_binding)
                .map_err(|()| ServiceInstallRefusal::ContractMismatch)?;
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

        let evicted = state.slots.entry(key).or_default().insert(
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

    pub(super) fn visible(slot: &ServiceSlot) -> bool {
        slot.owner.upgrade().is_some_and(|fiber| {
            fiber.is_alive() && fiber.state() == crate::fiber::FiberState::Active
        })
    }

    pub(crate) fn dependency_resolution(
        &self,
        key: &RealmKey,
        name: &str,
        #[cfg(feature = "internal-api")] executor_local_contract: Option<&ExecutorLocalContract>,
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
        let _ = bound_contract;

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

    pub(super) fn visible_value<S: Service>(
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
    pub(super) fn visible_executor_local(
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
    pub(super) fn visible_portable(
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
            Self::visible(slot) || std::ptr::eq(slot.owner.as_ptr(), Arc::as_ptr(&consumer))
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
                contract_fingerprint: portable.contract_fingerprint,
            },
        ))
    }

    #[cfg(feature = "internal-api")]
    pub(super) fn set_executor_local(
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
        if !std::ptr::eq(slot.owner.as_ptr(), Arc::as_ptr(owner)) {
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

    /// Unified two-phase gated slot removal:
    /// 1. Pre-check occurrence under read lock (preserving stale-occurrence
    ///    precedence without nesting the store lock outside the mutation gate).
    /// 2. Acquire the owner's `service_mutation_gate` and verify admission.
    /// 3. Revalidate occurrence under write lock, commit active drift, and
    ///    remove the slot.
    fn remove_slot_gated<E>(
        &self,
        target: SlotTarget<'_>,
        admit: impl FnOnce(&Fiber) -> bool,
        on_stale: impl Fn() -> E,
        on_closed: impl FnOnce() -> E,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), E> {
        let SlotTarget {
            root,
            key,
            name,
            occurrence,
            owner,
        } = target;
        if !self
            .state
            .read()
            .get_slot(key, name)
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(on_stale());
        }
        let Some(fiber) = owner.upgrade() else {
            return Err(on_closed());
        };
        let _gate = fiber.service_mutation_gate.lock();
        if !admit(&fiber) {
            return Err(on_closed());
        }
        let owner_state = fiber.state();
        let mut state = self.state.write();
        if !state
            .get_slot(key, name)
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(on_stale());
        }
        let drift = (owner_state == crate::fiber::FiberState::Active)
            .then(|| CommittedServiceDrift::commit(root, &[(name.to_owned(), key)]));
        let removed = state
            .remove_slot(key, name)
            .expect("verified slot exists under write lock");
        Ok((removed, drift))
    }

    #[cfg(feature = "internal-api")]
    pub(super) fn remove_executor_local(
        &self,
        root: &Root,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        generation: &crate::fiber::GenerationId,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), ExecutorLocalControlError>
    {
        self.remove_slot_gated(
            SlotTarget {
                root,
                key,
                name: name.as_str(),
                occurrence,
                owner,
            },
            |fiber| fiber.admits_generation_while_gated(generation),
            || ExecutorLocalControlError::StaleOccurrence {
                service: name.clone(),
            },
            || ExecutorLocalControlError::StaleGeneration {
                service: name.clone(),
            },
        )
    }

    pub(super) fn set_exact(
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

    pub(super) fn remove_exact(
        &self,
        root: &Root,
        key: RealmKey,
        name: &'static str,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), ServiceControlError>
    {
        self.remove_slot_gated(
            SlotTarget {
                root,
                key,
                name,
                occurrence,
                owner,
            },
            |fiber| fiber.assert_can_register().is_ok(),
            || ServiceControlError::StalePublication { service: name },
            || ServiceControlError::MutationClosed { service: name },
        )
    }

    #[cfg(feature = "internal-api")]
    pub(super) fn prepare_and_set_multi_lane(
        &self,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        owner_generation: Option<&crate::fiber::GenerationId>,
        payload: MultiLanePayload,
    ) -> std::result::Result<(), MultiLaneSetError> {
        if payload.is_empty() {
            return Err(MultiLaneSetError::EmptyPayload {
                service: name.clone(),
            });
        }
        if !self
            .state
            .read()
            .get_slot(key, name.as_str())
            .is_some_and(|slot| slot.occurrence_id == *occurrence)
        {
            return Err(MultiLaneSetError::StalePublication {
                service: name.clone(),
            });
        }
        let Some(owner_fiber) = owner.upgrade() else {
            return Err(MultiLaneSetError::MutationClosed {
                service: name.clone(),
            });
        };
        let mut resolved_gen: Option<crate::fiber::GenerationId> = owner_generation.cloned();
        let mut resolve_gen =
            || -> std::result::Result<crate::fiber::GenerationId, MultiLaneSetError> {
                if let Some(gen_id) = &resolved_gen {
                    return Ok(gen_id.clone());
                }
                let gen_id = owner_fiber.capture_generation().map_err(|_| {
                    MultiLaneSetError::MutationClosed {
                        service: name.clone(),
                    }
                })?;
                resolved_gen = Some(gen_id.clone());
                Ok(gen_id)
            };
        if let Some((ref contract, ref value)) = payload.executor_local {
            if value.contract() != contract {
                return Err(MultiLaneSetError::ContractMismatch {
                    service: name.clone(),
                });
            }
            if value.validate().is_err() {
                return Err(MultiLaneSetError::StaleExecutorLocalValue {
                    service: name.clone(),
                });
            }
            let expected_gen = resolve_gen()?;
            if !Weak::ptr_eq(&value.owner, owner) || value.owner_generation != expected_gen {
                return Err(MultiLaneSetError::ExecutorLocalValueGenerationMismatch {
                    service: name.clone(),
                });
            }
        }
        #[cfg(feature = "experimental-foreign")]
        let portable_slot = match payload.portable {
            Some(lane) => {
                let gen_id = resolve_gen()?;
                let domain = owner_fiber
                    .portable_execution_domain(&gen_id)
                    .map_err(|_| MultiLaneSetError::MutationClosed {
                        service: name.clone(),
                    })?
                    .ok_or(MultiLaneSetError::ExecutionDomainUnbound)?;
                Some(PortableLaneSlot {
                    contract: lane.contract,
                    codec_mask: lane.codec_mask,
                    contract_fingerprint: lane.contract_fingerprint,
                    domain,
                    endpoint: lane.endpoint,
                })
            }
            None => None,
        };
        let incoming = ReplacedLanes {
            native: payload.native,
            executor_local: payload.executor_local.map(Box::new),
            #[cfg(feature = "experimental-foreign")]
            portable: portable_slot.map(Box::new),
        };
        match self.set_multi_lane(key, name, occurrence, owner, owner_generation, incoming) {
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

    #[cfg(feature = "internal-api")]
    pub(super) fn set_multi_lane(
        &self,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        generation: Option<&crate::fiber::GenerationId>,
        mut incoming: ReplacedLanes,
    ) -> std::result::Result<ReplacedLanes, (MultiLaneSetError, ReplacedLanes)> {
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
            executor_local: incoming
                .executor_local
                .as_ref()
                .map(|entry| entry.0.clone()),
            #[cfg(feature = "experimental-foreign")]
            portable: incoming
                .portable
                .as_ref()
                .map(|entry| entry.contract.clone()),
            #[cfg(feature = "experimental-foreign")]
            portable_fingerprint: incoming
                .portable
                .as_ref()
                .and_then(|entry| entry.contract_fingerprint),
        };
        if let Some(bound) = state.contracts.get(name.as_str())
            && bound.ensure_compatible(&incoming_binding).is_err()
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
        let lanes_match = slot.native.is_some() == incoming.native.is_some()
            && slot.executor_local.is_some() == incoming.executor_local.is_some();
        #[cfg(feature = "experimental-foreign")]
        let lanes_match = lanes_match && (slot.portable.is_some() == incoming.portable.is_some());
        if !lanes_match {
            return Err((
                MultiLaneSetError::ContractMismatch {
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
    pub(super) fn remove_multi_lane(
        &self,
        root: &Root,
        key: RealmKey,
        name: &ServiceName,
        occurrence: &ServiceOccurrenceId,
        owner: &Weak<Fiber>,
        generation: Option<&crate::fiber::GenerationId>,
    ) -> std::result::Result<(ServiceSlot, Option<CommittedServiceDrift>), MultiLaneControlError>
    {
        self.remove_slot_gated(
            SlotTarget {
                root,
                key,
                name: name.as_str(),
                occurrence,
                owner,
            },
            |fiber| match generation {
                Some(gen_id) => fiber.admits_generation_while_gated(gen_id),
                None => fiber.assert_can_register().is_ok(),
            },
            || MultiLaneControlError::StalePublication {
                service: name.clone(),
            },
            || MultiLaneControlError::MutationClosed {
                service: name.clone(),
            },
        )
    }

    pub(super) fn withdraw_exact_name(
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
        let owner_ptr = Arc::as_ptr(fiber);
        let Some(realms) = state.slots_by_fiber.get(&(owner_ptr as usize)) else {
            return Vec::new();
        };
        realms
            .iter()
            .flat_map(|(key, names)| names.iter().map(move |name| (*key, name)))
            .filter_map(|(key, name)| {
                let slot = state.get_slot(key, name.as_str())?;
                std::ptr::eq(slot.owner.as_ptr(), owner_ptr)
                    .then(|| (name.as_str().to_owned(), key))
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
        let owner_ptr = Arc::as_ptr(fiber);
        let visibility = state
            .slots_by_fiber
            .get(&(owner_ptr as usize))
            .map(|realms| {
                realms
                    .iter()
                    .flat_map(|(key, names)| names.iter().map(move |name| (*key, name)))
                    .filter_map(|(key, name)| {
                        let slot = state.get_slot(key, name.as_str())?;
                        std::ptr::eq(slot.owner.as_ptr(), owner_ptr).then(|| {
                            ServiceVisibilityOccurrence {
                                service: name.as_str().to_owned(),
                                realm: key,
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
pub(super) struct ReplacedLanes {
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
    pub(crate) portable: Option<(PortableContract, crate::codec::WireCodecMask)>,
}

pub(crate) struct ServiceOccurrenceSnapshot {
    pub(crate) id: ServiceOccurrenceId,
    pub(crate) service: String,
    pub(crate) realm: RealmKey,
    pub(crate) provider: crate::fiber::FiberId,
    pub(crate) visible: bool,
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable: Option<(PortableContract, crate::codec::WireCodecMask)>,
}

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

    fn indexed_slot_count(state: &ServiceState, owner_ptr: usize) -> Option<usize> {
        state
            .slots_by_fiber
            .get(&owner_ptr)
            .map(|realms| realms.values().map(std::collections::HashSet::len).sum())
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
                indexed_slot_count(&state, root_ptr),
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
            assert_eq!(indexed_slot_count(&state, root_ptr), Some(2));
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

    crate::test_harness::cordis_test! {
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
            #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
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
            .install(
                &root.root,
                &dead_fiber,
                &mut dead_slot,
                key,
                &name,
                BindingMode::SingleLane,
            )
            .unwrap();
        assert_eq!(
            indexed_slot_count(&root.root.services.state.read(), dead_ptr),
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
                indexed_slot_count(&state, Arc::as_ptr(root.fiber()) as usize),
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
                #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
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
                .install(
                    &root.root,
                    &ephemeral,
                    &mut slot,
                    key,
                    &name,
                    BindingMode::SingleLane,
                )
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
            assert_eq!(indexed_slot_count(&state, root_ptr), Some(1));
        }
        replacement2.remove().unwrap();
    }
    }

    use crate::test_harness::{self as harness, SplitMix64, cordis_test};

    cordis_test! {
        async fn splitmix64_multi_fiber_slot_index_parity_holds() {
            use std::collections::{BTreeMap, HashMap, HashSet};

            struct SlotWorker(Arc<parking_lot::Mutex<Option<Context>>>);
            impl crate::Plugin for SlotWorker {
                type Config = ();
                type Input = ();
                type PrepareError = std::convert::Infallible;
                type ApplyError = std::convert::Infallible;
                fn prepare(&self, (): ()) -> Result<(), std::convert::Infallible> {
                    Ok(())
                }
                async fn apply(&self, ctx: Context, (): &()) -> Result<(), std::convert::Infallible> {
                    *self.0.lock() = Some(ctx);
                    Ok(())
                }
            }

            struct SvcC;
            impl crate::service::Service for SvcC {
                const NAME: &'static str = "slot-index-c";
            }

            let root = Context::new();
            let alt_realm = root.new_service_realm();
            let mut workers = Vec::new();
            for _ in 0..4 {
                let slot = Arc::new(parking_lot::Mutex::new(None));
                let h = root
                    .spawn(crate::PreparedPlugin::from_input(SlotWorker(slot.clone()), ()))
                    .await
                    .unwrap();
                let ctx = slot.lock().take().unwrap();
                workers.push((h, ctx));
            }

            let mut active_pubs: BTreeMap<(usize, usize), Box<dyn FnOnce() + Send>> =
                BTreeMap::new();
            let mut rng = SplitMix64::new(0x5107_14DE_2026_0020);

            for step in 0..150 {
                let r_idx = rng.next_range(2);
                let s_idx = rng.next_range(3);
                let key = (r_idx, s_idx);
                if let Some(remove_fn) = active_pubs.remove(&key) {
                    remove_fn();
                } else {
                    let w_idx = rng.next_range(workers.len());
                    let svc_name = match s_idx {
                        0 => SvcA::NAME,
                        1 => SvcB::NAME,
                        _ => SvcC::NAME,
                    };
                    let base_ctx = if r_idx == 0 {
                        workers[w_idx].1.clone()
                    } else {
                        workers[w_idx]
                            .1
                            .with_service_realms([(svc_name, alt_realm.clone())])
                            .unwrap()
                    };
                    let remove_box: Box<dyn FnOnce() + Send> = match s_idx {
                        0 => {
                            let p = base_ctx.provide(Arc::new(SvcA)).unwrap();
                            Box::new(move || p.remove().unwrap())
                        }
                        1 => {
                            let p = base_ctx.provide(Arc::new(SvcB)).unwrap();
                            Box::new(move || p.remove().unwrap())
                        }
                        _ => {
                            let p = base_ctx.provide(Arc::new(SvcC)).unwrap();
                            Box::new(move || p.remove().unwrap())
                        }
                    };
                    active_pubs.insert(key, remove_box);
                }

                let state = root.root.services.state.read();
                let mut expected_by_fiber: HashMap<usize, HashSet<(RealmKey, String)>> =
                    HashMap::new();
                for (&rk, inner) in &state.slots {
                    assert!(!inner.is_empty(), "step {step}: empty realm map retained");
                    for (sname, slot) in inner {
                        if let Some(owner) = slot.owner.upgrade() {
                            expected_by_fiber
                                .entry(Arc::as_ptr(&owner) as usize)
                                .or_default()
                                .insert((rk, sname.as_str().to_owned()));
                        }
                    }
                }
                let mut actual_by_fiber: HashMap<usize, HashSet<(RealmKey, String)>> =
                    HashMap::new();
                for (&fptr, by_realm) in &state.slots_by_fiber {
                    assert!(!by_realm.is_empty(), "step {step}: empty fiber bucket");
                    for (&rk, names) in by_realm {
                        assert!(!names.is_empty(), "step {step}: empty realm set in fiber bucket");
                        for n in names {
                            actual_by_fiber
                                .entry(fptr)
                                .or_default()
                                .insert((rk, n.as_str().to_owned()));
                        }
                    }
                }
                assert_eq!(actual_by_fiber, expected_by_fiber, "step {step}: slots_by_fiber mismatch");
            }

            for (_, remove_fn) in active_pubs {
                remove_fn();
            }
            for (h, _) in workers {
                h.dispose().await.unwrap();
            }
            let state = root.root.services.state.read();
            assert!(state.slots.is_empty());
            assert!(state.slots_by_fiber.is_empty());
        }
    }
}
