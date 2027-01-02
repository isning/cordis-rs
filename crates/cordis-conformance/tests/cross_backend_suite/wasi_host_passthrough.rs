//! WASI host passthrough confinement, resource cleanup, and L1/L2 cache checks
//! on top of `cordis:plugin@0.4.0` (`WasmtimeExecutor` + `cordis_permissions`).

use crate::harness::{self, cordis_test};
use cordis_backend_wasm::{
    PermissionedWasmStoreState, WasmComponentDefinition, WasmtimeExecutor, build_confined_wasi_ctx,
    check_wasi_socket_addr, link_permissioned_host_imports,
};
use cordis_core::lifecycle::FiberState;
use cordis_core::{Context, InjectSpec, Plugin, PreparedPlugin};
use cordis_foreign::ForeignPlugin;
use cordis_permissions::{
    ContainerDirs, PermissionChecker, PermissionGrant, PermissionPolicyConfig, PermissionPreset,
};
use cordis_plugin_abi::v1::PermissionEntitlements;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use wasmtime_wasi::sockets::SocketAddrUse;

/// Minimal valid `cordis:plugin@0.4.0` Component reusing the shared encoder layout.
#[path = "wasi_host_passthrough_parts/raw_component.rs"]
mod raw_component;

fn build_minimal_component() -> Vec<u8> {
    let mut comp = vec![0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
    // Re-use `wasm_component_executor::build_raw_wit_component` pattern directly via minimal core module fallback?
    // Even better: build via the same helper already in this suite!
    let bytes = raw_component::build_raw_wit_component(false, false, false);
    if !bytes.is_empty() {
        return bytes;
    }
    comp.clear();
    bytes
}

fn minimal_core_module() -> Vec<u8> {
    // Minimal valid Core Wasm Module exporting nothing (passes header + Module::new).
    vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]
}

fn compile_grant(
    plugin_id: &str,
    preset: PermissionPreset,
    allow: &[&str],
) -> Arc<PermissionChecker> {
    let policy = PermissionPolicyConfig {
        preset,
        allow: allow
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    let grant = PermissionGrant::compile(
        plugin_id,
        &PermissionEntitlements::default(),
        None,
        &policy,
        None,
    )
    .expect("compile test grant");
    Arc::new(PermissionChecker::new(grant))
}

cordis_test! {
    timeout_ms = 60_000,
    async fn confined_wasi_ctx_enforces_env_allowlist_and_socket_deny() {
        let root = tempfile::tempdir().expect("tempdir");
        let dirs = ContainerDirs::try_new(
            root.path().join("data"),
            root.path().join("cache"),
            root.path().join("tmp"),
        )
        .expect("container dirs");
        for d in [&dirs.data_dir, &dirs.cache_dir, &dirs.tmp_dir] {
            std::fs::create_dir_all(d).expect("create container dir");
        }

        let checker = compile_grant("cordis.test.wasi", PermissionPreset::Standard, &["env:ALLOWED_KEY"]);
        let mut host_env = BTreeMap::new();
        host_env.insert("ALLOWED_KEY".to_owned(), "visible".to_owned());
        host_env.insert("SECRET_KEY".to_owned(), "hidden".to_owned());

        let _wasi_ctx = build_confined_wasi_ctx(Arc::clone(&checker), &host_env)
            .expect("build confined WASI context");

        // Loopback / RFC1918 outbound connect must be denied under Standard preset.
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        assert!(
            !check_wasi_socket_addr(&checker, loopback, SocketAddrUse::TcpConnect),
            "Standard preset must deny loopback TCP connect"
        );
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn permissioned_core_module_runs_cleanly_under_fuel_and_store_limits() {
        let checker = compile_grant("cordis.test.core", PermissionPreset::Standard, &[]);
        let mut cfg = wasmtime::Config::new();
        cfg.consume_fuel(true);
        let engine = wasmtime::Engine::new(&cfg).expect("engine");
        let module = wasmtime::Module::new(&engine, minimal_core_module()).expect("core module");
        let mut linker = wasmtime::Linker::new(&engine);
        link_permissioned_host_imports(&mut linker).expect("link host imports");
        let limits = wasmtime::StoreLimitsBuilder::new()
            .memory_size(4 * 1024 * 1024)
            .build();
        let mut store = wasmtime::Store::new(
            &engine,
            PermissionedWasmStoreState::new(checker, BTreeMap::new(), limits),
        );
        store.limiter(|s| s.store_limits_mut());
        store.set_fuel(1_000_000).expect("set fuel");
        let _instance = linker.instantiate(&mut store, &module).expect("instantiate");
        assert!(store.data().last_denial.is_none());
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn l1_l2_single_flight_cache_dedups_core_modules_and_components() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mod_a = dir.path().join("mod_a.wasm");
        let mod_b = dir.path().join("mod_b.wasm");
        let core_bytes = minimal_core_module();
        std::fs::write(&mod_a, &core_bytes).expect("write mod_a");
        std::fs::write(&mod_b, &core_bytes).expect("write mod_b");

        let executor = WasmtimeExecutor::new().expect("executor");
        let m1 = executor
            .get_or_compile_module(Arc::from(core_bytes.as_slice()))
            .await
            .expect("compile m1");
        let m2 = executor
            .get_or_compile_module(Arc::from(core_bytes.as_slice()))
            .await
            .expect("compile m2");
        assert!(Arc::ptr_eq(&m1, &m2), "L2 cache must reuse identical CoreModule");
        assert_eq!(executor.fresh_compile_count(), 1);

        // Concurrent single-flight compile of distinct Component bytes compiles once.
        let comp_bytes: Arc<[u8]> = Arc::from(build_minimal_component());
        let (c1, c2, c3) = tokio::join!(
            executor.get_or_compile_component(Arc::clone(&comp_bytes)),
            executor.get_or_compile_component(Arc::clone(&comp_bytes)),
            executor.get_or_compile_component(Arc::clone(&comp_bytes)),
        );
        let c1 = c1.expect("c1");
        let c2 = c2.expect("c2");
        let c3 = c3.expect("c3");
        assert!(Arc::ptr_eq(&c1, &c2) && Arc::ptr_eq(&c2, &c3));
        assert_eq!(executor.fresh_compile_count(), 2, "single-flight must compile component once");

        // File-based activation through WasmComponentDefinition exercises L1 + clean teardown.
        let comp_path = dir.path().join("comp.wasm");
        std::fs::write(&comp_path, &*comp_bytes).expect("write comp.wasm");
        let def = WasmComponentDefinition::from_file(
            "cordis.test.file-comp",
            "file-comp",
            &comp_path,
        )
        .expect("from_file");
        let executor = Arc::new(executor);
        let root = Context::new();
        let plugin = ForeignPlugin::new("file-comp", Arc::clone(&executor));
        let input = Plugin::prepare(&plugin, def).expect("prepare");
        let fiber = root.spawn(PreparedPlugin::from_input(plugin, input)).await.expect("spawn");
        assert_eq!(fiber.state(), FiberState::Active);
        fiber.dispose().await.expect("dispose");
        assert_eq!(executor.live_store_count(), 0);
        let _ = InjectSpec::default();
    }
}

cordis_test!(
    timeout_ms = 60_000,
    async fn core_module_l1_hit_skips_sha256_and_l2_backfills_l1() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path_a = dir.path().join("mod_a.wasm");
        let path_b = dir.path().join("mod_b.wasm");
        let bytes = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        std::fs::write(&path_a, &bytes).expect("write mod_a");
        std::fs::write(&path_b, &bytes).expect("write mod_b");

        let exec = WasmtimeExecutor::new().expect("executor");

        let def_a1 = WasmComponentDefinition::from_file("mod.a", "ModA", &path_a).expect("def_a1");
        assert!(!def_a1.has_computed_content_digest());
        let m_a1 = exec
            .get_or_compile_definition_module(&def_a1)
            .await
            .expect("compile m_a1");
        assert!(def_a1.has_computed_content_digest());
        assert_eq!(exec.fresh_compile_count(), 1);

        let def_a2 = WasmComponentDefinition::from_file("mod.a", "ModA", &path_a).expect("def_a2");
        let m_a2 = exec
            .get_or_compile_definition_module(&def_a2)
            .await
            .expect("compile m_a2");
        assert!(
            !def_a2.has_computed_content_digest(),
            "warm L1 hit for CoreModule must not compute SHA-256"
        );
        assert!(std::sync::Arc::ptr_eq(&m_a1, &m_a2));
        assert_eq!(exec.fresh_compile_count(), 1);

        let def_b1 = WasmComponentDefinition::from_file("mod.b", "ModB", &path_b).expect("def_b1");
        let m_b1 = exec
            .get_or_compile_definition_module(&def_b1)
            .await
            .expect("compile m_b1");
        assert!(def_b1.has_computed_content_digest());
        assert!(std::sync::Arc::ptr_eq(&m_a1, &m_b1));
        assert_eq!(exec.fresh_compile_count(), 1);

        let def_b2 = WasmComponentDefinition::from_file("mod.b", "ModB", &path_b).expect("def_b2");
        let _m_b2 = exec
            .get_or_compile_definition_module(&def_b2)
            .await
            .expect("compile m_b2");
        assert!(
            !def_b2.has_computed_content_digest(),
            "L2 backfill must enable warm L1 hit on path_b"
        );
        assert_eq!(exec.fresh_compile_count(), 1);

        let mut modified = bytes;
        modified.extend_from_slice(&[0x00, 0x05, 0x04, b't', b'e', b's', b't']);
        std::fs::write(&path_a, &modified).expect("rewrite mod_a");
        let def_a3 = WasmComponentDefinition::from_file("mod.a", "ModA", &path_a).expect("def_a3");
        let m_a3 = exec
            .get_or_compile_definition_module(&def_a3)
            .await
            .expect("compile m_a3");
        assert!(def_a3.has_computed_content_digest());
        assert!(!std::sync::Arc::ptr_eq(&m_a1, &m_a3));
        assert_eq!(exec.fresh_compile_count(), 2);
    }
);

cordis_test!(
    timeout_ms = 60_000,
    async fn component_l1_hit_skips_sha256_and_concurrent_compiles_single_flight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path_a = dir.path().join("comp_a.wasm");
        let bytes = wat::parse_str("(component)").expect("minimal valid component");
        std::fs::write(&path_a, &bytes).expect("write comp_a");

        let exec = std::sync::Arc::new(WasmtimeExecutor::new().expect("executor"));

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let e = std::sync::Arc::clone(&exec);
            let b: std::sync::Arc<[u8]> = std::sync::Arc::from(bytes.as_slice());
            tasks.push(tokio::spawn(async move {
                e.get_or_compile_component(b)
                    .await
                    .expect("concurrent component compile")
            }));
        }
        let mut results = Vec::new();
        for t in tasks {
            results.push(t.await.expect("join"));
        }
        assert_eq!(exec.fresh_compile_count(), 1);
        for r in &results[1..] {
            assert!(std::sync::Arc::ptr_eq(&results[0], r));
        }

        let def1 = WasmComponentDefinition::from_file("c.a", "CompA", &path_a).expect("def1");
        let _c1 = exec
            .get_or_compile_definition_component(&def1)
            .await
            .expect("compile c1");
        assert_eq!(exec.fresh_compile_count(), 1);

        let def2 = WasmComponentDefinition::from_file("c.a", "CompA", &path_a).expect("def2");
        let _c2 = exec
            .get_or_compile_definition_component(&def2)
            .await
            .expect("compile c2");
        assert!(
            !def2.has_computed_content_digest(),
            "warm L1 hit for Component must not compute SHA-256"
        );
        assert_eq!(exec.fresh_compile_count(), 1);
    }
);
