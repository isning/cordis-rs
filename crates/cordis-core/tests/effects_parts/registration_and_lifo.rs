//! Four-section contract suite for `Context::effect` / `Context::effect_sync`
//! registration admission, `4 KiB` UTF-8 panic diagnostic truncation, and
//! cross-resource LIFO drain ordering.

use crate::common::ordinary_fiber_count;
use crate::harness::{self, cordis_test};
use crate::effects::{ApplyFailure, BarrierSlot, Effectful, RegistrationSlot, spawn_settled};
use cordis_core::effect::{EffectFailureKind, EffectRegistrationError};
use cordis_core::event::observer_sync;
use cordis_core::lifecycle::SpawnError;
use cordis_core::logger::BufferExporter;
use cordis_core::{
    Context, Event, FiberState, InjectSpec, Level, Plugin, PreparedPlugin, Routing, Service,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

// ============================================================================
// ============================================================================

struct DisposeTruncateCase {
    name: &'static str,
    is_async: bool,
    ascii_prefix: usize,
    tail: &'static str,
    expected_len: usize,
}

async fn run_dispose_truncate_table(cases: &[DisposeTruncateCase]) {
    let mut failures = Vec::new();
    for case in cases {
        let ctx = Context::new();
        let reports = Arc::new(BufferExporter::new(8, Level::Warn).unwrap());
        ctx.add_exporter(reports.clone()).unwrap();

        let mut payload = "w".repeat(case.ascii_prefix);
        payload.push_str(case.tail);
        let reg = if case.is_async {
            ctx.effect(move || async move {
                tokio::task::yield_now().await;
                if !payload.is_empty() {
                    std::panic::panic_any(payload);
                }
                Ok::<(), std::io::Error>(())
            })
            .unwrap()
        } else {
            ctx.effect_sync(move || -> () {
                std::panic::panic_any(payload);
            })
            .unwrap()
        };

        let err = reg.dispose().await.unwrap_err();
        if err.kind() != EffectFailureKind::Panic {
            failures.push(format!("[{}] expected Panic kind", case.name));
        }
        if err.diagnostic().len() != case.expected_len {
            failures.push(format!(
                "[{}] expected truncated len {}, got {}",
                case.name,
                case.expected_len,
                err.diagnostic().len()
            ));
        }
        if !reports.snapshot().is_empty() {
            failures.push(format!(
                "[{}] manual dispose must return failure directly without warn export",
                case.name
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "DisposeTruncateCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// ============================================================================

const DISPOSE_TRUNCATE_CASES: &[DisposeTruncateCase] = &[
    DisposeTruncateCase {
        name: "sync_effect_panic_exact_4096_bytes",
        is_async: false,
        ascii_prefix: 4096,
        tail: "",
        expected_len: 4096,
    },
    DisposeTruncateCase {
        name: "sync_effect_panic_multibyte_crab_straddling_4096",
        is_async: false,
        ascii_prefix: 4094,
        tail: "🦀_tail",
        expected_len: 4094,
    },
    DisposeTruncateCase {
        name: "async_effect_panic_multibyte_utf8_straddling_4096",
        is_async: true,
        ascii_prefix: 4095,
        tail: "é_tail",
        expected_len: 4095,
    },
];

cordis_test! {
    async fn effect_dispose_panic_truncates_at_4kib_utf8_boundary_table() {
        run_dispose_truncate_table(DISPOSE_TRUNCATE_CASES).await;
    }
}

// ============================================================================
// ============================================================================

pub(crate) async fn verify_sync_cleanup_disposes_via_registration() {
    let ctx = Context::new();
    let ran = Arc::new(AtomicU32::new(0));
    let r = ran.clone();

    let registration = ctx
        .effect_sync(move || {
            r.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

    assert_eq!(ran.load(Ordering::SeqCst), 0, "cleanup deferred");
    assert!(
        registration.dispose().await.expect("cleanup succeeded"),
        "the manual claim won"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 1, "dispose ran the cleanup");
}

pub(crate) async fn verify_async_cleanup_disposes_via_registration() {
    let ctx = Context::new();
    let ran = Arc::new(AtomicU32::new(0));
    let r = ran.clone();

    let registration = ctx
        .effect(move || {
            let r = r.clone();
            async move {
                tokio::task::yield_now().await;
                r.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();

    assert!(registration.dispose().await.expect("cleanup succeeded"));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "dispose awaited the async cleanup"
    );
}

pub(crate) async fn verify_dispose_reports_returned_error_and_consumes_the_occurrence() {
    #[derive(Debug, thiserror::Error)]
    #[error("offline boom")]
    struct Offline;

    let ran = Arc::new(AtomicU32::new(0));
    let slot: RegistrationSlot = Arc::new(Mutex::new(None));
    let (s, r) = (slot.clone(), ran.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *s.lock() = Some(
                ctx.effect_sync({
                    let r = r.clone();
                    move || -> Result<(), Offline> {
                        r.fetch_add(1, Ordering::SeqCst);
                        Err(Offline)
                    }
                })
                .unwrap(),
            );
            Ok(())
        }),
    )
    .await;
    let registration = slot.lock().take().unwrap();
    let failure = registration
        .dispose()
        .await
        .expect_err("the cleanup returned an error");
    assert_eq!(failure.kind(), EffectFailureKind::ReturnedError);
    assert_eq!(failure.diagnostic(), "offline boom");
    assert_eq!(ran.load(Ordering::SeqCst), 1, "cleanup ran once");

    fiber_handle.dispose().await.unwrap();
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "a failed occurrence is consumed, not restored: the drain skips it"
    );
}

pub(crate) async fn verify_dispose_reports_panic_and_consumes_the_occurrence() {
    let ran = Arc::new(AtomicU32::new(0));
    let slot: RegistrationSlot = Arc::new(Mutex::new(None));
    let (s, r) = (slot.clone(), ran.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *s.lock() = Some(
                ctx.effect_sync({
                    let r = r.clone();
                    move || -> () {
                        r.fetch_add(1, Ordering::SeqCst);
                        std::panic::panic_any("dispose panic payload".to_owned());
                    }
                })
                .unwrap(),
            );
            Ok(())
        }),
    )
    .await;

    let registration = slot.lock().take().unwrap();
    let failure = registration
        .dispose()
        .await
        .expect_err("the cleanup panicked");
    assert_eq!(failure.kind(), EffectFailureKind::Panic);
    assert_eq!(failure.diagnostic(), "dispose panic payload");

    fiber_handle.dispose().await.unwrap();
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the drain skips the consumed occurrence"
    );
}

// ============================================================================
// ============================================================================

struct PreparedResource;

pub(crate) async fn verify_commit_transfers_the_obligation_to_the_generation() {
    let cleaned = Arc::new(AtomicU32::new(0));
    let cell: BarrierSlot<Arc<PreparedResource>> = Arc::new(Mutex::new(None));
    let resource = Arc::new(PreparedResource);
    *cell.lock() = Some(resource.clone());
    let weak = Arc::downgrade(&resource);

    let (c, slot) = (cleaned.clone(), cell.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            let resource = slot.lock().take().expect("applied once");
            drop(ctx.effect_sync({
                let c = c.clone();
                move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    drop(resource);
                }
            })?);
            Ok(())
        }),
    )
    .await;

    drop(resource);
    assert_eq!(cleaned.load(Ordering::SeqCst), 0, "nothing ran yet");
    assert_eq!(
        weak.strong_count(),
        1,
        "the committed cleanup obligation keeps the prepared resource alive"
    );

    fiber_handle.dispose().await.unwrap();
    assert_eq!(
        cleaned.load(Ordering::SeqCst),
        1,
        "the generation drain ran it"
    );
    assert!(
        weak.upgrade().is_none(),
        "the obligation's last reference was released with the drain"
    );
}

pub(crate) async fn verify_refusal_leaves_the_prepared_resource_with_the_caller() {
    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
    let s = slot.clone();
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *s.lock() = Some(ctx);
            Ok(())
        }),
    )
    .await;
    fiber_handle.dispose().await.unwrap();
    let dead_ctx = slot.lock().take().unwrap();

    let cleaned = Arc::new(AtomicU32::new(0));
    let resource = Arc::new(PreparedResource);
    let weak = Arc::downgrade(&resource);
    let result = dead_ctx.effect_sync({
        let (c, resource) = (cleaned.clone(), resource.clone());
        move || {
            c.fetch_add(1, Ordering::SeqCst);
            drop(resource);
        }
    });
    assert!(
        matches!(result, Err(EffectRegistrationError::InactiveContext)),
        "a closed generation refuses"
    );
    assert_eq!(cleaned.load(Ordering::SeqCst), 0, "nothing ran");
    assert_eq!(
        weak.strong_count(),
        1,
        "the caller still holds the prepared resource — rollback is theirs"
    );

    drop(resource);
    assert!(
        weak.upgrade().is_none(),
        "the refused closure was already released"
    );
}

struct Counter;

impl Service for Counter {
    const NAME: &'static str = "counter";
}

struct ProvidesCounter;

impl Plugin for ProvidesCounter {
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
        let outcome = ctx
            .provide(Arc::new(Counter))
            .map(|_| ())
            .map_err(|e| ApplyFailure(e.to_string()));
        async move { outcome }
    }
}

struct Dependent(Arc<Mutex<Option<Context>>>);

impl Plugin for Dependent {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ApplyFailure;

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(Counter::NAME)
    }

    fn prepare(&self, _config: ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), ApplyFailure>> + Send {
        *self.0.lock() = Some(ctx);
        std::future::ready(Ok(()))
    }
}

pub(crate) async fn verify_loading_and_active_generations_admit_cleanup() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
    let (o, s) = (order.clone(), slot.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            ctx.effect_sync({
                let o = o.clone();
                move || o.lock().push("loading")
            })?;
            *s.lock() = Some(ctx);
            Ok(())
        }),
    )
    .await;

    let ctx = slot.lock().clone().unwrap();
    ctx.effect_sync({
        let o = order.clone();
        move || o.lock().push("active")
    })
    .expect("an Active generation admits cleanup");

    fiber_handle.dispose().await.unwrap();
    assert_eq!(
        *order.lock(),
        vec!["active", "loading"],
        "both admitted, drained LIFO"
    );
    *slot.lock() = None;
}

pub(crate) async fn verify_pending_fiber_refuses_new_cleanup() {
    let ctx = Context::new();
    let provider = spawn_settled(&ctx, ProvidesCounter).await;

    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
    let dependent = spawn_settled(&ctx, Dependent(slot.clone())).await;

    provider.dispose().await.unwrap();
    dependent
        .wait_state(FiberState::Pending, Duration::from_secs(5))
        .await
        .expect("the dependent settles Pending");

    let pending_ctx = slot.lock().clone().unwrap();
    assert!(
        matches!(
            pending_ctx.effect_sync(|| {}),
            Err(EffectRegistrationError::InactiveContext)
        ),
        "a stable Pending fiber rejects new generation-owned cleanup"
    );
    assert!(
        matches!(
            pending_ctx.effect(|| std::future::ready(())),
            Err(EffectRegistrationError::InactiveContext)
        ),
        "the async path shares the gate"
    );
    drop(pending_ctx);
    *slot.lock() = None;
    dependent.dispose().await.unwrap();
}

pub(crate) async fn verify_failed_fiber_refuses_new_cleanup() {
    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(None));
    let applies = Arc::new(AtomicU32::new(0));
    let (s, a) = (slot.clone(), applies.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            *s.lock() = Some(ctx);
            if a.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err("apply boom".into())
            }
        }),
    )
    .await;
    fiber_handle
        .restart()
        .await
        .expect_err("the re-apply failed");
    assert_eq!(
        fiber_handle.state(),
        FiberState::Failed,
        "the failed restart parks Failed"
    );

    let failed_ctx = slot.lock().clone().unwrap();
    assert!(
        matches!(
            failed_ctx.effect_sync(|| {}),
            Err(EffectRegistrationError::InactiveContext)
        ),
        "a stable Failed fiber rejects new generation-owned cleanup"
    );
    drop(failed_ctx);
    *slot.lock() = None;
    fiber_handle.dispose().await.unwrap();
}

pub(crate) async fn verify_effect_cleanup_runs_on_unload_and_on_dispose() {
    let ran = Arc::new(AtomicU32::new(0));
    let r = ran.clone();
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            ctx.effect_sync({
                let r = r.clone();
                move || {
                    r.fetch_add(1, Ordering::SeqCst);
                }
            })?;
            Ok(())
        }),
    )
    .await;

    fiber_handle.restart().await.unwrap();
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "restart drained the old generation"
    );

    fiber_handle.dispose().await.unwrap();
    assert_eq!(
        ran.load(Ordering::SeqCst),
        2,
        "dispose drained the new generation"
    );
}

pub(crate) async fn verify_effect_sync_holds_lifo_position_against_async_effects() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

    let o = order.clone();
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            ctx.effect_sync({
                let o = o.clone();
                move || o.lock().push("sync-first")
            })?;
            ctx.effect({
                let o = o.clone();
                move || async move {
                    o.lock().push("async-second");
                }
            })?;
            Ok(())
        }),
    )
    .await;

    fiber_handle.dispose().await.unwrap();
    assert_eq!(*order.lock(), vec!["async-second", "sync-first"]);
}

struct Ping;

impl Event for Ping {
    const NAME: &'static str = "ping";
    type Args = ();
    type Output = ();
}

pub(crate) async fn verify_cross_resource_cleanup_holds_reverse_commit_positions() {
    let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
    let fired = Arc::new(AtomicUsize::new(0));

    let (b, f) = (buffer.clone(), fired.clone());
    let fiber_handle = spawn_settled(
        &Context::new(),
        Effectful(move |ctx: Context| {
            let tail_ctx = ctx.clone();
            ctx.effect(move || async move {
                tail_ctx.logger().warn("tail");
            })?;
            ctx.add_exporter(b.clone())?;
            let probe_a = ctx.clone();
            ctx.effect(move || async move {
                probe_a.logger().warn("a");
                probe_a
                    .emit::<Ping>(Routing::Scoped(probe_a.scope()), ())
                    .await
                    .unwrap();
            })?;
            let _listener = ctx
                .on::<Ping, _>(observer_sync({
                    let f = f.clone();
                    move |_, ()| -> Result<(), Infallible> {
                        f.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                }))
                .unwrap();
            let probe_b = ctx.clone();
            ctx.effect(move || async move {
                probe_b.logger().warn("b");
                probe_b
                    .emit::<Ping>(Routing::Scoped(probe_b.scope()), ())
                    .await
                    .unwrap();
            })?;
            let top_ctx = ctx.clone();
            ctx.effect(move || async move {
                top_ctx.logger().warn("top");
            })?;
            Ok(())
        }),
    )
    .await;

    fiber_handle.dispose().await.unwrap();

    let texts: Vec<String> = buffer
        .snapshot()
        .into_iter()
        .map(|record| record.text().to_owned())
        .collect();
    assert_eq!(
        texts,
        ["top", "b", "a"],
        "strict reverse-commit drain: the exporter detaches after probe-a \
         but before tail, so only top/b/a are recorded"
    );
    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "the listener unregisters between probe-b and probe-a: only b's emit reaches it"
    );
}

pub(crate) async fn verify_rollback_cleanup_failure_never_replaces_the_apply_error() {
    let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
    let rolled_back = Arc::new(AtomicU32::new(0));

    #[derive(Debug, thiserror::Error)]
    #[error("secondary cleanup boom")]
    struct Secondary;

    let rb = rolled_back.clone();
    let ctx = Context::new();
    ctx.add_exporter(buffer.clone()).unwrap();
    ctx.observe_runtime(cordis_core::event::observer(
        |_: Context, _: cordis_core::observation::RuntimeObservation| async {
            Err::<(), _>(std::io::Error::other("observer failure"))
        },
    ))
    .unwrap();
    ctx.observe_runtime(cordis_core::event::observer(
        |_: Context, _: cordis_core::observation::RuntimeObservation| async {
            if std::hint::black_box(true) {
                panic!("observer panic");
            }
            Ok::<(), Infallible>(())
        },
    ))
    .unwrap();

    let outcome = ctx
        .spawn(PreparedPlugin::from_input(
            Effectful(move |ctx: Context| {
                ctx.effect_sync({
                    let rb = rb.clone();
                    move || {
                        rb.fetch_add(1, Ordering::SeqCst);
                    }
                })?;
                ctx.effect_sync(|| -> Result<(), Secondary> { Err(Secondary) })?;
                Err("primary apply boom".into())
            }),
            (),
        ))
        .await;

    let SpawnError::InitialApply(failure) = outcome.expect_err("the initial apply failed") else {
        panic!("expected InitialApply");
    };
    assert!(
        failure.diagnostic().contains("primary apply boom"),
        "the lifecycle failure stays the apply failure: {failure}"
    );
    assert!(
        !failure.diagnostic().contains("secondary cleanup boom"),
        "a rollback cleanup failure never replaces it: {failure}"
    );
    assert_eq!(
        rolled_back.load(Ordering::SeqCst),
        1,
        "rollback was attempt-all"
    );
    assert_eq!(
        ordinary_fiber_count(&ctx),
        0,
        "no resident attempted Fiber survives the failed creation"
    );

    let texts: Vec<String> = buffer
        .snapshot()
        .into_iter()
        .map(|record| record.text().to_owned())
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t == "cordis: effect cleanup returned an error: secondary cleanup boom"),
        "the rollback failure was reported as a diagnostic: {texts:?}"
    );
}
