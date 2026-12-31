//! T097: generated V8 and Component adapters interoperate in both directions
//! through ordinary Loader occurrences and one Core authority.

use crate::harness::{self, cordis_test};
use crate::support;

use cordis_core::event::{
    ListenerOptions, ListenerRegistration, PortableEventFailure, QueryOutcome, Routing,
};
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignPlugin, NativePortableCodecError, NativePortableEvent,
    NativePortableEventContextExt, NativePortableEventError, NativePortableNext,
    NativePortableService,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{PreparedTargetIdentity, Sha256Digest, TargetFailure, TargetPhase};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode, ValuePacket as WasmValuePacket, WASMTIME_VERSION,
    WasmExecutor, WasmOutputService, WasmPluginConfig, WasmQueryEvent, WasmResourceSnapshot,
    unit_packet,
};
use serde_json::{Value as JsonValue, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const COMPONENT: &[u8] = include_bytes!("../fixtures/rust-guest.component.wasm");
const WORLD: &[u8] = include_bytes!("../../wit/world.wit");
const V8_ECHO: &[u8] =
    include_bytes!("../../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs");
const V8_LOOKUP: &[u8] =
    include_bytes!("../../../cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs");

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../../cordis-executor/fixtures/portable/generated_lookup.rs");
include!("../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

fn component_config(command: &str) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(COMPONENT),
        plugin_id: "cordis.fixture.rust".into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: support::fixture_operations("cordis.fixture.rust"),
        initial_config: WasmValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text(command.into())],
            resources: vec![],
        },
        control: None,
    }
}

fn identity(key: &str, artifact: &[u8], executor: &str) -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(
        key,
        "@cordis/t097-generated-portable",
        None,
        Sha256Digest::of(artifact),
        key,
        Sha256Digest::of(artifact),
        executor,
        "cordis-portable@1",
        "generated-portable",
        "trusted-host",
    )
    .unwrap()
}

fn one_entry(key: &str) -> (cordis_loader::LoadPlan, cordis_loader::EntryId) {
    let mut builder = LoadPlanBuilder::new();
    let mut entry = PluginEntry::new(JsonValue::Null);
    entry.key = Some(key.into());
    let id = builder.add_plugin(None, entry).unwrap();
    (builder.finish().unwrap(), id)
}

fn shutdown_fact(name: &str, receipt: &cordis_loader::outcome::ShutdownReceipt) -> JsonValue {
    let member = receipt.members.first().expect("one Loader occurrence");
    assert_eq!(receipt.members.len(), 1);
    json!({
        "occurrence": name,
        "claim": match member.claim { cordis_loader::ShutdownClaim::Won => "won", cordis_loader::ShutdownClaim::Joined => "joined" },
        "finalState": match member.final_state { FiberState::Disposed => "disposed", other => panic!("T097 member not disposed: {other:?}") },
        "cleanupFailures": member.cleanup.len(),
    })
}

fn component_text(service: &WasmOutputService, index: usize) -> String {
    match service.0.nodes.get(index) {
        Some(ValueNode::Text(value)) => value.clone(),
        other => panic!("T097 expected text node {index}, got {other:?}"),
    }
}

fn contract_fact(contract: PortableContract) -> JsonValue {
    json!({
        "namespace": contract.namespace(),
        "package": contract.package(),
        "interface": contract.interface(),
        "version": contract.version(),
        "schemaSha256": contract.schema_sha256().iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
    })
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_and_component_adapters_interoperate_both_directions() {
    const V8_SERVICE_PROVIDER: &str = "t097/v8-service-provider";
    const V8_EVENT_PROVIDER: &str = "t097/v8-event-provider";
    const WASM_SERVICE_CONSUMER: &str = "t097/wasm-service-consumer";
    const WASM_EVENT_CONSUMER: &str = "t097/wasm-event-consumer";
    const WASM_EVENT_ERROR: &str = "t097/wasm-event-error";
    const WASM_SERVICE_PROVIDER: &str = "t097/wasm-service-provider";
    const WASM_EVENT_PROVIDER: &str = "t097/wasm-event-provider";
    const V8_SERVICE_CONSUMER: &str = "t097/v8-service-consumer";
    const V8_EVENT_CONSUMER: &str = "t097/v8-event-consumer";
    const V8_EVENT_ERROR: &str = "t097/v8-event-error";

    let root = Context::new();
    let wasm = Arc::new(std::sync::OnceLock::<Arc<WasmExecutor>>::new());
    let domain = V8CompatibilityDomainId::new("t097/v8-wasm").unwrap();
    let v8 = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let service_provider_ordinal = Arc::new(AtomicUsize::new(0));

    let mut catalog = PreparedTargetCatalogBuilder::new();
    {
        let v8 = Arc::clone(&v8);
        let domain = domain.clone();
        let ordinal = Arc::clone(&service_provider_ordinal);
        catalog
            .add_ready(
                identity(V8_SERVICE_PROVIDER, V8_ECHO, "v8-actor"),
                move |_: PluginRequest<'_>| {
                    let label = if ordinal.fetch_add(1, Ordering::SeqCst) == 0 {
                        "primary"
                    } else {
                        "replacement"
                    };
                    let plugin = ForeignPlugin::new(V8_SERVICE_PROVIDER, Arc::clone(&v8));
                    let input = Plugin::prepare(
                        &plugin,
                        V8GuestConfig::portable_service_provider(domain.clone(), label),
                    )
                    .unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
    }
    {
        let v8 = Arc::clone(&v8);
        let domain = domain.clone();
        catalog
            .add_ready(
                identity(V8_EVENT_PROVIDER, V8_LOOKUP, "v8-actor"),
                move |_: PluginRequest<'_>| {
                    let plugin = ForeignPlugin::new(V8_EVENT_PROVIDER, Arc::clone(&v8));
                    let input = Plugin::prepare(
                        &plugin,
                        V8GuestConfig::portable_event_query_listener(domain.clone()),
                    )
                    .unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
    }
    for (key, command) in [
        (WASM_SERVICE_CONSUMER, "portable-consume"),
        (WASM_EVENT_CONSUMER, "portable-event-query"),
        (WASM_EVENT_ERROR, "portable-event-query-domain"),
        (WASM_SERVICE_PROVIDER, "portable-provide"),
        (WASM_EVENT_PROVIDER, "portable-event-provide"),
    ] {
        let wasm = Arc::clone(&wasm);
        catalog
            .add_ready(
                identity(
                    key,
                    COMPONENT,
                    &format!("wasmtime-component@{WASMTIME_VERSION}"),
                ),
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), key);
                    let plugin = ForeignPlugin::new(
                        key,
                        Arc::clone(wasm.get().expect("T097 Wasm executor initialized")),
                    );
                    let input =
                        Plugin::prepare(&plugin, component_config(command)).map_err(|error| {
                            TargetFailure::new(TargetPhase::Compile, error.to_string()).unwrap()
                        })?;
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
    }
    let (service_consumer_config, service_checkpoint) =
        V8GuestConfig::portable_service_consumer_checkpoint(domain.clone());
    {
        let v8 = Arc::clone(&v8);
        let config = service_consumer_config.clone();
        catalog
            .add_ready(
                identity(V8_SERVICE_CONSUMER, V8_ECHO, "v8-actor"),
                move |_: PluginRequest<'_>| {
                    let plugin = ForeignPlugin::new(V8_SERVICE_CONSUMER, Arc::clone(&v8));
                    let input = Plugin::prepare(&plugin, config.clone()).unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
    }
    for (key, failure) in [(V8_EVENT_CONSUMER, false), (V8_EVENT_ERROR, true)] {
        let v8 = Arc::clone(&v8);
        let domain = domain.clone();
        catalog
            .add_ready(
                identity(key, V8_LOOKUP, "v8-actor"),
                move |_: PluginRequest<'_>| {
                    let plugin = ForeignPlugin::new(key, Arc::clone(&v8));
                    let config = if failure {
                        V8GuestConfig::portable_event_domain_failure(domain.clone())
                    } else {
                        V8GuestConfig::portable_event_query_consumer(domain.clone())
                    };
                    let input = Plugin::prepare(&plugin, config).unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
    }
    let catalog = Arc::new(catalog.finish());
    assert!(v8.snapshot().owner_lease_live(), "fresh V8 owner lease");
    let mut shutdowns = Vec::new();
    let load =
        |key: &'static str,
         root: Context,
         catalog: Arc<cordis_loader::package_catalog::PreparedTargetCatalog>| async move {
            let (plan, id) = one_entry(key);
            let outcome = plan.load(&root, catalog.as_ref()).await;
            assert!(
                matches!(outcome.entry(&id), Some(EntryOutcome::Spawned { .. })),
                "T097 {key} failed: {:?}",
                outcome.entry(&id)
            );
            (plan, outcome)
        };

    let anchor_plugin = ForeignPlugin::new("t097/v8-domain-anchor", Arc::clone(&v8));
    let anchor_input = Plugin::prepare(
        &anchor_plugin,
        V8GuestConfig::function_plugin(domain.clone(), false),
    )
    .unwrap();
    let v8_anchor = root
        .spawn(PreparedPlugin::from_input(anchor_plugin, anchor_input))
        .await
        .unwrap();
    let (_v8_service_plan, v8_service) =
        load(V8_SERVICE_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    let wasm_executor = Arc::new(WasmExecutor::new().unwrap());
    let wasm_observer = wasm_executor.observer();
    assert!(wasm.set(wasm_executor).is_ok(), "one T097 Wasm executor");
    let (_wasm_consumer_plan, wasm_consumer) =
        load(WASM_SERVICE_CONSUMER, root.clone(), Arc::clone(&catalog)).await;
    let output = root.try_service::<WasmOutputService>().unwrap();
    let forward_service = json!({"text":component_text(&output,1),"bytes":match output.0.nodes.get(2){Some(ValueNode::Bytes(v))=>v.clone(),o=>panic!("missing bytes {o:?}")}});
    let QueryOutcome::Answer(error_packet) = root
        .query::<WasmQueryEvent>(
            Routing::Unscoped,
            WasmValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text("domain-error".into())],
                resources: vec![],
            },
        )
        .await
        .unwrap()
    else {
        panic!("service error query")
    };
    let forward_error = component_text(&WasmOutputService(error_packet), 0);
    shutdowns.push(shutdown_fact(
        "v8-service-provider",
        &v8_service.shutdown().await,
    ));
    let (_replacement_v8_service_plan, replacement_v8_service) =
        load(V8_SERVICE_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    let QueryOutcome::Answer(stale_packet) = root
        .query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .unwrap()
    else {
        panic!("stale query")
    };
    let forward_stale = component_text(&WasmOutputService(stale_packet), 0);
    shutdowns.push(shutdown_fact(
        "wasm-service-consumer",
        &wasm_consumer.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "replacement-v8-service-provider",
        &replacement_v8_service.shutdown().await,
    ));

    let (_v8_event_plan, v8_event) =
        load(V8_EVENT_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    let (_wasm_event_plan, wasm_event) =
        load(WASM_EVENT_CONSUMER, root.clone(), Arc::clone(&catalog)).await;
    let forward_event = component_text(&root.try_service::<WasmOutputService>().unwrap(), 0);
    shutdowns.push(shutdown_fact(
        "wasm-event-consumer",
        &wasm_event.shutdown().await,
    ));
    let (_wasm_event_error_plan, wasm_event_error) =
        load(WASM_EVENT_ERROR, root.clone(), Arc::clone(&catalog)).await;
    let error_output = root.try_service::<WasmOutputService>().unwrap();
    let fields = match error_output.0.nodes.first() {
        Some(ValueNode::Fields(v)) => v,
        other => panic!("missing fields {other:?}"),
    };
    let field = |name: &str| {
        let (_, i) = fields.iter().find(|(n, _)| n == name).unwrap();
        component_text(&error_output, *i as usize)
    };
    let forward_event_error =
        json!({"kind":field("kind"),"code":field("code"),"message":field("message")});
    shutdowns.push(shutdown_fact(
        "wasm-event-error",
        &wasm_event_error.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "v8-event-provider",
        &v8_event.shutdown().await,
    ));

    let (_wasm_service_plan, wasm_service) =
        load(WASM_SERVICE_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    let consumer_root = root.clone();
    let consumer_catalog = Arc::clone(&catalog);
    let v8_consumer_task =
        tokio::spawn(
            async move { load(V8_SERVICE_CONSUMER, consumer_root, consumer_catalog).await },
        );
    service_checkpoint.wait_entered().await;
    shutdowns.push(shutdown_fact(
        "wasm-service-provider",
        &wasm_service.shutdown().await,
    ));
    let (_replacement_wasm_service_plan, replacement_wasm_service) =
        load(WASM_SERVICE_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    service_checkpoint.release();
    let (_v8_consumer_plan, v8_consumer) = v8_consumer_task.await.unwrap();
    let reverse_service_trace = v8
        .snapshot()
        .completed_traces()
        .iter()
        .find(|trace| trace.get("stale").is_some())
        .cloned()
        .expect("V8 retained occurrence trace");
    shutdowns.push(shutdown_fact(
        "v8-service-consumer",
        &v8_consumer.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "replacement-wasm-service-provider",
        &replacement_wasm_service.shutdown().await,
    ));

    let (_wasm_event_provider_plan, wasm_event_provider) =
        load(WASM_EVENT_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    let (_v8_event_consumer_plan, v8_event_consumer) =
        load(V8_EVENT_CONSUMER, root.clone(), Arc::clone(&catalog)).await;
    let reverse_event_trace = v8.snapshot().last_trace().cloned().unwrap();
    shutdowns.push(shutdown_fact(
        "v8-event-consumer",
        &v8_event_consumer.shutdown().await,
    ));
    let (_v8_event_error_plan, v8_event_error) =
        load(V8_EVENT_ERROR, root.clone(), Arc::clone(&catalog)).await;
    let reverse_event_error = v8.snapshot().last_trace().cloned().unwrap();
    shutdowns.push(shutdown_fact(
        "v8-event-error",
        &v8_event_error.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "wasm-event-provider",
        &wasm_event_provider.shutdown().await,
    ));

    let (_probe_plan, probe) = load(V8_EVENT_PROVIDER, root.clone(), Arc::clone(&catalog)).await;
    shutdowns.push(shutdown_fact("post-cleanup-probe", &probe.shutdown().await));
    let terminal_event_query = match Lookup::query(&root, "terminal-probe".into()).await.unwrap() {
        QueryOutcome::Miss => "miss",
        QueryOutcome::Answer(answer) => panic!("terminal EventStore retained responder: {answer}"),
    };
    v8_anchor.dispose().await.unwrap();

    let wasm_terminal = wasm_observer.resources();
    assert_eq!(wasm_terminal, WasmResourceSnapshot::default());
    let v8_terminal = v8.snapshot();
    assert_eq!(v8_terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(v8_terminal.live_instances(), 0);
    assert_eq!(v8_terminal.live_event_callbacks(), 0);
    assert_eq!(v8_terminal.live_event_registrations(), 0);
    assert_eq!(v8_terminal.live_foreign_contexts(), 0);
    assert_eq!(v8_terminal.live_isolate_handles(), 0);
    assert_eq!(v8_terminal.unjoined_actor_threads(), 0);
    let runtime = root.runtime_snapshot();
    assert_eq!(runtime.fibers().len(), 1);
    assert!(runtime.services().is_empty());

    println!(
        "T097_RECEIPT={}",
        json!({
            "ticket":"T097","authority":"core-service-event-stores",
            "artifacts":{
                "component":{"path":"crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm","sha256":Sha256Digest::of(COMPONENT).to_hex()},
                "world":{"path":"crates/cordis-wasm-prototype/wit/world.wit","sha256":Sha256Digest::of(WORLD).to_hex()},
                "serviceBinding":{"path":"crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs","sha256":Sha256Digest::of(V8_ECHO).to_hex()},
                "eventBinding":{"path":"crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs","sha256":Sha256Digest::of(V8_LOOKUP).to_hex()}
            },
            "contracts":{"service":contract_fact(GeneratedEcho::contract()),"eventArgs":contract_fact(Lookup::args_contract()),"eventOutput":contract_fact(Lookup::output_contract())},
            "forward":{"service":forward_service,"serviceError":forward_error,"staleOccurrence":forward_stale,"event":forward_event,"eventError":forward_event_error},
            "reverse":{"service":reverse_service_trace["portable"].clone(),"serviceError":reverse_service_trace["providerError"].clone(),"staleOccurrence":reverse_service_trace["stale"].clone(),"event":reverse_event_trace["portableEvent"].clone(),"eventError":reverse_event_error["portableEventError"].clone()},
            "loaderShutdowns":shutdowns,
            "eventStore":{"terminalQuery":terminal_event_query},
            "terminal":{"fibers":runtime.fibers().len(),"services":runtime.services().len(),"v8Actor":"closed","v8Instances":v8_terminal.live_instances(),"v8Callbacks":v8_terminal.live_event_callbacks(),"v8Registrations":v8_terminal.live_event_registrations(),"v8ForeignContexts":v8_terminal.live_foreign_contexts(),"v8IsolateHandles":v8_terminal.live_isolate_handles(),"v8Threads":v8_terminal.unjoined_actor_threads(),"wasm":{"stores":wasm_terminal.stores,"instances":wasm_terminal.instances,"futures":wasm_terminal.futures,"streams":wasm_terminal.streams,"handles":wasm_terminal.handles,"resources":wasm_terminal.resources,"waterfallSuspensions":wasm_terminal.waterfall_suspensions}}
        })
    );
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_consumer_cancellation_leaves_admitted_v8_work_owned_by_provider() {
    use std::time::Duration;

    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("t097/cancel-wasm-to-v8").unwrap();
    let v8 = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (config, entered) =
        V8GuestConfig::portable_service_provider_checkpoint(domain, "pending-provider");
    let provider = ForeignPlugin::new("pending-v8-provider", v8.clone());
    let prepared = provider.prepare(config).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider, prepared))
        .await
        .unwrap();

    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let observer = wasm.observer();
    let consumer = ForeignPlugin::new("cancelling-wasm-consumer", wasm);
    let prepared = consumer
        .prepare(component_config("portable-consume"))
        .unwrap();
    let mut spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(consumer, prepared))
                .await
        }
    });
    tokio::select! {
        ready = tokio::time::timeout(Duration::from_secs(5), entered.wait_entered()) => {
            ready.expect("Wasm enters the real V8 provider");
        }
        result = &mut spawning => panic!("Wasm activation finished before V8 admitted the call: {result:?}"),
    }
    assert_eq!(v8.snapshot().live_portable_invocations(), 1);
    assert_eq!(observer.live_stores(), 1);
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        observer.wait_for_live_stores_at_most(0).await;
        while root.runtime_snapshot().fibers().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("aborted Wasm activation retires its Store and Fiber");

    // ADR 0043: the consumer abandons its wait. The original provider
    // generation still owns this admitted, permanently pending callback.
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    assert_eq!(provider.state(), FiberState::Active);
    let retained = v8.snapshot();
    assert_eq!(retained.live_portable_providers(), 1);
    assert_eq!(retained.live_portable_invocations(), 1);
    assert_eq!(retained.live_instances(), 1);

    tokio::time::timeout(Duration::from_secs(5), provider.dispose())
        .await
        .expect("original provider terminal drain joins the pending callback")
        .unwrap();
    assert_eq!(provider.state(), FiberState::Disposed);
    let drained = v8.snapshot();
    assert_eq!(drained.live_portable_invocations(), 0);
    assert_eq!(drained.live_portable_providers(), 0);
    assert_eq!(drained.live_instances(), 0);
    tokio::time::timeout(Duration::from_secs(5), v8.shutdown())
        .await
        .expect("V8 domain shuts down after provider retirement")
        .unwrap();
    let terminal = v8.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn v8_consumer_cancellation_leaves_admitted_wasm_work_owned_by_provider() {
    use cordis_wasm_prototype::WasmGenerationControlPort;
    use std::time::Duration;

    let root = Context::new();
    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let observer = wasm.observer();
    let control = WasmGenerationControlPort::new();
    let provider = ForeignPlugin::new("pending-wasm-provider", wasm);
    let mut config = component_config("portable-provide");
    config.control = Some(control.clone());
    let prepared = provider.prepare(config).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider, prepared))
        .await
        .unwrap();
    assert_eq!(observer.resources().futures, 0);

    let domain = V8CompatibilityDomainId::new("t097/cancel-v8-to-wasm").unwrap();
    let v8 = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let consumer = ForeignPlugin::new("cancelling-v8-consumer", v8.clone());
    let prepared = consumer
        .prepare(V8GuestConfig::portable_service_consumer_pending_wasm(
            domain,
        ))
        .unwrap();
    let mut spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(consumer, prepared))
                .await
        }
    });
    tokio::select! {
        ready = tokio::time::timeout(Duration::from_secs(5), async {
            // This executor contains only the provider Store. Its guest-call
            // guard is live once the admitted callback begins executing.
            while observer.resources().futures != 1 {
                tokio::task::yield_now().await;
            }
        }) => ready.expect("V8 enters the real Wasm provider"),
        result = &mut spawning => panic!("V8 activation finished before Wasm admitted the call: {result:?}"),
    }
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        while root.runtime_snapshot().fibers().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("aborted V8 activation retires its Fiber");

    let v8_retired = v8.snapshot();
    assert!(v8_retired.completed_traces().is_empty());
    assert!(!v8_retired.events().iter().any(|event| matches!(
        event.phase(),
        cordis_js_exact_prototype::V8ActorPhase::TaskCompleted
            | cordis_js_exact_prototype::V8ActorPhase::TaskFailed
    )));
    assert_eq!(v8_retired.live_instances(), 0);
    assert_eq!(v8_retired.live_foreign_contexts(), 0);
    assert_eq!(provider.state(), FiberState::Active);
    assert_eq!(observer.live_stores(), 1);
    assert_eq!(observer.resources().futures, 1);

    let generation = control.current().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), generation.hard_interrupt())
            .await
            .expect("original Wasm provider terminal drain joins the spinning callback")
    );
    assert_eq!(provider.state(), FiberState::Disposed);
    assert_eq!(observer.resources(), WasmResourceSnapshot::default());
    tokio::time::timeout(Duration::from_secs(5), v8.shutdown())
        .await
        .expect("V8 domain shuts down after consumer retirement")
        .unwrap();
    let terminal = v8.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert!(terminal.completed_traces().is_empty());
    assert!(!terminal.events().iter().any(|event| matches!(
        event.phase(),
        cordis_js_exact_prototype::V8ActorPhase::TaskCompleted
            | cordis_js_exact_prototype::V8ActorPhase::TaskFailed
    )));
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}
