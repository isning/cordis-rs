//! Wasmtime 50 resource quotas, circuit breaker, and core observability metrics.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use thiserror::Error;

/// Wasmtime instance allocation strategy for [`WasmResourceLimits`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WasmAllocationMode {
    /// Low-footprint on-demand allocation (default; keeps 1,000-plugin RSS < 100 MiB).
    #[default]
    OnDemand,
    /// Pre-reserved virtual memory pooling allocator (64-bit targets) for
    /// high-frequency activate/hibernate/rehydrate workloads.
    Pooling {
        /// Maximum concurrent component/core instances across the pool.
        max_concurrent_instances: u32,
        /// Total pooled linear memories.
        max_memories: u32,
        /// Total pooled tables.
        max_tables: u32,
    },
}

/// Resource limits enforced on every Wasmtime [`Store`] instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmResourceLimits {
    /// Maximum linear memory size per Store in bytes (default: 2 MiB).
    pub max_memory_bytes: usize,
    /// Maximum table elements per Store (default: 10,000).
    pub max_table_elements: u32,
    /// Maximum Wasm instances per Store (default: 16).
    pub max_instances: usize,
    /// Maximum Wasm tables per Store (default: 16).
    pub max_tables: usize,
    /// Maximum Wasm memories per Store (default: 4).
    pub max_memories: usize,
    /// Maximum host-side WASI/Cordis `ResourceTable` entries per Store (default: 1,024).
    pub max_resource_table_entries: usize,
    /// Optional per-Store fuel budget (default: `None`; epoch interruption active).
    pub fuel_budget: Option<u64>,
    /// Optional async cooperative yield interval in fuel units (default: `None`).
    pub fuel_async_yield_interval: Option<u64>,
    /// Optional epoch deadline in ticks (default: `Some(50)`).
    pub epoch_deadline_ticks: Option<u64>,
    /// Wasmtime instance allocation mode (default: [`WasmAllocationMode::OnDemand`]).
    pub allocation_mode: WasmAllocationMode,
}

impl Default for WasmResourceLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: 2 * 1024 * 1024,
            max_table_elements: 10_000,
            max_instances: 16,
            max_tables: 16,
            max_memories: 4,
            max_resource_table_entries: 1024,
            fuel_budget: None,
            fuel_async_yield_interval: None,
            epoch_deadline_ticks: Some(50),
            allocation_mode: WasmAllocationMode::OnDemand,
        }
    }
}

/// Configuration for a per-plugin execution [`CircuitBreaker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    /// Consecutive traps/panics/timeouts required to trip the breaker open.
    pub failure_threshold: u32,
    /// Cooldown duration before transitioning from `Open` to `HalfOpen`.
    pub cooldown: Duration,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown: Duration::from_secs(30),
        }
    }
}

/// Observable state of a [`CircuitBreaker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitBreakerState {
    /// Normal operation; calls are admitted.
    Closed,
    /// Tripped due to consecutive failures; calls are rejected until cooldown elapses.
    Open,
    /// Cooldown elapsed; one probe call is allowed to test recovery.
    HalfOpen,
}

/// Error returned when a plugin's circuit breaker is open.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("plugin circuit breaker is open ({consecutive_failures} consecutive failures)")]
pub struct CircuitBreakerOpen {
    /// Number of consecutive failures that tripped the breaker.
    pub consecutive_failures: u32,
    /// Remaining cooldown duration before half-open probing.
    pub retry_after: Duration,
}

#[derive(Debug)]
struct BreakerInner {
    consecutive_failures: u32,
    opened_at: Option<Instant>,
    half_open_probe_in_flight: bool,
    epoch: u64,
}

/// Thread-safe per-plugin circuit breaker isolating repeated traps, panics, or
/// fuel/epoch timeouts.
#[derive(Debug)]
pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    inner: Mutex<BreakerInner>,
}

/// RAII permit returned by [`CircuitBreaker::acquire_permit`].
/// If dropped without calling [`CircuitPermit::record_success`] or
/// [`CircuitPermit::record_failure`] (e.g. on async cancellation or panic),
/// any half-open probe slot is automatically released so the breaker never wedges.
#[derive(Debug)]
pub struct CircuitPermit<'a> {
    breaker: &'a CircuitBreaker,
    is_half_open_probe: bool,
    epoch: u64,
    settled: bool,
}

fn current_state_locked(inner: &BreakerInner, cooldown: Duration) -> CircuitBreakerState {
    match inner.opened_at {
        None => CircuitBreakerState::Closed,
        Some(opened) => {
            if opened.elapsed() >= cooldown {
                CircuitBreakerState::HalfOpen
            } else {
                CircuitBreakerState::Open
            }
        }
    }
}

impl CircuitPermit<'_> {
    /// Marks the guarded execution as succeeded and resets the breaker to `Closed`.
    ///
    /// Completions from stale non-probe permits (when the breaker has already opened
    /// or advanced epochs) or stale `HalfOpen` probes are ignored so they cannot
    /// clobber newer breaker state.
    pub fn record_success(mut self) {
        self.settled = true;
        let mut inner = self.breaker.inner.lock();
        if self.is_half_open_probe {
            if inner.epoch != self.epoch {
                return;
            }
            inner.consecutive_failures = 0;
            inner.opened_at = None;
            inner.half_open_probe_in_flight = false;
            inner.epoch = inner.epoch.wrapping_add(1);
        } else {
            if inner.opened_at.is_some() || inner.epoch != self.epoch {
                return;
            }
            inner.consecutive_failures = 0;
        }
    }

    /// Marks the guarded execution as failed and updates the breaker state.
    ///
    /// Completions from non-probe permits once `opened_at` is set or whose
    /// epoch no longer matches, or from `HalfOpen` probes whose epoch no
    /// longer matches, are ignored.
    pub fn record_failure(mut self) -> CircuitBreakerState {
        self.settled = true;
        let mut inner = self.breaker.inner.lock();
        if self.is_half_open_probe {
            if inner.epoch != self.epoch {
                return current_state_locked(&inner, self.breaker.config.cooldown);
            }
            inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
            inner.half_open_probe_in_flight = false;
            inner.opened_at = Some(Instant::now());
            inner.epoch = inner.epoch.wrapping_add(1);
            current_state_locked(&inner, self.breaker.config.cooldown)
        } else {
            if inner.opened_at.is_some() || inner.epoch != self.epoch {
                return current_state_locked(&inner, self.breaker.config.cooldown);
            }
            inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
            if inner.consecutive_failures >= self.breaker.config.failure_threshold.max(1) {
                inner.opened_at = Some(Instant::now());
                inner.half_open_probe_in_flight = false;
                inner.epoch = inner.epoch.wrapping_add(1);
                current_state_locked(&inner, self.breaker.config.cooldown)
            } else {
                CircuitBreakerState::Closed
            }
        }
    }
}

impl Drop for CircuitPermit<'_> {
    fn drop(&mut self) {
        if !self.settled && self.is_half_open_probe {
            let mut inner = self.breaker.inner.lock();
            if inner.epoch == self.epoch {
                inner.half_open_probe_in_flight = false;
            }
        }
    }
}

impl CircuitBreaker {
    /// Creates a new closed circuit breaker with `config`.
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(BreakerInner {
                consecutive_failures: 0,
                opened_at: None,
                half_open_probe_in_flight: false,
                epoch: 0,
            }),
        }
    }

    /// Returns the current circuit breaker state at `Instant::now()`.
    pub fn state(&self) -> CircuitBreakerState {
        let inner = self.inner.lock();
        current_state_locked(&inner, self.config.cooldown)
    }

    /// Returns the current consecutive failure count.
    pub fn consecutive_failures(&self) -> u32 {
        self.inner.lock().consecutive_failures
    }

    /// Acquires a cancellation-safe RAII [`CircuitPermit`] if execution is allowed.
    pub fn acquire_permit(&self) -> Result<CircuitPermit<'_>, CircuitBreakerOpen> {
        let mut inner = self.inner.lock();
        let mut is_half_open_probe = false;
        if let Some(opened) = inner.opened_at {
            let elapsed = opened.elapsed();
            if elapsed < self.config.cooldown {
                return Err(CircuitBreakerOpen {
                    consecutive_failures: inner.consecutive_failures,
                    retry_after: self.config.cooldown.saturating_sub(elapsed),
                });
            }
            if inner.half_open_probe_in_flight {
                return Err(CircuitBreakerOpen {
                    consecutive_failures: inner.consecutive_failures,
                    retry_after: Duration::from_millis(10),
                });
            }
            inner.half_open_probe_in_flight = true;
            inner.epoch = inner.epoch.wrapping_add(1);
            is_half_open_probe = true;
        }
        let epoch = inner.epoch;
        Ok(CircuitPermit {
            breaker: self,
            is_half_open_probe,
            epoch,
            settled: false,
        })
    }

    /// Checks whether a new execution is permitted right now and reserves the
    /// `HalfOpen` probe slot if the breaker is half-open. Callers must subsequently
    /// call [`CircuitBreaker::record_success`] or [`CircuitBreaker::record_failure`].
    /// Prefer [`CircuitBreaker::acquire_permit`] for async/cancellable calls so
    /// `HalfOpen` probe slots are released automatically on drop.
    pub fn allow_execution(&self) -> Result<(), CircuitBreakerOpen> {
        let mut inner = self.inner.lock();
        if let Some(opened) = inner.opened_at {
            let elapsed = opened.elapsed();
            if elapsed < self.config.cooldown {
                return Err(CircuitBreakerOpen {
                    consecutive_failures: inner.consecutive_failures,
                    retry_after: self.config.cooldown.saturating_sub(elapsed),
                });
            }
            if inner.half_open_probe_in_flight {
                return Err(CircuitBreakerOpen {
                    consecutive_failures: inner.consecutive_failures,
                    retry_after: Duration::from_millis(10),
                });
            }
            inner.half_open_probe_in_flight = true;
            inner.epoch = inner.epoch.wrapping_add(1);
        }
        Ok(())
    }

    /// Records a successful execution, resetting the breaker to `Closed`.
    pub fn record_success(&self) {
        let mut inner = self.inner.lock();
        inner.consecutive_failures = 0;
        inner.opened_at = None;
        inner.half_open_probe_in_flight = false;
        inner.epoch = inner.epoch.wrapping_add(1);
    }

    /// Records a trap/panic/timeout failure, tripping the breaker to `Open`
    /// once `failure_threshold` is reached (or immediately on a failed probe).
    pub fn record_failure(&self) -> CircuitBreakerState {
        let mut inner = self.inner.lock();
        inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
        inner.half_open_probe_in_flight = false;
        inner.epoch = inner.epoch.wrapping_add(1);
        if inner.consecutive_failures >= self.config.failure_threshold.max(1) {
            inner.opened_at = Some(Instant::now());
            current_state_locked(&inner, self.config.cooldown)
        } else {
            CircuitBreakerState::Closed
        }
    }
}

/// Point-in-time snapshot of the 6 core executor observability metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutorMetricsSnapshot {
    /// Total plugin invocations dispatched.
    pub calls_total: u64,
    /// Total structured plugin errors returned.
    pub errors_total: u64,
    /// Total Wasm traps, fuel exhaustions, or native FFI panics contained.
    pub traps_total: u64,
    /// Total permission or capability denials enforced.
    pub permission_denials_total: u64,
    /// Total hot-reload generation swaps completed.
    pub hot_reloads_total: u64,
    /// Total hot-reload drain timeouts requiring forced disposal.
    pub drain_timeouts_total: u64,
    /// Cumulative plugin call latency in microseconds.
    pub call_duration_us_total: u64,
}

/// Lock-free atomic counters for the 6 core Cordis plugin runtime metrics.
#[derive(Debug, Default)]
pub struct ExecutorMetrics {
    calls_total: AtomicU64,
    errors_total: AtomicU64,
    traps_total: AtomicU64,
    permission_denials_total: AtomicU64,
    hot_reloads_total: AtomicU64,
    drain_timeouts_total: AtomicU64,
    call_duration_us_total: AtomicU64,
}

impl ExecutorMetrics {
    /// Creates a zero-initialized metrics registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one dispatched plugin call and its duration.
    pub fn record_call(&self, duration: Duration) {
        self.calls_total.fetch_add(1, Ordering::Relaxed);
        let delta = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        let _ =
            cordis_core::__internal::fetch_saturating_add_u64(&self.call_duration_us_total, delta);
    }

    /// Records one structured plugin error.
    pub fn record_error(&self) {
        self.errors_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one Wasm trap, fuel exhaustion, epoch timeout, or FFI panic.
    pub fn record_trap(&self) {
        self.traps_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one denied permission or capability check.
    pub fn record_permission_denial(&self) {
        self.permission_denials_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one completed hot-reload generation swap.
    pub fn record_hot_reload(&self) {
        self.hot_reloads_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one hot-reload drain timeout.
    pub fn record_drain_timeout(&self) {
        self.drain_timeouts_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns a point-in-time snapshot of all counters.
    pub fn snapshot(&self) -> ExecutorMetricsSnapshot {
        ExecutorMetricsSnapshot {
            calls_total: self.calls_total.load(Ordering::Relaxed),
            errors_total: self.errors_total.load(Ordering::Relaxed),
            traps_total: self.traps_total.load(Ordering::Relaxed),
            permission_denials_total: self.permission_denials_total.load(Ordering::Relaxed),
            hot_reloads_total: self.hot_reloads_total.load(Ordering::Relaxed),
            drain_timeouts_total: self.drain_timeouts_total.load(Ordering::Relaxed),
            call_duration_us_total: self.call_duration_us_total.load(Ordering::Relaxed),
        }
    }
}

/// Unified RAII execution guard combining [`CircuitPermit`] and shared
/// [`ExecutorMetrics`] (`AP-37`).
///
/// Guarantees that every admitted plugin invocation records call count and
/// latency, updates the circuit breaker on success/error/trap, and cleanly
/// releases any half-open probe slot if dropped due to cancellation or panic.
#[derive(Debug)]
pub struct ExecutionGuard<'a> {
    permit: Option<CircuitPermit<'a>>,
    metrics: std::sync::Arc<ExecutorMetrics>,
    started_at: Instant,
    recorded: bool,
}

impl<'a> ExecutionGuard<'a> {
    /// Creates a metrics-only execution guard without an attached circuit breaker.
    pub fn metrics_only(metrics: std::sync::Arc<ExecutorMetrics>) -> ExecutionGuard<'static> {
        ExecutionGuard {
            permit: None,
            metrics,
            started_at: Instant::now(),
            recorded: false,
        }
    }

    /// Admits one plugin execution through `breaker` and binds it to `metrics`.
    pub fn acquire(
        breaker: &'a CircuitBreaker,
        metrics: std::sync::Arc<ExecutorMetrics>,
    ) -> Result<Self, CircuitBreakerOpen> {
        let permit = breaker.acquire_permit()?;
        Ok(Self {
            permit: Some(permit),
            metrics,
            started_at: Instant::now(),
            recorded: false,
        })
    }

    /// Completes the execution as a success, updating metrics and closing/resetting the breaker.
    pub fn finish_ok(mut self) {
        self.recorded = true;
        self.metrics.record_call(self.started_at.elapsed());
        if let Some(permit) = self.permit.take() {
            permit.record_success();
        }
    }

    /// Completes the execution as a structured plugin error (does not trip the trap breaker).
    pub fn finish_error(mut self) {
        self.recorded = true;
        self.metrics.record_call(self.started_at.elapsed());
        self.metrics.record_error();
        if let Some(permit) = self.permit.take() {
            permit.record_success();
        }
    }

    /// Completes the execution as a trap, timeout, or panic, tripping the breaker as configured.
    pub fn finish_trap(mut self) -> CircuitBreakerState {
        self.recorded = true;
        self.metrics.record_call(self.started_at.elapsed());
        self.metrics.record_trap();
        if let Some(permit) = self.permit.take() {
            permit.record_failure()
        } else {
            CircuitBreakerState::Closed
        }
    }
}

impl Drop for ExecutionGuard<'_> {
    fn drop(&mut self) {
        if !self.recorded {
            self.metrics.record_call(self.started_at.elapsed());
        }
        // `self.permit` drops automatically, releasing any half-open probe slot on cancel/panic.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_permit_cannot_trip_recovered_breaker() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 1,
            cooldown: Duration::from_millis(1),
        });

        // Acquire two permits in epoch 0 before any failure.
        let stale_permit = breaker.acquire_permit().expect("permit 1");
        let tripping_permit = breaker.acquire_permit().expect("permit 2");

        // Second permit fails and opens the breaker (advancing epoch).
        assert_eq!(tripping_permit.record_failure(), CircuitBreakerState::Open);
        assert_eq!(breaker.state(), CircuitBreakerState::Open);

        // Wait for cooldown and recover via a successful half-open probe.
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(breaker.state(), CircuitBreakerState::HalfOpen);
        let probe = breaker.acquire_permit().expect("half-open probe");
        probe.record_success();
        assert_eq!(breaker.state(), CircuitBreakerState::Closed);
        assert_eq!(breaker.consecutive_failures(), 0);

        // Stale epoch-0 permit now completes with failure: must be ignored.
        assert_eq!(stale_permit.record_failure(), CircuitBreakerState::Closed);
        assert_eq!(breaker.state(), CircuitBreakerState::Closed);
        assert_eq!(breaker.consecutive_failures(), 0);
    }

    #[test]
    fn executor_metrics_and_execution_guard_saturate_and_record_once() {
        let metrics = std::sync::Arc::new(ExecutorMetrics::new());
        assert_eq!(metrics.snapshot(), ExecutorMetricsSnapshot::default());

        metrics.record_call(Duration::from_micros(250));
        let snap1 = metrics.snapshot();
        assert_eq!(snap1.calls_total, 1);
        assert_eq!(snap1.call_duration_us_total, 250);

        // Saturating duration accumulation across u64::MAX microsecond boundary.
        metrics.record_call(Duration::MAX);
        let snap2 = metrics.snapshot();
        assert_eq!(snap2.calls_total, 2);
        assert_eq!(snap2.call_duration_us_total, u64::MAX);

        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown: Duration::from_secs(60),
        });

        ExecutionGuard::acquire(&breaker, std::sync::Arc::clone(&metrics))
            .expect("guard ok")
            .finish_ok();
        ExecutionGuard::acquire(&breaker, std::sync::Arc::clone(&metrics))
            .expect("guard error")
            .finish_error();
        assert_eq!(
            ExecutionGuard::acquire(&breaker, std::sync::Arc::clone(&metrics))
                .expect("guard trap")
                .finish_trap(),
            CircuitBreakerState::Closed
        );
        // Dropping an unfinalized guard must record the call exactly once.
        drop(ExecutionGuard::metrics_only(std::sync::Arc::clone(&metrics)));

        let final_snap = metrics.snapshot();
        assert_eq!(final_snap.calls_total, 6);
        assert_eq!(final_snap.errors_total, 1);
        assert_eq!(final_snap.traps_total, 1);
        assert_eq!(final_snap.call_duration_us_total, u64::MAX);
    }
}
