use super::{DRIFT_KICK_PROBE, DriftKickProbe, VISIBLE_PUBLISH_PROBE, VisiblePublishProbe};
use crate::logger::{BufferExporter, Level};
#[cfg(not(target_family = "wasm"))]
use crate::test_harness as harness;
use crate::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin, Service};
#[cfg(not(target_family = "wasm"))]
use harness::cordis_test;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// Panic only when the retained snapshot releases the dependent's final Arc.
struct PanicOnFinalInputDrop(Arc<std::sync::atomic::AtomicBool>);
impl Drop for PanicOnFinalInputDrop {
    fn drop(&mut self) {
        if self.0.load(Ordering::SeqCst) {
            panic!("dependent input last Arc dropped during provider restart");
        }
    }
}

struct DropDependent;
impl Plugin for DropDependent {
    type Config = ();
    type Input = PanicOnFinalInputDrop;
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(AtomicVisibility::NAME)
    }
    fn prepare(&self, _: ()) -> Result<Self::Input, Infallible> {
        unreachable!()
    }
    async fn apply(&self, _: Context, _: &Self::Input) -> Result<(), Infallible> {
        Ok(())
    }
}

struct PublicProvider;
impl Plugin for PublicProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let _publication = ctx.provide(Arc::new(AtomicVisibility)).unwrap();
        Ok(())
    }
}

#[cfg(not(target_family = "wasm"))]
cordis_test! {
async fn disposed_dependent_last_arc_does_not_orphan_provider_restart() {
    let root = Context::new();
    let buffer = Arc::new(BufferExporter::new(8, Level::Debug).unwrap());
    let _exporter = root.add_exporter(buffer.clone()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(PublicProvider, ()))
        .await
        .unwrap();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dependent = root
        .spawn(PreparedPlugin::from_input(
            DropDependent,
            PanicOnFinalInputDrop(armed.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(dependent.state(), FiberState::Active);
    let survivor = root
        .spawn(PreparedPlugin::from_input(
            WantsAtomicVisibility(Arc::new(AtomicUsize::new(0))),
            (),
        ))
        .await
        .unwrap();
    assert_eq!(survivor.state(), FiberState::Active);
    let weak = Arc::downgrade(&dependent.fiber);
    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    // Pause the public restart after its Service transition has retained
    // the dependent, before the snapshot Arc is released.
    *DRIFT_KICK_PROBE.lock() = Some(Arc::new(DriftKickProbe {
        root: Arc::downgrade(&root.root),
        armed: std::sync::atomic::AtomicBool::new(true),
        reached: reached.clone(),
        resume: resume.clone(),
    }));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            *DRIFT_KICK_PROBE.lock() = None;
        }
    }
    let _reset = Reset;
    let restarting = provider.clone();
    let task = tokio::spawn(async move { restarting.restart().await });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();
    dependent.dispose().await.unwrap();
    drop(dependent);
    let last_arc = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while weak.strong_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    armed.store(last_arc.is_ok(), Ordering::SeqCst);
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("provider restart owner must finish")
        .expect("dependent Input Drop must be contained");
    last_arc.expect("semantic snapshot is the dependent's last Arc");
    outcome.unwrap();
    assert_eq!(provider.ready().await.unwrap(), FiberState::Active);
    assert_eq!(survivor.ready().await.unwrap(), FiberState::Active);
    let reports = buffer
        .snapshot()
        .into_iter()
        .filter(|record| {
            record
                .text()
                .contains("Service dependent destruction panicked")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reports.len(),
        1,
        "one routed diagnostic per destructor panic"
    );
    assert_eq!(reports[0].level(), Level::Warn);
    assert!(
        reports[0]
            .text()
            .contains("dependent input last Arc dropped during provider restart")
    );
    assert!(weak.upgrade().is_none());
    survivor.dispose().await.unwrap();
    provider.dispose().await.unwrap();
}
}

struct AtomicVisibility;

impl Service for AtomicVisibility {
    const NAME: &'static str = "service/atomic-visibility";
}

struct WantsAtomicVisibility(Arc<AtomicUsize>);

impl Plugin for WantsAtomicVisibility {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(AtomicVisibility::NAME)
    }

    fn prepare(&self, _config: ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let applies = self.0.clone();
        async move {
            ctx.try_service::<AtomicVisibility>()
                .expect("committed visible Service is available to the dependent");
            applies.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

struct ProbeReset;

impl Drop for ProbeReset {
    fn drop(&mut self) {
        *VISIBLE_PUBLISH_PROBE.lock() = None;
    }
}

#[cfg(not(target_family = "wasm"))]
cordis_test! {
async fn visible_publish_commits_recheck_before_kick_window() {
    let root = Context::new();
    let applies = Arc::new(AtomicUsize::new(0));
    let dependent = root
        .spawn(PreparedPlugin::from_input(
            WantsAtomicVisibility(applies.clone()),
            (),
        ))
        .await
        .unwrap();
    assert_eq!(dependent.state(), FiberState::Pending);

    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *VISIBLE_PUBLISH_PROBE.lock() = Some(Arc::new(VisiblePublishProbe {
        root: Arc::downgrade(&root.root),
        service: AtomicVisibility::NAME,
        reached: reached.clone(),
        resume: resume.clone(),
    }));
    let _reset = ProbeReset;

    let provider = std::thread::spawn({
        let root = root.clone();
        move || {
            let _publication = root.provide(Arc::new(AtomicVisibility)).unwrap();
        }
    });
    crate::test_barrier_wait(&reached);

    // The Service occurrence is already published, but its ordinary kick is
    // deliberately paused. ADR 0031 requires the durable recheck to have
    // committed in the same semantic transaction, so ready() must discover
    // the obligation, drive it itself, and converge to the visible target.
    // The historical ordering (publish -> later commit_recheck) returned
    // Pending here even though ServiceStore already exposed the occurrence.
    let ready = crate::deadline::bounded(2000, dependent.ready()).await;

    crate::test_barrier_wait(&resume);
    provider.join().unwrap();

    assert_eq!(
        ready
            .expect("ready drives the already-committed recheck")
            .unwrap(),
        FiberState::Active
    );
    assert_eq!(applies.load(Ordering::SeqCst), 1);
    root.try_service::<AtomicVisibility>()
        .expect("dropping the publication capability is inert");
    dependent.dispose().await.unwrap();
}
}
