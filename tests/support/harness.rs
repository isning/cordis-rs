//! Zero-external-dependency shared test harness for `cordis-rs`.
//!
//! Mount in any integration test crate (or `#[cfg(test)]` module) via:
//! ```ignore
//! #[path = "../../../tests/support/harness.rs"]
//! mod harness;
//! ```
//!
//! Provides:
//! - `cordis_test!`: async integration test wrapper enforcing a 5s independent OS
//!   watchdog thread, dual execution on `worker_threads(1)` (starvation check) and
//!   multi-worker (`worker_threads(2)`) Tokio runtimes, and process-wide `FdLeakGuard`
//!   (`delta == 0`) postcondition verification.
//! - `CountingAlloc` + `AllocStats`: thread-local heap allocation probe backed by
//!   `std::alloc::System` with self-calibrating guard against vacuous unarmed runs.
//! - `SplitMix64`: deterministic zero-dep 64-bit PRNG for reference-model differential
//!   testing and malformed parser seed bit-flipping.
//! - `FdLeakGuard`: RAII / explicit open file-descriptor delta checker (`/proc/self/fd`
//!   on Linux, `/dev/fd` on macOS/BSD).
//! - `RaceBarrier` (`boundary`, `Boundary`, `Control`): pure-`std` `Future`-compatible
//!   deterministic concurrency rendezvous without `sleep`-based timing guesses.

// ADR 0010 justification: `harness.rs` is a zero-external-dependency test harness
// shared across pure-`std` workspace crates that do not depend on `parking_lot`,
// and requires `std::sync::Condvar::wait_timeout` for the OS deadlock watchdog.
#![allow(dead_code, unused_macros, unused_imports, clippy::disallowed_types)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

// ============================================================================
// 1. Thread-Local CountingAlloc (Zero-Jitter Heap Allocation Contract Probe)
// ============================================================================

/// Heap allocation counters captured for the calling thread during [`CountingAlloc::measure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AllocStats {
    /// Number of `alloc`, `alloc_zeroed`, and `realloc` operations on the measured thread.
    pub count: usize,
    /// Total requested bytes across `alloc`, `alloc_zeroed`, and `realloc`.
    pub bytes: usize,
    /// Number of `realloc` calls on the measured thread.
    pub reallocs: usize,
    /// Number of `dealloc` calls on the measured thread.
    pub deallocs: usize,
}

#[derive(Clone, Copy, Default)]
struct TlsAllocState {
    armed: bool,
    stats: AllocStats,
}

static ARMED_THREADS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_INSTALLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TLS_ALLOC: Cell<TlsAllocState> = const { Cell::new(TlsAllocState {
        armed: false,
        stats: AllocStats {
            count: 0,
            bytes: 0,
            reallocs: 0,
            deallocs: 0,
        },
    }) };
    static SERIAL_LOCK_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Thread-local counting global allocator delegating to [`std::alloc::System`].
pub struct CountingAlloc;

#[global_allocator]
static CORDIS_HARNESS_GLOBAL_ALLOC: CountingAlloc = CountingAlloc::new();

struct MeasureArmGuard;

impl Drop for MeasureArmGuard {
    fn drop(&mut self) {
        let _ = TLS_ALLOC.try_with(|cell| {
            let mut state = cell.get();
            state.armed = false;
            cell.set(state);
        });
        ARMED_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl CountingAlloc {
    /// Creates a `CountingAlloc` instance suitable for `#[global_allocator]`.
    pub const fn new() -> Self {
        Self
    }

    /// Measures heap allocations performed on the current thread while executing `f`.
    ///
    /// Panics if [`CountingAlloc`] is not active as the binary's `#[global_allocator]`,
    /// preventing silent vacuous zero-allocation passes.
    pub fn measure<F, R>(f: F) -> AllocStats
    where
        F: FnOnce() -> R,
    {
        Self::measure_with_output(f).1
    }

    /// Executes `f`, returning both its output and the current thread's [`AllocStats`].
    pub fn measure_with_output<F, R>(f: F) -> (R, AllocStats)
    where
        F: FnOnce() -> R,
    {
        // Warm TLS slot before arming so lazy TLS initialization never pollutes stats.
        TLS_ALLOC.with(|cell| {
            let mut state = cell.get();
            state.armed = false;
            state.stats = AllocStats::default();
            cell.set(state);
        });

        // Self-calibrate once to guarantee CountingAlloc is wired as #[global_allocator].
        if !ALLOC_INSTALLED.load(Ordering::Acquire) {
            let probe = std::hint::black_box(Box::new(0xC0DE_1550_u64));
            drop(std::hint::black_box(probe));
            assert!(
                ALLOC_INSTALLED.load(Ordering::Acquire),
                "CountingAlloc::measure invoked without CountingAlloc installed as #[global_allocator]"
            );
        }

        ARMED_THREADS.fetch_add(1, Ordering::AcqRel);
        let guard = MeasureArmGuard;
        TLS_ALLOC.with(|cell| {
            cell.set(TlsAllocState {
                armed: true,
                stats: AllocStats::default(),
            });
        });

        let out = f();

        let stats = TLS_ALLOC.with(|cell| {
            let mut state = cell.get();
            state.armed = false;
            let captured = state.stats;
            cell.set(state);
            captured
        });
        drop(guard);
        (out, stats)
    }

    /// Asserts that `f` performs zero heap allocations on the current thread.
    pub fn assert_zero_allocs<F, R>(label: &str, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let (out, stats) = Self::measure_with_output(f);
        assert_eq!(
            stats.count, 0,
            "expected 0 heap allocations in `{label}`, observed {} allocs ({} bytes)",
            stats.count, stats.bytes
        );
        out
    }
}

// SAFETY: Directly delegates every allocation primitive to `std::alloc::System`
// with identical `Layout` and pointer invariants, recording thread-local counters
// only when `ARMED_THREADS > 0`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_INSTALLED.store(true, Ordering::Release);
        if ARMED_THREADS.load(Ordering::Acquire) > 0 {
            let _ = TLS_ALLOC.try_with(|cell| {
                let mut state = cell.get();
                if state.armed {
                    state.stats.count = state.stats.count.saturating_add(1);
                    state.stats.bytes = state.stats.bytes.saturating_add(layout.size());
                    cell.set(state);
                }
            });
        }
        // SAFETY: Forwarded verbatim to System allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_INSTALLED.store(true, Ordering::Release);
        if ARMED_THREADS.load(Ordering::Acquire) > 0 {
            let _ = TLS_ALLOC.try_with(|cell| {
                let mut state = cell.get();
                if state.armed {
                    state.stats.count = state.stats.count.saturating_add(1);
                    state.stats.bytes = state.stats.bytes.saturating_add(layout.size());
                    cell.set(state);
                }
            });
        }
        // SAFETY: Forwarded verbatim to System allocator.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_INSTALLED.store(true, Ordering::Release);
        if ARMED_THREADS.load(Ordering::Acquire) > 0 {
            let _ = TLS_ALLOC.try_with(|cell| {
                let mut state = cell.get();
                if state.armed {
                    state.stats.count = state.stats.count.saturating_add(1);
                    state.stats.reallocs = state.stats.reallocs.saturating_add(1);
                    state.stats.bytes = state.stats.bytes.saturating_add(new_size);
                    cell.set(state);
                }
            });
        }
        // SAFETY: Forwarded verbatim to System allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ARMED_THREADS.load(Ordering::Acquire) > 0 {
            let _ = TLS_ALLOC.try_with(|cell| {
                let mut state = cell.get();
                if state.armed {
                    state.stats.deallocs = state.stats.deallocs.saturating_add(1);
                    cell.set(state);
                }
            });
        }
        // SAFETY: Forwarded verbatim to System allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

// ============================================================================
// 2. Deterministic SplitMix64 PRNG (Reference-Model & Corpus Driver)
// ============================================================================

/// Zero-dependency deterministic `SplitMix64` pseudo-random generator for
/// reference-model sequence checks and malformed seed bit-flipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Initializes `SplitMix64` from an explicit 64-bit seed.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Advances state and returns the next 64-bit pseudo-random integer.
    pub const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Returns the next 32-bit pseudo-random integer.
    pub const fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// Returns a pseudo-random boolean.
    pub const fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    /// Returns a uniformly distributed index in `0..upper` (panics if `upper == 0`).
    pub fn next_range(&mut self, upper: usize) -> usize {
        assert!(upper > 0, "SplitMix64::next_range requires upper > 0");
        let bound = upper as u64;
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let candidate = self.next_u64();
            if candidate >= threshold {
                return (candidate % bound) as usize;
            }
        }
    }

    /// Picks a deterministic element from a non-empty slice.
    pub fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        assert!(
            !items.is_empty(),
            "SplitMix64::choose requires non-empty slice"
        );
        let idx = self.next_range(items.len());
        &items[idx]
    }

    /// Shuffles `items` in-place via Fisher-Yates.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.next_range(i + 1);
            items.swap(i, j);
        }
    }

    /// Fills `buf` with deterministic pseudo-random bytes.
    pub fn fill_bytes(&mut self, buf: &mut [u8]) {
        let (chunks, rem) = buf.as_chunks_mut::<8>();
        for chunk in chunks {
            *chunk = self.next_u64().to_le_bytes();
        }
        if !rem.is_empty() {
            let tail = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
    }
}

// ============================================================================
// 3. FdLeakGuard (Process Open File-Descriptor Delta == 0 Postcondition)
// ============================================================================

fn harness_serial_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct ReentrantSerialGuard {
    guard: Option<MutexGuard<'static, ()>>,
}

impl ReentrantSerialGuard {
    fn acquire() -> Self {
        let already_held = SERIAL_LOCK_HELD.with(Cell::get);
        if already_held {
            Self { guard: None }
        } else {
            let g = harness_serial_lock()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            SERIAL_LOCK_HELD.with(|c| c.set(true));
            Self { guard: Some(g) }
        }
    }
}

impl Drop for ReentrantSerialGuard {
    fn drop(&mut self) {
        if self.guard.take().is_some() {
            let _ = SERIAL_LOCK_HELD.try_with(|c| c.set(false));
        }
    }
}

/// Snapshots open file descriptors and their symlink targets for the current process
/// on Linux (`/proc/self/fd`) and macOS/BSD (`/dev/fd`), excluding the transient
/// directory-enumeration descriptor itself.
fn snapshot_open_fds() -> Option<std::collections::BTreeMap<u32, String>> {
    #[cfg(target_os = "linux")]
    const FD_DIR: Option<&str> = Some("/proc/self/fd");
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    const FD_DIR: Option<&str> = Some("/dev/fd");
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    const FD_DIR: Option<&str> = None;

    let dir = FD_DIR?;
    let entries = std::fs::read_dir(dir).ok()?;
    let mut map = std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(fd_num) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        // Exclude the transient read_dir descriptor itself: on Linux read_link on the
        // read_dir FD resolves to `/proc/<pid>/fd` or fails with ENOENT once closed;
        // skipping any entry whose read_link fails after read_dir or points to FD_DIR
        // keeps the snapshot deterministic.
        let target = match std::fs::read_link(entry.path()) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(_) => String::from("<unlinked-or-dirfd>"),
        };
        if target == dir || target.ends_with("/fd") {
            continue;
        }
        map.insert(fd_num, target);
    }
    Some(map)
}

/// Counts open file descriptors for the current process on Linux (`/proc/self/fd`)
/// and macOS/BSD (`/dev/fd`), excluding the transient directory stream FD itself.
pub fn count_open_fds() -> Option<usize> {
    snapshot_open_fds().map(|m| m.len())
}

/// Captures the open file-descriptor table on entry (under the reentrant process
/// serialization lock) and verifies no new descriptors remain leaked on completion.
pub struct FdLeakGuard {
    _serial: ReentrantSerialGuard,
    label: String,
    baseline: Option<std::collections::BTreeMap<u32, String>>,
    checked: bool,
}

impl FdLeakGuard {
    /// Snapshots the current process open-FD table under `label`.
    pub fn capture(label: impl Into<String>) -> Self {
        let serial = ReentrantSerialGuard::acquire();
        Self {
            _serial: serial,
            label: label.into(),
            baseline: snapshot_open_fds(),
            checked: false,
        }
    }

    /// Explicitly verifies that no newly opened FDs remain leaked.
    pub fn verify_zero_delta(mut self) {
        self.checked = true;
        self.assert_clean();
    }

    fn leaked_descriptors(
        before: &std::collections::BTreeMap<u32, String>,
        after: &std::collections::BTreeMap<u32, String>,
    ) -> Vec<(u32, String)> {
        let mut leaked = Vec::new();
        for (fd, target) in after {
            if target == "<unlinked-or-dirfd>" {
                continue;
            }
            // Ignore LLVM coverage runtime `.profraw` descriptors lazily opened by `-C instrument-coverage`.
            if target.ends_with(".profraw") {
                continue;
            }
            match before.get(fd) {
                None => leaked.push((*fd, target.clone())),
                Some(prev_target)
                    if prev_target != target && prev_target != "<unlinked-or-dirfd>" =>
                {
                    leaked.push((*fd, format!("{target} (reused fd; was {prev_target})")));
                }
                Some(_) => {}
            }
        }
        leaked
    }

    fn assert_clean(&self) {
        let Some(ref before) = self.baseline else {
            return;
        };
        let mut leaked = Vec::new();
        for _ in 0..50 {
            let Some(after) = snapshot_open_fds() else {
                return;
            };
            leaked = Self::leaked_descriptors(before, &after);
            if leaked.is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!(
            "FdLeakGuard detected {} leaked file descriptor(s) in `{}`: {:?}",
            leaked.len(),
            self.label,
            leaked
        );
    }
}

impl Drop for FdLeakGuard {
    fn drop(&mut self) {
        if !self.checked && !std::thread::panicking() {
            self.assert_clean();
        }
    }
}

// ============================================================================
// 4. Pure-std RaceBarrier (Boundary / Control + Reusable Clonable Handle)
// ============================================================================

struct BarrierInner {
    stage: &'static str,
    state: Mutex<BarrierState>,
    cv: Condvar,
}

struct BarrierState {
    arrived: bool,
    released: bool,
    worker_dropped: bool,
    controller_dropped: bool,
    arrival_waker: Option<Waker>,
    release_waker: Option<Waker>,
}

/// Worker-side single-use synchronization boundary paired with [`Control`].
pub struct Boundary {
    inner: Arc<BarrierInner>,
    armed: bool,
}

/// Controller-side single-use synchronization handle paired with [`Boundary`].
pub struct Control {
    inner: Arc<BarrierInner>,
    released: bool,
}

/// Creates a single-use `(Boundary, Control)` rendezvous pair for `stage`.
pub fn boundary(stage: &'static str) -> (Boundary, Control) {
    let inner = Arc::new(BarrierInner {
        stage,
        state: Mutex::new(BarrierState {
            arrived: false,
            released: false,
            worker_dropped: false,
            controller_dropped: false,
            arrival_waker: None,
            release_waker: None,
        }),
        cv: Condvar::new(),
    });
    (
        Boundary {
            inner: Arc::clone(&inner),
            armed: true,
        },
        Control {
            inner,
            released: false,
        },
    )
}

impl Boundary {
    /// Signals arrival at the boundary and suspends asynchronously until [`Control::release`].
    pub async fn stop(mut self) {
        self.armed = false;
        {
            let mut st = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.arrived = true;
            if let Some(w) = st.arrival_waker.take() {
                w.wake();
            }
            self.inner.cv.notify_all();
        }
        let inner = &self.inner;
        poll_fn(|cx| {
            let mut st = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if st.released {
                Poll::Ready(())
            } else if st.controller_dropped {
                panic!(
                    "RaceBarrier boundary `{}`: controller dropped before release",
                    inner.stage
                );
            } else {
                st.release_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    /// Signals arrival at the boundary and blocks the current OS thread until [`Control::release`].
    pub fn stop_blocking(mut self) {
        self.armed = false;
        let mut st = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.arrived = true;
        if let Some(w) = st.arrival_waker.take() {
            w.wake();
        }
        self.inner.cv.notify_all();
        while !st.released {
            assert!(
                !st.controller_dropped,
                "RaceBarrier boundary `{}`: controller dropped before release",
                self.inner.stage
            );
            st = self
                .inner
                .cv
                .wait(st)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl Drop for Boundary {
    fn drop(&mut self) {
        if self.armed {
            let mut st = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.worker_dropped = true;
            if let Some(w) = st.arrival_waker.take() {
                w.wake();
            }
            self.inner.cv.notify_all();
        }
    }
}

impl Control {
    /// Suspends until the paired [`Boundary`] reaches `stop` / `stop_blocking`.
    pub async fn entered(&mut self) {
        let inner = &self.inner;
        poll_fn(|cx| {
            let mut st = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if st.arrived {
                Poll::Ready(())
            } else if st.worker_dropped {
                panic!(
                    "RaceBarrier boundary `{}` abandoned before arrival",
                    inner.stage
                );
            } else {
                st.arrival_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    /// Alias for [`Control::entered`] matching `RaceBarrier::wait_arrived`.
    pub async fn wait_arrived(&mut self) {
        self.entered().await;
    }

    /// Releases the paused worker waiting at [`Boundary::stop`].
    pub fn release(mut self) {
        self.released = true;
        let mut st = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.released = true;
        if let Some(w) = st.release_waker.take() {
            w.wake();
        }
        self.inner.cv.notify_all();
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        if !self.released {
            let mut st = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.controller_dropped = true;
            if let Some(w) = st.release_waker.take() {
                w.wake();
            }
            self.inner.cv.notify_all();
        }
    }
}

/// Clonable two-sided concurrency barrier handle supporting both `async` and
/// blocking rendezvous without `tokio` compile-time coupling.
#[derive(Clone)]
pub struct RaceBarrier {
    inner: Arc<BarrierInner>,
}

impl RaceBarrier {
    /// Creates a new named [`RaceBarrier`].
    pub fn new(stage: &'static str) -> Self {
        let (b, c) = boundary(stage);
        let inner = Arc::clone(&b.inner);
        std::mem::forget(b);
        std::mem::forget(c);
        Self { inner }
    }

    /// Marks arrival and suspends until [`RaceBarrier::release`] is called.
    pub async fn arrive_and_wait(&self) {
        {
            let mut st = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.arrived = true;
            if let Some(w) = st.arrival_waker.take() {
                w.wake();
            }
            self.inner.cv.notify_all();
        }
        let inner = &self.inner;
        poll_fn(|cx| {
            let mut st = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if st.released {
                Poll::Ready(())
            } else {
                st.release_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    /// Marks arrival and blocks the calling OS thread until [`RaceBarrier::release`].
    pub fn arrive_and_wait_blocking(&self) {
        let mut st = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.arrived = true;
        if let Some(w) = st.arrival_waker.take() {
            w.wake();
        }
        self.inner.cv.notify_all();
        while !st.released {
            st = self
                .inner
                .cv
                .wait(st)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Waits asynchronously until a worker arrives at [`RaceBarrier::arrive_and_wait`].
    pub async fn wait_arrived(&self) {
        let inner = &self.inner;
        poll_fn(|cx| {
            let mut st = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if st.arrived {
                Poll::Ready(())
            } else {
                st.arrival_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    /// Releases any worker waiting on this barrier.
    pub fn release(&self) {
        let mut st = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.released = true;
        if let Some(w) = st.release_waker.take() {
            w.wake();
        }
        self.inner.cv.notify_all();
    }
}

// ============================================================================
// 5. Watchdog & Serialization Engine Backing `cordis_test!`
// ============================================================================

/// Default per-pass watchdog deadline (5,000 ms) enforced by `cordis_test!`.
pub const DEFAULT_WATCHDOG_TIMEOUT_MS: u64 = 5_000;

/// Resolves the active watchdog budget, honoring `CORDIS_TEST_TIMEOUT_MS` when set.
pub fn resolve_watchdog_timeout(default_ms: u64) -> Duration {
    let ms = std::env::var("CORDIS_TEST_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_ms);
    Duration::from_millis(ms)
}

/// Runs a single execution pass inside a dedicated OS runner thread supervised by an
/// independent `Condvar` watchdog timeout, propagating panics verbatim and failing
/// immediately if a synchronous lock deadlock or single-worker starvation wedges the pass.
pub fn run_watched_pass<F>(
    test_name: &'static str,
    mode_label: &'static str,
    timeout: Duration,
    pass: F,
) where
    F: FnOnce() + Send + 'static,
{
    type OutcomeSlot = Mutex<Option<std::thread::Result<()>>>;
    let pair: Arc<(OutcomeSlot, Condvar)> = Arc::new((Mutex::new(None), Condvar::new()));
    let worker_pair = Arc::clone(&pair);

    let thread_name = format!("cordis-test-{test_name}-{mode_label}");
    let handle = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(pass));
            let (lock, cv) = &*worker_pair;
            let mut slot = lock.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some(outcome);
            cv.notify_all();
        })
        .expect("spawn cordis_test! runner thread");

    let (lock, cv) = &*pair;
    let deadline = Instant::now() + timeout;
    let mut slot = lock.lock().unwrap_or_else(|p| p.into_inner());
    while slot.is_none() {
        let now = Instant::now();
        if now >= deadline {
            panic!(
                "cordis_test! 5s watchdog fired after {}ms in `{test_name}` [{mode_label}]: synchronous deadlock or single-worker starvation detected",
                timeout.as_millis()
            );
        }
        let remaining = deadline.saturating_duration_since(now);
        let (next_slot, _) = cv
            .wait_timeout(slot, remaining)
            .unwrap_or_else(|p| p.into_inner());
        slot = next_slot;
    }

    let outcome = slot.take().expect("completed pass outcome");
    drop(slot);
    let _ = handle.join();
    if let Err(payload) = outcome {
        resume_unwind(payload);
    }
}

/// Acquires the per-process serialization lock so [`FdLeakGuard`] snapshots are never
/// polluted by concurrent tests opening/closing descriptors in the same test binary.
pub fn with_serialized_fd_guard<F>(test_name: &'static str, warmup: impl FnOnce(), run: F)
where
    F: FnOnce(),
{
    static WARMED: OnceLock<()> = OnceLock::new();
    let _serial = ReentrantSerialGuard::acquire();
    WARMED.get_or_init(warmup);
    let fd_guard = FdLeakGuard::capture(test_name);
    run();
    fd_guard.verify_zero_delta();
}

/// Declares one or more async integration tests that automatically:
/// 1. Execute twice — first on a `worker_threads(1)` Tokio multi-thread runtime
///    (catching hidden blocking starvation) and then on a `worker_threads(2)` runtime;
/// 2. Supervise each pass with an independent 5-second OS watchdog thread
///    (catching `parking_lot`/`std` mutex deadlocks and reentrancy hangs even when
///    Tokio's `time` driver is absent);
/// 3. Verify `FdLeakGuard` open file-descriptor delta `== 0` after runtime teardown.
///
/// ```ignore
/// cordis_test! {
///     async fn drain_completes_under_single_and_multi_worker() {
///         // async test body
///     }
/// }
/// ```
macro_rules! cordis_test {
    (
        paused:
        $(
            $(#[$meta:meta])*
            $vis:vis async fn $name:ident() $body:block
        )+
    ) => {
        $(
            $(#[$meta])*
            #[test]
            $vis fn $name() {
                let timeout = harness::resolve_watchdog_timeout(
                    harness::DEFAULT_WATCHDOG_TIMEOUT_MS,
                );
                harness::with_serialized_fd_guard(
                    stringify!($name),
                    || {
                        let rt = ::tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .start_paused(true)
                            .build()
                            .expect("build cordis_test! paused warmup runtime");
                        rt.block_on(async {});
                        drop(rt);
                    },
                    || {
                        harness::run_watched_pass(
                            stringify!($name),
                            "current_thread(start_paused)",
                            timeout,
                            move || {
                                let rt = ::tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .start_paused(true)
                                    .build()
                                    .expect("build cordis_test! paused tokio runtime");
                                rt.block_on(async move $body);
                                drop(rt);
                            },
                        );
                    },
                );
            }
        )+
    };
    (
        $(
            $(#[$meta:meta])*
            $vis:vis async fn $name:ident() $body:block
        )+
    ) => {
        $(
            $(#[$meta])*
            #[test]
            $vis fn $name() {
                let timeout = harness::resolve_watchdog_timeout(
                    harness::DEFAULT_WATCHDOG_TIMEOUT_MS,
                );
                harness::with_serialized_fd_guard(
                    stringify!($name),
                    || {
                        let rt = ::tokio::runtime::Builder::new_multi_thread()
                            .worker_threads(1)
                            .enable_all()
                            .build()
                            .expect("build cordis_test! warmup runtime");
                        rt.block_on(async {});
                        drop(rt);
                    },
                    || {
                        for &(workers, label) in &[
                            (1usize, "worker_threads(1)"),
                            (2usize, "worker_threads(2)"),
                        ] {
                            harness::run_watched_pass(
                                stringify!($name),
                                label,
                                timeout,
                                move || {
                                    let rt = ::tokio::runtime::Builder::new_multi_thread()
                                        .worker_threads(workers)
                                        .enable_all()
                                        .build()
                                        .expect("build cordis_test! tokio runtime");
                                    rt.block_on(async move $body);
                                    drop(rt);
                                },
                            );
                        }
                    },
                );
            }
        )+
    };
    (
        timeout_ms = $timeout_ms:expr,
        $(#[$meta:meta])*
        $vis:vis async fn $name:ident() $body:block
    ) => {
        $(#[$meta])*
        #[test]
        $vis fn $name() {
            let timeout = harness::resolve_watchdog_timeout($timeout_ms);
            harness::with_serialized_fd_guard(
                stringify!($name),
                || {
                    let rt = ::tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()
                        .expect("build cordis_test! warmup runtime");
                    rt.block_on(async {});
                    drop(rt);
                },
                || {
                    for &(workers, label) in &[
                        (1usize, "worker_threads(1)"),
                        (2usize, "worker_threads(2)"),
                    ] {
                        harness::run_watched_pass(
                            stringify!($name),
                            label,
                            timeout,
                            move || {
                                let rt = ::tokio::runtime::Builder::new_multi_thread()
                                    .worker_threads(workers)
                                    .enable_all()
                                    .build()
                                    .expect("build cordis_test! tokio runtime");
                                rt.block_on(async move $body);
                                drop(rt);
                            },
                        );
                    }
                },
            );
        }
    };
}

pub(crate) use cordis_test;

/// Builds an auxiliary multi-thread Tokio runtime for cross-runtime origin/observer
/// shutdown survival tests without adding a hard `tokio` dependency to pure-`std` crates.
macro_rules! aux_multi_thread_runtime {
    ($workers:expr) => {
        ::tokio::runtime::Builder::new_multi_thread()
            .worker_threads($workers)
            .enable_all()
            .build()
            .expect("build auxiliary multi-thread tokio runtime")
    };
}
pub(crate) use aux_multi_thread_runtime;

/// Builds an auxiliary current-thread Tokio runtime for cross-runtime observer tests
/// without adding a hard `tokio` dependency to pure-`std` crates.
macro_rules! aux_current_thread_runtime {
    () => {
        ::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build auxiliary current-thread tokio runtime")
    };
}
pub(crate) use aux_current_thread_runtime;
