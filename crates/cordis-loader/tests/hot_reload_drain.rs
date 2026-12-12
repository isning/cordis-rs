//! Integration tests for `HotReloadController` `Active -> Draining` admission
//! gate and bounded `drain_timeout` forced disposal.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cordis_core::Context;
use cordis_loader::hot_reload::{HotReloadController, HotReloadError, HotReloadPolicy};
use serde_json::json;

fn minimal_core_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32) (i32.const 0))
        )
        "#,
    )
    .expect("valid minimal core wasm")
}

#[tokio::test]
async fn reload_flips_gate_to_draining_and_waits_for_in_flight_guard() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_path = dir.path().join("demo.wasm");
    std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

    let policy = HotReloadPolicy {
        drain_timeout: Duration::from_secs(2),
        ..HotReloadPolicy::default()
    };
    let controller = Arc::new(
        HotReloadController::new(Context::new(), dir.path().join("staging"), policy)
            .expect("create controller"),
    );

    controller
        .mount("demo.drain", &wasm_path, json!({}), vec![])
        .await
        .expect("initial mount");

    let guard = controller
        .try_acquire_in_flight("demo.drain")
        .expect("active generation admits in-flight call");

    let ctrl_reload = Arc::clone(&controller);
    let reload_task = tokio::spawn(async move { ctrl_reload.reload("demo.drain", None).await });

    // Poll until reload flips the gate to Draining instead of relying on a fixed sleep.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match controller.try_acquire_in_flight("demo.drain") {
            Err(HotReloadError::Draining { .. }) => break,
            Ok(extra_guard) => {
                drop(extra_guard);
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for generation gate to enter Draining"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(other) => panic!("expected Draining error, got: {other}"),
        }
    }

    // Dropping the in-flight guard unblocks reload gracefully.
    drop(guard);
    let receipt = reload_task
        .await
        .expect("reload task join")
        .expect("reload succeeds");
    assert!(!receipt.forced_drain, "expected graceful drain without timeout");
    assert_eq!(receipt.new_generation, 2);
    assert_eq!(controller.metrics().snapshot().hot_reloads_total, 1);
    assert_eq!(controller.metrics().snapshot().drain_timeouts_total, 0);

    // New generation admits calls again.
    let new_guard = controller
        .try_acquire_in_flight("demo.drain")
        .expect("new generation must admit calls");
    drop(new_guard);

    controller.shutdown_all().await.expect("shutdown_all");
}

#[tokio::test]
async fn reload_forces_disposal_after_drain_timeout_without_deadlock() {
    let dir = tempfile::TempDir::new().expect("create tempdir");
    let wasm_path = dir.path().join("stuck.wasm");
    std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

    let policy = HotReloadPolicy {
        drain_timeout: Duration::from_millis(40),
        ..HotReloadPolicy::default()
    };
    let controller = HotReloadController::new(Context::new(), dir.path().join("staging"), policy)
        .expect("create controller");

    controller
        .mount("demo.stuck", &wasm_path, json!({}), vec![])
        .await
        .expect("initial mount");

    // Hold a guard that never completes before drain_timeout.
    let _stuck_guard = controller
        .try_acquire_in_flight("demo.stuck")
        .expect("admit stuck call");

    let receipt = controller
        .reload("demo.stuck", None)
        .await
        .expect("reload must complete after forced drain timeout");
    assert!(
        receipt.forced_drain,
        "expected forced_drain == true when in-flight guard outlives drain_timeout"
    );
    assert!(receipt.drain_elapsed >= Duration::from_millis(35));
    assert_eq!(controller.metrics().snapshot().drain_timeouts_total, 1);
    assert_eq!(controller.metrics().snapshot().hot_reloads_total, 1);

    controller.shutdown_all().await.expect("shutdown_all");
}
