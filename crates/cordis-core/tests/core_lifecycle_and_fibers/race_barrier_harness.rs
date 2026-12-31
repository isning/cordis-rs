//! T102 deterministic prepare, commit, callback, cleanup, and terminal evidence.
use crate::harness::{self, cordis_test};

use crate::race_barrier;

use cordis_core::event::{ListenerOptions, mapper};
use cordis_core::lifecycle::{FiberState, UpdateError, UpdateOutcome};
use cordis_core::service::ServicePublishError;
use cordis_core::{Context, Plugin, PreparedChange, PreparedPlugin, Service};
use parking_lot::Mutex;
use race_barrier::{Boundary, boundary};
use std::convert::Infallible;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct PreviouslyUnregistered;
impl Service for PreviouslyUnregistered {
    const NAME: &'static str = "t102/previously-unregistered";
}

#[derive(Clone)]
struct Fixture {
    prepare: Option<Arc<Mutex<Option<Boundary>>>>,
    post_commit_apply: Arc<Mutex<Option<Boundary>>>,
    applies: Arc<Mutex<Vec<u8>>>,
    context: Arc<Mutex<Option<Context>>>,
}

impl Plugin for Fixture {
    type Config = u8;
    type Input = u8;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, config: u8) -> Result<u8, Infallible> {
        if let Some(prepare) = &self.prepare {
            prepare
                .lock()
                .take()
                .expect("one prepare boundary")
                .stop_blocking();
        }
        Ok(config)
    }

    async fn apply(&self, ctx: Context, input: &u8) -> Result<(), Infallible> {
        if *input == 1 {
            *self.context.lock() = Some(ctx);
        }
        self.applies.lock().push(*input);
        if *input != 1
            && let Some(post_commit) = {
                let mut guard = self.post_commit_apply.lock();
                guard.take()
            }
        {
            // Same-Fiber update swaps input only after winning Core's lifecycle
            // slot. Reaching replacement apply is therefore post-commit.
            post_commit.stop().await;
        }
        Ok(())
    }
}

type FixtureHandles = (Fixture, Arc<Mutex<Vec<u8>>>, Arc<Mutex<Option<Context>>>);

fn fixture(prepare: Option<Boundary>, post_commit_apply: Option<Boundary>) -> FixtureHandles {
    let applies = Arc::new(Mutex::new(Vec::new()));
    let context = Arc::new(Mutex::new(None));
    (
        Fixture {
            prepare: prepare.map(|value| Arc::new(Mutex::new(Some(value)))),
            post_commit_apply: Arc::new(Mutex::new(post_commit_apply)),
            applies: applies.clone(),
            context: context.clone(),
        },
        applies,
        context,
    )
}

struct CleanupFixture {
    context: Arc<Mutex<Option<Context>>>,
}

struct CancelledPrepareFixture {
    prepare: Mutex<Option<Boundary>>,
    applies: Arc<AtomicUsize>,
    dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Drop for CancelledPrepareFixture {
    fn drop(&mut self) {
        if let Some(dropped) = self.dropped.lock().take() {
            let _ = dropped.send(());
        }
    }
}

impl Plugin for CancelledPrepareFixture {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        self.prepare
            .lock()
            .take()
            .expect("one prepare cancellation boundary")
            .stop_blocking();
        Ok(())
    }

    async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
        self.applies.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Plugin for CleanupFixture {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        *self.context.lock() = Some(ctx);
        Ok(())
    }
}

cordis_test! {
    async fn boundaries_retain_early_release_and_arrival() {
        for stage in ["prepare", "commit", "callback", "cleanup"] {
            let (gate, control) = boundary(stage);
            control.release();
            gate.stop().await;
            let (gate, mut control) = boundary(stage);
            let mut worker = Box::pin(gate.stop());
            assert!(futures::poll!(&mut worker).is_pending(), "stage={stage}");
            control.entered().await;
            control.release();
            worker.await;
        }
    }
}

cordis_test! {
    async fn prepare_losing_to_dispose_cannot_enter_lifecycle() {
        let root = Context::new();
        let (installed, applies, _) = fixture(None, None);
        let fiber = root
            .spawn(PreparedPlugin::from_input(installed, 1))
            .await
            .unwrap();
        let (prepare, mut preparing) = boundary("prepare");
        let (candidate, _, _) = fixture(Some(prepare), None);
        let prepared = tokio::task::spawn_blocking(move || Plugin::prepare(&candidate, 2).unwrap());

        preparing.entered().await;
        fiber.dispose().await.unwrap();
        preparing.release();
        let candidate = prepared.await.unwrap();
        assert!(matches!(
            fiber
                .update(PreparedChange::from_input::<Fixture>(candidate))
                .await,
            Err(UpdateError::Closed)
        ));
        assert_eq!(*applies.lock(), vec![1]);
        assert_terminal_zero(&root);
        println!("stage=prepare terminal=Disposed candidate=refused services=0 ordinary_fibers=0");
    }
}

cordis_test! {
    async fn precommit_callback_losing_to_dispose_cannot_publish() {
        let root = Context::new();
        let (installed, applies, target_context) = fixture(None, None);
        let (callback, mut callback_control) = boundary("callback");
        let callback = Arc::new(Mutex::new(Some(callback)));
        let _control = root
            .on_update::<Fixture, _>(
                mapper::<Fixture, _>(move |ctx, value| {
                    let _ = ctx;
                    let callback = callback.lock().take().expect("one callback boundary");
                    async move {
                        callback.stop().await;
                        Ok::<_, Infallible>(value)
                    }
                }),
                ListenerOptions::default(),
            )
            .unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(installed, 1))
            .await
            .unwrap();
        let update = tokio::spawn({
            let fiber = fiber.clone();
            async move { fiber.update(PreparedChange::from_input::<Fixture>(2)).await }
        });

        callback_control.entered().await;
        fiber.dispose().await.unwrap();
        let stale = target_context.lock().take().unwrap();
        callback_control.release();
        assert!(matches!(
            update.await.unwrap(),
            Err(UpdateError::AdmissionLost)
        ));
        assert!(matches!(
            stale.provide(Arc::new(PreviouslyUnregistered)),
            Err(ServicePublishError::InactiveContext)
        ));
        assert_eq!(*applies.lock(), vec![1]);
        assert_terminal_zero(&root);
        println!(
            "stage=callback terminal=Disposed admission=lost stale_publication=inactive_context services=0 ordinary_fibers=0"
        );
    }
}

cordis_test! {
    async fn committed_update_serializes_dispose_at_core_commit() {
        let root = Context::new();
        let (post_commit, mut committed) = boundary("commit");
        let (installed, applies, _) = fixture(None, Some(post_commit));
        let fiber = root
            .spawn(PreparedPlugin::from_input(installed, 1))
            .await
            .unwrap();
        let mut update = tokio::spawn({
            let fiber = fiber.clone();
            async move { fiber.update(PreparedChange::from_input::<Fixture>(2)).await }
        });

        tokio::select! {
            _ = committed.entered() => {}
            result = &mut update => panic!("stage=commit update ended before replacement apply: {result:?}"),
        }
        let mut disposal = Box::pin(fiber.dispose());
        assert!(
            futures::poll!(&mut disposal).is_pending(),
            "stage=commit disposal crossed the Core lifecycle slot"
        );
        committed.release();
        assert_eq!(
            update.await.unwrap().unwrap(),
            UpdateOutcome::Committed(FiberState::Active)
        );
        disposal.await.unwrap();
        assert_eq!(*applies.lock(), vec![1, 2]);
        assert_terminal_zero(&root);
        println!("stage=commit terminal=Disposed commit=serialized services=0 ordinary_fibers=0");
    }
}

cordis_test! {
    async fn cleanup_barrier_joins_dispose_and_runs_once() {
        let root = Context::new();
        let context = Arc::new(Mutex::new(None));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CleanupFixture {
                    context: context.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        let context = context.lock().take().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let (cleanup, mut cleaning) = boundary("cleanup");
        let cleanup_count = count.clone();
        context
            .effect(move || async move {
                cleanup.stop().await;
                cleanup_count.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();

        let mut disposal = Box::pin(fiber.dispose());
        tokio::select! {
            _ = cleaning.entered() => {}
            result = &mut disposal => panic!("stage=cleanup disposal crossed generation cleanup: {result:?}"),
        }
        let mut joining = Box::pin(fiber.dispose());
        let joining_before_cleanup = futures::poll!(&mut joining);
        cleaning.release();
        assert!(
            joining_before_cleanup.is_pending(),
            "stage=cleanup a second disposal returned before cleanup completed"
        );
        disposal.await.unwrap();
        joining.await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_terminal_zero(&root);
        println!("stage=cleanup terminal=Disposed cleanup=1 services=0 ordinary_fibers=0");
    }
}

fn assert_terminal_zero(root: &Context) {
    assert!(root.runtime_snapshot().services().is_empty());
    assert!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .all(|fiber| fiber.role() != cordis_core::lifecycle::FiberRole::Ordinary)
    );
}

cordis_test! {
    async fn cancelled_prepare_caller_never_admits_candidate() {
        let root = Context::new();
        let (prepare, mut control) = boundary("prepare");
        let applies = Arc::new(AtomicUsize::new(0));
        let (dropped, candidate_dropped) = tokio::sync::oneshot::channel();
        let plugin = CancelledPrepareFixture {
            prepare: Mutex::new(Some(prepare)),
            applies: applies.clone(),
            dropped: Mutex::new(Some(dropped)),
        };
        let caller = tokio::spawn({
            let root = root.clone();
            async move {
                let prepared = tokio::task::spawn_blocking(move || {
                    plugin.prepare(()).unwrap();
                    PreparedPlugin::from_input(plugin, ())
                })
                .await
                .unwrap();
                root.spawn(prepared).await
            }
        });
        control.entered().await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        control.release();
        candidate_dropped
            .await
            .expect("orphan prepared candidate must be destroyed");
        assert_terminal_zero(&root);
        assert_eq!(applies.load(Ordering::SeqCst), 0);
        println!(
            "stage=prepare cancellation=caller candidate=dropped apply=0 services=0 ordinary_fibers=0"
        );
    }
}
