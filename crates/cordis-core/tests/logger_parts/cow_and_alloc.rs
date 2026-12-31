//! Four-section contract suite for COW `Arc<[ExporterOccurrence]>` fan-out,
//! exporter `default_level` / per-channel `min_level` perturbation, self-removing
//! panicking-`Drop` exporter isolation, and `CountingAlloc` zero-allocation
//! empty-exporter hot path.

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_core::logger::{BufferExporter, Exporter, ExporterRegistration, LogRecord};
use cordis_core::{Context, Level, Plugin, PreparedPlugin};
use harness::{CountingAlloc, cordis_test};
use parking_lot::Mutex;
use tokio::sync::Notify;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct CountingSink(Arc<AtomicUsize>);

impl Exporter for CountingSink {
    fn export(&self, _: &LogRecord) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct ConfigurableSink {
    default_min: Level,
    override_rule: Option<(&'static str, Option<Level>)>,
    records: Mutex<Vec<LogRecord>>,
}

impl Exporter for ConfigurableSink {
    fn export(&self, record: &LogRecord) {
        self.records.lock().push(record.clone());
    }

    fn default_level(&self) -> Level {
        self.default_min
    }

    fn min_level(&self, channel: &str) -> Option<Level> {
        self.override_rule.and_then(|(target_ch, maybe_lvl)| {
            (channel == target_ch).then_some(maybe_lvl).flatten()
        })
    }
}

struct ChannelFilterCase {
    name: &'static str,
    default_min: Level,
    override_channel: Option<(&'static str, Option<Level>)>,
    emit_channel: &'static str,
    emit_level: Level,
    expect_delivered: bool,
    expected_hyphenated_channel: &'static str,
}

fn run_channel_filter_table(cases: &[ChannelFilterCase]) {
    let mut failures = Vec::new();

    for case in cases {
        let ctx = Context::new();
        let sink = Arc::new(ConfigurableSink {
            default_min: case.default_min,
            override_rule: case.override_channel,
            records: Mutex::new(Vec::new()),
        });
        let _reg = ctx.add_exporter(sink.clone()).unwrap();

        // Notice `Logger::with_name` preserves explicit custom channel names verbatim,
        // while spawned Fiber default logger names hyphenate the Fiber name!
        let logger = ctx.logger().with_name(case.emit_channel);
        match case.emit_level {
            Level::Debug => logger.debug("probe-msg"),
            Level::Info => logger.info("probe-msg"),
            Level::Warn => logger.warn("probe-msg"),
            Level::Error => logger.error("probe-msg"),
        }

        let records = sink.records.lock().clone();
        let delivered = !records.is_empty();
        if delivered != case.expect_delivered {
            failures.push(format!(
                "[{}] expected delivered={}, got {}",
                case.name, case.expect_delivered, delivered
            ));
            continue;
        }
        if let Some(rec) = records.first() {
            if rec.channel() != case.expected_hyphenated_channel {
                failures.push(format!(
                    "[{}] expected channel {:?}, got {:?}",
                    case.name,
                    case.expected_hyphenated_channel,
                    rec.channel()
                ));
            }
            if rec.timestamp().is_none() {
                failures.push(format!(
                    "[{}] native host LogRecord::timestamp() must return Some(SystemTime)",
                    case.name
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "ChannelFilterCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

const CHANNEL_FILTER_CASES: &[ChannelFilterCase] = &[
    ChannelFilterCase {
        name: "default_info_blocks_debug_without_channel_override",
        default_min: Level::Info,
        override_channel: None,
        emit_channel: "http-adapter",
        emit_level: Level::Debug,
        expect_delivered: false,
        expected_hyphenated_channel: "http-adapter",
    },
    ChannelFilterCase {
        name: "default_info_admits_info_record",
        default_min: Level::Info,
        override_channel: None,
        emit_channel: "http-adapter",
        emit_level: Level::Info,
        expect_delivered: true,
        expected_hyphenated_channel: "http-adapter",
    },
    ChannelFilterCase {
        name: "channel_debug_override_admits_debug_below_default_warn",
        default_min: Level::Warn,
        override_channel: Some(("http-server-v2", Some(Level::Debug))),
        emit_channel: "http-server-v2",
        emit_level: Level::Debug,
        expect_delivered: true,
        expected_hyphenated_channel: "http-server-v2",
    },
    ChannelFilterCase {
        name: "channel_error_override_blocks_warn_above_default_debug",
        default_min: Level::Debug,
        override_channel: Some(("xml-parser", Some(Level::Error))),
        emit_channel: "xml-parser",
        emit_level: Level::Warn,
        expect_delivered: false,
        expected_hyphenated_channel: "xml-parser",
    },
    ChannelFilterCase {
        name: "none_channel_override_falls_back_to_default_threshold",
        default_min: Level::Info,
        override_channel: Some(("auth-guard", None)),
        emit_channel: "auth-guard",
        emit_level: Level::Info,
        expect_delivered: true,
        expected_hyphenated_channel: "auth-guard",
    },
];

#[test]
fn logger_channel_level_perturbation_table() {
    run_channel_filter_table(CHANNEL_FILTER_CASES);
}

// ============================================================================
// 3. Boundary & Fail-Closed Table (Self-Removing Panicking-Drop Exporter)
// ============================================================================

struct SelfRemovingDropBombExporter {
    reg_slot: Mutex<Option<ExporterRegistration>>,
    arm_drop_panic: AtomicBool,
    export_hits: Arc<AtomicUsize>,
    drop_panicked: Arc<AtomicBool>,
}

impl Exporter for SelfRemovingDropBombExporter {
    fn export(&self, _: &LogRecord) {
        self.export_hits.fetch_add(1, Ordering::SeqCst);
        if let Some(reg) = self.reg_slot.lock().take() {
            assert!(reg.remove());
            self.arm_drop_panic.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for SelfRemovingDropBombExporter {
    fn drop(&mut self) {
        if self.arm_drop_panic.swap(false, Ordering::SeqCst) {
            self.drop_panicked.store(true, Ordering::SeqCst);
            panic!("self-removed exporter final Arc dropped at end of log fan-out");
        }
    }
}

#[test]
fn multiple_self_removing_exporters_with_panicking_drops_are_isolated_per_entry() {
    let ctx = Context::new();

    let hits_a = Arc::new(AtomicUsize::new(0));
    let panicked_a = Arc::new(AtomicBool::new(false));
    let bomb_a = Arc::new(SelfRemovingDropBombExporter {
        reg_slot: Mutex::new(None),
        arm_drop_panic: AtomicBool::new(false),
        export_hits: Arc::clone(&hits_a),
        drop_panicked: Arc::clone(&panicked_a),
    });
    let weak_a = Arc::downgrade(&bomb_a);
    let reg_a = ctx.add_exporter(bomb_a.clone()).unwrap();
    *bomb_a.reg_slot.lock() = Some(reg_a);
    drop(bomb_a);

    let hits_b = Arc::new(AtomicUsize::new(0));
    let panicked_b = Arc::new(AtomicBool::new(false));
    let bomb_b = Arc::new(SelfRemovingDropBombExporter {
        reg_slot: Mutex::new(None),
        arm_drop_panic: AtomicBool::new(false),
        export_hits: Arc::clone(&hits_b),
        drop_panicked: Arc::clone(&panicked_b),
    });
    let weak_b = Arc::downgrade(&bomb_b);
    let reg_b = ctx.add_exporter(bomb_b.clone()).unwrap();
    *bomb_b.reg_slot.lock() = Some(reg_b);
    drop(bomb_b);

    assert_eq!(weak_a.strong_count(), 1);
    assert_eq!(weak_b.strong_count(), 1);

    let sibling_buf = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
    let _sibling_reg = ctx.add_exporter(sibling_buf.clone()).unwrap();

    // Both `bomb_a` and `bomb_b` self-remove inside `export()` and both panic inside
    // `Drop` when the snapshot releases; per-entry containment prevents double-panic abort!
    ctx.logger().info("trigger-self-remove");

    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);
    assert!(panicked_a.load(Ordering::SeqCst));
    assert!(panicked_b.load(Ordering::SeqCst));
    assert_eq!(weak_a.strong_count(), 0);
    assert_eq!(weak_b.strong_count(), 0);

    let records = sibling_buf.snapshot();
    assert_eq!(
        records.len(),
        1,
        "contained exporter-drop panic reports via stderr without reentering LoggerService::log"
    );
    assert_eq!(records[0].text(), "trigger-self-remove");

    ctx.logger().info("post-bomb-survivor");
    assert!(
        sibling_buf
            .snapshot()
            .iter()
            .any(|r| r.text() == "post-bomb-survivor")
    );
}

// ============================================================================
// 4. CountingAlloc Zero-Alloc Hot Path & `cordis_test!` COW Drain Race Probes
// ============================================================================

#[test]
fn empty_exporter_fast_path_performs_zero_heap_allocations() {
    let ctx = Context::new();
    let root_logger = ctx.logger();
    let child_logger = root_logger.with_name("hot-path");

    // Warm once before arming `CountingAlloc`.
    child_logger.info("warmup");

    CountingAlloc::assert_zero_allocs("empty-exporter static str log", || {
        root_logger.debug("zero-alloc-debug");
        child_logger.info("zero-alloc-info");
        child_logger.warn("zero-alloc-warn");
        child_logger.error("zero-alloc-error");
    });

    let sink = Arc::new(CountingSink(Arc::new(AtomicUsize::new(0))));
    let reg = ctx.add_exporter(sink).unwrap();
    assert!(reg.remove());

    CountingAlloc::assert_zero_allocs("post-remove empty COW slice log", || {
        child_logger.info("still-zero-alloc-after-exporter-removal");
    });
}

cordis_test! {
    async fn manual_remove_during_fiber_drain_silences_immediately_under_cow_fan_out() {
        struct DrainRacePlugin {
            counter: Arc<AtomicUsize>,
            registration: Arc<Mutex<Option<ExporterRegistration>>>,
            cleanup_started: Arc<Notify>,
            cleanup_release: Arc<Notify>,
        }

        impl Plugin for DrainRacePlugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = std::io::Error;

            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), std::io::Error> {
                let registration = ctx
                    .add_exporter(Arc::new(CountingSink(self.counter.clone())))
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                *self.registration.lock() = Some(registration);
                let started = self.cleanup_started.clone();
                let release = self.cleanup_release.clone();
                ctx.effect(move || async move {
                    started.notify_one();
                    release.notified().await;
                })
                .map_err(|error| std::io::Error::other(error.to_string()))?;
                Ok(())
            }
        }

        let root = Context::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let registration = Arc::new(Mutex::new(None));
        let cleanup_started = Arc::new(Notify::new());
        let cleanup_release = Arc::new(Notify::new());
        let fiber_handle = root
            .spawn(PreparedPlugin::from_input(
                DrainRacePlugin {
                    counter: counter.clone(),
                    registration: registration.clone(),
                    cleanup_started: cleanup_started.clone(),
                    cleanup_release: cleanup_release.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        fiber_handle.ready().await.unwrap();
        let exact = registration
            .lock()
            .take()
            .expect("apply published exporter");
        root.logger().info("before drain");
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        let dispose = tokio::spawn(async move { fiber_handle.dispose().await });
        cleanup_started.notified().await;
        assert!(exact.remove());
        root.logger().info("removed during drain");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        cleanup_release.notify_one();
        dispose.await.unwrap().unwrap();

        // When generation cleanup has already drained an unremoved exporter, a later
        // `ExporterRegistration::remove()` returns `false` idempotently.
        let post_reg_slot = Arc::new(Mutex::new(None));
        let post_started = Arc::new(Notify::new());
        let post_release = Arc::new(Notify::new());
        post_release.notify_one();
        let second_handle = root
            .spawn(PreparedPlugin::from_input(
                DrainRacePlugin {
                    counter: counter.clone(),
                    registration: post_reg_slot.clone(),
                    cleanup_started: post_started,
                    cleanup_release: post_release,
                },
                (),
            ))
            .await
            .unwrap();
        second_handle.ready().await.unwrap();
        let stale_reg = post_reg_slot
            .lock()
            .take()
            .expect("second fiber published exporter");
        second_handle.dispose().await.unwrap();
        assert!(!stale_reg.remove());
    }
}
