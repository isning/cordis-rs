//! Real Components enter Cordis through the one prepared-target Loader path.

mod support;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_loader::outcome::{EntryOutcome, LoaderFailure};
use cordis_loader::package_catalog::{PreparedTargetCatalog, PreparedTargetCatalogBuilder};
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{PreparedTargetIdentity, PreparedTargetSpec, Sha256Digest};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode, ValuePacket, WASMTIME_VERSION, WasmEngine,
    WasmExecutor, WasmPluginConfig, WasmResourceSnapshot, unit_packet,
};
use std::sync::Arc;

const RUST_COMPONENT: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");
const WIT_WORLD: &[u8] = include_bytes!("../wit/world.wit");

fn config(initial_config: ValuePacket) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(RUST_COMPONENT),
        plugin_id: "cordis.fixture.rust".into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: support::fixture_operations("cordis.fixture.rust"),
        initial_config,
        control: None,
    }
}

fn identity(key: &str) -> PreparedTargetIdentity {
    let executor_id = format!("wasmtime-component@{WASMTIME_VERSION}");
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: "@cordis/fixture-rust-component",
        package_version: Some("0.1.0"),
        artifact_sha256: Sha256Digest::of(RUST_COMPONENT),
        entrypoint: "rust-guest.component.wasm",
        module_graph_sha256: Some(Sha256Digest::of(WIT_WORLD)),
        executor_id: &executor_id,
        executor_abi: BASE_WORLD,
        semantic_profile: "cordis-rs-core@0.6.1",
        environment_profile: "component-trusted-host",
    })
    .unwrap()
}

fn catalog(
    key: &'static str,
    executor: Arc<WasmExecutor>,
    config: WasmPluginConfig,
) -> PreparedTargetCatalog {
    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog
        .add_ready(identity(key), move |request: PluginRequest<'_>| {
            assert_eq!(request.resolve_key(), key);
            assert_eq!(request.config(), &serde_json::json!({"profile": "fixture"}));
            assert!(request.inject().is_empty());
            let plugin = ForeignPlugin::new(key, Arc::clone(&executor));
            let definition = Plugin::prepare(&plugin, config.clone()).map_err(|error| {
                cordis_package::TargetFailure::new(
                    cordis_package::TargetPhase::Compile,
                    error.to_string(),
                )
                .unwrap()
            })?;
            Ok(PreparedPlugin::from_input(plugin, definition))
        })
        .unwrap();
    catalog.finish()
}

fn plan(key: &str) -> (cordis_loader::LoadPlan, cordis_loader::EntryId) {
    let mut builder = LoadPlanBuilder::new();
    let mut entry = PluginEntry::new(serde_json::json!({"profile": "fixture"}));
    entry.key = Some(key.into());
    let id = builder.add_plugin(None, entry).unwrap();
    (builder.finish().unwrap(), id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_catalog_entry_becomes_one_real_generation_owned_fiber() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let catalog = catalog(
        "fixture-component",
        Arc::new(WasmExecutor::from_engine(engine)),
        config(unit_packet()),
    );
    let (plan, id) = plan("fixture-component");
    let root = Context::new();

    let outcome = plan.load(&root, &catalog).await;
    let EntryOutcome::Spawned {
        resolve_key,
        fiber_handle,
        ..
    } = outcome.entry(&id).unwrap()
    else {
        panic!("prepared Component did not enter the Loader lifecycle")
    };
    assert_eq!(resolve_key, "fixture-component");
    assert_eq!(fiber_handle.state(), FiberState::Active);
    assert_eq!(outcome.entries().len(), 1);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 2,
            resources: 1,
            waterfall_suspensions: 0,
        }
    );
    assert_eq!(
        observer.trace(),
        [
            "descriptor:g1:cordis.fixture.rust",
            "instantiate:g1",
            "activate:g1",
        ]
    );
    fiber_handle.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(observer.trace().last().unwrap(), "store-drop:g1");
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_loader_failure_reports_activation_rollback_and_leaks_nothing() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let catalog = catalog(
        "trapping-component",
        Arc::new(WasmExecutor::from_engine(engine)),
        config(ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text("trap".into())],
            resources: vec![],
        }),
    );
    let (plan, id) = plan("trapping-component");

    let root = Context::new();
    let outcome = plan.load(&root, &catalog).await;
    let EntryOutcome::Failed {
        failure: LoaderFailure::Spawn(error),
        ..
    } = outcome.entry(&id).unwrap()
    else {
        panic!("Component activation failure escaped the Loader outcome")
    };
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("phase=activation"), "{diagnostic}");
    assert!(diagnostic.contains("terminal=rolled-back"), "{diagnostic}");
    assert!(
        diagnostic.contains("activation failed: Trap"),
        "{diagnostic}"
    );
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(observer.trace().last().unwrap(), "store-drop:g1");
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
