//! Four-section effect obligation, LIFO drain, manual claim arbitration,
//! `Context::run` drain-join, and `CoalescedCallerDriven` contract suite.

mod common;
mod effects_parts;
#[path = "../../../tests/support/harness.rs"]
mod harness;

use common::{bounded, ordinary_fiber_count};
use cordis_core::effect::{EffectRegistration, TaskRegistrationError};
use cordis_core::logger::BufferExporter;
use cordis_core::{BoxError, Context, FiberHandle, FiberState, Level, Plugin, PreparedPlugin};
use harness::cordis_test;
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ApplyFailure(pub(crate) String);

pub(crate) struct Effectful<F>(pub(crate) F);

impl<F> Plugin for Effectful<F>
where
    F: Fn(Context) -> Result<(), BoxError> + Send + 'static,
{
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ApplyFailure;

    fn prepare(&self, _config: ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), ApplyFailure>> + Send {
        let outcome = (self.0)(ctx).map_err(|e| ApplyFailure(e.to_string()));
        async move { outcome }
    }
}

pub(crate) async fn spawn_settled<P>(ctx: &Context, plugin: P) -> FiberHandle
where
    P: Plugin<Config = (), Input = (), ApplyError = ApplyFailure>,
{
    let fiber_handle = ctx
        .spawn(PreparedPlugin::from_input(plugin, ()))
        .await
        .expect("spawn admitted");
    let _ = fiber_handle.ready().await;
    fiber_handle
}

pub(crate) type RegistrationSlot = Arc<Mutex<Option<EffectRegistration>>>;
pub(crate) type BarrierSlot<T> = Arc<Mutex<Option<T>>>;

pub(crate) fn poll_once<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
    let mut task_cx = std::task::Context::from_waker(std::task::Waker::noop());
    fut.poll(&mut task_cx)
}

struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut task_cx = std::task::Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut task_cx) {
            return out;
        }
        std::thread::park();
    }
}

#[test]
fn dispose_off_runtime_completes_framework_owned() {
    let _fd_guard = harness::FdLeakGuard::capture("dispose_off_runtime_completes_framework_owned");
    let ctx = Context::new();

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let registration = ctx
        .effect_sync(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            done_tx.send(()).unwrap();
        })
        .unwrap();

    std::thread::spawn(move || {
        let mut fut = Box::pin(registration.dispose());
        assert!(
            poll_once(fut.as_mut()).is_pending(),
            "claimed and blocked on the release"
        );
    })
    .join()
    .unwrap();

    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the cleanup started on the framework's thread");
    release_tx.send(()).unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the cleanup completed after the caller abandoned");

    let registration = ctx.effect_sync(|| {}).unwrap();
    let claimed = std::thread::spawn(move || block_on(registration.dispose()))
        .join()
        .unwrap()
        .expect("the cleanup succeeded");
    assert!(claimed, "the off-runtime claim won");
}

#[test]
fn async_cleanup_timer_outlives_origin_runtime_shutdown() {
    let _fd_guard =
        harness::FdLeakGuard::capture("async_cleanup_timer_outlives_origin_runtime_shutdown");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ctx = Context::new();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();

    let registration = ctx
        .effect(move || async move {
            started_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            done_tx.send(()).unwrap();
        })
        .unwrap();

    runtime.spawn(async move {
        registration.dispose().await.unwrap();
    });
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("cleanup started on the Cordis completion runtime");

    runtime.shutdown_timeout(Duration::from_millis(5));
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("completion-runtime timer survives origin-runtime shutdown");
}

#[derive(Clone, Default)]
struct RunProbes {
    task_finished: Arc<AtomicU32>,
    pump_effect_ran: Arc<AtomicU32>,
    after_effect_ran: Arc<AtomicU32>,
    received: Arc<AtomicU32>,
    task_entered: Arc<tokio::sync::Notify>,
    received_notify: Arc<tokio::sync::Notify>,
}

cordis_test! {
    async fn sync_cleanup_disposes_via_registration() {
        effects_parts::registration_and_lifo::verify_sync_cleanup_disposes_via_registration().await;
    }
    async fn async_cleanup_disposes_via_registration() {
        effects_parts::registration_and_lifo::verify_async_cleanup_disposes_via_registration().await;
    }

    async fn dispose_reports_returned_error_and_consumes_the_occurrence() {
        effects_parts::registration_and_lifo::verify_dispose_reports_returned_error_and_consumes_the_occurrence().await;
    }
    async fn dispose_reports_panic_and_consumes_the_occurrence() {
        effects_parts::registration_and_lifo::verify_dispose_reports_panic_and_consumes_the_occurrence().await;
    }

    async fn commit_transfers_the_obligation_to_the_generation() {
        effects_parts::registration_and_lifo::verify_commit_transfers_the_obligation_to_the_generation().await;
    }
    async fn refusal_leaves_the_prepared_resource_with_the_caller() {
        effects_parts::registration_and_lifo::verify_refusal_leaves_the_prepared_resource_with_the_caller().await;
    }

    async fn loading_and_active_generations_admit_cleanup() {
        effects_parts::registration_and_lifo::verify_loading_and_active_generations_admit_cleanup().await;
    }
    async fn pending_fiber_refuses_new_cleanup() {
        effects_parts::registration_and_lifo::verify_pending_fiber_refuses_new_cleanup().await;
    }

    async fn failed_fiber_refuses_new_cleanup() {
        effects_parts::registration_and_lifo::verify_failed_fiber_refuses_new_cleanup().await;
    }
    async fn effect_cleanup_runs_on_unload_and_on_dispose() {
        effects_parts::registration_and_lifo::verify_effect_cleanup_runs_on_unload_and_on_dispose().await;
    }

    async fn effect_sync_holds_lifo_position_against_async_effects() {
        effects_parts::registration_and_lifo::verify_effect_sync_holds_lifo_position_against_async_effects().await;
    }
    async fn cross_resource_cleanup_holds_reverse_commit_positions() {
        effects_parts::registration_and_lifo::verify_cross_resource_cleanup_holds_reverse_commit_positions().await;
    }

    async fn failing_and_panicking_cleanups_do_not_block_the_drain() {
        effects_parts::manual_vs_drain_race::verify_failing_and_panicking_cleanups_do_not_block_the_drain().await;
    }
    async fn rollback_cleanup_failure_never_replaces_the_apply_error() {
        effects_parts::registration_and_lifo::verify_rollback_cleanup_failure_never_replaces_the_apply_error().await;
    }

    async fn disarm_releases_without_running() {
        effects_parts::manual_vs_drain_race::verify_disarm_releases_without_running().await;
    }
    async fn stale_control_reports_false_after_the_drain_won() {
        effects_parts::manual_vs_drain_race::verify_stale_control_reports_false_after_the_drain_won().await;
    }

    async fn winning_dispose_completes_after_caller_cancellation() {
        effects_parts::manual_vs_drain_race::verify_winning_dispose_completes_after_caller_cancellation().await;
    }
    async fn dispose_cancelled_before_the_claim_changes_nothing() {
        effects_parts::manual_vs_drain_race::verify_dispose_cancelled_before_the_claim_changes_nothing().await;
    }

    async fn winning_dispose_beats_an_in_flight_drain() {
        effects_parts::manual_vs_drain_race::verify_winning_dispose_beats_an_in_flight_drain().await;
    }
    async fn winning_disarm_beats_an_in_flight_drain() {
        effects_parts::manual_vs_drain_race::verify_winning_disarm_beats_an_in_flight_drain().await;
    }

    async fn registration_racing_dispose_never_strands_a_cleanup() {
        effects_parts::manual_vs_drain_race::verify_registration_racing_dispose_never_strands_a_cleanup().await;
    }
    async fn abandoned_dispose_failure_is_reported() {
        effects_parts::manual_vs_drain_race::verify_abandoned_dispose_failure_is_reported().await;
    }

    async fn registration_during_failed_rollback_is_refused() {
        effects_parts::manual_vs_drain_race::verify_registration_during_failed_rollback_is_refused().await;
    }
    async fn refused_cleanup_drops_outside_synchronization() {
        effects_parts::manual_vs_drain_race::verify_refused_cleanup_drops_outside_synchronization().await;
    }

    async fn disarmed_cleanup_drops_outside_synchronization() {
        effects_parts::manual_vs_drain_race::verify_disarmed_cleanup_drops_outside_synchronization().await;
    }
    async fn drained_cleanup_drops_outside_synchronization() {
        effects_parts::manual_vs_drain_race::verify_drained_cleanup_drops_outside_synchronization().await;
    }

    async fn result_conversion_runs_outside_synchronization() {
        effects_parts::manual_vs_drain_race::verify_result_conversion_runs_outside_synchronization().await;
    }

    async fn run_drain_joins_after_the_tasks_own_effects_lifo() {
        let probes = RunProbes::default();
        let fiber_handle = spawn_settled(
            &Context::new(),
            Effectful({
                let probes = probes.clone();
                move |ctx: Context| {
                    let (tx, mut rx) = tokio::sync::mpsc::channel::<u32>(8);
                    let task_ctx = ctx.clone();
                    let task_probes = probes.clone();
                    ctx.run(async move {
                        task_ctx
                            .effect_sync(move || {
                                task_probes.pump_effect_ran.fetch_add(1, Ordering::SeqCst);
                                drop(tx);
                            })
                            .expect("the task's own generation admits");
                        task_probes.task_entered.notify_one();
                        while rx.recv().await.is_some() {}
                        task_probes.task_finished.fetch_add(1, Ordering::SeqCst);
                    })?;
                    let after = probes.after_effect_ran.clone();
                    ctx.effect_sync(move || {
                        after.fetch_add(1, Ordering::SeqCst);
                    })?;
                    Ok(())
                }
            }),
        )
        .await;
        probes.task_entered.notified().await;

        bounded(2000, fiber_handle.dispose())
            .await
            .expect("drain must join the task after tearing down its cleanups")
            .unwrap();

        assert_eq!(
            probes.pump_effect_ran.load(Ordering::SeqCst),
            1,
            "the task's own cleanup ran at drain"
        );
        assert_eq!(
            probes.after_effect_ran.load(Ordering::SeqCst),
            1,
            "fiber cleanups registered after run still ran (LIFO before the join)"
        );
        assert_eq!(
            probes.task_finished.load(Ordering::SeqCst),
            1,
            "the task observed its stream ending and returned before the join"
        );
    }

    async fn run_drain_join_contains_a_panicking_task() {
        let ctx = Context::new();
        let reports = Arc::new(BufferExporter::new(8, Level::Warn).unwrap());
        ctx.add_exporter(reports.clone()).unwrap();
        let after = Arc::new(AtomicU32::new(0));

        let fiber_handle = spawn_settled(
            &ctx,
            Effectful({
                let after = after.clone();
                move |ctx: Context| {
                    ctx.run(async {
                        panic!("task exploded at drain");
                    })?;
                    let after = after.clone();
                    ctx.effect_sync(move || {
                        after.fetch_add(1, Ordering::SeqCst);
                    })?;
                    Ok(())
                }
            }),
        )
        .await;

        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = bounded(2000, fiber_handle.dispose()).await;
        std::panic::set_hook(default_hook);
        outcome
            .expect("drain-join contains the panicking task")
            .unwrap();
        assert_eq!(
            after.load(Ordering::SeqCst),
            1,
            "the drain continued past the contained task panic"
        );
        let texts: Vec<String> = reports
            .snapshot()
            .into_iter()
            .map(|record| record.text().to_owned())
            .collect();
        assert_eq!(
            texts,
            ["cordis: ctx.run task panicked: task exploded at drain".to_owned()],
            "the contained task panic is reported through the fiber's logger"
        );
    }

    async fn run_off_the_runtime_refuses_and_starts_nothing() {
        let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
        let fiber_handle = spawn_settled(
            &Context::new(),
            Effectful({
                let slot = slot.clone();
                move |ctx: Context| {
                    *slot.lock() = Some(ctx);
                    Ok(())
                }
            }),
        )
        .await;
        let probe = slot.lock().clone().unwrap();
        let started = Arc::new(AtomicU32::new(0));
        let s = started.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let err = probe
                .run(async move {
                    s.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap_err();
            tx.send(err).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(
            rx.recv().unwrap(),
            TaskRegistrationError::ExecutorUnavailable
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            0,
            "an executor-unavailable refusal never polled the task"
        );
        bounded(2000, fiber_handle.dispose())
            .await
            .expect("the refusal left nothing generation-owned behind")
            .unwrap();
        *slot.lock() = None;
    }

    async fn run_on_a_disposed_fiber_refuses_and_starts_nothing() {
        let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
        let fiber_handle = spawn_settled(
            &Context::new(),
            Effectful({
                let slot = slot.clone();
                move |ctx: Context| {
                    *slot.lock() = Some(ctx);
                    Ok(())
                }
            }),
        )
        .await;
        fiber_handle.dispose().await.unwrap();

        let dead = slot.lock().clone().unwrap();
        let started = Arc::new(AtomicU32::new(0));
        let s = started.clone();
        let err = dead
            .run(async move {
                s.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap_err();
        assert_eq!(err, TaskRegistrationError::InactiveContext);
        assert_eq!(
            started.load(Ordering::SeqCst),
            0,
            "an inactive refusal never polled the task"
        );
        drop(dead);
        *slot.lock() = None;
    }

    async fn run_task_stays_generation_owned_after_caller_cancellation() {
        let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
        let fiber_handle = spawn_settled(
            &Context::new(),
            Effectful({
                let slot = slot.clone();
                move |ctx: Context| {
                    *slot.lock() = Some(ctx);
                    Ok(())
                }
            }),
        )
        .await;
        let fiber_ctx = slot.lock().clone().unwrap();

        let probes = RunProbes::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u32>(8);
        let caller = tokio::spawn({
            let fiber_ctx = fiber_ctx.clone();
            let probes = probes.clone();
            let tx_in_task = tx.clone();
            async move {
                let task_ctx = fiber_ctx.clone();
                let task_probes = probes.clone();
                fiber_ctx
                    .run(async move {
                        task_ctx
                            .effect_sync(move || {
                                task_probes.pump_effect_ran.fetch_add(1, Ordering::SeqCst);
                                drop(tx_in_task);
                            })
                            .expect("the task's own generation admits");
                        task_probes.task_entered.notify_one();
                        while rx.recv().await.is_some() {
                            task_probes.received.fetch_add(1, Ordering::SeqCst);
                            task_probes.received_notify.notify_one();
                        }
                        task_probes.task_finished.fetch_add(1, Ordering::SeqCst);
                    })
                    .expect("registration commits before the caller can be cancelled");
                std::future::pending::<()>().await
            }
        });
        probes.task_entered.notified().await;
        caller.abort();
        assert!(
            caller.await.unwrap_err().is_cancelled(),
            "the caller was cancelled after the commit"
        );

        tx.send(7).await.unwrap();
        bounded(2000, {
            let probes = probes.clone();
            async move {
                while probes.received.load(Ordering::SeqCst) == 0 {
                    probes.received_notify.notified().await;
                }
            }
        })
        .await
        .expect("the task outlived its cancelled caller");

        drop(tx);
        bounded(2000, fiber_handle.dispose())
            .await
            .expect("drain joins the abandoned task")
            .unwrap();
        assert_eq!(
            probes.pump_effect_ran.load(Ordering::SeqCst),
            1,
            "the task's own cleanup ran at drain"
        );
        assert_eq!(
            probes.task_finished.load(Ordering::SeqCst),
            1,
            "the task observed its stream ending and returned before the join"
        );
        drop(fiber_ctx);
        *slot.lock() = None;
    }

    async fn run_task_polling_and_output_destruction_stay_outside_framework_locks() {
        struct DropRegisters {
            ctx: Context,
            done: Arc<tokio::sync::Notify>,
        }
        impl Drop for DropRegisters {
            fn drop(&mut self) {
                let _ = self.ctx.effect_sync(|| {}).expect("the root admits");
                self.done.notify_one();
            }
        }

        let ctx = Context::new();
        let done = Arc::new(tokio::sync::Notify::new());
        let d = done.clone();
        let task_ctx = ctx.clone();
        ctx.run(async move {
            let _ = task_ctx
                .effect_sync(|| {})
                .expect("polled outside the lock");
            DropRegisters {
                ctx: task_ctx,
                done: d,
            }
        })
        .unwrap();
        bounded(2000, done.notified())
            .await
            .expect("polling and output destruction tripped no framework lock");
    }

    async fn drain_joining_a_task_whose_output_drop_reenters_completes() {
        struct DropRegistersOnDrain {
            ctx: Context,
            dropped: Arc<tokio::sync::Notify>,
        }
        impl Drop for DropRegistersOnDrain {
            fn drop(&mut self) {
                let _ = self.ctx.effect_sync(|| {});
                self.dropped.notify_one();
            }
        }

        let parked = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());
        let release_rx: BarrierSlot<tokio::sync::oneshot::Receiver<()>> = Arc::new(Mutex::new(None));
        let (release_tx, rx) = tokio::sync::oneshot::channel();
        *release_rx.lock() = Some(rx);

        let fiber_handle = spawn_settled(
            &Context::new(),
            Effectful({
                let parked = parked.clone();
                let dropped = dropped.clone();
                let release_rx = release_rx.clone();
                move |ctx: Context| {
                    let task_ctx = ctx.clone();
                    let parked = parked.clone();
                    let dropped = dropped.clone();
                    let release = release_rx.lock().take().expect("applied once");
                    ctx.run(async move {
                        parked.notify_one();
                        let _ = release.await;
                        DropRegistersOnDrain {
                            ctx: task_ctx,
                            dropped,
                        }
                    })?;
                    Ok(())
                }
            }),
        )
        .await;
        parked.notified().await;

        let drain = tokio::spawn({
            let fiber_handle = fiber_handle.clone();
            async move { fiber_handle.dispose().await }
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let _ = release_tx.send(());

        bounded(2000, drain)
            .await
            .expect("the drain-join was not wedged by the output's Drop")
            .unwrap()
            .unwrap();
        bounded(2000, dropped.notified())
            .await
            .expect("the output's Drop ran");
    }

    async fn t112_observer_failure_lifecycle_matrix() {
        for observer_panics in [false, true] {
            for source_fails in [false, true] {
                for cleanup_panics in [false, true] {
                    let ctx = Context::new();
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    ctx.observe_runtime(cordis_core::event::observer(
                        move |_: Context, _: cordis_core::observation::RuntimeObservation| {
                            let tx = tx.clone();
                            async move {
                                let _ = tx.send(());
                                assert!(!observer_panics, "T112 observer panic");
                                Err::<(), _>(std::io::Error::other("T112 observer error"))
                            }
                        },
                    ))
                    .unwrap();
                    let attempts = Arc::new(AtomicUsize::new(0));
                    let counted = attempts.clone();
                    let ledger = Arc::new(Mutex::new(Vec::new()));
                    let cleanup_ledger = ledger.clone();
                    let outcome = ctx
                        .spawn(PreparedPlugin::from_input(
                            Effectful(move |ctx: Context| {
                                for occurrence in 0..3 {
                                    let ledger = cleanup_ledger.clone();
                                    let counted = counted.clone();
                                    ctx.effect_sync(move || -> Result<(), std::io::Error> {
                                        counted.fetch_add(1, Ordering::SeqCst);
                                        ledger.lock().push(occurrence);
                                        assert!(!cleanup_panics, "T112 cleanup panic");
                                        Err(std::io::Error::other("T112 cleanup error"))
                                    })?;
                                }
                                if source_fails {
                                    Err("T112 source error".into())
                                } else {
                                    Ok(())
                                }
                            }),
                            (),
                        ))
                        .await;
                    assert_eq!(outcome.is_err(), source_fails, "source classification");
                    if let Ok(handle) = outcome {
                        assert_eq!(handle.state(), FiberState::Active);
                        assert!(ledger.lock().is_empty(), "cleanup cannot precede disposal");
                        handle.dispose().await.unwrap();
                        handle.dispose().await.unwrap();
                        assert_eq!(handle.state(), FiberState::Disposed);
                    }
                    assert_eq!(
                        *ledger.lock(),
                        vec![2, 1, 0],
                        "T112 exact reverse terminal cleanup ledger"
                    );
                    bounded(5_000, rx.recv()).await.unwrap().unwrap();
                    assert_eq!(
                        attempts.load(Ordering::SeqCst),
                        3,
                        "each occurrence attempted once"
                    );
                    assert_eq!(
                        ordinary_fiber_count(&ctx),
                        0,
                        "observation cannot retain lifecycle authority"
                    );
                }
            }
        }
    }
}
