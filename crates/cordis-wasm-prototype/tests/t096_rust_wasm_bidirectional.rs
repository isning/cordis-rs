//! T096: generated native and Component adapters interoperate in both
//! directions through ordinary Loader occurrences and one Core authority.

mod support;

use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    PortableEventFailure, QueryOutcome, Routing,
};
use cordis_core::observation::{ListenerChange, RuntimeObservation};
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignPlugin, NativePortableCallError, NativePortableCodecError,
    NativePortableContextExt, NativePortableEvent, NativePortableEventContextExt,
    NativePortableEventError, NativePortableNext, NativePortableService, NativePortableServiceRef,
};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{
    PreparedTargetIdentity, PreparedTargetSpec, Sha256Digest, TargetFailure, TargetPhase,
};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode as WasmValueNode, ValuePacket as WasmValuePacket,
    WASMTIME_VERSION, WasmExecutor, WasmOutputService, WasmPluginConfig, WasmQueryEvent,
    WasmResourceSnapshot, unit_packet,
};
use parking_lot::Mutex;
use serde_json::{Value as JsonValue, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const COMPONENT: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");
const WORLD: &[u8] = include_bytes!("../wit/world.wit");

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");
include!("../../cordis-executor/fixtures/portable/generated_lookup.rs");

struct NativeServiceProvider;

impl Plugin for NativeServiceProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let _publication = context.provide_native::<GeneratedEcho, _, _>(|request| async move {
            if request.text == "fail-wasm" {
                return Err(PortableServiceFailure {
                    code: "echo/refused".into(),
                    message: "requested Component domain failure".into(),
                    receipt: None,
                });
            }
            Ok(GeneratedEchoResponse {
                text: format!("{}!", request.text),
                bytes: request.suffix.into_iter().rev().collect(),
            })
        })?;
        Ok(())
    }
}

struct NativeEventProvider;

impl Plugin for NativeEventProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), NativePortableEventError> {
        let _registration =
            Lookup::on_query(&context, ListenerOptions::default(), |value| async move {
                if value == "domain-wasm" {
                    return Err(PortableEventFailure {
                        code: "lookup/native-refused".into(),
                        message: "native responder refused the lookup".into(),
                    });
                }
                Ok(Some(format!("{value}:native")))
            })?;
        Ok(())
    }
}

struct ObservationOwner {
    registered: Arc<AtomicUsize>,
    unregistered: Arc<AtomicUsize>,
    transitions: tokio::sync::mpsc::UnboundedSender<ListenerChange>,
    cleanup: Arc<std::sync::atomic::AtomicBool>,
}

struct ObserverCleanupProbe(Arc<std::sync::atomic::AtomicBool>);

impl Drop for ObserverCleanupProbe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Plugin for ObservationOwner {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = cordis_core::effect::EffectRegistrationError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(
        &self,
        context: Context,
        (): &(),
    ) -> Result<(), cordis_core::effect::EffectRegistrationError> {
        let registered = Arc::clone(&self.registered);
        let unregistered = Arc::clone(&self.unregistered);
        let transitions = self.transitions.clone();
        let cleanup = ObserverCleanupProbe(Arc::clone(&self.cleanup));
        let event_name = Lookup::event_name();
        context.observe_runtime(cordis_core::event::observer_sync(move |_, record| {
            let _cleanup = &cleanup;
            if let RuntimeObservation::ListenerRegistration {
                change,
                runtime_event,
                ..
            } = record
                && runtime_event == event_name
            {
                match change {
                    ListenerChange::Registered => {
                        registered.fetch_add(1, Ordering::SeqCst);
                    }
                    ListenerChange::Unregistered => {
                        unregistered.fetch_add(1, Ordering::SeqCst);
                    }
                }
                transitions.send(change).unwrap();
            }
            Ok::<(), Infallible>(())
        }))
    }
}

#[derive(Default)]
struct NativeServiceFacts {
    reference: Option<NativePortableServiceRef<GeneratedEcho>>,
    response: Option<GeneratedEchoResponse>,
    domain_error: Option<NativePortableCallError>,
}

struct NativeServiceConsumer(Arc<Mutex<NativeServiceFacts>>);

impl Plugin for NativeServiceConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableCallError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), NativePortableCallError> {
        let reference = context.try_native::<GeneratedEcho>()?;
        let response = reference
            .invoke(GeneratedEchoRequest {
                text: "from-native".into(),
                suffix: vec![1, 2, 3],
            })
            .await?;
        let domain_error = reference
            .invoke(GeneratedEchoRequest {
                text: "fail-wasm-provider".into(),
                suffix: vec![],
            })
            .await
            .expect_err("Component provider returns its generated domain failure");
        *self.0.lock() = NativeServiceFacts {
            reference: Some(reference),
            response: Some(response),
            domain_error: Some(domain_error),
        };
        Ok(())
    }
}

#[derive(Default)]
struct NativeEventFacts {
    answer: Option<String>,
    domain_error: Option<NativePortableEventError>,
}

struct NativeEventConsumer(Arc<Mutex<NativeEventFacts>>);

impl Plugin for NativeEventConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), NativePortableEventError> {
        let QueryOutcome::Answer(answer) = Lookup::query(&context, "from-native".into()).await?
        else {
            panic!("Component Event provider must answer")
        };
        let domain_error = Lookup::query(&context, "domain-wasm-provider".into())
            .await
            .expect_err("Component Event provider returns its generated domain failure");
        *self.0.lock() = NativeEventFacts {
            answer: Some(answer),
            domain_error: Some(domain_error),
        };
        Ok(())
    }
}

fn component_config(command: &str) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(COMPONENT),
        plugin_id: "cordis.fixture.rust".into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: support::fixture_operations("cordis.fixture.rust"),
        initial_config: WasmValuePacket {
            root: 0,
            nodes: vec![WasmValueNode::Text(command.into())],
            resources: vec![],
        },
        control: None,
    }
}

fn identity(key: &str, artifact: &[u8], executor: &str) -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: "@cordis/t096-generated-portable",
        package_version: None,
        artifact_sha256: Sha256Digest::of(artifact),
        entrypoint: key,
        module_graph_sha256: Some(Sha256Digest::of(artifact)),
        executor_id: executor,
        executor_abi: "cordis-portable@1",
        semantic_profile: "generated-portable",
        environment_profile: "trusted-host",
    })
    .unwrap()
}

fn one_entry(key: &str) -> (cordis_loader::LoadPlan, cordis_loader::EntryId) {
    let mut builder = LoadPlanBuilder::new();
    let mut entry = PluginEntry::new(json!({"profile": "t096"}));
    entry.key = Some(key.into());
    let id = builder.add_plugin(None, entry).unwrap();
    (builder.finish().unwrap(), id)
}

fn shutdown_fact(occurrence: &str, receipt: &cordis_loader::outcome::ShutdownReceipt) -> JsonValue {
    assert_eq!(receipt.members.len(), 1);
    let member = &receipt.members[0];
    json!({
        "occurrence": occurrence,
        "claim": match member.claim {
            cordis_loader::ShutdownClaim::Won => "won",
            cordis_loader::ShutdownClaim::Joined => "joined",
        },
        "finalState": match member.final_state {
            FiberState::Disposed => "disposed",
            other => panic!("T096 Loader member did not reach Disposed: {other:?}"),
        },
        "cleanupFailures": member.cleanup.len(),
    })
}

fn component_text(service: &WasmOutputService, index: usize) -> String {
    match service.0.nodes.get(index) {
        Some(WasmValueNode::Text(value)) => value.clone(),
        other => panic!("T096 expected Component text node {index}, got {other:?}"),
    }
}

fn contract_fact(contract: PortableContract) -> JsonValue {
    let digest = contract
        .schema_sha256()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    json!({
        "namespace": contract.namespace(),
        "package": contract.package(),
        "interface": contract.interface(),
        "version": contract.version(),
        "schemaSha256": digest,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_native_and_component_adapters_interoperate_both_directions() {
    const OBSERVATION_OWNER: &str = "t096/observation-owner";
    const NATIVE_SERVICE_PROVIDER: &str = "t096/native-service-provider";
    const NATIVE_EVENT_PROVIDER: &str = "t096/native-event-provider";
    const COMPONENT_SERVICE_CONSUMER: &str = "t096/component-service-consumer";
    const COMPONENT_EVENT_CONSUMER: &str = "t096/component-event-consumer";
    const COMPONENT_EVENT_ERROR_CONSUMER: &str = "t096/component-event-error-consumer";
    const COMPONENT_SERVICE_PROVIDER: &str = "t096/component-service-provider";
    const COMPONENT_EVENT_PROVIDER: &str = "t096/component-event-provider";
    const NATIVE_SERVICE_CONSUMER: &str = "t096/native-service-consumer";
    const NATIVE_EVENT_CONSUMER: &str = "t096/native-event-consumer";

    let root = Context::new();
    let executor = Arc::new(WasmExecutor::new().unwrap());
    let observer = executor.observer();
    let native_service_facts = Arc::new(Mutex::new(NativeServiceFacts::default()));
    let native_event_facts = Arc::new(Mutex::new(NativeEventFacts::default()));
    let listener_registered = Arc::new(AtomicUsize::new(0));
    let listener_unregistered = Arc::new(AtomicUsize::new(0));
    let observer_cleanup = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (listener_tx, mut listener_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut catalog = PreparedTargetCatalogBuilder::new();
    {
        let registered = Arc::clone(&listener_registered);
        let unregistered = Arc::clone(&listener_unregistered);
        let cleanup = Arc::clone(&observer_cleanup);
        catalog
            .add_ready(
                identity(
                    OBSERVATION_OWNER,
                    include_bytes!("t096_rust_wasm_bidirectional.rs"),
                    "rust-native",
                ),
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), OBSERVATION_OWNER);
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                        ObservationOwner {
                            registered: Arc::clone(&registered),
                            unregistered: Arc::clone(&unregistered),
                            transitions: listener_tx.clone(),
                            cleanup: Arc::clone(&cleanup),
                        },
                        (),
                    ))
                },
            )
            .unwrap();
    }
    for key in [
        NATIVE_SERVICE_PROVIDER,
        NATIVE_EVENT_PROVIDER,
        NATIVE_SERVICE_CONSUMER,
        NATIVE_EVENT_CONSUMER,
    ] {
        let artifact: &[u8] = if key.contains("event") {
            include_bytes!("../../cordis-executor/fixtures/portable/generated_lookup.rs")
        } else {
            include_bytes!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs")
        };
        match key {
            NATIVE_SERVICE_PROVIDER => catalog
                .add_ready(
                    identity(key, artifact, "rust-native"),
                    |request: PluginRequest<'_>| {
                        assert_eq!(request.resolve_key(), NATIVE_SERVICE_PROVIDER);
                        Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                            NativeServiceProvider,
                            (),
                        ))
                    },
                )
                .unwrap(),
            NATIVE_EVENT_PROVIDER => catalog
                .add_ready(
                    identity(key, artifact, "rust-native"),
                    |request: PluginRequest<'_>| {
                        assert_eq!(request.resolve_key(), NATIVE_EVENT_PROVIDER);
                        Ok::<_, TargetFailure>(PreparedPlugin::from_input(NativeEventProvider, ()))
                    },
                )
                .unwrap(),
            NATIVE_SERVICE_CONSUMER => {
                let facts = Arc::clone(&native_service_facts);
                catalog
                    .add_ready(
                        identity(key, artifact, "rust-native"),
                        move |request: PluginRequest<'_>| {
                            assert_eq!(request.resolve_key(), NATIVE_SERVICE_CONSUMER);
                            Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                                NativeServiceConsumer(Arc::clone(&facts)),
                                (),
                            ))
                        },
                    )
                    .unwrap()
            }
            NATIVE_EVENT_CONSUMER => {
                let facts = Arc::clone(&native_event_facts);
                catalog
                    .add_ready(
                        identity(key, artifact, "rust-native"),
                        move |request: PluginRequest<'_>| {
                            assert_eq!(request.resolve_key(), NATIVE_EVENT_CONSUMER);
                            Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                                NativeEventConsumer(Arc::clone(&facts)),
                                (),
                            ))
                        },
                    )
                    .unwrap()
            }
            _ => unreachable!(),
        }
    }
    for (key, command) in [
        (COMPONENT_SERVICE_CONSUMER, "portable-consume"),
        (COMPONENT_EVENT_CONSUMER, "portable-event-query"),
        (
            COMPONENT_EVENT_ERROR_CONSUMER,
            "portable-event-query-domain",
        ),
        (COMPONENT_SERVICE_PROVIDER, "portable-provide"),
        (COMPONENT_EVENT_PROVIDER, "portable-event-provide"),
    ] {
        let executor = Arc::clone(&executor);
        catalog
            .add_ready(
                identity(
                    key,
                    COMPONENT,
                    &format!("wasmtime-component@{WASMTIME_VERSION}"),
                ),
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), key);
                    let plugin = ForeignPlugin::new(key, Arc::clone(&executor));
                    let input =
                        Plugin::prepare(&plugin, component_config(command)).map_err(|error| {
                            TargetFailure::new(TargetPhase::Compile, error.to_string()).unwrap()
                        })?;
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
    }
    let catalog = catalog.finish();
    let mut shutdowns = Vec::new();
    let (plan, id) = one_entry(OBSERVATION_OWNER);
    let observation_owner = plan.load(&root, &catalog).await;
    assert!(matches!(
        observation_owner.entry(&id),
        Some(EntryOutcome::Spawned { .. })
    ));

    let (plan, id) = one_entry(NATIVE_SERVICE_PROVIDER);
    let native_service_provider = plan.load(&root, &catalog).await;
    assert!(matches!(
        native_service_provider.entry(&id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let (plan, id) = one_entry(COMPONENT_SERVICE_CONSUMER);
    let component_service_consumer = plan.load(&root, &catalog).await;
    assert!(matches!(
        component_service_consumer.entry(&id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let component_service = root.try_service::<WasmOutputService>().unwrap();
    let forward_service = json!({
        "text": component_text(&component_service, 1),
        "bytes": match component_service.0.nodes.get(2) {
            Some(WasmValueNode::Bytes(value)) => value.clone(),
            other => panic!("T096 missing Component bytes: {other:?}"),
        }
    });
    let QueryOutcome::Answer(component_domain) = root
        .query::<WasmQueryEvent>(
            Routing::Unscoped,
            WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text("domain-error".into())],
                resources: vec![],
            },
        )
        .await
        .unwrap()
    else {
        panic!("Component retained Service error probe must answer")
    };
    let forward_service_error = component_text(&WasmOutputService(component_domain), 0);
    let receipt = native_service_provider.shutdown().await;
    shutdowns.push(shutdown_fact("native-service-provider", &receipt));
    let (plan, _) = one_entry(NATIVE_SERVICE_PROVIDER);
    let replacement_native_service = plan.load(&root, &catalog).await;
    let QueryOutcome::Answer(stale_packet) = root
        .query::<WasmQueryEvent>(Routing::Unscoped, unit_packet())
        .await
        .unwrap()
    else {
        panic!("Component retained stale probe must answer")
    };
    let forward_stale = component_text(&WasmOutputService(stale_packet), 0);
    shutdowns.push(shutdown_fact(
        "component-service-consumer",
        &component_service_consumer.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "replacement-native-service-provider",
        &replacement_native_service.shutdown().await,
    ));

    let (plan, _) = one_entry(NATIVE_EVENT_PROVIDER);
    let native_event_provider = plan.load(&root, &catalog).await;
    let (plan, _) = one_entry(COMPONENT_EVENT_CONSUMER);
    let component_event_consumer = plan.load(&root, &catalog).await;
    let forward_event = component_text(&root.try_service::<WasmOutputService>().unwrap(), 0);
    shutdowns.push(shutdown_fact(
        "component-event-consumer",
        &component_event_consumer.shutdown().await,
    ));
    let (plan, _) = one_entry(COMPONENT_EVENT_ERROR_CONSUMER);
    let component_event_error_consumer = plan.load(&root, &catalog).await;
    let error_output = root.try_service::<WasmOutputService>().unwrap();
    let fields = match error_output.0.nodes.first() {
        Some(WasmValueNode::Fields(fields)) => fields,
        other => panic!("T096 missing structured Component Event failure: {other:?}"),
    };
    let field = |name: &str| {
        let (_, index) = fields.iter().find(|(field, _)| field == name).unwrap();
        component_text(&error_output, *index as usize)
    };
    let forward_event_error =
        json!({"kind": field("kind"), "code": field("code"), "message": field("message")});
    shutdowns.push(shutdown_fact(
        "component-event-error-consumer",
        &component_event_error_consumer.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "native-event-provider",
        &native_event_provider.shutdown().await,
    ));

    let (plan, _) = one_entry(COMPONENT_SERVICE_PROVIDER);
    let component_service_provider = plan.load(&root, &catalog).await;
    let (plan, _) = one_entry(NATIVE_SERVICE_CONSUMER);
    let native_service_consumer = plan.load(&root, &catalog).await;
    let reverse_service = native_service_facts.lock().response.take().unwrap();
    let reverse_service_error = match native_service_facts.lock().domain_error.take().unwrap() {
        NativePortableCallError::Core(PortableServiceError::Provider(failure)) => {
            json!({"kind": "provider", "code": failure.code, "message": failure.message})
        }
        other => panic!("T096 Component Service failure lost its type: {other:?}"),
    };
    shutdowns.push(shutdown_fact(
        "component-service-provider",
        &component_service_provider.shutdown().await,
    ));
    let retained_reference = native_service_facts.lock().reference.take().unwrap();
    let reverse_stale = match retained_reference
        .invoke(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .await
        .unwrap_err()
    {
        NativePortableCallError::Core(PortableServiceError::StaleOccurrence { service }) => {
            json!({"kind": "staleOccurrence", "service": service.as_str()})
        }
        other => panic!("T096 Component occurrence did not become stale: {other:?}"),
    };
    let (plan, _) = one_entry(COMPONENT_SERVICE_PROVIDER);
    let replacement_component_service = plan.load(&root, &catalog).await;
    let replacement_reverse_service = root
        .try_native::<GeneratedEcho>()
        .unwrap()
        .invoke(GeneratedEchoRequest {
            text: "fresh".into(),
            suffix: vec![7, 8],
        })
        .await
        .unwrap();
    shutdowns.push(shutdown_fact(
        "native-service-consumer",
        &native_service_consumer.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "replacement-component-service-provider",
        &replacement_component_service.shutdown().await,
    ));

    let (plan, _) = one_entry(COMPONENT_EVENT_PROVIDER);
    let component_event_provider = plan.load(&root, &catalog).await;
    let (plan, _) = one_entry(NATIVE_EVENT_CONSUMER);
    let native_event_consumer = plan.load(&root, &catalog).await;
    let reverse_event = native_event_facts.lock().answer.take().unwrap();
    let reverse_event_error = match native_event_facts.lock().domain_error.take().unwrap() {
        NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) => {
            assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
            let portable = failure.portable_failure().unwrap();
            json!({"kind": "returnedError", "code": portable.code, "message": portable.message})
        }
        other => panic!("T096 Component Event failure lost its type: {other:?}"),
    };
    shutdowns.push(shutdown_fact(
        "component-event-provider",
        &component_event_provider.shutdown().await,
    ));
    let (plan, _) = one_entry(COMPONENT_EVENT_PROVIDER);
    let replacement_component_event = plan.load(&root, &catalog).await;
    let QueryOutcome::Answer(replacement_event) =
        Lookup::query(&root, "replacement".into()).await.unwrap()
    else {
        panic!("replacement Component Event provider must answer")
    };
    shutdowns.push(shutdown_fact(
        "native-event-consumer",
        &native_event_consumer.shutdown().await,
    ));
    shutdowns.push(shutdown_fact(
        "replacement-component-event-provider",
        &replacement_component_event.shutdown().await,
    ));

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for _ in 0..6 {
            listener_rx
                .recv()
                .await
                .expect("the T096 Lookup observer stays live");
        }
    })
    .await
    .expect("Core publishes all six T096 Lookup transitions");
    let registered = listener_registered.load(Ordering::SeqCst);
    let unregistered = listener_unregistered.load(Ordering::SeqCst);
    assert_eq!((registered, unregistered), (3, 3));
    shutdowns.push(shutdown_fact(
        "observation-owner",
        &observation_owner.shutdown().await,
    ));
    assert!(
        observer_cleanup.load(Ordering::SeqCst),
        "Observer Fiber shutdown must destroy the callback capture"
    );
    let delivered_before_cleanup = registered + unregistered;
    let (probe_plan, probe_id) = one_entry(NATIVE_EVENT_PROVIDER);
    let observation_probe = probe_plan.load(&root, &catalog).await;
    assert!(matches!(
        observation_probe.entry(&probe_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    shutdowns.push(shutdown_fact(
        "post-cleanup-observation-probe",
        &observation_probe.shutdown().await,
    ));
    let delivered_after_probe =
        listener_registered.load(Ordering::SeqCst) + listener_unregistered.load(Ordering::SeqCst);
    assert_eq!(delivered_after_probe, delivered_before_cleanup);
    assert!(matches!(
        listener_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let terminal_wasm = observer.resources();
    assert_eq!(terminal_wasm, WasmResourceSnapshot::default());
    let runtime = root.runtime_snapshot();
    assert_eq!(runtime.fibers().len(), 1);
    assert!(runtime.services().is_empty());

    println!(
        "T096_RECEIPT={}",
        json!({
            "ticket": "T096",
            "authority": "core-service-event-stores",
            "artifacts": {
                "component": Sha256Digest::of(COMPONENT).to_hex(),
                "world": Sha256Digest::of(WORLD).to_hex(),
                "serviceBinding": Sha256Digest::of(include_bytes!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs")).to_hex(),
                "eventBinding": Sha256Digest::of(include_bytes!("../../cordis-executor/fixtures/portable/generated_lookup.rs")).to_hex()
            },
        "contracts": {
            "service": contract_fact(GeneratedEcho::contract()),
            "eventArgs": contract_fact(Lookup::args_contract()),
            "eventOutput": contract_fact(Lookup::output_contract())
        },
            "forward": {
                "service": forward_service,
                "serviceError": forward_service_error,
                "staleOccurrence": forward_stale,
                "event": forward_event,
                "eventError": forward_event_error
            },
            "reverse": {
                "service": {"text": reverse_service.text, "bytes": reverse_service.bytes},
                "serviceError": reverse_service_error,
                "staleOccurrence": reverse_stale,
                "replacementService": {"text": replacement_reverse_service.text, "bytes": replacement_reverse_service.bytes},
                "event": reverse_event,
                "eventError": reverse_event_error,
                "replacementEvent": replacement_event
            },
            "loaderShutdowns": shutdowns,
            "eventStore": {"registered": registered, "unregistered": unregistered, "live": registered - unregistered},
            "observerCleanup": {
                "deliveredBeforeCleanup": delivered_before_cleanup,
                "captureDropped": observer_cleanup.load(Ordering::SeqCst),
                "postCleanupDeliveries": delivered_after_probe - delivered_before_cleanup
            },
            "terminalFibers": runtime.fibers().len(),
            "terminalServices": runtime.services().len(),
            "terminalWasm": {
                "stores": terminal_wasm.stores,
                "instances": terminal_wasm.instances,
                "futures": terminal_wasm.futures,
                "streams": terminal_wasm.streams,
                "handles": terminal_wasm.handles,
                "resources": terminal_wasm.resources,
                "waterfallSuspensions": terminal_wasm.waterfall_suspensions
            }
        })
    );
}
