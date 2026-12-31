//! Issue 36/37 fresh-era replacement and incomplete-successor conformance evidence.

use crate::harness::{self, cordis_test};

use crate::common;

use cordis_core::event::{Routing, observer_sync};
use cordis_core::lifecycle::{
    EraSwapError, EraSwapFailure, FiberHandle, FiberState, LifecycleOperation, PluginFailureKind,
};
use cordis_core::service::{ServiceControlError, ServicePublication};
use cordis_core::{Context, Event, InjectSpec, Plugin, PreparedChange, PreparedPlugin, Service};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{convert::Infallible, future::Future, sync::Arc};

#[derive(Clone)]
struct Probe {
    seen: Arc<Mutex<Vec<u8>>>,
}

impl Plugin for Probe {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, config: u8) -> Result<u8, Infallible> {
        Ok(config)
    }
    fn apply(
        &self,
        _ctx: Context,
        input: &u8,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        self.seen.lock().push(*input);
        std::future::ready(Ok(()))
    }
}

cordis_test! {
    async fn replacement_breaks_identity_while_update_and_restart_do_not() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let old = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        let old_id = old.id();
        old.restart().await.unwrap();
        assert_eq!(old.id(), old_id);
        old.update(PreparedChange::from_input::<Probe>(2))
            .await
            .unwrap();
        assert_eq!(old.id(), old_id);
        let successor = old
            .era_swap(PreparedChange::from_input::<Probe>(3))
            .await
            .unwrap();
        assert_eq!(old.state(), FiberState::Disposed);
        assert_ne!(successor.id(), old_id);
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![1, 1, 2, 3]);
    }
}

cordis_test! {
    async fn closed_source_refuses_without_respawn() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let old = ctx
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        old.dispose().await.unwrap();
        let err = old
            .era_swap(PreparedChange::from_input::<Probe>(2))
            .await
            .unwrap_err();
        assert!(matches!(err, EraSwapError::Closed));
        assert_eq!(*seen.lock(), vec![1]);
    }
}

struct Pulse;
impl Event for Pulse {
    const NAME: &'static str = "issue36/pulse";
    type Args = ();
    type Output = ();
}

#[derive(Debug)]
struct EraValue(u8);
impl Service for EraValue {
    const NAME: &'static str = "issue36/era-value";
}

struct Child;
impl Plugin for Child {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn apply(&self, _: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        std::future::ready(Ok(()))
    }
}

struct EraProbe {
    contexts: Arc<Mutex<Vec<Context>>>,
    hits: Arc<AtomicUsize>,
    cleanups: Arc<AtomicUsize>,
    publications: Arc<Mutex<Vec<ServicePublication<EraValue>>>>,
    child: Arc<Mutex<Option<FiberHandle>>>,
    spawned_child: Arc<AtomicBool>,
}

impl Plugin for EraProbe {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }
    fn apply(
        &self,
        ctx: Context,
        value: &u8,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let value = *value;
        let contexts = self.contexts.clone();
        let hits = self.hits.clone();
        let cleanups = self.cleanups.clone();
        let publications = self.publications.clone();
        let child = self.child.clone();
        let spawned_child = self.spawned_child.clone();
        async move {
            contexts.lock().push(ctx.clone());
            ctx.on::<Pulse, _>(observer_sync(move |_, _| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            }))
            .unwrap();
            publications
                .lock()
                .push(ctx.provide(Arc::new(EraValue(value))).unwrap());
            ctx.effect_sync(move || {
                cleanups.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
            if !spawned_child.swap(true, Ordering::SeqCst) {
                let spawned = ctx
                    .with_child_scope()
                    .spawn(PreparedPlugin::from_input(Child, ()))
                    .await
                    .unwrap();
                *child.lock() = Some(spawned);
            }
            Ok(())
        }
    }
}

cordis_test! {
    async fn successor_gets_sibling_scope_and_fresh_generation_resources_without_cascading_children() {
        let root = Context::new();
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let cleanups = Arc::new(AtomicUsize::new(0));
        let publications = Arc::new(Mutex::new(Vec::new()));
        let child = Arc::new(Mutex::new(None));
        let spawned_child = Arc::new(AtomicBool::new(false));
        let old = root
            .spawn(PreparedPlugin::from_input(
                EraProbe {
                    contexts: contexts.clone(),
                    hits: hits.clone(),
                    cleanups: cleanups.clone(),
                    publications: publications.clone(),
                    child: child.clone(),
                    spawned_child,
                },
                1,
            ))
            .await
            .unwrap();
        let old_descendant = contexts.lock()[0].with_child_scope().scope();
        let child_fiber_handle = child.lock().as_ref().unwrap().clone();

        let successor = old
            .era_swap(PreparedChange::from_input::<EraProbe>(2))
            .await
            .unwrap();
        assert_eq!(
            cleanups.load(Ordering::SeqCst),
            1,
            "old generation effects drained exactly once"
        );
        assert_eq!(
            child_fiber_handle.state(),
            FiberState::Active,
            "spawned Fibers are not cascaded"
        );
        assert_eq!(
            root.try_service::<EraValue>().unwrap().0,
            2,
            "new publication is visible only after old withdrawal"
        );
        assert!(matches!(
            publications.lock()[0].set(Arc::new(EraValue(9))),
            Err(ServiceControlError::StalePublication { .. })
        ));

        root.emit::<Pulse>(Routing::Scoped(old_descendant), ())
            .await
            .unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "old registration is gone and successor is not migrated into old Scope descendants"
        );
        let successor_scope = contexts.lock()[1].scope();
        root.emit::<Pulse>(Routing::Scoped(successor_scope), ())
            .await
            .unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "successor owns a fresh sibling-era scoped registration"
        );
        assert_ne!(successor.id(), old.id());
    }
}

struct WantsEraValue {
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Plugin for WantsEraValue {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(EraValue::NAME)
    }
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn apply(&self, ctx: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        let seen = self.seen.clone();
        async move {
            seen.lock().push(ctx.try_service::<EraValue>().unwrap().0);
            Ok(())
        }
    }
}

cordis_test! {
    async fn return_waits_for_dependents_to_converge_to_the_successors_current_publication() {
        let root = Context::new();
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let provider = root
            .spawn(PreparedPlugin::from_input(
                EraProbe {
                    contexts,
                    hits: Arc::new(AtomicUsize::new(0)),
                    cleanups: Arc::new(AtomicUsize::new(0)),
                    publications: Arc::new(Mutex::new(Vec::new())),
                    child: Arc::new(Mutex::new(None)),
                    spawned_child: Arc::new(AtomicBool::new(true)),
                },
                1,
            ))
            .await
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                WantsEraValue { seen: seen.clone() },
                (),
            ))
            .await
            .unwrap();
        assert_eq!(*seen.lock(), vec![1]);

        let successor = provider
            .era_swap(PreparedChange::from_input::<EraProbe>(2))
            .await
            .unwrap();
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(
            dependent.state(),
            FiberState::Active,
            "handoff waits for final dependent quiescence"
        );
        assert_eq!(
            seen.lock().last().copied(),
            Some(2),
            "dependent converged to the successor occurrence, not intermediate absence"
        );
    }
}

cordis_test! {
    async fn racing_replacements_claim_one_live_source_and_attempt_one_successor() {
        let root = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let old = root
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            old.era_swap(PreparedChange::from_input::<Probe>(2)),
            old.era_swap(PreparedChange::from_input::<Probe>(3)),
        );
        let successes = usize::from(a.is_ok()) + usize::from(b.is_ok());
        assert_eq!(successes, 1);
        let loser = if let Err(error) = &a {
            error
        } else {
            b.as_ref().unwrap_err()
        };
        assert!(matches!(loser, EraSwapError::Closed));
        assert_eq!(
            seen.lock().len(),
            2,
            "only the source and one successor apply ran"
        );
    }
}

struct GatedEraProvider {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl Plugin for GatedEraProvider {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }
    fn apply(
        &self,
        ctx: Context,
        value: &u8,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let value = *value;
        let entered = self.entered.clone();
        let release = self.release.clone();
        async move {
            let _publication = ctx.provide(Arc::new(EraValue(value))).unwrap();
            if value == 2 {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        }
    }
}

cordis_test! {
    async fn mid_swap_dependent_is_included_by_the_fresh_final_query() {
        let root = Context::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let old = root
            .spawn(PreparedPlugin::from_input(
                GatedEraProvider {
                    entered: entered.clone(),
                    release: release.clone(),
                },
                1,
            ))
            .await
            .unwrap();

        let swap = tokio::spawn({
            let old = old.clone();
            async move {
                old.era_swap(PreparedChange::from_input::<GatedEraProvider>(2))
                    .await
            }
        });
        entered.notified().await;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                WantsEraValue { seen: seen.clone() },
                (),
            ))
            .await
            .unwrap();
        assert_eq!(
            dependent.state(),
            FiberState::Pending,
            "the successor publication is still Loading and therefore invisible"
        );
        release.notify_one();

        let successor = swap.await.unwrap().unwrap();
        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(
            dependent.state(),
            FiberState::Active,
            "the final fresh affected query includes a dependent created mid-swap"
        );
        assert_eq!(seen.lock().last().copied(), Some(2));
    }
}

struct RecursiveEra {
    fiber_handle: Arc<Mutex<Option<FiberHandle>>>,
    refused: Arc<AtomicBool>,
}
impl Plugin for RecursiveEra {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn apply(&self, _: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        let fiber_handle = self.fiber_handle.clone();
        let refused = self.refused.clone();
        async move {
            let current = fiber_handle.lock().clone();
            if let Some(current) = current {
                let error = current
                    .era_swap(PreparedChange::from_input::<RecursiveEra>(()))
                    .await
                    .unwrap_err();
                match error {
                    EraSwapError::Recursion(recursion) => {
                        assert_eq!(recursion.operation(), LifecycleOperation::EraSwap);
                        assert_eq!(recursion.fiber_id(), &current.id());
                        refused.store(true, Ordering::SeqCst);
                    }
                    other => panic!("expected typed era recursion refusal, got {other:?}"),
                }
            }
            Ok(())
        }
    }
}

cordis_test! {
    async fn source_settle_recursion_is_preflight_and_leaves_the_era_intact() {
        let root = Context::new();
        let fiber_handle_cell = Arc::new(Mutex::new(None));
        let refused = Arc::new(AtomicBool::new(false));
        let fiber_handle = root
            .spawn(PreparedPlugin::from_input(
                RecursiveEra {
                    fiber_handle: fiber_handle_cell.clone(),
                    refused: refused.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        *fiber_handle_cell.lock() = Some(fiber_handle.clone());
        fiber_handle.restart().await.unwrap();
        assert!(refused.load(Ordering::SeqCst));
        assert_eq!(fiber_handle.state(), FiberState::Active);
    }
}

struct OrderedEra {
    old_cleaned: Arc<AtomicBool>,
    successor_saw_clean: Arc<AtomicBool>,
}
impl Plugin for OrderedEra {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, value: u8) -> Result<u8, Infallible> {
        Ok(value)
    }
    fn apply(
        &self,
        ctx: Context,
        value: &u8,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let value = *value;
        let old_cleaned = self.old_cleaned.clone();
        let successor_saw_clean = self.successor_saw_clean.clone();
        async move {
            if value == 1 {
                ctx.effect_sync(move || {
                    old_cleaned.store(true, Ordering::SeqCst);
                })
                .unwrap();
            } else {
                successor_saw_clean.store(old_cleaned.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            Ok(())
        }
    }
}

cordis_test! {
    async fn old_terminal_cleanup_precedes_successor_apply() {
        let root = Context::new();
        let old_cleaned = Arc::new(AtomicBool::new(false));
        let successor_saw_clean = Arc::new(AtomicBool::new(false));
        let old = root
            .spawn(PreparedPlugin::from_input(
                OrderedEra {
                    old_cleaned: old_cleaned.clone(),
                    successor_saw_clean: successor_saw_clean.clone(),
                },
                1,
            ))
            .await
            .unwrap();

        let successor = old
            .era_swap(PreparedChange::from_input::<OrderedEra>(2))
            .await
            .unwrap();
        assert_eq!(old.state(), FiberState::Disposed);
        assert_eq!(successor.state(), FiberState::Active);
        assert!(old_cleaned.load(Ordering::SeqCst));
        assert!(
            successor_saw_clean.load(Ordering::SeqCst),
            "successor apply cannot begin until the old terminal cleanup barrier is complete"
        );
    }
}

struct OtherContract;
impl Plugin for OtherContract {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn apply(&self, _: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        std::future::ready(Ok(()))
    }
}

cordis_test! {
    async fn wrong_contract_refuses_before_source_claim() {
        let root = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let old = root
            .spawn(PreparedPlugin::from_input(Probe { seen: seen.clone() }, 1))
            .await
            .unwrap();
        let old_id = old.id();
        let error = old
            .era_swap(PreparedChange::from_input::<OtherContract>(()))
            .await
            .unwrap_err();
        assert!(matches!(error, EraSwapError::PluginContractMismatch));
        assert_eq!(old.id(), old_id);
        assert_eq!(old.state(), FiberState::Active);
        assert_eq!(*seen.lock(), vec![1]);
    }
}

struct BlockingCleanupEra {
    cleanup_started: Arc<tokio::sync::Notify>,
    cleanup_release: Arc<tokio::sync::Notify>,
    applies: Arc<AtomicUsize>,
}
impl Plugin for BlockingCleanupEra {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    fn apply(&self, ctx: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        let started = self.cleanup_started.clone();
        let release = self.cleanup_release.clone();
        let applies = self.applies.clone();
        async move {
            applies.fetch_add(1, Ordering::SeqCst);
            ctx.effect(move || async move {
                started.notify_one();
                release.notified().await;
            })
            .unwrap();
            Ok(())
        }
    }
}


#[path = "era_replacement_part1.rs"]
mod part_1;
#[path = "era_replacement_part2.rs"]
mod part_2;
