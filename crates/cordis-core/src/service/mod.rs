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
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use std::hash::Hash;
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
mod lanes;
mod publication;
mod realm;
mod slot;

#[cfg(feature = "internal-api")]
pub use lanes::*;
pub use publication::*;
pub use realm::*;
pub(crate) use slot::*;
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use lanes::PortableAdmissionTarget;
#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
use lanes::PortableInvocationRetirement;

#[cfg(test)]
mod semantic_commit_tests;

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) mod portable_admission_tests;


#[cfg(feature = "internal-api")]
pub(crate) async fn await_dependents_acyclic(
    root: &std::sync::Arc<crate::context::Root>,
    owner: &std::sync::Arc<crate::fiber::Fiber>,
    edges: &[(String, crate::context::RealmKey)],
) {
    struct DrainWaitGuard<'a> {
        root: &'a crate::context::Root,
        owner_ptr: usize,
    }
    impl Drop for DrainWaitGuard<'_> {
        fn drop(&mut self) {
            self.root.service_drain_waits.lock().remove(&self.owner_ptr);
        }
    }
    let owner_ptr = std::sync::Arc::as_ptr(owner) as usize;
    for dependent in root.dependents_for_edges(edges) {
        if std::sync::Arc::ptr_eq(owner, &dependent) {
            continue;
        }
        let dep_ptr = std::sync::Arc::as_ptr(&dependent) as usize;
        let would_cycle = {
            let mut waits = root.service_drain_waits.lock();
            let mut cursor = Some(dep_ptr);
            let mut cycle = false;
            while let Some(node) = cursor {
                if node == owner_ptr {
                    cycle = true;
                    break;
                }
                cursor = waits.get(&node).copied();
            }
            if !cycle {
                waits.insert(owner_ptr, dep_ptr);
            }
            cycle
        };
        if would_cycle {
            continue;
        }
        let _guard = DrainWaitGuard { root, owner_ptr };
        let _ = crate::fiber::FiberHandle::new(dependent).ready().await;
    }
}
