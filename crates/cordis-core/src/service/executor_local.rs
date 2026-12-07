//! Opaque Service values and contract coordinates within one execution domain.

use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    sync::Arc,
};
#[cfg(feature = "internal-api")]
use {super::Fiber, std::sync::Weak};

/// Exact contract identity for an opaque value that stays inside one executor
/// compatibility domain.
#[cfg_attr(not(feature = "internal-api"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExecutorLocalContract {
    executor_family: Arc<str>,
    binding_abi: Arc<str>,
    local_contract: Arc<str>,
}

#[cfg_attr(not(feature = "internal-api"), allow(dead_code))]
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

/// An owned, Runtime-usable Service name.
///
/// Native [`super::Service`] implementations continue to use their static `NAME`.
/// Foreign adapters use this type so a runtime name never has to be leaked to
/// obtain a `'static` reference.
#[derive(Clone, Eq)]
pub struct ServiceName(Arc<str>);

impl ServiceName {
    /// Own one exact Service name.
    #[cfg(feature = "internal-api")]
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

/// Opaque, generation-bound identity of one executor-local value.
///
/// The engine keeps the actual object/function/resource in its compatibility
/// domain. Core stores only this identity in the authoritative Service
/// occurrence; it never downcasts or serializes the engine value. A value is
/// issued by one `ForeignContextCapability`
/// generation and must be explicitly rebound to obtain a wrapper for a later
/// generation. Clones never acquire new lifecycle authority.
#[derive(Clone)]
#[cfg(feature = "internal-api")]
pub struct ExecutorLocalValue {
    pub(super) identity: Arc<()>,
    contract: ExecutorLocalContract,
    #[cfg(feature = "internal-api")]
    pub(super) owner: Weak<Fiber>,
    #[cfg(feature = "internal-api")]
    pub(super) owner_generation: crate::fiber::GenerationId,
}

#[cfg(feature = "internal-api")]
impl ExecutorLocalValue {
    #[cfg(feature = "internal-api")]
    pub(super) fn bound(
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

#[cfg(feature = "internal-api")]
impl PartialEq for ExecutorLocalValue {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

#[cfg(feature = "internal-api")]
impl Eq for ExecutorLocalValue {}

#[cfg(feature = "internal-api")]
impl Hash for ExecutorLocalValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.identity), state);
    }
}

/// Failure to dereference one executor-local value wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[cfg(feature = "internal-api")]
pub enum ExecutorLocalValueError {
    /// The generation that issued this wrapper is closed or replaced.
    #[error("the executor-local value generation is stale")]
    StaleGeneration,
}

#[cfg(feature = "internal-api")]
impl std::fmt::Debug for ExecutorLocalValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ExecutorLocalValue(..)")
    }
}

/// Failure to resolve or use one exact executor-local Service occurrence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[cfg(feature = "internal-api")]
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
#[cfg(feature = "internal-api")]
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
#[cfg(feature = "internal-api")]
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
#[cfg(feature = "internal-api")]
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
