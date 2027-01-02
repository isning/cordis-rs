//! Integration tests for `HotReloadController` `Active -> Draining` admission
//! gate and bounded `drain_timeout` forced disposal.

use crate::harness::{self, cordis_test};

use std::sync::Arc;
use std::time::{Duration, Instant};

use cordis_core::{Context, FiberState};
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

cordis_test! {
    async fn reload_flips_gate_to_draining_and_waits_for_in_flight_guard() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_path = dir.path().join("demo.wasm");
        std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

        let policy = HotReloadPolicy {
            drain_timeout: Duration::from_secs(2),
        };
        let controller = Arc::new(
            __new_conformance_controller(Context::new(), dir.path().join("staging"), policy)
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
        assert!(
            !receipt.forced_drain,
            "expected graceful drain without timeout"
        );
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
}

cordis_test! {
    async fn reload_forces_disposal_after_drain_timeout_without_deadlock() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_path = dir.path().join("stuck.wasm");
        std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

        let policy = HotReloadPolicy {
            drain_timeout: Duration::from_millis(40),
        };
        let controller = __new_conformance_controller(Context::new(), dir.path().join("staging"), policy)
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
}

fn failing_entry_core_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32) (i32.const 1))
        )
        "#,
    )
    .expect("valid failing core wasm")
}

cordis_test! {
    async fn reload_post_drain_spawn_failure_rolls_back_to_previous_generation() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_path = dir.path().join("rollback.wasm");
        std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

        let controller = __new_conformance_controller(
            Context::new(),
            dir.path().join("staging"),
            HotReloadPolicy::default(),
        )
        .expect("create controller");

        let mount_receipt = controller
            .mount("demo.rollback", &wasm_path, json!({}), vec![])
            .await
            .expect("initial mount succeeds");
        assert_eq!(mount_receipt.new_generation, 1);

        // Replace on-disk artifact with a valid Wasm module whose `cordis_plugin_entry` returns
        // non-zero during `spawn()` (after generation 1 has already been drained and disposed).
        std::fs::write(&wasm_path, failing_entry_core_wasm()).unwrap();

        let err = controller
            .reload("demo.rollback", None)
            .await
            .expect_err("reload must fail when generation 2 fails to spawn");
        assert!(
            matches!(err, HotReloadError::SpawnFailed { generation: 2, .. }),
            "expected SpawnFailed for generation 2, got: {err:?}"
        );

        // Controller must have rolled back to generation 1 and remain active for new calls.
        let (generation, staged_path, _, _) = controller
            .current_generation("demo.rollback")
            .expect("rolled-back generation 1 must remain mounted");
        assert_eq!(generation, 1);
        assert_eq!(staged_path, mount_receipt.staged_path);
        assert!(
            staged_path.is_file(),
            "rolled-back staged artifact must still exist"
        );

        let guard = controller
            .try_acquire_in_flight("demo.rollback")
            .expect("rolled-back generation must admit in-flight calls");
        drop(guard);

        controller.shutdown_all().await.expect("shutdown_all");
        assert_eq!(controller.resolver().live_foreign_count(), 0);
    }
}

cordis_test! {
    async fn concurrent_shutdown_drain_and_cancel_preserves_state_and_releases_resources() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_path = dir.path().join("shutdown.wasm");
        std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

        let policy = HotReloadPolicy {
            drain_timeout: Duration::from_secs(2),
        };
        let controller = Arc::new(
            __new_conformance_controller(Context::new(), dir.path().join("staging"), policy)
                .expect("create controller"),
        );

        let r1 = controller
            .mount("demo.s1", &wasm_path, json!({}), vec![])
            .await
            .expect("mount s1");
        let r2 = controller
            .mount("demo.s2", &wasm_path, json!({}), vec![])
            .await
            .expect("mount s2");

        let g1 = controller
            .try_acquire_in_flight("demo.s1")
            .expect("admit s1");
        let g2 = controller
            .try_acquire_in_flight("demo.s2")
            .expect("admit s2");

        // Start first shutdown_all; it drains both slots and spawns detached drain/dispose tasks.
        let c1 = Arc::clone(&controller);
        let t1 = tokio::spawn(async move { c1.shutdown_all().await });

        // Wait until slots have been drained from the controller map.
        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.current_generation("demo.s1").is_some()
            || controller.current_generation("demo.s2").is_some()
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for shutdown_all to drain slots"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Start a concurrent second shutdown_all while the first is still waiting on in-flight guards.
        let c2 = Arc::clone(&controller);
        let t2 = tokio::spawn(async move { c2.shutdown_all().await });

        // Cancel the first shutdown_all task mid-await.
        t1.abort();
        let _ = t1.await;

        // Cancelling shutdown_all must NEVER reset `shutting_down = false`.
        let mount_err = controller
            .mount("demo.s3", &wasm_path, json!({}), vec![])
            .await
            .expect_err("mount must remain rejected after cancelled shutdown_all");
        assert!(
            matches!(mount_err, HotReloadError::Draining { .. }),
            "expected Draining error, got: {mount_err:?}"
        );

        // Release in-flight guards so detached drain/dispose tasks finish cleanly.
        drop(g1);
        drop(g2);

        t2.await
            .expect("second shutdown_all task join")
            .expect("second shutdown_all must succeed after detached disposals complete");

        assert_eq!(
            controller.resolver().live_foreign_count(),
            0,
            "all drained slots must be disposed without leaks even after cancelling shutdown_all"
        );
        assert!(!r1.staged_path.exists());
        assert!(!r2.staged_path.exists());
    }
}

cordis_test! {
    async fn unmount_cancelled_mid_drain_still_disposes_slot_and_cleans_staged_file() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_path = dir.path().join("unmount_cancel.wasm");
        std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

        let policy = HotReloadPolicy {
            drain_timeout: Duration::from_secs(2),
        };
        let controller = Arc::new(
            __new_conformance_controller(Context::new(), dir.path().join("staging"), policy)
                .expect("create controller"),
        );

        let receipt = controller
            .mount("demo.unmount", &wasm_path, json!({}), vec![])
            .await
            .expect("mount");
        let guard = controller
            .try_acquire_in_flight("demo.unmount")
            .expect("admit in-flight");

        let c_unmount = Arc::clone(&controller);
        let unmount_task = tokio::spawn(async move { c_unmount.unmount("demo.unmount").await });

        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.current_generation("demo.unmount").is_some() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for unmount to remove slot"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Cancel unmount mid-drain.
        unmount_task.abort();
        let _ = unmount_task.await;

        // Releasing the guard must allow the detached unmount task to finish disposal and cleanup.
        drop(guard);
        controller
            .shutdown_all()
            .await
            .expect("shutdown_all waits for pending disposals");

        assert_eq!(controller.resolver().live_foreign_count(), 0);
        assert!(
            !receipt.staged_path.exists(),
            "staged wasm file must be cleaned up by detached unmount task"
        );
    }
}

fn slow_entry_core_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (local $i i32)
                (block $done
                    (loop $spin
                        (br_if $done (i32.ge_u (local.get $i) (i32.const 50000)))
                        (local.set $i (i32.add (local.get $i) (i32.const 1)))
                        (br $spin)
                    )
                )
                (i32.const 0)
            )
        )
        "#,
    )
    .expect("valid slow entry core wasm")
}

cordis_test! {
    async fn reload_cancelled_mid_dispose_or_spawn_completes_cleanly_without_orphaning() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_path = dir.path().join("cancel_reload.wasm");
        std::fs::write(&wasm_path, minimal_core_wasm()).unwrap();

        let policy = HotReloadPolicy {
            drain_timeout: Duration::from_secs(2),
        };
        let controller = Arc::new(
            __new_conformance_controller(Context::new(), dir.path().join("staging"), policy)
                .expect("create controller"),
        );

        let r1 = controller
            .mount("demo.cancel_reload", &wasm_path, json!({}), vec![])
            .await
            .expect("mount gen 1");
        assert_eq!(r1.new_generation, 1);

        // Replace on-disk artifact with a slower-spawning module so aborting right after drain
        // hits the post-drain dispose/spawn window deterministically.
        std::fs::write(&wasm_path, slow_entry_core_wasm()).unwrap();

        let guard = controller
            .try_acquire_in_flight("demo.cancel_reload")
            .expect("admit in-flight");

        let c_reload = Arc::clone(&controller);
        let reload_task =
            tokio::spawn(async move { c_reload.reload("demo.cancel_reload", None).await });

        // Wait until reload has entered Draining.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match controller.try_acquire_in_flight("demo.cancel_reload") {
                Err(HotReloadError::Draining { .. }) => break,
                Ok(extra) => {
                    drop(extra);
                    assert!(Instant::now() < deadline, "timed out waiting for Draining");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(other) => panic!("expected Draining, got: {other}"),
            }
        }

        // Unblock drain so reload enters the detached post-drain dispose/spawn critical section.
        drop(guard);

        // Wait until gen 1 fiber starts disposing (confirming we are past drain and in dispose/spawn).
        let dispose_deadline = Instant::now() + Duration::from_secs(2);
        while r1.fiber_handle.state() == FiberState::Active {
            assert!(
                Instant::now() < dispose_deadline,
                "timed out waiting for gen 1 disposal to start"
            );
            tokio::task::yield_now().await;
        }

        // Cancel the caller's reload future mid-dispose/spawn.
        reload_task.abort();
        let _ = reload_task.await;

        // The detached post-drain critical section must finish committing generation 2 without
        // orphaning the fiber or deleting its staged artifact.
        let commit_deadline = Instant::now() + Duration::from_secs(5);
        let gen2_staged_path = loop {
            if let Some((gen_num, staged_path, _, _)) =
                controller.current_generation("demo.cancel_reload")
                && gen_num == 2
            {
                break staged_path;
            }
            assert!(
                Instant::now() < commit_deadline,
                "timed out waiting for detached reload task to commit generation 2"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };

        assert!(
            gen2_staged_path.is_file(),
            "committed gen 2 staged artifact must not be deleted on caller cancellation"
        );
        assert!(
            !r1.staged_path.exists(),
            "retired gen 1 staged artifact must be cleaned up"
        );
        let g2 = controller
            .try_acquire_in_flight("demo.cancel_reload")
            .expect("committed gen 2 must admit in-flight calls");
        drop(g2);

        controller
            .shutdown_all()
            .await
            .expect("shutdown_all must cleanly drain and dispose committed gen 2");
        assert_eq!(controller.resolver().live_foreign_count(), 0);
        assert!(
            !gen2_staged_path.exists(),
            "gen 2 staged artifact must be cleaned up on shutdown_all"
        );
    }
}

fn __new_conformance_controller(
    root: cordis_core::Context,
    staging_dir: impl AsRef<std::path::Path>,
    policy: HotReloadPolicy,
) -> Result<HotReloadController, HotReloadError> {
    let ctrl = HotReloadController::new(root, staging_dir, policy)?;
    cordis_conformance::register_controller_backends(
        &ctrl,
        cordis_backend_native::NativeUnloadPolicy::RetainMapping,
        cordis_backend_native::NativeUnloadPolicy::RetainMapping,
    );
    Ok(ctrl)
}
