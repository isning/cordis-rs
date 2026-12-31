//! Trusted-profile lifecycle evidence after removing Cordis policy budgets.

use crate::harness::{self, cordis_test};
use crate::support;

use cordis_core::event::Routing;
use cordis_core::lifecycle::FiberState;
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode, ValuePacket, WasmEngine, WasmExecutor,
    WasmGenerationControlPort, WasmInputService, WasmPluginConfig, WasmQueryEvent,
    WasmResourceSnapshot, unit_packet,
};
use examples_common::Roster;
use std::sync::Arc;
use std::time::Duration;

const C: &[u8] = include_bytes!("../fixtures/c-guest.component.wasm");
const RUST: &[u8] = include_bytes!("../fixtures/rust-guest.component.wasm");

fn config(bytes: &[u8], plugin_id: &str, initial_config: ValuePacket) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(bytes),
        plugin_id: plugin_id.into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: support::fixture_operations(plugin_id),
        initial_config,
        control: None,
    }
}

fn prepared(executor: Arc<WasmExecutor>, config: WasmPluginConfig) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("trusted-profile-t090", executor);
    let input = plugin.prepare(config).expect("fixture passes admission");
    PreparedPlugin::from_input(plugin, input)
}

#[test]
fn trusted_profile_configuration_has_no_policy_or_budget_inputs() {
    let WasmPluginConfig {
        bytes,
        plugin_id,
        world,
        value_schema,
        operations,
        initial_config,
        control,
    } = config(RUST, "cordis.fixture.rust", unit_packet());
    let rebuilt = WasmPluginConfig {
        bytes,
        plugin_id,
        world,
        value_schema,
        operations,
        initial_config,
        control,
    };
    assert_eq!(rebuilt.world, BASE_WORLD);
    assert_eq!(rebuilt.value_schema, VALUE_PACKET_SCHEMA);
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_reclaims_only_the_target_generation() {
    let root = Context::new();
    let engine = WasmEngine::new().unwrap();
    let control = WasmGenerationControlPort::new();
    let executor = Arc::new(WasmExecutor::from_engine(engine.clone()));
    let observer = executor.observer();
    let _input = root
        .provide(Arc::new(WasmInputService(unit_packet())))
        .unwrap();
    let healthy = root
        .spawn(prepared(
            executor.clone(),
            config(RUST, "cordis.fixture.rust", unit_packet()),
        ))
        .await
        .unwrap();
    let mut bridge = config(RUST, "cordis.fixture.rust", unit_packet());
    bridge.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("core-bridge".into())],
        resources: vec![],
    };
    bridge.control = Some(control.clone());
    let target_fiber = root
        .spawn(prepared(executor, bridge))
        .await
        .expect("target reaches Active with real handles and a guest resource");
    let target = control
        .current()
        .expect("the caller-owned port binds the exact target generation");
    let call = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("spin".into())],
        resources: vec![],
    };
    let task = tokio::spawn({
        let root = root.clone();
        async move { root.query::<WasmQueryEvent>(Routing::Unscoped, call).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let resources = observer.resources();
            if resources.futures == 1 {
                assert_eq!(resources.stores, 2);
                assert_eq!(resources.instances, 2);
                assert_eq!(resources.streams, 2);
                assert_eq!(resources.handles, 6);
                assert_eq!(resources.resources, 2);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the active guest invocation becomes observable");
    assert!(target.hard_interrupt().await);
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "hard interrupt did not settle: trace={:?} resources={:?}",
                observer.trace(),
                observer.resources()
            )
        })
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("Trap"), "{error}");
    assert!(!target.hard_interrupt().await);
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(target_fiber.state(), FiberState::Disposed);
    let trace = observer.trace();
    let disposer_7 = trace
        .iter()
        .position(|entry| entry == "guest-disposer-error:g2:c7")
        .expect("latest disposer is attempted after interruption");
    let disposer_8 = trace
        .iter()
        .position(|entry| entry == "guest-disposer-error:g2:c8")
        .expect("earlier disposer is attempted after interruption");
    let close = trace
        .iter()
        .position(|entry| entry == "guest-close-error:g2")
        .expect("guest close is attempted after interrupted disposers");
    let resource = trace
        .iter()
        .position(|entry| entry == "resource-drop:g2")
        .expect("guest resource is explicitly dropped after interruption");
    let store = trace
        .iter()
        .position(|entry| entry == "store-drop:g2")
        .expect("Store is dropped before the terminal barrier returns");
    assert!(
        disposer_7 < disposer_8 && disposer_8 < close && close < resource && resource < store,
        "trace={trace:?}"
    );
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
    healthy
        .restart()
        .await
        .expect("healthy peer remains usable after target interruption");
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!("T110 interrupt target_disposed=1 peer_restart=1 resources=0 ordinary_fibers=0");
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn mutation_poisoning_shared_engine_peer_is_detected() {
    let root = Context::new();
    let engine = WasmEngine::new().unwrap();
    engine.arm_t110_peer_poison_mutation();
    let control = WasmGenerationControlPort::new();
    let executor = Arc::new(WasmExecutor::from_engine(engine.clone()));
    let _input = root
        .provide(Arc::new(WasmInputService(unit_packet())))
        .unwrap();
    let healthy = root
        .spawn(prepared(
            executor.clone(),
            config(RUST, "cordis.fixture.rust", unit_packet()),
        ))
        .await
        .unwrap();
    let mut bridge = config(RUST, "cordis.fixture.rust", unit_packet());
    bridge.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("core-bridge".into())],
        resources: vec![],
    };
    bridge.control = Some(control.clone());
    let target_fiber = root
        .spawn(prepared(executor, bridge))
        .await
        .expect("target generation activates");
    let target = control.current().expect("target control binds");
    assert!(target.hard_interrupt().await);
    assert_eq!(target_fiber.state(), FiberState::Disposed);
    assert!(
        healthy.restart().await.is_err(),
        "peer-poison mutant must reject healthy restart"
    );
    engine.clear_t110_peer_poison_mutation();
    healthy.restart().await.unwrap();
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_joins_an_already_committed_terminal_barrier() {
    let root = Context::new();
    let engine = WasmEngine::new().unwrap();
    let control = WasmGenerationControlPort::new();
    let executor = Arc::new(WasmExecutor::from_engine(engine));
    let observer = executor.observer();
    let mut closing = config(
        RUST,
        "cordis.fixture.rust",
        ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text("close-spin".into())],
            resources: vec![],
        },
    );
    closing.control = Some(control.clone());
    let fiber = root.spawn(prepared(executor, closing)).await.unwrap();
    let target = control.current().unwrap();
    let disposal = tokio::spawn({
        let fiber = fiber.clone();
        async move { fiber.dispose().await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !observer
            .trace()
            .iter()
            .any(|entry| entry == "guest-close-enter:g1")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "ordinary disposal did not enter the spinning guest close call: {error}; resources={:?}; trace={:?}",
            observer.resources(),
            observer.trace()
        )
    });

    assert!(target.hard_interrupt().await);
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    disposal.await.unwrap().unwrap();
    let trace = observer.trace();
    assert!(trace.iter().any(|entry| entry == "hard-interrupt:g1"));
    assert!(trace.iter().any(|entry| entry == "guest-close-error:g1"));
    assert!(!target.hard_interrupt().await);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn workload_above_the_removed_packet_node_budget_succeeds() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let workload = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Unit; 2_048],
        resources: vec![],
    };
    let fiber = root
        .spawn(prepared(
            executor,
            config(RUST, "cordis.fixture.rust", workload),
        ))
        .await
        .expect("trusted workload is not rejected by the removed 1024-node budget");
    assert_eq!(fiber.state(), FiberState::Active);
    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn harness_shutdown_disposes_the_roster_and_reclaims_every_store() {
    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut roster = Roster::new();
    let first = roster.push(
        root.spawn(prepared(
            executor.clone(),
            config(C, "cordis.fixture.c", unit_packet()),
        ))
        .await
        .unwrap(),
    );
    let second = roster.push(
        root.spawn(prepared(
            executor,
            config(RUST, "cordis.fixture.rust", unit_packet()),
        ))
        .await
        .unwrap(),
    );
    assert_eq!(first.state(), FiberState::Active);
    assert_eq!(second.state(), FiberState::Active);
    roster.teardown().await;
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}
