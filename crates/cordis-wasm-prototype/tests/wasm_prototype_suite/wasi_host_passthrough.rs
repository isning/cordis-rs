//! Trusted WASI host passthrough through the real Component seam.

use crate::harness::{self, cordis_test};
use cordis_core::lifecycle::FiberState;
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{ForeignPlugin, PluginExecutor};
use cordis_wasm_prototype::{
    BASE_WORLD, FailureKind, VALUE_PACKET_SCHEMA, ValueNode, ValuePacket, WasmEngine, WasmExecutor,
    WasmGenerationControlPort, WasmPluginConfig, WasmResourceSnapshot, unit_packet,
};
use std::sync::Arc;
use std::time::Duration;

use crate::support;
use support::fixture_operations;

const C: &[u8] = include_bytes!("../fixtures/c-guest.component.wasm");
const WASI: &[u8] = include_bytes!("../fixtures/wasi-guest.component.wasm");

fn config(bytes: &[u8], plugin_id: &str) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(bytes),
        plugin_id: plugin_id.into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: fixture_operations(plugin_id),
        initial_config: unit_packet(),
        control: None,
    }
}

fn prepared(executor: Arc<WasmExecutor>, config: WasmPluginConfig) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("wasi-host-passthrough", executor);
    let input = plugin.prepare(config).expect("fixture passes admission");
    PreparedPlugin::from_input(plugin, input)
}

fn traced_wasi_resources(trace: &[String], prefix: &str) -> usize {
    trace
        .iter()
        .find_map(|entry| entry.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("missing WASI resource trace {prefix}"))
        .parse()
        .expect("WASI resource trace is numeric")
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelled_wasi_activation_releases_its_real_resource_table() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut wasi_config = config(WASI, "cordis.fixture.wasi");
    wasi_config.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("spin".into())],
        resources: vec![],
    };
    let task = tokio::spawn({
        let root = root.clone();
        async move { root.spawn(prepared(executor, wasi_config)).await }
    });

    tokio::time::timeout(Duration::from_secs(10), async {
        while !observer
            .trace()
            .iter()
            .any(|entry| entry.starts_with("context-generation:g1:wasi-resources="))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "guest reaches readiness after acquiring filesystem, network, and stdio resources: {error}; trace={:?}",
            observer.trace()
        )
    });
    let live_wasi_resources =
        traced_wasi_resources(&observer.trace(), "context-generation:g1:wasi-resources=");
    assert!(live_wasi_resources > 0);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        Duration::from_secs(2),
        observer.wait_for_live_stores_at_most(0),
    )
    .await
    .expect("cancellation drops the Store and its WASI ResourceTable");
    assert_eq!(
        traced_wasi_resources(&observer.trace(), "wasi-table-drop:g1:resources="),
        live_wasi_resources
    );
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn trusted_wasi_imports_prepare_without_a_cordis_authorization_layer() {
    let root = Context::new();
    let engine = WasmEngine::new().unwrap();
    let executor = Arc::new(WasmExecutor::from_engine(engine));
    let observer = executor.observer();
    let healthy = root
        .spawn(prepared(executor.clone(), config(C, "cordis.fixture.c")))
        .await
        .unwrap();
    let control = WasmGenerationControlPort::new();
    let mut wasi_config = config(WASI, "cordis.fixture.wasi");
    wasi_config.control = Some(control.clone());
    let wasi = root
        .spawn(prepared(executor.clone(), wasi_config))
        .await
        .expect("real Component exercises linked host WASI adapters");
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(wasi.state(), FiberState::Active);
    let live_wasi_resources =
        traced_wasi_resources(&observer.trace(), "context-generation:g2:wasi-resources=");
    assert!(live_wasi_resources > 0);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 2,
            instances: 2,
            futures: 0,
            streams: 2,
            handles: 1,
            resources: 2,
            waterfall_suspensions: 0,
        }
    );

    let retired = control.current().expect("WASI generation owns the control");
    wasi.restart().await.unwrap();
    assert!(!retired.hard_interrupt().await);
    assert_eq!(wasi.state(), FiberState::Active);
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(
        traced_wasi_resources(&observer.trace(), "wasi-table-drop:g2:resources="),
        0
    );
    let trace = observer.trace();
    let old_store_drop = trace
        .iter()
        .position(|entry| entry == "store-drop:g2")
        .unwrap();
    let replacement_host_call = trace
        .iter()
        .position(|entry| entry.starts_with("context-generation:g3:wasi-resources="))
        .unwrap();
    assert!(old_store_drop < replacement_host_call, "{trace:?}");
    let restarted_wasi_resources =
        traced_wasi_resources(&trace, "context-generation:g3:wasi-resources=");
    assert_eq!(restarted_wasi_resources, live_wasi_resources);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 2,
            instances: 2,
            futures: 0,
            streams: 2,
            handles: 1,
            resources: 2,
            waterfall_suspensions: 0,
        }
    );

    let replacement = control.current().expect("replacement owns the control");
    assert!(replacement.hard_interrupt().await);
    assert_eq!(wasi.state(), FiberState::Disposed);
    assert!(control.current().is_none());
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(
        traced_wasi_resources(&observer.trace(), "wasi-table-drop:g3:resources="),
        0
    );
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn network_error_probe_preserves_the_exact_official_wasi_error_code() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let mut wasi_config = config(WASI, "cordis.fixture.wasi");
    wasi_config.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("network-error-probe".into())],
        resources: vec![],
    };

    let error = root
        .spawn(prepared(executor.clone(), wasi_config))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert_eq!(
        diagnostic,
        "the initial apply returned an error: foreign instance activation failed: Guest: \
         phase=activation terminal=rolled-back: network: ErrorCode { code: 1, \
         name: \"access-denied\", message: \"\" }"
    );
    assert_eq!(
        executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cross_engine_definition_is_rejected_at_instantiate_before_store_allocation() {
    let source = WasmExecutor::new().unwrap();
    let target = WasmExecutor::new().unwrap();
    let source_observer = source.observer();
    let target_observer = target.observer();
    let definition = source.prepare(config(C, "cordis.fixture.c")).unwrap();

    let rejection = match target.instantiate(definition).await {
        Err(error) => error,
        Ok(_) => panic!("cross-Engine definition must be rejected"),
    };
    assert_eq!(rejection.kind, FailureKind::Host);
    assert_eq!(
        rejection.message,
        "phase=instantiate terminal=rejected: definition belongs to another Engine"
    );
    assert_eq!(source_observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(target_observer.resources(), WasmResourceSnapshot::default());
}
}
