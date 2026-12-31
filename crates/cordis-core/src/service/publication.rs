use super::*;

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
        let cleanup_services = root.services.clone();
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
                    codec_mask: crate::event::WireCodecMask::EMPTY,
                    contract_fingerprint: None,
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
                cleanup_services.withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            }),
            &mut step,
        );
        let (cleanup, ()) = committed.map_err(|_| match step.refusal {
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
                    portable: Some((contract, crate::codec::WireCodecMask::EMPTY)),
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
            contract_fingerprint: target.contract_fingerprint,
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
        if !std::ptr::eq(value.owner.as_ptr(), Arc::as_ptr(&owner))
            || value.owner_generation != generation
        {
            return Err(ExecutorLocalPublishError::ValueGenerationMismatch { service: name });
        }
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = Arc::downgrade(&root);
        let cleanup_services = root.services.clone();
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
                #[cfg(feature = "experimental-foreign")]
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
                    crate::service::await_dependents_acyclic(&cleanup_root, &owner, &edge).await;
                }
                cleanup_services.withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            }),
            &mut step,
        );
        let cleanup = match committed {
            Ok((cleanup, ())) => cleanup,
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
        if !std::ptr::eq(value.owner.as_ptr(), Arc::as_ptr(&owner))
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
    #[cfg(feature = "internal-api")]
    pub(crate) fn detach_root_lifetime(self) {
        let claimed = self
            .owner
            .upgrade()
            .and_then(|fiber| fiber.remove_disposable(self.cleanup));
        drop(claimed);
    }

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

    pub(super) fn provide_for_generation<S: Service>(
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
        let cleanup_services = self.root.services.clone();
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
                #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
                generation: slot_generation.clone(),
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
            cleanup_services.withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
        });
        #[cfg(feature = "internal-api")]
        let commit_generation = crate::gated::RegistrationGeneration::Exact(slot_generation);
        #[cfg(not(feature = "internal-api"))]
        let commit_generation = generation;
        let committed =
            crate::gated::push_gated_for(&fiber, commit_generation, cleanup_obligation, &mut step);
        let cleanup = match committed {
            Ok((cleanup, ())) => cleanup,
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

    /// Publish a service on `self`'s fiber while atomically gating on a
    /// foreign caller's exact generation under both fibers' `service_mutation_gate`
    /// locks (`publish_bilateral`).
    #[cfg(feature = "internal-api")]
    pub(crate) fn provide_with_caller_gate<S: Service>(
        &self,
        caller_fiber: &Arc<crate::fiber::Fiber>,
        caller_generation: &crate::fiber::GenerationId,
        value: Arc<S>,
    ) -> std::result::Result<
        std::result::Result<ServicePublication<S>, ServicePublishError>,
        crate::context::StaleForeignGeneration,
    > {
        let fiber = self.fiber().clone();
        let Ok(slot_generation) = fiber.capture_generation() else {
            return Ok(Err(ServicePublishError::InactiveContext));
        };
        let key = self.isolate_key(S::NAME);
        let name = ServiceName::from(S::NAME);
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_services = self.root.services.clone();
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
                #[cfg(feature = "experimental-foreign")]
                generation: slot_generation.clone(),
                occurrence_id: occurrence.clone(),
                native: Some((std::any::TypeId::of::<S>(), value)),
                executor_local: None,
                #[cfg(feature = "experimental-foreign")]
                portable: None,
            }),
            evicted: None,
            drift: None,
            refusal: None,
        };
        let cleanup_obligation = crate::effect::sync_cleanup(move || {
            cleanup_services.withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
        });
        let committed = crate::gated::push_gated_bilateral_generation_classified(
            caller_fiber,
            caller_generation,
            &fiber,
            &slot_generation,
            cleanup_obligation,
            &mut step,
        );
        let cleanup = match committed {
            Ok((cleanup, ())) => cleanup,
            Err(crate::gated::BilateralGatedError::ConsumerInactive) => {
                return Err(crate::context::StaleForeignGeneration);
            }
            Err(crate::gated::BilateralGatedError::ProviderInactive) => {
                return Ok(Err(ServicePublishError::InactiveContext));
            }
            #[cfg(feature = "experimental-foreign")]
            Err(crate::gated::BilateralGatedError::OwnerObligationLost) => {
                return Ok(Err(ServicePublishError::InactiveContext));
            }
            Err(crate::gated::BilateralGatedError::PublishRefused(_)) => {
                return Ok(Err(match step.refusal.take() {
                    Some(ServiceInstallRefusal::Duplicate) => {
                        ServicePublishError::DuplicatePublication { service: S::NAME }
                    }
                    Some(ServiceInstallRefusal::ContractMismatch) => {
                        ServicePublishError::ContractMismatch { service: S::NAME }
                    }
                    None => ServicePublishError::InactiveContext,
                }));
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
                    service: S::NAME.to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), key),
                    previous: None,
                    current: Some(crate::observation::ServicePublicationId(occurrence.clone())),
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
                },
            );
        }

        Ok(Ok(ServicePublication {
            root: self.root.clone(),
            key,
            occurrence,
            owner: Arc::downgrade(&fiber),
            cleanup,
            _service: std::marker::PhantomData,
        }))
    }

    /// Resolve only the exact Service slot selected by this Context's isolate
    /// axis. InjectSpec membership is irrelevant and no fallback/provider
    /// predicate is consulted.
    pub fn try_service<S: Service>(&self) -> std::result::Result<Arc<S>, ServiceLookupError> {
        let key = self.isolate_key(S::NAME);
        self.root.services.visible_value::<S>(key)
    }
}

#[cfg(all(test, feature = "internal-api"))]
mod detach_root_lifetime_tests {
    use std::sync::Arc;

    use super::*;

    struct DetachedRootSvc(u32);

    impl Service for DetachedRootSvc {
        const NAME: &'static str = "publication/detached-root-svc";
    }

    #[test]
    fn detach_root_lifetime_removes_owner_disposable_without_withdrawing_service() {
        let root = Context::new();
        let publication = root
            .provide_for_generation(
                Arc::new(DetachedRootSvc(42)),
                crate::gated::RegistrationGeneration::Current,
            )
            .unwrap();
        let cleanup_token = publication.cleanup;
        publication.detach_root_lifetime();

        assert!(
            root.fiber().remove_disposable(cleanup_token).is_none(),
            "detach_root_lifetime must disarm the owner fiber cleanup obligation"
        );
        assert_eq!(
            root.try_service::<DetachedRootSvc>().unwrap().0,
            42,
            "detaching root lifetime must leave the published service visible"
        );
    }
}
