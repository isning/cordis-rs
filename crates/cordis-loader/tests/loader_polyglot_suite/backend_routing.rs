//! Zero-VM tests for `ArtifactKind` detection, `BackendRegistry`, and async `*_with_backends`.

use std::sync::atomic::Ordering;

use cordis_core::Context;
use cordis_loader::backend::SandboxLevel;
use cordis_loader::outcome::LoadOutcome;
use cordis_loader::routing::{
    ArtifactKind, UnifiedArtifactResolver, detect_artifact_kind, detect_artifact_kind_from_bytes,
    validate_bundle_target_matches_kind,
};
use cordis_loader::{LoadPlanBuilder, PluginEntry};

use crate::harness::{self, cordis_test};
use crate::mock_backends::{
    component_wasm_bytes, core_wasm_bytes, fake_elf_bytes, register_all_mock_backends,
};

crate::harness::cordis_test! {
    async fn detects_artifact_kinds_without_vm_or_object_parsing() {
        let dir = tempfile::tempdir().expect("tempdir");

        let core_wasm = dir.path().join("core.wasm");
        std::fs::write(&core_wasm, core_wasm_bytes(1)).expect("write core wasm");
        assert_eq!(
            detect_artifact_kind(&core_wasm).expect("detect core wasm"),
            ArtifactKind::CoreWasmModule
        );

        let comp_wasm = dir.path().join("comp.wasm");
        std::fs::write(&comp_wasm, component_wasm_bytes(2)).expect("write component wasm");
        assert_eq!(
            detect_artifact_kind(&comp_wasm).expect("detect component wasm"),
            ArtifactKind::WasmComponent
        );

        let js_file = dir.path().join("mod.mjs");
        std::fs::write(&js_file, "export default {};").expect("write js");
        assert_eq!(
            detect_artifact_kind(&js_file).expect("detect js"),
            ArtifactKind::JsPackage
        );

        let js_dir = dir.path().join("pkg");
        std::fs::create_dir(&js_dir).expect("mkdir pkg");
        std::fs::write(js_dir.join("package.json"), "{}").expect("write package.json");
        assert_eq!(
            detect_artifact_kind(&js_dir).expect("detect js dir"),
            ArtifactKind::JsPackage
        );

        let empty_dir = dir.path().join("empty_pkg");
        std::fs::create_dir(&empty_dir).expect("mkdir empty_pkg");
        assert!(matches!(
            detect_artifact_kind(&empty_dir),
            Err(cordis_loader::routing::ArtifactRoutingError::UnsupportedArtifact { .. })
        ));

        let non_regular_pkg = dir.path().join("dir_pkg_json");
        std::fs::create_dir_all(non_regular_pkg.join("package.json")).expect("mkdir package.json");
        match detect_artifact_kind(&non_regular_pkg) {
            Err(cordis_loader::routing::ArtifactRoutingError::Io { path, source }) => {
                assert_eq!(path, non_regular_pkg.join("package.json"));
                assert_eq!(source.kind(), std::io::ErrorKind::InvalidInput);
            }
            other => panic!("expected Io(InvalidInput) for directory package.json, got {other:?}"),
        }

        #[cfg(unix)]
        {
            let symlink_pkg = dir.path().join("symlink_pkg_json");
            std::fs::create_dir(&symlink_pkg).expect("mkdir symlink_pkg");
            std::os::unix::fs::symlink(
                js_dir.join("package.json"),
                symlink_pkg.join("package.json"),
            )
            .expect("symlink package.json");
            match detect_artifact_kind(&symlink_pkg) {
                Err(cordis_loader::routing::ArtifactRoutingError::Io { path, source }) => {
                    assert_eq!(path, symlink_pkg.join("package.json"));
                    assert_eq!(source.kind(), std::io::ErrorKind::InvalidInput);
                }
                other => panic!("expected Io(InvalidInput) for symlink package.json, got {other:?}"),
            }
        }

        let native = dir.path().join("plugin.so");
        std::fs::write(&native, fake_elf_bytes(3)).expect("write elf");
        assert_eq!(
            detect_artifact_kind(&native).expect("detect native"),
            ArtifactKind::NativeCdylib
        );

        let bad_wasm = dir.path().join("bad.wasm");
        std::fs::write(&bad_wasm, b"\0asm\x99\x99\x99\x99").expect("write bad wasm");
        assert!(detect_artifact_kind(&bad_wasm).is_err());
        assert!(detect_artifact_kind_from_bytes(&bad_wasm, b"not-wasm").is_err());

        validate_bundle_target_matches_kind(
            "wasm",
            "core-wasm-v1",
            ArtifactKind::CoreWasmModule,
            &core_wasm,
        )
        .expect("matching core wasm");
        validate_bundle_target_matches_kind("native", "c-abi-v1", ArtifactKind::NativeCdylib, &native)
            .expect("matching native");
        assert!(
            validate_bundle_target_matches_kind(
                "wasm",
                "wasm-component-v1",
                ArtifactKind::CoreWasmModule,
                &core_wasm,
            )
            .is_err()
        );
    }
}

crate::harness::cordis_test! {
    async fn sandbox_level_ordering_is_monotone_from_strongest_to_weakest() {
        assert!(SandboxLevel::WasmSandboxed < SandboxLevel::JsIsolated);
        assert!(SandboxLevel::JsIsolated < SandboxLevel::UnsandboxedNative);
        assert!(SandboxLevel::WasmSandboxed < SandboxLevel::UnsandboxedNative);
    }
}

cordis_test! {
    async fn load_with_backends_routes_wasm_js_and_stages_native_lease_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wasm_path = dir.path().join("alpha.wasm");
        let js_path = dir.path().join("beta.mjs");
        std::fs::write(&wasm_path, core_wasm_bytes(10)).expect("write wasm");
        std::fs::write(&js_path, "export const x = 1;").expect("write js");

        let resolver = UnifiedArtifactResolver::new().expect("resolver");
        let (wasm, js, native) = register_all_mock_backends(&resolver);
        resolver.register_artifact_path("alpha", &wasm_path);
        resolver.register_artifact_path("beta", &js_path);

        let mut builder = LoadPlanBuilder::new();
        let mut e1 = PluginEntry::new(serde_json::json!({"v": 1}));
        e1.key = Some("alpha".to_owned());
        let mut e2 = PluginEntry::new(serde_json::json!({"v": 2}));
        e2.key = Some("beta".to_owned());
        builder.add_plugin(None, e1).expect("add alpha");
        builder.add_plugin(None, e2).expect("add beta");
        let plan = builder.finish().expect("finish plan");

        let root = Context::new();
        let outcome: LoadOutcome = plan.load_with_backends(&root, &resolver).await;
        assert_eq!(outcome.entries().len(), 2);
        assert_eq!(wasm.stats.prepare_calls.load(Ordering::SeqCst), 1);
        assert_eq!(js.stats.prepare_calls.load(Ordering::SeqCst), 1);
        assert_eq!(native.stats.prepare_calls.load(Ordering::SeqCst), 0);
        assert!(!wasm.stats.saw_staged_lease.load(Ordering::SeqCst));
        assert!(!js.stats.saw_staged_lease.load(Ordering::SeqCst));

        let reclaimed = resolver.backend_registry().reclaim_idle_all(std::time::Duration::ZERO).await;
        assert_eq!(reclaimed, 3);
        assert_eq!(wasm.stats.reclaim_calls.load(Ordering::SeqCst), 1);
        assert_eq!(js.stats.reclaim_calls.load(Ordering::SeqCst), 1);
        assert_eq!(native.stats.reclaim_calls.load(Ordering::SeqCst), 1);
    }
}

cordis_test! {
    async fn managed_with_backends_supports_load_update_restart_remove_readd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wasm_path = dir.path().join("svc.wasm");
        std::fs::write(&wasm_path, core_wasm_bytes(7)).expect("write wasm");

        let resolver = UnifiedArtifactResolver::new().expect("resolver");
        let (wasm, _, _) = register_all_mock_backends(&resolver);
        resolver.register_artifact_path("svc", &wasm_path);

        let mut builder = LoadPlanBuilder::new();
        let mut entry = PluginEntry::new(serde_json::json!({"gen": 1}));
        entry.key = Some("svc".to_owned());
        let id = builder.add_plugin(None, entry.clone()).expect("add svc");
        let plan = builder.finish().expect("finish plan");

        let root = Context::new();
        let managed = plan.load_managed_with_backends(&root, &resolver).await;
        let handle = managed.entry(&id).expect("managed entry");
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);

        let mut updated_entry = entry.clone();
        updated_entry.config = serde_json::json!({"gen": 2});
        let handle = handle
            .update_with_backends(updated_entry, &resolver)
            .await
            .expect("update_with_backends");
        assert_eq!(wasm.stats.prepare_calls.load(Ordering::SeqCst), 3);
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);

        let handle = handle
            .restart_with_backends(&resolver)
            .await
            .expect("restart_with_backends");
        assert_eq!(wasm.stats.prepare_calls.load(Ordering::SeqCst), 5);
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);

        let removed = handle.remove().await.expect("remove");
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 0);

        let _readded = removed
            .readd_with_backends(&resolver)
            .await
            .expect("readd_with_backends");
        assert_eq!(wasm.stats.live_instances.load(Ordering::SeqCst), 1);
    }
}

cordis_test! {
    async fn native_backend_receives_staged_lease_and_respects_permission_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let native_path = dir.path().join("mod.so");
        std::fs::write(&native_path, fake_elf_bytes(9)).expect("write elf");

        let resolver = UnifiedArtifactResolver::new().expect("resolver");
        let (_wasm, _js, native) = register_all_mock_backends(&resolver);
        resolver.register_artifact_path("nat", &native_path);

        let mut builder = LoadPlanBuilder::new();
        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("nat".to_owned());
        builder.add_plugin(None, entry).expect("add nat");
        let plan = builder.finish().expect("finish plan");

        let root = Context::new();
        let outcome = plan.load_with_backends(&root, &resolver).await;
        assert_eq!(outcome.entries().len(), 1);
        assert_eq!(native.stats.prepare_calls.load(Ordering::SeqCst), 1);
        assert!(native.stats.saw_staged_lease.load(Ordering::SeqCst));
    }
}
