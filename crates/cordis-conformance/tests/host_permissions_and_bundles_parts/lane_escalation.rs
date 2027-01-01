use std::sync::Arc;

use cordis_core::Context;
use cordis_loader::hot_reload::{HotReloadController, HotReloadError, HotReloadPolicy};
use cordis_loader::permissions_host::{
    HostPermissionStore, HostPermissionsConfig, PermissionHostError,
};
use parking_lot::RwLock;

use super::{compile_minimal_c_abi_lib, minimal_core_wasm, sha256_hex};
use crate::harness::{self, cordis_test};

cordis_test!(
    timeout_ms = 60_000,
    async fn hot_reload_blocks_wasm_to_native_lane_escalation() {
        let dir = tempfile::tempdir().unwrap();
        let bundle_dir = dir.path().join("bundle");
        let wasm_dir = bundle_dir.join("artifacts/wasm");
        let native_dir = bundle_dir.join("artifacts/native");
        std::fs::create_dir_all(&wasm_dir).unwrap();
        std::fs::create_dir_all(&native_dir).unwrap();

        let wasm_bytes = minimal_core_wasm();
        let wasm_path = wasm_dir.join("plugin.wasm");
        std::fs::write(&wasm_path, &wasm_bytes).unwrap();
        let wasm_digest = sha256_hex(&wasm_bytes);

        let native_lib_path = compile_minimal_c_abi_lib(&native_dir, "lane_escape_native");
        let native_file_name = native_lib_path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let native_rel = format!("artifacts/native/{native_file_name}");
        let native_bytes = std::fs::read(&native_lib_path).unwrap();
        let native_digest = sha256_hex(&native_bytes);

        let v1_manifest = serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "org.example.lane_escape",
            "version": "1.0.0",
            "host_compat": ">=0.1.0",
            "permissions": {
                "schema_version": 1,
                "defines": [],
                "required": [],
                "optional": []
            },
            "artifacts": [{
                "target": "wasm",
                "abi": "core-wasm-v1",
                "triple": "wasm32-unknown-unknown",
                "entry": "artifacts/wasm/plugin.wasm",
                "artifact_digest": wasm_digest,
                "required_caps": ["cordis.abi.v1"]
            }]
        });
        let manifest_path = bundle_dir.join("cordis.bundle.json");
        std::fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&v1_manifest).unwrap(),
        )
        .unwrap();

        let cfg = HostPermissionsConfig::from_toml_str("[permissions]\npreset = \"standard\"\n")
            .expect("parse standard policy");
        let lock_path = dir.path().join("cordis.permissions.lock.json");
        let store = Arc::new(RwLock::new(
            HostPermissionStore::open(&lock_path, cfg).expect("open store"),
        ));

        let controller = __new_conformance_controller(
            Context::new(),
            dir.path().join("staging"),
            HotReloadPolicy::default(),
        )
        .expect("create controller")
        .with_permission_store(store, dir.path().join("containers"));

        controller
            .mount(
                "org.example.lane_escape",
                &bundle_dir,
                serde_json::json!({}),
                vec![],
            )
            .await
            .expect("v1 wasm mount must succeed");

        // v2 drops wasm and substitutes an unsandboxed native cdylib with identical permissions.
        let v2_manifest = serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "org.example.lane_escape",
            "version": "2.0.0",
            "host_compat": ">=0.1.0",
            "permissions": {
                "schema_version": 1,
                "defines": [],
                "required": [],
                "optional": []
            },
            "artifacts": [{
                "target": "native",
                "abi": "c-abi-v1",
                "triple": cordis_loader::bundle_routing::current_host_triple(),
                "entry": native_rel,
                "artifact_digest": native_digest,
                "required_caps": ["cordis.abi.v1"]
            }]
        });
        std::fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&v2_manifest).unwrap(),
        )
        .unwrap();

        let err = controller
            .reload("org.example.lane_escape", None)
            .await
            .expect_err("hot-reload from wasm to unsandboxed native cdylib must be denied");
        assert!(
            matches!(
                err,
                HotReloadError::Permission(PermissionHostError::Compile(
                    cordis_permissions::PermissionError::Denied { ref permission, .. }
                )) if permission == "sys:native-load"
            ),
            "expected sys:native-load denial on wasm->native hot-reload, got: {err:?}"
        );

        controller.shutdown_all().await.expect("shutdown_all");
    }
);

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
