//! T131 acceptance for the Loader-owned Harness shutdown transaction.

use crate::harness::{self, cordis_test};

use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::{Future, poll_fn, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use cordis_core::{Context, Plugin, PreparedPlugin, RuntimeDomainShutdown};
use cordis_loader::plan::{LoadPlanBuilder, PluginEntry};
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{ShutdownClaim, ShutdownDomainOutcome};
use tokio::sync::Notify;

#[derive(Debug, thiserror::Error)]
#[error("cleanup failure")]
struct CleanupFailure;

#[derive(Default)]
struct BlockingProbe {
    cleanup_reached: Notify,
    cleanup_resume: Notify,
    domain_done: AtomicBool,
    domain_notify: Notify,
    context: Mutex<Option<Context>>,
}

struct BlockingPlugin(Arc<BlockingProbe>);

impl Plugin for BlockingPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn runtime_domain_shutdown(&self) -> Option<RuntimeDomainShutdown> {
        let probe = Arc::clone(&self.0);
        Some(RuntimeDomainShutdown::new(move || {
            let probe = Arc::clone(&probe);
            Box::pin(async move {
                probe.domain_done.store(true, Ordering::SeqCst);
                probe.domain_notify.notify_waiters();
                Ok(())
            })
        }))
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(&self, ctx: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        let probe = Arc::clone(&self.0);
        probe.context.lock().replace(ctx.clone());
        drop(
            ctx.effect(move || async move {
                probe.cleanup_reached.notify_waiters();
                probe.cleanup_resume.notified().await;
            })
            .expect("active generation admits cleanup"),
        );
        ready(Ok(()))
    }
}

cordis_test! {
    async fn shutdown_claims_the_complete_roster_before_the_first_member_drains() {
        let first = Arc::new(BlockingProbe::default());
        let second = Arc::new(BlockingProbe::default());
        let mut builder = LoadPlanBuilder::new();
        builder.add_plugin(None, plugin("first")).unwrap();
        builder.add_plugin(None, plugin("second")).unwrap();
        let first_for_resolver = Arc::clone(&first);
        let second_for_resolver = Arc::clone(&second);
        let resolver = move |request: PluginRequest<'_>| {
            let probe = match request.resolve_key() {
                "first" => Arc::clone(&first_for_resolver),
                "second" => Arc::clone(&second_for_resolver),
                _ => unreachable!(),
            };
            Ok::<_, Infallible>(Some(PreparedPlugin::from_input(BlockingPlugin(probe), ())))
        };
        let outcome = builder
            .finish()
            .unwrap()
            .load(&Context::new(), &resolver)
            .await;
        let fibers: Vec<_> = outcome.fiber_handles().cloned().collect();
        let second_reached = second.cleanup_reached.notified();
        let shutdown = tokio::spawn(outcome.shutdown());
        second_reached.await;

        let first_context = first.context.lock().clone().unwrap();
        assert!(first_context.effect_sync(|| {}).is_err());
        let first_for_restart = fibers[0].clone();
        let restart = tokio::spawn(async move { first_for_restart.restart().await });
        assert_eq!(fibers[0].state(), cordis_core::FiberState::Active);

        let first_reached = first.cleanup_reached.notified();
        second.cleanup_resume.notify_one();
        first_reached.await;
        first.cleanup_resume.notify_one();
        let receipt = shutdown.await.unwrap();
        assert!(restart.await.unwrap().is_err());
        assert_eq!(receipt.members.len(), 2);
        assert!(
            receipt
                .members
                .iter()
                .all(|member| member.claim == ShutdownClaim::Won)
        );
    }
}

async fn wait_domain(probe: &BlockingProbe) {
    loop {
        let notified = probe.domain_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if probe.domain_done.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

struct DomainBarrierPlugin(RuntimeDomainShutdown);

impl Plugin for DomainBarrierPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn runtime_domain_shutdown(&self) -> Option<RuntimeDomainShutdown> {
        Some(self.0.clone())
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        Ok(())
    }
}

cordis_test! {
    async fn fiber_does_not_publish_disposed_before_domain_retirement_completes() {
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let domain = RuntimeDomainShutdown::new({
            let entered = Arc::clone(&entered);
            let resume = Arc::clone(&resume);
            move || {
                let entered = Arc::clone(&entered);
                let resume = Arc::clone(&resume);
                Box::pin(async move {
                    entered.notify_one();
                    resume.notified().await;
                    Ok(())
                })
            }
        });
        let fiber = Context::new()
            .spawn(PreparedPlugin::from_input(
                DomainBarrierPlugin(domain.clone()),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(
            domain.shutdown().await,
            cordis_core::RuntimeDomainRetirement::Retained { members: 1 }
        );

        let disposing = tokio::spawn({
            let fiber = fiber.clone();
            async move { fiber.dispose().await }
        });
        entered.notified().await;
        assert!(!disposing.is_finished());
        assert_ne!(fiber.state(), cordis_core::FiberState::Disposed);
        resume.notify_one();
        disposing.await.unwrap().unwrap();
        assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    }
}

async fn blocking_outcome(
    probe: Arc<BlockingProbe>,
) -> (cordis_loader::LoadOutcome, cordis_core::FiberHandle) {
    let mut builder = LoadPlanBuilder::new();
    builder.add_plugin(None, plugin("blocking")).unwrap();
    let resolver = move |_request: PluginRequest<'_>| {
        Ok::<_, Infallible>(Some(PreparedPlugin::from_input(
            BlockingPlugin(Arc::clone(&probe)),
            (),
        )))
    };
    let outcome = builder
        .finish()
        .unwrap()
        .load(&Context::new(), &resolver)
        .await;
    let fiber = outcome.fiber_handles().next().unwrap().clone();
    (outcome, fiber)
}

fn plugin(key: &str) -> PluginEntry {
    let mut entry = PluginEntry::new(serde_json::Value::Null);
    entry.key = Some(key.to_owned());
    entry
}

struct OrderedPlugin {
    name: &'static str,
    fail_cleanup: bool,
    fail_domain: bool,
    panic_domain: bool,
    events: Arc<Mutex<Vec<String>>>,
}

impl Plugin for OrderedPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn name(&self) -> std::borrow::Cow<'_, str> {
        self.name.into()
    }

    fn runtime_domain_shutdown(&self) -> Option<RuntimeDomainShutdown> {
        let name = self.name;
        let fail = self.fail_domain;
        let panic_domain = self.panic_domain;
        let events = Arc::clone(&self.events);
        Some(RuntimeDomainShutdown::new(move || {
            let events = Arc::clone(&events);
            Box::pin(async move {
                events.lock().push(format!("domain:{name}"));
                assert!(!panic_domain, "{name} domain panic");
                if fail {
                    Err(format!("{name} domain failure"))
                } else {
                    Ok(())
                }
            })
        }))
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(&self, ctx: Context, _: &()) -> impl Future<Output = Result<(), Infallible>> + Send {
        let name = self.name;
        let fail = self.fail_cleanup;
        let events = Arc::clone(&self.events);
        drop(
            ctx.effect_sync(move || -> Result<(), CleanupFailure> {
                events.lock().push(format!("cleanup:{name}"));
                if fail { Err(CleanupFailure) } else { Ok(()) }
            })
            .expect("active generation admits cleanup"),
        );
        ready(Ok(()))
    }
}

cordis_test! {
    async fn real_load_outcome_shutdown_is_reverse_attempt_all_then_domains() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut builder = LoadPlanBuilder::new();
        let first = builder.add_plugin(None, plugin("first")).unwrap();
        let second = builder.add_plugin(None, plugin("second")).unwrap();
        let plan = builder.finish().unwrap();
        let resolver_events = Arc::clone(&events);
        let resolver = move |request: PluginRequest<'_>| {
            let (name, fail_cleanup, fail_domain) = match request.resolve_key() {
                "first" => ("first", false, false),
                "second" => ("second", true, true),
                _ => unreachable!(),
            };
            Ok::<_, Infallible>(Some(PreparedPlugin::from_input(
                OrderedPlugin {
                    name,
                    fail_cleanup,
                    fail_domain,
                    panic_domain: false,
                    events: Arc::clone(&resolver_events),
                },
                (),
            )))
        };

        let outcome = plan.load(&Context::new(), &resolver).await;
        let receipt = outcome.shutdown().await;

        assert_eq!(receipt.members.len(), 2);
        assert_eq!(receipt.members[0].entry, second);
        assert_eq!(receipt.members[1].entry, first);
        assert!(receipt.members.iter().all(|member| {
            member.claim == ShutdownClaim::Won
                && member.final_state == cordis_core::FiberState::Disposed
        }));
        assert_eq!(receipt.members[0].cleanup.len(), 1);
        assert_eq!(receipt.members[0].cleanup[0].diagnostic, "cleanup failure");
        assert!(receipt.members[1].cleanup.is_empty());
        assert_eq!(receipt.domains.len(), 2);
        assert!(matches!(
            &receipt.domains[0].outcome,
            ShutdownDomainOutcome::Failed { diagnostic } if diagnostic == "second domain failure"
        ));
        assert_eq!(receipt.domains[1].outcome, ShutdownDomainOutcome::Shutdown);
        assert_eq!(
            *events.lock(),
            [
                "cleanup:second",
                "cleanup:first",
                "domain:second",
                "domain:first",
            ]
        );
    }
}

#[cfg(feature = "internal-api")]
cordis_test! {
    async fn managed_shutdown_drains_reverse_declaration_order_then_retires_domains() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut builder = LoadPlanBuilder::new();
        let group = builder
            .add_group(None, cordis_loader::EntryGroup::new("group"))
            .unwrap();
        builder.add_plugin(Some(&group), plugin("first")).unwrap();
        builder.add_plugin(None, plugin("second")).unwrap();
        let plan = builder.finish().unwrap();
        let resolver_events = events.clone();
        let resolver = move |request: PluginRequest<'_>| {
            let name = match request.resolve_key() {
                "first" => "first",
                "second" => "second",
                _ => unreachable!(),
            };
            Ok::<_, Infallible>(Some(PreparedPlugin::from_input(
                OrderedPlugin {
                    name,
                    fail_cleanup: name == "second",
                    fail_domain: false,
                    panic_domain: false,
                    events: resolver_events.clone(),
                },
                (),
            )))
        };
        let managed = plan.load_managed(&Context::new(), &resolver).await;
        assert!(matches!(
            managed.dispose().await,
            Err(cordis_loader::ManagedMutationError::TerminalCleanup(_))
        ));
        assert_eq!(
            *events.lock(),
            [
                "cleanup:second",
                "cleanup:first",
                "domain:second",
                "domain:first"
            ]
        );
        assert!(managed.dispose().await.is_err());
        assert_eq!(events.lock().len(), 4);
    }
}

cordis_test! {
    async fn domain_panic_is_contained_in_its_receipt_and_later_domains_still_shutdown() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut builder = LoadPlanBuilder::new();
        builder.add_plugin(None, plugin("healthy")).unwrap();
        builder.add_plugin(None, plugin("panic")).unwrap();
        let resolver_events = Arc::clone(&events);
        let resolver = move |request: PluginRequest<'_>| {
            let (name, panic_domain) = match request.resolve_key() {
                "healthy" => ("healthy", false),
                "panic" => ("panic", true),
                _ => unreachable!(),
            };
            Ok::<_, Infallible>(Some(PreparedPlugin::from_input(
                OrderedPlugin {
                    name,
                    fail_cleanup: false,
                    fail_domain: false,
                    panic_domain,
                    events: Arc::clone(&resolver_events),
                },
                (),
            )))
        };
        let receipt = builder
            .finish()
            .unwrap()
            .load(&Context::new(), &resolver)
            .await
            .shutdown()
            .await;
        assert_eq!(receipt.domains.len(), 2);
        assert!(matches!(
            &receipt.domains[0].outcome,
            ShutdownDomainOutcome::Panicked { diagnostic } if diagnostic == "panic domain panic"
        ));
        assert_eq!(receipt.domains[1].outcome, ShutdownDomainOutcome::Shutdown);
        assert_eq!(
            *events.lock(),
            [
                "cleanup:panic",
                "cleanup:healthy",
                "domain:panic",
                "domain:healthy"
            ]
        );
    }
}

cordis_test! {
    async fn caller_cancellation_cannot_abandon_committed_harness_shutdown() {
        let probe = Arc::new(BlockingProbe::default());
        let (outcome, fiber) = blocking_outcome(Arc::clone(&probe)).await;
        let cleanup_reached = probe.cleanup_reached.notified();
        let shutdown = tokio::spawn(outcome.shutdown());
        cleanup_reached.await;
        assert_eq!(fiber.state(), cordis_core::FiberState::Unloading);
        assert!(!probe.domain_done.load(Ordering::SeqCst));

        shutdown.abort();
        assert!(shutdown.await.unwrap_err().is_cancelled());
        probe.cleanup_resume.notify_one();
        wait_domain(&probe).await;
        fiber.dispose().await.unwrap();
        assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    }
}

cordis_test! {
    async fn shutdown_wins_concurrent_restart_and_dispose_and_joins_one_barrier() {
        let probe = Arc::new(BlockingProbe::default());
        let (outcome, fiber) = blocking_outcome(Arc::clone(&probe)).await;
        let cleanup_reached = probe.cleanup_reached.notified();
        let shutdown = tokio::spawn(outcome.shutdown());
        cleanup_reached.await;

        let restart_fiber = fiber.clone();
        let restart = tokio::spawn(async move { restart_fiber.restart().await });
        let mut dispose = std::pin::pin!(fiber.dispose());
        let dispose_before_cleanup = poll_fn(|cx| Poll::Ready(dispose.as_mut().poll(cx))).await;
        let shutdown_before_cleanup = shutdown.is_finished();
        let domain_before_cleanup = probe.domain_done.load(Ordering::SeqCst);

        probe.cleanup_resume.notify_one();
        assert!(!shutdown_before_cleanup);
        assert!(dispose_before_cleanup.is_pending());
        assert!(!domain_before_cleanup);
        let receipt = shutdown.await.unwrap();
        assert!(restart.await.unwrap().is_err());
        dispose.await.unwrap();
        assert_eq!(receipt.members.len(), 1);
        assert_eq!(receipt.members[0].claim, ShutdownClaim::Won);
        assert!(receipt.members[0].cleanup.is_empty());
        assert_eq!(receipt.domains.len(), 1);
        assert_eq!(receipt.domains[0].outcome, ShutdownDomainOutcome::Shutdown);
        assert_eq!(fiber.state(), cordis_core::FiberState::Disposed);
    }
}
