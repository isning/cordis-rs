//! Zero-VM `HotReloadController` tests covering mount/reload/unmount, rollback,
//! drain timeouts, and monotone `SandboxLevel` non-escalation.

use std::sync::atomic::Ordering;
use std::time::Duration;

use cordis_core::Context;
use cordis_loader::hot_reload::{HotReloadController, HotReloadError, HotReloadPolicy};
use cordis_loader::routing::ArtifactKind;

use crate::harness::{self, cordis_test};
use crate::mock_backends::{core_wasm_bytes, fake_elf_bytes, register_all_mock_backends};

cordis_test! {
    async fn hot_reload_mounts_reloads_rolls_back_and_unmounts_with_mock_backends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging_dir = dir.path().join("staging");
        let plugin_path = dir.path().join("plugin.wasm");
        std::fs::write(&plugin_path, core_wasm_bytes(1)).expect("write v1");

        let root = Context::new();
        let policy = HotReloadPolicy {
            drain_timeout: Duration::from_millis(200),
        };
        let controller = HotReloadController::new(root, &staging_dir, policy).expect("controller");
        let (wasm, _, _) = register_all_mock_backends(controller.resolver());

        let receipt = controller
            .mount("p1", &plugin_path, serde_json::json!({"v": 1}), vec![])
            .await
            .expect("mount v1");
        assert_eq!(receipt.new_generation, 1);
        assert_eq!(receipt.artifact_kind, ArtifactKind::CoreWasmModule);
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);

        std::fs::write(&plugin_path, core_wasm_bytes(2)).expect("write v2");
        let receipt2 = controller
            .reload("p1", Some(serde_json::json!({"v": 2})))
            .await
            .expect("reload v2");
        assert_eq!(receipt2.new_generation, 2);
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);

        // Failing activate on v3 reload should trigger rollback to previous generation.
        std::fs::write(&plugin_path, core_wasm_bytes(3)).expect("write v3");
        wasm.stats.fail_next_activate.store(true, Ordering::SeqCst);
        let err = controller
            .reload("p1", Some(serde_json::json!({"v": 3})))
            .await;
        assert!(err.is_err());
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);

        controller.unmount("p1").await.expect("unmount");
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 0);
    }
}

cordis_test! {
    async fn hot_reload_denies_sandbox_level_escalation_across_lanes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging_dir = dir.path().join("staging");
        let plugin_path = dir.path().join("plugin.bin");
        std::fs::write(&plugin_path, core_wasm_bytes(1)).expect("write wasm");

        let root = Context::new();
        let controller = HotReloadController::new(root, &staging_dir, HotReloadPolicy::default())
            .expect("controller");
        let (_wasm, _js, native) = register_all_mock_backends(controller.resolver());

        controller
            .mount("esc", &plugin_path, serde_json::json!({}), vec![])
            .await
            .expect("mount wasm");

        // WasmSandboxed -> UnsandboxedNative must be denied.
        std::fs::write(&plugin_path, fake_elf_bytes(1)).expect("write elf");
        let err_native = controller.reload("esc", None).await;
        assert!(matches!(err_native, Err(HotReloadError::Permission(_))));
        assert_eq!(native.stats.prepare_calls.load(Ordering::SeqCst), 0);

        controller.shutdown_all().await.expect("shutdown_all");
    }
}
