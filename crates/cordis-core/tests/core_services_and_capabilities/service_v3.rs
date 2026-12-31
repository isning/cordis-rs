//! Issue 24/25 evidence for exact Service-slot publication, visibility, and control.

use crate::harness::{self, cordis_test};

use crate::common;

use cordis_core::service::{
    ServiceControlError, ServiceLookupError, ServicePublication, ServicePublishError,
};
use cordis_core::{
    Context, FiberState, InjectSpec, Plugin, PreparedChange, PreparedPlugin, Service,
};
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug)]
struct Counter(u32);
impl Service for Counter {
    const NAME: &'static str = "t24-counter";
}

#[derive(Debug)]
struct SameNameOther;
impl Service for SameNameOther {
    const NAME: &'static str = Counter::NAME;
}

fn prepared<P: Plugin<Config = (), Input = (), PrepareError = Infallible>>(
    plugin: P,
) -> PreparedPlugin {
    PreparedPlugin::from_input(plugin, ())
}

struct WantsCounter {
    applied: Arc<AtomicU32>,
}

impl Plugin for WantsCounter {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Counter::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let applied = self.applied.clone();
        async move {
            let _ = ctx
                .try_service::<Counter>()
                .expect("dependency is visible at apply");
            applied.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

cordis_test! {
    async fn exact_lookup_distinguishes_unavailable_contract_mismatch_and_realms() {
        let root = Context::new();
        let isolated = root.with_isolated_service(Counter::NAME);

        assert_eq!(
            root.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            }
        );

        let _global = root.provide(Arc::new(Counter(1))).unwrap();
        assert_eq!(root.try_service::<Counter>().unwrap().0, 1);
        assert_eq!(
            isolated.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            },
            "exact isolated lookup has no fallback to the default realm"
        );
        assert_eq!(
            isolated.try_service::<SameNameOther>().unwrap_err(),
            ServiceLookupError::ContractMismatch {
                service: Counter::NAME
            },
            "the Runtime-wide same-name contract mismatch remains distinguishable even when this realm is empty"
        );

        let _private = isolated.provide(Arc::new(Counter(2))).unwrap();
        assert_eq!(root.try_service::<Counter>().unwrap().0, 1);
        assert_eq!(isolated.try_service::<Counter>().unwrap().0, 2);
    }
}

cordis_test! {
    async fn duplicate_and_contract_mismatch_publication_refuse_without_disturbing_current_occurrence()
    {
        let root = Context::new();
        let _publication = root.provide(Arc::new(Counter(1))).unwrap();

        let duplicate = match root.provide(Arc::new(Counter(2))) {
            Err(error) => error,
            Ok(_) => panic!("duplicate publication unexpectedly succeeded"),
        };
        assert_eq!(
            duplicate,
            ServicePublishError::DuplicatePublication {
                service: Counter::NAME
            }
        );

        let isolated = root.with_isolated_service(Counter::NAME);
        let mismatch = match isolated.provide(Arc::new(SameNameOther)) {
            Err(error) => error,
            Ok(_) => panic!("incompatible same-name contract unexpectedly published"),
        };
        assert_eq!(
            mismatch,
            ServicePublishError::ContractMismatch {
                service: Counter::NAME
            }
        );

        assert_eq!(root.try_service::<Counter>().unwrap().0, 1);
        assert_eq!(
            isolated.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            },
            "refused publication leaves no exact-slot residue"
        );
    }
}

cordis_test! {
    async fn undeclared_active_late_publication_creates_dependency_drift() {
        let root = Context::new();
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);
        assert_eq!(applied.load(Ordering::SeqCst), 0);

        let _publication = root.provide(Arc::new(Counter(1))).unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "undeclared late publication creates drift"
        );
        assert_eq!(root.try_service::<Counter>().unwrap().0, 1);
    }
}

cordis_test! {
    async fn off_runtime_visibility_commit_is_driven_by_later_ready() {
        let root = Context::new();
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);

        let publication = std::thread::spawn({
            let root = root.clone();
            move || {
                let first = root.provide(Arc::new(Counter(26))).unwrap();
                first.remove().unwrap();
                root.provide(Arc::new(Counter(27))).unwrap()
            }
        })
        .join()
        .unwrap();

        assert_eq!(
            dependent.state(),
            FiberState::Pending,
            "no executor was available to run the kicks"
        );
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "three off-runtime visibility commits coalesce directly to the latest target"
        );
        assert_eq!(root.try_service::<Counter>().unwrap().0, 27);
        drop(publication);
    }
}

cordis_test! {
    async fn multi_slot_visibility_batch_rechecks_each_dependent_once() {
        struct Gauge;
        impl Service for Gauge {
            const NAME: &'static str = "t27-gauge";
        }

        struct WantsBoth(Arc<AtomicU32>);
        impl Plugin for WantsBoth {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn inject(&self) -> InjectSpec {
                InjectSpec::none()
                    .require(Counter::NAME)
                    .require(Gauge::NAME)
            }

            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, _ctx: Context, _prepared: &()) -> Result<(), Infallible> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        struct ProvidesBoth;
        impl Plugin for ProvidesBoth {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), Infallible> {
                let _counter = ctx.provide(Arc::new(Counter(27))).unwrap();
                let _gauge = ctx.provide(Arc::new(Gauge)).unwrap();
                Ok(())
            }
        }

        let root = Context::new();
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsBoth(applied.clone())))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);

        let _provider = root.spawn(prepared(ProvidesBoth)).await.unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "the two-slot Active visibility batch must deduplicate one dependent Fiber"
        );
    }
}

cordis_test! {
    async fn realm_mapping_derivation_does_not_create_dependency_drift() {
        let root = Context::new();
        let _publication = root.provide(Arc::new(Counter(1))).unwrap();
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 1);

        let _derived = root.with_isolated_service(Counter::NAME);
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "realm-mapping derivation changes no effective publication visibility"
        );
    }
}

struct LoadingProvider {
    installed: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Plugin for LoadingProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let installed = self.installed.clone();
        let release = self.release.clone();
        async move {
            let _publication = ctx.provide(Arc::new(Counter(7))).unwrap();
            installed.notify_one();
            release.notified().await;
            Ok(())
        }
    }
}

cordis_test! {
    async fn loading_occupation_is_invisible_until_active_then_visibility_drifts() {
        let root = Context::new();
        let installed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let provider_root = root.clone();
        let provider_installed = installed.clone();
        let provider_release = release.clone();
        let provider_task = tokio::spawn(async move {
            provider_root
                .spawn(prepared(LoadingProvider {
                    installed: provider_installed,
                    release: provider_release,
                }))
                .await
                .unwrap()
        });

        installed.notified().await;
        assert_eq!(
            root.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            },
            "Loading occurrence occupies storage but is invisible"
        );
        assert_eq!(
            match root.provide(Arc::new(Counter(8))) {
                Err(error) => error,
                Ok(_) => panic!("Loading occupation failed to reserve the exact slot"),
            },
            ServicePublishError::DuplicatePublication {
                service: Counter::NAME
            },
            "Loading occupation is already the exact slot's eligible current publication"
        );

        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);
        assert_eq!(applied.load(Ordering::SeqCst), 0);

        release.notify_one();
        let provider = provider_task.await.unwrap();
        assert_eq!(provider.ready().await.unwrap(), FiberState::Active);
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert_eq!(root.try_service::<Counter>().unwrap().0, 7);
    }
}

struct DrainingDependent {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Plugin for DrainingDependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Counter::NAME)
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), Infallible> {
        let entered = self.entered.clone();
        let release = self.release.clone();
        ctx.effect(move || async move {
            entered.notify_one();
            release.notified().await;
        })
        .unwrap();
        Ok(())
    }
}

#[test]
fn service_cleanup_convergence_survives_origin_runtime_shutdown() {
    let origin = crate::harness::aux_multi_thread_runtime!(2);
    let root = Context::new();
    let provider_started = Arc::new(tokio::sync::Notify::new());
    let provider_release = Arc::new(tokio::sync::Notify::new());
    let dependent_started = Arc::new(tokio::sync::Notify::new());
    let dependent_release = Arc::new(tokio::sync::Notify::new());
    let provider = origin
        .block_on(root.spawn(prepared(ParkingProvider {
            cleanup_started: provider_started.clone(),
            release_cleanup: provider_release.clone(),
        })))
        .unwrap();
    let dependent = origin
        .block_on(root.spawn(prepared(DrainingDependent {
            entered: dependent_started.clone(),
            release: dependent_release.clone(),
        })))
        .unwrap();
    assert_eq!(dependent.state(), FiberState::Active);

    let disposing = provider.clone();
    origin.spawn(async move {
        disposing.dispose().await.unwrap();
    });
    // The dependent pass has the slot and awaits its actual cleanup on the
    // completion runtime. Shutting down now drops its original Tokio task.
    origin.block_on(dependent_started.notified());
    origin.shutdown_background();
    provider_release.notify_one();
    dependent_release.notify_one();

    let observer = crate::harness::aux_current_thread_runtime!();
    let outcome = observer.block_on(async {
        tokio::time::timeout(std::time::Duration::from_millis(500), dependent.ready()).await
    });
    assert_eq!(
        outcome
            .expect("committed dependent recheck survives origin shutdown")
            .unwrap(),
        FiberState::Pending
    );
    observer.block_on(provider.dispose()).unwrap();
    observer.block_on(dependent.dispose()).unwrap();
}

struct ParkingProvider {
    cleanup_started: Arc<tokio::sync::Notify>,
    release_cleanup: Arc<tokio::sync::Notify>,
}

impl Plugin for ParkingProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let cleanup_started = self.cleanup_started.clone();
        let release_cleanup = self.release_cleanup.clone();
        async move {
            let _publication = ctx.provide(Arc::new(Counter(10))).unwrap();
            let _parking = ctx
                .effect(move || async move {
                    cleanup_started.notify_one();
                    release_cleanup.notified().await;
                })
                .unwrap();
            Ok(())
        }
    }
}

cordis_test! {
    async fn close_withdraws_before_cleanup_and_stale_cleanup_cannot_remove_replacement() {
        let root = Context::new();
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);

        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let release_cleanup = Arc::new(tokio::sync::Notify::new());
        let provider = root
            .spawn(prepared(ParkingProvider {
                cleanup_started: cleanup_started.clone(),
                release_cleanup: release_cleanup.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(provider.state(), FiberState::Active);
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert_eq!(root.try_service::<Counter>().unwrap().0, 10);

        let disposing = tokio::spawn(async move {
            provider.dispose().await.unwrap();
        });
        cleanup_started.notified().await;

        assert_eq!(dependent.ready().await.unwrap(), FiberState::Pending);
        assert_eq!(
            root.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            },
            "generation close withdraws visibility before its physical publication cleanup"
        );

        let _replacement = root.provide(Arc::new(Counter(20))).unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 2);
        assert_eq!(root.try_service::<Counter>().unwrap().0, 20);

        release_cleanup.notify_one();
        disposing.await.unwrap();
        assert_eq!(
            root.try_service::<Counter>().unwrap().0,
            20,
            "old generation cleanup is exact-occurrence checked and cannot remove the replacement"
        );
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            2,
            "stale physical cleanup must not create dependency drift"
        );
    }
}

cordis_test! {
    async fn cancelled_creator_after_publication_commit_cleans_the_occurrence() {
        let root = Context::new();
        let installed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let spawn_root = root.clone();
        let spawn_installed = installed.clone();
        let spawn_release = release.clone();
        let task = tokio::spawn(async move {
            spawn_root
                .spawn(prepared(LoadingProvider {
                    installed: spawn_installed,
                    release: spawn_release,
                }))
                .await
        });

        installed.notified().await;
        assert_eq!(
            root.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            },
            "the committed Loading occurrence is still invisible before cancellation"
        );

        task.abort();
        let _ = task.await;
        let mut publication = None;
        for _ in 0..10_000 {
            match root.provide(Arc::new(Counter(55))) {
                Ok(current) => {
                    publication = Some(current);
                    break;
                }
                Err(ServicePublishError::DuplicatePublication { .. }) => {
                    tokio::task::yield_now().await;
                }
                Err(other) => {
                    panic!("unexpected replacement refusal after creator cancellation: {other}")
                }
            }
        }
        let _publication =
            publication.expect("creation guard must finish generation-owned Service cleanup");

        assert_eq!(root.try_service::<Counter>().unwrap().0, 55);
    }
}

struct CloseProbe {
    seen: Arc<parking_lot::Mutex<Option<ServicePublishError>>>,
}

impl Plugin for CloseProbe {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let seen = self.seen.clone();
        async move {
            let closed = ctx.clone();
            let _probe = ctx
                .effect_sync(move || {
                    let error = match closed.provide(Arc::new(Counter(99))) {
                        Err(error) => error,
                        Ok(_) => panic!("closed generation published a Service"),
                    };
                    *seen.lock() = Some(error);
                })
                .unwrap();
            Ok(())
        }
    }
}

cordis_test! {
    async fn closing_generation_refuses_publication_without_slot_residue() {
        let root = Context::new();
        let seen = Arc::new(parking_lot::Mutex::new(None));
        let fiber_handle = root
            .spawn(prepared(CloseProbe { seen: seen.clone() }))
            .await
            .unwrap();
        fiber_handle.dispose().await.unwrap();

        assert_eq!(
            seen.lock().take(),
            Some(ServicePublishError::InactiveContext)
        );
        let _root_publication = root
            .provide(Arc::new(Counter(100)))
            .expect("refusal leaves no slot residue");
        assert_eq!(root.try_service::<Counter>().unwrap().0, 100);
    }
}

#[test]
fn direct_lookup_needs_no_inject_membership() {
    let root = Context::new();
    let _publication = root.provide(Arc::new(Counter(42))).unwrap();
    assert_eq!(root.try_service::<Counter>().unwrap().0, 42);
}


#[path = "service_v3_part1.rs"]
mod part_1;
