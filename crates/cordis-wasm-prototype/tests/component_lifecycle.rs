//! End-to-end Component Model proof through ordinary Cordis Fibers.
#[path = "component_lifecycle_parts/config_perturbation.rs"]
mod config_perturbation;
mod support;
use cordis_core::event::{QueryOutcome, Routing};
use cordis_core::lifecycle::FiberState;
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use cordis_wasm_prototype::{
    BASE_WORLD, CONTEXT_INTERFACE, EFFECT_INTERFACE, EVENT_INTERFACE, FailureKind, GUEST_INTERFACE,
    SERVICE_INTERFACE, TYPES_INTERFACE, VALUE_PACKET_SCHEMA, ValueNode, ValuePacket, WIT_PACKAGE,
    WasmExecutor, WasmFlowEvent, WasmGenerationControlPort, WasmInputService, WasmOutputService,
    WasmPluginConfig, WasmQueryEvent, WasmResourceSnapshot, unit_packet,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

const RUST: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");
const C: &[u8] = include_bytes!("fixtures/c-guest.component.wasm");

#[derive(Default)]
struct ContextCapture {
    context: Arc<Mutex<Option<ForeignContext>>>,
}

struct ContextCaptureInstance {
    context: Arc<Mutex<Option<ForeignContext>>>,
}

impl PluginExecutor for ContextCapture {
    type Config = ();
    type Definition = ();
    type Instance = ContextCaptureInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Self::Instance, Infallible>> {
        Box::pin(std::future::ready(Ok(ContextCaptureInstance {
            context: self.context.clone(),
        })))
    }
}

impl ForeignInstance for ContextCaptureInstance {
    type Error = Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> ExecutorFuture<'a, Result<(), Infallible>> {
        *self.context.lock() = Some(context);
        Box::pin(std::future::ready(Ok(())))
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

fn context_donor(capture: Arc<ContextCapture>) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("context-capture", capture);
    let input = plugin.prepare(()).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn cyclic_packet() -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Sequence(vec![0])],
        resources: Vec::new(),
    }
}

fn config(bytes: &[u8]) -> WasmPluginConfig {
    let plugin_id = if bytes == RUST {
        "cordis.fixture.rust"
    } else if bytes == C {
        "cordis.fixture.c"
    } else {
        "cordis.fixture.invalid"
    };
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

fn positions(trace: &[String], generation: u64) -> (usize, usize, usize, usize) {
    let disposer = trace
        .iter()
        .position(|entry| entry == &format!("guest-disposer:g{generation}:c7"))
        .unwrap();
    let close = trace
        .iter()
        .position(|entry| entry == &format!("guest-close:g{generation}"))
        .unwrap();
    let resource = trace
        .iter()
        .position(|entry| entry == &format!("resource-drop:g{generation}"))
        .unwrap();
    let drop = trace
        .iter()
        .position(|entry| entry == &format!("store-drop:g{generation}"))
        .unwrap();
    (disposer, close, resource, drop)
}

#[tokio::test]
async fn fixed_wit_coordinates_generate_a_real_descriptor_owned_by_one_generation() {
    assert_eq!(WIT_PACKAGE, "cordis:plugin@0.1.0");
    assert_eq!(BASE_WORLD, "cordis:plugin/plugin@0.1.0");
    assert_eq!(TYPES_INTERFACE, "cordis:plugin/types@0.1.0");
    assert_eq!(CONTEXT_INTERFACE, "cordis:plugin/context@0.1.0");
    assert_eq!(SERVICE_INTERFACE, "cordis:plugin/service@0.1.0");
    assert_eq!(EVENT_INTERFACE, "cordis:plugin/event@0.1.0");
    assert_eq!(EFFECT_INTERFACE, "cordis:plugin/effect@0.1.0");
    assert_eq!(GUEST_INTERFACE, "cordis:plugin/guest-plugin@0.1.0");

    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = ctx
        .spawn(prepared(executor, config(RUST), "fixed-wit"))
        .await
        .unwrap();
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
    assert!(
        observer
            .trace()
            .contains(&"descriptor:g1:cordis.fixture.rust".into())
    );
    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test]
async fn descriptor_mismatch_fails_at_descriptor_phase_and_drops_every_resource() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut mismatch = config(RUST);
    mismatch.plugin_id = "cordis.fixture.other".into();
    let error = ctx
        .spawn(prepared(executor, mismatch, "descriptor-mismatch"))
        .await
        .unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("phase=descriptor"), "{diagnostic}");
    assert!(diagnostic.contains("terminal=rejected"), "{diagnostic}");
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn descriptor_operation_identity_and_shape_mismatch_fail_before_activation() {
    let mut wrong_event_shape = config(RUST);
    wrong_event_shape.operations.events[0].output.schema_sha256 =
        "5f6f92944c1cb61edca34bfdd74e7d30a6690decd44532c95a0ebc04355f1ca2".into();
    let mut wrong_effect_identity = config(RUST);
    wrong_effect_identity.operations.effects = vec![7, 9];

    for (name, mismatch, expected) in [
        (
            "descriptor-event-shape-mismatch",
            wrong_event_shape,
            "event contract 20 identity mismatch",
        ),
        (
            "descriptor-effect-id-mismatch",
            wrong_effect_identity,
            "effect contract identity mismatch",
        ),
    ] {
        let ctx = Context::new();
        let executor = Arc::new(WasmExecutor::new().unwrap());
        let observer = executor.observer();
        let error = ctx
            .spawn(prepared(executor, mismatch, name))
            .await
            .unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("phase=descriptor"), "{diagnostic}");
        assert!(diagnostic.contains(expected), "{diagnostic}");
        assert_eq!(observer.resources(), WasmResourceSnapshot::default());
        assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
    }
}

#[tokio::test]
async fn rust_component_uses_real_fiber_barrier_fresh_stores_and_lifo_cleanup() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = ctx
        .spawn(prepared(executor.clone(), config(RUST), "rust-component"))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(observer.live_stores(), 1);
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 2);
    assert_eq!(
        observer.trace(),
        [
            "descriptor:g1:cordis.fixture.rust",
            "instantiate:g1",
            "activate:g1"
        ]
    );

    fiber.restart().await.unwrap();
    assert!(observer.trace().contains(&"context-drop:g1".into()));
    assert_eq!(observer.live_stores(), 1);
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 2);
    let trace = observer.trace();
    let (disposer, close, resource, drop) = positions(&trace, 1);
    let earlier_disposer = trace
        .iter()
        .position(|entry| entry == "guest-disposer:g1:c8")
        .unwrap();
    assert!(
        disposer < earlier_disposer
            && earlier_disposer < close
            && close < resource
            && resource < drop,
        "trace={trace:?}"
    );
    assert!(trace.ends_with(&[
        "descriptor:g2:cordis.fixture.rust".into(),
        "instantiate:g2".into(),
        "activate:g2".into()
    ]));

    fiber.dispose().await.unwrap();
    assert!(observer.trace().contains(&"context-drop:g2".into()));
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    let inventory = ctx.runtime_snapshot();
    assert_eq!(inventory.fibers().len(), 1);
    assert_eq!(
        inventory.fibers()[0].role(),
        cordis_core::lifecycle::FiberRole::Root
    );
    let trace = observer.trace();
    let (disposer, close, resource, drop) = positions(&trace, 2);
    assert!(
        disposer < close && close < resource && resource < drop,
        "trace={trace:?}"
    );
    println!("stores=0 ordinary_fibers=0 root_fibers=1");
}

#[tokio::test]
async fn malformed_native_packets_never_cross_service_or_event_guest_boundaries() {
    let service_root = Context::new();
    let _malformed = service_root
        .provide(Arc::new(WasmInputService(cyclic_packet())))
        .unwrap();
    let service_executor = Arc::new(WasmExecutor::new().unwrap());
    let service_observer = service_executor.observer();
    let mut service_config = config(RUST);
    service_config.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("core-bridge".into())],
        resources: Vec::new(),
    };
    let error = service_root
        .spawn(prepared(
            service_executor,
            service_config,
            "malformed-service-input",
        ))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("packet contains a cycle"),
        "{error}"
    );
    assert_eq!(
        service_observer.resources(),
        WasmResourceSnapshot::default()
    );

    let event_root = Context::new();
    let _input = event_root
        .provide(Arc::new(WasmInputService(unit_packet())))
        .unwrap();
    let event_executor = Arc::new(WasmExecutor::new().unwrap());
    let event_observer = event_executor.observer();
    let mut event_config = config(RUST);
    event_config.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("core-bridge".into())],
        resources: Vec::new(),
    };
    let fiber = event_root
        .spawn(prepared(
            event_executor,
            event_config,
            "malformed-event-input",
        ))
        .await
        .unwrap();
    let error = event_root
        .query::<WasmQueryEvent>(Routing::Unscoped, cyclic_packet())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("packet contains a cycle"),
        "{error}"
    );
    fiber.dispose().await.unwrap();
    assert_eq!(event_observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test]
async fn c_component_uses_the_same_wit_and_cordis_lifecycle() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let fiber = ctx
        .spawn(prepared(executor, config(C), "c-component"))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    fiber.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    let trace = observer.trace();
    let (disposer, close, resource, drop) = positions(&trace, 1);
    assert!(
        disposer < close && close < resource && resource < drop,
        "trace={trace:?}"
    );
}

#[tokio::test]
async fn actor_bridges_real_core_services_query_and_waterfall() {
    let ctx = Context::new();
    let input = unit_packet();
    let _input = ctx
        .provide(Arc::new(WasmInputService(input.clone())))
        .unwrap();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let healthy = ctx
        .spawn(prepared(executor.clone(), config(C), "healthy-peer"))
        .await
        .unwrap();
    let healthy_resources = observer.resources();
    let mut definition = config(RUST);
    definition.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("core-bridge".into())],
        resources: vec![],
    };
    let fiber = ctx
        .spawn(prepared(executor, definition, "core-bridge"))
        .await
        .unwrap();
    let output = &ctx.try_service::<WasmOutputService>().unwrap().0;
    assert_eq!(
        (output.root, output.nodes.len()),
        (input.root, input.nodes.len())
    );
    assert!(matches!(
        ctx.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
            .await
            .unwrap(),
        QueryOutcome::Answer(_)
    ));
    let flowed = ctx
        .waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            unit_packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .unwrap();
    assert_eq!((flowed.root, flowed.nodes.len()), (0, 1));
    let flow = || {
        ctx.waterfall::<WasmFlowEvent, _, _, std::convert::Infallible>(
            Routing::Unscoped,
            cyclic_packet(),
            |packet| async move { Ok(packet) },
        )
    };
    assert!(
        flow()
            .await
            .unwrap_err()
            .to_string()
            .contains("packet contains a cycle")
    );
    fiber.dispose().await.unwrap();
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(observer.resources(), healthy_resources);
    assert!(ctx.try_service::<WasmOutputService>().is_err());
    assert!(matches!(
        ctx.query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
            .await
            .unwrap(),
        QueryOutcome::Miss
    ));
    let unmapped = flow().await.unwrap();
    assert_eq!(unmapped.root, 0);
    assert!(matches!(unmapped.nodes.as_slice(), [ValueNode::Sequence(indices)] if indices == &[0]));
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 2);
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
    println!("query=miss waterfall=unmapped peer=active terminal_stores=0");
}

#[tokio::test]
async fn active_component_callback_uses_its_retained_generation_context() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let mut definition = config(RUST);
    definition.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("retained-context".into())],
        resources: vec![],
    };
    let fiber = ctx
        .spawn(prepared(executor, definition, "retained-context"))
        .await
        .unwrap();

    let call = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("post-activation".into())],
        resources: vec![],
    };
    assert!(matches!(
        ctx.query::<WasmQueryEvent>(Routing::Unscoped, call.clone())
            .await
            .unwrap(),
        QueryOutcome::Answer(answer)
            if matches!(answer.nodes.first(), Some(ValueNode::Text(value)) if value == "g1:post-activation")
    ));
    let published = ctx.try_service::<WasmOutputService>().unwrap();
    assert!(matches!(
        published.0.nodes.first(),
        Some(ValueNode::Text(value)) if value == "g1:post-activation"
    ));

    fiber.restart().await.unwrap();
    assert!(matches!(
        ctx.query::<WasmQueryEvent>(Routing::Unscoped, call)
            .await
            .unwrap(),
        QueryOutcome::Answer(answer)
            if matches!(answer.nodes.first(), Some(ValueNode::Text(value)) if value == "g2:post-activation")
    ));
    let replacement = ctx.try_service::<WasmOutputService>().unwrap();
    assert!(matches!(
        replacement.0.nodes.first(),
        Some(ValueNode::Text(value)) if value == "g2:post-activation"
    ));

    fiber.dispose().await.unwrap();
    assert!(ctx.try_service::<WasmOutputService>().is_err());
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn hard_interrupt_revokes_a_retained_context_and_drains_its_active_callback() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let healthy = ctx
        .spawn(prepared(executor.clone(), config(RUST), "healthy-peer"))
        .await
        .unwrap();
    let healthy_resources = observer.resources();
    let control = WasmGenerationControlPort::new();
    let mut definition = config(RUST);
    definition.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("retained-context".into())],
        resources: vec![],
    };
    definition.control = Some(control.clone());
    let fiber = ctx
        .spawn(prepared(executor, definition, "retained-context-interrupt"))
        .await
        .unwrap();
    let target = control.current().unwrap();
    let querying = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            ctx.query::<WasmQueryEvent>(
                Routing::Unscoped,
                ValuePacket {
                    root: 0,
                    nodes: vec![ValueNode::Text("spin".into())],
                    resources: vec![],
                },
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if observer.resources().futures == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the retained-Context callback becomes active");

    querying.abort();
    assert!(querying.await.unwrap_err().is_cancelled());
    assert_eq!(fiber.state(), FiberState::Active);
    assert!(target.hard_interrupt().await);
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(healthy.state(), FiberState::Active);
    assert_eq!(observer.resources(), healthy_resources);
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 2);
    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
    assert!(ctx.runtime_snapshot().services().is_empty());
}

#[test]
fn malformed_world_schema_and_component_are_refused_before_fiber() {
    let executor = WasmExecutor::new().unwrap();

    let mut wrong_world = config(RUST);
    wrong_world.world = "cordis:plugin/other@0.1.0".into();
    assert_eq!(
        executor.prepare(wrong_world).unwrap_err().kind,
        FailureKind::Abi
    );

    let mut wrong_schema = config(RUST);
    wrong_schema.value_schema = "json".into();
    assert_eq!(
        executor.prepare(wrong_schema).unwrap_err().kind,
        FailureKind::Abi
    );

    let malformed = executor.prepare(config(b"not wasm")).unwrap_err();
    assert_eq!(malformed.kind, FailureKind::Abi);
    assert!(
        std::error::Error::source(&malformed).is_some(),
        "Wasmtime errors retain their original source chain"
    );

    let empty = [0, 97, 115, 109, 13, 0, 1, 0];
    assert_eq!(
        executor.prepare(config(&empty)).unwrap_err().kind,
        FailureKind::Abi
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guest_error_and_trap_do_not_poison_another_component_on_the_engine() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let _input = ctx
        .provide(Arc::new(WasmInputService(unit_packet())))
        .unwrap();
    let mut peer = config(RUST);
    peer.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("core-bridge".into())],
        resources: vec![],
    };
    let healthy = ctx
        .spawn(prepared(executor.clone(), peer, "healthy-peer"))
        .await
        .unwrap();

    for (command, expected) in [
        ("guest-error", FailureKind::Guest),
        ("trap", FailureKind::Trap),
    ] {
        let peer_resources = observer.resources();
        assert_eq!(peer_resources.stores, 1);
        let mut failing = config(RUST);
        failing.initial_config = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(command.into())],
            resources: vec![],
        };
        let error = ctx
            .spawn(prepared(executor.clone(), failing, command))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(&format!("{expected:?}")),
            "{error}"
        );
        assert_eq!(healthy.state(), FiberState::Active);
        assert_eq!(observer.resources(), peer_resources, "{command}");
        let request = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(format!("after-{command}"))],
            resources: vec![],
        };
        let outcome = ctx
            .query::<WasmQueryEvent>(Routing::Unscoped, request)
            .await
            .unwrap();
        let QueryOutcome::Answer(answer) = outcome else {
            panic!("live peer did not answer after {command}");
        };
        assert!(matches!(
            answer.nodes.as_slice(),
            [ValueNode::Text(value)] if value == &format!("after-{command}")
        ));
    }

    healthy.dispose().await.unwrap();
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
}

#[tokio::test]
async fn post_registration_guest_error_and_trap_roll_back_all_resources() {
    for command in ["register-then-error", "register-then-trap"] {
        let ctx = Context::new();
        let executor = Arc::new(WasmExecutor::new().unwrap());
        let mut failing = config(RUST);
        failing.initial_config = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(command.into())],
            resources: vec![],
        };
        assert!(
            ctx.spawn(prepared(executor.clone(), failing, command))
                .await
                .is_err()
        );
        assert_eq!(
            executor.observer().resources(),
            WasmResourceSnapshot::default()
        );
        assert_eq!(ctx.runtime_snapshot().fibers().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_activation_reclaims_its_store_and_does_not_poison_peer() {
    let ctx = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let healthy = ctx
        .spawn(prepared(executor.clone(), config(C), "healthy-cancel-peer"))
        .await
        .unwrap();
    let mut spinning = config(RUST);
    spinning.initial_config = ValuePacket {
        root: 0,
        nodes: vec![ValueNode::Text("spin".into())],
        resources: vec![],
    };
    let plugin = prepared(executor.clone(), spinning, "cancelled");
    let task = tokio::spawn({
        let ctx = ctx.clone();
        async move { ctx.spawn(plugin).await }
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        executor.observer().wait_for_live_stores_at_least(2),
    )
    .await
    .expect("the cancelled activation creates its Store");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        Duration::from_secs(2),
        executor.observer().wait_for_live_stores_at_most(1),
    )
    .await
    .expect("cancellation reclaims the target Store");
    assert_eq!(executor.observer().resources().streams, 1);
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    assert_eq!(
        executor.observer().resources(),
        WasmResourceSnapshot::default()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_close_and_disposer_error_reclaim_the_actor_runtime() {
    for command in ["close-spin", "disposer-error"] {
        let ctx = Context::new();
        let capture = Arc::new(ContextCapture::default());
        let donor = ctx.spawn(context_donor(capture.clone())).await.unwrap();
        let foreign = capture
            .context
            .lock()
            .take()
            .expect("executor activation captured its operational Context");
        let executor = Arc::new(WasmExecutor::new().unwrap());
        let mut failing = config(RUST);
        failing.initial_config = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(command.into())],
            resources: vec![],
        };
        let definition = PluginExecutor::prepare(executor.as_ref(), failing).unwrap();
        let mut instance = PluginExecutor::instantiate(executor.as_ref(), definition)
            .await
            .unwrap();
        ForeignInstance::activate(&mut instance, foreign)
            .await
            .unwrap();
        donor.dispose().await.unwrap();
        let disposal = tokio::spawn(ForeignInstance::close(instance));

        if command == "close-spin" {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let resources = executor.observer().resources();
                    if resources.futures == 1 && resources.streams == 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("close call starts after the actor command stream terminates");
            disposal.abort();
            assert!(disposal.await.unwrap_err().is_cancelled());
        } else {
            let result = disposal.await.unwrap();
            assert!(
                result.is_err(),
                "disposer-error unexpectedly succeeded: trace={:?}",
                executor.observer().trace()
            );
            let trace = executor.observer().trace();
            let disposer_7 = trace
                .iter()
                .position(|entry| entry == "guest-disposer-error:g1:c7")
                .expect("latest disposer is attempted");
            let disposer_8 = trace
                .iter()
                .position(|entry| entry == "guest-disposer-error:g1:c8")
                .expect("earlier disposer is still attempted after an error");
            let close = trace
                .iter()
                .position(|entry| entry == "guest-close:g1")
                .expect("guest close still runs after disposer errors");
            let resource = trace
                .iter()
                .position(|entry| entry == "resource-drop:g1")
                .expect("guest resource is explicitly dropped");
            let store = trace
                .iter()
                .position(|entry| entry == "store-drop:g1")
                .expect("Store is dropped before the barrier returns");
            assert!(
                disposer_7 < disposer_8
                    && disposer_8 < close
                    && close < resource
                    && resource < store,
                "trace={trace:?}"
            );
            assert_eq!(
                executor.observer().resources(),
                WasmResourceSnapshot::default(),
                "disposer failure returns only after terminal cleanup"
            );
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.observer().resources() != WasmResourceSnapshot::default() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{command} terminal close retained {:?}",
                executor.observer().resources()
            )
        });
    }
}
