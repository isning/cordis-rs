//! T095: generated V8 providers serve generated native Rust consumers through
//! ordinary Loader occurrences and Core's authoritative Service/Event stores.

use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    PortableEventFailure, QueryOutcome,
};
use cordis_core::observation::{ListenerChange, RuntimeObservation};
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignPlugin, NativePortableCallError, NativePortableCodecError,
    NativePortableContextExt, NativePortableEvent, NativePortableEventContextExt,
    NativePortableEventError, NativePortableNext, NativePortableService, NativePortableServiceRef,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{PreparedTargetIdentity, PreparedTargetSpec, Sha256Digest, TargetFailure};
use parking_lot::Mutex;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../fixtures/portable/generated_echo.rs");
include!("../../cordis-executor/fixtures/portable/generated_lookup.rs");

#[derive(Default)]
struct ServiceFacts {
    reference: Option<NativePortableServiceRef<GeneratedEcho>>,
    response: Option<GeneratedEchoResponse>,
    domain_error: Option<NativePortableCallError>,
}

struct RustServiceConsumer {
    facts: Arc<Mutex<ServiceFacts>>,
}

impl Plugin for RustServiceConsumer {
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
                text: "rust".into(),
                suffix: vec![1, 2, 3],
            })
            .await?;
        let domain_error = reference
            .invoke(GeneratedEchoRequest {
                text: "domain".into(),
                suffix: vec![],
            })
            .await
            .expect_err("the generated V8 provider returns its typed domain failure");
        *self.facts.lock() = ServiceFacts {
            reference: Some(reference),
            response: Some(response),
            domain_error: Some(domain_error),
        };
        Ok(())
    }
}

#[derive(Default)]
struct EventFacts {
    answer: Option<String>,
    domain_error: Option<NativePortableEventError>,
}

struct RustEventConsumer {
    facts: Arc<Mutex<EventFacts>>,
}

impl Plugin for RustEventConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), NativePortableEventError> {
        let QueryOutcome::Answer(answer) = Lookup::query(&context, "rust".into()).await? else {
            panic!("the generated V8 query provider must answer the Rust consumer")
        };
        let domain_error = Lookup::query(&context, "domain-v8-provider".into())
            .await
            .expect_err("the generated V8 listener returns its typed domain failure");
        *self.facts.lock() = EventFacts {
            answer: Some(answer),
            domain_error: Some(domain_error),
        };
        Ok(())
    }
}

fn identity(key: &str, artifact: &[u8], executor: &str) -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: "@cordis/t095-generated-portable",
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
    let mut entry = PluginEntry::new(serde_json::Value::Null);
    entry.key = Some(key.into());
    let id = builder.add_plugin(None, entry).unwrap();
    (builder.finish().unwrap(), id)
}

fn shutdown_fact(
    occurrence: &str,
    receipt: &cordis_loader::outcome::ShutdownReceipt,
) -> serde_json::Value {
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
            other => panic!("T095 Loader member did not reach Disposed: {other:?}"),
        },
        "cleanupFailures": member.cleanup.len()
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn load_plan_v8_providers_serve_generated_rust_consumers_through_core() {
    const SERVICE_PROVIDER: &str = "t095/v8-service-provider";
    const EVENT_PROVIDER: &str = "t095/v8-event-provider";
    const SERVICE_CONSUMER: &str = "t095/rust-service-consumer";
    const EVENT_CONSUMER: &str = "t095/rust-event-consumer";

    let root = Context::new();
    let listener_registered = Arc::new(AtomicUsize::new(0));
    let listener_unregistered = Arc::new(AtomicUsize::new(0));
    let (listener_tx, mut listener_rx) = tokio::sync::mpsc::unbounded_channel();
    let event_name = Lookup::event_name();
    root.observe_runtime(cordis_core::event::observer_sync({
        let registered = Arc::clone(&listener_registered);
        let unregistered = Arc::clone(&listener_unregistered);
        move |_, record| {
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
                listener_tx.send(change).unwrap();
            }
            Ok::<(), Infallible>(())
        }
    }))
    .unwrap();

    let domain = V8CompatibilityDomainId::new("t095/v8-to-rust").unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
    let service_facts = Arc::new(Mutex::new(ServiceFacts::default()));
    let event_facts = Arc::new(Mutex::new(EventFacts::default()));
    let service_provider_resolutions = Arc::new(AtomicUsize::new(0));

    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog
        .add_ready(
            identity(
                SERVICE_PROVIDER,
                include_bytes!("../fixtures/portable/generated-echo.mjs"),
                "v8-actor",
            ),
            {
                let executor = Arc::clone(&executor);
                let domain = domain.clone();
                let resolutions = Arc::clone(&service_provider_resolutions);
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), SERVICE_PROVIDER);
                    let label = if resolutions.fetch_add(1, Ordering::SeqCst) == 0 {
                        "primary"
                    } else {
                        "replacement"
                    };
                    let plugin = ForeignPlugin::new(
                        "t095/generated-v8-service-provider",
                        Arc::clone(&executor),
                    );
                    let input = Plugin::prepare(
                        &plugin,
                        V8GuestConfig::portable_service_provider(domain.clone(), label),
                    )
                    .unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                }
            },
        )
        .unwrap();
    catalog
        .add_ready(
            identity(
                EVENT_PROVIDER,
                include_bytes!("../fixtures/portable/generated-lookup.mjs"),
                "v8-actor",
            ),
            {
                let executor = Arc::clone(&executor);
                let domain = domain.clone();
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), EVENT_PROVIDER);
                    let plugin = ForeignPlugin::new(
                        "t095/generated-v8-event-provider",
                        Arc::clone(&executor),
                    );
                    let input = Plugin::prepare(
                        &plugin,
                        V8GuestConfig::portable_event_query_listener(domain.clone()),
                    )
                    .unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                }
            },
        )
        .unwrap();
    catalog
        .add_ready(
            identity(
                SERVICE_CONSUMER,
                include_bytes!("../fixtures/portable/generated_echo.rs"),
                "rust-native",
            ),
            {
                let facts = Arc::clone(&service_facts);
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), SERVICE_CONSUMER);
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                        RustServiceConsumer {
                            facts: Arc::clone(&facts),
                        },
                        (),
                    ))
                }
            },
        )
        .unwrap();
    catalog
        .add_ready(
            identity(
                EVENT_CONSUMER,
                include_bytes!("../../cordis-executor/fixtures/portable/generated_lookup.rs"),
                "rust-native",
            ),
            {
                let facts = Arc::clone(&event_facts);
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), EVENT_CONSUMER);
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                        RustEventConsumer {
                            facts: Arc::clone(&facts),
                        },
                        (),
                    ))
                }
            },
        )
        .unwrap();
    let catalog = Arc::new(catalog.finish());

    let (service_provider_plan, service_provider_id) = one_entry(SERVICE_PROVIDER);
    let service_provider = service_provider_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        service_provider.entry(&service_provider_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let (event_provider_plan, event_provider_id) = one_entry(EVENT_PROVIDER);
    let event_provider = event_provider_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        event_provider.entry(&event_provider_id),
        Some(EntryOutcome::Spawned { .. })
    ));

    let (service_consumer_plan, service_consumer_id) = one_entry(SERVICE_CONSUMER);
    let service_consumer = service_consumer_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        service_consumer.entry(&service_consumer_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let (event_consumer_plan, event_consumer_id) = one_entry(EVENT_CONSUMER);
    let event_consumer = event_consumer_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        event_consumer.entry(&event_consumer_id),
        Some(EntryOutcome::Spawned { .. })
    ));

    let service_response = service_facts.lock().response.take().unwrap();
    assert_eq!(
        service_response,
        GeneratedEchoResponse {
            text: "rust:primary".into(),
            bytes: vec![3, 2, 1],
        }
    );
    let service_error = service_facts.lock().domain_error.take().unwrap();
    let NativePortableCallError::Core(PortableServiceError::Provider(service_failure)) =
        service_error
    else {
        panic!("T095 V8 Service provider lost its structured Core failure")
    };
    assert_eq!(service_failure.code, "echo/rejected");
    assert_eq!(
        service_failure.message,
        "domain request rejected by primary"
    );
    assert_eq!(service_failure.receipt, None);
    let provider_error_fact = json!({
        "kind": "provider",
        "code": service_failure.code,
        "message": service_failure.message,
    });
    let event_answer = event_facts.lock().answer.clone().unwrap();
    assert_eq!(event_answer, "v8:rust");
    let event_error = event_facts.lock().domain_error.take().unwrap();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(event_failure)) = event_error
    else {
        panic!("T095 V8 Event provider lost its Core invocation failure")
    };
    assert_eq!(event_failure.kind(), InvocationFailureKind::ReturnedError);
    let event_portable = event_failure.portable_failure().unwrap();
    assert_eq!(event_portable.code, "lookup/v8-refused");
    assert_eq!(event_portable.message, "V8 responder refused the lookup");

    let service_provider_receipt = service_provider.shutdown().await;
    let reference = service_facts.lock().reference.take().unwrap();
    let stale = reference
        .invoke(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .await
        .expect_err("the old generated Rust reference is stale after V8 provider shutdown");
    let NativePortableCallError::Core(PortableServiceError::StaleOccurrence { service }) = stale
    else {
        panic!("T095 retained Service authority did not return StaleOccurrence")
    };
    let stale_occurrence_fact = json!({
        "kind": "staleOccurrence",
        "service": service.as_str(),
    });

    let (replacement_service_plan, replacement_service_id) = one_entry(SERVICE_PROVIDER);
    let replacement_service = replacement_service_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        replacement_service.entry(&replacement_service_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let replacement_reference = root.try_native::<GeneratedEcho>().unwrap();
    let replacement_response = replacement_reference
        .invoke(GeneratedEchoRequest {
            text: "fresh".into(),
            suffix: vec![4, 5],
        })
        .await
        .unwrap();
    assert_eq!(replacement_response.text, "fresh:replacement");

    let event_provider_receipt = event_provider.shutdown().await;
    let (replacement_event_plan, replacement_event_id) = one_entry(EVENT_PROVIDER);
    let replacement_event = replacement_event_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        replacement_event.entry(&replacement_event_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let QueryOutcome::Answer(replacement_event_answer) =
        Lookup::query(&root, "replacement".into()).await.unwrap()
    else {
        panic!("the replacement V8 query provider must answer")
    };
    assert_eq!(replacement_event_answer, "v8:replacement");

    let service_consumer_receipt = service_consumer.shutdown().await;
    let event_consumer_receipt = event_consumer.shutdown().await;
    let replacement_service_receipt = replacement_service.shutdown().await;
    let replacement_event_receipt = replacement_event.shutdown().await;

    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_portable_providers(), 0);
    assert_eq!(terminal.live_event_callbacks(), 0);
    assert_eq!(terminal.live_event_registrations(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    let runtime = root.runtime_snapshot();
    assert_eq!(runtime.fibers().len(), 1);
    assert!(runtime.services().is_empty());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for _ in 0..4 {
            listener_rx
                .recv()
                .await
                .expect("Core listener observation remains connected");
        }
    })
    .await
    .expect("Core publishes every T095 listener transition");
    let registered = listener_registered.load(Ordering::SeqCst);
    let unregistered = listener_unregistered.load(Ordering::SeqCst);
    assert_eq!(registered, 2);
    assert_eq!(unregistered, 2);

    println!(
        "T095_RECEIPT={}",
        json!({
            "ticket": "T095",
            "authority": "core-service-event-stores",
            "artifacts": {
                "serviceProvider": Sha256Digest::of(include_bytes!("../fixtures/portable/generated-echo.mjs")).to_hex(),
                "eventProvider": Sha256Digest::of(include_bytes!("../fixtures/portable/generated-lookup.mjs")).to_hex(),
                "serviceConsumer": Sha256Digest::of(include_bytes!("../fixtures/portable/generated_echo.rs")).to_hex(),
                "eventConsumer": Sha256Digest::of(include_bytes!("../../cordis-executor/fixtures/portable/generated_lookup.rs")).to_hex()
            },
            "serviceResponse": {"text": service_response.text, "bytes": service_response.bytes},
            "eventQueryResult": event_answer,
            "providerError": provider_error_fact,
            "eventError": {"kind": "returnedError", "code": event_portable.code, "message": event_portable.message},
            "staleOccurrence": stale_occurrence_fact,
            "replacement": {"service": replacement_response.text, "event": replacement_event_answer},
            "loaderShutdowns": [
                shutdown_fact("initial-service-provider", &service_provider_receipt),
                shutdown_fact("initial-event-provider", &event_provider_receipt),
                shutdown_fact("service-consumer", &service_consumer_receipt),
                shutdown_fact("event-consumer", &event_consumer_receipt),
                shutdown_fact("replacement-service-provider", &replacement_service_receipt),
                shutdown_fact("replacement-event-provider", &replacement_event_receipt)
            ],
            "eventStore": {"registered": registered, "unregistered": unregistered, "live": registered - unregistered},
            "terminalFibers": runtime.fibers().len(),
            "terminalServices": runtime.services().len(),
            "terminalV8Instances": terminal.live_instances(),
            "terminalV8Providers": terminal.live_portable_providers(),
            "terminalV8EventCallbacks": terminal.live_event_callbacks(),
            "terminalV8EventRegistrations": terminal.live_event_registrations(),
            "terminalV8Threads": terminal.unjoined_actor_threads()
        })
    );
}
