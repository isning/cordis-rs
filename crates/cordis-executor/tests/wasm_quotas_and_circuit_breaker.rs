#![cfg(feature = "experimental-foreign")]
//! Integration tests for Wasmtime 50 resource quotas (fuel exhaustion,
//! StoreLimits memory cap), zero leaked Stores, ExecutorMetrics, and
//! CircuitBreaker state transitions.

#[path = "../../../tests/support/harness.rs"]
mod harness;
#[path = "wasm_quotas_and_circuit_breaker_parts/limits_perturbation.rs"]
mod limits_perturbation;

use std::time::Duration;

use cordis_core::Context as CoreContext;
use cordis_executor::{
    CircuitBreaker, CircuitBreakerConfig, CircuitBreakerState, WasmComponentDefinition,
    WasmResourceLimits, WasmtimeExecutor,
};

#[tokio::test]
async fn infinite_loop_wasm_guest_traps_on_fuel_exhaustion_with_zero_store_leak() {
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (loop $spin
                    (br $spin)
                )
                (i32.const 0)
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("valid WAT");

    let limits = WasmResourceLimits {
        fuel_budget: Some(10_000),
        fuel_async_yield_interval: Some(2_000),
        ..WasmResourceLimits::default()
    };
    let executor = WasmtimeExecutor::with_limits(limits).expect("create WasmtimeExecutor");
    let def =
        WasmComponentDefinition::from_bytes("quota.infinite.loop", "quota.infinite.loop", wasm)
            .expect("valid core wasm definition");
    let prepared = executor.prepare_plugin(def).expect("prepare plugin");

    let root = CoreContext::new();
    let err = root
        .spawn(prepared)
        .await
        .expect_err("infinite loop guest must trap on fuel exhaustion");
    let msg = err.to_string();
    assert!(
        msg.contains("fuel") || msg.contains("trap"),
        "expected fuel trap diagnostic, got: {msg}"
    );
    assert_eq!(
        executor.live_store_count(),
        0,
        "trapped Wasm Store must be dropped cleanly"
    );
    assert!(
        executor.metrics().snapshot().traps_total >= 1,
        "trap metric must increment on fuel exhaustion"
    );
}

#[tokio::test]
async fn memory_bomb_wasm_guest_is_blocked_by_store_limits() {
    // Guest requests 1 page (64 KiB) initially, then tries to grow by 100 pages (6.4 MiB)
    // under a 256 KiB memory cap; memory.grow returns -1 (0xFFFFFFFF), which guest reports
    // as non-zero status code.
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (if (result i32) (i32.eq (memory.grow (i32.const 100)) (i32.const -1))
                    (then (i32.const 42))
                    (else (i32.const 0))
                )
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("valid WAT");

    let limits = WasmResourceLimits {
        max_memory_bytes: 256 * 1024, // 4 pages max
        ..WasmResourceLimits::default()
    };
    let executor = WasmtimeExecutor::with_limits(limits).expect("create WasmtimeExecutor");
    let def = WasmComponentDefinition::from_bytes("quota.memory.bomb", "quota.memory.bomb", wasm)
        .expect("valid core wasm definition");
    let prepared = executor.prepare_plugin(def).expect("prepare plugin");

    let root = CoreContext::new();
    let err = root
        .spawn(prepared)
        .await
        .expect_err("memory.grow past max_memory_bytes must be denied by StoreLimits");
    assert!(
        err.to_string().contains("42"),
        "expected guest to observe memory.grow == -1 (status 42), got: {err}"
    );
    assert_eq!(executor.live_store_count(), 0);
}

#[tokio::test]
async fn circuit_breaker_trips_open_and_recovers_after_cooldown() {
    let breaker = CircuitBreaker::new(CircuitBreakerConfig {
        failure_threshold: 3,
        cooldown: Duration::from_millis(30),
    });

    assert_eq!(breaker.state(), CircuitBreakerState::Closed);
    breaker
        .acquire_permit()
        .expect("closed breaker admits")
        .record_success();

    assert_eq!(
        breaker.acquire_permit().unwrap().record_failure(),
        CircuitBreakerState::Closed
    );
    assert_eq!(
        breaker.acquire_permit().unwrap().record_failure(),
        CircuitBreakerState::Closed
    );
    assert_eq!(
        breaker.acquire_permit().unwrap().record_failure(),
        CircuitBreakerState::Open
    );
    assert_eq!(breaker.state(), CircuitBreakerState::Open);

    let err = breaker
        .acquire_permit()
        .expect_err("open breaker must reject calls");
    assert_eq!(err.consecutive_failures, 3);

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(breaker.state(), CircuitBreakerState::HalfOpen);
    let permit = breaker
        .acquire_permit()
        .expect("first half-open probe must be admitted");
    assert!(
        breaker.acquire_permit().is_err(),
        "concurrent second probe must wait while first probe is in flight"
    );

    permit.record_success();
    assert_eq!(breaker.state(), CircuitBreakerState::Closed);
    assert_eq!(breaker.consecutive_failures(), 0);
}

#[tokio::test]
async fn circuit_breaker_half_open_failed_probe_reopens_and_isolates_stale_permits() {
    // 1. HalfOpen -> Open on failed probe.
    let breaker = CircuitBreaker::new(CircuitBreakerConfig {
        failure_threshold: 2,
        cooldown: Duration::from_millis(30),
    });
    assert_eq!(
        breaker.acquire_permit().unwrap().record_failure(),
        CircuitBreakerState::Closed
    );
    assert_eq!(
        breaker.acquire_permit().unwrap().record_failure(),
        CircuitBreakerState::Open
    );

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(breaker.state(), CircuitBreakerState::HalfOpen);

    let failed_probe = breaker
        .acquire_permit()
        .expect("half-open probe should be admitted");
    assert_eq!(failed_probe.record_failure(), CircuitBreakerState::Open);
    assert_eq!(breaker.state(), CircuitBreakerState::Open);
    assert!(
        breaker.acquire_permit().is_err(),
        "re-opened breaker must reject calls until cooldown elapses again"
    );

    // 2. Stale non-probe permits from before tripping cannot reset Open state
    //    or clobber an active HalfOpen probe.
    let iso = CircuitBreaker::new(CircuitBreakerConfig {
        failure_threshold: 2,
        cooldown: Duration::from_millis(30),
    });
    let stale_success = iso.acquire_permit().expect("closed permit 1");
    let stale_failure = iso.acquire_permit().expect("closed permit 2");
    let trip_1 = iso.acquire_permit().expect("closed permit 3");
    let trip_2 = iso.acquire_permit().expect("closed permit 4");

    assert_eq!(trip_1.record_failure(), CircuitBreakerState::Closed);
    assert_eq!(trip_2.record_failure(), CircuitBreakerState::Open);
    assert_eq!(iso.state(), CircuitBreakerState::Open);

    // Late success from a pre-open non-probe permit must be ignored.
    stale_success.record_success();
    assert_eq!(iso.state(), CircuitBreakerState::Open);

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(iso.state(), CircuitBreakerState::HalfOpen);

    let probe = iso.acquire_permit().expect("half-open probe admitted");
    // Late failure from a pre-open non-probe permit must be ignored and must not
    // re-open the breaker or release the active probe slot.
    assert_eq!(
        stale_failure.record_failure(),
        CircuitBreakerState::HalfOpen
    );
    assert_eq!(iso.state(), CircuitBreakerState::HalfOpen);
    assert!(
        iso.acquire_permit().is_err(),
        "active half-open probe must still hold the probe slot"
    );

    probe.record_success();
    assert_eq!(iso.state(), CircuitBreakerState::Closed);
    assert_eq!(iso.consecutive_failures(), 0);
}

#[derive(Clone, Copy)]
enum ProbeOutcome {
    DropUncommittedOnCancelOrPanic,
    FailProbe,
    SucceedProbe,
}

struct CircuitBreakerTransitionCase {
    name: &'static str,
    probe_sequence: &'static [ProbeOutcome],
    expected_final_state: CircuitBreakerState,
}

const CIRCUIT_BREAKER_TRANSITION_CASES: &[CircuitBreakerTransitionCase] = &[
    CircuitBreakerTransitionCase {
        name: "half_open_dropped_probe_returns_slot_so_next_probe_closes_breaker",
        probe_sequence: &[
            ProbeOutcome::DropUncommittedOnCancelOrPanic,
            ProbeOutcome::DropUncommittedOnCancelOrPanic,
            ProbeOutcome::SucceedProbe,
        ],
        expected_final_state: CircuitBreakerState::Closed,
    },
    CircuitBreakerTransitionCase {
        name: "half_open_dropped_probe_followed_by_failed_probe_reopens_breaker",
        probe_sequence: &[
            ProbeOutcome::DropUncommittedOnCancelOrPanic,
            ProbeOutcome::FailProbe,
        ],
        expected_final_state: CircuitBreakerState::Open,
    },
];

#[test]
fn circuit_breaker_half_open_dropped_probe_does_not_permanently_wedge_table() {
    let mut failures = Vec::new();
    for case in CIRCUIT_BREAKER_TRANSITION_CASES {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown: Duration::from_millis(25),
        });
        assert_eq!(
            breaker.acquire_permit().unwrap().record_failure(),
            CircuitBreakerState::Closed
        );
        assert_eq!(
            breaker.acquire_permit().unwrap().record_failure(),
            CircuitBreakerState::Open
        );

        std::thread::sleep(Duration::from_millis(35));
        if breaker.state() != CircuitBreakerState::HalfOpen {
            failures.push(format!("{}: expected HalfOpen after cooldown", case.name));
            continue;
        }

        for (idx, &step) in case.probe_sequence.iter().enumerate() {
            let Ok(permit) = breaker.acquire_permit() else {
                failures.push(format!(
                    "{}: step {idx} failed to acquire HalfOpen probe permit (breaker wedged!)",
                    case.name
                ));
                break;
            };
            match step {
                ProbeOutcome::DropUncommittedOnCancelOrPanic => {
                    // Simulates mid-probe cancellation or panic dropping `CircuitPermit`
                    // without calling `record_success` or `record_failure`.
                    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _owned_permit = permit;
                        panic!("simulated half-open probe cancellation/panic");
                    }));
                    assert!(caught.is_err());
                    if breaker.state() != CircuitBreakerState::HalfOpen {
                        failures.push(format!(
                            "{}: step {idx} dropping uncommitted probe left HalfOpen state",
                            case.name
                        ));
                    }
                }
                ProbeOutcome::FailProbe => {
                    permit.record_failure();
                }
                ProbeOutcome::SucceedProbe => {
                    permit.record_success();
                }
            }
        }

        if breaker.state() != case.expected_final_state {
            failures.push(format!(
                "{}: expected {:?}, got {:?}",
                case.name,
                case.expected_final_state,
                breaker.state()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
