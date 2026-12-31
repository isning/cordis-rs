//! Shared Engine and per-generation Store acceptance for T084.

use crate::harness::{self, cordis_test};
use crate::support;

use cordis_core::lifecycle::FiberState;
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{ForeignPlugin, PluginExecutor};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode, ValuePacket, WasmEngine, WasmExecutor,
    WasmGenerationControlPort, WasmPluginConfig, WasmResourceSnapshot, unit_packet,
};
use std::sync::Arc;
use std::time::Duration;

const RUST: &[u8] = include_bytes!("../fixtures/rust-guest.component.wasm");
const C: &[u8] = include_bytes!("../fixtures/c-guest.component.wasm");

fn config(bytes: &[u8], plugin_id: &str) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(bytes),
        plugin_id: plugin_id.into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: support::fixture_operations(plugin_id),
        initial_config: unit_packet(),
        control: None,
    }
}

fn prepared(executor: Arc<WasmExecutor>, config: WasmPluginConfig, name: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(name, executor);
    let input = plugin.prepare(config).expect("fixture passes admission");
    PreparedPlugin::from_input(plugin, input)
}

cordis_test! {
    timeout_ms = 60_000,
    async fn one_engine_runs_two_fresh_generation_stores_and_retires_each_exactly() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let rust_executor = Arc::new(WasmExecutor::from_engine(engine.clone()));
    let c_executor = Arc::new(WasmExecutor::from_engine(engine));
    let root = Context::new();

    let (rust, c) = tokio::join!(
        root.spawn(prepared(
            rust_executor,
            config(RUST, "cordis.fixture.rust"),
            "shared-rust",
        )),
        root.spawn(prepared(
            c_executor,
            config(C, "cordis.fixture.c"),
            "shared-c",
        )),
    );
    let rust = rust.unwrap();
    let c = c.unwrap();

    assert_eq!(rust.state(), FiberState::Active);
    assert_eq!(c.state(), FiberState::Active);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 2,
            instances: 2,
            futures: 0,
            streams: 2,
            handles: 3,
            resources: 2,
            waterfall_suspensions: 0,
        }
    );
    let trace = observer.trace();
    assert!(trace.iter().any(|line| line == "instantiate:g1"));
    assert!(trace.iter().any(|line| line == "instantiate:g2"));
    assert!(trace.iter().any(|line| line == "activate:g1"));
    assert!(trace.iter().any(|line| line == "activate:g2"));

    rust.dispose().await.unwrap();
    assert_eq!(c.state(), FiberState::Active);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 1,
            resources: 1,
            waterfall_suspensions: 0,
        }
    );
    c.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn restart_replaces_only_its_generation_and_stales_old_authority() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let rust_executor = Arc::new(WasmExecutor::from_engine(engine.clone()));
    let c_executor = Arc::new(WasmExecutor::from_engine(engine));
    let root = Context::new();
    let control = WasmGenerationControlPort::new();
    let mut rust_config = config(RUST, "cordis.fixture.rust");
    rust_config.control = Some(control.clone());
    let rust = root
        .spawn(prepared(rust_executor, rust_config, "restart-rust"))
        .await
        .unwrap();
    let c = root
        .spawn(prepared(
            c_executor,
            config(C, "cordis.fixture.c"),
            "restart-peer",
        ))
        .await
        .unwrap();
    let first = control.current().unwrap();
    rust.restart().await.unwrap();
    let replacement = control.current().unwrap();
    let trace_after_restart = observer.trace();
    assert!(!first.hard_interrupt().await);
    assert_eq!(observer.trace(), trace_after_restart);
    assert_eq!(rust.state(), FiberState::Active);
    assert_eq!(c.state(), FiberState::Active);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 2,
            instances: 2,
            futures: 0,
            streams: 2,
            handles: 3,
            resources: 2,
            waterfall_suspensions: 0,
        }
    );
    let trace = observer.trace();
    assert!(trace.iter().any(|line| line == "store-drop:g1"));
    assert!(trace.iter().any(|line| line == "activate:g3"));

    println!("T111 boundary=restart store-control=retired");
    rust.dispose().await.unwrap();
    assert!(control.current().is_none());
    let trace_after_dispose = observer.trace();
    assert!(!replacement.hard_interrupt().await);
    assert_eq!(observer.trace(), trace_after_dispose);
    assert_eq!(c.state(), FiberState::Active);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 1,
            resources: 1,
            waterfall_suspensions: 0,
        }
    );
    c.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    let trace = observer.trace();
    for generation in 1..=3 {
        let drop = format!("store-drop:g{generation}");
        assert_eq!(trace.iter().filter(|line| **line == drop).count(), 1);
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!("T111 boundary=dispose store-control=retired store-drops=3 ledger=empty");
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn prepared_definition_cannot_cross_engine_authority() {
    let source_engine = WasmEngine::new().unwrap();
    let target_engine = WasmEngine::new().unwrap();
    let source = WasmExecutor::from_engine(source_engine.clone());
    let target = WasmExecutor::from_engine(target_engine.clone());
    let definition = PluginExecutor::prepare(&source, config(RUST, "cordis.fixture.rust")).unwrap();

    let error = match PluginExecutor::instantiate(&target, definition).await {
        Ok(_) => panic!("definition must remain owned by its compilation Engine"),
        Err(error) => error,
    };

    assert_eq!(
        error.to_string(),
        "Host: phase=instantiate terminal=rejected: definition belongs to another Engine"
    );
    assert_eq!(
        source_engine.observer().resources(),
        WasmResourceSnapshot::default()
    );
    assert_eq!(
        target_engine.observer().resources(),
        WasmResourceSnapshot::default()
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn trap_and_cancel_retire_only_their_store_on_a_shared_engine() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let healthy_executor = Arc::new(WasmExecutor::from_engine(engine.clone()));
    let failing_executor = Arc::new(WasmExecutor::from_engine(engine));
    let root = Context::new();
    let healthy = root
        .spawn(prepared(
            healthy_executor,
            config(C, "cordis.fixture.c"),
            "healthy-peer",
        ))
        .await
        .unwrap();

    let mut trapping = config(RUST, "cordis.fixture.rust");
    trapping.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("trap".into())],
        resources: vec![],
    };
    let error = root
        .spawn(prepared(
            Arc::clone(&failing_executor),
            trapping,
            "trapping-peer",
        ))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("activation failed: Trap"),
        "{error}"
    );
    assert!(error.to_string().contains("phase=activation"), "{error}");
    assert!(
        error.to_string().contains("terminal=rolled-back"),
        "{error}"
    );
    assert!(observer.trace().iter().any(|line| line == "store-drop:g2"));
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 1,
            resources: 1,
            waterfall_suspensions: 0,
        }
    );

    let mut spinning = config(RUST, "cordis.fixture.rust");
    spinning.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("spin".into())],
        resources: vec![],
    };
    let prepared = prepared(failing_executor, spinning, "cancelled-peer");
    let task = tokio::spawn({
        let root = root.clone();
        async move { root.spawn(prepared).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while observer.resources().stores != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "cancelled peer did not allocate its generation Store: {error}; resources={:?}; trace={:?}",
            observer.resources(),
            observer.trace()
        )
    });
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(10), async {
        while {
            let resources = observer.resources();
            resources.stores != 1 || resources.streams != 1
        } {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "cancelled peer did not retire its generation Store: {error}; resources={:?}; trace={:?}",
            observer.resources(),
            observer.trace()
        )
    });
    assert_eq!(healthy.state(), FiberState::Active);
    assert!(observer.trace().iter().any(|line| line == "store-drop:g3"));
    assert_eq!(
        observer.resources(),
        WasmResourceSnapshot {
            stores: 1,
            instances: 1,
            futures: 0,
            streams: 1,
            handles: 1,
            resources: 1,
            waterfall_suspensions: 0,
        }
    );

    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}
}

cordis_test! {
    timeout_ms = 60_000,
    /// T110: rollback must retire a real Component Store before a peer can restart.
    async fn registered_trap_retires_store_once_and_peer_can_restart() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let executor = Arc::new(WasmExecutor::from_engine(engine));
    let root = Context::new();
    let peer = root
        .spawn(prepared(
            executor.clone(),
            config(C, "cordis.fixture.c"),
            "t110-peer",
        ))
        .await
        .unwrap();
    let baseline = observer.resources();
    let mut failing = config(RUST, "cordis.fixture.rust");
    failing.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("register-then-trap".into())],
        resources: vec![],
    };
    let error = root
        .spawn(prepared(executor, failing, "t110-trap"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Trap"), "{error}");
    assert!(error.to_string().contains("phase=activation"), "{error}");
    assert!(
        error.to_string().contains("terminal=rolled-back"),
        "{error}"
    );
    assert_eq!(observer.resources(), baseline);
    assert_eq!(peer.state(), FiberState::Active);
    assert_eq!(
        observer
            .trace()
            .iter()
            .filter(|entry| entry.as_str() == "store-drop:g2")
            .count(),
        1
    );
    peer.restart().await.unwrap();
    assert_eq!(peer.state(), FiberState::Active);
    assert_eq!(observer.resources(), baseline);
    peer.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    for generation in [1, 2, 3] {
        assert_eq!(
            observer
                .trace()
                .iter()
                .filter(|entry| **entry == format!("store-drop:g{generation}"))
                .count(),
            1
        );
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    println!("T110 trap peer_restart=1 store_drops=3 resources=0 ordinary_fibers=0 services=0");
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn mutation_retaining_failed_store_is_detected() {
    let engine = WasmEngine::new().unwrap();
    engine.arm_t110_retain_failed_store_mutation();
    let observer = engine.observer();
    let executor = Arc::new(WasmExecutor::from_engine(engine.clone()));
    let root = Context::new();
    let mut failing = config(RUST, "cordis.fixture.rust");
    failing.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("register-then-trap".into())],
        resources: vec![],
    };
    let error = root
        .spawn(prepared(executor, failing, "t110-retained-store-mutant"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Trap"), "{error}");
    assert_eq!(
        observer.resources().stores,
        1,
        "mutant must retain the Store"
    );
    assert_eq!(engine.release_t110_retained_failed_stores(), 1);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

#[cfg(target_os = "linux")]
cordis_test! {
    timeout_ms = 60_000,
async fn os_mapping_failure_reclaims_the_uninstantiated_store() {
    let engine = WasmEngine::new().unwrap();
    let observer = engine.observer();
    let executor = Arc::new(WasmExecutor::from_engine(engine));
    let root = Context::new();
    let target = prepared(
        executor,
        config(RUST, "cordis.fixture.rust"),
        "mapping-failure",
    );
    let spawned = root.spawn(target).await;
    if std::env::var_os("CORDIS_P5_EXPECT_ENOMEM").is_some() {
        let failure =
            spawned.expect_err("constrained address space must reject the Wasm memory mapping");
        let cordis_core::lifecycle::SpawnError::InitialApply(failure) = failure else {
            panic!("expected the first apply to fail during instantiation: {failure:?}");
        };
        assert_eq!(
            failure.kind(),
            cordis_core::lifecycle::PluginFailureKind::ReturnedError
        );
        let diagnostic = failure.diagnostic();
        assert!(diagnostic.starts_with("foreign instance allocation failed:"));
        assert!(diagnostic.contains("mmap failed to reserve"));
        assert!(diagnostic.contains("os error 12"));
        eprintln!("P5 allocation failure phase=instantiate diagnostic={diagnostic}");
    } else {
        let fiber = spawned.expect("the same mapping succeeds without the test limit");
        assert_eq!(fiber.state(), FiberState::Active);
        fiber.dispose().await.unwrap();
        assert_eq!(fiber.state(), FiberState::Disposed);
    }
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(
        observer
            .trace()
            .iter()
            .filter(|line| line.as_str() == "store-drop:g1")
            .count(),
        1,
        "the exact Store must be retired once"
    );
}
}
