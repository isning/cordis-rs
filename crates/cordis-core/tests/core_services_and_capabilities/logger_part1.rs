use super::*;

#[test]
fn buffer_retains_exporter_receipt_order_not_sequence_order() {
    use std::sync::Barrier;

    struct Gate {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }
    impl Exporter for Gate {
        fn export(&self, record: &LogRecord) {
            if record.text() == "first" {
                self.entered.wait();
                self.release.wait();
            }
        }
        fn default_level(&self) -> Level {
            Level::Debug
        }
    }

    let ctx = Context::new();
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let _gate = ctx
        .add_exporter(Arc::new(Gate {
            entered: entered.clone(),
            release: release.clone(),
        }))
        .unwrap();
    let buffer = Arc::new(BufferExporter::new(4, Level::Debug).unwrap());
    let _buffer = ctx.add_exporter(buffer.clone()).unwrap();

    let logger = ctx.logger();
    let first = logger.clone();
    let worker = std::thread::spawn(move || first.info("first"));
    entered.wait();
    logger.info("second");
    release.wait();
    worker.join().unwrap();

    let snapshot = buffer.snapshot();
    assert_eq!(
        snapshot.iter().map(LogRecord::text).collect::<Vec<_>>(),
        ["second", "first"]
    );
    assert!(
        snapshot[0].sequence() > snapshot[1].sequence(),
        "receipt order is intentionally independent of assignment sequence"
    );
}

harness::cordis_test! {
async fn logger_remains_foundation_available_across_generation_phases() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PhasePlugin {
        attempts: Arc<AtomicUsize>,
        captured: Captured,
    }
    impl Plugin for PhasePlugin {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = std::io::Error;

        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed("PhaseProbe")
        }
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _prepared: &()) -> Result<(), std::io::Error> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            ctx.logger().info(format!("apply-{attempt}"));
            *self.captured.lock() = Some(ctx.clone());
            if attempt == 1 {
                let cleanup_logger = ctx.logger();
                ctx.effect_sync(move || cleanup_logger.warn("generation-closing"))
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                Ok(())
            } else {
                Err(std::io::Error::other("planned restart failure"))
            }
        }
    }

    let root = Context::new();
    let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
    let _buffer_registration = root.add_exporter(buffer.clone()).unwrap();
    let captured: Captured = Default::default();
    let fiber_handle = root
        .spawn(PreparedPlugin::from_input(
            PhasePlugin {
                attempts: Arc::new(AtomicUsize::new(0)),
                captured: captured.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    fiber_handle.ready().await.unwrap();

    fiber_handle
        .restart()
        .await
        .expect_err("second apply intentionally fails");
    assert_eq!(fiber_handle.state(), cordis_core::FiberState::Failed);
    captured
        .lock()
        .clone()
        .expect("failed apply kept its Context")
        .logger()
        .error("failed-state");

    let texts = buffer
        .snapshot()
        .into_iter()
        .map(|record| record.text().to_owned())
        .collect::<Vec<_>>();
    assert!(
        texts.iter().any(|text| text == "apply-1"),
        "Logger works during initial settle/apply"
    );
    assert!(
        texts.iter().any(|text| text == "generation-closing"),
        "Logger works while generation cleanup closes"
    );
    assert!(
        texts.iter().any(|text| text == "apply-2"),
        "Logger works during restart settle/apply"
    );
    assert!(
        texts.iter().any(|text| text == "failed-state"),
        "Logger remains available on a Failed Fiber"
    );
    drop(captured.lock().take()); fiber_handle.dispose().await.unwrap();
}
}

#[test]
fn exporter_reentrancy_guard_is_runtime_local() {
    struct Bridge(cordis_core::Logger);
    impl Exporter for Bridge {
        fn export(&self, _record: &LogRecord) {
            self.0.info("bridged-to-other-runtime");
        }
    }
    let source = Context::new();
    let destination = Context::new();
    let buffer = Arc::new(BufferExporter::new(4, Level::Debug).unwrap());
    let _destination = destination.add_exporter(buffer.clone()).unwrap();
    let _bridge = source
        .add_exporter(Arc::new(Bridge(destination.logger())))
        .unwrap();
    source.logger().info("source");
    assert_eq!(buffer.snapshot().len(), 1);
    assert_eq!(buffer.snapshot()[0].text(), "bridged-to-other-runtime");
}

#[cfg(not(target_family = "wasm"))]
#[path = "../logger_parts/mod.rs"]
mod logger_parts;
