//! Synchronous timer registration contract suite: total error precedence
//! (`ZeroPeriod -> InactiveContext -> TimerUnavailable -> DeadlineOutOfRange`),
//! generation-admission rollback (`cleanup.abandon()`), and paused-clock pinning.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use cordis_core::{Context, FiberHandle, Plugin, PreparedPlugin};
use cordis_timer::{TimerCancelled, TimerExt, TimerRegistrationError};
use harness::cordis_test;
use parking_lot::Mutex;
use tokio::runtime as tokio_rt;
use tokio_rt::Builder as TokioBuilder;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct Capture(Arc<Mutex<Option<Context>>>);

impl Plugin for Capture {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        *self.0.lock() = Some(ctx);
        Ok(())
    }
}

async fn scoped_ctx(root: &Context) -> (FiberHandle, Context) {
    let captured = Arc::new(Mutex::new(None));
    let fiber_handle = root
        .spawn(PreparedPlugin::from_input(Capture(captured.clone()), ()))
        .await
        .unwrap();
    let ctx = captured.lock().take().unwrap();
    (fiber_handle, ctx)
}

#[derive(Clone, Copy, Debug)]
enum TimerConstructorKind {
    Sleep,
    Timeout,
    Interval,
}

#[derive(Clone, Copy, Debug)]
enum ContextLiveness {
    LiveFiber,
    DisposedFiber,
}

#[derive(Clone, Copy, Debug)]
enum TimerEnvironment {
    TimeEnabled,
    RuntimeWithoutTimeDriver,
    OffRuntime,
}

#[derive(Clone, Copy, Debug)]
enum DurationInput {
    Zero,
    Millis10,
    MaxOutOfRange,
}

impl DurationInput {
    const fn to_duration(self) -> Duration {
        match self {
            Self::Zero => Duration::ZERO,
            Self::Millis10 => Duration::from_millis(10),
            Self::MaxOutOfRange => Duration::MAX,
        }
    }
}

struct TimerErrorPrecedenceCase {
    name: &'static str,
    constructor: TimerConstructorKind,
    liveness: ContextLiveness,
    env: TimerEnvironment,
    duration: DurationInput,
    expected: Result<(), TimerRegistrationError>,
}

fn invoke_constructor(
    ctx: &Context,
    kind: TimerConstructorKind,
    duration: Duration,
) -> Result<(), TimerRegistrationError> {
    match kind {
        TimerConstructorKind::Sleep => ctx.sleep(duration).map(drop),
        TimerConstructorKind::Timeout => ctx
            .timeout(duration, std::future::pending::<()>())
            .map(drop),
        TimerConstructorKind::Interval => ctx.interval(duration).map(drop),
    }
}

fn run_timer_precedence_table(cases: &[TimerErrorPrecedenceCase]) {
    let _fd_guard = harness::FdLeakGuard::capture("run_timer_precedence_table");
    let setup_rt = TokioBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("build time-enabled setup runtime");
    let no_time_rt = TokioBuilder::new_current_thread()
        .build()
        .expect("build driverless current-thread runtime");

    let mut failures = Vec::new();

    for case in cases {
        let root = Context::new();
        let (handle, fiber_ctx) = setup_rt.block_on(async {
            let pair = scoped_ctx(&root).await;
            if matches!(case.liveness, ContextLiveness::DisposedFiber) {
                pair.0.dispose().await.unwrap();
            }
            pair
        });

        let duration = case.duration.to_duration();
        let got = match case.env {
            TimerEnvironment::TimeEnabled => {
                let _guard = setup_rt.enter();
                invoke_constructor(&fiber_ctx, case.constructor, duration)
            }
            TimerEnvironment::RuntimeWithoutTimeDriver => {
                let _guard = no_time_rt.enter();
                invoke_constructor(&fiber_ctx, case.constructor, duration)
            }
            TimerEnvironment::OffRuntime => {
                invoke_constructor(&fiber_ctx, case.constructor, duration)
            }
        };

        if got != case.expected {
            failures.push(format!(
                "[{}] expected {:?}, got {:?}",
                case.name, case.expected, got
            ));
        }

        // Invariant: any pre-delivery registration refusal on a live Fiber MUST
        // have called `cleanup.abandon()`, leaving the generation active for
        // subsequent valid timers and disposing cleanly with zero leaked hooks.
        if matches!(case.liveness, ContextLiveness::LiveFiber) {
            let follow_up_ok = {
                let _guard = setup_rt.enter();
                fiber_ctx.sleep(Duration::ZERO).is_ok()
            };
            if !follow_up_ok {
                failures.push(format!(
                    "[{}] live generation refused valid follow-up sleep(ZERO) after {:?}",
                    case.name, got
                ));
            }
            let dispose_res = setup_rt.block_on(handle.dispose());
            if dispose_res.is_err() {
                failures.push(format!(
                    "[{}] live fiber disposal failed after registration attempt: {dispose_res:?}",
                    case.name
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "TimerErrorPrecedenceCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

const POSITIVE_REGISTRATION_CASES: &[TimerErrorPrecedenceCase] = &[
    TimerErrorPrecedenceCase {
        name: "sleep_zero_on_live_time_enabled_succeeds",
        constructor: TimerConstructorKind::Sleep,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::Zero,
        expected: Ok(()),
    },
    TimerErrorPrecedenceCase {
        name: "sleep_finite_on_live_time_enabled_succeeds",
        constructor: TimerConstructorKind::Sleep,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::Millis10,
        expected: Ok(()),
    },
    TimerErrorPrecedenceCase {
        name: "timeout_zero_on_live_time_enabled_succeeds",
        constructor: TimerConstructorKind::Timeout,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::Zero,
        expected: Ok(()),
    },
    TimerErrorPrecedenceCase {
        name: "interval_finite_on_live_time_enabled_succeeds",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::Millis10,
        expected: Ok(()),
    },
];

#[test]
fn positive_timer_registration_table() {
    run_timer_precedence_table(POSITIVE_REGISTRATION_CASES);
}

// ============================================================================
// 3. Boundary & Fail-Closed Error Precedence Table
//    Total order: ZeroPeriod -> InactiveContext -> TimerUnavailable -> DeadlineOutOfRange
// ============================================================================

const ERROR_PRECEDENCE_CASES: &[TimerErrorPrecedenceCase] = &[
    // Precedence 1: ZeroPeriod beats DisposedFiber + OffRuntime + RuntimeWithoutTimeDriver
    TimerErrorPrecedenceCase {
        name: "zero_period_beats_disposed_context_and_off_runtime",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::DisposedFiber,
        env: TimerEnvironment::OffRuntime,
        duration: DurationInput::Zero,
        expected: Err(TimerRegistrationError::ZeroPeriod),
    },
    TimerErrorPrecedenceCase {
        name: "zero_period_beats_disposed_context_on_enabled_runtime",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::DisposedFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::Zero,
        expected: Err(TimerRegistrationError::ZeroPeriod),
    },
    TimerErrorPrecedenceCase {
        name: "zero_period_beats_driverless_runtime_on_live_context",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::RuntimeWithoutTimeDriver,
        duration: DurationInput::Zero,
        expected: Err(TimerRegistrationError::ZeroPeriod),
    },
    // Precedence 2: InactiveContext beats OffRuntime, RuntimeWithoutTimeDriver, and DeadlineOutOfRange
    TimerErrorPrecedenceCase {
        name: "inactive_context_beats_off_runtime_and_out_of_range_on_sleep",
        constructor: TimerConstructorKind::Sleep,
        liveness: ContextLiveness::DisposedFiber,
        env: TimerEnvironment::OffRuntime,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::InactiveContext),
    },
    TimerErrorPrecedenceCase {
        name: "inactive_context_beats_driverless_runtime_and_out_of_range_on_timeout",
        constructor: TimerConstructorKind::Timeout,
        liveness: ContextLiveness::DisposedFiber,
        env: TimerEnvironment::RuntimeWithoutTimeDriver,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::InactiveContext),
    },
    TimerErrorPrecedenceCase {
        name: "inactive_context_beats_off_runtime_on_nonzero_interval",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::DisposedFiber,
        env: TimerEnvironment::OffRuntime,
        duration: DurationInput::Millis10,
        expected: Err(TimerRegistrationError::InactiveContext),
    },
    // Precedence 3: TimerUnavailable beats DeadlineOutOfRange (and rolls back cleanup.abandon())
    TimerErrorPrecedenceCase {
        name: "off_runtime_timer_unavailable_beats_out_of_range_on_sleep",
        constructor: TimerConstructorKind::Sleep,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::OffRuntime,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::TimerUnavailable),
    },
    TimerErrorPrecedenceCase {
        name: "driverless_runtime_timer_unavailable_beats_out_of_range_on_timeout",
        constructor: TimerConstructorKind::Timeout,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::RuntimeWithoutTimeDriver,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::TimerUnavailable),
    },
    TimerErrorPrecedenceCase {
        name: "driverless_runtime_refuses_nonzero_interval_and_abandons_cleanup",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::RuntimeWithoutTimeDriver,
        duration: DurationInput::Millis10,
        expected: Err(TimerRegistrationError::TimerUnavailable),
    },
    TimerErrorPrecedenceCase {
        name: "off_runtime_refuses_nonzero_interval_and_abandons_cleanup",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::OffRuntime,
        duration: DurationInput::Millis10,
        expected: Err(TimerRegistrationError::TimerUnavailable),
    },
    // Precedence 4: DeadlineOutOfRange when LiveFiber + TimeEnabled + Duration::MAX
    TimerErrorPrecedenceCase {
        name: "out_of_range_sleep_refuses_and_abandons_cleanup",
        constructor: TimerConstructorKind::Sleep,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::DeadlineOutOfRange),
    },
    TimerErrorPrecedenceCase {
        name: "out_of_range_timeout_refuses_and_abandons_cleanup",
        constructor: TimerConstructorKind::Timeout,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::DeadlineOutOfRange),
    },
    TimerErrorPrecedenceCase {
        name: "out_of_range_interval_refuses_and_abandons_cleanup",
        constructor: TimerConstructorKind::Interval,
        liveness: ContextLiveness::LiveFiber,
        env: TimerEnvironment::TimeEnabled,
        duration: DurationInput::MaxOutOfRange,
        expected: Err(TimerRegistrationError::DeadlineOutOfRange),
    },
];

#[test]
fn timer_registration_error_precedence_and_rollback_table() {
    run_timer_precedence_table(ERROR_PRECEDENCE_CASES);
}

// ============================================================================
// 4. Concurrency, Paused-Clock Pinning & Cross-Task Delivery Probes
// ============================================================================

#[test]
fn zero_sleep_is_valid_and_deadline_is_pinned_at_construction() {
    let _fd_guard =
        harness::FdLeakGuard::capture("zero_sleep_is_valid_and_deadline_is_pinned_at_construction");
    let paused_rt = TokioBuilder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("build paused-clock runtime");
    paused_rt.block_on(async {
        let ctx = Context::new();
        assert!(ctx.sleep(Duration::ZERO).unwrap().await.is_ok());

        let start = tokio::time::Instant::now();
        let sleep = ctx.sleep(Duration::from_millis(10)).unwrap();
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(sleep.await.is_ok());
        assert_eq!(
            tokio::time::Instant::now(),
            start + Duration::from_millis(10)
        );
    });
}

#[test]
fn standing_generation_cancellation_is_observed_before_sleep_parks() {
    let _fd_guard = harness::FdLeakGuard::capture(
        "standing_generation_cancellation_is_observed_before_sleep_parks",
    );
    let paused_rt = TokioBuilder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("build paused-clock runtime");
    paused_rt.block_on(async {
        let root = Context::new();
        let (fiber_handle, ctx) = scoped_ctx(&root).await;
        let sleep = ctx.sleep(Duration::from_secs(60)).unwrap();
        fiber_handle.dispose().await.unwrap();
        let before = tokio::time::Instant::now();
        assert!(matches!(sleep.await, Err(TimerCancelled)));
        assert_eq!(tokio::time::Instant::now(), before);
    });
}

cordis_test! {
    async fn generation_cleanup_cancels_a_constructed_sleep_once() {
        let root = Context::new();
        let (fiber_handle, ctx) = scoped_ctx(&root).await;
        let sleep = ctx.sleep(Duration::from_secs(60)).unwrap();
        let task = tokio::spawn(sleep);
        tokio::task::yield_now().await;
        fiber_handle.dispose().await.unwrap();
        assert!(matches!(task.await.unwrap(), Err(TimerCancelled)));
    }

    async fn constructed_sleep_can_be_polled_from_another_task() {
        let ctx = Context::new();
        let sleep = ctx.sleep(Duration::from_millis(5)).unwrap();
        let task = tokio::spawn(sleep);
        assert!(matches!(task.await.unwrap(), Ok(())));
    }
}
