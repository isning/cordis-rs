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
#[cfg(any(
    all(test, feature = "experimental-foreign"),
    all(feature = "internal-api", feature = "experimental-foreign")
))]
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
#[cfg(not(feature = "internal-api"))]
pub(crate) use executor_local::ServiceName;
#[cfg(feature = "internal-api")]
pub use executor_local::*;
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
        crate::test_barrier_wait(&probe.reached);
        crate::test_barrier_wait(&probe.resume);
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
        crate::test_barrier_wait(&probe.reached);
        crate::test_barrier_wait(&probe.resume);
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
        crate::test_barrier_wait(&probe.reached);
        crate::test_barrier_wait(&probe.resume);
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

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
use lanes::PortableAdmissionTarget;
#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
use lanes::PortableInvocationRetirement;
#[cfg(feature = "internal-api")]
pub use lanes::*;
pub use publication::*;
pub use realm::*;
pub(crate) use slot::*;

#[cfg(test)]
mod semantic_commit_tests;

#[cfg(all(test, feature = "internal-api", feature = "experimental-foreign"))]
pub(crate) mod portable_admission_tests;

#[cfg(feature = "internal-api")]
#[derive(Default)]
pub(crate) struct DrainWaitGraph(
    parking_lot::Mutex<HashMap<usize, std::collections::BTreeMap<usize, usize>>>,
);

#[cfg(feature = "internal-api")]
pub(crate) struct DrainWaitGuard<'a> {
    graph: &'a DrainWaitGraph,
    owner_ptr: usize,
    dep_ptr: usize,
}

#[cfg(feature = "internal-api")]
impl Drop for DrainWaitGuard<'_> {
    fn drop(&mut self) {
        let mut adj = self.graph.0.lock();
        let targets = adj
            .get_mut(&self.owner_ptr)
            .expect("DrainWaitGuard owns one origin bucket");
        let count = targets
            .get_mut(&self.dep_ptr)
            .expect("DrainWaitGuard owns one edge refcount");
        *count = count
            .checked_sub(1)
            .expect("DrainWaitGraph edge reference count underflow");
        if *count == 0 {
            targets.remove(&self.dep_ptr);
        }
        if targets.is_empty() {
            adj.remove(&self.owner_ptr);
        }
    }
}

#[cfg(feature = "internal-api")]
impl DrainWaitGraph {
    pub(crate) fn try_acquire(
        &self,
        owner_ptr: usize,
        dep_ptr: usize,
    ) -> Option<DrainWaitGuard<'_>> {
        if owner_ptr == dep_ptr {
            return None;
        }
        let mut adj = self.0.lock();
        if Self::reaches(&adj, dep_ptr, owner_ptr) {
            return None;
        }
        let count = adj
            .entry(owner_ptr)
            .or_default()
            .entry(dep_ptr)
            .or_insert(0);
        *count = count
            .checked_add(1)
            .expect("DrainWaitGraph edge reference count overflow");
        Some(DrainWaitGuard {
            graph: self,
            owner_ptr,
            dep_ptr,
        })
    }

    fn reaches(
        adj: &HashMap<usize, std::collections::BTreeMap<usize, usize>>,
        from: usize,
        target: usize,
    ) -> bool {
        let mut stack = vec![from];
        let mut visited = std::collections::HashSet::new();
        while let Some(node) = stack.pop() {
            if node == target {
                return true;
            }
            if visited.insert(node)
                && let Some(neighbors) = adj.get(&node)
            {
                stack.extend(neighbors.keys().copied());
            }
        }
        false
    }
}

#[cfg(feature = "internal-api")]
pub(crate) async fn await_dependents_acyclic(
    root: &std::sync::Weak<crate::context::Root>,
    owner: &std::sync::Arc<crate::fiber::Fiber>,
    edges: &[(String, crate::context::RealmKey)],
) {
    let Some(root) = root.upgrade() else {
        return;
    };
    let owner_ptr = std::sync::Arc::as_ptr(owner) as usize;
    for dependent in root.dependents_for_edges(edges) {
        if std::sync::Arc::ptr_eq(owner, &dependent) {
            continue;
        }
        let dep_ptr = std::sync::Arc::as_ptr(&dependent) as usize;
        let Some(_guard) = root.service_drain_waits.try_acquire(owner_ptr, dep_ptr) else {
            continue;
        };
        let _ = crate::fiber::FiberHandle::new(dependent).ready().await;
    }
}

#[cfg(all(test, feature = "internal-api"))]
mod drain_wait_graph_tests {
    use super::DrainWaitGraph;

    #[test]
    fn drain_wait_graph_admits_diamond_dag_tracks_parallel_refcounts_and_rejects_cycles() {
        let graph = DrainWaitGraph::default();
        assert!(
            graph.try_acquire(10, 10).is_none(),
            "self-wait must fail closed"
        );

        let ab_first = graph.try_acquire(1, 2).expect("1 -> 2");
        let ab_second = graph.try_acquire(1, 2).expect("1 -> 2 parallel edge");
        let _ac = graph.try_acquire(1, 3).expect("1 -> 3");
        let _bd = graph.try_acquire(2, 4).expect("2 -> 4");
        let _cd = graph.try_acquire(3, 4).expect("3 -> 4 diamond join");

        assert!(graph.try_acquire(2, 1).is_none(), "2 -> 1 closes 2-cycle");
        assert!(
            graph.try_acquire(4, 1).is_none(),
            "4 -> 1 closes 3-hop cycle"
        );

        drop(ab_first);
        assert!(
            graph.try_acquire(2, 1).is_none(),
            "dropping one parallel edge must preserve sibling edge"
        );
        drop(ab_second);
        assert!(
            graph.try_acquire(4, 1).is_none(),
            "path 1 -> 3 -> 4 remains active"
        );
        let ba = graph.try_acquire(2, 1).expect("2 -> 1 now acyclic");
        drop(ba);
    }

    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness::{self as harness, cordis_test};

    #[cfg(not(target_family = "wasm"))]
    cordis_test! {
        async fn await_dependents_acyclic_holds_provider_teardown_until_dependent_settles() {
            use crate::service::{Service, ServicePublication};
            use crate::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin};
            use parking_lot::Mutex;
            use std::convert::Infallible;
            use std::sync::Arc;
            use tokio::sync::Notify;

            struct DrainSvc;
            impl Service for DrainSvc {
                const NAME: &'static str = "test.local.drain";
            }

            struct LocalProvider {
                pub_slot: Arc<Mutex<Option<ServicePublication<DrainSvc>>>>,
            }
            impl Plugin for LocalProvider {
                type Config = ();
                type Input = ();
                type PrepareError = Infallible;
                type ApplyError = Infallible;

                fn prepare(&self, (): ()) -> Result<(), Infallible> {
                    Ok(())
                }

                async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
                    let pub_handle = ctx.provide(Arc::new(DrainSvc)).unwrap();
                    *self.pub_slot.lock() = Some(pub_handle);
                    Ok(())
                }
            }

            struct SlowConsumer {
                entered_cleanup: Arc<Notify>,
                release_cleanup: Arc<Notify>,
            }
            impl Plugin for SlowConsumer {
                type Config = ();
                type Input = ();
                type PrepareError = Infallible;
                type ApplyError = Infallible;

                fn inject(&self) -> InjectSpec {
                    InjectSpec::none().require(DrainSvc::NAME)
                }

                fn prepare(&self, (): ()) -> Result<(), Infallible> {
                    Ok(())
                }

                async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
                    let entered = Arc::clone(&self.entered_cleanup);
                    let release = Arc::clone(&self.release_cleanup);
                    ctx.effect(move || async move {
                        entered.notify_one();
                        release.notified().await;
                    })
                    .unwrap();
                    Ok(())
                }
            }

            let root = Context::new();
            let pub_slot = Arc::new(Mutex::new(None));
            let entered_cleanup = Arc::new(Notify::new());
            let release_cleanup = Arc::new(Notify::new());

            let provider = root
                .spawn(PreparedPlugin::from_input(
                    LocalProvider {
                        pub_slot: Arc::clone(&pub_slot),
                    },
                    (),
                ))
                .await
                .unwrap();
            let consumer = root
                .spawn(PreparedPlugin::from_input(
                    SlowConsumer {
                        entered_cleanup: Arc::clone(&entered_cleanup),
                        release_cleanup: Arc::clone(&release_cleanup),
                    },
                    (),
                ))
                .await
                .unwrap();
            assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

            let provider_fiber = Arc::clone(&provider.fiber);
            let consumer_fiber = Arc::clone(&consumer.fiber);
            let owner_ptr = Arc::as_ptr(&provider_fiber) as usize;
            let dep_ptr = Arc::as_ptr(&consumer_fiber) as usize;

            let entered_wait = entered_cleanup.notified();
            tokio::pin!(entered_wait);
            entered_wait.as_mut().enable();
            pub_slot.lock().take().unwrap().remove().unwrap();
            entered_wait.await;

            let edges = [(
                DrainSvc::NAME.to_owned(),
                crate::context::RealmKey::DEFAULT,
            )];
            let weak_root = Arc::downgrade(&root.root);
            super::await_dependents_acyclic(&std::sync::Weak::new(), &consumer_fiber, &edges).await;
            super::await_dependents_acyclic(&weak_root, &consumer_fiber, &edges).await;

            let mut wait_dep = Box::pin(super::await_dependents_acyclic(
                &weak_root,
                &provider_fiber,
                &edges,
            ));
            assert!(
                futures::poll!(wait_dep.as_mut()).is_pending(),
                "await_dependents_acyclic must wait while dependent fiber is settling"
            );
            assert!(
                root.root
                    .service_drain_waits
                    .try_acquire(dep_ptr, owner_ptr)
                    .is_none(),
                "active drain wait edge must reject reverse cycle dep -> owner"
            );
            super::await_dependents_acyclic(&weak_root, &consumer_fiber, &edges).await;

            release_cleanup.notify_one();
            wait_dep.await;
            assert_eq!(consumer.ready().await.unwrap(), FiberState::Pending);
            assert!(
                root.root
                    .service_drain_waits
                    .try_acquire(dep_ptr, owner_ptr)
                    .is_some(),
                "settled drain wait must release DrainWaitGuard"
            );
            consumer.dispose().await.unwrap();
            provider.dispose().await.unwrap();
        }
    }
}
